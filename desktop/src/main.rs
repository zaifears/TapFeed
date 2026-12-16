// TapFeed (formerly Tapo-Viewer): Tauri 2 shell, libmpv video, pytapo through a bundled Python helper.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod applog;
mod config;
mod creds;
mod detections;
mod helper;
mod mpv;
mod remux;
mod runtime;
mod update;
mod video_host;

use helper::{Helper, HelperError};
use mpv::Mpv;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use tauri_plugin_window_state::StateFlags;

// ---------------------------------------------------------------------------
// state
// ---------------------------------------------------------------------------

struct Session {
    host: String,
    live_host: String,
    cache_key: String,
    username: String,
    password: String,
}

#[derive(Clone, PartialEq)]
enum Media {
    None,
    Live,
    Clip(String),
}

#[derive(Clone, Serialize)]
struct Download {
    key: String,
    /// view: into the cache for watching | save: into the downloads folder
    kind: String,
    start: i64,
    end: i64,
    path: String,
    /// queued | downloading | done | failed | cancelled
    state: String,
    progress: f64,
    error: Option<HelperError>,
}

struct App {
    helper: Helper,
    pytapo: Mutex<String>,
    session: Mutex<Option<Session>>,
    player: Mutex<Option<Arc<Mpv>>>,
    player_error: Mutex<Option<String>>,
    host_hwnd: Mutex<Option<isize>>,
    media: Mutex<Media>,
    /// Live view was stopped for a download; resume it when the queue is empty.
    live_paused: Mutex<bool>,
    sound: Mutex<Sound>,
    downloads: Mutex<Vec<Download>>,
    wake: tokio::sync::Notify,
    detections: Mutex<Option<(String, u64, Arc<Vec<detections::Marker>>)>>,
    overlay: Mutex<String>,
}

type Res<T> = Result<T, HelperError>;

fn err(code: &str, msg: impl Into<String>) -> HelperError {
    HelperError::new(code, msg)
}

const SHORT: Duration = Duration::from_secs(60);
/// Two login attempts at most; a reachable camera answers well within this.
const CONNECT: Duration = Duration::from_secs(40);
const LONG: Duration = Duration::from_secs(4 * 60 * 60);
const CACHE_LIMIT: u64 = 1024 * 1024 * 1024;

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// Percent-encode everything outside RFC 3986 "unreserved" (for RTSP user/password).
fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn clip_key(start: i64, end: i64) -> String {
    format!("{start}-{end}")
}

/// `tapo_YYYYMMDD_HHMMSS_HHMMSS.ts`, local time, the naming the Python app used.
fn clip_base(start: i64, end: i64) -> String {
    use chrono::{Local, TimeZone};
    let s = Local.timestamp_opt(start, 0).single().unwrap_or_default();
    let e = Local.timestamp_opt(end, 0).single().unwrap_or_default();
    format!("tapo_{}_{}_{}", s.format("%Y%m%d"), s.format("%H%M%S"), e.format("%H%M%S"))
}

/// What a finished download can be, best first: .mkv (the camera's sound made playable,
/// see remux.rs), .ts (straight from the camera), .mp4 (from the Python app).
const CLIP_EXTS: [&str; 3] = ["mkv", "ts", "mp4"];

/// An existing download of this clip.
/// A `.part` file next to it means the download never finished.
fn existing_file(dir: &Path, start: i64, end: i64) -> Option<PathBuf> {
    let base = clip_base(start, end);
    CLIP_EXTS.iter().map(|x| dir.join(format!("{base}.{x}"))).find(|p| {
        p.metadata().map(|m| m.len() > 1024).unwrap_or(false) && !part_marker(p).exists()
    })
}

/// File names and sizes in `dir`, read once so a day of clips needs no file check each.
fn dir_index(dir: &Path) -> std::collections::HashMap<String, u64> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Default::default() };
    entries
        .flatten()
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e.metadata().ok()?.len())))
        .collect()
}

/// `existing_file`, looked up in a `dir_index` of `dir`.
fn indexed_file(dir: &Path, index: &std::collections::HashMap<String, u64>, start: i64, end: i64) -> Option<PathBuf> {
    let base = clip_base(start, end);
    CLIP_EXTS
        .iter()
        .map(|x| format!("{base}.{x}"))
        .find(|n| index.get(n).is_some_and(|&len| len > 1024) && !index.contains_key(&format!("{n}.part")))
        .map(|n| dir.join(n))
}

use runtime::part_marker;

/// A recording's file now: a .ts converted since the page learnt its path is a .mkv.
fn current_file(path: &str) -> PathBuf {
    let p = PathBuf::from(path);
    if !p.exists() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("ts")) {
        let mkv = p.with_extension("mkv");
        if mkv.exists() {
            return mkv;
        }
    }
    p
}

/// Rewrites a finished camera recording as .mkv so its sound plays (see remux.rs).
/// The new file, or None when not needed or not possible (the .ts is then kept as it is).
/// The .ts itself stays: delete it with `remove_soon` once nothing reads it.
fn convert_clip(ts: &Path) -> Option<PathBuf> {
    if part_marker(ts).exists() || !remux::needs_remux(ts) {
        return None;
    }
    let mkv = ts.with_extension("mkv");
    // Written under the unfinished-download name, so a crash leaves nothing that looks done.
    let tmp = part_marker(&mkv);
    let name = ts.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let began = std::time::Instant::now();
    let done = remux::ts_to_mkv(ts, &tmp).and_then(|r| {
        std::fs::rename(&tmp, &mkv).map_err(|e| format!("rename: {e}"))?;
        Ok(r)
    });
    match done {
        Ok(r) => {
            applog::write(&format!(
                "{name}: sound made playable ({:.0} s of sound, {} pictures) in {:.1} s",
                r.audio_seconds,
                r.video_frames,
                began.elapsed().as_secs_f64()
            ));
            Some(mkv)
        }
        Err(e) => {
            applog::write(&format!("{name}: sound left as recorded: {e}"));
            let _ = std::fs::remove_file(&tmp);
            None
        }
    }
}

