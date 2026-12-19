use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use image::{Rgba, RgbaImage};
use tauri::{image::Image, Manager, WebviewWindow};

#[cfg(windows)]
mod shell;

const ICON_SIZE: u32 = 256;
const MAX_ICON_BYTES: usize = 2 * 1024 * 1024;
static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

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

fn path() -> PathBuf {
    crate::app::data_dir().join(if cfg!(windows) {
        "taskbar-icon.ico"
    } else {
        "taskbar-icon.png"
    })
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

fn save(destination: &std::path::Path, square: &RgbaImage) -> Result<(), String> {
    let encoded = encode(square).map_err(|error| format!("Could not encode the icon: {error}"))?;
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create the icon directory: {error}"))?;
    }
    let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let temp = destination.with_file_name(format!("taskbar-icon.{}.{id}.tmp", std::process::id()));
    let result = (|| {
        let mut file = std::fs::File::create(&temp)
            .map_err(|error| format!("Could not write the icon: {error}"))?;
        file.write_all(&encoded)
            .map_err(|error| format!("Could not write the icon: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("Could not save the icon: {error}"))?;
        renderer_engine::atomic::replace_file_atomically(&temp, destination, true)
            .map_err(|error| format!("Could not save the icon: {error}"))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result
}

pub fn prepare(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let square = normalize(bytes)?;
    save(&path(), &square)?;
    Ok(square.into_raw())
}

fn load(saved: &std::path::Path) -> Result<Vec<u8>, String> {
    #[cfg(windows)]
    {
        // Older installations write PNG and can be launched alongside a
        // portable build. Import the most recent choice even if an ICO exists.
        let png = saved.with_extension("png");
        let modified =
            |file: &std::path::Path| std::fs::metadata(file).and_then(|m| m.modified()).ok();
        if modified(&png) > modified(saved) {
            let square = normalize(
                &std::fs::read(png).map_err(|e| format!("Could not read the saved icon: {e}"))?,
            )?;
            save(saved, &square)?;
            return Ok(square.into_raw());
        }
    }
    let bytes = std::fs::read(saved).map_err(|e| format!("Could not read the saved icon: {e}"))?;
    Ok(normalize(&bytes)?.into_raw())
}

// Called on the Tauri event loop. set_icon is synchronous on this thread.
fn apply(window: &WebviewWindow, rgba: Option<Vec<u8>>) -> Result<(), String> {
    #[cfg(windows)]
    let custom = rgba.is_some();
    let icon = match rgba {
        Some(bytes) => Image::new_owned(bytes, ICON_SIZE, ICON_SIZE),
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
        shell::update(
            hwnd,
            custom.then(path).as_deref(),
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
    apply(window, Some(load(&path())?))
}

pub async fn change(window: WebviewWindow, rgba: Option<Vec<u8>>) -> Result<(), String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let target = window.clone();
    window
        .run_on_main_thread(move || {
            let _ = tx.send(apply(&target, rgba));
        })
        .map_err(|e| e.to_string())?;
    rx.await
        .map_err(|_| "The main window closed during the icon change.".to_owned())?
}

pub fn remove_saved() -> Result<(), String> {
    let saved = path();
    for file in [
        #[cfg(windows)]
        saved.with_extension("png"),
        saved,
    ] {
        match std::fs::remove_file(file) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(format!("Could not remove the saved icon: {e}")),
        }
    }
    Ok(())
}
