//! Windows can use the taskbar group's icon instead of either WM_SETICON slot.
//! Keep the custom group separate from the installer-created shortcuts.
use std::path::Path;
use windows_shell::{
    core::{Result as WinResult, HSTRING},
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, PROPERTYKEY, WPARAM},
        Storage::EnhancedStorage::{
            PKEY_AppUserModel_ID as ID, PKEY_AppUserModel_RelaunchCommand as COMMAND,
            PKEY_AppUserModel_RelaunchDisplayNameResource as NAME,
            PKEY_AppUserModel_RelaunchIconResource as ICON,
        },
        System::{
            Com::StructuredStorage::{PropVariantChangeType, PROPVARIANT, PVCHF_DEFAULT},
            Variant::VT_LPWSTR,
        },
        UI::{
            Shell::{
                DefSubclassProc,
                PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
                RemoveWindowSubclass, SHChangeNotify, SetWindowSubclass, SHCNE_UPDATEITEM,
                SHCNF_FLUSHNOWAIT, SHCNF_PATHW,
            },
            WindowsAndMessaging::{
                SendMessageW, SetWindowPos, ICON_BIG, ICON_SMALL, SWP_FRAMECHANGED, SWP_NOACTIVATE,
                SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WM_DESTROY, WM_GETICON, WM_SETICON,
            },
        },
    },
};

fn set(store: &IPropertyStore, key: PROPERTYKEY, text: &str) -> WinResult<()> {
    // The string properties of an HWND use VT_LPWSTR, not a COM BSTR.
    let mut value = PROPVARIANT::default();
    unsafe {
        PropVariantChangeType(
            &mut value,
            &PROPVARIANT::from(text),
            PVCHF_DEFAULT,
            VT_LPWSTR,
        )?;
        store.SetValue(&key, &value)
    }
}

fn clear(store: &IPropertyStore) -> WinResult<()> {
    for key in [ID, ICON, NAME, COMMAND] {
        unsafe { store.SetValue(&key, &PROPVARIANT::default())? };
    }
    Ok(())
}

// The shell requires the properties to be released while the HWND is still
// valid. A Tauri Destroyed notification comes too late for that.
unsafe extern "system" fn cleanup(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    if msg == WM_DESTROY {
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(cleanup), id);
            if let Ok(store) = SHGetPropertyStoreForWindow::<IPropertyStore>(hwnd) {
                let _ = clear(&store);
            }
        }
    }
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

fn publish(
    hwnd: HWND,
    store: &IPropertyStore,
    path: &Path,
    tag: &str,
    id: &str,
    name: &str,
) -> WinResult<()> {
    let exe = std::env::current_exe()?;
    let resource = HSTRING::from(path.as_os_str());
    unsafe {
        SetWindowSubclass(hwnd, Some(cleanup), 1, 0).ok()?;
        SHChangeNotify(
            SHCNE_UPDATEITEM,
            SHCNF_PATHW | SHCNF_FLUSHNOWAIT,
            Some(resource.as_ptr().cast()),
            None,
        );
    }
    set(store, COMMAND, &format!("\"{}\"", exe.display()))?;
    set(store, NAME, name)?;
    set(store, ICON, &format!("{},0", path.display()))?;
    // Give each distinct custom icon its own AppUserModelID and file path so
    // Windows 11 Explorer never serves a stale icon cache entry or an older
    // ImplicitAppShortcuts entry from a previous selection. Set ID last so
    // Explorer sees the complete relaunch metadata atomically.
    set(store, ID, &format!("{id}.CustomIcon.{tag}"))
}