/// Delete a file the player may still be letting go of, without waiting for it.
fn remove_soon(path: PathBuf) {
    std::thread::spawn(move || {
        for _ in 0..50 {
            if std::fs::remove_file(&path).is_ok() || !path.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        applog::write(&format!("could not remove {} (in use)", path.display()));
    });
}

/// A clip that was playing from `old` (started while it downloaded) carries on from
/// `new` at the same point, now with its sound.
fn switch_playback(app: &App, old: &str, new: &Path) {
    let mut media = app.media.lock().unwrap();
    if *media != Media::Clip(old.to_string()) {
        return;
    }
    let Ok(p) = player(app) else { return };
    let new = new.to_string_lossy().to_string();
    let start = p.get("time-pos").map(|t| format!("start={t}")).unwrap_or_default();
    // The growing .ts played without sound (see play_file).
    let _ = p.set("aid", "auto");
    match p.command(&["loadfile", &new, "replace", "-1", &start]) {
        Ok(()) => *media = Media::Clip(new),
        Err(e) => applog::write(&format!("could not carry on in the converted clip: {e}")),
    }
}

fn signed_in_host(app: &App) -> Res<String> {
    app.session.lock().unwrap().as_ref().map(|s| s.cache_key.clone())
        .ok_or_else(|| err("ERR_NOT_CONNECTED", "not signed in"))
}

fn cached_clips(host: &str) -> PathBuf {
    runtime::camera_cache_dir(host).join("clips")
}

fn player(app: &App) -> Res<Arc<Mpv>> {
    app.player.lock().unwrap().clone().ok_or_else(|| {
        let detail = app.player_error.lock().unwrap().clone().unwrap_or_else(|| "starting".into());
        err("ERR_PLAYER_STARTING", detail)
    })
}

#[cfg(target_os = "windows")]
fn shell_open(target: &str, args: Option<&str>) {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let w = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (verb, file) = (w("open"), w(target));
    let params = args.map(w);
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Start a helper program and reap it when it exits, so none is left as a zombie.
#[cfg(not(target_os = "windows"))]
fn spawn_reaped(mut cmd: std::process::Command) {
    if let Ok(mut child) = cmd.spawn() {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

#[cfg(target_os = "macos")]
fn shell_open(target: &str, args: Option<&str>) {
    let mut cmd = std::process::Command::new("open");
    if let Some(flag) = args {
        cmd.arg(flag);
    }
    spawn_reaped({
        cmd.arg(target);
        cmd
    });
}

/// Set when TapFeed itself forced `GDK_BACKEND=x11`, so programs it starts do not inherit it.
#[cfg(target_os = "linux")]
static FORCED_X11: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn shell_open(target: &str, _args: Option<&str>) {
    let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(target);
    #[cfg(target_os = "linux")]
    if FORCED_X11.load(std::sync::atomic::Ordering::Relaxed) {
        cmd.env_remove("GDK_BACKEND");
    }
    spawn_reaped(cmd);
}

fn emit_downloads(handle: &AppHandle) {
    let app = handle.state::<App>();
    let list = app.downloads.lock().unwrap().clone();
    let _ = handle.emit("downloads", list);
}

/// Accept a bare IP or host name; reject URLs, ports and spaces.
fn clean_host(host: &str) -> Res<String> {
    let h = host.trim();
    let ok = !h.is_empty()
        && h.len() <= 253
        && h.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    if ok { Ok(h.to_string()) } else { Err(err("ERR_BAD_HOST", h)) }
}

/// Is a TCP port open? Quick, so a wrong address fails in seconds, not minutes.
fn port_open(host: &str, port: u16, timeout: Duration) -> bool {
    use std::net::{TcpStream, ToSocketAddrs};
    let Ok(addrs) = (host, port).to_socket_addrs() else { return false };
    addrs.into_iter().any(|a| TcpStream::connect_timeout(&a, timeout).is_ok())
}

async fn probe(host: String) -> (bool, bool) {
    let h2 = host.clone();
    let t = Duration::from_millis(2500);
    let control = tauri::async_runtime::spawn_blocking(move || port_open(&host, 443, t));
    let video = tauri::async_runtime::spawn_blocking(move || port_open(&h2, 554, t));
    (control.await.unwrap_or(false), video.await.unwrap_or(false))
}

/// The Test button: can this PC reach a camera at that address?
#[tauri::command]
async fn test_camera(host: String) -> Res<Value> {
    let host = clean_host(&host)?;
    let (control, video) = probe(host).await;
    Ok(json!({ "control": control, "video": video }))
}

// ---------------------------------------------------------------------------
// app, settings, login
// ---------------------------------------------------------------------------

#[tauri::command]
async fn app_info(app: State<'_, App>) -> Result<Value, ()> {
    if app.pytapo.lock().unwrap().is_empty() {
        if let Ok(v) = app.helper.call("hello", json!({}), SHORT).await {
            *app.pytapo.lock().unwrap() = v["pytapo"].as_str().unwrap_or_default().to_string();
        }
    }
    let libmpv = app.player.lock().unwrap().as_ref().and_then(|p| p.get("mpv-version"));
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "pytapo": *app.pytapo.lock().unwrap(),
        "libmpv": libmpv.map(|v| v.trim_start_matches("mpv ").to_string()),
        "dataDir": runtime::data_dir(),
        "logsDir": runtime::logs_dir(),
    }))
}

#[tauri::command]
fn settings_get() -> Map<String, Value> {
    config::load()
}

#[tauri::command]
fn settings_set(patch: Map<String, Value>) -> Res<Map<String, Value>> {
    let allowed = [
        "language", "check_updates", "skipped_version", "live_stream_quality",
        "live_stream_muted", "live_stream_volume", "talk_mic_id", "show_detection_boxes",
    ];
    let clean: Map<String, Value> = patch.into_iter().filter(|(k, _)| allowed.contains(&k.as_str())).collect();
    config::update(&clean).map_err(|e| err("ERR_SETTINGS", e))
}

/// Choose the download folder after checking it can be written to.
#[tauri::command]
fn set_output_dir(path: String) -> Res<Map<String, Value>> {
    let dir = PathBuf::from(&path);
    std::fs::create_dir_all(&dir).map_err(|e| err("ERR_STORAGE_PERM", e.to_string()))?;
    let probe = dir.join(".tapfeed-write-test");
    std::fs::write(&probe, b"ok").map_err(|e| err("ERR_STORAGE_PERM", e.to_string()))?;
    let _ = std::fs::remove_file(probe);
    let mut patch = Map::new();
    patch.insert("output_dir".into(), json!(path));
    config::update(&patch).map_err(|e| err("ERR_SETTINGS", e))
}

#[tauri::command]
fn saved_login() -> Value {
    let cfg = config::load();
    let host = config::get_str(&cfg, "host");
    let user = config::get_str(&cfg, "username");
    let remember = cfg.get("save_credentials").and_then(Value::as_bool).unwrap_or(false);
    // Saved passwords never go to the page; it only learns that they exist.
    let (mut has_pw, mut has_cloud) = (false, false);
    if remember && !host.is_empty() && !user.is_empty() {
        has_pw = creds::load(&creds::account("camera", &host, &user)).is_some();
        has_cloud = creds::load(&creds::account("cloud", &host, &user)).is_some();
    }
    json!({ "host": host, "username": user, "remember": remember, "hasPassword": has_pw, "hasCloudPassword": has_cloud })
}

#[tauri::command]
async fn connect(
    app: State<'_, App>,
    host: String,
    username: String,
    password: String,
    cloud_password: Option<String>,
    remember: bool,
) -> Res<Value> {
    let host = clean_host(&host)?;
    let username = username.trim().to_string();
    // An empty field means "use the password saved on this PC", if there is one.
    let password = if password.is_empty() {
        creds::load(&creds::account("camera", &host, &username))
            .ok_or_else(|| err("ERR_INPUT", "password missing"))?
    } else {
        password
    };
    let cloud = match cloud_password {
        Some(c) if c.is_empty() => creds::load(&creds::account("cloud", &host, &username)),
        other => other,
    };
    // Fail fast on a wrong address instead of waiting out pytapo's retries.
    let (control, _video) = probe(host.clone()).await;
    if !control {
        return Err(err("ERR_CAMERA_UNREACHABLE", format!("nothing answered on {host}:443")));
    }
    let cfg = config::load();
    let same_camera = config::get_str(&cfg, "host") == host && config::get_str(&cfg, "username") == username;
    let prefer = if same_camera { config::get_str(&cfg, "login_method") } else { String::new() };

    let info = app
        .helper
        .call(
            "connect",
            json!({ "host": host, "username": username, "password": password,
                    "cloud_password": cloud, "prefer": prefer }),
            CONNECT,
        )
        .await?;
    applog::write(&format!("signed in to {host} using the {} login", info["login"].as_str().unwrap_or("?")));

    let mut patch = Map::new();
    patch.insert("host".into(), json!(host));
    patch.insert("username".into(), json!(username));
    patch.insert("save_credentials".into(), json!(remember));
    patch.insert("login_method".into(), info["login"].clone());
    let _ = config::update(&patch);

    let (cam_acc, cloud_acc) = (creds::account("camera", &host, &username), creds::account("cloud", &host, &username));
    let mut warning = None;
    if remember {
        let saved = creds::save(&cam_acc, &password).and_then(|_| match &cloud {
            Some(c) => creds::save(&cloud_acc, c),
            None => {
                creds::remove(&cloud_acc);
                Ok(())
            }
        });
        if let Err(e) = saved {
            applog::write(&format!("could not save password: {e}"));
            warning = Some("ERR_CREDENTIAL_STORE");
        }
    } else {
        creds::remove(&cam_acc);
        creds::remove(&cloud_acc);
    }

    let is_hub = info["is_hub"].as_bool().unwrap_or(false);
    let child_id = info["child_id"].as_str().unwrap_or("").to_string();
    let child_ip = info["child_ip"].as_str().unwrap_or("").to_string();
    let (live_host, live_supported) = if is_hub {
        if !child_ip.is_empty() {
            let (_, child_video) = probe(child_ip.clone()).await;
            (child_ip, child_video)
        } else {
            (host.clone(), false)
        }
    } else {
        (host.clone(), true)
    };
    let cache_key = if !child_id.is_empty() {
        format!("{host}_{child_id}")
    } else {
        host.clone()
    };

    *app.session.lock().unwrap() = Some(Session {
        host,
        live_host,
        cache_key,
        username,
        password,
    });
    let mut out = info;
    out["warning"] = json!(warning);
    out["liveSupported"] = json!(live_supported);
    Ok(out)
}

#[tauri::command]
async fn select_child(handle: AppHandle, app: State<'_, App>, child_id: String) -> Res<Value> {
    let base_host = app
        .session
        .lock()
        .unwrap()
        .as_ref()
        .map(|s| s.host.clone())
        .ok_or_else(|| err("ERR_NOT_CONNECTED", "not signed in"))?;
    if let Ok(p) = player(&app) {
        let _ = p.command(&["stop"]);
    }
    *app.media.lock().unwrap() = Media::None;
    *app.live_paused.lock().unwrap() = false;
    stop_sound(&app);
    let _ = &handle;

    let mut info = app
        .helper
        .call("select_child", json!({ "child_id": child_id }), CONNECT)
        .await?;
    let child_ip = info["child_ip"].as_str().unwrap_or("").to_string();
    let (live_host, live_supported) = if !child_ip.is_empty() {
        let (_, child_video) = probe(child_ip.clone()).await;
        (child_ip, child_video)
    } else {
        (base_host.clone(), false)
    };
    if let Some(s) = app.session.lock().unwrap().as_mut() {
        s.live_host = live_host;
        s.cache_key = format!("{base_host}_{child_id}");
    }
    info["liveSupported"] = json!(live_supported);
    Ok(info)
}

#[tauri::command]
async fn disconnect(handle: AppHandle, app: State<'_, App>) -> Res<()> {
    end_session(&handle, &app);
    let _ = app.helper.call("disconnect", json!({}), SHORT).await;
    Ok(())
}

/// Restarts the camera. It drops off the network for about a minute, so the
/// session ends here too and the user signs in again afterwards.
#[tauri::command]
async fn reboot_camera(handle: AppHandle, app: State<'_, App>) -> Res<()> {
    if app.session.lock().unwrap().is_none() {
        return Err(err("ERR_NOT_CONNECTED", "not signed in"));
    }
    app.helper.call("reboot", json!({}), SHORT).await?;
    applog::write("camera restart requested");
    end_session(&handle, &app);
    Ok(())
}

/// Stops playback and queued downloads and forgets the session.
fn end_session(handle: &AppHandle, app: &App) {
    if let Ok(p) = player(app) {
        let _ = p.command(&["stop"]);
    }
    *app.media.lock().unwrap() = Media::None;
    *app.live_paused.lock().unwrap() = false;
    *app.session.lock().unwrap() = None;
    stop_sound(app);
    {
        let mut list = app.downloads.lock().unwrap();
        for d in list.iter_mut().filter(|d| d.state == "queued") {
            d.state = "cancelled".into();
        }
    }
    app.helper.send("cancel");
    emit_downloads(handle);
}

// ---------------------------------------------------------------------------
// recordings
// ---------------------------------------------------------------------------

#[tauri::command]
async fn recording_dates(app: State<'_, App>) -> Res<Value> {
    app.helper.call("recording_dates", json!({}), SHORT).await
}

#[tauri::command]
async fn list_recordings(app: State<'_, App>, date: String) -> Res<Vec<Value>> {
    let raw = app.helper.call("list_recordings", json!({ "date": date }), SHORT).await?;
    let dir = config::output_dir();
    let cache = cached_clips(&signed_in_host(&app)?);
    let (dir_files, cache_files) = (dir_index(&dir), dir_index(&cache));
    let downloads = app.downloads.lock().unwrap().clone();
    Ok(raw
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|c| {
            let (s, e) = (c["start"].as_i64().unwrap_or(0), c["end"].as_i64().unwrap_or(0));
            let key = clip_key(s, e);
            let dl = downloads.iter().rev().find(|d| d.key == key);
            json!({
                "key": key, "start": s, "end": e, "motion": c["motion"], "types": c["types"],
                "file": indexed_file(&dir, &dir_files, s, e),
                "cache": indexed_file(&cache, &cache_files, s, e),
                "download": dl.map(|d| json!({"state": d.state, "progress": d.progress})),
            })
        })
        .collect())
}

/// Data URLs, null where the camera has no image.
#[tauri::command]
async fn clip_thumbnails(app: State<'_, App>, starts: Vec<i64>) -> Res<Value> {
    let dir = runtime::camera_cache_dir(&signed_in_host(&app)?).join("thumbs");
    app.helper.call("thumbnails", json!({ "starts": starts, "dir": dir }), SHORT).await
}

