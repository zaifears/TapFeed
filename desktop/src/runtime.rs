//! Paths, and unpacking the parts baked into the exe (libmpv, the pytapo helper).

use std::path::{Path, PathBuf};

#[cfg(target_os = "windows")]
static LIBMPV_ZST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libmpv-2.dll.zst"));
static HELPER_ZST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/tapo-helper.zip.zst"));

const HELPER_BIN: &str = if cfg!(target_os = "windows") { "tapo-helper.exe" } else { "tapo-helper" };

#[cfg(target_os = "windows")]
fn local_app_data() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

#[cfg(target_os = "macos")]
fn local_app_data() -> PathBuf {
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join("Library").join("Application Support"))
        .unwrap_or_else(std::env::temp_dir)
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn local_app_data() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|s| !s.is_empty()) {
        return PathBuf::from(xdg);
    }
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".local").join("share"))
        .unwrap_or_else(std::env::temp_dir)
}

/// `%LOCALAPPDATA%\TapFeed` on Windows, `~/Library/Application Support/TapFeed` on macOS,
/// and `~/.local/share/TapFeed` on Linux.
pub fn data_dir() -> PathBuf {
    let dir = local_app_data().join("TapFeed");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// The folder used under the old name (Tapo-Viewer 1.x in Python, and 2.0 test builds).
pub fn old_data_dir() -> PathBuf {
    local_app_data().join("Tapo-Viewer")
}

/// First start after the rename: copy settings and language files from the old folder.
/// Nothing in the old folder is moved or deleted except our own unpacked runtime cache,
/// so the old app keeps working and downloaded recordings stay exactly where they are.
pub fn migrate_from_tapo_viewer() -> Vec<String> {
    let mut notes = Vec::new();
    let (old, new) = (old_data_dir(), data_dir());
    let new_cfg = new.join("config.json");
    let old_cfg = old.join("config.json");
    if new_cfg.exists() || !old_cfg.exists() {
        return notes;
    }
    let mut cfg = std::fs::read_to_string(&old_cfg)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    // Keep using the folder the recordings are already in.
    let has_dir = cfg.get("output_dir").and_then(|v| v.as_str()).map(|s| !s.trim().is_empty()).unwrap_or(false);
    if !has_dir {
        cfg.insert("output_dir".into(), serde_json::json!(old.join("recordings").to_string_lossy()));
    }
    cfg.insert("migrated_from".into(), serde_json::json!("Tapo-Viewer"));
    match serde_json::to_string_pretty(&serde_json::Value::Object(cfg)) {
        Ok(text) => match write_atomic(&new_cfg, text.as_bytes()) {
            Ok(()) => notes.push(format!("copied settings from {}", old_cfg.display())),
            Err(e) => notes.push(format!("could not copy settings: {e}")),
        },
        Err(e) => notes.push(format!("could not read old settings: {e}")),
    }
    if let Ok(entries) = std::fs::read_dir(old.join("locales")) {
        let target = new.join("locales");
        let _ = std::fs::create_dir_all(&target);
        for e in entries.flatten() {
            let to = target.join(e.file_name());
            if !to.exists() && std::fs::copy(e.path(), &to).is_ok() {
                notes.push(format!("copied language file {}", e.file_name().to_string_lossy()));
            }
        }
    }
    // Unpacked libmpv/helper from 2.0 test builds: a cache, re-created on demand.
    if std::fs::remove_dir_all(old.join("runtime")).is_ok() {
        notes.push("removed the old unpacked runtime cache".into());
    }
    notes
}

pub fn logs_dir() -> PathBuf {
    let d = data_dir().join("logs");
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn default_recordings_dir() -> PathBuf {
    data_dir().join("recordings")
}

pub fn user_locales_dir() -> PathBuf {
    data_dir().join("locales")
}

fn runtime_dir(hash: &str) -> PathBuf {
    data_dir().join("runtime").join(hash)
}

fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = target.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    match std::fs::rename(&tmp, target) {
        Ok(()) => Ok(()),
        Err(_) if target.exists() => {
            let _ = std::fs::remove_file(&tmp);
            Ok(())
        }
        Err(e) => Err(format!("rename {}: {e}", target.display())),
    }
}

/// Unpack libmpv once per version on Windows; locate bundled or system libmpv on macOS/Linux.
#[cfg(target_os = "windows")]
pub fn libmpv() -> Result<PathBuf, String> {
    let dir = runtime_dir(env!("LIBMPV_HASH"));
    let dll = dir.join("libmpv-2.dll");
    if dll.metadata().map(|m| m.len() > 0).unwrap_or(false) {
        return Ok(dll);
    }
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let bytes = zstd::stream::decode_all(LIBMPV_ZST).map_err(|e| e.to_string())?;
    write_atomic(&dll, &bytes)?;
    Ok(dll)
}

#[cfg(target_os = "macos")]
pub fn libmpv() -> Result<PathBuf, String> {
    if let Some(p) = std::env::var_os("TAPFEED_LIBMPV").filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(macos_dir) = exe.parent() {
            let bundled = macos_dir.join("..").join("Frameworks").join("libmpv.2.dylib");
            if bundled.exists() {
                return Ok(bundled);
            }
        }
    }
    for cand in ["/opt/homebrew/lib/libmpv.2.dylib", "/usr/local/lib/libmpv.2.dylib"] {
        let p = Path::new(cand);
        if p.exists() {
            return Ok(p.to_path_buf());
        }
    }
    Ok(PathBuf::from("libmpv.2.dylib"))
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub fn libmpv() -> Result<PathBuf, String> {
    if let Some(p) = std::env::var_os("TAPFEED_LIBMPV").filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            let bundled = bin_dir.join("lib").join("libmpv.so.2");
            if bundled.exists() {
                return Ok(bundled);
            }
        }
    }
    for cand in ["libmpv.so.2", "libmpv.so.1", "libmpv.so"] {
        if unsafe { libloading::Library::new(cand) }.is_ok() {
            return Ok(PathBuf::from(cand));
        }
    }
    Err("libmpv not found (install libmpv2 or mpv from your package manager)".into())
}

