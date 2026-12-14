use std::io::{Cursor, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use tauri::{image::Image, WebviewWindow};

const ICON_SIZE: u32 = 256;
const MAX_ICON_BYTES: usize = 2 * 1024 * 1024;
static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

pub struct NormalizedIcon {
    pub png: Vec<u8>,
    pub rgba: Vec<u8>,
}

pub fn normalize(bytes: &[u8]) -> Result<NormalizedIcon, String> {
    if bytes.is_empty() || bytes.len() > MAX_ICON_BYTES {
        return Err("Choose an image smaller than 2 MB.".to_owned());
    }
    let source = image::load_from_memory(bytes)
        .map_err(|_| "The selected file is not a supported image.".to_owned())?;
    let (width, height) = (source.width(), source.height());
    if width == 0 || height == 0 || width > 4096 || height > 4096 {
        return Err("The image must be no larger than 4096 × 4096 pixels.".to_owned());
    }

    let fitted = source.thumbnail(ICON_SIZE, ICON_SIZE).to_rgba8();
    let x = ((ICON_SIZE - fitted.width()) / 2) as i64;
    let y = ((ICON_SIZE - fitted.height()) / 2) as i64;
    let mut square = RgbaImage::from_pixel(ICON_SIZE, ICON_SIZE, Rgba([0, 0, 0, 0]));
    image::imageops::overlay(&mut square, &fitted, x, y);

    let mut output = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(square.clone())
        .write_to(&mut output, ImageFormat::Png)
        .map_err(|error| format!("Could not encode the icon: {error}"))?;
    Ok(NormalizedIcon {
        png: output.into_inner(),
        rgba: square.into_raw(),
    })
}

pub fn path() -> PathBuf {
    crate::app::data_dir().join("taskbar-icon.png")
}

pub fn save(png: &[u8]) -> Result<(), String> {
    let destination = path();
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create the icon directory: {error}"))?;
    }
    let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let temp = destination.with_file_name(format!("taskbar-icon.{}.{id}.tmp", std::process::id()));
    let result = (|| {
        let mut file = std::fs::File::create(&temp)
            .map_err(|error| format!("Could not write the icon: {error}"))?;
        file.write_all(png)
            .map_err(|error| format!("Could not write the icon: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("Could not save the icon: {error}"))?;
        renderer_engine::atomic::replace_file_atomically(&temp, &destination, true)
            .map_err(|error| format!("Could not save the icon: {error}"))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result
}

pub fn apply(window: &WebviewWindow, rgba: Vec<u8>) -> Result<(), String> {
    window
        .set_icon(Image::new_owned(rgba, ICON_SIZE, ICON_SIZE))
        .map_err(|error| format!("Could not change the taskbar icon: {error}"))
}

pub fn restore(window: &WebviewWindow) -> Result<(), String> {
    let bytes =
        std::fs::read(path()).map_err(|error| format!("Could not read the saved icon: {error}"))?;
    let icon = normalize(&bytes)?;
    apply(window, icon.rgba)
}

pub fn reset(app: &tauri::AppHandle, window: &WebviewWindow) -> Result<(), String> {
    let icon = app
        .default_window_icon()
        .ok_or_else(|| "The default window icon is missing.".to_owned())?;
    window
        .set_icon(icon.clone())
        .map_err(|error| format!("Could not restore the default icon: {error}"))?;
    match std::fs::remove_file(path()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Could not remove the saved icon: {error}")),
    }
}
