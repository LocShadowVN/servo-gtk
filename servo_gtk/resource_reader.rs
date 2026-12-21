/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Supplies Servo's built-in resources (HSTS preload list, public suffix list,
//! the debugger script, ...) to the engine.
//!
//! Servo requires a resource reader to be registered before the constellation
//! starts; otherwise it panics with "No resource reader registered". Servo's
//! own `servo-default-resources` crate registers a default reader via
//! `inventory`, but that link-section registration is garbage-collected when
//! the crate is linked through our `staticlib` into `libservo-gtk.so` (nothing
//! references the registration object, so the linker never pulls it in and its
//! constructor never runs). We therefore disable Servo's `baked-in-resources`
//! feature and register our own reader here, from an object that is guaranteed
//! to be linked because the runner references it (see [`ensure_registered`]).
//!
//! The resources are compiled into a GResource bundle at build time (see
//! `build.rs`) and embedded in the binary, so no files need to be installed
//! alongside the library.

use gio::Resource;
use glib::Bytes;
use servo::resources::{Resource as ServoResource, ResourceBytes, ResourceReaderMethods};
use std::path::PathBuf;
use std::sync::Once;

const NET_ERROR_HTML: &[u8] = br#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><title>Unable to Load Page</title>
<style>
  :root { color-scheme: dark light; --bg:#0d0f14; --fg:#eef0f7; --muted:#949ab0; --card:#151821; --border:#262b3a; --accent:#f59e0b; }
  @media (prefers-color-scheme: light) { :root { --bg:#f4f5f8; --fg:#14171f; --muted:#5c6275; --card:#ffffff; --border:#d9dde8; --accent:#d97706; } }
  * { box-sizing:border-box; margin:0; padding:0; }
  body { font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Inter,sans-serif; background:var(--bg); color:var(--fg); min-height:100vh; display:flex; align-items:center; justify-content:center; padding:24px; }
  .card { max-width:520px; width:100%; background:var(--card); border:1px solid var(--border); border-radius:16px; padding:32px; }
  .badge { display:inline-block; font-size:11px; font-weight:700; text-transform:uppercase; letter-spacing:0.8px; color:var(--accent); margin-bottom:10px; }
  h1 { font-size:22px; font-weight:700; margin-bottom:10px; letter-spacing:-0.3px; }
  p { font-size:14px; color:var(--muted); line-height:1.6; margin-bottom:16px; }
  .reason { font-family:monospace; font-size:12.5px; background:var(--bg); border:1px solid var(--border); border-radius:8px; padding:10px 12px; color:var(--fg); margin-bottom:20px; word-break:break-word; }
  button { background:var(--accent); color:#0d0f14; border:none; border-radius:8px; padding:9px 18px; font-size:13.5px; font-weight:600; cursor:pointer; }
</style></head>
<body><div class="card">
  <div class="badge">Kestrel Network</div>
  <h1>This site can't be reached</h1>
  <p>Check your internet connection, verify the web address, or try reloading the page.</p>
  <div class="reason">${reason}</div>
  <button onclick="location.reload()">Try Again</button>
</div></body></html>"#;

const BAD_CERT_HTML: &[u8] = br#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><title>Certificate Error</title>
<style>
  :root { color-scheme: dark light; --bg:#0d0f14; --fg:#eef0f7; --muted:#949ab0; --card:#151821; --border:#3b262a; --danger:#ef4444; }
  @media (prefers-color-scheme: light) { :root { --bg:#f4f5f8; --fg:#14171f; --muted:#5c6275; --card:#ffffff; --border:#f1c5c5; --danger:#dc2626; } }
  * { box-sizing:border-box; margin:0; padding:0; }
  body { font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Inter,sans-serif; background:var(--bg); color:var(--fg); min-height:100vh; display:flex; align-items:center; justify-content:center; padding:24px; }
  .card { max-width:520px; width:100%; background:var(--card); border:1px solid var(--border); border-radius:16px; padding:32px; }
  .badge { display:inline-block; font-size:11px; font-weight:700; text-transform:uppercase; letter-spacing:0.8px; color:var(--danger); margin-bottom:10px; }
  h1 { font-size:22px; font-weight:700; margin-bottom:10px; }
  p { font-size:14px; color:var(--muted); line-height:1.6; margin-bottom:16px; }
  .reason { font-family:monospace; font-size:12.5px; background:var(--bg); border:1px solid var(--border); border-radius:8px; padding:10px 12px; color:var(--fg); word-break:break-word; }
</style></head>
<body><div class="card">
  <div class="badge">Security Warning</div>
  <h1>Your connection is not private</h1>
  <p>Kestrel blocked this page because its TLS/SSL certificate could not be verified.</p>
  <div class="reason">${reason}</div>
</div></body></html>"#;

const CRASH_HTML: &[u8] = br#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><title>Tab Crashed</title>
<style>
  :root { color-scheme: dark light; --bg:#0d0f14; --fg:#eef0f7; --muted:#949ab0; --card:#151821; --border:#262b3a; --accent:#f59e0b; }
  @media (prefers-color-scheme: light) { :root { --bg:#f4f5f8; --fg:#14171f; --muted:#5c6275; --card:#ffffff; --border:#d9dde8; --accent:#d97706; } }
  * { box-sizing:border-box; margin:0; padding:0; }
  body { font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Inter,sans-serif; background:var(--bg); color:var(--fg); min-height:100vh; display:flex; align-items:center; justify-content:center; padding:24px; }
  .card { max-width:560px; width:100%; background:var(--card); border:1px solid var(--border); border-radius:16px; padding:32px; }
  h1 { font-size:22px; font-weight:700; margin-bottom:10px; }
  p { font-size:14px; color:var(--muted); line-height:1.6; margin-bottom:14px; }
  pre { font-family:monospace; font-size:12px; background:var(--bg); border:1px solid var(--border); border-radius:8px; padding:12px; overflow:auto; max-height:220px; margin-bottom:18px; }
  button { background:var(--accent); color:#0d0f14; border:none; border-radius:8px; padding:9px 18px; font-size:13.5px; font-weight:600; cursor:pointer; }
</style></head>
<body><div class="card">
  <h1>Something went wrong displaying this page</h1>
  <p>The page renderer encountered an unexpected error. Reloading usually recovers the tab.</p>
  <pre>${details}</pre>
  <button onclick="location.reload()">Reload Tab</button>
</div></body></html>"#;

struct ResourceReaderInstance;

unsafe impl Send for ResourceReaderInstance {}
unsafe impl Sync for ResourceReaderInstance {}

static RESOURCE_READER: ResourceReaderInstance = ResourceReaderInstance;

// Register our reader with Servo. This is a link-time (`inventory`) submission;
// it takes effect as long as this object is linked into the final artifact,
// which [`ensure_registered`] guarantees.
servo::submit_resource_reader!(&RESOURCE_READER);

/// Force this module (and thus the `submit_resource_reader!` registration above)
/// to be linked into the final artifact, and register the GResource bundle with
/// GIO so the reader can serve it.
///
/// The runner calls this before starting Servo. The reference to
/// [`RESOURCE_READER`] prevents the linker from garbage-collecting the
/// registration when servo-gtk is linked as a static library into
/// `libservo-gtk.so`.
pub(crate) fn ensure_registered() {
    static REGISTER_GRESOURCE: Once = Once::new();
    REGISTER_GRESOURCE.call_once(|| {
        let resource_data = include_bytes!(concat!(env!("OUT_DIR"), "/resources.gresource"));
        let bytes = Bytes::from_static(resource_data);
        let resource = Resource::from_data(&bytes).expect("Failed to load gresource");
        gio::resources_register(&resource);
    });
    // Touch the static so the registration object cannot be dropped.
    std::hint::black_box(&RESOURCE_READER);
}

impl ResourceReaderMethods for ResourceReaderInstance {
    fn read(&self, res: ServoResource) -> ResourceBytes {
        let path = format!("/com/servo-gtk/{}", res.filename());

        if let Ok(bytes) = gio::resources_lookup_data(&path, gio::ResourceLookupFlags::NONE) {
            return ResourceBytes::from_vec(bytes.to_vec());
        }

        match res {
            ServoResource::NetErrorHTML => ResourceBytes::from_static(NET_ERROR_HTML),
            ServoResource::BadCertHTML => ResourceBytes::from_static(BAD_CERT_HTML),
            ServoResource::CrashHTML => ResourceBytes::from_static(CRASH_HTML),
            _ => ResourceBytes::from_static(b""),
        }
    }

    fn sandbox_access_files(&self) -> Vec<PathBuf> {
        vec![]
    }

    fn sandbox_access_files_dirs(&self) -> Vec<PathBuf> {
        vec![]
    }
}