#[cfg(unix)]
fn extract_helper_unix<R: std::io::Read + std::io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    dir: &Path,
) -> Result<(), String> {
    use std::io::Read as _;
    use std::os::unix::fs::{symlink, PermissionsExt};

    let mut symlinks: Vec<(PathBuf, String)> = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| format!("zip entry {i}: {e}"))?;
        let Some(rel) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
            continue;
        };
        let out_path = dir.join(&rel);
        if entry.is_symlink() {
            let mut target = String::new();
            entry.read_to_string(&mut target).map_err(|e| format!("read symlink {}: {e}", rel.display()))?;
            symlinks.push((out_path, target));
        } else if entry.is_dir() {
            std::fs::create_dir_all(&out_path).map_err(|e| e.to_string())?;
        } else {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let mut out_file = std::fs::File::create(&out_path).map_err(|e| e.to_string())?;
            std::io::copy(&mut entry, &mut out_file).map_err(|e| e.to_string())?;
            if let Some(mode) = entry.unix_mode() {
                let perm = mode & 0o777;
                if perm != 0 {
                    let _ = std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(perm));
                }
            }
        }
    }
    // Create symlinks after all target directories/files exist.
    for (link_path, target) in symlinks {
        let target_path = Path::new(&target);
        if target_path.is_absolute() {
            return Err(format!("refusing absolute symlink in helper archive: {target}"));
        }
        // Verify normalized symlink target stays within `dir`.
        let base = link_path.parent().unwrap_or(dir);
        let mut depth: i32 = 0;
        if let Ok(rel_base) = base.strip_prefix(dir) {
            depth = rel_base.components().count() as i32;
        }
        for comp in target_path.components() {
            match comp {
                std::path::Component::ParentDir => depth -= 1,
                std::path::Component::Normal(_) => depth += 1,
                _ => {}
            }
            if depth < 0 {
                return Err(format!("refusing escaping symlink in helper archive: {target}"));
            }
        }
        if let Some(parent) = link_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let _ = std::fs::remove_file(&link_path);
        symlink(&target, &link_path).map_err(|e| format!("symlink {} -> {target}: {e}", link_path.display()))?;
    }
    Ok(())
}

/// Unpack the frozen Python helper once per version; returns its exe.
pub fn helper_exe() -> Result<PathBuf, String> {
    static UNPACK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = UNPACK_LOCK.lock().unwrap();
    let dir = runtime_dir(env!("HELPER_HASH")).join("helper");
    let exe = dir.join(HELPER_BIN);
    let done = dir.join(".complete");
    if done.exists() && exe.exists() {
        return Ok(exe);
    }
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let zip_bytes = zstd::stream::decode_all(HELPER_ZST).map_err(|e| e.to_string())?;
    let mut archive =
        zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).map_err(|e| e.to_string())?;
    #[cfg(not(unix))]
    archive.extract(&dir).map_err(|e| format!("unpack helper: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        extract_helper_unix(&mut archive, &dir)?;
        let _ = std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755));
    }
    std::fs::write(&done, b"ok").map_err(|e| e.to_string())?;
    Ok(exe)
}

