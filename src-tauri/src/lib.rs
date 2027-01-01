mod app;
mod audio_cache;
mod autostart;
mod commands;
mod covers;
mod engine_host;
mod local_files;
mod log;
mod media_keys;
mod personal_api;
mod playback_router;
mod presentation;
mod sleep_timer;
mod soloist;
mod soloist_output;
mod taskbar_icon;
#[cfg(windows)]
mod taskbar_thumbs;
#[cfg(windows)]
mod tray;
mod types;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tauri::Manager;

use app::{
    data_dir, load_app_settings, load_window_state, save_window_state, update_app_settings,
    AppState, WindowBoundsState,
};
use engine_host::EngineHost;

#[derive(Default)]
struct WindowTrackerInner {
    last_saved: Option<WindowBoundsState>,
    pending: Option<WindowBoundsState>,
    dirty: bool,
    revision: u64,
    fullscreen_active: bool,
    fullscreen_transition: bool,
    restore_maximized_after_fullscreen: bool,
}

#[derive(Default)]
pub(crate) struct WindowBoundsTracker {
    inner: Mutex<WindowTrackerInner>,
}

impl WindowBoundsTracker {
    fn seed(&self, state: WindowBoundsState) {
        if !state.is_valid() {
            return;
        }
        let mut guard = self.inner.lock();
        guard.last_saved = Some(state);
        guard.pending = Some(state);
        guard.dirty = false;
    }

    pub(crate) fn apply_fullscreen(
        &self,
        window: &tauri::WebviewWindow,
        fullscreen: bool,
    ) -> Result<(), String> {
        {
            let mut guard = self.inner.lock();
            guard.fullscreen_transition = true;
            if fullscreen && !guard.fullscreen_active {
                guard.restore_maximized_after_fullscreen = window.is_maximized().unwrap_or(false);
            }
        }

        let result = if fullscreen {
            if window.is_maximized().unwrap_or(false) {
                let _ = window.unmaximize();
            }
            window.set_fullscreen(true).map_err(|e| e.to_string())
        } else {
            let res = window.set_fullscreen(false).map_err(|e| e.to_string());
            let should_maximize = self.inner.lock().restore_maximized_after_fullscreen;
            if should_maximize {
                let _ = window.maximize();
            }
            res
        };

        let mut guard = self.inner.lock();
        guard.fullscreen_transition = false;
        guard.fullscreen_active = window.is_fullscreen().unwrap_or(fullscreen);
        if !guard.fullscreen_active {
            guard.restore_maximized_after_fullscreen = false;
        }
        result
    }

    fn capture(&self, window: &tauri::WebviewWindow) -> Option<u64> {
        if !window.is_visible().unwrap_or(true)
            || window.is_minimized().unwrap_or(false)
            || window.is_fullscreen().unwrap_or(false)
        {
            return None;
        }
        let maximized = window.is_maximized().unwrap_or(false);
        let mut guard = self.inner.lock();
        if guard.fullscreen_transition || guard.fullscreen_active {
            return None;
        }
        let next = if maximized {
            let mut base = guard.pending.or(guard.last_saved)?;
            base.maximized = true;
            base
        } else {
            let size = window.inner_size().ok()?;
            let pos = window.outer_position().ok()?;
            if size.width < 320 || size.height < 240 || pos.x <= -30_000 || pos.y <= -30_000 {
                return None;
            }
            WindowBoundsState {
                x: pos.x,
                y: pos.y,
                width: size.width,
                height: size.height,
                maximized: false,
            }
        };
        if !next.is_valid() || guard.pending == Some(next) {
            return None;
        }
        guard.pending = Some(next);
        guard.dirty = guard.last_saved != Some(next);
        if !guard.dirty {
            return None;
        }
        guard.revision = guard.revision.wrapping_add(1);
        Some(guard.revision)
    }

