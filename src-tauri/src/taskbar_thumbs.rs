//! Windows taskbar preview thumbnail toolbar buttons (Previous, Play/Pause, Next).
//!
//! All Win32/COM handles stay on the main UI thread in `TOOLBAR`. State updates
//! pack `(has_track, playing)` into one `AtomicU8`, so unchanged state events and
//! playback heartbeats do zero UI-thread work.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, AtomicU8, AtomicUsize, Ordering};
use std::sync::OnceLock;

use tauri::AppHandle;
use windows_shell::{
    core::{w, Result as WinResult},
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        Graphics::Gdi::{
            CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
            DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
        },
        System::{
            Com::{CoCreateInstance, CLSCTX_INPROC_SERVER},
            Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD},
        },
        UI::{
            Shell::{
                DefSubclassProc, ITaskbarList3, RemoveWindowSubclass, SetWindowSubclass,
                TaskbarList, THBF_DISABLED, THBF_ENABLED, THBN_CLICKED, THB_FLAGS, THB_ICON,
                THB_TOOLTIP, THUMBBUTTON,
            },
            WindowsAndMessaging::{
                CreateIconIndirect, DestroyIcon, PostMessageW, RegisterWindowMessageW, HICON,
                ICONINFO, WM_APP, WM_COMMAND, WM_DESTROY, WM_SETTINGCHANGE,
            },
        },
    },
};

use crate::{log, media_keys, playback_router::Action, types::PlaybackState};

const SUBCLASS_ID: usize = 2;
const ID_PREV: u32 = 1001;
const ID_PLAY_PAUSE: u32 = 1002;
const ID_NEXT: u32 = 1003;
const ICON_PX: i32 = 32;
const WM_SYNC_STATE: u32 = WM_APP + 0x42;

const STATE_EMPTY: u8 = 0;
const STATE_PAUSED: u8 = 1;
const STATE_PLAYING: u8 = 2;

static ON_CLICK: OnceLock<Box<dyn Fn(Action) + Send + Sync>> = OnceLock::new();
static MAIN_HWND: AtomicUsize = AtomicUsize::new(0);
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
static DESIRED_STATE: AtomicU8 = AtomicU8::new(STATE_EMPTY);

