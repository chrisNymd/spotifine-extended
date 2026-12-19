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
                SendMessageW, ICON_BIG, ICON_SMALL, WM_DESTROY, WM_GETICON, WM_SETICON,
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

fn publish(hwnd: HWND, store: &IPropertyStore, path: &Path, id: &str, name: &str) -> WinResult<()> {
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
    // Desktop and Start shortcuts both carry the installed AppID and the
    // executable's default icon. Use one stable group for custom windows,
    // set last so Explorer sees the complete relaunch information.
    set(store, ID, &format!("{id}.CustomIcon"))
}

pub(super) fn update(
    hwnd: HWND,
    custom: Option<&Path>,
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
    }
    if let Some(path) = custom {
        if let Err(e) = publish(hwnd, &store, path, id, name) {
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
    use windows_shell::{
        core::{w, BSTR, PCWSTR},
        Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyIcon, DestroyWindow, LoadImageW, HICON, IMAGE_ICON,
            LR_LOADFROMFILE, WS_OVERLAPPEDWINDOW,
        },
    };

    #[test]
    fn migrates_saved_png_and_reloads_the_full_icon() {
        let path =
            std::env::temp_dir().join(format!("spotifine-migrate-{}.ico", std::process::id()));
        let png = include_bytes!("../../icons/128x128@2x.png");
        std::fs::write(path.with_extension("png"), png).unwrap();
        let pixels = super::super::load(&path).unwrap();
        assert!(
            pixels
                == image::load_from_memory(png)
                    .unwrap()
                    .into_rgba8()
                    .into_raw()
        );
        assert!(super::super::load(&path).unwrap() == pixels);
        std::fs::remove_file(path.with_extension("png")).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn restores_the_last_choice_across_installed_and_portable_builds() {
        let path =
            std::env::temp_dir().join(format!("spotifine-two-builds-{}.ico", std::process::id()));
        let png = path.with_extension("png");
        let red = image::RgbaImage::from_pixel(256, 256, image::Rgba([255, 0, 0, 255]));
        let green = image::RgbaImage::from_pixel(256, 256, image::Rgba([0, 255, 0, 255]));
        super::super::save(&path, &red).unwrap();
        green.save(&png).unwrap();
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(past)
            .unwrap();
        assert!(super::super::load(&path).unwrap() == green.as_raw().as_slice());
        std::fs::remove_file(&png).unwrap();
        assert!(super::super::load(&path).unwrap() == green.as_raw().as_slice());
        red.save(&png).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&png)
            .unwrap()
            .set_modified(past)
            .unwrap();
        assert!(super::super::load(&path).unwrap() == green.as_raw().as_slice());
        std::fs::remove_file(png).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn windows_updates_shell_and_both_icon_slots_then_restores_default() {
        // Real hidden top-level HWND, no interaction with the running player or user data.
        let path =
            std::env::temp_dir().join(format!("spotifine-switch-{}.ico", std::process::id()));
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
            for (i, color) in [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]]
                .into_iter()
                .enumerate()
            {
                let pixels = image::RgbaImage::from_pixel(256, 256, image::Rgba(color));
                super::super::save(&path, &pixels).unwrap();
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
                let custom = (i != 2).then_some(path.as_path());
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
                    assert_eq!(value(ID), format!("{id}.CustomIcon"));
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
            }
            DestroyWindow(hwnd).unwrap();
            for icon in icons {
                DestroyIcon(icon).unwrap();
            }
        }
        std::fs::remove_file(path).unwrap();
    }
}