    fn save_if_revision(&self, revision: u64) {
        let state = {
            let mut guard = self.inner.lock();
            if !guard.dirty || guard.revision != revision {
                return;
            }
            let Some(state) = guard.pending else { return; };
            guard.dirty = false;
            guard.last_saved = Some(state);
            state
        };
        if let Err(error) = save_window_state(state) {
            log::warn(&format!("could not save window state: {error}"));
        }
    }

    pub(crate) fn flush_sync(&self) {
        let state = {
            let mut guard = self.inner.lock();
            if !guard.dirty {
                return;
            }
            let Some(state) = guard.pending else { return; };
            guard.dirty = false;
            guard.last_saved = Some(state);
            state
        };
        if let Err(error) = save_window_state(state) {
            log::warn(&format!("could not save window state: {error}"));
        }
    }
}

fn schedule_window_state_save(app: &tauri::AppHandle, revision: u64) {
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        if let Some(tracker) = handle.try_state::<Arc<WindowBoundsTracker>>() {
            let tracker = Arc::clone(tracker.inner());
            let _ = tokio::task::spawn_blocking(move || tracker.save_if_revision(revision)).await;
        }
    });
}

fn matching_monitor(
    state: WindowBoundsState,
    monitors: &[(i32, i32, u32, u32)],
) -> Option<(i32, i32, u32, u32)> {
    let win_right = state.x.saturating_add(state.width as i32);
    let win_bottom = state.y.saturating_add(state.height as i32);
    let min_w = 80_i32.min(state.width as i32);
    let min_h = 48_i32.min(state.height as i32);
    monitors.iter().copied().find(|&(mx, my, mw, mh)| {
        let mon_right = mx.saturating_add(mw as i32);
        let mon_bottom = my.saturating_add(mh as i32);
        let overlap_w = win_right.min(mon_right).saturating_sub(state.x.max(mx));
        let overlap_h = win_bottom.min(mon_bottom).saturating_sub(state.y.max(my));
        overlap_w >= min_w && overlap_h >= min_h
    })
}

fn restore_window_bounds(
    window: &tauri::WebviewWindow,
    tracker: &WindowBoundsTracker,
) -> bool {
    let Some(saved) = load_window_state() else {
        if let (Ok(size), Ok(pos)) = (window.inner_size(), window.outer_position()) {
            tracker.seed(WindowBoundsState {
                x: pos.x,
                y: pos.y,
                width: size.width,
                height: size.height,
                maximized: window.is_maximized().unwrap_or(false),
            });
        }
        return false;
    };

    let monitors: Vec<(i32, i32, u32, u32)> = window
        .available_monitors()
        .unwrap_or_default()
        .into_iter()
        .map(|m| {
            let pos = m.position();
            let size = m.size();
            (pos.x, pos.y, size.width, size.height)
        })
        .collect();

    let (clamped_w, clamped_h, restore_pos) = if let Some((_, _, mw, mh)) = matching_monitor(saved, &monitors) {
        let w = if mw >= 320 { saved.width.min(mw) } else { saved.width };
        let h = if mh >= 240 { saved.height.min(mh) } else { saved.height };
        (w, h, Some((saved.x, saved.y)))
    } else if let Some(&(_, _, mw, mh)) = monitors.first() {
        let w = if mw >= 320 { saved.width.min(mw) } else { saved.width };
        let h = if mh >= 240 { saved.height.min(mh) } else { saved.height };
        (w, h, None)
    } else {
        (saved.width, saved.height, Some((saved.x, saved.y)))
    };

    let _ = window.set_size(tauri::Size::Physical(tauri::PhysicalSize::new(clamped_w, clamped_h)));
    if let Some((x, y)) = restore_pos {
        let _ = window.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(x, y)));
    }

    let seed_pos = restore_pos
        .or_else(|| window.outer_position().ok().map(|p| (p.x, p.y)))
        .unwrap_or((saved.x, saved.y));
    tracker.seed(WindowBoundsState {
        x: seed_pos.0,
        y: seed_pos.1,
        width: clamped_w,
        height: clamped_h,
        maximized: saved.maximized,
    });
    saved.maximized
}