#[tauri::command]
async fn sd_info(app: State<'_, App>) -> Res<Value> {
    app.helper.call("sd_info", json!({}), SHORT).await
}

#[tauri::command]
async fn privacy_info(app: State<'_, App>) -> Res<Value> {
    app.helper.call("privacy_info", json!({}), SHORT).await
}

#[tauri::command]
async fn set_privacy(app: State<'_, App>, enabled: bool) -> Res<Value> {
    app.helper.call("set_privacy", json!({ "enabled": enabled }), SHORT).await
}

#[tauri::command]
async fn alarm_info(app: State<'_, App>) -> Res<Value> {
    app.helper.call("alarm_info", json!({}), SHORT).await
}

#[tauri::command]
async fn set_alarm(app: State<'_, App>, active: bool) -> Res<Value> {
    app.helper.call("set_alarm", json!({ "active": active }), SHORT).await
}

#[tauri::command]
async fn camera_controls(app: State<'_, App>) -> Res<Value> {
    app.helper.call("camera_controls", json!({}), SHORT).await
}

#[tauri::command]
async fn set_camera_control(app: State<'_, App>, control: String, value: Value) -> Res<Value> {
    app.helper.call("set_camera_control", json!({ "control": control, "value": value }), SHORT).await
}

// ---------------------------------------------------------------------------
// pan / tilt (only when the camera reports a motor)
// ---------------------------------------------------------------------------

const PTZ: Duration = Duration::from_secs(15);

#[tauri::command]
async fn ptz_info(app: State<'_, App>) -> Res<Value> {
    app.helper.call("ptz_info", json!({}), SHORT).await
}

#[tauri::command]
async fn ptz_move(app: State<'_, App>, dx: i32, dy: i32) -> Res<Value> {
    app.helper.call("ptz_move", json!({ "dx": dx.clamp(-30, 30), "dy": dy.clamp(-30, 30) }), PTZ).await
}

#[tauri::command]
async fn ptz_goto(app: State<'_, App>, id: String) -> Res<Value> {
    // Use "preset_id" — Helper::call sets "id" to the JSON-RPC request number.
    app.helper.call("ptz_goto", json!({ "preset_id": id }), PTZ).await
}

#[tauri::command]
async fn ptz_save_preset(app: State<'_, App>, name: String) -> Res<Value> {
    app.helper.call("ptz_save_preset", json!({ "name": name }), PTZ).await
}

#[tauri::command]
async fn ptz_delete_preset(app: State<'_, App>, id: String) -> Res<Value> {
    app.helper.call("ptz_delete_preset", json!({ "preset_id": id }), PTZ).await
}

// ---------------------------------------------------------------------------
// two-way audio (only when the camera reports a speaker at login)
// ---------------------------------------------------------------------------

#[tauri::command]
async fn talk_start(app: State<'_, App>) -> Res<Value> {
    app.helper.call("talk_start", json!({}), PTZ).await
}

#[tauri::command]
fn talk_audio(app: State<'_, App>, data: String) {
    app.helper.send_args("talk_audio", json!({ "data": data }));
}

#[tauri::command]
async fn talk_stop(app: State<'_, App>) -> Res<Value> {
    app.helper.call("talk_stop", json!({}), SHORT).await
}

// ---------------------------------------------------------------------------
// player
// ---------------------------------------------------------------------------

fn window_geo(window: &WebviewWindow) -> Res<video_host::WindowGeo> {
    let scale = window.scale_factor().unwrap_or(1.0);
    let raw = window
        .window_handle()
        .map_err(|e| err("ERR_PLAYER_START", e.to_string()))?
        .as_raw();
    let parent = match raw {
        RawWindowHandle::Win32(h) => h.hwnd.get(),
        RawWindowHandle::AppKit(h) => h.ns_view.as_ptr() as isize,
        RawWindowHandle::Xlib(h) => h.window as isize,
        RawWindowHandle::Xcb(h) => h.window.get() as isize,
        _ => return Err(err("ERR_PLAYER_START", "unsupported window backend (TapFeed needs X11 or XWayland on Linux)")),
    };
    Ok(video_host::WindowGeo { parent, scale })
}

/// Load libmpv and start the player drawing into `hwnd`; keeps it in the app state.
fn start_player(handle: AppHandle, hwnd: isize) -> Res<()> {
    let app = handle.state::<App>();
    let made = runtime::libmpv().and_then(|dll| Mpv::new(&dll, hwnd));
    match made {
        Ok(p) => {
            let cfg = config::load();
            let vol = cfg.get("live_stream_volume").and_then(Value::as_i64).unwrap_or(50);
            let muted = cfg.get("live_stream_muted").and_then(Value::as_bool).unwrap_or(true);
            let _ = p.set("volume", &vol.to_string());
            let _ = p.set("mute", if muted { "yes" } else { "no" });
            // Pointer moves and double-clicks over the picture never reach the page.
            let input = handle.clone();
            p.on_input(move |what| {
                let _ = input.emit("video_input", what);
            });
            let steady = handle.clone();
            std::thread::spawn(move || steady_live(steady));
            *app.player.lock().unwrap() = Some(p);
            Ok(())
        }
        Err(e) => {
            applog::write(&format!("video player failed to start: {e}"));
            *app.player_error.lock().unwrap() = Some(e.clone());
            Err(err("ERR_PLAYER_START", e))
        }
    }
}

#[cfg(target_os = "macos")]
fn on_ui_thread<T: Send + 'static>(
    window: &WebviewWindow,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    extern "C" {
        fn pthread_main_np() -> std::ffi::c_int;
    }
    if unsafe { pthread_main_np() } != 0 {
        return Ok(f());
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    window
        .run_on_main_thread(move || {
            let _ = tx.send(f());
        })
        .map_err(|e| e.to_string())?;
    rx.recv().map_err(|e| e.to_string())
}

