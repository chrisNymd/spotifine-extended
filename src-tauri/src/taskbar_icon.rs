use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use image::{Rgba, RgbaImage};
use sha2::{Digest, Sha256};
use tauri::{image::Image, Manager, WebviewWindow};

#[cfg(windows)]
mod shell;

const ICON_SIZE: u32 = 256;
const MAX_ICON_BYTES: usize = 2 * 1024 * 1024;
const ICON_PREFIX: &str = "taskbar-icon-";
const LEGACY_ICO: &str = "taskbar-icon.ico";
const LEGACY_PNG: &str = "taskbar-icon.png";
static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

pub struct PreparedIcon {
    pub path: PathBuf,
    #[cfg_attr(not(windows), allow(dead_code))]
    pub tag: String,
    pub rgba: Vec<u8>,
}

fn current_ext() -> &'static str {
    if cfg!(windows) { ".ico" } else { ".png" }
}

fn icon_tag(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn icon_path(dir: &Path, tag: &str) -> PathBuf {
    dir.join(format!("{ICON_PREFIX}{tag}{}", current_ext()))
}

fn versioned_tag<'a>(name: &'a str, ext: &str) -> Option<&'a str> {
    let stem = name.strip_prefix(ICON_PREFIX)?.strip_suffix(ext)?;
    (stem.len() == 16 && stem.bytes().all(|b| b.is_ascii_hexdigit())).then_some(stem)
}

fn is_managed_icon_file(name: &str) -> bool {
    name == LEGACY_ICO
        || name == LEGACY_PNG
        || versioned_tag(name, ".ico").is_some()
        || versioned_tag(name, ".png").is_some()
}

fn normalize(bytes: &[u8]) -> Result<RgbaImage, String> {
    if bytes.is_empty() || bytes.len() > MAX_ICON_BYTES {
        return Err("Choose an image smaller than 2 MB.".to_owned());
    }
    let source = image::load_from_memory(bytes)
        .map_err(|_| "The selected file is not a supported image.".to_owned())?;
    let (width, height) = (source.width(), source.height());
    if width == 0 || height == 0 || width > 4096 || height > 4096 {
        return Err("The image must be no larger than 4096 × 4096 pixels.".to_owned());
    }

    // Restoring an already normalized icon must preserve pixels exactly,
    // including partially transparent edges.
    if (width, height) == (ICON_SIZE, ICON_SIZE) {
        return Ok(source.into_rgba8());
    }

    let fitted = source.thumbnail(ICON_SIZE, ICON_SIZE).to_rgba8();
    let x = ((ICON_SIZE - fitted.width()) / 2) as i64;
    let y = ((ICON_SIZE - fitted.height()) / 2) as i64;
    let mut square = RgbaImage::from_pixel(ICON_SIZE, ICON_SIZE, Rgba([0, 0, 0, 0]));
    image::imageops::overlay(&mut square, &fitted, x, y);

    Ok(square)
}

fn encode(square: &RgbaImage) -> image::ImageResult<Vec<u8>> {
    let mut output = Vec::new();
    #[cfg(windows)]
    {
        use image::codecs::ico::{IcoEncoder, IcoFrame};
        use image::ExtendedColorType::Rgba8;
        let mut frames = Vec::new();
        for size in [16, 24, 32, 48, 64] {
            let small = image::imageops::thumbnail(square, size, size);
            frames.push(IcoFrame::as_png(&small, size, size, Rgba8)?);
        }
        frames.push(IcoFrame::as_png(square, ICON_SIZE, ICON_SIZE, Rgba8)?);
        IcoEncoder::new(&mut output).encode_images(&frames)?;
    }
    #[cfg(not(windows))]
    square.write_to(
        &mut std::io::Cursor::new(&mut output),
        image::ImageFormat::Png,
    )?;
    Ok(output)
}

