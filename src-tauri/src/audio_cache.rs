//! One disk budget for the built-in player and the external Soloist process.
use crate::{
    app, engine_host::EngineHost, playback_router::PlaybackRouter, soloist::SoloistManager,
};
use parking_lot::Mutex;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tauri::{AppHandle, Manager};

#[cfg(windows)]
fn remove_unused(path: &Path) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    // Acquire exclusive access and mark for deletion in one operation. An
    // open reader or downloader keeps the file until a later sweep.
    fs::OpenOptions::new()
        .access_mode(DELETE)
        .share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map(drop)
}

#[cfg(not(windows))]
fn remove_unused(path: &Path) -> io::Result<()> {
    fs::remove_file(path)
}

fn is_hex(name: &str, len: usize) -> bool {
    name.len() == len && name.bytes().all(|b| b.is_ascii_hexdigit())
}

// Only evict Soloist's sharded audio blobs. Never touch the daemon's index,
// settings, credentials or other application data.
fn trim_soloist(root: &Path, budget: u64) -> io::Result<u64> {
    match root.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Ok(meta) if !meta.is_dir() => return Ok(0),
        result => {
            result?;
        }
    }
    let mut total = 0u64;
    let mut candidates = Vec::new();
    for relative in ["cache", "data/cache/Storage"] {
        let mut dir = root.to_path_buf();
        let mut valid = true;
        for component in Path::new(relative) {
            dir.push(component);
            match dir.symlink_metadata() {
                Ok(m) if m.is_dir() => continue,
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {
                    valid = false;
                    break;
                }
            }
        }
        if !valid {
            continue;
        }
        let mut pending = vec![dir];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    pending.push(entry.path());
                    continue;
                }
                if !kind.is_file() || entry.file_name().eq_ignore_ascii_case("index.dat") {
                    continue;
                }
                let meta = match entry.metadata() {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    result => result?,
                };
                total = total.saturating_add(meta.len());
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "file")
                    && path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(|s| is_hex(s, 40))
                    && dir
                        .file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|s| is_hex(s, 2))
                {
                    candidates.push((
                        meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                        path,
                        meta.len(),
                    ));
                }
            }
        }
    }
    if total > budget {
        candidates.sort_unstable();
        for (modified, path, size) in candidates {
            if total <= budget {
                break;
            }
            // A download can change between the directory scan and eviction.
            if let Ok(meta) = path.symlink_metadata() {
                if !meta.is_file() || meta.len() != size || meta.modified().ok() != Some(modified) {
                    continue;
                }
            }
            match remove_unused(&path) {
                Ok(()) => total -= size,
                Err(e) if e.kind() == io::ErrorKind::NotFound => total -= size,
                Err(_) => continue,
            }
        }
    }
    Ok(total)
}

async fn trim_external(root: PathBuf, budget: u64) -> Result<u64, String> {
    tokio::task::spawn_blocking(move || trim_soloist(&root, budget))
        .await
        .map_err(|e| format!("Soloist cache worker failed: {e}"))?
        .map_err(|e| format!("Could not inspect the Soloist cache: {e}"))
}

/// Caller holds the same cache mutex as Clear and Refresh. Give the active
/// backend first use of the budget and let the other keep the remaining space.
pub(crate) async fn enforce(handle: &AppHandle) -> Result<(), String> {
    let engine = handle.state::<Arc<EngineHost>>();
    let limit = handle.state::<Arc<SoloistManager>>().cache_limit_bytes();
    let active = handle.state::<Arc<PlaybackRouter>>().is_soloist_backend();
    apply_budget(app::soloist_dir(), limit, active, |bytes| {
        engine.resize_audio_cache(bytes)
    })
    .await
}