/// The page reports where the video box is (physical pixels).
#[tauri::command]
fn set_video_rect(window: WebviewWindow, app: State<App>, x: i32, y: i32, w: i32, h: i32) -> Res<()> {
    let geo = window_geo(&window)?;
    let mut host = app.host_hwnd.lock().unwrap();
    if let Some(hwnd) = *host {
        #[cfg(target_os = "macos")]
        let _ = window.run_on_main_thread(move || video_host::place(hwnd, geo, x, y, w, h));
        #[cfg(not(target_os = "macos"))]
        video_host::place(hwnd, geo, x, y, w, h);
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    let hwnd = on_ui_thread(&window, move || video_host::create(geo, x, y, w, h))
        .map_err(|e| err("ERR_PLAYER_START", e))?
        .map_err(|e| err("ERR_PLAYER_START", e))?;
    #[cfg(not(target_os = "macos"))]
    let hwnd = video_host::create(geo, x, y, w, h).map_err(|e| err("ERR_PLAYER_START", e))?;
    *host = Some(hwnd);
    drop(host);
    let handle = window.app_handle().clone();
    // mpv's Cocoa video output waits on the main thread, and this command runs on it:
    // starting the player here would deadlock, so macOS starts it from a worker thread.
    // The page already waits for the player to become ready.
    #[cfg(target_os = "macos")]
    {
        std::thread::spawn(move || {
            let _ = start_player(handle, hwnd);
        });
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    start_player(handle, hwnd)
}

/// Hide the native video window while another page or a dialog is showing.
#[tauri::command]
fn set_video_visible(window: WebviewWindow, app: State<App>, visible: bool) {
    #[cfg(not(target_os = "macos"))]
    let _ = &window;
    if let Some(hwnd) = *app.host_hwnd.lock().unwrap() {
        #[cfg(target_os = "macos")]
        let _ = window.run_on_main_thread(move || video_host::show(hwnd, visible));
        #[cfg(not(target_os = "macos"))]
        video_host::show(hwnd, visible);
    }
}

/// Muted live view (the default): video only, played on its own timestamps from a small
/// buffer. Measured on a C320WS: the camera's RTP timestamps are clean and frames come
/// every ~75 ms, but each keyframe (~190 KB) arrives ~180 ms late, every few seconds.
/// - `allowed_media_types=video`: with audio set up too, ffmpeg re-times both streams
///   from the camera's sync reports, which stepped the video back ~0.35 s every second.
///   With one stream it keeps the camera's own timestamps.
/// - Playback waits for ~0.3 s of video before starting, so a late keyframe is absorbed
///   instead of showing as a hitch. `steady_live` keeps that buffer from growing.
const STEADY_TUNING: &[(&str, &str)] = &[
    ("untimed", "no"),
    ("video-latency-hacks", "yes"),
    ("video-sync", "desync"),
    ("aid", "no"),
    ("framedrop", "no"),
    ("speed", "1"),
    ("cache", "yes"),
    ("cache-pause", "yes"),
    ("cache-pause-initial", "yes"),
    ("cache-pause-wait", "0.3"),
    ("demuxer-lavf-o", "fflags=+nobuffer,allowed_media_types=video"),
    ("demuxer-lavf-analyzeduration", "0.5"),
    ("demuxer-lavf-probe-info", "nostreams"),
    // mpv's minimum; 0 is rejected and left the clip value (512 KB) in place.
    ("demuxer-lavf-probesize", "32"),
];

/// Live sound: a second player with no picture plays only the audio stream, on its own
/// connection, so each stream keeps its clean timestamps (see above) and the picture
/// stays on the steady setup whether the sound is on or off. Same small buffer.
/// It connects to the SD stream with its picture set up too (`vid=no` drops the
/// picture): asked for audio alone, the camera describes it but never sends any.
const SOUND_TUNING: &[(&str, &str)] = &[
    ("untimed", "no"),
    ("speed", "1"),
    ("cache", "yes"),
    ("cache-pause", "yes"),
    ("cache-pause-initial", "yes"),
    ("cache-pause-wait", "0.3"),
    ("demuxer-lavf-o", "fflags=+nobuffer"),
    ("demuxer-lavf-analyzeduration", "0.5"),
    ("demuxer-lavf-probe-info", "nostreams"),
    ("demuxer-lavf-probesize", "32"),
];

/// Recorded clips: normal playback with exact audio sync and seeking.
const CLIP_TUNING: &[(&str, &str)] = &[
    ("untimed", "no"),
    ("video-latency-hacks", "no"),
    ("video-sync", "audio"),
    ("aid", "auto"),
    ("framedrop", "vo"),
    ("speed", "1"),
    ("cache", "auto"),
    ("cache-pause-initial", "no"),
    ("cache-pause-wait", "1"),
    ("demuxer-readahead-secs", "1"),
    ("demuxer-lavf-o", ""),
    ("demuxer-lavf-analyzeduration", "0"),
    ("demuxer-lavf-probe-info", "auto"),
    // ffmpeg cannot identify the camera's audio (0x90) and would read 5 MB (~20 s) first.
    ("demuxer-lavf-probesize", "524288"),
];

fn tune(p: &Mpv, settings: &[(&str, &str)]) {
    for (k, v) in settings {
        if let Err(e) = p.set(k, v) {
            applog::write(&format!("player setting {k}={v} not applied: {e}"));
        }
    }
}

#[tauri::command]
fn start_live(app: State<App>, quality: String) -> Res<()> {
    *app.live_paused.lock().unwrap() = false;
    load_live(&app, &quality)
}

fn live_url(app: &App, quality: &str) -> Res<String> {
    let s = app.session.lock().unwrap();
    let s = s.as_ref().ok_or_else(|| err("ERR_NOT_CONNECTED", "not signed in"))?;
    let stream = if quality == "SD" { 2 } else { 1 };
    Ok(format!("rtsp://{}:{}@{}:554/stream{stream}", enc(&s.username), enc(&s.password), s.live_host))
}

fn load_live(app: &App, quality: &str) -> Res<()> {
    let p = player(app)?;
    let url = live_url(app, quality)?;
    let mut patch = Map::new();
    patch.insert("live_stream_quality".into(), json!(quality));
    let _ = config::update(&patch);
    p.clear_log();
    p.set("pause", "no").map_err(|e| err("ERR_PLAYBACK", e))?;
    tune(&p, STEADY_TUNING);
    p.command(&["loadfile", &url])
        .map_err(|e| err("ERR_LIVE_REJECTED", e))?;
    *app.media.lock().unwrap() = Media::Live;
    sync_sound(app, true);
    Ok(())
}

/// The picture-less player for live sound, made the first time sound is turned on.
#[derive(Default)]
struct Sound {
    player: Option<Arc<Mpv>>,
    /// Asked to play live sound (and not stopped since).
    on: bool,
    /// After a failed connection, wait before trying again.
    retry_at: Option<std::time::Instant>,
    /// libmpv could not make a second player; live view stays silent.
    broken: bool,
    /// When the current connection was opened, to notice one that never starts playing.
    started_at: Option<std::time::Instant>,
    /// The SD stream sent no sound: use the picture's stream from then on.
    sd_silent: bool,
}

/// Connected this long and still no sound playing: reconnect instead of staying silent.
const SOUND_START_LIMIT: Duration = Duration::from_secs(10);

/// Wait between reconnect attempts for live sound, and for a dropped live picture.
const SOUND_RETRY: Duration = Duration::from_secs(10);

/// Start or stop live sound to match the picture: on while live view plays unmuted.
/// `restart` reconnects it, used when the picture reconnects.
fn sync_sound(app: &App, restart: bool) {
    let Ok(p) = player(app) else { return };
    let wanted = *app.media.lock().unwrap() == Media::Live
        && p.get("pause").as_deref() != Some("yes")
        && p.get("mute").as_deref() != Some("yes");
    let mut sound = app.sound.lock().unwrap();
    if !wanted {
        if sound.on {
            sound.on = false;
            if let Some(s) = &sound.player {
                let _ = s.command(&["stop"]);
            }
        }
        return;
    }
    if sound.broken || (sound.on && !restart) {
        return;
    }
    if !restart && sound.retry_at.is_some_and(|t| std::time::Instant::now() < t) {
        return;
    }
    if sound.player.is_none() {
        match runtime::libmpv().and_then(|dll| Mpv::new_sound(&dll)) {
            Ok(s) => sound.player = Some(s),
            Err(e) => {
                applog::write(&format!("live sound player failed to start: {e}"));
                sound.broken = true;
                return;
            }
        }
    }
    let Some(s) = sound.player.clone() else { return };
    // SD whatever the picture uses: the same sound with the least picture to throw away.
    let quality = if sound.sd_silent { config::get_str(&config::load(), "live_stream_quality") } else { "SD".into() };
    let Ok(url) = live_url(app, &quality) else { return };
    tune(&s, SOUND_TUNING);
    let _ = s.set("volume", &p.get("volume").unwrap_or_else(|| "50".into()));
    s.clear_log();
    match s.command(&["loadfile", &url]) {
        Ok(()) => {
            sound.on = true;
            sound.retry_at = None;
            sound.started_at = Some(std::time::Instant::now());
        }
        Err(e) => {
            applog::write(&format!("live sound could not start: {e}"));
            sound.retry_at = Some(std::time::Instant::now() + SOUND_RETRY);
        }
    }
}

fn stop_sound(app: &App) {
    let mut sound = app.sound.lock().unwrap();
    sound.on = false;
    if let Some(s) = &sound.player {
        let _ = s.command(&["stop"]);
    }
}

/// Seconds of video buffered ahead; muted live view aims for about 0.3-0.5 s.
const STEADY_HIGH: f64 = 0.6;
const STEADY_LOW: f64 = 0.4;
/// More than this behind (after a long Wi-Fi stall or a pause): reconnect at "now".
const STEADY_RELOAD: f64 = 5.0;

/// Playback speed for the buffered amount: catch up gently when a stall left a backlog
/// or the camera's clock runs a little fast, back to normal once near the target.
fn catch_up_speed(ahead: f64, current: f64) -> f64 {
    if ahead > 2.0 {
        1.4
    } else if ahead > 1.0 {
        1.15
    } else if ahead > STEADY_HIGH {
        1.05
    } else if ahead < STEADY_LOW {
        1.0
    } else {
        current
    }
}

/// Seconds buffered ahead, while `p` is playing (not paused or refilling).
fn buffered(p: &Mpv) -> Option<f64> {
    if p.get("pause").as_deref() == Some("yes") || p.get("paused-for-cache").as_deref() == Some("yes") {
        return None;
    }
    p.get("demuxer-cache-duration").and_then(|v| v.parse::<f64>().ok())
}

/// Keeps live sound from drifting behind real time, like the picture below, and
/// retries it after a dropped connection.
fn steady_sound(app: &App, speed: &mut f64) {
    let s = {
        let mut sound = app.sound.lock().unwrap();
        let Some(s) = sound.player.clone().filter(|_| sound.on) else {
            *speed = 1.0;
            return;
        };
        let state = s.last_event.lock().unwrap().clone();
        // Playing means a sound output is open; none long after connecting means
        // no audio is arriving (the camera can accept a connection and send nothing).
        let silent = s.get("current-ao").is_none()
            && sound.started_at.is_some_and(|t| t.elapsed() >= SOUND_START_LIMIT);
        if state.state == "error" || state.state == "ended" || silent {
            let why = if silent {
                sound.sd_silent = true;
                "no audio arriving".into()
            } else {
                state.error.unwrap_or_else(|| "connection closed".into())
            };
            let detail = s.log.lock().unwrap().back().cloned().unwrap_or_default();
            applog::write(&format!("live sound stopped ({why}) {detail}; trying again in 10 s"));
            sound.on = false;
            sound.retry_at = Some(std::time::Instant::now() + SOUND_RETRY);
            *speed = 1.0;
            return;
        }
        s
    };
    let Some(ahead) = buffered(&s) else { return };
    if ahead > STEADY_RELOAD {
        applog::write(&format!("live sound was {ahead:.1} s behind; reconnecting"));
        sync_sound(app, true);
        *speed = 1.0;
        return;
    }
    let next = catch_up_speed(ahead, *speed);
    if next != *speed {
        *speed = next;
        let _ = s.set("speed", &next.to_string());
    }
}

/// Live sound's buffer for the once-a-minute log line.
fn sound_note(app: &App, speed: f64) -> String {
    let sound = app.sound.lock().unwrap();
    match sound.player.as_ref().filter(|_| sound.on) {
        Some(s) => {
            let g = |k: &str| s.get(k).unwrap_or_else(|| "-".into());
            format!(
                "; sound buffer {} s, speed {speed}, codec {}, at {} s, waiting {}, idle {}, output {}, volume {}, mute {}",
                g("demuxer-cache-duration"),
                g("audio-codec-name"),
                g("time-pos"),
                g("paused-for-cache"),
                g("core-idle"),
                g("current-ao"),
                g("volume"),
                g("mute"),
            )
        }
        None => String::new(),
    }
}

/// Keeps live view from drifting behind real time, and its sound in step with it.
fn steady_live(handle: AppHandle) {
    let mut speed = 1.0;
    let mut sound_speed = 1.0;
    // First note after 15 s, then every minute.
    let mut last_note = std::time::Instant::now() - Duration::from_secs(45);
    let mut worst: f64 = 0.0;
    let mut last_reopen: Option<std::time::Instant> = None;
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let app = handle.state::<App>();
        let Ok(p) = player(&app) else { continue };
        sync_sound(&app, false);
        steady_sound(&app, &mut sound_speed);
        let live = *app.media.lock().unwrap() == Media::Live;
        // keep-open holds a dropped stream on its last frame, paused, with no error
        // shown: reconnect (at most every 10 s, so a camera that is gone shows its error).
        if live && p.get("eof-reached").as_deref() == Some("yes") {
            if last_reopen.is_none_or(|t| t.elapsed() >= SOUND_RETRY) {
                last_reopen = Some(std::time::Instant::now());
                applog::write("live view connection closed; reconnecting");
                let quality = config::get_str(&config::load(), "live_stream_quality");
                if let Err(e) = load_live(&app, &quality) {
                    applog::write(&format!("could not reconnect live view: {} {}", e.code, e.message));
                }
                speed = 1.0;
            }
            continue;
        }
        let Some(ahead) = buffered(&p).filter(|_| live) else {
            if speed != 1.0 && live {
                speed = 1.0;
                let _ = p.set("speed", "1");
            }
            continue;
        };
        if ahead > STEADY_RELOAD {
            applog::write(&format!("live view was {ahead:.1} s behind; reconnecting"));
            let quality = config::get_str(&config::load(), "live_stream_quality");
            if let Err(e) = load_live(&app, &quality) {
                applog::write(&format!("could not reconnect live view: {} {}", e.code, e.message));
            }
            speed = 1.0;
            continue;
        }
        worst = worst.max(ahead);
        let next = catch_up_speed(ahead, speed);
        if next != speed {
            speed = next;
            let _ = p.set("speed", &speed.to_string());
        }
        if last_note.elapsed() >= Duration::from_secs(60) {
            applog::write(&format!(
                "live buffer {ahead:.2} s (most in the last minute {worst:.2} s), speed {speed}{}",
                sound_note(&app, sound_speed)
            ));
            last_note = std::time::Instant::now();
            worst = 0.0;
        }
    }
}

/// MPEG-TS stream types the player can decode as audio.
const TS_AUDIO_OK: &[u8] = &[0x03, 0x04, 0x0F, 0x11, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x8A];
/// Tapo recordings carry G.711 under these private types (0x91 seen: 16 kHz mu-law).
const TS_AUDIO_TAPO: &[u8] = &[0x90, 0x91];

/// False when a recording's only audio is the camera's G.711, which ffmpeg cannot
/// decode in MPEG-TS. Anything unexpected (not TS, no table found yet) counts as playable.
fn ts_audio_playable(path: &Path) -> bool {
    use std::io::Read;
    let mut head = Vec::new();
    let Ok(f) = std::fs::File::open(path) else { return true };
    if f.take(256 * 1024).read_to_end(&mut head).is_err() {
        return true;
    }
    match ts_stream_types(&head) {
        Some(types) => {
            let tapo = types.iter().any(|t| TS_AUDIO_TAPO.contains(t));
            !tapo || types.iter().any(|t| TS_AUDIO_OK.contains(t))
        }
        None => true,
    }
}

/// Stream types listed in the first program map table of an MPEG-TS start.
fn ts_stream_types(data: &[u8]) -> Option<Vec<u8>> {
    let mut pmt_pid = None;
    for p in data.as_chunks::<188>().0 {
        if p[0] != 0x47 || p[1] & 0x40 == 0 {
            continue;
        }
        let pid = u16::from(p[1] & 0x1F) << 8 | u16::from(p[2]);
        let afc = (p[3] >> 4) & 3;
        if afc & 1 == 0 {
            continue;
        }
        let mut i = 4;
        if afc & 2 != 0 {
            i += 1 + usize::from(p[4]);
        }
        // Skip the pointer field to the section.
        let s = p.get(i + 1 + usize::from(*p.get(i)?)..)?;
        if pid == 0 && pmt_pid.is_none() && s.len() >= 12 && s[0] == 0 {
            pmt_pid = Some(u16::from(s[10] & 0x1F) << 8 | u16::from(s[11]));
        } else if Some(pid) == pmt_pid && s.len() >= 12 && s[0] == 2 {
            let end = (3 + (usize::from(s[1] & 0x0F) << 8 | usize::from(s[2]))).saturating_sub(4).min(s.len());
            let mut j = 12 + (usize::from(s[10] & 0x0F) << 8 | usize::from(s[11]));
            let mut types = Vec::new();
            while j + 5 <= end {
                types.push(s[j]);
                j += 5 + (usize::from(s[j + 3] & 0x0F) << 8 | usize::from(s[j + 4]));
            }
            return Some(types);
        }
    }
    None
}

/// `growing`: still downloading; mpv keeps reading as it grows.
#[tauri::command]
async fn play_file(app: State<'_, App>, path: String, growing: Option<bool>) -> Res<()> {
    let mut file = current_file(&path);
    if !file.exists() {
        return Err(err("ERR_FILE_MISSING", path));
    }
    // A recording from before sound conversion: convert it now (well under a second).
    let mut old = None;
    if growing != Some(true) {
        let ts = file.clone();
        if let Ok(Some(mkv)) = tauri::async_runtime::spawn_blocking(move || convert_clip(&ts)).await {
            old = Some(std::mem::replace(&mut file, mkv));
        }
    }
    let path = file.to_string_lossy().to_string();
    let p = player(&app)?;
    p.clear_log();
    p.set("pause", "no").map_err(|e| err("ERR_PLAYBACK", e))?;
    tune(&p, CLIP_TUNING);
    if !ts_audio_playable(Path::new(&path)) {
        // ffmpeg reads the camera's G.711 as MP3 (its PES id says MPEG audio), every
        // packet fails, and a clip still downloading froze on its first frame waiting
        // for audio. Play the picture alone.
        let _ = p.set("aid", "no");
    }
    let url = if growing == Some(true) { format!("appending://{path}") } else { path.clone() };
    p.command(&["loadfile", &url]).map_err(|e| err("ERR_PLAYBACK_OPEN", e))?;
    *app.live_paused.lock().unwrap() = false;
    *app.media.lock().unwrap() = Media::Clip(path);
    stop_sound(&app);
    if let Some(old) = old {
        remove_soon(old);
    }
    Ok(())
}

#[tauri::command]
async fn clip_detections(
    app: State<'_, App>,
    path: String,
    style: Option<std::collections::HashMap<String, (String, String)>>,
) -> Res<String> {
    if *app.media.lock().unwrap() != Media::Clip(path.clone()) {
        return Ok(String::new());
    }
    let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let cached = app
        .detections
        .lock()
        .unwrap()
        .as_ref()
        .filter(|c| c.0 == path && c.1 == len)
        .map(|c| c.2.clone());
    let markers = match cached {
        Some(m) => m,
        None => {
            let file = PathBuf::from(&path);
            let m = Arc::new(
                tauri::async_runtime::spawn_blocking(move || detections::scan(&file))
                    .await
                    .unwrap_or_default(),
            );
            *app.detections.lock().unwrap() = Some((path.clone(), len, m.clone()));
            m
        }
    };
    let p = player(&app)?;
    let Some(style) = style else {
        let _ = p.set("sub-visibility", "no");
        return Ok(detections::spans(&markers));
    };
    let dim = |k: &str| p.get(k).and_then(|v| v.parse::<u32>().ok()).filter(|&v| v > 0);
    if let (Some(w), Some(h)) = (dim("width"), dim("height")) {
        let mut style_pairs: Vec<(&String, &(String, String))> = style.iter().collect();
        style_pairs.sort_by(|a, b| a.0.cmp(b.0));
        let style_sig: String = style_pairs
            .iter()
            .map(|(k, (lbl, col))| format!("{k}:{lbl}:{col};"))
            .collect();
        let key = format!("{path}|{len}|{w}x{h}|{style_sig}");
        let loaded = p.get("sid").is_some_and(|s| s.parse::<u32>().is_ok());
        let needs_update = !loaded || *app.overlay.lock().unwrap() != key;
        if needs_update {
            let file = std::env::temp_dir().join(format!("tapfeed-boxes-{}.ass", std::process::id()));
            let text = detections::ass(&markers, w, h, |t| style.get(&t.to_string()).cloned());
            if std::fs::write(&file, text).is_ok() {
                let file = file.to_string_lossy().to_string();
                let r = if loaded {
                    p.command(&["sub-reload"])
                } else {
                    p.command(&["sub-add", &file, "select"])
                };
                match r {
                    Ok(()) => *app.overlay.lock().unwrap() = key,
                    Err(e) => applog::write(&format!("detection boxes not shown: {e}")),
                }
            }
        }
        let _ = p.set("sub-visibility", "yes");
    }
    Ok(detections::spans(&markers))
}

#[tauri::command]
fn player_control(handle: AppHandle, app: State<App>, action: String, value: Option<String>) -> Res<()> {
    let p = player(&app)?;
    let r = match action.as_str() {
        "stop" => {
            let was = std::mem::replace(&mut *app.media.lock().unwrap(), Media::None);
            *app.live_paused.lock().unwrap() = false;
            let r = p.command(&["stop"]);
            stop_sound(&app);
            // Stopping a clip that is still loading for watching cancels its download.
            if let Media::Clip(path) = was {
                cancel_view(&app, &path);
                emit_downloads(&handle);
            }
            r
        }
        "pause" => {
            let r = p.command(&["cycle", "pause"]);
            sync_sound(&app, false);
            r
        }
        "seek" => p.command(&["seek", value.as_deref().unwrap_or("10"), "relative"]),
        "seek_to" => p.command(&["seek", value.as_deref().unwrap_or("0"), "absolute"]),
        "mute" => {
            let r = p.command(&["cycle", "mute"]);
            let muted = p.get("mute").as_deref() == Some("yes");
            // Live sound has its own player: start or stop it, the picture plays on.
            sync_sound(&app, false);
            let mut patch = Map::new();
            patch.insert("live_stream_muted".into(), json!(muted));
            let _ = config::update(&patch);
            r
        }
        "volume" => {
            let v: i64 = value.as_deref().unwrap_or("50").parse().unwrap_or(50).clamp(0, 100);
            let mut patch = Map::new();
            patch.insert("live_stream_volume".into(), json!(v));
            let _ = config::update(&patch);
            if let Some(s) = &app.sound.lock().unwrap().player {
                let _ = s.set("volume", &v.to_string());
            }
            p.set("volume", &v.to_string())
        }
        // Full screen: mpv hides the pointer over the picture after the same idle time
        // as the page hides the controls.
        "fullscreen" => p.set("cursor-autohide", if value.as_deref() == Some("on") { "2500" } else { "no" }),
        other => return Err(err("ERR_INPUT", format!("unknown action {other}"))),
    };
    r.map_err(|e| err("ERR_PLAYBACK", e))
}

/// Save the current frame as a PNG in the downloads folder.
#[tauri::command]
fn take_screenshot(app: State<App>) -> Res<String> {
    let p = player(&app)?;
    if *app.media.lock().unwrap() == Media::None {
        return Err(err("ERR_NOTHING_PLAYING", "nothing is playing"));
    }
    let dir = config::output_dir();
    std::fs::create_dir_all(&dir).map_err(|e| err("ERR_STORAGE_PERM", e.to_string()))?;
    let name = format!("tapo_snapshot_{}.png", chrono::Local::now().format("%Y%m%d_%H%M%S"));
    let path = dir.join(name).to_string_lossy().to_string();
    p.command(&["screenshot-to-file", &path, "video"]).map_err(|e| err("ERR_SCREENSHOT", e))?;
    Ok(path)
}

/// Open a downloaded recording in the PC's default video app.
#[tauri::command]
async fn open_external(path: String) -> Res<()> {
    open_path(path).await
}

/// Map libmpv/ffmpeg wording to an error code the UI explains.
fn classify(problems: &[String], live: bool) -> &'static str {
    let all = problems.join(" ").to_lowercase();
    if all.contains("401") || all.contains("unauthorized") {
        "ERR_RTSP_AUTH"
    } else if all.contains("timed out") || all.contains("timeout") {
        "ERR_CAMERA_TIMEOUT"
    } else if all.contains("refused") {
        "ERR_RTSP_REFUSED"
    } else if all.contains("unreachable") || all.contains("no route") {
        "ERR_CAMERA_UNREACHABLE"
    } else if live {
        "ERR_LIVE_REJECTED"
    } else {
        "ERR_PLAYBACK_OPEN"
    }
}