#[cfg(windows)]
pub(crate) fn trim_process_working_set() {
    use windows::Win32::System::ProcessStatus::K32EmptyWorkingSet;
    use windows::Win32::System::Threading::GetCurrentProcess;

    unsafe {
        let _ = K32EmptyWorkingSet(GetCurrentProcess());
    }
}

#[cfg(windows)]
pub(crate) fn set_webview_memory_target(window: &tauri::WebviewWindow, low: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
    };
    use windows_core::Interface;

    let _ = window.with_webview(move |webview| unsafe {
        if let Ok(core) = webview.controller().CoreWebView2() {
            if let Ok(core19) = core.cast::<ICoreWebView2_19>() {
                let level = if low {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
                } else {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
                };
                let _ = core19.SetMemoryUsageTargetLevel(level);
            }
        }
    });
}

#[cfg(windows)]
pub(crate) fn try_suspend_webview(window: &tauri::WebviewWindow) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_3;
    use webview2_com::TrySuspendCompletedHandler;
    use windows_core::Interface;

    let _ = window.with_webview(|webview| unsafe {
        if let Ok(core) = webview.controller().CoreWebView2() {
            if let Ok(core3) = core.cast::<ICoreWebView2_3>() {
                let handler = TrySuspendCompletedHandler::create(Box::new(|_res, _suspended| Ok(())));
                let _ = core3.TrySuspend(&handler);
            }
        }
    });
}

#[cfg(windows)]
pub(crate) fn resume_webview_and_normal_memory(window: &tauri::WebviewWindow) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_19, ICoreWebView2_3, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
    };
    use windows_core::Interface;

    let _ = window.with_webview(|webview| unsafe {
        if let Ok(core) = webview.controller().CoreWebView2() {
            if let Ok(core3) = core.cast::<ICoreWebView2_3>() {
                let _ = core3.Resume();
            }
            if let Ok(core19) = core.cast::<ICoreWebView2_19>() {
                let _ = core19.SetMemoryUsageTargetLevel(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL);
            }
        }
    });
}

fn restore_main_window(app: &tauri::AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        log::warn("could not find the main window to restore");
        return;
    };
    #[cfg(windows)]
    resume_webview_and_normal_memory(&window);
    if let Err(error) = window.unminimize() {
        log::warn(&format!("could not restore the main window: {error}"));
    }
    if let Err(error) = window.show() {
        log::warn(&format!("could not show the main window: {error}"));
    }
    if let Err(error) = window.set_focus() {
        log::warn(&format!("could not focus the main window: {error}"));
    }
}

/// Treats the OS registration as authoritative without mutating it. In
/// particular, disabling this app in Windows Startup Apps must not be undone
/// by the next launch. Only `set_launch_at_login` changes the registration.
fn reconcile_autostart_preference(app: &tauri::AppHandle) {
    let actual = match autostart::is_enabled(app) {
        Ok(actual) => actual,
        Err(error) => {
            log::warn(&format!(
                "could not read launch-at-login registration at startup: {error}"
            ));
            return;
        }
    };
    if load_app_settings().launch_at_login == actual {
        return;
    }
    if let Err(error) = update_app_settings(|settings| settings.launch_at_login = actual) {
        log::warn(&format!(
            "could not persist launch-at-login registration state: {error}"
        ));
    }
}

