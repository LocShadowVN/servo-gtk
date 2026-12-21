/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use crate::key_tables::KeyLocation;
use async_channel;
use gio::prelude::*;
use gio::{Subprocess, SubprocessFlags, SubprocessLauncher};
use glib::{debug, error, info, warn};
use prost::Message;
use std::ffi::OsStr;
use std::time::Duration;

use crate::proto_ipc::{ServoAction, ServoEvent, servo_action};

const G_LOG_DOMAIN: &str = "ServoGtk";
const MAX_IPC_FRAME_BYTES: usize = 256 * 1024 * 1024;
const MAX_STDIN_BATCH_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, Copy)]
pub enum LogLevel {
    Debug = 0,
    Info = 1,
    Warn = 2,
    Error = 3,
}

impl From<i32> for LogLevel {
    fn from(value: i32) -> Self {
        match value {
            0 => LogLevel::Debug,
            1 => LogLevel::Info,
            2 => LogLevel::Warn,
            3 => LogLevel::Error,
            _ => LogLevel::Info,
        }
    }
}

pub struct ServoRunner {
    frame_sender: async_channel::Sender<Vec<u8>>,
    event_receiver: async_channel::Receiver<ServoEvent>,
    subprocess: Subprocess,
}

#[allow(clippy::new_without_default)]
impl ServoRunner {
    pub fn new() -> Self {
        Self::new_with_user_agent(None)
    }