#[tauri::command]
fn player_status(app: State<App>) -> Value {
    let Ok(p) = player(&app) else {
        let failed = app.player_error.lock().unwrap().is_some();
        return json!({ "ready": false, "failed": failed });
    };
    let media = app.media.lock().unwrap().clone();
    let ev = p.last_event.lock().unwrap().clone();
    let problems: Vec<String> = p.log.lock().unwrap().iter().cloned().collect();
    let live = media == Media::Live;
    let num = |k: &str| p.get(k).and_then(|v| v.parse::<f64>().ok());
    json!({
        "ready": true,
        "livePaused": *app.live_paused.lock().unwrap(),
        "mode": match &media { Media::None => "none", Media::Live => "live", Media::Clip(_) => "clip" },
        "path": match &media { Media::Clip(p) => Some(p.clone()), _ => None },
        "state": ev.state,
        "error": ev.error.as_ref().map(|_| classify(&problems, live)),
        "detail": ev.error.map(|e| format!("{e}. {}", problems.join(" | "))),
        "position": num("time-pos"),
        "duration": num("duration"),
        "paused": p.get("pause").as_deref() == Some("yes"),
        "buffering": p.get("paused-for-cache").as_deref() == Some("yes"),
        "muted": p.get("mute").as_deref() == Some("yes"),
        "volume": num("volume"),
        "width": num("width"),
        "height": num("height"),
    })
}