/// Remove unpacked parts left by older versions.
/// `cache\<camera>\clips` and `cache\<camera>\thumbs`.
pub fn cache_dir() -> PathBuf {
    data_dir().join("cache")
}

pub fn camera_cache_dir(host: &str) -> PathBuf {
    cache_dir().join(host)
}

fn cached_files(sub: &str) -> Vec<std::fs::DirEntry> {
    let Ok(cameras) = std::fs::read_dir(cache_dir()) else { return Vec::new() };
    cameras.flatten().filter_map(|c| std::fs::read_dir(c.path().join(sub)).ok()).flatten().flatten().collect()
}

/// The SD card has overwritten such recordings long before.
pub fn prune_old_thumbs() {
    let max_age = std::time::Duration::from_secs(60 * 24 * 60 * 60);
    for file in cached_files("thumbs") {
        let old = file.metadata().and_then(|m| m.modified()).ok()
            .and_then(|t| t.elapsed().ok()).is_some_and(|age| age > max_age);
        if old {
            let _ = std::fs::remove_file(file.path());
        }
    }
}

/// Delete least recently watched clips until the rest fit in `limit` bytes.
/// `at_start`: unfinished ones (.part) too, as nothing is downloading yet.
pub fn trim_cache(limit: u64, at_start: bool) {
    let mut clips = Vec::new();
    let mut total = 0;
    let mut files = cached_files("clips");
    // Markers last, so a clip is gone before its marker is.
    files.sort_by_key(|f| is_part_marker(&f.path()));
    for f in files {
        let path = f.path();
        let marker = is_part_marker(&path);
        let unfinished = marker || part_marker(&path).exists();
        if at_start && unfinished {
            remove_cached(&path);
            continue;
        }
        let Ok(meta) = f.metadata() else { continue };
        total += meta.len();
        if !unfinished {
            clips.push((meta.modified().unwrap_or(std::time::UNIX_EPOCH), meta.len(), path));
        }
    }
    clips.sort();
    for (_, len, path) in clips {
        if total <= limit {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= len;
        }
    }
}

pub fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries.flatten().map(|e| match e.metadata() {
        Ok(m) if m.is_dir() => dir_size(&e.path()),
        Ok(m) => m.len(),
        Err(_) => 0,
    }).sum()
}

/// Files still open (playing, downloading) are skipped.
pub fn clear_dir(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    // Markers last, so a clip is gone before its marker is.
    entries.sort_by_key(|p| is_part_marker(p));
    for path in entries {
        if path.is_dir() {
            clear_dir(&path);
            let _ = std::fs::remove_dir(&path);
        } else {
            remove_cached(&path);
        }
    }
}

/// `<clip>.part` exists while `<clip>` is still downloading.
pub fn part_marker(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

fn is_part_marker(path: &Path) -> bool {
    path.extension().is_some_and(|x| x == "part")
}

/// A marker is kept while its clip could not be deleted (still open),
/// so the leftover is never taken for a finished clip.
fn remove_cached(path: &Path) {
    if is_part_marker(path) && path.with_extension("").exists() {
        return;
    }
    let _ = std::fs::remove_file(path);
}

pub fn prune_old_runtimes() {
    let keep = [env!("LIBMPV_HASH"), env!("HELPER_HASH")];
    if let Ok(entries) = std::fs::read_dir(data_dir().join("runtime")) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !keep.contains(&name.as_str()) {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// The embedded helper unpacks with the zip crate in use (CI builds embed an empty stand-in).
    #[test]
    fn embedded_helper_unpacks() {
        let zip_bytes = zstd::stream::decode_all(super::HELPER_ZST).unwrap();
        if zip_bytes.is_empty() {
            eprintln!("stand-in helper: nothing to unpack");
            return;
        }
        let dir = std::env::temp_dir().join(format!("tapfeed-unpack-test-{}", std::process::id()));
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).unwrap();
        #[cfg(not(unix))]
        archive.extract(&dir).unwrap();
        #[cfg(unix)]
        super::extract_helper_unix(&mut archive, &dir).unwrap();
        let ok = dir.join(super::HELPER_BIN).exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ok, "{} missing after unpack", super::HELPER_BIN);
    }
}