    pub fn new_with_user_agent(user_agent: Option<&str>) -> Self {
        let launcher =
            SubprocessLauncher::new(SubprocessFlags::STDIN_PIPE | SubprocessFlags::STDOUT_PIPE);

        if let Some(ua) = user_agent.map(str::trim).filter(|s| !s.is_empty()) {
            launcher.setenv("KESTREL_USER_AGENT", ua, true);
        }

        let current_exe = std::env::current_exe().expect("Failed to get current executable path");
        let subprocess = launcher
            .spawn(&[
                current_exe.as_os_str(),
                OsStr::new(crate::runner::RUNNER_ARG),
            ])
            .expect("Failed to spawn servo runner process");

        let stdin = subprocess.stdin_pipe().expect("Failed to get stdin");
        let stdout = subprocess.stdout_pipe().expect("Failed to get stdout");

        let (event_sender, event_receiver) = async_channel::unbounded();

        let (frame_sender, frame_receiver) = async_channel::unbounded::<Vec<u8>>();
        glib::spawn_future_local(glib::clone!(
            #[strong]
            stdin,
            async move {
                while let Ok(mut batch) = frame_receiver.recv().await {
                    // Drain queued IPC commands into a single write syscall to avoid
                    // saturating the GTK main loop under high-rate mouse/scroll input.
                    while batch.len() < MAX_STDIN_BATCH_BYTES {
                        match frame_receiver.try_recv() {
                            Ok(next) => batch.extend_from_slice(&next),
                            Err(_) => break,
                        }
                    }
                    if stdin
                        .write_all_future(batch, glib::Priority::DEFAULT)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                let _ = stdin.close_future(glib::Priority::DEFAULT).await;
            }
        ));

        glib::spawn_future_local(glib::clone!(
            #[strong]
            stdout,
            async move {
                let mut len_buf = vec![0u8; 4];
                while let Ok((returned_len_buf, bytes_read, err)) = stdout
                    .read_all_future(len_buf, glib::Priority::DEFAULT)
                    .await
                {
                    if err.is_some() || bytes_read != 4 {
                        break;
                    }
                    len_buf = returned_len_buf;
                    let len = u32::from_le_bytes([len_buf[0], len_buf[1], len_buf[2], len_buf[3]])
                        as usize;
                    if len == 0 || len > MAX_IPC_FRAME_BYTES {
                        break;
                    }

                    let msg_buf = vec![0u8; len];
                    let Ok((msg_buf, msg_read, msg_err)) = stdout
                        .read_all_future(msg_buf, glib::Priority::DEFAULT)
                        .await
                    else {
                        break;
                    };
                    if msg_err.is_some() || msg_read != len {
                        break;
                    }

                    if let Ok(event) = ServoEvent::decode_from_slice(&msg_buf)
                        && event_sender.send(event).await.is_err()
                    {
                        break;
                    }
                }
            }
        ));

        Self {
            frame_sender,
            event_receiver,
            subprocess,
        }
    }

    fn send_action(&self, action: ServoAction) {
        let len = action.encoded_len();
        let mut framed = Vec::with_capacity(4 + len);
        framed.extend_from_slice(&(len as u32).to_le_bytes());
        action
            .encode(&mut framed)
            .expect("encoding into a Vec cannot fail");

        let _ = self.frame_sender.try_send(framed);
    }

    pub fn event_receiver(&self) -> async_channel::Receiver<ServoEvent> {
        self.event_receiver.clone()
    }

    pub fn load_url(&self, url: &str) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::LoadUrl(crate::proto_ipc::LoadUrl {
                url: url.to_string(),
            })),
        });
    }

    pub fn load_html(&self, html: &str, base_url: Option<&str>) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::LoadHtml(crate::proto_ipc::LoadHtml {
                html: html.to_string(),
                base_url: base_url.unwrap_or_default().to_string(),
            })),
        });
    }

    pub fn reload(&self) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::Reload(true)),
        });
    }

    pub fn go_back(&self) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::GoBack(true)),
        });
    }

    pub fn go_forward(&self) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::GoForward(true)),
        });
    }

    pub fn resize(&self, width: u32, height: u32) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::Resize(crate::proto_ipc::Resize {
                width,
                height,
            })),
        });
    }

    pub fn motion(&self, x: f64, y: f64) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::Motion(crate::proto_ipc::Motion {
                x,
                y,
            })),
        });
    }

    pub fn button_press(&self, button: u32, x: f64, y: f64) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::ButtonPress(
                crate::proto_ipc::ButtonPress { button, x, y },
            )),
        });
    }

    pub fn button_release(&self, button: u32, x: f64, y: f64) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::ButtonRelease(
                crate::proto_ipc::ButtonRelease { button, x, y },
            )),
        });
    }

    fn convert_location(location: KeyLocation) -> crate::proto_ipc::Location {
        match location {
            KeyLocation::Standard => crate::proto_ipc::Location::Standard,
            KeyLocation::Left => crate::proto_ipc::Location::Left,
            KeyLocation::Right => crate::proto_ipc::Location::Right,
            KeyLocation::Numpad => crate::proto_ipc::Location::Numpad,
        }
    }

    pub fn key_press(
        &self,
        key: String,
        is_character: bool,
        location: KeyLocation,
        key_code: u32,
        modifiers: u32,
    ) {
        let key_type = if is_character {
            crate::proto_ipc::KeyType::Character
        } else {
            crate::proto_ipc::KeyType::Named
        };
        self.send_action(ServoAction {
            action: Some(servo_action::Action::KeyPress(crate::proto_ipc::KeyPress {
                key,
                key_type: key_type as i32,
                location: Self::convert_location(location) as i32,
                key_code,
                modifiers,
            })),
        });
    }

    pub fn key_release(
        &self,
        key: String,
        is_character: bool,
        location: KeyLocation,
        key_code: u32,
        modifiers: u32,
    ) {
        let key_type = if is_character {
            crate::proto_ipc::KeyType::Character
        } else {
            crate::proto_ipc::KeyType::Named
        };
        self.send_action(ServoAction {
            action: Some(servo_action::Action::KeyRelease(
                crate::proto_ipc::KeyRelease {
                    key,
                    key_type: key_type as i32,
                    location: Self::convert_location(location) as i32,
                    key_code,
                    modifiers,
                },
            )),
        });
    }

    pub fn scroll(&self, dx: f64, dy: f64) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::Scroll(crate::proto_ipc::Scroll {
                dx,
                dy,
            })),
        });
    }

    pub fn touch_begin(&self, x: f64, y: f64) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::TouchBegin(
                crate::proto_ipc::TouchBegin { x, y },
            )),
        });
    }

    pub fn touch_update(&self, x: f64, y: f64) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::TouchUpdate(
                crate::proto_ipc::TouchUpdate { x, y },
            )),
        });
    }

    pub fn touch_end(&self, x: f64, y: f64) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::TouchEnd(crate::proto_ipc::TouchEnd {
                x,
                y,
            })),
        });
    }

    pub fn touch_cancel(&self, x: f64, y: f64) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::TouchCancel(
                crate::proto_ipc::TouchCancel { x, y },
            )),
        });
    }

    pub fn shutdown(&self) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::Shutdown(true)),
        });
    }

    pub fn add_user_script(&self, source: &str) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::AddUserScript(
                crate::proto_ipc::AddUserScript {
                    source: source.to_string(),
                },
            )),
        });
    }

    pub fn add_user_style_sheet(&self, source: &str) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::AddUserStyleSheet(
                crate::proto_ipc::AddUserStyleSheet {
                    source: source.to_string(),
                },
            )),
        });
    }

    pub fn remove_all_user_scripts(&self) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::RemoveAllUserScripts(true)),
        });
    }

    pub fn remove_all_user_style_sheets(&self) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::RemoveAllUserStyleSheets(true)),
        });
    }

    pub fn register_script_message_handler(&self, name: &str) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::RegisterScriptMessageHandler(
                crate::proto_ipc::RegisterScriptMessageHandler {
                    name: name.to_string(),
                },
            )),
        });
    }

    pub fn unregister_script_message_handler(&self, name: &str) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::UnregisterScriptMessageHandler(
                crate::proto_ipc::UnregisterScriptMessageHandler {
                    name: name.to_string(),
                },
            )),
        });
    }

    pub fn evaluate_javascript(&self, source: &str) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::EvaluateJavascript(
                crate::proto_ipc::EvaluateJavascript {
                    source: source.to_string(),
                },
            )),
        });
    }

    pub fn set_zoom_level(&self, level: f64) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::SetZoomLevel(
                crate::proto_ipc::SetZoomLevel { level },
            )),
        });
    }

    pub fn set_hidpi_scale_factor(&self, scale: f32) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::SetHidpiScaleFactor(
                crate::proto_ipc::SetHidpiScaleFactor { scale },
            )),
        });
    }

    pub fn update_adblock_rules(&self, action: &str, rules: Vec<String>) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::UpdateAdblockRules(
                crate::proto_ipc::AdblockRulesUpdate {
                    action: action.to_string(),
                    rules,
                },
            )),
        });
    }

    pub fn set_adblock_level(&self, level: i32) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::SetAdblockLevel(
                crate::proto_ipc::SetAdblockLevel { level },
            )),
        });
    }

    /// Gửi blob adblock đã serialize xuống runner subprocess.
    pub fn set_adblock_blob(&self, blob: Vec<u8>) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::SetAdblockBlob(
                crate::proto_ipc::SetAdblockBlob { blob },
            )),
        });
    }

    pub fn set_theme(&self, dark: bool) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::SetTheme(crate::proto_ipc::SetTheme {
                dark,
            })),
        });
    }

    pub fn set_focused(&self, focused: bool) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::SetFocused(
                crate::proto_ipc::SetFocused { focused },
            )),
        });
    }

    pub fn set_visible(&self, visible: bool) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::SetVisible(
                crate::proto_ipc::SetVisible { visible },
            )),
        });
    }

    pub fn ping(&self) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::Ping(crate::proto_ipc::Ping {})),
        });
    }

    pub fn send_ping_response(&self, request_id: u64, ok: bool) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::Response(
                crate::proto_ipc::ServoResponse {
                    request_id,
                    payload: Some(crate::proto_ipc::servo_response::Payload::Ping(
                        crate::proto_ipc::PingResponse { ok },
                    )),
                },
            )),
        });
    }

    pub fn send_script_dialog_response(&self, request_id: u64, confirmed: bool, value: &str) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::Response(
                crate::proto_ipc::ServoResponse {
                    request_id,
                    payload: Some(crate::proto_ipc::servo_response::Payload::ScriptDialog(
                        crate::proto_ipc::ScriptDialogResponse {
                            confirmed,
                            value: value.to_string(),
                        },
                    )),
                },
            )),
        });
    }

    pub fn send_file_chooser_response(&self, request_id: u64, paths: Vec<String>) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::Response(
                crate::proto_ipc::ServoResponse {
                    request_id,
                    payload: Some(crate::proto_ipc::servo_response::Payload::FileChooser(
                        crate::proto_ipc::FileChooserResponse { paths },
                    )),
                },
            )),
        });
    }

    pub fn send_auth_response(
        &self,
        request_id: u64,
        confirmed: bool,
        username: &str,
        password: &str,
    ) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::Response(
                crate::proto_ipc::ServoResponse {
                    request_id,
                    payload: Some(crate::proto_ipc::servo_response::Payload::Auth(
                        crate::proto_ipc::AuthResponse {
                            confirmed,
                            username: username.to_string(),
                            password: password.to_string(),
                        },
                    )),
                },
            )),
        });
    }

    pub fn send_permission_response(&self, request_id: u64, allow: bool) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::Response(
                crate::proto_ipc::ServoResponse {
                    request_id,
                    payload: Some(crate::proto_ipc::servo_response::Payload::Permission(
                        crate::proto_ipc::PermissionResponse { allow },
                    )),
                },
            )),
        });
    }

    pub fn send_context_menu_response(&self, request_id: u64, selected: bool, index: u32) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::Response(
                crate::proto_ipc::ServoResponse {
                    request_id,
                    payload: Some(crate::proto_ipc::servo_response::Payload::ContextMenu(
                        crate::proto_ipc::ContextMenuResponse { selected, index },
                    )),
                },
            )),
        });
    }

    pub fn send_select_element_response(
        &self,
        request_id: u64,
        confirmed: bool,
        selected_ids: Vec<u32>,
    ) {
        self.send_action(ServoAction {
            action: Some(servo_action::Action::Response(
                crate::proto_ipc::ServoResponse {
                    request_id,
                    payload: Some(crate::proto_ipc::servo_response::Payload::SelectElement(
                        crate::proto_ipc::SelectElementResponse {
                            confirmed,
                            selected_ids,
                        },
                    )),
                },
            )),
        });
    }

    pub fn handle_log_message(&self, level: LogLevel, message: &str) {
        match level {
            LogLevel::Debug => {
                debug!("{}", message);
            }
            LogLevel::Info => {
                info!("{}", message);
            }
            LogLevel::Warn => {
                warn!("{}", message);
            }
            LogLevel::Error => {
                error!("{}", message);
            }
        }
    }
}

impl Drop for ServoRunner {
    fn drop(&mut self) {
        let child_pid = self.subprocess.identifier().map(|s| s.to_string());
        self.shutdown();
        self.frame_sender.close();
        let sub = self.subprocess.clone();
        glib::timeout_add_local_once(Duration::from_millis(300), move || {
            if sub.identifier().is_some() {
                sub.force_exit();
            }
            if let Some(pid) = child_pid {
                for idx in 0..crate::runner::SHM_SLOTS {
                    let path = format!("/dev/shm/kestrel-frame-{pid}-{idx}.raw");
                    let _ = std::fs::remove_file(path);
                }
            }
        });
    }
}