// ---------------------------------------------------------------------------
// downloads
// ---------------------------------------------------------------------------

fn active(d: &Download) -> bool {
    d.state == "queued" || d.state == "downloading"
}

/// Views go ahead of waiting saves.
fn enqueue(handle: &AppHandle, app: &App, kind: &str, start: i64, end: i64, path: PathBuf) -> Download {
    let item = add_job(&mut app.downloads.lock().unwrap(), kind, start, end, path.to_string_lossy().to_string());
    app.wake.notify_one();
    emit_downloads(handle);
    item
}

// ---------------------------------------------------------------------------
// download list: plain functions so the queue rules can be tested
// ---------------------------------------------------------------------------

/// Queue a job, or return the one already queued/running for this clip and kind.
fn add_job(list: &mut Vec<Download>, kind: &str, start: i64, end: i64, path: String) -> Download {
    let key = clip_key(start, end);
    if let Some(d) = list.iter().find(|d| d.key == key && d.kind == kind && active(d)) {
        return d.clone();
    }
    list.retain(|d| !(d.key == key && d.kind == kind));
    let item = Download {
        key, kind: kind.into(), start, end, path,
        state: "queued".into(),
        progress: 0.0,
        error: None,
    };
    let at = if kind == "view" { list.iter().position(|d| d.state == "queued").unwrap_or(list.len()) } else { list.len() };
    list.insert(at, item.clone());
    item
}

/// Mark the first queued job as running and return it.
fn take_next(list: &mut [Download]) -> Option<Download> {
    list.iter_mut().find(|d| d.state == "queued").map(|d| {
        d.state = "downloading".into();
        d.clone()
    })
}

/// Record how `job` ended.
fn finish_job(list: &mut [Download], job: &Download, result: &Res<Value>) {
    // Key alone is not enough: a clip can have a watch and a save entry, and
    // marking the wrong one left the other "downloading" forever (and that
    // stale entry then took every later job's progress).
    if let Some(d) = list.iter_mut().find(|d| d.key == job.key && d.kind == job.kind && d.state == "downloading") {
        match result {
            Ok(_) => {
                d.state = "done".into();
                d.progress = 1.0;
            }
            Err(e) if e.code == "ERR_DOWNLOAD_CANCELLED" => d.state = "cancelled".into(),
            Err(e) => {
                applog::write(&format!("download {} failed: {} {}", job.key, e.code, e.message));
                d.state = "failed".into();
                d.error = Some(e.clone());
            }
        }
    }
}

/// Progress from the helper, for the running job. True if something changed.
fn set_progress(list: &mut [Download], p: f64, t: f64) -> bool {
    match list.iter_mut().find(|d| d.state == "downloading") {
        Some(d) if t > 0.0 => {
            d.progress = (p / t).clamp(0.0, 0.99);
            true
        }
        _ => false,
    }
}

#[tauri::command]
fn queue_download(handle: AppHandle, app: State<App>, start: i64, end: i64) -> Res<Download> {
    let path = config::output_dir().join(format!("{}.ts", clip_base(start, end)));
    Ok(enqueue(&handle, &app, "save", start, end, path))
}

/// Plays from the cache, fetching the clip into it first if needed.
#[tauri::command]
fn view_clip(handle: AppHandle, app: State<App>, start: i64, end: i64) -> Res<Value> {
    let dir = cached_clips(&signed_in_host(&app)?);
    if let Some(p) = existing_file(&dir, start, end) {
        // The cache trims least recently watched first.
        let _ = std::fs::File::options().write(true).open(&p).and_then(|f| f.set_modified(std::time::SystemTime::now()));
        return Ok(json!({ "path": p, "ready": true }));
    }
    let key = clip_key(start, end);
    // One view at a time.
    let mut stop_running = false;
    for d in app.downloads.lock().unwrap().iter_mut().filter(|d| d.kind == "view" && d.key != key) {
        match d.state.as_str() {
            "queued" => d.state = "cancelled".into(),
            "downloading" => stop_running = true,
            _ => {}
        }
    }
    if stop_running {
        app.helper.send("cancel");
    }
    let item = enqueue(&handle, &app, "view", start, end, dir.join(format!("{}.ts", clip_base(start, end))));
    Ok(json!({ "path": item.path, "ready": false }))
}

#[tauri::command]
fn cache_size() -> u64 {
    runtime::dir_size(&runtime::cache_dir())
}

/// Empty the cache; a file in use stays until the next start.
#[tauri::command]
fn clear_cache() -> u64 {
    runtime::clear_dir(&runtime::cache_dir());
    runtime::dir_size(&runtime::cache_dir())
}

#[tauri::command]
/// `kind`: "save" (default) or "view", a clip still loading for watching.
fn cancel_download(handle: AppHandle, app: State<App>, key: String, kind: Option<String>) {
    let kind = kind.unwrap_or_else(|| "save".into());
    let mut running = false;
    {
        let mut list = app.downloads.lock().unwrap();
        if let Some(d) = list.iter_mut().find(|d| d.key == key && d.kind == kind && active(d)) {
            match d.state.as_str() {
                "queued" => d.state = "cancelled".into(),
                "downloading" => running = true,
                _ => {}
            }
        }
    }
    applog::write(&format!("download {key}: cancel requested (running: {running})"));
    if running {
        app.helper.send("cancel");
    }
    emit_downloads(&handle);
}

/// Cancel the watch download writing `path`, if one is queued or running.
fn cancel_view(app: &App, path: &str) {
    let mut running = false;
    for d in app.downloads.lock().unwrap().iter_mut().filter(|d| d.kind == "view" && d.path == path) {
        match d.state.as_str() {
            "queued" => d.state = "cancelled".into(),
            "downloading" => running = true,
            _ => {}
        }
    }
    if running {
        applog::write(&format!("watch download of {path} cancelled by stop"));
        app.helper.send("cancel");
    }
}

#[tauri::command]
fn downloads(app: State<App>) -> Vec<Download> {
    app.downloads.lock().unwrap().clone()
}

#[tauri::command]
fn clear_finished_downloads(handle: AppHandle, app: State<App>) {
    app.downloads.lock().unwrap().retain(|d| d.state == "queued" || d.state == "downloading");
    emit_downloads(&handle);
}

/// One download at a time: the camera serves a single recording stream.
async fn download_worker(handle: AppHandle) {
    loop {
        let next = take_next(&mut handle.state::<App>().downloads.lock().unwrap());
        let Some(job) = next else {
            resume_live(&handle);
            handle.state::<App>().wake.notified().await;
            continue;
        };
        pause_live(&handle);
        emit_downloads(&handle);

        let result = fetch(&handle, &job).await;
        let failed = result.is_err();
        // Where it ended up: a save copied from the cache keeps the cached file's type.
        let mut path = result.as_ref().ok().and_then(|v| v["path"].as_str()).map(String::from).unwrap_or(job.path.clone());
        if !failed {
            let ts = PathBuf::from(&path);
            if let Ok(Some(mkv)) = tauri::async_runtime::spawn_blocking(move || convert_clip(&ts)).await {
                switch_playback(&handle.state::<App>(), &path, &mkv);
                remove_soon(PathBuf::from(&path));
                path = mkv.to_string_lossy().to_string();
            }
        }
        {
            let app = handle.state::<App>();
            let mut list = app.downloads.lock().unwrap();
            finish_job(&mut list, &job, &result);
            if let Some(d) = list.iter_mut().find(|d| d.key == job.key && d.kind == job.kind && d.state == "done") {
                d.path = path;
            }
        }
        if failed {
            discard_partial(&handle, &job.path);
        } else if job.kind == "view" {
            runtime::trim_cache(CACHE_LIMIT, false);
        }
        emit_downloads(&handle);
    }
}

/// Saving a watched clip copies it from the cache.
async fn fetch(handle: &AppHandle, job: &Download) -> Res<Value> {
    let app = handle.state::<App>();
    if job.kind == "save" {
        if let Some(cached) = signed_in_host(&app).ok().and_then(|h| existing_file(&cached_clips(&h), job.start, job.end)) {
            let dest = Path::new(&job.path).with_extension(cached.extension().unwrap_or_default());
            return tauri::async_runtime::spawn_blocking(move || std::fs::copy(cached, &dest).map(|bytes| (bytes, dest)))
                .await
                .map_err(|e| err("ERR_DOWNLOAD_FAILED", e.to_string()))?
                .map(|(bytes, dest)| json!({ "bytes": bytes, "path": dest }))
                .map_err(|e| err("ERR_STORAGE_PERM", e.to_string()));
        }
    }
    app.helper
        .call("download", json!({ "start": job.start, "end": job.end, "path": job.path }), LONG)
        .await
}