/// Native window state also gates background work: WebView2 can keep its
/// document visible and focused after the HWND has been minimized, and macOS
/// needs miniaturize/hide tracking to stop emitting 2s position heartbeats.
fn report_window_state(window: tauri::WebviewWindow, tracker: Arc<WindowBoundsTracker>) {
    use std::cell::Cell;

    #[cfg(windows)]
    {
        use tauri::Emitter;

        #[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
        struct WindowState {
            maximized: bool,
            minimized: bool,
        }

        // The shell's own background work follows the same state: a window that
        // starts minimized must not wait for its first resize to be known as one.
        if let Ok(minimized) = window.is_minimized() {
            commands::window_minimized_changed(window.app_handle(), minimized);
        }
        let last = Cell::new(None);
        let handle = window.clone();
        window.on_window_event(move |event| {
            match event {
                tauri::WindowEvent::Moved(_) => {
                    if let Some(rev) = tracker.capture(&handle) {
                        schedule_window_state_save(handle.app_handle(), rev);
                    }
                    return;
                }
                tauri::WindowEvent::CloseRequested { .. } | tauri::WindowEvent::Destroyed => {
                    let _ = tracker.capture(&handle);
                    tracker.flush_sync();
                    return;
                }
                tauri::WindowEvent::Resized(_) => {}
                _ => return,
            }
            if let Some(rev) = tracker.capture(&handle) {
                schedule_window_state_save(handle.app_handle(), rev);
            }
            let Ok(maximized) = handle.is_maximized() else {
                return;
            };
            let Ok(minimized) = handle.is_minimized() else {
                return;
            };
            let state = WindowState { maximized, minimized };
            let previous: Option<WindowState> = last.replace(Some(state));
            if previous != Some(state) {
                let _ = handle.emit("window-state", state);
            }
            if previous.map(|previous| previous.minimized) != Some(minimized) {
                commands::window_minimized_changed(handle.app_handle(), minimized);
                if minimized {
                    set_webview_memory_target(&handle, true);
                    tray::minimized(handle.app_handle());
                    trim_process_working_set();
                } else {
                    resume_webview_and_normal_memory(&handle);
                }
            }
        });
    }

    #[cfg(not(windows))]
    {
        let initial = window.is_minimized().unwrap_or(false)
            || !window.is_visible().unwrap_or(true);
        commands::window_minimized_changed(window.app_handle(), initial);
        let last = Cell::new(Some(initial));
        let handle = window.clone();
        window.on_window_event(move |event| {
            match event {
                tauri::WindowEvent::Moved(_) => {
                    if let Some(rev) = tracker.capture(&handle) {
                        schedule_window_state_save(handle.app_handle(), rev);
                    }
                    return;
                }
                tauri::WindowEvent::CloseRequested { .. } | tauri::WindowEvent::Destroyed => {
                    let _ = tracker.capture(&handle);
                    tracker.flush_sync();
                    return;
                }
                tauri::WindowEvent::Resized(_) => {
                    if let Some(rev) = tracker.capture(&handle) {
                        schedule_window_state_save(handle.app_handle(), rev);
                    }
                }
                tauri::WindowEvent::Focused(_) => {}
                _ => return,
            }
            let minimized = handle.is_minimized().unwrap_or(false)
                || !handle.is_visible().unwrap_or(true);
            if last.replace(Some(minimized)) != Some(minimized) {
                commands::window_minimized_changed(handle.app_handle(), minimized);
            }
        });
    }
}

fn release_runtime_worker<T>(wait: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    if Handle::try_current().is_ok_and(|handle| handle.runtime_flavor() == RuntimeFlavor::MultiThread) {
        tokio::task::block_in_place(wait)
    } else {
        wait()
    }
}

fn wait_for_exit_checkpoint(
    checkpoint: impl Future<Output = Result<(), String>> + Send + 'static,
) -> Result<(), String> {
    let (done, result) = std::sync::mpsc::channel();
    // The Windows updater invokes its exit callback on a Tokio worker.
    // Schedule the checkpoint without entering that runtime recursively.
    let task = tauri::async_runtime::spawn(async move {
        let _ = done.send(checkpoint.await);
    });
    match release_runtime_worker(|| result.recv_timeout(Duration::from_millis(300))) {
        Ok(result) => result,
        Err(error) => {
            task.abort();
            Err(error.to_string())
        }
    }
}