pub(super) fn update(
    hwnd: HWND,
    custom: Option<(&Path, &str)>,
    id: &str,
    name: &str,
    set_window_icon: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let store: IPropertyStore =
        unsafe { SHGetPropertyStoreForWindow(hwnd) }.map_err(|e| e.to_string())?;
    clear(&store).map_err(|e| e.to_string())?;
    // Tao owns the small icon. Detach the borrowed handle before Tao frees
    // it and attach the new handle in the same event-loop turn, also on reset.
    let big = WPARAM(ICON_BIG as usize);
    unsafe { SendMessageW(hwnd, WM_SETICON, Some(big), None) };
    set_window_icon()?;
    unsafe {
        let icon = SendMessageW(hwnd, WM_GETICON, Some(WPARAM(ICON_SMALL as usize)), None);
        if icon.0 == 0 {
            return Err("The window did not provide an icon.".into());
        }
        SendMessageW(hwnd, WM_SETICON, Some(big), Some(LPARAM(icon.0)));
        if SendMessageW(hwnd, WM_GETICON, Some(big), None) != icon {
            return Err("Windows did not apply the large icon.".into());
        }
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE,
        );
    }
    if let Some((path, tag)) = custom {
        if let Err(e) = publish(hwnd, &store, path, tag, id, name) {
            let _ = clear(&store);
            return Err(e.to_string());
        }
    } else {
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(cleanup), 1);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use windows_shell::{
        core::{w, BSTR, PCWSTR},
        Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyIcon, DestroyWindow, LoadImageW, HICON, IMAGE_ICON,
            LR_LOADFROMFILE, WS_OVERLAPPEDWINDOW,
        },
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("spotifine-{label}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn migrates_saved_png_and_reloads_the_full_icon() {
        let dir = TempDir::new("migrate");
        let png = include_bytes!("../../icons/128x128@2x.png");
        let legacy_png = dir.0.join("taskbar-icon.png");
        std::fs::write(&legacy_png, png).unwrap();
        let migrated = super::super::load_in(&dir.0).unwrap();
        assert_eq!(migrated.tag.len(), 16);
        assert!(migrated.path.file_name().unwrap().to_str().unwrap().starts_with("taskbar-icon-"));
        assert_eq!(migrated.path.extension().and_then(|e| e.to_str()), Some("ico"));
        assert!(
            migrated.rgba
                == image::load_from_memory(png)
                    .unwrap()
                    .into_rgba8()
                    .into_raw()
        );
        super::super::cleanup_stale_in(&dir.0, Some(&migrated.path));
        assert!(!legacy_png.exists());
        let reloaded = super::super::load_in(&dir.0).unwrap();
        assert_eq!(reloaded.path, migrated.path);
        assert_eq!(reloaded.tag, migrated.tag);
        assert!(reloaded.rgba == migrated.rgba);
    }

    #[test]
    fn restores_the_last_choice_across_installed_and_portable_builds() {
        let dir = TempDir::new("two-builds");
        let legacy_png = dir.0.join("taskbar-icon.png");
        let red = image::RgbaImage::from_pixel(256, 256, image::Rgba([255, 0, 0, 255]));
        let green = image::RgbaImage::from_pixel(256, 256, image::Rgba([0, 255, 0, 255]));
        let (red_path, red_tag) = super::super::save_in(&dir.0, &red).unwrap();
        green.save(&legacy_png).unwrap();
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&red_path)
            .unwrap()
            .set_modified(past)
            .unwrap();
        let loaded = super::super::load_in(&dir.0).unwrap();
        assert_ne!(loaded.tag, red_tag);
        assert_ne!(loaded.path, red_path);
        assert!(loaded.rgba == green.as_raw().as_slice());
        std::fs::remove_file(&legacy_png).unwrap();
        super::super::cleanup_stale_in(&dir.0, Some(&loaded.path));
        assert!(!red_path.exists());
        assert!(super::super::load_in(&dir.0).unwrap().rgba == green.as_raw().as_slice());
        red.save(&legacy_png).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&legacy_png)
            .unwrap()
            .set_modified(past)
            .unwrap();
        let again = super::super::load_in(&dir.0).unwrap();
        assert_eq!(again.path, loaded.path);
        assert!(again.rgba == green.as_raw().as_slice());
    }

    #[test]
    fn windows_updates_shell_and_both_icon_slots_then_restores_default() {
        // Real hidden top-level HWND, no interaction with the running player or user data.
        let dir = TempDir::new("switch");
        let id = "Spotifine.IconTest";
        let name = "Icon Test";
        unsafe {
            let hwnd = CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!("Icon Test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                200,
                200,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd).unwrap();
            let value = |key| {
                BSTR::try_from(&store.GetValue(&key).unwrap())
                    .unwrap()
                    .to_string()
            };
            let mut icons = vec![];
            let mut previous: Option<(PathBuf, String)> = None;
            for (i, color) in [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]]
                .into_iter()
                .enumerate()
            {
                let pixels = image::RgbaImage::from_pixel(256, 256, image::Rgba(color));
                let (path, tag) = super::super::save_in(&dir.0, &pixels).unwrap();
                if let Some((prev_path, prev_tag)) = &previous {
                    assert_ne!(prev_path, &path);
                    assert_ne!(prev_tag, &tag);
                }
                let file = HSTRING::from(path.as_os_str());
                let handle = LoadImageW(
                    None,
                    PCWSTR(file.as_ptr()),
                    IMAGE_ICON,
                    32,
                    32,
                    LR_LOADFROMFILE,
                )
                .unwrap();
                icons.push(HICON(handle.0));
                let custom = (i != 2).then_some((path.as_path(), tag.as_str()));
                update(hwnd, custom, id, name, || {
                    SendMessageW(
                        hwnd,
                        WM_SETICON,
                        Some(WPARAM(ICON_SMALL as usize)),
                        Some(LPARAM(handle.0 as isize)),
                    );
                    Ok(())
                })
                .unwrap();
                for slot in [ICON_SMALL, ICON_BIG] {
                    assert_eq!(
                        SendMessageW(hwnd, WM_GETICON, Some(WPARAM(slot as usize)), None).0,
                        handle.0 as isize
                    );
                }
                if custom.is_some() {
                    assert_eq!(value(ID), format!("{id}.CustomIcon.{tag}"));
                    assert_eq!(value(NAME), name);
                    assert_eq!(value(ICON), format!("{},0", path.display()));
                    assert_eq!(
                        value(COMMAND),
                        format!("\"{}\"", std::env::current_exe().unwrap().display())
                    );
                } else {
                    for key in [ID, ICON, NAME, COMMAND] {
                        assert!(store.GetValue(&key).unwrap().is_empty());
                    }
                }
                previous = Some((path, tag));
            }
            DestroyWindow(hwnd).unwrap();
            for icon in icons {
                DestroyIcon(icon).unwrap();
            }
        }
    }
}