/// The camera is too slow to serve live view and a download at once.
fn pause_live(handle: &AppHandle) {
    let app = handle.state::<App>();
    let mut media = app.media.lock().unwrap();
    if *media == Media::Live {
        if let Ok(p) = player(&app) {
            let _ = p.command(&["stop"]);
        }
        *media = Media::None;
        *app.live_paused.lock().unwrap() = true;
        stop_sound(&app);
    }
}

fn resume_live(handle: &AppHandle) {
    let app = handle.state::<App>();
    if std::mem::take(&mut *app.live_paused.lock().unwrap()) && *app.media.lock().unwrap() == Media::None {
        let quality = config::get_str(&config::load(), "live_stream_quality");
        if let Err(e) = load_live(&app, &quality) {
            applog::write(&format!("could not resume live view: {} {}", e.code, e.message));
        }
    }
}

/// Delete an unfinished download, stopping its playback first.
fn discard_partial(handle: &AppHandle, path: &str) {
    let app = handle.state::<App>();
    let mut media = app.media.lock().unwrap();
    if *media == Media::Clip(path.to_string()) {
        if let Ok(p) = player(&app) {
            let _ = p.command(&["stop"]);
        }
        *media = Media::None;
    }
    drop(media);
    let path = Path::new(path);
    // mpv may still hold the file; a leftover keeps its .part marker.
    for _ in 0..10 {
        if std::fs::remove_file(path).is_ok() || !path.exists() {
            let _ = std::fs::remove_file(part_marker(path));
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn on_helper_event(handle: &AppHandle, ev: Value) {
    if ev["event"] == "talk_stopped" {
        let _ = handle.emit("talk_stopped", ev);
        return;
    }
    if ev["event"] == "thumbnail" {
        let _ = handle.emit("thumbnail", ev);
        return;
    }
    if ev["event"] != "download_progress" {
        return;
    }
    let (p, t) = (ev["progress"].as_f64().unwrap_or(0.0), ev["total"].as_f64().unwrap_or(0.0));
    let changed = set_progress(&mut handle.state::<App>().downloads.lock().unwrap(), p, t);
    if changed {
        emit_downloads(handle);
    }
}

// ---------------------------------------------------------------------------
// files, links, updates, languages, logging
// ---------------------------------------------------------------------------

#[tauri::command]
async fn open_path(path: String) -> Res<()> {
    let mut file = current_file(&path);
    if !file.exists() {
        return Err(err("ERR_FILE_MISSING", path));
    }
    // Recordings only: downloads and the watch cache. Never a program.
    if !inside(&file, &[config::output_dir(), runtime::cache_dir()]) {
        applog::write("open refused: not a TapFeed recording");
        return Err(err("ERR_INPUT", "not a TapFeed recording"));
    }
    // Other players cannot play the camera's sound either: convert first.
    let ts = file.clone();
    if let Ok(Some(mkv)) = tauri::async_runtime::spawn_blocking(move || convert_clip(&ts)).await {
        // The in-app player may still be showing the .ts: it goes once it is let go.
        remove_soon(std::mem::replace(&mut file, mkv));
    }
    shell_open(&file.to_string_lossy(), None);
    Ok(())
}

#[tauri::command]
fn reveal_path(path: String) {
    let path = current_file(&path).to_string_lossy().to_string();
    let downloads = config::output_dir();
    if Path::new(&path) == downloads {
        let _ = std::fs::create_dir_all(&downloads);
    }
    // Downloads, or the app's own data (logs, settings, cache).
    if !inside(Path::new(&path), &[downloads, runtime::data_dir()]) {
        applog::write("show in folder refused: outside TapFeed folders");
        return;
    }
    if Path::new(&path).is_file() {
        #[cfg(target_os = "windows")]
        shell_open("explorer.exe", Some(&format!("/select,\"{path}\"")));
        #[cfg(target_os = "macos")]
        shell_open(&path, Some("-R"));
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let parent = Path::new(&path).parent().unwrap_or_else(|| Path::new(&path));
            shell_open(&parent.to_string_lossy(), None);
        }
    } else {
        shell_open(&path, None);
    }
}

#[tauri::command]
fn output_dir() -> String {
    config::output_dir().to_string_lossy().to_string()
}

/// Pages the app may open: exact host, then a path that is the prefix or below it.
const LINKS: &[(&str, &str)] = &[
    ("github.com", "/zaifears/tapo-viewer"),
    ("github.com", "/zaifears/TapFeed"),
    ("github.com", "/zaifears/tapfeed"),
    ("github.com", "/JurajNyiri/pytapo"),
    ("mpv.io", ""),
    ("www.videolan.org", "/vlc"),
    ("shahoriar.bd", "/thanks"),
];

/// `https://mpv.io.evil.example` or `github.com/zaifears/TapFeedX` must not pass.
fn link_allowed(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let split = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (host, path) = rest.split_at(split);
    if url.chars().any(|c| c.is_whitespace() || c.is_control() || c == '"') {
        return false;
    }
    LINKS.iter().any(|(h, prefix)| {
        host.eq_ignore_ascii_case(h)
            && path.strip_prefix(prefix).is_some_and(|after| {
                after.is_empty() || after.starts_with(['/', '?', '#'])
            })
    })
}

/// True when `path` is inside one of `roots` (both resolved, so `..` and links cannot escape).
fn inside(path: &Path, roots: &[PathBuf]) -> bool {
    let Ok(p) = std::fs::canonicalize(path) else { return false };
    roots.iter().filter_map(|r| std::fs::canonicalize(r).ok()).any(|r| p.starts_with(r))
}

/// Only the project's own pages open from the app.
#[tauri::command]
fn open_link(url: String) -> Res<()> {
    if !link_allowed(&url) {
        return Err(err("ERR_INPUT", "link not allowed"));
    }
    shell_open(&url, None);
    Ok(())
}

#[tauri::command]
async fn check_update(manual: bool) -> Res<Option<update::Release>> {
    let cfg = config::load();
    if !manual && cfg.get("check_updates").and_then(Value::as_bool) == Some(false) {
        return Ok(None);
    }
    let rel = tauri::async_runtime::spawn_blocking(update::latest)
        .await
        .map_err(|e| err("ERR_UPDATE_CHECK", e.to_string()))?
        .map_err(|e| err("ERR_UPDATE_CHECK", e))?;
    Ok(update::policy(rel, manual, &config::get_str(&cfg, "skipped_version")))
}

/// Language files dropped into %LOCALAPPDATA%\TapFeed\locales (no rebuild needed).
#[tauri::command]
fn user_locales() -> Map<String, Value> {
    let mut out = Map::new();
    if let Ok(entries) = std::fs::read_dir(runtime::user_locales_dir()) {
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("json") {
                continue;
            }
            let code = p.file_stem().unwrap_or_default().to_string_lossy().to_string();
            if code.starts_with('_') {
                continue;
            }
            if let Ok(Value::Object(m)) = std::fs::read_to_string(&p).map(|t| serde_json::from_str(&t).unwrap_or(Value::Null)) {
                out.insert(code, Value::Object(m));
            }
        }
    }
    out
}

/// Open the user language folder, with a copy of English to translate.
#[tauri::command]
fn open_locales_folder() {
    let dir = runtime::user_locales_dir();
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join("_template.json"), include_str!("../ui/locales/en.json"));
    shell_open(&dir.to_string_lossy(), None);
}

#[tauri::command]
fn log_line(line: String) {
    applog::write(&line);
}

// ---------------------------------------------------------------------------