thread_local! {
    static TOOLBAR: RefCell<Option<ToolbarState>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Glyph {
    Prev,
    Play,
    Pause,
    Next,
}

struct Icons {
    prev: HICON,
    play: HICON,
    pause: HICON,
    next: HICON,
}

impl Icons {
    fn create(dark_taskbar: bool) -> WinResult<Self> {
        let prev = create_glyph_icon(Glyph::Prev, dark_taskbar)?;
        let play = match create_glyph_icon(Glyph::Play, dark_taskbar) {
            Ok(icon) => icon,
            Err(error) => {
                destroy_icon(prev);
                return Err(error);
            }
        };
        let pause = match create_glyph_icon(Glyph::Pause, dark_taskbar) {
            Ok(icon) => icon,
            Err(error) => {
                destroy_icon(prev);
                destroy_icon(play);
                return Err(error);
            }
        };
        let next = match create_glyph_icon(Glyph::Next, dark_taskbar) {
            Ok(icon) => icon,
            Err(error) => {
                destroy_icon(prev);
                destroy_icon(play);
                destroy_icon(pause);
                return Err(error);
            }
        };
        Ok(Self { prev, play, pause, next })
    }
}

impl Drop for Icons {
    fn drop(&mut self) {
        destroy_icon(self.prev);
        destroy_icon(self.play);
        destroy_icon(self.pause);
        destroy_icon(self.next);
    }
}

struct ToolbarState {
    hwnd: HWND,
    taskbar: Option<ITaskbarList3>,
    icons: Icons,
    dark_taskbar: bool,
    buttons_added: bool,
    applied_state: Option<u8>,
}

impl ToolbarState {
    fn ensure_taskbar(&mut self) -> WinResult<&ITaskbarList3> {
        if self.taskbar.is_none() {
            let taskbar: ITaskbarList3 =
                unsafe { CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)? };
            unsafe { taskbar.HrInit()? };
            self.taskbar = Some(taskbar);
        }
        Ok(self.taskbar.as_ref().expect("taskbar initialized"))
    }

    fn build_buttons(&self, packed: u8) -> [THUMBBUTTON; 3] {
        let flags = if packed == STATE_EMPTY {
            THBF_DISABLED
        } else {
            THBF_ENABLED
        };
        let (toggle_icon, toggle_tip) = if packed == STATE_PLAYING {
            (self.icons.pause, "Pause")
        } else {
            (self.icons.play, "Play")
        };
        [
            make_button(ID_PREV, self.icons.prev, "Previous", flags),
            make_button(ID_PLAY_PAUSE, toggle_icon, toggle_tip, flags),
            make_button(ID_NEXT, self.icons.next, "Next", flags),
        ]
    }

    fn sync(&mut self, force_add: bool) {
        let packed = DESIRED_STATE.load(Ordering::Relaxed);
        if force_add {
            self.buttons_added = false;
            self.applied_state = None;
        }
        if self.buttons_added && self.applied_state == Some(packed) {
            return;
        }
        let buttons = self.build_buttons(packed);
        let hwnd = self.hwnd;
        let was_added = self.buttons_added;
        let result = (|| -> WinResult<()> {
            let taskbar = self.ensure_taskbar()?;
            if was_added {
                unsafe { taskbar.ThumbBarUpdateButtons(hwnd, &buttons) }
            } else {
                unsafe { taskbar.ThumbBarAddButtons(hwnd, &buttons) }
            }
        })();
        match result {
            Ok(()) => {
                self.buttons_added = true;
                self.applied_state = Some(packed);
            }
            Err(error) => {
                // Before TaskbarButtonCreated arrives, Explorer refuses ThumbBarAddButtons.
                // We retry automatically once Explorer sends the registered message.
                if was_added {
                    self.buttons_added = false;
                    self.applied_state = None;
                    log::warn(&format!("could not update taskbar thumbnail buttons: {error}"));
                }
            }
        }
    }

    fn refresh_theme(&mut self) {
        let dark = system_uses_dark_taskbar();
        if dark == self.dark_taskbar {
            return;
        }
        match Icons::create(dark) {
            Ok(icons) => {
                self.icons = icons;
                self.dark_taskbar = dark;
                self.applied_state = None;
                if self.buttons_added {
                    self.sync(false);
                }
            }
            Err(error) => log::warn(&format!(
                "could not refresh taskbar thumbnail button icons: {error}"
            )),
        }
    }
}

fn destroy_icon(icon: HICON) {
    if !icon.0.is_null() {
        unsafe {
            let _ = DestroyIcon(icon);
        }
    }
}

fn pack_state(has_track: bool, playing: bool) -> u8 {
    if !has_track {
        STATE_EMPTY
    } else if playing {
        STATE_PLAYING
    } else {
        STATE_PAUSED
    }
}

fn make_tooltip(text: &str) -> [u16; 260] {
    let mut buffer = [0u16; 260];
    for (slot, unit) in buffer.iter_mut().take(259).zip(text.encode_utf16()) {
        *slot = unit;
    }
    buffer
}

fn make_button(
    id: u32,
    icon: HICON,
    tooltip: &str,
    flags: windows_shell::Win32::UI::Shell::THUMBBUTTONFLAGS,
) -> THUMBBUTTON {
    THUMBBUTTON {
        dwMask: THB_ICON | THB_TOOLTIP | THB_FLAGS,
        iId: id,
        iBitmap: 0,
        hIcon: icon,
        szTip: make_tooltip(tooltip),
        dwFlags: flags,
    }
}

fn system_uses_dark_taskbar() -> bool {
    let mut value: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    status.is_err() || value != 1
}