fn checkpoint_soloist_cursor(app: &tauri::AppHandle) {
    let Some(router) = app.try_state::<Arc<playback_router::PlaybackRouter>>() else { return; };
    if !router.is_soloist_backend() {
        return;
    }
    let router = Arc::clone(router.inner());
    let app = app.clone();
    if let Err(error) = wait_for_exit_checkpoint(async move {
        router.checkpoint_soloist_cursor(&app).await
    }) {
        log::warn(&format!("could not checkpoint the Spotify Soloist cursor: {error}"));
    }
}

#[cfg(not(test))]
fn force_exit_process() -> ! {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        unsafe {
            let _ = TerminateProcess(GetCurrentProcess(), 0);
        }
    }
    std::process::exit(0)
}

#[cfg(not(test))]
fn spawn_exit_watchdog(name: &str, timeout: Duration, reason: &'static str) {
    let _ = std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            std::thread::sleep(timeout);
            log::warn(reason);
            log::flush_sync(Duration::from_millis(150));
            force_exit_process();
        });
}

pub(crate) fn shutdown_for_exit(app: &tauri::AppHandle) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static SHUTDOWN_STARTED: AtomicBool = AtomicBool::new(false);
    if SHUTDOWN_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }

    #[cfg(not(test))]
    spawn_exit_watchdog(
        "exit-watchdog",
        Duration::from_secs(10),
        "shutdown watchdog timed out; forcing process exit",
    );

    if let Some(tracker) = app.try_state::<Arc<WindowBoundsTracker>>() {
        tracker.flush_sync();
    }
    checkpoint_soloist_cursor(app);
    if let Some(soloist) = app.try_state::<Arc<soloist::SoloistManager>>() {
        soloist.shutdown_sync();
    }
    if let Some(host) = app.try_state::<Arc<EngineHost>>() {
        host.shutdown_engine();
    }
    media_keys::shutdown();
    #[cfg(windows)]
    tray::shutdown(app);
    log::info("shutdown complete");
    log::flush_sync(Duration::from_millis(200));

    // Once state/logs are flushed and child processes are stopped, ensure
    // runtime/COM teardown cannot leave a headless process stuck in Task Manager.
    #[cfg(not(test))]
    spawn_exit_watchdog(
        "post-exit-watchdog",
        Duration::from_millis(1500),
        "post-shutdown runtime teardown stalled; forcing process exit",
    );
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    log::init(app::logs_dir());
    // Before anything reads the account's state: a presentation run must
    // never start as an ordinary one because its file was unusable.
    match presentation::from_environment() {
        Ok(Some(presentation)) => {
            log::info(&format!("presentation mode: {} library items", presentation.library.len()));
            presentation::install(Some(presentation));
        }
        Ok(None) => {}
        Err(error) => {
            log::error(&format!("presentation mode could not start: {error}"));
            eprintln!("Spotifine: presentation mode could not start: {error}");
            std::process::exit(2);
        }
    }
    let mut context = tauri::tauri_build_context!();
    if presentation::active() {
        // A private webview: search memory, pins and every other stored
        // preference start empty, and nothing the window stores outlives it.
        for window in &mut context.config_mut().app.windows {
            window.incognito = true;
        }
    }
    let commands: fn(tauri::ipc::Invoke<tauri::Wry>) -> bool = tauri::generate_handler![
        commands::check_for_update,
        commands::relaunch_app,
        commands::play,
        commands::set_window_visible,
        commands::set_window_fullscreen,
        commands::pause,
        commands::next,
        commands::previous,
        commands::seek,
        commands::set_volume,
        commands::set_shuffle,
        commands::set_repeat,
        commands::set_playback_speed,
        commands::play_queue,
        commands::play_playlist_row,
        commands::playlist_queue_status,
        commands::resume_playlist_queue,
        commands::play_only_track,
        commands::play_dj,
        commands::dj_suggestions,
        commands::request_dj,
        commands::preview_track_edit,
        commands::restore_preview,
        commands::play_queue_index,
        commands::add_queue,
        commands::add_queue_batch,
        commands::play_next,
        commands::remove_queue,
        commands::move_queue,
        commands::get_history,
        commands::clear_history,
        commands::get_track_waveform,
        commands::cancel_track_waveform,
        commands::get_track_edit,
        commands::save_track_edit,
        commands::delete_track_edit,
        commands::set_playlist_track_edit_enabled,
        commands::set_playlist_track_excluded,
        commands::search,
        commands::browse_playlist,
        commands::hydrate_library_covers,
        commands::browse_radio,
        commands::browse_playlist_recommendations,
        commands::browse_track,
        commands::browse_album,
        commands::browse_artist,
        commands::browse_artist_songwriter,
        commands::browse_artist_catalogue,
        commands::browse_liked_songs,
        commands::browse_show,
        commands::show_episode_index,
        commands::show_episode_rows,
        commands::search_show_episodes,
        commands::play_show_episodes,
        commands::close_show,
        commands::browse_episode,
        commands::browse_profile,
        commands::browse_profile_name,
        commands::browse_track_credits,
        commands::browse_canvas,
        commands::browse_followed_artists,
        commands::browse_new_releases,
        commands::browse_saved_shows,
        commands::create_playlist,
        commands::rename_playlist,
        commands::delete_playlist,
        commands::follow_playlist,
        commands::create_folder,
        commands::rename_folder,
        commands::delete_folder,
        commands::move_library_item,
        commands::add_playlist_tracks,
        commands::remove_playlist_tracks,
        commands::reorder_playlist_tracks,
        commands::login,
        commands::logout,
        commands::set_normalisation,
        commands::set_crossfade_ms,
        commands::set_spotify_listening_enabled,
        commands::personal_api_status,
        commands::personal_api_configure,
        commands::personal_api_authorize,
        commands::personal_api_disconnect,
        commands::personal_api_contains,
        commands::personal_api_set_saved,
        commands::personal_api_devices,
        local_files::local_library,
        local_files::import_local_files,
        local_files::save_local_tags,
        local_files::export_local_file,
        sleep_timer::get_sleep_timer,
        sleep_timer::set_sleep_timer,
        commands::select_output,
        commands::get_state,
        commands::refresh_library_order,
        commands::get_cache_stats,
        commands::clear_cache,
        commands::set_audio_cache_limit,
        commands::set_launch_at_login,
        commands::set_start_minimized,
        commands::set_minimize_to_tray,
        commands::set_animated_canvas,
        commands::set_canvas_background_playback,
        commands::set_devices_enabled,
        commands::set_dj_skip_commentary,
        commands::set_local_files_enabled,
        commands::set_setup_completed,
        commands::soloist_status,
        commands::set_soloist_device_name,
        commands::soloist_exclusive_supported,
        commands::soloist_exclusive_outputs,
        commands::set_soloist_exclusive_output,
        commands::set_soloist_exclusive_mode,
        commands::set_soloist_audio_quality,
        commands::refresh_soloist_audio_quality,
        commands::set_playback_backend,
        commands::soloist_set_api_key,
        commands::soloist_clear_api_key,
        commands::soloist_install_or_update,
        commands::soloist_reset_session,
        commands::enable_account_canvas,
        commands::touch_playlist,
        commands::touch_playlist_activity,
        commands::get_track_playlists,
        commands::get_presentation,
        commands::get_audio_diagnostics,
        commands::reset_soloist_io,
        commands::get_process_memory,
        commands::set_taskbar_icon,
        commands::reset_taskbar_icon,
    ];
    tauri::Builder::default()
        // This MUST be the first plugin: its second-process callback runs
        // before setup, so no duplicate state or playback engine is created.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            #[cfg(windows)]
            tray::open(app);
            #[cfg(not(windows))]
            restore_main_window(app);
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(autostart::init())
        // A presentation run refuses its writes here, before any command runs.
        .invoke_handler(move |invoke| {
            if presentation::refuses(invoke.message.command()) {
                invoke.resolver.reject(presentation::REFUSAL);
                return true;
            }
            commands(invoke)
        })
        .setup(|app| {
            let _ = renderer_engine::LOCAL_FILE_RESOLVER.set(local_files::resolve);
            let startup_settings = load_app_settings();

            let runtime = tauri::async_runtime::handle();
            let (host, lines) = EngineHost::start(runtime.inner())
                .map_err(std::io::Error::other)?;
            app.manage(host.clone());

            // Check OS launch-at-login registration off the UI thread.
            let autostart_app = app.handle().clone();
            tauri::async_runtime::spawn_blocking(move || {
                reconcile_autostart_preference(&autostart_app);
            });

            let window_tracker = Arc::new(WindowBoundsTracker::default());
            app.manage(window_tracker.clone());

            #[cfg(windows)]
            let tray_ready = tray::setup(app.handle(), startup_settings.minimize_to_tray);
            if let Some(window) = app.get_webview_window("main") {
                if startup_settings.taskbar_icon_custom {
                    if let Err(error) = taskbar_icon::restore(&window) {
                        log::warn(&format!("could not apply the custom taskbar icon: {error}"));
                    }
                }
                let restore_maximized = restore_window_bounds(&window, &window_tracker);
                #[cfg(windows)]
                {
                    if startup_settings.start_minimized {
                        if let Err(error) = window.minimize() {
                            log::warn(&format!(
                                "could not minimize the main window at startup: {error}"
                            ));
                        }
                    }
                    // Keep the configured hidden window iconic for tray startup.
                    // A missing icon or failed minimize must leave it reachable.
                    let start_in_tray = tray_ready && startup_settings.start_minimized
                        && window.is_minimized().unwrap_or(false);
                    if start_in_tray {
                        set_webview_memory_target(&window, true);
                        try_suspend_webview(&window);
                    } else {
                        if let Err(error) = window.show() {
                            log::warn(&format!("could not show the main window at startup: {error}"));
                        }
                        if !startup_settings.start_minimized && restore_maximized {
                            if let Err(error) = window.maximize() {
                                log::warn(&format!("could not maximize the main window at startup: {error}"));
                            }
                        }
                    }
                }
                #[cfg(not(windows))]
                {
                    // macOS requires ordering/showing the window before calling
                    // `minimize()`, and never calling `show()` afterward.
                    if let Err(error) = window.show() {
                        log::warn(&format!("could not show the main window at startup: {error}"));
                    }
                    if startup_settings.start_minimized {
                        if let Err(error) = window.minimize() {
                            log::warn(&format!(
                                "could not minimize the main window at startup: {error}"
                            ));
                        }
                    } else if restore_maximized {
                        if let Err(error) = window.maximize() {
                            log::warn(&format!("could not maximize the main window at startup: {error}"));
                        }
                    }
                }
            } else {
                log::warn("could not find the main window at startup");
            }

            // Keep ONLY `playlist_list.json` synchronous for first paint;
            // `playlist_membership.json` and `tracks/index.json` load
            // asynchronously via `spawn_blocking` in parallel with engine boot.
            let mut state = AppState::new(data_dir());
            let startup_account = state.select_last_account_list_only();
            app.manage(Mutex::new(state));
            if let Some((account, expected_generation, dir, gate)) = startup_account {
                let load_app = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    struct GateGuard(Arc<tokio::sync::watch::Sender<bool>>);
                    impl Drop for GateGuard {
                        fn drop(&mut self) {
                            self.0.send_replace(true);
                        }
                    }
                    let _guard = GateGuard(gate);
                    let loaded = tokio::task::spawn_blocking(move || {
                        (app::load_membership(&dir), app::load_tracks_index(&dir))
                    })
                    .await;
                    if let Ok((memberships, tracks_index)) = loaded {
                        let managed = load_app.state::<Mutex<AppState>>();
                        let mut guard = managed.lock();
                        if guard.account_generation == expected_generation && guard.me_id == account {
                            guard.memberships = memberships;
                            guard.tracks_index = tracks_index;
                        }
                    }
                });
            }

            if let Some(window) = app.get_webview_window("main") {
                report_window_state(window, window_tracker);
            }
            let personal = personal_api::PersonalApi::new().map_err(std::io::Error::other)?;
            app.manage(personal.clone());

            let soloist = soloist::SoloistManager::new(
                app::soloist_dir(),
                startup_settings.audio_cache_limit_mb,
            );
            app.manage(soloist.clone());
            let mut soloist_status_rx = soloist.subscribe_status();
            let soloist_status_app = app.handle().clone();
            let soloist_status_mgr = soloist.clone();
            tauri::async_runtime::spawn(async move {
                use tauri::Emitter;
                loop {
                    match soloist_status_rx.recv().await {
                        Ok(status) => {
                            let _ = soloist_status_app.emit("soloist-status", status);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let _ = soloist_status_app.emit("soloist-status", soloist_status_mgr.status());
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });

            let soloist_backend = startup_settings.playback_backend == "soloist";

            let router = playback_router::PlaybackRouter::new(
                host.clone(),
                personal,
                soloist,
                startup_settings.devices_enabled,
                soloist_backend,
                startup_settings.dj_skip_commentary,
            );
            app.manage(router.clone());
            tauri::async_runtime::spawn(audio_cache::maintain(app.handle().clone()));
            let output_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                router.initialize_soloist_backend().await;
                router.watch(output_app).await;
            });

            // Souvlaki needs the native window handle on Windows. On macOS it
            // attaches to the app's event loop without one.
            if let Some(window) = app.get_webview_window("main") {
                #[cfg(windows)]
                match window.hwnd() {
                    Ok(hwnd) => {
                        media_keys::init(app.handle().clone(), host.clone(), Some(hwnd.0 as usize));
                        taskbar_thumbs::init(app.handle().clone(), hwnd.0 as usize);
                    }
                    Err(error) => log::warn(&format!(
                        "could not get the main window handle for media keys: {error}"
                    )),
                }
                #[cfg(target_os = "macos")]
                {
                    let _ = window;
                    media_keys::init(app.handle().clone(), host.clone(), None);
                }
            } else {
                log::warn("could not find the main window for media keys");
            }

            // Mirror engine state into AppState and the frontend.
            let app_handle = app.handle().clone();
            tauri::async_runtime::spawn(commands::consume_states(app_handle, lines));
            #[cfg(windows)]
            tauri::async_runtime::spawn(async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                trim_process_working_set();
            });
            Ok(())
        })
        .register_asynchronous_uri_scheme_protocol("cover", |context, request, responder| {
            let local = request.uri().path().trim_start_matches('/').starts_with("local-cover-")
                .then(|| context.app_handle().state::<Mutex<AppState>>().lock().library_dir());
            tauri::async_runtime::spawn(async move {
                responder.respond(covers::serve_cover(request, local).await);
            });
        })
        .build(context)
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            if let tauri::RunEvent::Exit = event {
                shutdown_for_exit(app_handle);
            }
        });
}

#[cfg(test)]
#[tokio::test]
async fn updater_exit_checkpoint_works_from_a_runtime_worker() {
    let result = tauri::async_runtime::spawn(async {
        wait_for_exit_checkpoint(async { Err("could not save cursor".into()) })
    }).await.unwrap();
    assert_eq!(result.unwrap_err(), "could not save cursor");
}

#[cfg(test)]
#[test]
fn matching_monitor_accepts_visible_multi_monitor_and_rejects_offscreen() {
    let monitors = [(0, 0, 1920, 1080), (-1920, 0, 1920, 1080)];
    let left_screen = WindowBoundsState { x: -1600, y: 100, width: 1200, height: 800, maximized: false };
    assert_eq!(matching_monitor(left_screen, &monitors), Some((-1920, 0, 1920, 1080)));

    let disconnected = WindowBoundsState { x: 2500, y: 100, width: 1200, height: 800, maximized: false };
    assert_eq!(matching_monitor(disconnected, &monitors), None);
}