fn main() {
    // A crash leaves its reason in app.log (Problems page), not just a vanished window.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        applog::write(&format!("crash in thread {}: {info}", thread.name().unwrap_or("?")));
        default_hook(info);
    }));
    // On Linux, libmpv child-window embedding requires X11 (or XWayland under Wayland),
    // and XInitThreads() must run before GTK opens its display.
    #[cfg(target_os = "linux")]
    {
        // Only when an X server (or XWayland) exists; forcing it without one would stop GTK.
        if std::env::var_os("GDK_BACKEND").is_none() && std::env::var_os("DISPLAY").is_some() {
            std::env::set_var("GDK_BACKEND", "x11");
            FORCED_X11.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        video_host::init_threads();
    }
    // Before anything reads settings: bring them over from the old name once.
    let migration = runtime::migrate_from_tapo_viewer();
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        // The page shows the window itself; fullscreen is not restored.
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(StateFlags::all() - StateFlags::VISIBLE - StateFlags::FULLSCREEN)
                .build(),
        )
        .setup(move |app| {
            let handle = app.handle().clone();
            // Maximized until a window state has been saved.
            let saved = app.path().app_config_dir().map(|d| d.join(tauri_plugin_window_state::DEFAULT_FILENAME).exists());
            if !saved.unwrap_or(false) {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.maximize();
                }
            }
            let h2 = handle.clone();
            let helper = Helper::new(
                Arc::new(move |ev| on_helper_event(&h2, ev)),
                Arc::new(|line: &str| applog::write(line)),
            );
            app.manage(App {
                helper,
                pytapo: Mutex::new(String::new()),
                session: Mutex::new(None),
                player: Mutex::new(None),
                player_error: Mutex::new(None),
                host_hwnd: Mutex::new(None),
                media: Mutex::new(Media::None),
                live_paused: Mutex::new(false),
                detections: Mutex::new(None),
                overlay: Mutex::new(String::new()),
                sound: Mutex::new(Sound::default()),
                downloads: Mutex::new(Vec::new()),
                wake: tokio::sync::Notify::new(),
            });
            applog::write(concat!("TapFeed ", env!("CARGO_PKG_VERSION"), " started"));
            for note in migration.iter() {
                applog::write(&format!("rename carry-over: {note}"));
            }
            // Unpack and start the helper while the user types the password.
            let h3 = handle.clone();
            std::thread::spawn(move || {
                runtime::prune_old_runtimes();
                runtime::prune_old_thumbs();
                runtime::trim_cache(CACHE_LIMIT, true);
                if let Err(e) = runtime::libmpv() {
                    applog::write(&format!("could not unpack libmpv: {e}"));
                }
                h3.state::<App>().helper.warm_up();
            });
            tauri::async_runtime::spawn(download_worker(handle));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            app_info, settings_get, settings_set, set_output_dir, saved_login, connect, select_child, disconnect,
            reboot_camera, recording_dates, list_recordings, clip_thumbnails, view_clip, cache_size, clear_cache, set_video_rect, set_video_visible, clip_detections, start_live,
            play_file, player_control, player_status, queue_download, cancel_download, downloads,
            clear_finished_downloads, open_path, reveal_path, output_dir, open_link, check_update,
            user_locales, open_locales_folder, log_line, test_camera, take_screenshot, open_external,
            ptz_info, ptz_move, ptz_goto, ptz_save_preset, ptz_delete_preset, talk_start, talk_audio, talk_stop, sd_info, privacy_info, set_privacy, alarm_info, set_alarm, camera_controls, set_camera_control
        ])
        .build(tauri::generate_context!())
        .expect("failed to start TapFeed")
        .run(|handle, event| {
            if let tauri::RunEvent::Exit = event {
                handle.state::<App>().helper.shutdown();
            }
        });
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    fn run(list: &mut [Download], result: Res<Value>) -> Download {
        let job = take_next(list).expect("a queued job");
        finish_job(list, &job, &result);
        job
    }
    fn state(list: &[Download], key: &str, kind: &str) -> (String, f64) {
        let d = list.iter().find(|d| d.key == key && d.kind == kind).unwrap();
        (d.state.clone(), d.progress)
    }

    /// PAT + PMT the way a Tapo recording starts: H.264 plus `audio_type` audio.
    fn ts_start(audio_type: u8) -> Vec<u8> {
        let pad = |mut v: Vec<u8>| {
            v.resize(188, 0xFF);
            v
        };
        let pat = pad(vec![0x47, 0x40, 0x00, 0x10, 0, 0x00, 0xB0, 13, 0, 1, 0xC1, 0, 0, 0, 1, 0xE1, 0x00, 1, 2, 3, 4]);
        let mut pmt = vec![0x47, 0x41, 0x00, 0x10, 0, 0x02, 0xB0, 23, 0, 1, 0xC1, 0, 0, 0xE0, 0x44, 0xF0, 0];
        pmt.extend([0x1B, 0xE0, 0x44, 0xF0, 0, audio_type, 0xE0, 0x45, 0xF0, 0, 1, 2, 3, 4]);
        let video = pad(vec![0x47, 0x00, 0x44, 0x10]);
        [video, pat, pad(pmt)].concat()
    }

    #[test]
    fn camera_g711_audio_is_left_out() {
        assert_eq!(ts_stream_types(&ts_start(0x91)), Some(vec![0x1B, 0x91]));
        let dir = std::env::temp_dir().join(format!("tapfeed-ts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let check = |audio: u8| {
            let f = dir.join(format!("{audio:02x}.ts"));
            std::fs::write(&f, ts_start(audio)).unwrap();
            ts_audio_playable(&f)
        };
        assert!(!check(0x91), "Tapo mu-law");
        assert!(!check(0x90), "Tapo A-law");
        assert!(check(0x0F), "AAC plays");
        // Not a recording, or the tables have not arrived yet: let the player decide.
        std::fs::write(dir.join("empty.ts"), b"").unwrap();
        assert!(ts_audio_playable(&dir.join("empty.ts")));
        assert!(ts_audio_playable(&dir.join("missing.ts")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `TAPFEED_CLIP=<a downloaded .ts> cargo test -- --ignored real_clip`
    #[test]
    #[ignore]
    fn real_clip_audio() {
        let path = std::env::var("TAPFEED_CLIP").expect("set TAPFEED_CLIP");
        let head = std::fs::read(&path).unwrap();
        println!("stream types {:x?}", ts_stream_types(&head[..head.len().min(256 * 1024)]));
        println!("audio playable: {}", ts_audio_playable(Path::new(&path)));
    }

    /// The clip list's one-listing lookup finds exactly what `existing_file` finds.
    #[test]
    fn indexed_lookup_matches_file_checks() {
        let dir = std::env::temp_dir().join(format!("tapfeed-index-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let big = vec![0u8; 2048];
        let name = |s: i64, x: &str| dir.join(format!("{}.{x}", clip_base(s, s + 60)));
        std::fs::write(name(1000, "ts"), &big).unwrap(); // finished
        std::fs::write(name(2000, "ts"), &big).unwrap(); // still downloading
        std::fs::write(name(2000, "ts.part"), b"").unwrap();
        std::fs::write(name(3000, "ts"), b"tiny").unwrap(); // empty download
        std::fs::write(name(4000, "mp4"), &big).unwrap(); // from the Python app
        let index = dir_index(&dir);
        for s in [1000, 2000, 3000, 4000, 5000] {
            assert_eq!(indexed_file(&dir, &index, s, s + 60), existing_file(&dir, s, s + 60), "clip {s}");
        }
        assert!(indexed_file(&dir, &index, 1000, 1060).is_some());
        assert!(indexed_file(&dir, &index, 4000, 4060).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_buffer_catches_up_without_hunting() {
        // Near the target: keep whatever speed is running (no flapping each check).
        assert_eq!(catch_up_speed(0.5, 1.0), 1.0);
        assert_eq!(catch_up_speed(0.5, 1.05), 1.05);
        // Backlog: faster the further behind.
        assert_eq!(catch_up_speed(0.8, 1.0), 1.05);
        assert_eq!(catch_up_speed(1.5, 1.0), 1.15);
        assert_eq!(catch_up_speed(3.0, 1.0), 1.4);
        // Caught up: back to normal speed.
        assert_eq!(catch_up_speed(0.3, 1.4), 1.0);
    }

    /// 18 Nov: watch A, download A (copied from the cache), then download B.
    #[test]
    fn only_the_listed_pages_open() {
        for ok in [
            "https://github.com/zaifears/TapFeed",
            "https://github.com/zaifears/TapFeed/releases/tag/v2.2.0",
            "https://mpv.io",
            "https://mpv.io/installation/",
            "https://www.videolan.org/vlc/",
            "https://shahoriar.bd/thanks?from=app",
        ] {
            assert!(link_allowed(ok), "{ok}");
        }
        for bad in [
            "https://mpv.io.evil.example",
            "https://mpv.io@evil.example",
            "https://github.com/zaifears/TapFeedEvil",
            "https://github.com/evil",
            "http://github.com/zaifears/TapFeed",
            "https://github.com.evil.example/zaifears/TapFeed",
            "https://github.com/zaifears/TapFeed\" calc",
            "file:///C:/Windows/System32/calc.exe",
        ] {
            assert!(!link_allowed(bad), "{bad}");
        }
    }

    #[test]
    fn paths_outside_the_roots_are_refused() {
        let root = std::env::temp_dir().join("tapfeed-inside-test");
        let sub = root.join("clips");
        std::fs::create_dir_all(&sub).unwrap();
        let file = sub.join("a.ts");
        std::fs::write(&file, b"x").unwrap();
        let roots = [sub.clone()];
        assert!(inside(&file, &roots));
        assert!(!inside(&sub.join("..").join("clips").join("..").join("other.ts"), &roots));
        assert!(!inside(&root, &roots));
        assert!(!inside(Path::new(r"C:\Windows\System32\calc.exe"), &roots));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn saving_a_watched_clip_finishes_the_save() {
        let mut list = Vec::new();
        let (a, b) = (clip_key(100, 200), clip_key(300, 400));
        add_job(&mut list, "view", 100, 200, "cache/a.ts".into());
        run(&mut list, Ok(json!({})));
        add_job(&mut list, "save", 100, 200, "dl/a.ts".into());
        run(&mut list, Ok(json!({ "bytes": 1 })));
        assert_eq!(state(&list, &a, "save").0, "done", "save of a watched clip stuck");

        add_job(&mut list, "save", 300, 400, "dl/b.ts".into());
        let job = take_next(&mut list).unwrap();
        assert_eq!(job.key, b);
        set_progress(&mut list, 30.0, 100.0);
        assert_eq!(state(&list, &b, "save"), ("downloading".into(), 0.3), "B's progress went elsewhere");
        assert_eq!(state(&list, &a, "save").0, "done");
        finish_job(&mut list, &job, &Ok(json!({})));
        assert!(list.iter().all(|d| d.state == "done"), "a job left running");
    }

    /// Download A first, then watch it: the view must finish too.
    #[test]
    fn watching_a_saved_clip_finishes_the_view() {
        let mut list = Vec::new();
        let a = clip_key(100, 200);
        add_job(&mut list, "save", 100, 200, "dl/a.ts".into());
        run(&mut list, Ok(json!({})));
        add_job(&mut list, "view", 100, 200, "cache/a.ts".into());
        run(&mut list, Ok(json!({})));
        assert_eq!(state(&list, &a, "view").0, "done", "view of a saved clip stuck");
        assert!(take_next(&mut list).is_none());
    }

    /// A failure lands on the job that failed, not its namesake.
    #[test]
    fn failure_marks_the_right_job() {
        let mut list = Vec::new();
        let a = clip_key(100, 200);
        add_job(&mut list, "view", 100, 200, "cache/a.ts".into());
        run(&mut list, Ok(json!({})));
        add_job(&mut list, "save", 100, 200, "dl/a.ts".into());
        run(&mut list, Err(err("ERR_DOWNLOAD_FAILED", "x")));
        assert_eq!(state(&list, &a, "save").0, "failed");
        assert_eq!(state(&list, &a, "view").0, "done");
    }

    /// End-to-end build smoke test: unpacks and boots the frozen pytapo helper
    /// (verifying JSON-RPC "hello") and loads libmpv (verifying C symbols + mpv_initialize).
    #[test]
    #[ignore]
    fn smoke_runtime_stack() {
        tauri::async_runtime::block_on(async {
            let helper = Helper::new(Arc::new(|_| {}), Arc::new(|s| eprintln!("{s}")));
            let res = helper
                .call("hello", json!({}), Duration::from_secs(20))
                .await
                .expect("frozen tapo-helper failed to answer hello");
            let pytapo_ver = res.get("pytapo").and_then(Value::as_str).unwrap_or("");
            assert!(!pytapo_ver.is_empty(), "missing pytapo version in hello: {res}");
            helper.shutdown();

            let mpv_path = runtime::libmpv().expect("failed to locate/unpack libmpv");
            let mpv = Mpv::new_sound(&mpv_path).expect("failed to load/initialize libmpv");
            let mpv_ver = mpv.get("mpv-version").unwrap_or_default();
            assert!(!mpv_ver.is_empty(), "empty mpv-version from {}", mpv_path.display());
            let _ = mpv.command(&["quit"]);
            println!("smoke ok: pytapo={pytapo_ver}, mpv={mpv_ver} ({})", mpv_path.display());
        });
    }
}