async fn apply_budget<F: std::future::Future<Output = Result<u64, String>>>(
    root: PathBuf,
    limit: Option<u64>,
    soloist_active: bool,
    resize: impl FnOnce(Option<u64>) -> F,
) -> Result<(), String> {
    let Some(limit) = limit else {
        resize(None).await?;
        return Ok(());
    };
    let total = if soloist_active {
        let used = trim_external(root, limit).await?;
        used.saturating_add(resize(Some(limit.saturating_sub(used))).await?)
    } else {
        let used = resize(Some(limit)).await?;
        used.saturating_add(trim_external(root, limit.saturating_sub(used)).await?)
    };
    if total > limit {
        return Err("Some audio cache files are still in use or could not be removed.".into());
    }
    Ok(())
}

pub(crate) async fn maintain(handle: AppHandle) {
    let (lock, changed) = {
        let state = handle.state::<Mutex<app::AppState>>();
        let state = state.lock();
        (state.cache_stats.lock(), state.cache_stats.changed.clone())
    };
    let soloist = handle.state::<Arc<SoloistManager>>();
    let router = handle.state::<Arc<PlaybackRouter>>();
    let mut last_write = None;
    let mut retry_delay = 10;
    loop {
        let retry = {
            let mut memo = lock.lock().await;
            *memo = None;
            let result = enforce(&handle).await;
            if let Err(error) = &result {
                if retry_delay == 10 {
                    crate::log::warn(&format!("Audio cache maintenance: {error}"));
                }
            } else {
                retry_delay = 10;
            }
            result.is_err()
        };
        // Built-in publishes cache changes. Soloist writes independently, so
        // sample only while enabled. Ignore small control/log writes on Windows.
        loop {
            let watch = router.is_soloist_backend() && soloist.cache_limit_bytes().is_some();
            tokio::select! {
                _ = changed.notified() => break,
                _ = tokio::time::sleep(Duration::from_secs(retry_delay)), if watch || retry => {
                    if retry {
                        retry_delay = (retry_delay * 2).min(60);
                        break;
                    }
                    if soloist.child_pid().is_none() { continue; }
                    let current = soloist.write_counter();
                    if let (Some((pid, bytes)), Some((prev_pid, prev))) = (current, last_write) {
                        if pid == prev_pid && bytes >= prev && bytes - prev < 256 * 1024 {
                            continue;
                        }
                    }
                    last_write = current;
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "spotifine-cache-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir(&root).unwrap();
        root
    }

    fn blob(root: &Path, n: u32, bytes: u64) -> PathBuf {
        let dir = root.join("cache/cache/ab");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{n:040x}.file"));
        let file = fs::File::create(&path).unwrap();
        file.set_len(bytes).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(n as u64))
            .unwrap();
        path
    }

    #[tokio::test]
    async fn one_budget_for_both_backends_and_unlimited_preserves_everything() {
        let root = fixture();
        let old = blob(&root, 1, 400);
        let new = blob(&root, 2, 900);
        let storage = root.join("data/cache/Storage");
        fs::create_dir_all(&storage).unwrap();
        fs::write(storage.join("index.dat"), [0; 512]).unwrap();
        apply_budget(root.clone(), None, true, |budget| async move {
            assert_eq!(budget, None);
            Ok(600)
        })
        .await
        .unwrap();
        assert!(old.exists() && new.exists());
        apply_budget(root.clone(), Some(1024), true, |budget| async move {
            assert_eq!(budget, Some(124));
            Ok(100)
        })
        .await
        .unwrap();
        assert!(!old.exists() && new.exists());
        apply_budget(root.clone(), Some(1024), false, |budget| async move {
            assert_eq!(budget, Some(1024));
            Ok(600)
        })
        .await
        .unwrap();
        assert!(!new.exists());
        assert!(storage.join("index.dat").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn locked_blobs_are_skipped_counted_and_retried() {
        let root = fixture();
        let old = blob(&root, 1, 700);
        let other = blob(&root, 2, 500);
        let reader = fs::File::open(&old).unwrap();
        assert_eq!(trim_soloist(&root, 600).unwrap(), 700);
        assert!(old.exists() && !other.exists());
        drop(reader);
        assert_eq!(trim_soloist(&root, 600).unwrap(), 0);
        assert!(!old.exists());
        fs::remove_dir_all(root).unwrap();
    }
}