/// Persists each distinct icon under a content-hashed path so Windows Explorer
/// never reuses a stale path-keyed icon cache entry or implicit shortcut icon.
fn save_in(dir: &Path, square: &RgbaImage) -> Result<(PathBuf, String), String> {
    let encoded = encode(square).map_err(|error| format!("Could not encode the icon: {error}"))?;
    let tag = icon_tag(&encoded);
    let destination = icon_path(dir, &tag);
    if std::fs::read(&destination).ok().as_deref() == Some(encoded.as_slice()) {
        return Ok((destination, tag));
    }
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("Could not create the icon directory: {error}"))?;
    let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!("taskbar-icon.{}.{id}.tmp", std::process::id()));
    let result = (|| {
        let mut file = std::fs::File::create(&temp)
            .map_err(|error| format!("Could not write the icon: {error}"))?;
        file.write_all(&encoded)
            .map_err(|error| format!("Could not write the icon: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("Could not save the icon: {error}"))?;
        renderer_engine::atomic::replace_file_atomically(&temp, &destination, true)
            .map_err(|error| format!("Could not save the icon: {error}"))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result.map(|()| (destination, tag))
}

#[cfg_attr(not(windows), allow(dead_code))]
fn prepare_in(dir: &Path, bytes: &[u8]) -> Result<PreparedIcon, String> {
    let square = normalize(bytes)?;
    let (path, tag) = save_in(dir, &square)?;
    Ok(PreparedIcon {
        path,
        tag,
        rgba: square.into_raw(),
    })
}

pub fn prepare(bytes: &[u8]) -> Result<PreparedIcon, String> {
    prepare_in(&crate::app::data_dir(), bytes)
}

fn load_in(dir: &Path) -> Result<PreparedIcon, String> {
    let ext = current_ext();
    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("Could not read the saved icon: {e}"))?;
    let mut best: Option<(std::time::SystemTime, bool, bool, PathBuf, String)> = None;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !is_managed_icon_file(name) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        let is_versioned = versioned_tag(name, ext).is_some();
        let is_current_ext = name.ends_with(ext);
        let candidate = (modified, is_versioned, is_current_ext, path, name.to_owned());
        if best.as_ref().is_none_or(|current| {
            (candidate.0, candidate.1, candidate.2, &candidate.4)
                > (current.0, current.1, current.2, &current.4)
        }) {
            best = Some(candidate);
        }
    }
    let Some((_, is_versioned, _, chosen, name)) = best else {
        return Err("Could not read the saved icon: file not found.".to_owned());
    };
    let bytes = std::fs::read(&chosen).map_err(|e| format!("Could not read the saved icon: {e}"))?;
    let square = normalize(&bytes)?;
    if is_versioned {
        let tag = icon_tag(&bytes);
        if versioned_tag(&name, ext) == Some(tag.as_str()) {
            return Ok(PreparedIcon {
                path: chosen,
                tag,
                rgba: square.into_raw(),
            });
        }
    }
    // Migrate legacy PNG/unversioned ICO files to a content-hashed icon path.
    let (path, tag) = save_in(dir, &square)?;
    Ok(PreparedIcon {
        path,
        tag,
        rgba: square.into_raw(),
    })
}

fn cleanup_stale_in(dir: &Path, keep: Option<&Path>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !is_managed_icon_file(name) {
            continue;
        }
        let file = entry.path();
        if keep.is_some_and(|kept| kept == file.as_path()) {
            continue;
        }
        let _ = std::fs::remove_file(file);
    }
}

pub fn cleanup_stale(keep: Option<&Path>) {
    cleanup_stale_in(&crate::app::data_dir(), keep);
}

// Called on the Tauri event loop. set_icon is synchronous on this thread.
fn apply(window: &WebviewWindow, prepared: Option<PreparedIcon>) -> Result<(), String> {
    #[cfg(windows)]
    let shell_icon = prepared
        .as_ref()
        .map(|item| (item.path.clone(), item.tag.clone()));
    let icon = match prepared {
        Some(item) => Image::new_owned(item.rgba, ICON_SIZE, ICON_SIZE),
        None => window
            .app_handle()
            .default_window_icon()
            .cloned()
            .ok_or_else(|| "The default window icon is missing.".to_owned())?,
    };
    #[cfg(windows)]
    {
        let hwnd = window.hwnd().map_err(|e| e.to_string())?;
        let config = window.config();
        let custom = shell_icon
            .as_ref()
            .map(|(path, tag)| (path.as_path(), tag.as_str()));
        shell::update(
            hwnd,
            custom,
            &config.identifier,
            config
                .product_name
                .as_deref()
                .unwrap_or("Spotifine Extended"),
            || window.set_icon(icon).map_err(|e| e.to_string()),
        )
        .map_err(|e| format!("Could not change the Windows taskbar icon: {e}"))
    }
    #[cfg(not(windows))]
    window
        .set_icon(icon)
        .map_err(|e| format!("Could not change the icon: {e}"))
}

pub fn restore(window: &WebviewWindow) -> Result<(), String> {
    let dir = crate::app::data_dir();
    let prepared = load_in(&dir)?;
    let keep = prepared.path.clone();
    apply(window, Some(prepared))?;
    cleanup_stale_in(&dir, Some(&keep));
    Ok(())
}

pub async fn change(window: WebviewWindow, prepared: Option<PreparedIcon>) -> Result<(), String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let target = window.clone();
    window
        .run_on_main_thread(move || {
            let _ = tx.send(apply(&target, prepared));
        })
        .map_err(|e| e.to_string())?;
    rx.await
        .map_err(|_| "The main window closed during the icon change.".to_owned())?
}

pub fn remove_saved() -> Result<(), String> {
    let dir = crate::app::data_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("Could not remove the saved icon: {e}")),
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !is_managed_icon_file(name) {
            continue;
        }
        match std::fs::remove_file(entry.path()) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(format!("Could not remove the saved icon: {e}")),
        }
    }
    Ok(())
}