fn point_in_rounded_rect(x: f32, y: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> bool {
    let cx = x.clamp(x0 + r, x1 - r);
    let cy = y.clamp(y0 + r, y1 - r);
    let dx = x - cx;
    let dy = y - cy;
    dx * dx + dy * dy <= r * r
}

fn point_to_segment_sq(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let abx = bx - ax;
    let aby = by - ay;
    let len_sq = abx * abx + aby * aby;
    let t = if len_sq > 0.0 {
        ((px - ax) * abx + (py - ay) * aby) / len_sq
    } else {
        0.0
    }
    .clamp(0.0, 1.0);
    let dx = px - (ax + abx * t);
    let dy = py - (ay + aby * t);
    dx * dx + dy * dy
}

fn point_in_triangle(
    px: f32,
    py: f32,
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    cx: f32,
    cy: f32,
    round: f32,
) -> bool {
    let sign = |x1: f32, y1: f32, x2: f32, y2: f32| (px - x2) * (y1 - y2) - (x1 - x2) * (py - y2);
    let d1 = sign(ax, ay, bx, by);
    let d2 = sign(bx, by, cx, cy);
    let d3 = sign(cx, cy, ax, ay);
    let has_neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let has_pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    if !(has_neg && has_pos) {
        return true;
    }
    let r_sq = round * round;
    point_to_segment_sq(px, py, ax, ay, bx, by) <= r_sq
        || point_to_segment_sq(px, py, bx, by, cx, cy) <= r_sq
        || point_to_segment_sq(px, py, cx, cy, ax, ay) <= r_sq
}

fn glyph_hits(glyph: Glyph, x: f32, y: f32) -> bool {
    match glyph {
        Glyph::Prev => {
            point_in_rounded_rect(x, y, 6.2, 7.0, 9.2, 25.0, 1.4)
                || point_in_triangle(x, y, 23.6, 8.2, 12.2, 16.0, 23.6, 23.8, 1.2)
        }
        Glyph::Next => {
            point_in_triangle(x, y, 8.4, 8.2, 19.8, 16.0, 8.4, 23.8, 1.2)
                || point_in_rounded_rect(x, y, 22.8, 7.0, 25.8, 25.0, 1.4)
        }
        Glyph::Play => point_in_triangle(x, y, 10.6, 7.8, 23.2, 16.0, 10.6, 24.2, 1.5),
        Glyph::Pause => {
            point_in_rounded_rect(x, y, 8.6, 7.0, 13.0, 25.0, 1.6)
                || point_in_rounded_rect(x, y, 19.0, 7.0, 23.4, 25.0, 1.6)
        }
    }
}

/// Renders one 32x32 premultiplied BGRA glyph with 4x4 supersampling.
fn render_glyph(glyph: Glyph, dark_taskbar: bool) -> Vec<u8> {
    let px = ICON_PX as usize;
    let rgb = if dark_taskbar { 246.0f32 } else { 28.0f32 };
    let mut bgra = vec![0u8; px * px * 4];
    for y in 0..px {
        for x in 0..px {
            let mut hits = 0u32;
            for sy in 0..4 {
                let fy = y as f32 + (sy as f32 + 0.5) * 0.25;
                for sx in 0..4 {
                    let fx = x as f32 + (sx as f32 + 0.5) * 0.25;
                    if glyph_hits(glyph, fx, fy) {
                        hits += 1;
                    }
                }
            }
            if hits == 0 {
                continue;
            }
            let alpha = hits as f32 / 16.0;
            let a = (alpha * 255.0).round().clamp(0.0, 255.0) as u8;
            let c = (rgb * alpha).round().clamp(0.0, a as f32) as u8;
            let offset = (y * px + x) * 4;
            bgra[offset] = c;
            bgra[offset + 1] = c;
            bgra[offset + 2] = c;
            bgra[offset + 3] = a;
        }
    }
    bgra
}

fn create_glyph_icon(glyph: Glyph, dark_taskbar: bool) -> WinResult<HICON> {
    let bgra = render_glyph(glyph, dark_taskbar);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: ICON_PX,
            biHeight: -ICON_PX, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    let color: HBITMAP =
        unsafe { CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)? };
    if bits.is_null() {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(color.0));
        }
        return Err(windows_shell::core::Error::from_win32());
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits.cast::<u8>(), bgra.len());
    }
    let mask_bytes = vec![0u8; ((ICON_PX as usize + 15) / 16 * 2) * ICON_PX as usize];
    let mask = unsafe {
        CreateBitmap(
            ICON_PX,
            ICON_PX,
            1,
            1,
            Some(mask_bytes.as_ptr().cast()),
        )
    };
    let icon_info = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask,
        hbmColor: color,
    };
    let created = unsafe { CreateIconIndirect(&icon_info) };
    unsafe {
        if !mask.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(mask.0));
        }
        let _ = DeleteObject(HGDIOBJ(color.0));
    }
    created
}

fn handle_click(button_id: u32) {
    let Some(on_click) = ON_CLICK.get() else {
        return;
    };
    let action = match button_id {
        ID_PREV => Action::Previous,
        ID_PLAY_PAUSE => Action::Toggle,
        ID_NEXT => Action::Next,
        _ => return,
    };
    on_click(action);
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    let created_msg = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
    if msg == WM_COMMAND && ((wp.0 >> 16) & 0xFFFF) as u32 == THBN_CLICKED {
        handle_click((wp.0 & 0xFFFF) as u32);
        return LRESULT(0);
    }
    if created_msg != 0 && msg == created_msg {
        TOOLBAR.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                state.sync(true);
            }
        });
        return unsafe { DefSubclassProc(hwnd, msg, wp, lp) };
    }
    if msg == WM_SYNC_STATE {
        TOOLBAR.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                state.sync(false);
            }
        });
        return LRESULT(0);
    }
    if msg == WM_SETTINGCHANGE {
        TOOLBAR.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                state.refresh_theme();
            }
        });
    } else if msg == WM_DESTROY {
        MAIN_HWND.compare_exchange(
            hwnd.0 as usize,
            0,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ).ok();
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(wnd_proc), id);
        }
        TOOLBAR.with(|slot| {
            slot.borrow_mut().take();
        });
    }
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

/// Attaches the taskbar preview toolbar to the main HWND on the UI thread.
pub fn init(app: AppHandle, hwnd: usize) {
    let _ = ON_CLICK.set(Box::new(move |action| media_keys::dispatch(&app, action)));
    attach(HWND(hwnd as *mut _));
}

fn attach(hwnd: HWND) {
    let created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarButtonCreated")) };
    TASKBAR_CREATED_MSG.store(created_msg, Ordering::Relaxed);
    let dark_taskbar = system_uses_dark_taskbar();
    let icons = match Icons::create(dark_taskbar) {
        Ok(icons) => icons,
        Err(error) => {
            log::warn(&format!("could not create taskbar thumbnail icons: {error}"));
            return;
        }
    };
    let mut state = ToolbarState {
        hwnd,
        taskbar: None,
        icons,
        dark_taskbar,
        buttons_added: false,
        applied_state: None,
    };
    let hooked = unsafe { SetWindowSubclass(hwnd, Some(wnd_proc), SUBCLASS_ID, 0) };
    if !hooked.as_bool() {
        log::warn("could not subclass main window for taskbar thumbnail buttons");
        return;
    }
    MAIN_HWND.store(hwnd.0 as usize, Ordering::Release);
    state.sync(true);
    TOOLBAR.with(|slot| {
        *slot.borrow_mut() = Some(state);
    });
}

/// Mirrors `(has_track, playing)` into the preview toolbar only on transitions.
pub fn update_state(state: &PlaybackState) {
    let has_track = state
        .current_index
        .is_some_and(|index| index < state.queue.len());
    let next = pack_state(has_track, state.playing);
    if DESIRED_STATE.swap(next, Ordering::Relaxed) == next {
        return;
    }
    let hwnd = MAIN_HWND.load(Ordering::Acquire);
    if hwnd == 0 {
        return;
    }
    unsafe {
        let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_SYNC_STATE, WPARAM(0), LPARAM(0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_shell::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WS_OVERLAPPEDWINDOW,
    };

    #[test]
    fn state_packing_maps_empty_paused_and_playing() {
        assert_eq!(pack_state(false, false), STATE_EMPTY);
        assert_eq!(pack_state(false, true), STATE_EMPTY);
        assert_eq!(pack_state(true, false), STATE_PAUSED);
        assert_eq!(pack_state(true, true), STATE_PLAYING);
    }

    #[test]
    fn icon_rasterizer_produces_visible_distinct_premultiplied_glyphs() {
        for dark in [true, false] {
            let rendered: Vec<Vec<u8>> = [Glyph::Prev, Glyph::Play, Glyph::Pause, Glyph::Next]
                .into_iter()
                .map(|glyph| render_glyph(glyph, dark))
                .collect();
            for buf in &rendered {
                assert_eq!(buf.len(), (ICON_PX * ICON_PX * 4) as usize);
                let mut visible = 0usize;
                for px in buf.chunks_exact(4) {
                    let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
                    assert!(b <= a && g <= a && r <= a, "pixel must be premultiplied");
                    if a > 0 {
                        visible += 1;
                    }
                }
                assert!(visible > 40, "glyph should have visible pixels");
            }
            for i in 0..rendered.len() {
                for j in (i + 1)..rendered.len() {
                    assert_ne!(rendered[i], rendered[j], "glyphs must be distinct");
                }
            }
        }
    }

    #[test]
    fn tooltip_buffer_is_null_terminated_and_matches_text() {
        let tip = make_tooltip("Previous");
        let len = tip.iter().position(|&ch| ch == 0).expect("null terminator");
        assert_eq!(String::from_utf16(&tip[..len]).unwrap(), "Previous");
    }

    #[test]
    fn win32_icons_build_and_subclass_attaches_and_cleans_up() {
        let icons = Icons::create(true).unwrap();
        let hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!("Thumb Test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                160,
                160,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        let state = ToolbarState {
            hwnd,
            taskbar: None,
            icons,
            dark_taskbar: true,
            buttons_added: false,
            applied_state: None,
        };
        let buttons = state.build_buttons(STATE_PLAYING);
        assert_eq!(buttons[0].iId, ID_PREV);
        assert_eq!(buttons[1].iId, ID_PLAY_PAUSE);
        assert_eq!(buttons[2].iId, ID_NEXT);
        assert_eq!(buttons[1].dwFlags, THBF_ENABLED);
        assert_eq!(buttons[1].hIcon.0, state.icons.pause.0);
        let empty = state.build_buttons(STATE_EMPTY);
        assert_eq!(empty[0].dwFlags, THBF_DISABLED);
        assert_eq!(empty[1].hIcon.0, state.icons.play.0);

        let hooked = unsafe { SetWindowSubclass(hwnd, Some(wnd_proc), SUBCLASS_ID, 0) };
        assert!(hooked.as_bool());
        MAIN_HWND.store(hwnd.0 as usize, Ordering::Release);
        TOOLBAR.with(|slot| {
            *slot.borrow_mut() = Some(state);
        });
        unsafe { DestroyWindow(hwnd).unwrap() };
        assert_eq!(MAIN_HWND.load(Ordering::Acquire), 0, "WM_DESTROY must clear MAIN_HWND");
        TOOLBAR.with(|slot| {
            assert!(slot.borrow().is_none(), "WM_DESTROY must drop ToolbarState");
        });
    }
}
