//! One output owner for UI commands and system media keys.
//!
//! While a Spotify device plays, the engine stays paused and remains the only
//! queue model: every edit goes to it. Spotify holds a window of the engine's
//! order as the `uris` of one play request, so the device can play through and
//! use its own Next button. Replacing a window can rebuffer: Spotify provides
//! no atomic queue replacement or ordering guarantee across Player endpoints.
//! The router keeps an occurrence cursor, never a second durable queue.
mod autoplay;
mod local_audio;
use local_audio::FilePlayback;
use crate::local_files::is_import;

use std::collections::HashSet;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use reqwest::Method;
use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::{oneshot, Mutex as AsyncMutex, Notify};

use crate::app::AppState;
use crate::engine_host::{EngineHost, PlayedPlaylistRow, PlaylistRowStart, StateLine};
use crate::media_keys;
use crate::personal_api::{self, player_path, Device, PersonalApi, PlayerState};
use crate::soloist::{SessionEvent, SoloistCommand, SoloistEntity, SoloistEvent, SoloistManager, SoloistStatus};
use renderer_engine::HistoryEvent;
use renderer_engine::dj::{AI_DJ_CONTEXT_URI, DJ_REQUEST_MEDIA, is_dj_context_uri};
use crate::types::{
    ConnectDevice, LoopRange, PlaybackEvent, PlaybackState, PlaylistRows, TimeRange,
    Track,
};

/// Spotify starts at most 100 `uris` from one play request.
const WINDOW: usize = 100;
/// Cap sequential `POST /me/player/queue` calls on a foreign queue so a huge
/// batch cannot hammer Spotify's rate limits.
const MAX_SPOTIFY_QUEUE_BATCH: usize = 50;
/// A track change extends the window once fewer entries than this remain.
const LOW_WATER: usize = 10;
/// Spotify can keep reporting the previous item for a few seconds after a
/// command; until then a disagreeing reading is retried, not believed.
const GRACE: Duration = Duration::from_secs(8);
/// While the window is visible the device is read this often, playing or paused.
const VISIBLE_POLL: Duration = Duration::from_secs(4);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Activation is complete only once Spotify exposes the receiver to Player.
const CONNECT_VISIBILITY_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_VISIBILITY_POLL: Duration = Duration::from_millis(500);
/// A start Spotify has not accepted by then is dropped: the selection waits
/// for Play instead of starting long after it was made.
const START_DEADLINE: Duration = Duration::from_secs(90);
/// The last window entry counts as finished this close to its projected end.
const END_SLACK_MS: u32 = 1500;
/// A reading this close to the projected playhead is no news.
const DRIFT_MS: u32 = 1500;
/// Revisions cross the JavaScript bridge as exactly representable integers.
const MAX_REVISION: u64 = (1 << 53) - 1;
const LOCAL_ONLY: &str = "Playback speed and track-editor previews require This computer; Spotify devices play original audio";
const SOLOIST_BUILTIN_ONLY: &str = "Playback speed and song edits require the Built-in engine; switch playback engine in Settings to use them";
const SOLOIST_PREQUEUE_LEAD_MS: u32 = 20_000;
const SOLOIST_START_TIMEOUT: Duration = Duration::from_secs(20);
/// The account's crossfade can differ from the locally configured duration.
const SOLOIST_CROSSFADE_WINDOW_MS: u32 = renderer_engine::MAX_CROSSFADE_MS;
const SOLOIST_HANDOFF_GRACE: Duration = Duration::from_millis(1_500);
/// When the next track has already been handed off via `AddToQueue` and Soloist
/// has not reported `idle`, allow plenty of headroom (exceeding Spotify's 12 s max
/// crossfade) so Soloist completes its transition without a `PlayUri` cut.
const SOLOIST_PREQUEUED_COMPLETION_GRACE: Duration = Duration::from_secs(15);
const FOREIGN_QUEUE: &str = "This queue belongs to the Spotify app on that device; edit it there, or play something from here";
const MOVED_AWAY: &str = "Spotify playback moved away from the selected device; reselect a device or This computer";
const RELEASED: &str = "The selected output was released";
const UNCONFIRMED_COMPUTER: &str = "Spotify did not confirm this computer as the active device. Try again.";
const DEVICES_OFF: &str = "Spotify devices are turned off in Settings";

pub const AI_DJ_PLAYLIST_ID: &str = "37i9dQZF1EYkqdzj48dyYq";
pub const AI_DJ_LOCAL_CONTEXT: &str = "playlist:37i9dQZF1EYkqdzj48dyYq";
const DJ_REQUIRES_SOLOIST: &str = "Spotify AI DJ requires the Spotify Soloist playback engine (or a Spotify Connect device). Switch Playback engine to Spotify Soloist in Settings.";
const DJ_REMOTE_UNSUPPORTED: &str = "Spotify's Web API does not allow starting AI DJ remotely on this device. Start AI DJ in the Spotify app on that device, or switch to This computer with Spotify Soloist.";
const DJ_QUEUE_MANAGED: &str = "The queue is managed by Spotify DJ.";
const MAX_CONSECUTIVE_DJ_SKIPS: u32 = 3;
const DJ_SKIP_COOLDOWN: Duration = Duration::from_millis(500);

fn is_dj_commentary_uri(uri: &str) -> bool {
    !uri.is_empty()
        && uri != AI_DJ_CONTEXT_URI
        && !uri.starts_with("spotify:track:")
        && !uri.starts_with("spotify:episode:")
}

fn dj_placeholder_track() -> Track {
    Track {
        id: AI_DJ_PLAYLIST_ID.to_owned(),
        uri: AI_DJ_CONTEXT_URI.to_owned(),
        name: "DJ".to_owned(),
        artist_names: vec!["Spotify".to_owned()],
        context: AI_DJ_LOCAL_CONTEXT.to_owned(),
        ..Track::default()
    }
}

fn dj_commentary_track() -> Track {
    Track {
        id: "dj-commentary".to_owned(),
        uri: "spotify:dj:commentary".to_owned(),
        name: "DJ Commentary".to_owned(),
        artist_names: vec!["Spotify DJ".to_owned()],
        context: AI_DJ_LOCAL_CONTEXT.to_owned(),
        ..Track::default()
    }
}

pub enum Action {
    Play, Pause, Toggle, Next, Previous, Seek(u32), Volume(u8), Shuffle(bool), Repeat(String), Speed(f32),
    /// Rows, start index, context, automatic start, start paused.
    Queue(Vec<Track>, usize, String, bool, bool), Index(usize), Add(Track, String), AddBatch(Vec<Track>, String), PlayNext(Track, String), Remove(usize), Move(usize, usize),
    Preview(Track, Vec<TimeRange>, Option<LoopRange>, u32, u64),
    RestorePreview(u64),
    ResumePlaylistQueue(String, Option<Vec<(String, Option<i64>)>>),
    PlayOnlyTrack(Track, String),
    PlayDj,
}

/// A queue command for the paused engine. None of these load audio, except
/// that removing the engine's own current row loads its replacement paused.
pub(crate) enum EngineOp<'a> {
    Restore { queue: &'a [Track], index: usize, position_ms: u32, context: &'a str, automatic: bool },
    Cursor { index: usize, position_ms: u32, preserve_playlist: bool },
    SelectPausedRow(usize),
    Add(&'a Track, &'a str),
    AddBatch(&'a [Track], &'a str),
    PlayNext(&'a Track, &'a str, Option<usize>, usize),
    Remove(usize),
    Move(usize, usize),
    Shuffle(bool),
    Repeat(&'a str),
    PlayOnlyTrack(&'a Track, &'a str),
    ResumePlaylistQueue(&'a str, Option<&'a [(String, Option<i64>)]>),
}

/// The engine after an operation, read consistently with its order.
pub(crate) struct EngineView {
    /// The state the operation produced; `None` when it changed nothing.
    state: Option<PlaybackState>,
    /// The engine's order after its own current row.
    upcoming: Vec<usize>,
    repeat_current_on_eof: bool,
}

/// Everything the router does outside itself, so the decisions can be driven
/// against a local HTTP mock and an in-memory engine in tests.
pub(crate) trait Host: Sync {
    /// One Spotify Web API request; `None` is an empty answer.
    fn spotify(&self, method: Method, path: String, body: Option<Value>) -> impl Future<Output = Result<Option<Value>, String>> + Send;
    fn cloud_devices(&self) -> impl Future<Output = Result<Vec<Device>, String>> + Send;
    fn discover_connect_devices(&self) -> impl Future<Output = Result<Vec<ConnectDevice>, String>> + Send;
    fn activate_connect_device(&self, device_id: &str) -> impl Future<Output = Result<(), String>> + Send;
    /// Applies `op` to the engine queue, then reads the engine back.
    fn engine(&self, op: Option<EngineOp<'_>>) -> impl Future<Output = Result<EngineView, String>> + Send;
    fn exclusions(&self, context: &str) -> impl Future<Output = Result<Vec<String>, String>> + Send;
    fn pause_engine(&self) -> impl Future<Output = Result<(), String>> + Send;
    fn save_soloist_cursor(&self, index: usize, position_ms: u32) -> impl Future<Output = Result<(), String>> + Send;
    fn local(&self, action: Action) -> impl Future<Output = Result<(), String>> + Send;
    fn playlist_row(&self, selection: PlaylistRows<Vec<Track>>, index: usize, context: &str, output: &str, start: PlaylistRowStart)
        -> impl Future<Output = Result<Option<PlayedPlaylistRow>, String>> + Send;
    fn local_state(&self) -> PlaybackState;
    /// Shows the engine's own state, rows included.
    fn publish_local(&self);
    fn emit<S: Serialize + Clone>(&self, event: &str, payload: S);
    fn media(&self, state: &PlaybackState);
    fn media_position(&self, position_ms: u32);
    fn soloist_logged_in(&self) -> Result<(), String>;
    fn open_import(&self, uri: String, position_ms: u32, volume: u8, changed: Arc<Notify>)
        -> impl Future<Output = Result<FilePlayback, String>> + Send;
    fn soloist_is_active(&self) -> bool;
    fn soloist_device_id(&self) -> impl Future<Output = Option<String>> + Send;
    fn soloist_confirm_active(&self, session_id: u64) -> impl Future<Output = Result<bool, String>> + Send;
    fn soloist_activate(&self, session_id: u64) -> impl Future<Output = Result<bool, String>> + Send;
    fn soloist_session_id(&self) -> u64;
    fn soloist_send(&self, session_id: u64, cmd: SoloistCommand) -> impl Future<Output = Result<(), String>> + Send;
    fn soloist_set_initial_volume(&self, percent: u8);
    fn set_engine_volume(&self, percent: u8) -> impl Future<Output = Result<(), String>> + Send;
    fn history(&self, _event: HistoryEvent) {}
    fn recover_soloist(&self, _reason: &str) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind { Prepared, Owned, Foreign }

enum Mode {
    /// The paused local queue waits for Play before Spotify hears anything.
    Prepared,
    /// Spotify plays a window of the engine's order.
    Owned(Window),
    /// Something else plays there (the phone started it): shown, not managed.
    Foreign,
}

/// The URIs Spotify holds from the router's last play request.
struct Window {
    /// The engine row behind each URI; `None` once that row was removed.
    rows: Vec<Option<usize>>,
    uris: Vec<String>,
    /// The entry Spotify plays.
    at: usize,
    /// A paused edit changed the order; the next Play sends it.
    stale: bool,
    /// A newer selection's start expired: entries that name no row are shown
    /// as staged from now on, never restarted.
    expired: bool,
}

/// What the router's own last command should make Spotify report.
struct Pending {
    since: Instant,
    uri: Option<String>,
    playing: Option<bool>,
    position_ms: Option<u32>,
    transfer: bool,
    retries: u32,
}

/// Desired start, retained until Spotify accepts its window. It is never an
/// occurrence mapping for the previously applied window.
struct StartIntent {
    current: usize,
    position_ms: u32,
    /// When the selection was made; retries keep it, see [`START_DEADLINE`].
    since: Instant,
}

/// What the webview and the media session were last shown, so a reading that
/// only confirms it publishes nothing.
struct Shown {
    playing: bool,
    volume: u8,
    shuffle: bool,
    repeat: String,
    error: String,
    /// The playhead shown, and when.
    position_ms: u32,
    at: Instant,
    /// Index, URI, duration and device name; a transport-only publish leaves
    /// them as they were.
    row: Option<(Option<usize>, String, u32, String)>,
}

struct Remote {
    /// What the window shows. While the engine's order plays, `queue` is the
    /// engine's rows, `current_index` the device's row and `upcoming` the
    /// order from it.
    state: PlaybackState,
    mode: Mode,
    /// The engine's own current row. It stays put while the device advances.
    anchor: Option<usize>,
    /// The engine's order after `anchor`.
    engine_revision: u64,
    plan: Vec<usize>,
    /// Rows the device has played since `anchor`: shuffle's spent draws.
    consumed: HashSet<usize>,
    supports_volume: bool,
    anchored: Instant,
    published_queue: Option<u64>,
    published_order: Option<u64>,
    shown: Option<Shown>,
    polling: bool,
    pending: Option<Pending>,
    start_intent: Option<StartIntent>,
    failures: u32,
    repeat_dirty: bool,
    pause_dirty: bool,
    /// The window was looked at again: read the device now, Spotify's own
    /// queue included.
    refresh: bool,
}

#[derive(Clone, Copy)]
enum Remap { Keep, Insert(usize), Remove(usize), Move(usize, usize) }

impl Remap {
    /// Where engine row `row` sits after the edit; `None` once it is gone.
    fn apply(self, row: usize) -> Option<usize> {
        match self {
            Remap::Keep => Some(row),
            Remap::Insert(at) => Some(if row >= at { row + 1 } else { row }),
            Remap::Remove(removed) => match row.cmp(&removed) {
                std::cmp::Ordering::Less => Some(row),
                std::cmp::Ordering::Equal => None,
                std::cmp::Ordering::Greater => Some(row - 1),
            },
            Remap::Move(from, to) => Some(if row == from { to }
                else if from < row && row <= to { row - 1 }
                else if to <= row && row < from { row + 1 }
                else { row }),
        }
    }
}

impl Remote {
    fn new(state: PlaybackState, supports_volume: bool) -> Self {
        Self {
            anchor: state.current_index,
            engine_revision: state.queue_revision,
            plan: state.upcoming.to_vec(),
            state,
            mode: Mode::Prepared,
            consumed: HashSet::new(),
            supports_volume,
            anchored: Instant::now(),
            published_queue: None,
            published_order: None,
            shown: None,
            polling: false,
            pending: None,
            start_intent: None,
            failures: 0,
            repeat_dirty: false,
            pause_dirty: false,
            refresh: false,
        }
    }

    fn kind(&self) -> Kind {
        match self.mode { Mode::Prepared => Kind::Prepared, Mode::Owned(_) => Kind::Owned, Mode::Foreign => Kind::Foreign }
    }

    fn position(&self) -> u32 { projected_position(&self.state, self.anchored.elapsed()) }

    fn rebase(&mut self) {
        self.state.position_ms = self.position();
        self.anchored = Instant::now();
    }

    /// Records a publish; `full` when it carried the row fields too.
    fn record_shown(&mut self, full: bool) {
        let state = &self.state;
        let row = if full {
            Some((state.current_index, state.current_uri.clone(), state.duration_ms, state.output_device_name.clone()))
        } else {
            self.shown.take().and_then(|shown| shown.row)
        };
        self.shown = Some(Shown { playing: state.playing, volume: state.volume, shuffle: state.shuffle, repeat: state.repeat.clone(),
            error: state.error.clone(), position_ms: state.position_ms, at: self.anchored, row });
    }

    /// Whether everything last shown still holds: the same rows, row and
    /// settings, and a playhead where the shown one projects.
    fn still_shown(&self) -> bool {
        let Some(shown) = &self.shown else { return false; };
        let state = &self.state;
        shown.row.as_ref().is_some_and(|(index, uri, duration, device)| *index == state.current_index
            && *uri == state.current_uri && *duration == state.duration_ms && *device == state.output_device_name)
            && self.published_queue == Some(state.queue_revision) && self.published_order == Some(state.order_revision)
            && shown.playing == state.playing && shown.volume == state.volume && shown.shuffle == state.shuffle
            && shown.repeat == state.repeat && shown.error == state.error
            && project(shown.position_ms, shown.playing, state.duration_ms, shown.at.elapsed()).abs_diff(self.position()) <= DRIFT_MS
    }

    /// The rows after the device's row that Spotify can play, as many as fit.
    /// Under sequential repeat the lap is cycled to fill them, so a short
    /// queue does not need a new window, and a rebuffer, at every track.
    fn window_tail(&self, order: &[usize]) -> Vec<usize> {
        window_tail(&self.state.queue, order, !self.state.shuffle && self.state.repeat == "context")
    }

    /// Spotify plays the window in order; only repeat-one is its own job.
    fn spotify_repeat(&self) -> &'static str { if self.state.repeat == "track" { "track" } else { "off" } }

    fn device_path(&self, endpoint: &str, query: &[(&str, String)]) -> Result<String, String> {
        player_path(&self.state.output_device_id, endpoint, query)
    }

    fn expect(&mut self, uri: Option<String>, playing: Option<bool>) {
        self.pending = Some(Pending { since: Instant::now(), uri, playing, position_ms: None, transfer: false, retries: 0 });
        self.polling = true;
    }

    fn expect_transfer(&mut self, uri: Option<String>, playing: Option<bool>) {
        self.pending = Some(Pending { since: Instant::now(), uri, playing, position_ms: None, transfer: true, retries: 0 });
        self.polling = true;
    }

    fn transfer_pending(&self) -> bool {
        self.pending.as_ref().is_some_and(|p| p.transfer && p.since.elapsed() < GRACE)
    }

    /// Points the view at row `row` of the rows it shows.
    fn show_row(&mut self, row: Option<usize>) {
        self.state.current_index = row.filter(|row| *row < self.state.queue.len());
        match self.state.current_index.map(|row| &self.state.queue[row]) {
            Some(track) => {
                self.state.current_uri.clone_from(&track.uri);
                self.state.context.clone_from(&track.context);
                self.state.duration_ms = track.duration_ms;
            }
            None => {
                self.state.current_uri.clear();
                self.state.context.clear();
                self.state.duration_ms = 0;
            }
        }
    }

    fn adopt_engine(&mut self, view: EngineView) {
        if let Some(engine) = view.state {
            // An unchanged revision names rows the view already holds. An
            // unnamed (zero) revision, or a view of the phone's own rows,
            // takes the engine's rows.
            if engine.queue_revision == 0 || engine.queue_revision != self.engine_revision || self.kind() == Kind::Foreign {
                self.state.queue = engine.queue;
                self.state.queue_revision = next_revision(self.state.queue_revision);
            }
            self.engine_revision = engine.queue_revision;
            self.anchor = engine.current_index;
            self.state.shuffle = engine.shuffle;
            self.state.repeat = engine.repeat;
        }
        self.plan = view.upcoming;
        self.plan.retain(|&row| self.state.queue.get(row).is_some_and(|track| !is_import(track)));
    }

    fn set_order(&mut self, order: Vec<usize>) {
        if *self.state.upcoming != *order {
            self.state.upcoming = order.into();
            self.state.order_revision = next_revision(self.state.order_revision);
        }
    }

    fn order_from(&self, current: Option<usize>, cut: usize) -> Option<Vec<usize>> {
        let anchor = self.anchor.filter(|&row| self.state.queue.get(row).is_some_and(remote_playable));
        order_from(anchor, &self.plan, self.state.shuffle, &self.state.repeat, current, cut, &self.consumed)
    }

    /// Shuffle with repeat has drawn every row of this lap: a new lap is a new
    /// draw, which only the engine makes, and only from a fresh anchor.
    fn lap_spent(&self, current: Option<usize>) -> bool {
        self.state.shuffle && self.state.repeat == "context" && (self.anchor != current || !self.consumed.is_empty())
    }

    fn adopt_transport(&mut self, player: &PlayerState) {
        self.state.playing = player.is_playing;
        self.state.position_ms = player.progress_ms.unwrap_or(0);
        self.state.volume = player.device.volume_percent.unwrap_or(self.state.volume);
        self.state.output_device_name.clone_from(&player.device.name);
        self.state.error.clear();
        self.supports_volume = player.device.supports_volume;
        self.anchored = Instant::now();
    }

    /// Shows the device's item followed by Spotify's own queue.
    fn show_foreign(&mut self, player: Option<&PlayerState>, queue: &[Value]) {
        let is_dj = player
            .and_then(|player| player.context.as_ref())
            .and_then(|context| context.uri.as_deref())
            .is_some_and(is_dj_context_uri);
        let context_label = if is_dj { AI_DJ_LOCAL_CONTEXT } else { "" };
        let mut current = player.and_then(|player| player.item.as_ref()).and_then(|item| track_from_player(item).ok());
        if current.is_none() && is_dj && player.is_some_and(|p| p.is_playing) {
            current = Some(dj_commentary_track());
        }
        if let Some(track) = current.as_mut() {
            if is_dj {
                track.context = context_label.to_owned();
            }
        }
        let offset = usize::from(current.is_some());
        let mut rows = Vec::with_capacity(queue.len() + offset);
        rows.extend(current);
        rows.extend(queue.iter().filter_map(|item| {
            let mut track = track_from_player(item).ok()?;
            if is_dj {
                track.context = context_label.to_owned();
            }
            Some(track)
        }));
        if *self.state.queue != *rows {
            self.state.queue = rows.into();
            self.state.queue_revision = next_revision(self.state.queue_revision);
        }
        self.show_row((offset == 1).then_some(0));
        self.state.context = context_label.to_owned();
        self.set_order((offset..self.state.queue.len()).collect());
        if let Some(duration) = player.and_then(|player| player.item.as_ref()).and_then(|item| item["duration_ms"].as_u64()) {
            self.state.duration_ms = duration.min(u64::from(u32::MAX)) as u32;
        }
    }
}

impl Pending {
    fn met_by(&self, player: Option<&PlayerState>, repeat: Option<&str>) -> bool {
        let Some(player) = player else { return false; };
        self.uri.as_deref().is_none_or(|uri| item_uri(player) == uri)
            && self.playing.is_none_or(|playing| player.is_playing == playing)
            && self.position_ms.is_none_or(|position| player.progress_ms.is_some_and(|progress| {
                let elapsed = if player.is_playing { self.since.elapsed().as_millis().min(u32::MAX as u128) as u32 } else { 0 };
                progress.abs_diff(position.saturating_add(elapsed)) <= 3000
            }))
            && repeat.is_none_or(|repeat| !player.shuffle_state && player.repeat_state == repeat)
    }
}

#[derive(Serialize)]
pub struct DeviceDiscovery {
    devices: Vec<Device>,
    this_computer_active: bool,
    lan_ids: Vec<String>,
    discovery_error: Option<String>,
}

fn merge_devices(mut devices: Vec<Device>, local: Result<Vec<ConnectDevice>, String>, soloist_id: Option<String>) -> DeviceDiscovery {
    let mut seen = HashSet::new();
    let mut this_computer_active = false;
    if let Some(id) = soloist_id {
        // The local backend has its own Connect entry. Names aren't unique.
        this_computer_active = devices.iter().any(|d| d.is_active && d.id.as_ref() == Some(&id));
        seen.insert(id);
    }
    devices.retain(|device| device.id.as_ref().is_none_or(|id| seen.insert(id.clone())));
    let mut lan_ids = Vec::new();
    let discovery_error = local.as_ref().err().cloned();
    if let Ok(local) = local {
        for device in local {
            if !seen.insert(device.id.clone()) { continue; }
            lan_ids.push(device.id.clone());
            devices.push(Device { id: Some(device.id), name: device.name, kind: device.kind,
                is_active: false, is_private_session: false, is_restricted: false,
                volume_percent: None, supports_volume: false });
        }
    }
    DeviceDiscovery { devices, this_computer_active, lan_ids, discovery_error }
}

pub struct PlaybackRouter {
    host: Arc<EngineHost>,
    personal: Arc<PersonalApi>,
    soloist: Arc<SoloistManager>,
    core: Core,
    backend_change: AsyncMutex<()>,
    autoplay: autoplay::Autoplay,
}

impl PlaybackRouter {
    pub fn new(
        host: Arc<EngineHost>,
        personal: Arc<PersonalApi>,
        soloist: Arc<SoloistManager>,
        devices_enabled: bool,
        soloist_backend: bool,
        dj_skip_commentary: bool,
    ) -> Arc<Self> {
        let core = Core::starting();
        core.enabled.store(devices_enabled, Ordering::Relaxed);
        core.soloist_backend.store(soloist_backend, Ordering::Relaxed);
        core.dj_skip_commentary.store(dj_skip_commentary, Ordering::Relaxed);
        Arc::new(Self { host, personal, soloist, core, backend_change: AsyncMutex::new(()), autoplay: autoplay::Autoplay::default() })
    }

    fn app_host<'a>(&'a self, app: &'a AppHandle) -> AppHost<'a> {
        AppHost { app, host: &self.host, personal: &self.personal, soloist: &self.soloist }
    }

    pub fn is_remote(&self) -> bool { self.core.remote.lock().is_some() }

    /// Whether the router currently owns the active playback state (either a
    /// remote Connect device OR the local Spotify Soloist backend).
    pub fn owns_playback(&self) -> bool { self.core.owns_playback() }

    pub fn is_soloist_backend(&self) -> bool { self.core.soloist_backend.load(Ordering::Relaxed) }

    pub fn remote_generation(&self) -> u64 { self.core.remote_generation.load(Ordering::Relaxed) }

    pub async fn set_devices_enabled(&self, app: &AppHandle, enabled: bool) {
        self.core.set_enabled(&self.app_host(app), enabled).await;
    }

    pub async fn set_dj_skip_commentary(&self, app: &AppHandle, enabled: bool) {
        self.core.set_dj_skip_commentary(&self.app_host(app), enabled).await;
    }

    pub(crate) fn watch_dj_reply(&self) -> Option<tokio::sync::watch::Receiver<Option<u64>>> {
        let mut guard = self.core.soloist.lock();
        let local = guard.as_mut()?;
        if !self.core.dj_skip_commentary.load(Ordering::Relaxed)
            || !local.is_dj_mode() || !local.is_active
        {
            return None;
        }
        Some(local.watch_dj_reply())
    }

    pub(crate) async fn set_soloist_backend<T>(
        &self,
        app: &AppHandle,
        enabled: bool,
        persist: impl Future<Output = Result<T, String>> + Send,
    ) -> Result<(T, SoloistStatus), String> {
        let _change = self.backend_change.lock().await;
        let settings = self.core.set_soloist_backend(&self.app_host(app), enabled, persist).await?;
        if enabled {
            let settings = crate::app::load_app_settings();
            self.soloist.set_exclusive_output(settings.soloist_exclusive_output).await;
            self.soloist.set_exclusive_mode(settings.soloist_exclusive_mode).await;
            self.soloist.set_device_name(settings.soloist_device_name).await?;
            self.soloist.set_crossfade_ms(settings.crossfade_ms).await?;
            self.soloist.set_audio_quality(settings.soloist_audio_quality).await?;
        }
        let status = self.soloist.set_enabled(enabled).await;
        Ok((settings, status))
    }

    pub(crate) async fn set_soloist_crossfade(&self, ms: u32) -> Result<(), String> {
        let _change = self.backend_change.lock().await;
        self.soloist.set_crossfade_ms(ms).await?;
        let _operation = self.core.operation.lock().await;
        if let Some(local) = self.core.soloist.lock().as_mut() {
            local.recheck_prequeue();
        }
        self.core.changed.notify_one();
        Ok(())
    }

    pub(crate) async fn initialize_soloist_backend(&self) {
        let _change = self.backend_change.lock().await;
        if self.is_soloist_backend() {
            let settings = crate::app::load_app_settings();
            self.soloist.set_exclusive_output(settings.soloist_exclusive_output).await;
            self.soloist.set_exclusive_mode(settings.soloist_exclusive_mode).await;
            if let Err(error) = self.soloist.set_device_name(settings.soloist_device_name).await {
                crate::log::warn(&format!("could not apply Spotify Connect device name: {error}"));
            }
            if let Err(error) = self.soloist.set_crossfade_ms(settings.crossfade_ms).await {
                crate::log::warn(&format!("could not apply Soloist crossfade preference: {error}"));
            }
            if let Err(error) = self.soloist.set_audio_quality(settings.soloist_audio_quality).await {
                crate::log::warn(&format!("could not apply Soloist audio quality preference: {error}"));
            }
            self.soloist.set_enabled(true).await;
        }
    }

    /// Fence the exit playhead against an in-flight handoff or queue edit.
    pub(crate) async fn checkpoint_soloist_cursor(&self, app: &AppHandle) -> Result<(), String> {
        if self.is_remote() || self.host.restore_is_pending() {
            return Ok(());
        }
        let _operation = self.core.operation.lock().await;
        if self.is_soloist_backend() && !self.is_remote() {
            self.core.save_soloist_cursor(&self.app_host(app)).await?;
        }
        Ok(())
    }

    /// Release early controls only after both the engine and the router have
    /// adopted the real queue. The disk snapshot alone is just a preview.
    pub fn on_engine_state(&self, app: &AppHandle, state: &PlaybackState, restore_failed: bool) {
        self.core.on_engine_state(&self.app_host(app), state, restore_failed);
    }

    pub fn snapshot(&self) -> Option<PlaybackState> { self.core.snapshot() }

    pub fn apply_cache_marks(&self, reset: bool, removed: &[String], added: &[String]) {
        self.core.apply_cache_marks(reset, removed, added);
    }

    pub fn report_error(&self, app: &AppHandle, error: &str) {
        self.core.report_error(&self.app_host(app), error);
    }

    pub async fn select(&self, app: &AppHandle, device_id: Option<String>) -> Result<(), String> {
        self.core.select(&self.app_host(app), device_id).await
    }

    pub async fn devices(&self, app: &AppHandle, cloud_only: bool) -> Result<DeviceDiscovery, String> {
        self.core.devices(&self.app_host(app), cloud_only).await
    }

    pub async fn disconnect(&self, app: &AppHandle) {
        self.core.disconnect(&self.app_host(app)).await;
    }

    pub async fn run(&self, app: &AppHandle, action: Action) -> Result<(), String> {
        self.core.run(&self.app_host(app), action).await
    }

    pub(crate) async fn pause_for_timer(&self, app: &AppHandle, revision: u64) -> Result<(), String> {
        self.core.run_if(&self.app_host(app), Action::Pause, || {
            // Check ownership after waiting for any pending transfer. A late alarm
            // cannot interrupt a replacement timer or a different account.
            let remote = self.core.snapshot();
            let state = app.state::<Mutex<AppState>>();
            let mut state = state.lock();
            state.sleep_timer.take_due(revision)
                && remote.as_ref().unwrap_or(&state.playback).playing
        }).await
    }

    pub(crate) async fn play_playlist_row(
        &self,
        app: &AppHandle,
        selection: PlaylistRows<Vec<Track>>,
        index: usize,
        context: String,
        start: PlaylistRowStart,
    ) -> Result<Option<PlayedPlaylistRow>, String> {
        self.core
            .play_playlist_row(&self.app_host(app), selection, index, &context, start)
            .await
    }

    pub async fn eligibility_changed(&self, app: &AppHandle) {
        self.core.eligibility_changed(&self.app_host(app)).await;
    }

    pub fn set_visible(&self, visible: bool, refresh: bool) { self.core.set_visible(visible, refresh); }

    pub async fn watch(self: Arc<Self>, app: AppHandle) {
        let host = self.app_host(&app);
        let events = self.soloist.subscribe_events();
        tokio::join!(
            self.core.watch_with_soloist(&host, events),
            self.watch_autoplay(&app),
        );
    }
}

const MAX_SOLOIST_HISTORY: usize = 1_000;
const SOLOIST_TICK_BACKOFF: Duration = Duration::from_secs(3);
/// Keep external (DJ / phone-controlled) Soloist queue revisions disjoint from
/// engine revisions (`1..`) so returning to the local queue can never collide
/// with `published_queue` or the frontend's `queueRevision` guard.
const EXTERNAL_REVISION_BASE: u64 = 1 << 52;

fn next_external_revision(revision: u64) -> u64 {
    if (EXTERNAL_REVISION_BASE..MAX_REVISION).contains(&revision) {
        revision + 1
    } else {
        EXTERNAL_REVISION_BASE
    }
}

fn merge_track_metadata(existing: Option<&Track>, mut incoming: Track) -> Track {
    if let Some(prev) = existing.filter(|prev| !incoming.uri.is_empty() && prev.uri == incoming.uri) {
        if incoming.id.is_empty() {
            incoming.id.clone_from(&prev.id);
        }
        if incoming.name.is_empty() {
            incoming.name.clone_from(&prev.name);
        }
        if incoming.artist_names.is_empty() {
            incoming.artist_names.clone_from(&prev.artist_names);
        }
        if incoming.artist_ids.is_empty() {
            incoming.artist_ids.clone_from(&prev.artist_ids);
        }
        if incoming.artist_id.is_empty() {
            incoming.artist_id.clone_from(&prev.artist_id);
        }
        if incoming.album_id.is_empty() {
            incoming.album_id.clone_from(&prev.album_id);
        }
        if incoming.album_name.is_empty() {
            incoming.album_name.clone_from(&prev.album_name);
        }
        if incoming.cover_url.is_empty() {
            incoming.cover_url.clone_from(&prev.cover_url);
        }
        if incoming.duration_ms == 0 {
            incoming.duration_ms = prev.duration_ms;
        }
    }
    incoming
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SoloistMode {
    /// The paused Rust engine owns the canonical queue.
    Local,
    /// Spotify AI DJ owns the queue on Soloist.
    Dj { context_uri: String },
    /// Another Spotify client (e.g. phone) started playback on Soloist;
    /// Spotifine mirrors Soloist's item, transport, and queue without
    /// modifying the paused local engine queue or cursor.
    Foreign { context_uri: String },
}

struct SoloistStart {
    deadline: Instant,
    awaiting_item: bool,
    playing_seen: bool,
    seek_ms: Option<u32>,
}

/// Last playback state mirrored into `Engine::listening_history` for Soloist.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SoloistHistoryPlay {
    uri: String,
    playing: bool,
}

/// Local playback state when the user selects Spotify Soloist as their local
/// playback backend. The paused Rust engine remains the canonical queue,
/// shuffle, exclusion, and checkpoint owner.
struct SoloistLocal {
    state: PlaybackState,
    anchored: Instant,
    file: Option<FilePlayback>,
    /// Engine row currently loaded on Soloist (enables instant Pause/Play).
    loaded_row: Option<usize>,
    /// URI most recently loaded/confirmed on Soloist (survives `soloist_install_view`).
    last_loaded_uri: Option<String>,
    /// The daemon has no queue removal command. Retain the URI even if an edit
    /// removed its row, so a stale handoff is never mistaken for a foreign play.
    prequeued: Option<(Option<usize>, String)>,
    /// Played row history in this session so Previous works under shuffle.
    history: Vec<usize>,
    /// A play request is not active until the daemon identifies the item and starts it.
    start: Option<SoloistStart>,
    /// While a queue check is outstanding, retry only after this deadline.
    tick_backoff_until: Option<Instant>,
    /// Fixed fallback deadline for an unresolved handoff.
    boundary_at: Option<Instant>,
    /// Last repeat mode synced to Soloist (`"track"` or `"off"`).
    synced_repeat: Option<&'static str>,
    /// Whether initial shuffle=false and volume have been synced once.
    synced_session: bool,
    /// Whether Soloist is currently the active Spotify Connect device.
    is_active: bool,
    /// Queue ownership mode for Soloist playback.
    mode: SoloistMode,
    /// Upcoming tracks reported by Soloist while in DJ or foreign mode.
    context_upcoming: Vec<Track>,
    /// Tracks automatic DJ commentary skips to prevent rapid or infinite skip loops.
    dj_commentary_skips: u32,
    dj_last_commentary_skip: Option<Instant>,
    // Only the request that owns this sender can jump within the new DJ set.
    dj_reply: Option<DjReply>,
    history_play: Option<SoloistHistoryPlay>,
    repeat_current_on_eof: bool,
    published_queue: Option<u64>,
    published_order: Option<u64>,
}

struct DjReply {
    original_uri: Option<String>,
    voice: tokio::sync::watch::Sender<Option<u64>>,
}

enum DjSkipDecision {
    NotCommentary,
    Skip(String),
    Blocked(String, &'static str),
}

enum Reconciled {
    Ignored,
    Matched,
    Advanced,
    ForeignTakeover,
}

impl SoloistLocal {
    fn from_engine(mut state: PlaybackState, is_active: bool) -> Self {
        state.playing = false;
        state.buffering = false;
        state.output_device_id.clear();
        state.output_device_name.clear();
        state.playback_speed = 1.0;
        state.audible_playback_speed = 1.0;
        state.error.clear();
        state.cached_ids = None;
        state.uncached_ids = None;
        let history = state.queue_navigation.as_ref()
            .map_or_else(Vec::new, |plan| plan.previous_rows().collect());
        Self {
            state,
            anchored: Instant::now(),
            loaded_row: None,
            file: None,
            last_loaded_uri: None,
            prequeued: None,
            history,
            start: None,
            tick_backoff_until: None,
            boundary_at: None,
            synced_repeat: None,
            synced_session: false,
            is_active,
            mode: SoloistMode::Local,
            context_upcoming: Vec::new(),
            dj_commentary_skips: 0,
            dj_last_commentary_skip: None,
            dj_reply: None,
            history_play: None,
            repeat_current_on_eof: false,
            published_queue: None,
            published_order: None,
        }
    }

    fn from_foreign(mut state: PlaybackState) -> Self {
        let mode = if state.context == AI_DJ_LOCAL_CONTEXT {
            SoloistMode::Dj { context_uri: AI_DJ_CONTEXT_URI.to_owned() }
        } else {
            SoloistMode::Foreign { context_uri: String::new() }
        };
        let offset = state.current_index.map_or(0, |row| row.saturating_add(1));
        let context_upcoming = state.queue.iter().skip(offset).cloned().collect();
        let last_loaded_uri = (!state.current_uri.is_empty()).then(|| state.current_uri.clone());
        state.output_device_id.clear();
        state.output_device_name.clear();
        state.queue_navigation = None;
        state.buffering = false;
        state.playback_speed = 1.0;
        state.audible_playback_speed = 1.0;
        state.error.clear();
        state.cached_ids = None;
        state.uncached_ids = None;
        Self {
            state,
            anchored: Instant::now(),
            loaded_row: None,
            file: None,
            last_loaded_uri,
            prequeued: None,
            history: Vec::new(),
            start: None,
            tick_backoff_until: None,
            boundary_at: None,
            synced_repeat: None,
            synced_session: false,
            is_active: true,
            mode,
            context_upcoming,
            dj_commentary_skips: 0,
            dj_last_commentary_skip: None,
            dj_reply: None,
            history_play: None,
            repeat_current_on_eof: false,
            published_queue: None,
            published_order: None,
        }
    }

    fn is_external_mode(&self) -> bool {
        !matches!(self.mode, SoloistMode::Local)
    }

    fn is_dj_mode(&self) -> bool {
        matches!(self.mode, SoloistMode::Dj { .. })
    }

    fn is_foreign_mode(&self) -> bool {
        matches!(self.mode, SoloistMode::Foreign { .. })
    }

    fn enter_external_mode(&mut self, mode: SoloistMode) -> Option<HistoryEvent> {
        debug_assert!(!matches!(mode, SoloistMode::Local));
        let history = self.finalize_history(false);
        self.file = None;
        self.loaded_row = None;
        self.last_loaded_uri = None;
        self.prequeued = None;
        self.start = None;
        self.tick_backoff_until = None;
        self.boundary_at = None;
        self.synced_session = false;
        self.synced_repeat = None;
        self.context_upcoming.clear();
        self.dj_commentary_skips = 0;
        self.dj_last_commentary_skip = None;
        self.dj_reply = None;
        self.state.queue_navigation = None;
        self.mode = mode;
        history
    }

    fn rebuild_external_queue(&mut self, current: Option<Track>) -> bool {
        let is_dj = self.is_dj_mode();
        let context_label = if is_dj { AI_DJ_LOCAL_CONTEXT } else { "" };
        let existing_head = self.state.queue.first();
        let head = match current {
            Some(track) => {
                let mut merged = merge_track_metadata(existing_head, track);
                merged.context = context_label.to_owned();
                Some(merged)
            }
            None if is_dj => Some(existing_head.cloned().unwrap_or_else(dj_placeholder_track)),
            None => existing_head
                .filter(|t| {
                    t.context != AI_DJ_LOCAL_CONTEXT
                        && t.uri != AI_DJ_CONTEXT_URI
                        && t.uri != "spotify:dj:commentary"
                })
                .cloned(),
        };
        let offset = usize::from(head.is_some());
        let skip_dup = usize::from(
            is_dj
                && head.as_ref().is_some_and(|head| {
                    self.context_upcoming
                        .first()
                        .is_some_and(|next| !head.uri.is_empty() && next.uri == head.uri)
                }),
        );
        let mut rows = Vec::with_capacity(offset + self.context_upcoming.len().saturating_sub(skip_dup));
        rows.extend(head);
        rows.extend(self.context_upcoming.iter().skip(skip_dup).cloned());
        let order: Vec<usize> = (offset..rows.len()).collect();
        let queue_changed = *self.state.queue != *rows;
        if queue_changed {
            self.state.queue = rows.into();
            self.state.queue_revision = next_external_revision(self.state.queue_revision);
        }
        let order_changed = *self.state.upcoming != *order;
        if order_changed {
            self.state.upcoming = order.into();
            self.state.order_revision = next_external_revision(self.state.order_revision);
        }
        let prev_uri = self.state.current_uri.clone();
        let prev_index = self.state.current_index;
        let prev_context = self.state.context.clone();
        self.show_row((offset == 1).then_some(0));
        self.state.context = context_label.to_owned();
        queue_changed
            || order_changed
            || prev_uri != self.state.current_uri
            || prev_index != self.state.current_index
            || prev_context != self.state.context
    }

    fn push_history(&mut self, row: usize) {
        if self.history.len() >= MAX_SOLOIST_HISTORY {
            let overflow = self.history.len() + 1 - MAX_SOLOIST_HISTORY;
            self.history.drain(..overflow);
        }
        self.history.push(row);
    }

    fn confirm_start(&mut self) -> Option<u32> {
        if self.start.as_ref().is_some_and(|start| !start.awaiting_item && start.playing_seen) {
            self.state.buffering = false;
            self.anchored = Instant::now();
            return self.start.take().and_then(|start| start.seek_ms);
        }
        None
    }

    fn observe_item_duration(&mut self, reported_ms: u32) {
        // Soloist can report the full length first and then the start of
        // the mix as duration (e.g. 197s -> 191s). Keep the audible end from
        // the queue or earlier metadata for this occurrence. The next row
        // is initialized independently by show_row before it is reconciled.
        if reported_ms == 0 {
            return;
        }
        let reduction = self.state.duration_ms.saturating_sub(reported_ms);
        if self.state.current_uri.starts_with("spotify:track:")
            && (1..=SOLOIST_CROSSFADE_WINDOW_MS).contains(&reduction)
        {
            return;
        }
        self.state.duration_ms = reported_ms;
    }

    fn within_end_window(&self) -> bool {
        self.state.playing
            && self.loaded_row.is_some()
            && (self.state.duration_ms == 0
                || self.position().saturating_add(SOLOIST_CROSSFADE_WINDOW_MS.min(self.state.duration_ms / 4)) >= self.state.duration_ms
                || self.boundary_at.is_some())
    }

    fn rewound_at_end(&self, position: u32) -> bool {
        position < 5_000.min(self.state.duration_ms / 4)
            && self.within_end_window()
    }

    fn await_handoff(&mut self, grace: Duration) {
        // A reset can mark the start of the overlap, while the outgoing audio
        // is still audible. Don't let a fallback PlayUri interrupt that audio.
        if self.boundary_at.is_none() {
            let remaining = self.state.duration_ms.saturating_sub(self.position());
            self.boundary_at = Some(Instant::now() + Duration::from_millis(remaining.into()) + grace);
        }
    }

    fn recheck_prequeue(&mut self) {
        // Ask for the actual head again before committing to a handoff. Once mixing
        // can have started, an empty queue may mean the entry is already playing.
        if self.prequeued.is_some() && self.boundary_at.is_none()
            && self.state.duration_ms.saturating_sub(self.position()) > SOLOIST_CROSSFADE_WINDOW_MS
        {
            self.prequeued = None;
            self.tick_backoff_until = None;
        }
    }

    fn position(&self) -> u32 {
        if self.state.buffering {
            return self.state.position_ms;
        }
        projected_position(&self.state, self.anchored.elapsed())
    }

    fn rebase(&mut self) {
        self.state.position_ms = self.position();
        self.anchored = Instant::now();
    }

    fn finalize_history(&mut self, completed: bool) -> Option<HistoryEvent> {
        self.history_play.take().map(|_| HistoryEvent::Finalize { completed })
    }

    fn pause_history(&mut self) -> Option<HistoryEvent> {
        let active = self.history_play.as_mut()?;
        if !active.playing {
            return None;
        }
        active.playing = false;
        Some(HistoryEvent::Pause)
    }

    fn sync_history(&mut self) -> Option<HistoryEvent> {
        if self.start.is_some() {
            return None;
        }
        if self.is_foreign_mode() || (!self.is_dj_mode() && self.loaded_row.is_none()) {
            return self.finalize_history(false);
        }
        let Some(track) = self.state.current_index.and_then(|row| self.state.queue.get(row)) else {
            return self.finalize_history(false);
        };
        if !soloist_playable(track) || track.id.is_empty() {
            return self.finalize_history(false);
        }
        let playing = self.state.playing && !self.state.buffering;
        match self.history_play.as_mut() {
            Some(active) if active.uri == track.uri => {
                if active.playing == playing {
                    None
                } else if playing {
                    active.playing = true;
                    let mut track = track.clone();
                    if self.state.duration_ms > 0 {
                        track.duration_ms = self.state.duration_ms;
                    }
                    Some(HistoryEvent::StartOrResume(Box::new(track)))
                } else {
                    active.playing = false;
                    Some(HistoryEvent::Pause)
                }
            }
            _ if playing => {
                let mut track = track.clone();
                if self.state.duration_ms > 0 {
                    track.duration_ms = self.state.duration_ms;
                }
                self.history_play = Some(SoloistHistoryPlay {
                    uri: track.uri.clone(),
                    playing: true,
                });
                Some(HistoryEvent::StartOrResume(Box::new(track)))
            }
            Some(_) => self.finalize_history(false),
            None => None,
        }
    }

    fn reset_session(&mut self) -> (bool, Option<HistoryEvent>) {
        let result = self.reset_transport();
        self.mode = SoloistMode::Local;
        self.context_upcoming.clear();
        result
    }

    fn reset_transport(&mut self) -> (bool, Option<HistoryEvent>) {
        let changed = self.state.playing || self.state.buffering || self.loaded_row.is_some() || self.is_external_mode();
        let history = self.finalize_history(false);
        self.rebase();
        self.state.playing = false;
        self.state.buffering = false;
        self.file = None;
        self.loaded_row = None;
        self.last_loaded_uri = None;
        self.prequeued = None;
        self.start = None;
        self.tick_backoff_until = None;
        self.boundary_at = None;
        self.synced_session = false;
        self.synced_repeat = None;
        self.dj_commentary_skips = 0;
        self.dj_last_commentary_skip = None;
        self.dj_reply = None;
        (changed, history)
    }

    fn soloist_repeat(&self) -> &'static str {
        if self.state.repeat == "track" { "track" } else { "off" }
    }

    fn show_row(&mut self, index: Option<usize>) {
        self.state.current_index = index;
        if let Some(track) = index.and_then(|row| self.state.queue.get(row)) {
            self.state.current_uri.clone_from(&track.uri);
            self.state.duration_ms = track.duration_ms;
            self.state.context.clone_from(&track.context);
        } else {
            self.state.current_uri.clear();
            self.state.duration_ms = 0;
            self.state.context.clear();
        }
    }

    fn adopt_view(&mut self, view: EngineView, remap: Remap) {
        if let Some(engine_state) = view.state {
            self.state.ready = engine_state.ready;
            self.state.auth_state = engine_state.auth_state;
            self.state.auth_url = engine_state.auth_url;
            self.state.username = engine_state.username;
            self.state.shuffle = engine_state.shuffle;
            self.state.repeat = engine_state.repeat;
            self.state.queue_navigation = engine_state.queue_navigation;
            self.state.queue = engine_state.queue;
            self.state.queue_revision = engine_state.queue_revision;
            self.state.order_revision = engine_state.order_revision;
            if self.loaded_row.is_none() {
                self.show_row(engine_state.current_index);
                self.state.position_ms = engine_state.position_ms;
                self.anchored = Instant::now();
            } else {
                self.loaded_row = self.loaded_row.and_then(|row| remap.apply(row));
                let remapped_current = self.state.current_index.and_then(|row| remap.apply(row));
                let current = remapped_current.or(engine_state.current_index);
                // A queue refresh (including playlist autoplay) can contain
                // the shortened mix duration. Keep the audible end we already
                // learned from Soloist while this occurrence stays loaded.
                if let Some(track) = self.loaded_row
                    .filter(|&row| Some(row) == current)
                    .and_then(|row| self.state.queue.get(row))
                    .filter(|track| track.uri == self.state.current_uri)
                {
                    self.state.context.clone_from(&track.context);
                    self.observe_item_duration(track.duration_ms);
                } else {
                    self.show_row(current);
                }
                if remapped_current.is_none() {
                    self.file = None;
                    self.loaded_row = None;
                }
            }
            if let Some((row, uri)) = &mut self.prequeued {
                *row = row.and_then(|row| remap.apply(row))
                    .filter(|&row| self.state.queue.get(row).is_some_and(|t| t.uri == *uri));
            }
            if !matches!(remap, Remap::Keep) {
                self.history.retain_mut(|row| {
                    let Some(mapped) = remap.apply(*row) else { return false; };
                    *row = mapped;
                    true
                });
            }
        }
        self.adopt_order(view.upcoming, view.repeat_current_on_eof);
    }

    fn adopt_order(&mut self, upcoming: Vec<usize>, repeat_current_on_eof: bool) {
        self.state.upcoming = upcoming.into();
        self.repeat_current_on_eof = repeat_current_on_eof;
    }

    fn next_row(&self) -> Option<usize> {
        self.state.upcoming.iter().copied().find(|&row| self.state.queue.get(row).is_some_and(soloist_playable))
    }

    fn prequeue_row(&self) -> Option<(usize, &str)> {
        if self.file.is_some() || self.state.repeat == "track" || self.prequeued.is_some() {
            return None;
        }
        let row = self.next_row()?;
        let uri = &self.state.queue[row].uri;
        uri.starts_with("spotify:track:").then_some((row, uri))
    }

    fn transition_at(&self) -> Option<Instant> {
        if !self.state.playing {
            return None;
        }
        if let Some(at) = self.boundary_at {
            return Some(at);
        }
        if self.state.buffering || self.state.duration_ms == 0 {
            return None;
        }
        let remaining = self.state.duration_ms.saturating_sub(self.state.position_ms);
        let grace = if self.prequeued.is_some()
            && self.state.repeat != "track"
            && !self.repeat_current_on_eof
        {
            SOLOIST_PREQUEUED_COMPLETION_GRACE
        } else {
            SOLOIST_HANDOFF_GRACE
        };
        let deadline = self.anchored + Duration::from_millis(remaining.into()) + grace;
        Some(deadline)
    }

    fn watch_dj_reply(&mut self) -> tokio::sync::watch::Receiver<Option<u64>> {
        let (voice, rx) = tokio::sync::watch::channel(None);
        self.dj_reply = Some(DjReply { original_uri: Some(self.state.current_uri.clone()), voice });
        rx
    }

    fn update_dj_reply(&mut self) {
        let Some(reply) = self.dj_reply.as_mut() else { return };
        let response = self.state.current_uri == DJ_REQUEST_MEDIA;
        if !self.is_active || !matches!(self.mode, SoloistMode::Dj { .. })
            || (!response && reply.original_uri.as_ref() != Some(&self.state.current_uri))
            || (!response && reply.voice.is_closed())
        {
            self.dj_reply = None;
            return;
        }
        if response {
            // Returning to the original song also ends this response.
            reply.original_uri = None;
            reply.voice.send_if_modified(|value| {
                let revision = self.state.playing.then_some(self.state.queue_revision);
                if *value == revision { return false; }
                *value = revision;
                true
            });
        }
    }

    fn targeting_dj_reply(&self) -> bool {
        self.state.current_uri == DJ_REQUEST_MEDIA && self.dj_reply.is_some()
    }

    fn cancel_dj_reply_for_manual_skip(&mut self) {
        // The current placeholder may persist for a few events after Next.
        // Do not let a relative retry race the user's command.
        if self.targeting_dj_reply() {
            self.dj_commentary_skips = MAX_CONSECUTIVE_DJ_SKIPS;
        }
        self.dj_reply = None;
    }

    fn dj_commentary_skip_decision(&mut self, enabled: bool) -> DjSkipDecision {
        if self.targeting_dj_reply() {
            return DjSkipDecision::NotCommentary;
        }
        let is_commentary = is_dj_commentary_uri(&self.state.current_uri);
        if !self.is_dj_mode() {
            return if is_commentary {
                DjSkipDecision::Blocked(self.state.current_uri.clone(), "not_context_mode")
            } else {
                DjSkipDecision::NotCommentary
            };
        }
        if !is_commentary {
            if self.state.current_uri.starts_with("spotify:track:")
                || self.state.current_uri.starts_with("spotify:episode:")
            {
                self.dj_commentary_skips = 0;
                self.dj_last_commentary_skip = None;
            }
            return DjSkipDecision::NotCommentary;
        }
        if self.start.is_some() {
            return DjSkipDecision::Blocked(self.state.current_uri.clone(), "starting");
        }
        if !enabled {
            return DjSkipDecision::Blocked(self.state.current_uri.clone(), "disabled");
        }
        if !self.state.playing || !self.is_active {
            return DjSkipDecision::Blocked(self.state.current_uri.clone(), "not_playing");
        }
        if self.dj_commentary_skips >= MAX_CONSECUTIVE_DJ_SKIPS {
            return DjSkipDecision::Blocked(self.state.current_uri.clone(), "max_skips");
        }
        let now = Instant::now();
        if self.dj_last_commentary_skip.is_some_and(|at| now.saturating_duration_since(at) < DJ_SKIP_COOLDOWN) {
            return DjSkipDecision::Blocked(self.state.current_uri.clone(), "cooldown");
        }
        self.dj_commentary_skips += 1;
        self.dj_last_commentary_skip = Some(now);
        DjSkipDecision::Skip(self.state.current_uri.clone())
    }

    fn dj_commentary_retry_at(&self, enabled: bool) -> Option<Instant> {
        if !enabled
            || !self.is_dj_mode()
            || self.targeting_dj_reply()
            || self.start.is_some()
            || !self.is_active
            || !self.state.playing
            || !is_dj_commentary_uri(&self.state.current_uri)
            || self.dj_commentary_skips >= MAX_CONSECUTIVE_DJ_SKIPS
        {
            return None;
        }
        Some(self.dj_last_commentary_skip.map_or_else(Instant::now, |at| at + DJ_SKIP_COOLDOWN))
    }

    fn wake_at(&self, dj_skip_commentary: bool) -> Option<Instant> {
        if let Some(file) = &self.file {
            return (file.ended() && (self.state.playing || file.failed())).then(Instant::now);
        }
        if let Some(start) = &self.start {
            return Some(start.deadline);
        }
        match self.mode {
            SoloistMode::Dj { .. } => return self.dj_commentary_retry_at(dj_skip_commentary),
            SoloistMode::Foreign { .. } => return None,
            SoloistMode::Local => {}
        }
        let transition = self.transition_at()?;
        let desired = if self.boundary_at.is_none() && self.prequeue_row().is_some() {
            let remaining = self.state.duration_ms.saturating_sub(self.state.position_ms);
            self.anchored + Duration::from_millis(remaining.saturating_sub(SOLOIST_PREQUEUE_LEAD_MS).into())
        } else {
            transition
        };
        Some(self.tick_backoff_until.map_or(desired, |until| desired.max(until)).min(transition))
    }
}

const FOLLOW_INITIAL_DELAY: Duration = Duration::from_millis(350);
const FOLLOW_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(1000),
    Duration::from_millis(2500),
    Duration::from_millis(4500),
];

struct FollowRemote {
    at: Instant,
    retries_left: u8,
    allow_paused: bool,
}

/// Only present during cold start. Dropping a sender cancels its request.
#[derive(Default)]
struct StartupPlayback {
    account: String,
    resume: Option<oneshot::Sender<()>>,
    controls: Vec<oneshot::Sender<()>>,
}

impl StartupPlayback {
    // A playlist-row request arrives without an Action. It replaces the
    // previous selection just like a fresh queue.
    fn defer(&mut self, action: Option<&Action>) -> Option<oneshot::Receiver<()>> {
        let (tx, rx) = oneshot::channel();
        match action {
            Some(Action::Pause) => {
                self.resume = None;
                return None;
            }
            Some(Action::Toggle) if self.resume.take().is_some_and(|tx| !tx.is_closed()) => return None,
            Some(Action::Play | Action::Toggle) => self.resume = Some(tx),
            _ => {
                if matches!(action, None | Some(Action::Queue(..) | Action::Index(_) | Action::PlayDj
                    | Action::PlayOnlyTrack(..) | Action::ResumePlaylistQueue(..) | Action::Next | Action::Previous)) {
                    self.resume = None;
                }
                self.controls.retain(|tx| !tx.is_closed());
                self.controls.push(tx);
            }
        }
        Some(rx)
    }

    fn cancel(&mut self) {
        self.resume = None;
        self.controls.clear();
    }
}

struct Core {
    operation: AsyncMutex<()>,
    startup: Mutex<Option<StartupPlayback>>,
    remote: Mutex<Option<Remote>>,
    soloist: Mutex<Option<SoloistLocal>>,
    soloist_backend: AtomicBool,
    soloist_session: AtomicU64,
    changed: Arc<Notify>,
    visible: AtomicBool,
    enabled: AtomicBool,
    dj_skip_commentary: AtomicBool,
    remote_generation: AtomicU64,
    follow_remote: Mutex<Option<FollowRemote>>,
}

impl Default for Core {
    fn default() -> Self {
        Self {
            operation: AsyncMutex::new(()),
            startup: Mutex::new(None),
            remote: Mutex::new(None),
            soloist: Mutex::new(None),
            soloist_backend: AtomicBool::new(false),
            soloist_session: AtomicU64::new(0),
            changed: Arc::new(Notify::new()),
            visible: AtomicBool::new(true),
            enabled: AtomicBool::new(true),
            dj_skip_commentary: AtomicBool::new(false),
            remote_generation: AtomicU64::new(0),
            follow_remote: Mutex::new(None),
        }
    }
}

impl Core {
    fn starting() -> Self {
        Self { startup: Mutex::new(Some(StartupPlayback::default())), ..Self::default() }
    }

    fn owns_playback(&self) -> bool {
        self.remote.lock().is_some() || self.soloist_backend.load(Ordering::Relaxed)
    }

    fn snapshot(&self) -> Option<PlaybackState> {
        if let Some(remote) = self.remote.lock().as_ref() {
            let mut state = remote.state.clone();
            state.position_ms = remote.position();
            return Some(state);
        }
        self.soloist.lock().as_ref().map(|soloist| {
            let mut state = soloist.state.clone();
            state.position_ms = soloist.position();
            state
        })
    }

    fn apply_cache_marks(&self, reset: bool, removed: &[String], added: &[String]) {
        if !reset && removed.is_empty() && added.is_empty() { return; }
        let use_sets = added.len() + removed.len() > 4;
        let added_set: Option<HashSet<&str>> =
            use_sets.then(|| added.iter().map(String::as_str).collect());
        let removed_set: Option<HashSet<&str>> =
            use_sets.then(|| removed.iter().map(String::as_str).collect());
        let is_added = |id: &str| match &added_set {
            Some(set) => set.contains(id),
            None => added.iter().any(|item| item == id),
        };
        let is_removed = |id: &str| match &removed_set {
            Some(set) => set.contains(id),
            None => removed.iter().any(|item| item == id),
        };
        let cached = |track: &Track| {
            is_added(&track.id) || (!reset && track.cached && !is_removed(&track.id))
        };
        if let Some(remote) = self.remote.lock().as_mut() {
            if remote.state.queue.iter().any(|track| track.cached != cached(track)) {
                for track in Arc::make_mut(&mut remote.state.queue) { track.cached = cached(track); }
            }
            // These are one-shot wire lanes, not part of a remote snapshot.
            // Replaying an older positive lane could revive a later eviction.
            remote.state.cached_ids = None;
            remote.state.uncached_ids = None;
        }
        if let Some(soloist) = self.soloist.lock().as_mut() {
            if soloist.state.queue.iter().any(|track| track.cached != cached(track)) {
                for track in Arc::make_mut(&mut soloist.state.queue) { track.cached = cached(track); }
            }
            soloist.state.cached_ids = None;
            soloist.state.uncached_ids = None;
        }
    }

    fn publish_soloist<H: Host>(&self, host: &H) {
        let (state, include_queue, include_order) = {
            let mut guard = self.soloist.lock();
            let Some(soloist) = guard.as_mut() else { return; };
            soloist.update_dj_reply();
            soloist.rebase();
            let include_queue = soloist.published_queue != Some(soloist.state.queue_revision);
            let include_order = soloist.published_order != Some(soloist.state.order_revision);
            self.remote_generation.fetch_add(1, Ordering::Relaxed);
            soloist.published_queue = Some(soloist.state.queue_revision);
            soloist.published_order = Some(soloist.state.order_revision);
            (soloist.state.clone(), include_queue, include_order)
        };
        host.emit("state", PlaybackEvent::new(&state, include_queue, include_order));
        host.media(&state);
    }

    fn publish_soloist_transport<H: Host>(&self, host: &H) {
        let state = {
            let mut guard = self.soloist.lock();
            let Some(soloist) = guard.as_mut() else { return; };
            soloist.update_dj_reply();
            soloist.rebase();
            soloist.state.clone()
        };
        host.emit("state", json!({
            "playing": state.playing,
            "buffering": state.buffering,
            "position_ms": state.position_ms,
            "volume": state.volume,
            "shuffle": state.shuffle,
            "repeat": state.repeat,
            "error": state.error,
        }));
        host.media(&state);
    }

    fn ensure_soloist<H: Host>(&self, host: &H) {
        self.sync_soloist_session(host);
        if !self.soloist_backend.load(Ordering::Relaxed) || self.soloist.lock().is_some() {
            return;
        }
        let local = host.local_state();
        let mut guard = self.soloist.lock();
        if guard.is_none() {
            host.soloist_set_initial_volume(local.volume);
            *guard = Some(SoloistLocal::from_engine(local, host.soloist_is_active()));
        }
    }

    fn sync_soloist_session<H: Host>(&self, host: &H) -> u64 {
        let current = host.soloist_session_id();
        // All callers hold `operation`, including the event watcher.
        if self.soloist_session.load(Ordering::Relaxed) != current {
            self.soloist_session.store(current, Ordering::Relaxed);
            let active = host.soloist_is_active();
            let (changed, history) = self.soloist.lock().as_mut().map_or((false, None), |soloist| {
                let result = soloist.reset_session();
                soloist.is_active = active;
                result
            });
            if let Some(event) = history {
                host.history(event);
            }
            if changed {
                self.publish_soloist_transport(host);
            }
            self.changed.notify_one();
        }
        current
    }

    async fn soloist_send<H: Host>(&self, host: &H, command: SoloistCommand) -> Result<(), String> {
        let session_id = self.soloist_session.load(Ordering::Relaxed);
        host.soloist_send(session_id, command).await
    }

    /// Soloist's transport controls can reach the account's active device.
    /// The WebSocket reader sees changes even while we hold `operation`.
    async fn activate_soloist<H: Host>(&self, host: &H) -> Result<(), String> {
        host.soloist_logged_in()?;
        if host.soloist_is_active() && self.soloist.lock().as_ref().is_some_and(|s| s.is_active) {
            return Ok(());
        }
        if !host.soloist_activate(self.soloist_session.load(Ordering::Relaxed)).await? {
            return Err(UNCONFIRMED_COMPUTER.into());
        }
        if let Some(local) = self.soloist.lock().as_mut() {
            local.is_active = true;
        }
        Ok(())
    }

    /// Keep Spotify's session when Connect moves it to this PC. Never pause
    /// the old device or load its queue indices into the local engine.
    fn take_connect_session(&self, player: Option<&PlayerState>) -> Result<bool, String> {
        let mut remote = self.remote.lock().take().ok_or(RELEASED)?;
        remote.rebase();
        if remote.kind() == Kind::Owned {
            // The engine's rows are not Spotify's upcoming queue. Keep only
            // the current item until the daemon supplies its actual order.
            let current = remote.state.current_index.and_then(|i| remote.state.queue.get(i)).cloned();
            remote.state.current_index = current.as_ref().map(|_| 0);
            remote.state.queue = current.into_iter().collect::<Vec<_>>().into();
            remote.state.queue_revision = next_external_revision(remote.state.queue_revision);
            remote.set_order(Vec::new());
        }
        if let Some(player) = player {
            let position = remote.state.position_ms;
            remote.adopt_transport(player);
            remote.state.position_ms = player.progress_ms.unwrap_or(position);
            remote.state.shuffle = player.shuffle_state;
            remote.state.repeat.clone_from(&player.repeat_state);
            if item_uri(player) != remote.state.current_uri {
                remote.show_foreign(Some(player), &[]);
            }
        }
        let playing = remote.state.playing;
        *self.soloist.lock() = Some(SoloistLocal::from_foreign(remote.state));
        self.remote_generation.fetch_add(1, Ordering::Relaxed);
        self.changed.notify_one();
        Ok(playing)
    }

    async fn refresh_soloist_session<H: Host>(&self, host: &H) {
        self.publish_soloist(host);
        let _ = self.soloist_send(host, SoloistCommand::GetState).await;
        let _ = self.soloist_send(host, SoloistCommand::GetQueue(Some(20))).await;
    }

    fn schedule_follow_remote(&self, delay: Duration, retries_left: u8, allow_paused: bool) {
        if !self.enabled.load(Ordering::Relaxed) || self.remote.lock().is_some() {
            return;
        }
        let next_at = Instant::now() + delay;
        let mut guard = self.follow_remote.lock();
        match guard.as_mut() {
            Some(existing) => {
                if next_at < existing.at { existing.at = next_at; }
                existing.retries_left = existing.retries_left.max(retries_left);
                existing.allow_paused |= allow_paused;
            }
            None => {
                *guard = Some(FollowRemote { at: next_at, retries_left, allow_paused });
            }
        }
        drop(guard);
        self.changed.notify_one();
    }

    fn clear_follow_remote(&self) {
        self.follow_remote.lock().take();
    }

    fn follow_remote_due(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
            && self.remote.lock().is_none()
            && self.follow_remote.lock().as_ref().is_some_and(|follow| Instant::now() >= follow.at)
    }

    fn local_is_playing<H: Host>(&self, host: &H) -> bool {
        if self.soloist_backend.load(Ordering::Relaxed) {
            self.soloist.lock().as_ref().is_some_and(|s| s.state.playing && s.is_active)
        } else {
            host.local_state().playing
        }
    }

    fn retry_follow_remote(&self, retries_left: u8, allow_paused: bool) {
        if retries_left == 0 || !self.enabled.load(Ordering::Relaxed) || self.remote.lock().is_some() {
            self.clear_follow_remote();
            return;
        }
        let used = FOLLOW_RETRY_DELAYS.len().saturating_sub(usize::from(retries_left));
        let delay = FOLLOW_RETRY_DELAYS[used.min(FOLLOW_RETRY_DELAYS.len() - 1)];
        *self.follow_remote.lock() = Some(FollowRemote {
            at: Instant::now() + delay,
            retries_left: retries_left - 1,
            allow_paused,
        });
        self.changed.notify_one();
    }

    async fn poll_follow_remote<H: Host>(&self, host: &H) {
        let Some(follow) = self.follow_remote.lock().take() else { return; };
        if !self.enabled.load(Ordering::Relaxed) || self.remote.lock().is_some() || self.local_is_playing(host) {
            return;
        }
        let player = match Self::read_player(host).await {
            Ok(Some(player)) => player,
            Ok(None) => {
                self.retry_follow_remote(follow.retries_left, follow.allow_paused);
                return;
            }
            Err(error) => {
                if personal_api::is_transient(&error) {
                    self.retry_follow_remote(follow.retries_left, follow.allow_paused);
                }
                return;
            }
        };
        if self.local_is_playing(host) || self.remote.lock().is_some() || !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        let own_soloist_id = if self.soloist_backend.load(Ordering::Relaxed) {
            host.soloist_device_id().await
        } else { None };
        let is_own_soloist = own_soloist_id.as_deref().is_some_and(|id| player.device.id.as_deref() == Some(id));
        if is_own_soloist {
            self.retry_follow_remote(follow.retries_left, follow.allow_paused);
            return;
        }
        let Some(device_id) = player.device.id.as_deref().filter(|id| !id.is_empty()).map(str::to_owned) else {
            // Anonymous restricted device cannot be addressed via Connect commands; DevicePicker still shows it.
            return;
        };
        if !player.is_playing && !(follow.allow_paused && player.item.is_some()) {
            if follow.allow_paused {
                self.retry_follow_remote(follow.retries_left, follow.allow_paused);
            }
            return;
        }
        // A foreground refresh can still read the old playing phone just
        // after a paused handback. Ask Soloist only if the two disagree.
        let soloist = self.soloist_backend.load(Ordering::Relaxed);
        if soloist && host.soloist_is_active()
            && host.soloist_confirm_active(self.soloist_session.load(Ordering::Relaxed)).await.unwrap_or(true)
        {
            return;
        }
        let (queue, refresh) = match self.spotify_queue(host).await {
            Ok(queue) => (queue, false),
            Err(_) => (Vec::new(), true),
        };
        if self.local_is_playing(host) || (soloist && host.soloist_is_active())
            || self.remote.lock().is_some() || !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        let base_state = self.soloist.lock().take().map_or_else(
            || host.local_state(),
            |mut soloist| {
                if let Some(event) = soloist.finalize_history(false) {
                    host.history(event);
                }
                soloist.state
            },
        );
        let mut state = base_state;
        state.playback_speed = 1.0;
        state.audible_playback_speed = 1.0;
        state.buffering = false;
        state.error.clear();
        let mut remote = Remote::new(state, player.device.supports_volume);
        remote.mode = Mode::Foreign;
        remote.polling = true;
        remote.refresh = refresh;
        remote.adopt_transport(&player);
        remote.state.output_device_id = device_id;
        remote.state.output_device_name.clone_from(&player.device.name);
        remote.state.shuffle = player.shuffle_state;
        remote.state.repeat.clone_from(&player.repeat_state);
        remote.show_foreign(Some(&player), &queue);
        *self.remote.lock() = Some(remote);
        self.publish(host);
        self.changed.notify_one();
    }

    /// A phone can take over without changing tracks. Invalidate the loaded
    /// occurrence immediately so Play cannot resume the phone's session, then
    /// follow Spotify's active device so the UI stays in sync.
    fn release_soloist<H: Host>(&self, host: &H) {
        let follow = self.enabled.load(Ordering::Relaxed) && self.remote.lock().is_none();
        let external = self.soloist.lock().as_ref().is_some_and(SoloistLocal::is_external_mode);
        let restored = (external && !follow).then(|| SoloistLocal::from_engine(host.local_state(), false));
        let (changed, history) = {
            let mut guard = self.soloist.lock();
            let Some(local) = guard.as_mut() else { return; };
            local.is_active = false;
            // Until the phone is identified, these rows still belong to
            // Spotify. Never use them as indices into the engine's queue.
            let result = local.reset_transport();
            if let Some(restored) = restored {
                // A DJ or phone queue has no corresponding local engine cursor.
                *local = restored;
            }
            result
        };
        if let Some(event) = history { host.history(event); }
        if changed {
            if external && !follow { self.publish_soloist(host); } else { self.publish_soloist_transport(host); }
            self.changed.notify_one();
        }
        if follow {
            self.schedule_follow_remote(FOLLOW_INITIAL_DELAY, FOLLOW_RETRY_DELAYS.len() as u8, true);
        }
    }

    fn on_engine_state<H: Host>(&self, host: &H, state: &PlaybackState, restore_failed: bool) {
        let starting = self.startup.lock().is_some();
        let restored = starting && state.auth_state == "ready";
        self.mirror_soloist_state(host, state, restored);
        if !starting { return; }
        let mut startup = self.startup.lock();
        if state.auth_state == "authenticating" && !state.queue.is_empty() {
            let Some(pending) = startup.as_mut() else { return; };
            if pending.account.is_empty() {
                pending.account.clone_from(&state.username);
            }
            if !state.error.is_empty() {
                pending.cancel();
            }
            return;
        }
        let Some(pending) = startup.take() else { return; };
        if (restored || state.auth_state == "authenticating") && !restore_failed
            && (pending.account.is_empty() || pending.account == state.username)
        {
            for tx in pending.controls.into_iter().chain(pending.resume) {
                let _ = tx.send(());
            }
        }
    }

    fn mirror_soloist_state<H: Host>(&self, host: &H, engine_state: &PlaybackState, restored: bool) {
        if !self.soloist_backend.load(Ordering::Relaxed) || self.remote.lock().is_some() {
            return;
        }
        let (should_publish, history) = {
            let mut guard = self.soloist.lock();
            if !self.soloist_backend.load(Ordering::Relaxed) {
                return;
            }
            if guard.is_none() {
                host.soloist_set_initial_volume(engine_state.volume);
                *guard = Some(SoloistLocal::from_engine(engine_state.clone(), host.soloist_is_active()));
                (true, None)
            } else if let Some(soloist) = guard.as_mut() {
                let mut changed = false;
                let mut history = None;
                if soloist.state.ready != engine_state.ready
                    || soloist.state.auth_state != engine_state.auth_state
                    || soloist.state.auth_url != engine_state.auth_url
                    || soloist.state.username != engine_state.username
                {
                    soloist.state.ready = engine_state.ready;
                    soloist.state.auth_state.clone_from(&engine_state.auth_state);
                    soloist.state.auth_url.clone_from(&engine_state.auth_url);
                    soloist.state.username.clone_from(&engine_state.username);
                    changed = true;
                }
                // A nonempty startup preview can still lack the engine's final
                // cursor, shuffle order and playlist navigation.
                if !soloist.is_external_mode()
                    && (restored || soloist.state.queue.is_empty())
                    && !engine_state.queue.is_empty()
                    && !soloist.state.playing
                    && soloist.loaded_row.is_none()
                {
                    let mut adopted = SoloistLocal::from_engine(engine_state.clone(), soloist.is_active);
                    adopted.state.error.clone_from(&soloist.state.error);
                    host.soloist_set_initial_volume(adopted.state.volume);
                    *soloist = adopted;
                    changed = true;
                }
                // Logout or cache clear empties the local queue as well.
                if (matches!(engine_state.auth_state.as_str(), "logged_out" | "needs_login")
                    || (!soloist.is_external_mode() && engine_state.queue.is_empty()))
                    && !soloist.state.queue.is_empty()
                {
                    history = soloist.finalize_history(false);
                    *soloist = SoloistLocal::from_engine(engine_state.clone(), host.soloist_is_active());
                    changed = true;
                }
                (changed, history)
            } else {
                (false, None)
            }
        };
        if let Some(event) = history {
            host.history(event);
        }
        if should_publish {
            self.publish_soloist(host);
        }
    }

    async fn set_soloist_backend<H: Host, T>(
        &self,
        host: &H,
        enabled: bool,
        persist: impl Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        let _operation = self.operation.lock().await;
        if self.soloist_backend.load(Ordering::Relaxed) == enabled {
            return persist.await;
        }
        let remote = self.remote.lock().is_some();
        if enabled {
            let local = host.local_state();
            if local.preview {
                return Err("Finish the track preview before switching playback engine".into());
            }
            let view = if remote { None } else { Some(host.engine(None).await?) };
            let before = view.as_ref().and_then(|view| view.state.as_ref()).unwrap_or(&local);
            let was_playing = before.playing;
            let needs_pause = before.current_index.is_some() && (was_playing || before.buffering);
            if needs_pause {
                host.pause_engine().await?;
            }
            let settings = match persist.await {
                Ok(settings) => settings,
                Err(error) => {
                    if needs_pause && was_playing {
                        if let Err(resume) = host.local(Action::Play).await {
                            return Err(format!("{error}; could not resume built-in playback: {resume}"));
                        }
                    }
                    return Err(error);
                }
            };
            let soloist = view.map(|view| {
                let base = if needs_pause { host.local_state() } else { view.state.unwrap_or(local) };
                host.soloist_set_initial_volume(base.volume);
                let mut soloist = SoloistLocal::from_engine(base, host.soloist_is_active());
                soloist.adopt_order(view.upcoming, view.repeat_current_on_eof);
                soloist
            });
            {
                let mut guard = self.soloist.lock();
                *guard = soloist;
                self.soloist_backend.store(true, Ordering::Relaxed);
            }
            if !remote {
                self.publish_soloist(host);
            }
            self.changed.notify_one();
            return Ok(settings);
        }

        // Don't disturb the daemon or its queue if the preference cannot be saved.
        let settings = persist.await?;
        self.sync_soloist_session(host);
        let (resume, history) = {
            let mut guard = self.soloist.lock();
            self.soloist_backend.store(false, Ordering::Relaxed);
            match guard.take() {
                Some(mut soloist) => {
                    let needs_pause = soloist.loaded_row.is_some() || soloist.state.playing;
                    let history = if soloist.is_external_mode() {
                        soloist.finalize_history(false)
                    } else {
                        soloist.pause_history()
                    };
                    (Some((needs_pause, soloist.state.current_index, soloist.position())), history)
                }
                None => (None, None),
            }
        };
        if let Some(event) = history {
            host.history(event);
        }
        if let Some((true, _, _)) = resume {
            let _ = self.soloist_send(host, SoloistCommand::Pause).await;
        }
        self.remote_generation.fetch_add(1, Ordering::Relaxed);
        self.changed.notify_one();
        if !remote {
            if let Some((_, Some(index), position_ms)) = resume {
                let _ = host.save_soloist_cursor(index, position_ms).await;
            }
            host.publish_local();
        }
        Ok(settings)
    }

    fn publish<H: Host>(&self, host: &H) {
        let (state, include_queue, include_order) = {
            let mut guard = self.remote.lock();
            let Some(remote) = guard.as_mut() else { return; };
            remote.rebase();
            let include_queue = remote.published_queue != Some(remote.state.queue_revision);
            let include_order = remote.published_order != Some(remote.state.order_revision);
            self.remote_generation.fetch_add(1, Ordering::Relaxed);
            remote.published_queue = Some(remote.state.queue_revision);
            remote.published_order = Some(remote.state.order_revision);
            remote.record_shown(true);
            (remote.state.clone(), include_queue, include_order)
        };
        host.emit("state", PlaybackEvent::new(&state, include_queue, include_order));
        host.media(&state);
    }

    /// Transport-only changes must not serialize a long queue or its order.
    fn publish_transport<H: Host>(&self, host: &H) {
        let state = {
            let mut guard = self.remote.lock();
            let Some(remote) = guard.as_mut() else { return; };
            remote.rebase();
            remote.record_shown(false);
            remote.state.clone()
        };
        host.emit("state", json!({ "playing": state.playing, "position_ms": state.position_ms, "volume": state.volume,
            "shuffle": state.shuffle, "repeat": state.repeat, "error": state.error }));
        host.media(&state);
    }

    /// A reading publishes only what it changed: a confirmed playhead is no
    /// news to the webview or the media session.
    fn publish_changed<H: Host>(&self, host: &H) {
        if self.remote.lock().as_ref().is_some_and(|remote| !remote.still_shown()) { self.publish(host); }
    }

    fn set_visible(&self, visible: bool, refresh: bool) {
        let was = self.visible.swap(visible, Ordering::Relaxed);
        // With devices off there is no device to read and nothing to wake.
        if !self.enabled.load(Ordering::Relaxed) { return; }
        // Coming back into view reads the device at once: a hidden, paused
        // window read nothing meanwhile.
        let refresh = visible && (refresh || !was);
        if refresh {
            let mut selected = self.remote.lock();
            if let Some(remote) = selected.as_mut() {
                remote.refresh = true;
            } else {
                // Discovery checks the selected device again. An if-let
                // temporary would keep this same lock through the else branch.
                drop(selected);
                self.schedule_follow_remote(Duration::ZERO, 0, false);
            }
        }
        if refresh || was != visible { self.changed.notify_one(); }
    }

    fn report_error<H: Host>(&self, host: &H, error: &str) {
        let remote = match self.remote.lock().as_mut() {
            Some(remote) => { remote.state.error = error.to_owned(); true }
            None => false,
        };
        let soloist = if !remote {
            match self.soloist.lock().as_mut() {
                Some(soloist) => { soloist.state.error = error.to_owned(); true }
                None => false,
            }
        } else {
            false
        };
        host.emit("playback-action-error", error);
        if remote {
            self.publish_transport(host);
            self.changed.notify_one();
        } else if soloist {
            self.publish_soloist_transport(host);
            self.changed.notify_one();
        }
    }

    fn suspend<H: Host>(&self, host: &H, error: &str) {
        if let Some(remote) = self.remote.lock().as_mut() {
            remote.polling = false;
        }
        self.report_error(host, error);
    }

    async fn command<H: Host>(&self, host: &H, method: Method, endpoint: &str, query: &[(&str, String)], body: Option<Value>) -> Result<(), String> {
        let path = self.remote.lock().as_ref().ok_or(RELEASED)?.device_path(endpoint, query)?;
        host.spotify(method, path, body).await.map(drop)
    }

    async fn select<H: Host>(&self, host: &H, device_id: Option<String>) -> Result<(), String> {
        let _operation = self.operation.lock().await;
        let result = self.select_locked(host, device_id).await;
        if let Err(error) = &result { self.report_error(host, error); }
        // The watcher plans only for a device; a hand-back already woke it.
        if self.remote.lock().is_some() { self.changed.notify_one(); }
        result
    }

    async fn devices<H: Host>(&self, host: &H, cloud_only: bool) -> Result<DeviceDiscovery, String> {
        if !self.enabled.load(Ordering::Relaxed) { return Err(DEVICES_OFF.into()); }
        // The account grant must succeed before LAN discovery. Neither read
        // should block transport commands or the Soloist event loop.
        let session = host.soloist_session_id();
        let devices = host.cloud_devices().await?;
        if !self.enabled.load(Ordering::Relaxed) { return Err(DEVICES_OFF.into()); }
        let soloist_id = if self.soloist_backend.load(Ordering::Relaxed) {
            host.soloist_device_id().await
        } else { None };
        // A positive reading elsewhere invalidates cached ownership for the
        // next Play. Reading the picker never transfers or pauses anything.
        let has_other_active = devices.iter().any(|d| d.is_active && d.id.as_ref() != soloist_id.as_ref());
        if soloist_id.is_some() {
            if has_other_active && host.soloist_session_id() == session {
                if let Some(local) = self.soloist.lock().as_mut().filter(|s| !s.state.playing && s.start.is_none()) {
                    local.is_active = false;
                    local.last_loaded_uri = None;
                }
            }
        }
        if has_other_active && self.remote.lock().is_none() {
            self.schedule_follow_remote(Duration::ZERO, 1, false);
        }
        let local = if cloud_only { Ok(Vec::new()) } else { host.discover_connect_devices().await };
        Ok(merge_devices(devices, local, soloist_id))
    }

    async fn connect_device<H: Host>(&self, host: &H, device_id: &str) -> Result<Device, String> {
        if let Some(device) = host.cloud_devices().await?.into_iter().find(|device| device.id.as_deref() == Some(device_id)) {
            return Ok(device);
        }
        host.activate_connect_device(device_id).await
            .map_err(|error| format!("Could not activate the selected Spotify receiver: {error}"))?;
        tokio::time::timeout(CONNECT_VISIBILITY_TIMEOUT, async {
            loop {
                if let Some(device) = host.cloud_devices().await?.into_iter().find(|device| device.id.as_deref() == Some(device_id)) {
                    return Ok(device);
                }
                tokio::time::sleep(CONNECT_VISIBILITY_POLL).await;
            }
        }).await.map_err(|_| "The receiver was activated but did not become available on Spotify; check its network connection and refresh devices".to_owned())?
    }

    /// Only a deliberate selection of This computer may transfer the account's
    /// current session. A cached name, a successful PUT or a stale device list
    /// cannot certify that this Soloist session actually owns playback.
    async fn transfer_to_soloist<H: Host>(&self, host: &H, session: u64) -> Result<(), String> {
        // After a restart Soloist can be logged in before it appears in the
        // device list. Retry reads only, never the transfer itself.
        let mut target = None;
        for delay in [0, 400, 800] {
            if delay != 0 { tokio::time::sleep(Duration::from_millis(delay)).await; }
            if host.soloist_session_id() != session { return Err(RELEASED.into()); }
            if host.soloist_is_active() && host.soloist_confirm_active(session).await? {
                return Ok(());
            }
            let Some(id) = host.soloist_device_id().await else { continue; };
            player_path(&id, "play", &[])?;
            let Some(device) = host.cloud_devices().await?.into_iter().find(|d| d.id.as_ref() == Some(&id))
                else { continue; };
            if device.is_restricted { return Err("Spotify does not allow controlling this device".into()); }
            target = Some(id);
            break;
        }
        if host.soloist_is_active() && host.soloist_confirm_active(session).await? {
            return Ok(());
        }
        let id = target.ok_or("Spotify cannot see this computer yet. Refresh devices and try again.")?;
        if host.soloist_session_id() != session { return Err(RELEASED.into()); }
        host.soloist_logged_in()?;
        // false keeps Spotify's current play/pause state, even if the user
        // paused the phone during activation. Never follow it with a Play.
        host.spotify(Method::PUT, "me/player".into(), Some(json!({
            "device_ids": [id], "play": false
        }))).await?;
        for delay in [0, 150, 350, 700, 1_200] {
            if delay != 0 { tokio::time::sleep(Duration::from_millis(delay)).await; }
            if host.soloist_session_id() != session { return Err(RELEASED.into()); }
            if host.soloist_confirm_active(session).await? && host.soloist_is_active() {
                return Ok(());
            }
        }
        Err(UNCONFIRMED_COMPUTER.into())
    }

    async fn select_soloist<H: Host>(&self, host: &H) -> Result<(), String> {
        let session = self.sync_soloist_session(host);
        host.soloist_logged_in()?;
        // The picker can beat background discovery just after launch. Capture
        // the phone's item (even paused) before moving its session, so Play
        // won't load a completely unrelated row from the saved PC queue.
        if self.remote.lock().is_none() && !host.soloist_is_active() && !self.local_is_playing(host) {
            self.schedule_follow_remote(Duration::ZERO, 0, true);
            let _ = tokio::time::timeout(Duration::from_secs(2), self.poll_follow_remote(host)).await;
            self.clear_follow_remote();
        }
        if host.soloist_session_id() != session { return Err(RELEASED.into()); }
        let kind = self.remote.lock().as_ref().map(Remote::kind);
        if kind.is_none() { self.ensure_soloist(host); }
        let active = kind.is_none() && host.soloist_is_active() && host.soloist_confirm_active(session).await?;
        let direct = active || host.soloist_activate(session).await?;
        if !direct {
            tokio::time::timeout(Duration::from_secs(8), self.transfer_to_soloist(host, session))
                .await.map_err(|_| UNCONFIRMED_COMPUTER.to_owned())??;
        }
        if host.soloist_session_id() != session || !host.soloist_is_active() {
            return Err(UNCONFIRMED_COMPUTER.into());
        }
        // Keep the phone selected until confirmation, including a Spotifine
        // playback window. Pausing its old device after transfer can stop us.
        if matches!(kind, Some(Kind::Foreign | Kind::Owned)) {
            let was_playing = self.take_connect_session(None)?;
            if direct && was_playing {
                if let Err(error) = self.soloist_send(host, SoloistCommand::Play).await {
                    if let Some(soloist) = self.soloist.lock().as_mut() {
                        soloist.state.playing = false;
                    }
                    self.publish_soloist(host);
                    return Err(error);
                }
            }
            self.refresh_soloist_session(host).await;
        } else {
            if kind == Some(Kind::Prepared) { self.return_local(host).await?; }
            if let Some(local) = self.soloist.lock().as_mut() { local.is_active = true; }
            self.soloist_send(host, SoloistCommand::GetState).await?;
        }
        Ok(())
    }

    async fn select_locked<H: Host>(&self, host: &H, device_id: Option<String>) -> Result<(), String> {
        self.clear_follow_remote();
        let Some(device_id) = device_id.filter(|id| !id.is_empty()) else {
            if self.soloist_backend.load(Ordering::Relaxed) && self.enabled.load(Ordering::Relaxed) {
                return self.select_soloist(host).await;
            }
            let routed = self.remote.lock().is_some();
            self.return_local(host).await?;
            if !self.enabled.load(Ordering::Relaxed) { return Ok(()); }
            // Only a deliberate click may take over another device. Neither
            // discovery nor disabling Connect or logging out comes through here.
            if !routed && !host.local_state().playing {
                // Built-in is not a Connect receiver. Keep the local queue
                // paused and stop only the device Spotify says is playing.
                if let Some(player) = Self::read_player(host).await?.filter(|p| p.is_playing) {
                    if player.device.is_restricted { return Err("Spotify does not allow controlling this device".into()); }
                    let id = player.device.id.as_deref().ok_or("Spotify did not identify the active device")?;
                    host.spotify(Method::PUT, player_path(id, "pause", &[])?, None).await?;
                }
            }
            return Ok(());
        };
        if !self.enabled.load(Ordering::Relaxed) { return Err(DEVICES_OFF.into()); }
        player_path(&device_id, "play", &[])?;
        let selected = self.remote.lock().as_ref().map(|remote| (remote.state.output_device_id == device_id, remote.kind(), remote.state.playing));
        if let Some((true, kind, _)) = selected {
            return if kind == Kind::Prepared { Ok(()) } else { self.sync(host).await };
        }
        let device = self.connect_device(host, &device_id).await?;
        if device.is_restricted { return Err("Spotify does not allow controlling this device".into()); }
        if let Some((_, kind, playing)) = selected {
            // Spotify moves its whole session — window, position and all.
            let play = playing && kind != Kind::Prepared;
            host.spotify(Method::PUT, "me/player".into(), Some(json!({ "device_ids": [device_id], "play": play }))).await?;
            {
                let mut guard = self.remote.lock();
                let remote = guard.as_mut().ok_or(RELEASED)?;
                remote.state.output_device_id = device_id;
                remote.state.output_device_name = device.name;
                remote.supports_volume = device.supports_volume;
                remote.state.volume = device.volume_percent.unwrap_or(remote.state.volume);
                if kind != Kind::Prepared { remote.expect_transfer(None, Some(play)); }
            }
            self.publish(host);
            return Ok(());
        }
        self.sync_soloist_session(host);
        let soloist_peek = self.soloist.lock().as_mut().map(|soloist| {
            soloist.rebase();
            (soloist.state.clone(), soloist.is_external_mode() && soloist.is_active, soloist.state.playing)
        });
        if let Some((mut state, true, was_playing)) = soloist_peek {
            // Transfer Spotify's active foreign/DJ session without pausing or replacing it with the local engine queue.
            host.spotify(Method::PUT, "me/player".into(), Some(json!({ "device_ids": [device_id], "play": was_playing }))).await?;
            let finalize = self.soloist.lock().take().and_then(|mut soloist| soloist.finalize_history(false));
            if let Some(event) = finalize {
                host.history(event);
            }
            state.output_device_id = device_id;
            state.output_device_name = device.name;
            state.volume = device.volume_percent.unwrap_or(state.volume);
            state.buffering = false;
            state.playing = was_playing;
            state.playback_speed = 1.0;
            state.audible_playback_speed = 1.0;
            state.error.clear();
            let expected_uri = (!state.current_uri.is_empty() && !is_dj_commentary_uri(&state.current_uri))
                .then(|| state.current_uri.clone());
            let mut remote = Remote::new(state, device.supports_volume);
            remote.mode = Mode::Foreign;
            remote.polling = true;
            remote.expect_transfer(expected_uri, Some(was_playing));
            *self.remote.lock() = Some(remote);
            self.publish(host);
            return Ok(());
        }
        let local_was_playing = soloist_peek
            .as_ref()
            .map_or_else(|| host.local_state().playing, |(_, _, playing)| *playing);
        if !local_was_playing {
            if soloist_peek.is_none() && host.local_state().preview {
                return Err("Return to This computer and finish the track preview before selecting another output".into());
            }
            let own_soloist_id = if self.soloist_backend.load(Ordering::Relaxed) {
                host.soloist_device_id().await
            } else { None };
            let active_foreign = Self::read_player(host).await?.filter(|player| {
                !own_soloist_id.as_deref().is_some_and(|id| player.device.id.as_deref() == Some(id))
                    && (player.is_playing
                        || (player.device.id.as_deref() == Some(&device_id) && player.item.is_some()))
            });
            if let Some(player) = active_foreign {
                // Local playback is paused: follow or transfer Spotify's active session instead of pausing it and showing a stale local queue.
                let already_here = player.device.id.as_deref() == Some(&device_id);
                if !already_here {
                    host.spotify(Method::PUT, "me/player".into(), Some(json!({ "device_ids": [device_id], "play": player.is_playing }))).await?;
                }
                let (queue, refresh) = match self.spotify_queue(host).await {
                    Ok(queue) => (queue, false),
                    Err(_) => (Vec::new(), true),
                };
                let finalize = self.soloist.lock().take().and_then(|mut soloist| soloist.finalize_history(false));
                if let Some(event) = finalize {
                    host.history(event);
                }
                let mut state = soloist_peek.map_or_else(|| host.local_state(), |(st, _, _)| st);
                state.playback_speed = 1.0;
                state.audible_playback_speed = 1.0;
                state.buffering = false;
                state.error.clear();
                let mut remote = Remote::new(state, device.supports_volume);
                remote.mode = Mode::Foreign;
                remote.polling = true;
                remote.refresh = refresh;
                remote.adopt_transport(&player);
                remote.state.output_device_id = device_id;
                remote.state.output_device_name = device.name;
                if !already_here {
                    remote.supports_volume = device.supports_volume;
                    remote.state.volume = device.volume_percent.unwrap_or(remote.state.volume);
                }
                remote.state.shuffle = player.shuffle_state;
                remote.state.repeat.clone_from(&player.repeat_state);
                remote.show_foreign(Some(&player), &queue);
                if !already_here {
                    let expected_uri = player.item.as_ref().map(|_| item_uri(&player))
                        .filter(|uri| !uri.is_empty() && !is_dj_commentary_uri(uri))
                        .map(str::to_owned);
                    remote.expect_transfer(expected_uri, Some(player.is_playing));
                }
                *self.remote.lock() = Some(remote);
                self.publish(host);
                return Ok(());
            }
        }
        let soloist_snapshot = {
            let mut guard = self.soloist.lock();
            guard.as_mut().map(|soloist| {
                soloist.rebase();
                let pos = soloist.state.position_ms;
                let was_playing = soloist.state.playing;
                let needs_pause = soloist.file.is_none() && (soloist.loaded_row.is_some() || soloist.state.playing);
                if let Some(file) = &soloist.file { file.pause(); }
                let index = if soloist.is_external_mode() { None } else { soloist.state.current_index };
                soloist.state.playing = false;
                soloist.state.buffering = false;
                let history = soloist.pause_history();
                (soloist.state.clone(), was_playing, needs_pause, index, pos, history)
            })
        };
        let (mut state, was_playing) = if let Some((st, was_playing, needs_pause, index, pos, history)) = soloist_snapshot {
            if let Some(event) = history {
                host.history(event);
            }
            if needs_pause {
                let _ = self.soloist_send(host, SoloistCommand::Pause).await;
            }
            if let Some(index) = index {
                let _ = host.engine(Some(EngineOp::Cursor { index, position_ms: pos, preserve_playlist: false })).await;
            }
            (st, was_playing)
        } else {
            let st = host.local_state();
            if st.preview { return Err("Return to This computer and finish the track preview before selecting another output".into()); }
            let playing = st.playing;
            // Await the actual engine pause before any remote transfer or start.
            host.pause_engine().await?;
            (st, playing)
        };
        host.spotify(Method::PUT, "me/player".into(), Some(json!({ "device_ids": [device_id], "play": false }))).await?;
        let view = self.remote_queue_view(host, host.engine(None).await?).await?;
        let leaving_file = state.current_index.and_then(|row| state.queue.get(row)).is_some_and(is_import);
        if leaving_file { state.position_ms = 0; }
        let finalize = self.soloist.lock().take().and_then(|mut soloist| soloist.finalize_history(false));
        if let Some(event) = finalize {
            host.history(event);
        }
        state.output_device_id = device_id;
        state.output_device_name = device.name;
        state.volume = device.volume_percent.unwrap_or(state.volume);
        state.buffering = false;
        state.playing = false;
        state.playback_speed = 1.0;
        state.audible_playback_speed = 1.0;
        state.error.clear();
        let position_ms = state.position_ms;
        let mut remote = Remote::new(state, device.supports_volume);
        remote.adopt_engine(view);
        remote.show_row(remote.anchor);
        remote.set_order(remote.plan.clone());
        let current = remote.anchor;
        if current.is_none() && !leaving_file {
            // Nothing local to hand over: show what the device plays.
            remote.mode = Mode::Foreign;
            remote.polling = true;
        }
        *self.remote.lock() = Some(remote);
        if !(current.is_some() && was_playing) {
            self.publish(host);
        }
        match current {
            Some(current) if was_playing => self.start(host, current, position_ms).await,
            None if leaving_file => Ok(()),
            Some(_) => Ok(()),
            None => self.sync(host).await,
        }
    }

    async fn return_local<H: Host>(&self, host: &H) -> Result<(), String> {
        let Some(kind) = self.remote.lock().as_ref().map(Remote::kind) else { return Ok(()); };
        // Returning is deliberately paused, never an automatic local fallback.
        let needs_pause = kind != Kind::Prepared || self.remote.lock().as_ref().is_some_and(|remote| remote.pause_dirty || remote.start_intent.is_some());
        let stopped = if needs_pause { self.command(host, Method::PUT, "pause", &[], None).await } else { Ok(()) };
        let Some(remote) = self.remote.lock().take() else { return Ok(()); };
        self.remote_generation.fetch_add(1, Ordering::Relaxed);
        self.changed.notify_one();
        // Resume here where the device was only if it played the engine's
        // order. Anything the phone started leaves the local queue alone.
        let resume = match (&remote.mode, remote.state.current_index) {
            (Mode::Owned(_), Some(row)) => Some((row, remote.position())),
            _ => None,
        };
        let soloist_active = self.soloist_backend.load(Ordering::Relaxed);
        let mut restored = match resume {
            Some((index, position_ms)) => host.engine(Some(EngineOp::Cursor { index, position_ms, preserve_playlist: false })).await.map(Some),
            None if soloist_active => host.engine(None).await.map(Some),
            None => Ok(None),
        };
        if soloist_active {
            let view = restored.as_mut().ok().and_then(Option::take);
            let (base, order) = match view {
                Some(EngineView { state, upcoming, repeat_current_on_eof }) =>
                    (state, Some((upcoming, repeat_current_on_eof))),
                None => (None, None),
            };
            let mut soloist = SoloistLocal::from_engine(base.unwrap_or_else(|| host.local_state()), host.soloist_is_active());
            if let Some((upcoming, repeat_current_on_eof)) = order {
                soloist.adopt_order(upcoming, repeat_current_on_eof);
            }
            *self.soloist.lock() = Some(soloist);
            self.publish_soloist(host);
        } else if resume.is_none() || restored.is_err() {
            // A restore publishes the engine's own state through the normal path.
            host.publish_local();
        }
        restored.map(drop)?;
        stopped.map_err(|error| format!("Could not pause the previous output: {error}. Stop it in Spotify before resuming here."))
    }

    async fn disconnect<H: Host>(&self, host: &H) {
        let _operation = self.operation.lock().await;
        if let Some(pending) = self.startup.lock().as_mut() { pending.cancel(); }
        self.clear_follow_remote();
        if let Err(error) = self.return_local(host).await { self.report_error(host, &error); }
        if self.soloist_backend.load(Ordering::Relaxed) {
            self.sync_soloist_session(host);
            let needs_pause = self.soloist.lock().as_ref().is_some_and(|s| s.loaded_row.is_some() || s.state.playing);
            if needs_pause {
                let _ = self.soloist_send(host, SoloistCommand::Pause).await;
            }
            let history = if let Some(soloist) = self.soloist.lock().as_mut() {
                soloist.state.playing = false;
                soloist.state.buffering = false;
                soloist.file = None;
                soloist.loaded_row = None;
                soloist.prequeued = None;
                soloist.start = None;
                soloist.finalize_history(false)
            } else {
                None
            };
            if let Some(event) = history {
                host.history(event);
            }
            self.publish_soloist(host);
        }
    }

    /// Off is set before the hand-back, under the same operation lock, so no
    /// selection can slip in between; the hand-back itself is `disconnect`'s.
    async fn set_enabled<H: Host>(&self, host: &H, enabled: bool) {
        let _operation = self.operation.lock().await;
        self.enabled.store(enabled, Ordering::Relaxed);
        if enabled { return; }
        self.clear_follow_remote();
        if let Err(error) = self.return_local(host).await { self.report_error(host, &error); }
    }

    async fn run<H: Host>(&self, host: &H, action: Action) -> Result<(), String> {
        self.run_if(host, action, || true).await
    }

    fn uses_local_queue(&self) -> bool {
        if self.remote.lock().is_some() { return false; }
        !self.soloist.lock().as_ref().is_some_and(SoloistLocal::is_external_mode)
    }

    /// The media keys and UI share the same pending Play. A Pause, second
    /// Toggle or explicit selection supersedes it before any audio starts.
    async fn queue_operation<H: Host>(&self, host: &H, action: Option<&Action>, ready: impl FnOnce() -> bool + Send)
        -> Result<Option<tokio::sync::MutexGuard<'_, ()>>, String>
    {
        let operation = self.operation.lock().await;
        if !ready() { return Ok(None); }
        let rx = {
            let mut startup = self.startup.lock();
            let Some(pending) = startup.as_mut() else { return Ok(Some(operation)); };
            if !self.uses_local_queue() || matches!(action, Some(Action::Volume(_))) {
                return Ok(Some(operation));
            }
            pending.defer(action)
        };
        let Some(rx) = rx else { return Ok(None); };
        let soloist = self.soloist_backend.load(Ordering::Relaxed);
        // Never hold the operation lock across login or queue restore. Connect
        // events, cancellation and logout must still be able to run.
        drop(operation);
        match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Ok(None),
            Err(_) => {
                let error = "Still restoring playback. Please try again in a moment.";
                self.report_error(host, error);
                return Err(error.into());
            }
        }
        let operation = self.operation.lock().await;
        Ok((soloist == self.soloist_backend.load(Ordering::Relaxed) && self.uses_local_queue()).then_some(operation))
    }

    async fn run_if<H: Host>(&self, host: &H, action: Action, ready: impl FnOnce() -> bool + Send) -> Result<(), String> {
        let Some(operation) = self.queue_operation(host, Some(&action), ready).await? else { return Ok(()); };
        // Transport can beat the handoff timer to the operation lock.
        // Resolve an outgoing Spotify-managed queue before addressing it.
        if matches!(action, Action::Next | Action::Previous | Action::Pause | Action::Seek(_) | Action::Index(_))
            && self.soloist.lock().as_ref().is_some_and(|s| s.is_external_mode() && !s.is_active)
        {
            self.poll_follow_remote(host).await;
        }
        let kind = self.remote.lock().as_ref().map(Remote::kind);
        if kind == Some(Kind::Foreign) {
            let foreign_tracks = match &action {
                Action::Add(track, _) => Some(std::slice::from_ref(track)),
                Action::AddBatch(tracks, _) => Some(tracks.as_slice()),
                _ => None,
            };
            if let Some(tracks) = foreign_tracks {
                let result = self.queue_on_spotify_unlocked(host, operation, tracks).await;
                let _operation = self.operation.lock().await;
                let current_kind = self.remote.lock().as_ref().map(Remote::kind);
                self.finish_operation(host, current_kind, &result);
                return result;
            }
        }
        if kind.is_none() && matches!(action,
            Action::Play | Action::Toggle | Action::Queue(..) | Action::PlayDj
            | Action::ResumePlaylistQueue(..) | Action::PlayOnlyTrack(..)
        ) {
            self.clear_follow_remote();
        }
        let result = match kind {
            None if self.soloist_backend.load(Ordering::Relaxed) => self.run_soloist(host, action).await,
            None if matches!(action, Action::PlayDj) => Err(DJ_REQUIRES_SOLOIST.into()),
            None => host.local(action).await,
            Some(kind) => self.run_remote(host, kind, action).await,
        };
        if kind.is_none() && self.soloist_backend.load(Ordering::Relaxed) {
            if let Err(error) = &result {
                self.report_error(host, error);
            } else {
                let cleared = self.soloist.lock().as_mut().is_some_and(|s| {
                    if s.state.error.is_empty() { return false; }
                    s.state.error.clear();
                    true
                });
                if cleared { self.publish_soloist_transport(host); }
                self.changed.notify_one();
            }
        } else {
            self.finish_operation(host, kind, &result);
        }
        result
    }

    fn finish_operation<H: Host, T>(&self, host: &H, kind: Option<Kind>, result: &Result<T, String>) {
        if let Err(error) = result { self.report_error(host, error); }
        else if kind.is_some() {
            let recovered = self.remote.lock().as_mut().is_some_and(|remote| {
                let unapplied = remote.start_intent.is_some() || remote.repeat_dirty || remote.pause_dirty
                    || matches!(&remote.mode, Mode::Owned(window) if window.stale);
                if remote.state.error.is_empty() || unapplied { return false; }
                remote.state.error.clear();
                true
            });
            if recovered { self.publish_transport(host); }
        }
        if kind.is_some() { self.changed.notify_one(); }
    }

    async fn play_playlist_row<H: Host>(
        &self,
        host: &H,
        selection: PlaylistRows<Vec<Track>>,
        index: usize,
        context: &str,
        start: PlaylistRowStart,
    ) -> Result<Option<PlayedPlaylistRow>, String> {
        let Some(_operation) = self.queue_operation(host, None, || true).await? else { return Ok(None); };
        let target = {
            let guard = self.remote.lock();
            if let Some(remote) = guard.as_ref() {
                // The phone may now own a different queue even when the paused
                // engine still holds precisely the rows the last click sent.
                if let PlaylistRows::Reuse(receipt) = &selection {
                    if remote.kind() == Kind::Foreign || receipt.revision != remote.engine_revision
                        || !remote.state.queue.get(index).is_some_and(remote_playable) {
                        return Ok(None);
                    }
                }
                Some((remote.kind(), remote.state.output_device_id.clone()))
            } else { None }
        };
        let soloist_local = target.is_none() && self.soloist_backend.load(Ordering::Relaxed);
        if target.is_none() {
            self.clear_follow_remote();
        }
        if soloist_local {
            return self.play_soloist_playlist_row(host, selection, index, context, start).await;
        }
        let result = async {
            let mut index = index;
            if target.is_some() {
                if start.force_shuffle {
                    return Err("Starting a fresh local shuffle requires This computer".into());
                }
                if let PlaylistRows::Rows(rows) = &selection {
                    if start.automatic && rows.get(index).is_some_and(is_import) {
                        index = self.remote_start_index(host, rows, index, context).await?;
                    }
                    validate_remote_track(rows.get(index).ok_or("queue index is out of range")?)?;
                }
            }
            let output = target.as_ref().map_or("", |(_, id)| id.as_str());
            let reused = matches!(&selection, PlaylistRows::Reuse(_));
            let Some(mut played) = host
                .playlist_row(selection, index, context, output, start)
                .await?
            else {
                return Ok(None);
            };
            if target.is_some() {
                let view = host.engine(None).await?;
                if !view.state.as_ref().is_some_and(|state| state.queue_revision == played.queue_revision) {
                    if reused { return Ok(None); }
                    return Err("The engine queue changed before the Spotify device could start".into());
                }
                self.start_installed_queue(host, view, false).await?;
                played.queue_revision = self.remote.lock().as_ref().ok_or(RELEASED)?.state.queue_revision;
            }
            Ok(Some(played))
        }.await;
        // A miss did not act on the output, clear an error or wake its watcher.
        if !matches!(result, Ok(None)) {
            self.finish_operation(host, target.map(|(kind, _)| kind), &result);
        }
        result
    }

    async fn run_remote<H: Host>(&self, host: &H, kind: Kind, action: Action) -> Result<(), String> {
        let foreign = kind == Kind::Foreign;
        match action {
            Action::Speed(_) | Action::Preview(..) | Action::RestorePreview(_) => Err(LOCAL_ONLY.into()),
            Action::ResumePlaylistQueue(..) | Action::PlayOnlyTrack(..) =>
                Err("Resume queue and Play only this song require This computer".into()),
            Action::Volume(percent) => self.volume(host, percent).await,
            Action::Seek(position_ms) => self.seek(host, kind, position_ms).await,
            Action::Pause => self.pause(host, kind).await,
            Action::Play => self.play(host, kind).await,
            Action::Toggle => self.toggle_remote(host, kind).await,
            Action::Next => self.next(host, kind).await,
            Action::Previous => self.previous(host, kind).await,
            Action::Shuffle(enabled) if foreign => self.foreign_setting(host, "shuffle", enabled.to_string()).await,
            Action::Shuffle(enabled) => self.edit(host, kind, EngineOp::Shuffle(enabled)).await,
            Action::Repeat(mode) => {
                if !matches!(mode.as_str(), "off" | "context" | "track") { return Err("invalid repeat mode".into()); }
                if foreign { self.foreign_setting(host, "repeat", mode).await } else { self.edit(host, kind, EngineOp::Repeat(&mode)).await }
            }
            Action::Queue(queue, index, context, automatic, paused) => self.play_queue(host, queue, index, context, automatic, paused).await,
            Action::Index(index) if foreign => self.play_foreign_row(host, index).await,
            Action::Index(index) => self.jump(host, index).await,
            Action::Add(_, _) | Action::AddBatch(_, _) if foreign => unreachable!("foreign queue additions run unlocked in Core::run"),
            Action::Add(track, context) => self.edit(host, kind, EngineOp::Add(&track, &context)).await,
            Action::AddBatch(tracks, _) if tracks.is_empty() => Ok(()),
            Action::AddBatch(tracks, context) => self.edit(host, kind, EngineOp::AddBatch(&tracks, &context)).await,
            Action::PlayNext(..) if foreign => Err(FOREIGN_QUEUE.into()),
            Action::PlayNext(track, context) => {
                validate_remote_track(&track)?;
                let (after_index, insert_at) = {
                    let guard = self.remote.lock();
                    let remote = guard.as_ref().ok_or(RELEASED)?;
                    let after = if kind == Kind::Prepared { remote.anchor } else { remote.state.current_index };
                    let at = after.map_or(0, |row| row.saturating_add(1).min(remote.state.queue.len()));
                    (after, at)
                };
                self.edit(host, kind, EngineOp::PlayNext(&track, &context, after_index, insert_at)).await
            }
            Action::Remove(_) | Action::Move(..) if foreign => Err(FOREIGN_QUEUE.into()),
            Action::Remove(index) => self.edit(host, kind, EngineOp::Remove(index)).await,
            Action::Move(from, to) => self.edit(host, kind, EngineOp::Move(from, to)).await,
            Action::PlayDj => self.play_remote_dj(host).await,
        }
    }

    async fn play_remote_dj<H: Host>(&self, host: &H) -> Result<(), String> {
        let path = self
            .remote
            .lock()
            .as_ref()
            .ok_or(RELEASED)?
            .device_path("play", &[])?;
        host.spotify(
            Method::PUT,
            path,
            Some(json!({ "context_uri": AI_DJ_CONTEXT_URI })),
        )
        .await
        .map_err(|_| DJ_REMOTE_UNSUPPORTED.to_owned())?;
        if let Some(remote) = self.remote.lock().as_mut() {
            remote.mode = Mode::Foreign;
            remote.state.context = AI_DJ_LOCAL_CONTEXT.to_owned();
            remote.state.playing = true;
            remote.state.error.clear();
            remote.expect(None, Some(true));
            remote.refresh = true;
        }
        self.publish(host);
        Ok(())
    }

    async fn volume<H: Host>(&self, host: &H, percent: u8) -> Result<(), String> {
        if percent > 100 { return Err("volume percent must be between 0 and 100".into()); }
        if !self.remote.lock().as_ref().is_some_and(|remote| remote.supports_volume) {
            return Err("This Spotify device does not support remote volume control".into());
        }
        self.command(host, Method::PUT, "volume", &[("volume_percent", percent.to_string())], None).await?;
        if let Some(remote) = self.remote.lock().as_mut() { remote.state.volume = percent; }
        self.publish_transport(host);
        Ok(())
    }

    async fn seek<H: Host>(&self, host: &H, kind: Kind, position_ms: u32) -> Result<(), String> {
        let duration = self.remote.lock().as_ref().map_or(0, |remote| remote.state.duration_ms);
        let position_ms = if duration == 0 { position_ms } else { position_ms.min(duration) };
        let staged = kind == Kind::Prepared || self.remote.lock().as_ref().is_some_and(|remote| remote.start_intent.is_some());
        if !staged {
            self.command(host, Method::PUT, "seek", &[("position_ms", position_ms.to_string())], None).await?;
        }
        if let Some(remote) = self.remote.lock().as_mut() {
            remote.state.position_ms = position_ms;
            remote.anchored = Instant::now();
            if let Some(intent) = remote.start_intent.as_mut() { intent.position_ms = position_ms; }
            if !staged {
                remote.expect(Some(remote.state.current_uri.clone()), None);
                if let Some(pending) = remote.pending.as_mut() { pending.position_ms = Some(position_ms); }
            }
        }
        self.publish_transport(host);
        Ok(())
    }

    async fn pause<H: Host>(&self, host: &H, kind: Kind) -> Result<(), String> {
        let needs_pause = kind != Kind::Prepared || self.remote.lock().as_ref().is_some_and(|remote| remote.start_intent.is_some());
        if needs_pause { self.command(host, Method::PUT, "pause", &[], None).await?; }
        if let Some(remote) = self.remote.lock().as_mut() {
            remote.start_intent = None;
            remote.rebase();
            remote.state.playing = false;
            // A staged queue with its start cancelled has nothing left to watch.
            if kind != Kind::Prepared { remote.expect(None, Some(false)); } else { remote.polling = remote.pause_dirty; }
        }
        self.publish_transport(host);
        Ok(())
    }

    async fn play<H: Host>(&self, host: &H, kind: Kind) -> Result<(), String> {
        let (current, position_ms, stale) = {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            let stale = matches!(&remote.mode, Mode::Owned(window) if window.stale);
            (remote.state.current_index, remote.state.position_ms, stale)
        };
        if kind == Kind::Prepared || stale {
            return self.start(host, current.ok_or("No track is selected")?, position_ms).await;
        }
        self.command(host, Method::PUT, "play", &[], None).await?;
        if let Some(remote) = self.remote.lock().as_mut() {
            remote.rebase();
            remote.state.playing = true;
            remote.expect(None, Some(true));
        }
        self.publish_transport(host);
        Ok(())
    }

    async fn toggle_remote<H: Host>(&self, host: &H, kind: Kind) -> Result<(), String> {
        let (device, pending_intent) = {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            let intent = if remote.start_intent.is_some() {
                Some(true)
            } else if kind == Kind::Prepared {
                Some(false)
            } else {
                remote.pending.as_ref().filter(|pending| pending.since.elapsed() < GRACE)
                    .and_then(|pending| pending.playing)
            };
            (remote.state.output_device_id.clone(), intent)
        };
        // Hidden paused devices aren't polled. Resolve the toggle on demand,
        // but preserve unconfirmed intent while Spotify applies our own command.
        let playing = match pending_intent {
            Some(playing) => playing,
            None => Self::read_selected_player(host, &device).await?.is_some_and(|player| player.is_playing),
        };
        if playing { self.pause(host, kind).await } else { self.play(host, kind).await }
    }

    async fn next<H: Host>(&self, host: &H, kind: Kind) -> Result<(), String> {
        if kind == Kind::Foreign {
            self.command(host, Method::POST, "next", &[], None).await?;
            if let Some(remote) = self.remote.lock().as_mut() {
                // The phone's queue is shown in Spotify's order: its next row is due.
                let next = remote.state.current_index.and_then(|row| remote.state.queue.get(row + 1)).map(|track| track.uri.clone());
                remote.expect(next, None);
            }
            return Ok(());
        }
        let (current, step) = {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            let step = match &remote.mode {
                Mode::Owned(window) if !window.stale => window.rows.get(window.at + 1).copied().flatten()
                    .map(|row| (row, window.uris[window.at + 1].clone())),
                _ => None,
            };
            (remote.state.current_index, step)
        };
        let Some(current) = current else { return Ok(()); };
        let Some((row, uri)) = step else {
            // Nothing staged next on the device: send the order from the next row.
            let order = self.order(host, Some(current), current).await?;
            return match order.first() {
                Some(&next) => self.start(host, next, 0).await,
                None => self.finish(host).await,
            };
        };
        self.command(host, Method::POST, "next", &[], None).await?;
        {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            let duplicate = remote.state.current_uri == uri;
            if let Mode::Owned(window) = &mut remote.mode { window.at += 1; }
            remote.consumed.insert(row);
            remote.show_row(Some(row));
            remote.state.position_ms = 0;
            remote.state.playing = true;
            remote.anchored = Instant::now();
            // Devices differ on whether a skip while paused resumes; the
            // reading settles that.
            remote.expect(Some(uri), None);
            if duplicate {
                if let Some(pending) = remote.pending.as_mut() { pending.position_ms = Some(0); }
            }
        }
        self.show_order(host, row).await
    }

    async fn previous<H: Host>(&self, host: &H, kind: Kind) -> Result<(), String> {
        if kind == Kind::Foreign {
            self.command(host, Method::POST, "previous", &[], None).await?;
            if let Some(remote) = self.remote.lock().as_mut() { remote.expect(None, None); }
            return Ok(());
        }
        let (current, back) = {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            let back = match &remote.mode {
                Mode::Owned(window) if !window.stale => Some((remote.position() < 3000 && window.at > 0)
                    .then(|| window.rows[window.at - 1].map(|row| (row, window.uris[window.at - 1].clone()))).flatten()),
                _ => None,
            };
            (remote.state.current_index, back)
        };
        let current = current.ok_or("No track is selected")?;
        // Nothing earlier on the device (or nothing sent yet): restart this row.
        let Some(back) = back else { return self.start(host, current, 0).await; };
        self.command(host, Method::POST, "previous", &[], None).await?;
        let row = {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            let row = match back {
                Some((row, uri)) => {
                    // Spotify's Previous steps back once this item is under 3 s in.
                    if let Mode::Owned(window) = &mut remote.mode { window.at -= 1; }
                    remote.consumed.remove(&current);
                    remote.show_row(Some(row));
                    remote.expect(Some(uri), None);
                    row
                }
                None => {
                    let uri = remote.state.current_uri.clone();
                    remote.expect(Some(uri), None);
                    current
                }
            };
            remote.state.position_ms = 0;
            remote.state.playing = true;
            remote.anchored = Instant::now();
            row
        };
        self.show_order(host, row).await
    }

    /// Publishes the order from the device's row after Spotify moved there
    /// on its own; the window itself is checked by the next reconciliation.
    async fn show_order<H: Host>(&self, host: &H, row: usize) -> Result<(), String> {
        self.reanchor(host, row, self.snapshot().map_or(0, |state| state.position_ms)).await?;
        let order = self.order(host, Some(row), row).await?;
        if let Some(remote) = self.remote.lock().as_mut() { remote.set_order(order); }
        self.publish(host);
        Ok(())
    }

    /// The order ran out: stop, and let the next Play start the last row again.
    async fn finish<H: Host>(&self, host: &H) -> Result<(), String> {
        let playing = self.remote.lock().as_ref().is_some_and(|remote| remote.state.playing);
        if playing { self.command(host, Method::PUT, "pause", &[], None).await?; }
        {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            remote.start_intent = None;
            remote.state.playing = false;
            remote.state.position_ms = 0;
            remote.anchored = Instant::now();
            remote.set_order(Vec::new());
            if let Mode::Owned(window) = &mut remote.mode { window.stale = true; }
            if playing { remote.expect(None, Some(false)); }
        }
        self.publish(host);
        Ok(())
    }

    async fn jump<H: Host>(&self, host: &H, index: usize) -> Result<(), String> {
        {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            validate_remote_track(remote.state.queue.get(index).ok_or("queue index is out of range")?)?;
        }
        self.start(host, index, 0).await
    }

    async fn remote_start_index<H: Host>(&self, host: &H, queue: &[Track], index: usize, context: &str) -> Result<usize, String> {
        let excluded = host.exclusions(context).await?;
        (index..queue.len()).chain(0..index)
            .find(|&row| remote_playable(&queue[row]) && !excluded.contains(&queue[row].id))
            .ok_or_else(|| "No eligible tracks remain for automatic playback".to_owned())
    }

    // A transfer mid-file or a shuffle draw can put a local occurrence at
    // the cursor. Consume it using the engine's actual order and exclusions.
    async fn remote_queue_view<H: Host>(&self, host: &H, mut view: EngineView) -> Result<EngineView, String> {
        if let Some(state) = &mut view.state {
            if state.current_index.and_then(|row| state.queue.get(row)).is_some_and(is_import) {
                let next = view.upcoming.iter().copied()
                    .find(|&row| state.queue.get(row).is_some_and(remote_playable));
                if let Some(index) = next {
                    return host.engine(Some(EngineOp::Cursor { index, position_ms: 0, preserve_playlist: false })).await;
                }
                // The queue ended on a file. Leave the receiving device
                // paused without restoring its stale Spotify session.
                state.current_index = None;
            }
        }
        Ok(view)
    }

    async fn play_queue<H: Host>(&self, host: &H, queue: Vec<Track>, index: usize, context: String, automatic: bool, paused: bool) -> Result<(), String> {
        if queue.is_empty() {
            let view = host.engine(Some(EngineOp::Restore { queue: &queue, index: 0, position_ms: 0, context: &context, automatic: false })).await?;
            {
                let mut guard = self.remote.lock();
                let remote = guard.as_mut().ok_or(RELEASED)?;
                let needs_pause = remote.kind() != Kind::Prepared || remote.pause_dirty || remote.start_intent.is_some();
                remote.adopt_engine(view);
                remote.show_row(None);
                remote.set_order(Vec::new());
                remote.state.position_ms = 0;
                remote.state.playing = false;
                remote.mode = Mode::Prepared;
                remote.pending = None;
                remote.start_intent = None;
                remote.pause_dirty = needs_pause;
                remote.polling = needs_pause;
            }
            self.publish(host);
            self.apply_pause(host).await?;
            return Ok(());
        }
        if index >= queue.len() { return Err("queue index is out of range".into()); }
        let index = if automatic {
            self.remote_start_index(host, &queue, index, &context).await?
        } else { index };
        validate_remote_track(&queue[index])?;
        let view = host.engine(Some(EngineOp::Restore { queue: &queue, index, position_ms: 0, context: &context, automatic })).await?;
        self.start_installed_queue(host, view, paused).await
    }

    async fn start_installed_queue<H: Host>(&self, host: &H, view: EngineView, paused: bool) -> Result<(), String> {
        let view = self.remote_queue_view(host, view).await?;
        let current = {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            // A paused start stages the queue the way a paused selection does:
            // the device only has to stop what it was playing.
            let needs_pause = remote.kind() != Kind::Prepared || remote.pause_dirty || remote.start_intent.is_some();
            remote.adopt_engine(view);
            remote.consumed.clear();
            // Old URIs remain on the device until the write succeeds, but they
            // no longer name any occurrence in this replacement queue.
            if let Mode::Owned(window) = &mut remote.mode {
                window.rows.fill(None);
                window.stale = true;
            }
            remote.pending = None;
            remote.show_row(remote.anchor);
            remote.state.position_ms = 0;
            remote.state.playing = false;
            remote.anchored = Instant::now();
            remote.set_order(remote.plan.clone());
            if paused {
                remote.mode = Mode::Prepared;
                remote.start_intent = None;
                remote.pause_dirty = needs_pause;
                remote.polling = needs_pause;
            }
            remote.anchor
        };
        if paused {
            self.publish(host);
            return self.apply_pause(host).await;
        }
        // Either way publishes once, with the state Spotify's answer settles.
        match current {
            Some(current) => self.start(host, current, 0).await,
            None => self.finish(host).await,
        }
    }

    /// Commit the device's occurrence to the canonical engine queue. The engine
    /// consumes upcoming draws/history without replacing any rows.
    async fn reanchor<H: Host>(&self, host: &H, index: usize, position_ms: u32) -> Result<(), String> {
        let view = host.engine(Some(EngineOp::Cursor { index, position_ms, preserve_playlist: false })).await?;
        let mut guard = self.remote.lock();
        let remote = guard.as_mut().ok_or(RELEASED)?;
        remote.adopt_engine(view);
        remote.consumed.clear();
        Ok(())
    }

    /// The engine's order from the device's row (or, after that row was
    /// removed, from where it was). Re-anchors when the engine's own order
    /// cannot answer.
    async fn order<H: Host>(&self, host: &H, current: Option<usize>, cut: usize) -> Result<Vec<usize>, String> {
        let position_ms = {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            match remote.order_from(current, cut) {
                Some(order) if !(order.is_empty() && remote.lap_spent(current)) => return Ok(order),
                _ => if current.is_some() { remote.position() } else { 0 },
            }
        };
        self.reanchor(host, current.unwrap_or(cut), position_ms).await?;
        let guard = self.remote.lock();
        Ok(guard.as_ref().ok_or(RELEASED)?.order_from(current, cut).unwrap_or_default())
    }

    /// Starts the engine's order on the device at `current`.
    async fn start<H: Host>(&self, host: &H, current: usize, position_ms: u32) -> Result<(), String> {
        self.start_from(host, current, position_ms, Instant::now()).await
    }

    /// Starts, or retries, a selection made at `since`. It publishes once,
    /// when Spotify has answered: playing, or the staged row with the intent
    /// kept for retry. A play button that showed paused while the request was
    /// out would flicker on every start.
    async fn start_from<H: Host>(&self, host: &H, current: usize, position_ms: u32, since: Instant) -> Result<(), String> {
        {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            validate_remote_track(remote.state.queue.get(current).ok_or("queue index is out of range")?)?;
            remote.start_intent = Some(StartIntent { current, position_ms, since });
            remote.pending = None;
            remote.show_row(Some(current));
            remote.state.position_ms = position_ms;
            remote.state.playing = false;
            remote.anchored = Instant::now();
            remote.polling = true;
            if let Mode::Owned(window) = &mut remote.mode { window.stale = true; }
        }
        let result = self.send_start(host, current, position_ms).await;
        self.publish(host);
        result
    }

    /// Spotify's own shuffle and repeat go out of the way first unless the
    /// router already owns the device.
    async fn send_start<H: Host>(&self, host: &H, current: usize, position_ms: u32) -> Result<(), String> {
        if self.remote.lock().as_ref().is_some_and(|remote| remote.anchor != Some(current)) {
            self.reanchor(host, current, position_ms).await?;
        }
        let order = self.order(host, Some(current), current).await?;
        let (configure, tail) = {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            remote.consumed.insert(current);
            let configure = (remote.kind() != Kind::Owned).then(|| (
                remote.device_path("shuffle", &[("state", "false".into())]),
                remote.device_path("repeat", &[("state", remote.spotify_repeat().into())]),
            ));
            let tail = remote.window_tail(&order);
            remote.set_order(order);
            (configure, tail)
        };
        if let Some((shuffle, repeat)) = configure {
            host.spotify(Method::PUT, shuffle?, None).await?;
            host.spotify(Method::PUT, repeat?, None).await?;
        }
        self.send_window(host, current, tail, position_ms).await
    }

    /// Hands Spotify the device's row followed by `tail`, resuming at
    /// `position_ms`: a brief rebuffer, never a restart from 0.
    async fn send_window<H: Host>(&self, host: &H, current: usize, tail: Vec<usize>, position_ms: u32) -> Result<(), String> {
        let (path, uris) = {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            validate_remote_track(remote.state.queue.get(current).ok_or("queue index is out of range")?)?;
            let uris: Vec<String> = std::iter::once(current).chain(tail.iter().copied())
                .map(|row| remote.state.queue[row].uri.clone()).collect();
            (remote.device_path("play", &[])?, uris)
        };
        host.spotify(Method::PUT, path, Some(json!({ "uris": uris, "offset": { "position": 0 }, "position_ms": position_ms }))).await?;
        let mut guard = self.remote.lock();
        let remote = guard.as_mut().ok_or(RELEASED)?;
        let uri = uris[0].clone();
        remote.mode = Mode::Owned(Window {
            rows: std::iter::once(Some(current)).chain(tail.into_iter().map(Some)).collect(),
            uris,
            at: 0,
            stale: false,
            expired: false,
        });
        remote.show_row(Some(current));
        remote.state.playing = true;
        remote.state.position_ms = position_ms;
        remote.state.error.clear();
        remote.failures = 0;
        remote.pause_dirty = false;
        remote.anchored = Instant::now();
        remote.expect(Some(uri), Some(true));
        remote.start_intent = None;
        Ok(())
    }

    /// Applies a queue edit to the engine and carries the device through it:
    /// Spotify hears a new window only when what it holds no longer matches.
    async fn edit<H: Host>(&self, host: &H, kind: Kind, op: EngineOp<'_>) -> Result<(), String> {
        let remap = match op {
            EngineOp::PlayNext(_, _, _, at) => Remap::Insert(at),
            EngineOp::Remove(row) => Remap::Remove(row),
            EngineOp::Move(from, to) => Remap::Move(from, to),
            _ => Remap::Keep,
        };
        // Toggling shuffle replaces the bag of draws; repeat keeps it.
        let new_draw = matches!(op, EngineOp::Shuffle(_));
        let shuffling_on = matches!(op, EngineOp::Shuffle(true));
        let (before, repeat_before) = {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            (remote.state.current_index, remote.spotify_repeat())
        };
        let view = host.engine(Some(op)).await?;
        let (current, removed, anchor, position_ms, repeat_after) = {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            remote.adopt_engine(view);
            if let Some(mut intent) = remote.start_intent.take() {
                if let Some(current) = remap.apply(intent.current) {
                    intent.current = current;
                    remote.start_intent = Some(intent);
                } else if let Some(current) = remote.anchor {
                    intent.current = current;
                    intent.position_ms = 0;
                    remote.start_intent = Some(intent);
                }
            }
            if kind == Kind::Prepared {
                // Nothing plays there yet: the view is the engine's own. Its
                // replacement for a removed current row starts from 0.
                if matches!(remap, Remap::Remove(row) if before == Some(row)) { remote.state.position_ms = 0; }
                remote.show_row(remote.anchor);
                remote.set_order(remote.plan.clone());
                drop(guard);
                self.publish(host);
                return Ok(());
            }
            let current = before.and_then(|row| remap.apply(row));
            remote.consumed = if new_draw { HashSet::new() } else { remote.consumed.iter().filter_map(|row| remap.apply(*row)).collect() };
            if let Mode::Owned(window) = &mut remote.mode {
                for row in &mut window.rows { *row = row.and_then(|row| remap.apply(row)); }
            }
            remote.show_row(current);
            let removed = match remap { Remap::Remove(row) if current.is_none() && before.is_some() => Some(row), _ => None };
            remote.repeat_dirty |= remote.spotify_repeat() != repeat_before;
            (current, removed, remote.anchor, remote.position(), remote.spotify_repeat())
        };
        self.publish(host);
        if shuffling_on && current.is_some() && anchor != current {
            // A new shuffle draw has to leave out the row the device plays.
            self.reanchor(host, current.unwrap_or_default(), position_ms).await?;
        }
        if repeat_after != repeat_before { self.apply_repeat(host).await?; }
        if let Some(cut) = removed {
            // The device's row is gone: continue where the engine order resumes.
            let order = self.order(host, None, cut).await?;
            let playing = self.remote.lock().as_ref().is_some_and(|remote| remote.state.playing);
            return match order.first().copied() {
                Some(next) if playing => self.start(host, next, 0).await,
                Some(next) => {
                    if let Some(remote) = self.remote.lock().as_mut() {
                        remote.consumed.insert(next);
                        remote.show_row(Some(next));
                        remote.state.position_ms = 0;
                        remote.set_order(order[1..].to_vec());
                        if let Mode::Owned(window) = &mut remote.mode { window.stale = true; }
                    }
                    self.publish(host);
                    Ok(())
                }
                None => self.finish(host).await,
            };
        }
        let Some(current) = current else {
            self.publish(host);
            return Ok(());
        };
        let order = self.order(host, Some(current), current).await?;
        self.settle(host, current, order).await
    }

    async fn eligibility_changed<H: Host>(&self, host: &H) {
        let _operation = self.operation.lock().await;
        let kind = self.remote.lock().as_ref().map(Remote::kind);
        if kind.is_none() && self.soloist_backend.load(Ordering::Relaxed) {
            self.ensure_soloist(host);
            if self.soloist.lock().as_ref().is_some_and(SoloistLocal::is_external_mode) {
                return;
            }
            if let Ok(view) = host.engine(None).await {
                if let Some(soloist) = self.soloist.lock().as_mut() {
                    if !soloist.is_external_mode() {
                        soloist.adopt_view(view, Remap::Keep);
                    }
                }
                self.publish_soloist(host);
                self.changed.notify_one();
            }
            return;
        }
        if !matches!(kind, Some(Kind::Prepared | Kind::Owned)) { return; }
        let result: Result<(), String> = async {
            let view = host.engine(None).await?;
            let current = {
                let mut guard = self.remote.lock();
                let remote = guard.as_mut().ok_or(RELEASED)?;
                remote.adopt_engine(view);
                remote.state.current_index
            };
            if let Some(current) = current {
                let order = self.order(host, Some(current), current).await?;
                self.settle(host, current, order).await?;
            }
            Ok(())
        }.await;
        if let Err(error) = &result {
            // The engine kept the change: a stale window sends it on the next
            // reconciliation, or on Play.
            if let Some(Mode::Owned(window)) = self.remote.lock().as_mut().map(|remote| &mut remote.mode) { window.stale = true; }
            self.report_error(host, error);
        }
        self.changed.notify_one();
    }

    /// Publish canonical edits even if the Spotify write fails. A stale window
    /// keeps ownership and retries on reconciliation; paused edits wait for Play.
    async fn settle<H: Host>(&self, host: &H, current: usize, order: Vec<usize>) -> Result<(), String> {
        let send = {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            let tail = remote.window_tail(&order);
            let playing = remote.state.playing;
            let position_ms = remote.position();
            remote.set_order(order);
            match &mut remote.mode {
                Mode::Owned(window) if window_differs(window, current, &tail) => {
                    window.stale = true;
                    if playing { Some((tail, position_ms)) } else { None }
                }
                _ => None,
            }
        };
        self.publish_changed(host);
        if let Some((tail, position_ms)) = send {
            self.send_window(host, current, tail, position_ms).await?;
            self.publish_changed(host);
        }
        Ok(())
    }

    async fn foreign_setting<H: Host>(&self, host: &H, endpoint: &str, value: String) -> Result<(), String> {
        self.command(host, Method::PUT, endpoint, &[("state", value.clone())], None).await?;
        if let Some(remote) = self.remote.lock().as_mut() {
            if endpoint == "shuffle" { remote.state.shuffle = value == "true"; } else { remote.state.repeat = value; }
        }
        self.publish_transport(host);
        Ok(())
    }

    async fn play_foreign_row<H: Host>(&self, host: &H, index: usize) -> Result<(), String> {
        let (path, uris) = {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            let rows = &remote.state.queue;
            validate_remote_track(rows.get(index).ok_or("queue index is out of range")?)?;
            let uris: Vec<&str> = rows[index..].iter().filter(|track| remote_playable(track)).take(WINDOW).map(|track| track.uri.as_str()).collect();
            (remote.device_path("play", &[])?, json!({ "uris": uris, "offset": { "position": 0 } }))
        };
        host.spotify(Method::PUT, path, Some(uris)).await?;
        {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            remote.show_row(Some(index));
            remote.set_order((index + 1..remote.state.queue.len()).collect());
            remote.state.playing = true;
            remote.state.position_ms = 0;
            remote.anchored = Instant::now();
            let uri = remote.state.current_uri.clone();
            remote.expect(Some(uri), Some(true));
        }
        self.publish(host);
        Ok(())
    }

    /// Spotify plays its own queue before the rest of whatever it plays.
    /// Releases `self.operation` across the sequential HTTP loop so transport
    /// commands and returning to This computer are never blocked behind a batch.
    async fn queue_on_spotify_unlocked<H: Host>(
        &self,
        host: &H,
        operation: tokio::sync::MutexGuard<'_, ()>,
        tracks: &[Track],
    ) -> Result<(), String> {
        if tracks.is_empty() {
            return Ok(());
        }
        if tracks.len() > MAX_SPOTIFY_QUEUE_BATCH {
            return Err(format!(
                "At most {MAX_SPOTIFY_QUEUE_BATCH} tracks can be queued at once on a Spotify device playing its own queue"
            ));
        }
        for track in tracks {
            validate_remote_track(track)?;
        }
        let (device_id, paths) = {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            let device_id = remote.state.output_device_id.clone();
            let paths = tracks
                .iter()
                .map(|track| remote.device_path("queue", &[("uri", track.uri.clone())]))
                .collect::<Result<Vec<_>, _>>()?;
            (device_id, paths)
        };
        drop(operation);
        for path in paths {
            let same_foreign = self.remote.lock().as_ref().is_some_and(|remote| {
                remote.kind() == Kind::Foreign && remote.state.output_device_id == device_id
            });
            if !same_foreign {
                return Err(RELEASED.into());
            }
            host.spotify(Method::POST, path, None).await?;
        }
        let _operation = self.operation.lock().await;
        let same_foreign = self.remote.lock().as_ref().is_some_and(|remote| {
            remote.kind() == Kind::Foreign && remote.state.output_device_id == device_id
        });
        if !same_foreign {
            return Err(RELEASED.into());
        }
        let queue = self.spotify_queue(host).await?;
        if let Some(remote) = self.remote.lock().as_mut() {
            if remote.kind() != Kind::Foreign || remote.state.output_device_id != device_id {
                return Err(RELEASED.into());
            }
            let current = remote.state.current_index.and_then(|row| remote.state.queue.get(row)).cloned();
            let offset = usize::from(current.is_some());
            remote.state.queue = current.into_iter().chain(queue.iter().filter_map(|item| track_from_player(item).ok())).collect();
            remote.state.queue_revision = next_revision(remote.state.queue_revision);
            remote.show_row((offset == 1).then_some(0));
            remote.set_order((offset..remote.state.queue.len()).collect());
        }
        self.publish(host);
        Ok(())
    }

    async fn spotify_queue<H: Host>(&self, host: &H) -> Result<Vec<Value>, String> {
        match host.spotify(Method::GET, "me/player/queue".into(), None).await?.as_mut()
            .and_then(Value::as_object_mut).and_then(|answer| answer.remove("queue")) {
            Some(Value::Array(queue)) => Ok(queue),
            _ => Err("Spotify returned no playback queue".into()),
        }
    }

    async fn apply_repeat<H: Host>(&self, host: &H) -> Result<(), String> {
        let repeat = self.remote.lock().as_ref().filter(|remote| remote.repeat_dirty).map(Remote::spotify_repeat);
        if let Some(repeat) = repeat {
            self.command(host, Method::PUT, "repeat", &[("state", repeat.into())], None).await?;
            if let Some(remote) = self.remote.lock().as_mut() {
                remote.repeat_dirty = false;
                remote.expect(None, None);
            }
        }
        Ok(())
    }

    async fn apply_pause<H: Host>(&self, host: &H) -> Result<(), String> {
        if !self.remote.lock().as_ref().is_some_and(|remote| remote.pause_dirty) { return Ok(()); }
        self.command(host, Method::PUT, "pause", &[], None).await?;
        if let Some(remote) = self.remote.lock().as_mut() {
            remote.pause_dirty = false;
            remote.polling = false;
            remote.failures = 0;
            remote.state.error.clear();
        }
        self.publish_transport(host);
        Ok(())
    }

    async fn read_player<H: Host>(host: &H) -> Result<Option<PlayerState>, String> {
        host.spotify(Method::GET, "me/player?additional_types=track,episode".into(), None).await?
            .map(serde_json::from_value::<PlayerState>).transpose()
            .map_err(|_| "Spotify returned an invalid playback state".to_owned())
    }

    async fn read_selected_player<H: Host>(host: &H, device: &str) -> Result<Option<PlayerState>, String> {
        let player = Self::read_player(host).await?;
        if player.as_ref().is_some_and(|player| player.device.id.as_deref() != Some(device)) {
            return Err(MOVED_AWAY.into());
        }
        if player.as_ref().is_some_and(|player| player.device.is_restricted) {
            return Err("Spotify does not allow controlling this device".into());
        }
        Ok(player)
    }

    /// One reconciliation: reads the device and acts on what it reports.
    async fn sync<H: Host>(&self, host: &H) -> Result<(), String> {
        let Some(device) = self.remote.lock().as_ref().map(|remote| remote.state.output_device_id.clone()) else { return Ok(()); };
        self.apply_pause(host).await?;
        self.apply_repeat(host).await?;
        let intent = self.remote.lock().as_ref().and_then(|remote| remote.start_intent.as_ref()
            .map(|intent| (intent.current, intent.position_ms, intent.since)));
        if let Some((current, position_ms, since)) = intent {
            if since.elapsed() < START_DEADLINE { return self.start_from(host, current, position_ms, since).await; }
            self.expire_start(host);
        }
        {
            let mut guard = self.remote.lock();
            let Some(remote) = guard.as_mut() else { return Ok(()); };
            if remote.kind() == Kind::Prepared {
                // Nothing plays there for this queue until Play: nothing to watch.
                remote.polling = false;
                remote.failures = 0;
                remote.refresh = false;
                return Ok(());
            }
        }
        let player = Self::read_player(host).await?;
        let mut moved = false;
        if let Some(player) = &player {
            let other = player.device.id.as_deref() != Some(&device);
            let foreign = {
                let mut guard = self.remote.lock();
                let remote = guard.as_mut().ok_or(RELEASED)?;
                if other && remote.transfer_pending() {
                    if let Some(pending) = remote.pending.as_mut() { pending.retries += 1; }
                    return Ok(());
                }
                remote.kind() == Kind::Foreign
            };
            // Both a Spotify queue and a Spotifine window can move back to
            // Soloist while we are waiting for an earlier command to settle.
            if self.soloist_backend.load(Ordering::Relaxed) && (other || (foreign && host.soloist_is_active()))
                && host.soloist_device_id().await.is_some_and(|id| player.device.id.as_ref() == Some(&id))
            {
                self.sync_soloist_session(host);
                if !host.soloist_is_active() {
                    // A cloud reading alone cannot make an inactive daemon play.
                    let _ = self.soloist_send(host, SoloistCommand::GetState).await;
                    if let Some(remote) = self.remote.lock().as_mut() {
                        remote.refresh = false;
                        if let Some(pending) = remote.pending.as_mut() { pending.retries += 1; }
                    }
                    return Ok(());
                }
                self.take_connect_session(Some(player))?;
                self.refresh_soloist_session(host).await;
                return Ok(());
            }
            if !foreign {
                if other { return Err(MOVED_AWAY.into()); }
                if player.device.is_restricted { return Err("Spotify does not allow controlling this device".into()); }
            } else if let Some(new_id) = player.device.id.as_deref().filter(|id| other && !id.is_empty()) {
                let mut guard = self.remote.lock();
                let remote = guard.as_mut().ok_or(RELEASED)?;
                remote.state.output_device_id = new_id.to_owned();
                remote.state.output_device_name.clone_from(&player.device.name);
                remote.supports_volume = player.device.supports_volume;
                remote.state.volume = player.device.volume_percent.unwrap_or(remote.state.volume);
                remote.refresh = true;
                remote.pending = None;
                moved = true;
            }
        }
        let (kind, commanded, refresh) = {
            let mut guard = self.remote.lock();
            let Some(remote) = guard.as_mut() else { return Ok(()); };
            let repeat = (remote.kind() == Kind::Owned).then(|| remote.spotify_repeat());
            if let Some(pending) = remote.pending.as_mut() {
                // Spotify still catching up with the router's own command.
                if pending.since.elapsed() < GRACE && !pending.met_by(player.as_ref(), repeat) {
                    pending.retries += 1;
                    return Ok(());
                }
            }
            let commanded = remote.pending.take().is_some();
            (remote.kind(), commanded, std::mem::take(&mut remote.refresh))
        };
        let result = match kind {
            Kind::Owned => self.observe_owned(host, player, !commanded).await,
            Kind::Foreign => self.observe_foreign(host, player, refresh || moved).await,
            Kind::Prepared => Ok(()),
        };
        if result.is_ok() {
            if let Some(remote) = self.remote.lock().as_mut() { remote.failures = 0; }
            if moved { self.publish(host); }
        }
        result
    }

    /// A start Spotify never accepted is dropped once it is old: the selection
    /// stays staged and waits for Play instead of starting long after it was
    /// made, and the device's obsolete entries are only shown from now on.
    fn expire_start<H: Host>(&self, host: &H) {
        if let Some(remote) = self.remote.lock().as_mut() {
            remote.start_intent = None;
            if let Mode::Owned(window) = &mut remote.mode {
                window.stale = true;
                window.expired = true;
            } else {
                // The phone's own session was never replaced.
                remote.mode = Mode::Prepared;
            }
        }
        self.publish_changed(host);
    }

    async fn observe_owned<H: Host>(&self, host: &H, player: Option<PlayerState>, infer_transition: bool) -> Result<(), String> {
        enum Seen {
            /// Spotify plays this engine row of the window.
            Row(usize),
            /// Spotify left the order it was handed (a removed row, or
            /// autoplay past the last entry): the order goes on after this row.
            Resume(Option<usize>),
            Elsewhere,
            /// An old occurrence must not replace a newly staged selection:
            /// one the device is paused on, or any after a start expired.
            Staged,
            /// The phone resumed an obsolete removed row: play the staged row,
            /// not the row after it.
            Start(usize),
        }
        let Some(player) = player else {
            // The device dropped its session: show it stopped. Play starts the
            // window again; until then only a visible window keeps reading.
            if let Some(remote) = self.remote.lock().as_mut() {
                remote.rebase();
                remote.state.playing = false;
                remote.state.error.clear();
            }
            self.publish_changed(host);
            return Ok(());
        };
        let seen = {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            let past_end = remote.state.playing && remote.state.duration_ms > 0
                && remote.position().saturating_add(END_SLACK_MS) >= remote.state.duration_ms;
            let plan_kept = !player.shuffle_state && player.repeat_state == remote.spotify_repeat();
            // Compare actual reports, not an extrapolated playhead: near-end
            // progress and sparse/missing polls cannot identify another copy.
            let reset = infer_transition && remote.state.repeat != "track" && player.is_playing
                && player.progress_ms.is_some_and(|progress| remote.state.position_ms > progress.saturating_add(3000));
            let Mode::Owned(window) = &mut remote.mode else { return Ok(()); };
            let uri = item_uri(&player);
            // Spotify exposes a URI, not an occurrence ID. A progress reset
            // disambiguates consecutive copies; command confirmations must
            // not count an already-applied skip twice.
            let next_copy = reset && window.uris.get(window.at + 1).is_some_and(|next| next == uri)
                && window.uris.get(window.at).is_some_and(|current| current == uri);
            let found = if next_copy { Some(window.at + 1) } else {
                window.uris[window.at..].iter().position(|held| held == uri).map(|j| window.at + j)
                    .or_else(|| window.uris[..window.at].iter().rposition(|held| held == uri))
            };
            match found {
                // Spotify's own shuffle or repeat reorders what it holds: that is
                // the phone taking over, not the window playing.
                Some(_) if !plan_kept => Seen::Elsewhere,
                Some(j) if (window.expired && window.rows[j].is_none()) || (!player.is_playing && window.stale
                    && (window.rows[j].is_none() || window.rows[j] != remote.state.current_index)) => {
                    remote.state.volume = player.device.volume_percent.unwrap_or(remote.state.volume);
                    remote.supports_volume = player.device.supports_volume;
                    Seen::Staged
                }
                Some(j) => {
                    if j > window.at {
                        remote.consumed.extend(window.rows[window.at + 1..=j].iter().flatten());
                    } else {
                        for row in window.rows[j + 1..=window.at].iter().flatten() { remote.consumed.remove(row); }
                    }
                    window.at = j;
                    let row = window.rows[j];
                    let before = window.rows[..j].iter().rev().flatten().next().copied();
                    remote.adopt_transport(&player);
                    match row {
                        Some(row) => {
                            remote.show_row(Some(row));
                            if let Some(duration) = player.item.as_ref().and_then(|item| item["duration_ms"].as_u64()).filter(|duration| *duration > 0) {
                                remote.state.duration_ms = duration.min(u64::from(u32::MAX)) as u32;
                            }
                            Seen::Row(row)
                        }
                        None if player.is_playing => match remote.state.current_index {
                            Some(current) => Seen::Start(current),
                            None => Seen::Resume(before),
                        },
                        None => Seen::Staged,
                    }
                }
                // Past the last entry Spotify's autoplay takes over: the order
                // either goes on (the window was not extended in time) or ends.
                None if past_end && window.at + 1 == window.uris.len() => Seen::Resume(window.rows[window.at]),
                None => Seen::Elsewhere,
            }
        };
        match seen {
            Seen::Staged => { self.publish_changed(host); Ok(()) }
            Seen::Start(current) => self.start(host, current, 0).await,
            Seen::Row(row) => {
                if self.remote.lock().as_ref().is_some_and(|remote| remote.anchor != Some(row)) {
                    self.reanchor(host, row, player.progress_ms.unwrap_or(0)).await?;
                }
                let order = self.order(host, Some(row), row).await?;
                self.settle(host, row, order).await
            }
            Seen::Resume(after) => {
                let order = match after {
                    Some(row) => self.order(host, Some(row), row).await?,
                    None => self.order(host, None, 0).await?,
                };
                match order.first() { Some(&next) => self.start(host, next, 0).await, None => self.finish(host).await }
            }
            Seen::Elsewhere => {
                // The phone started something else: show it, leave the engine alone.
                // Do not surrender ownership or lose rows on a failed read.
                let queue = self.spotify_queue(host).await?;
                if let Some(remote) = self.remote.lock().as_mut() {
                    remote.mode = Mode::Foreign;
                    remote.adopt_transport(&player);
                    remote.state.shuffle = player.shuffle_state;
                    remote.state.repeat.clone_from(&player.repeat_state);
                    remote.show_foreign(Some(&player), &queue);
                }
                self.publish(host);
                Ok(())
            }
        }
    }

    /// `refresh` when the window was just looked at again.
    async fn observe_foreign<H: Host>(&self, host: &H, player: Option<PlayerState>, refresh: bool) -> Result<(), String> {
        // Spotify's own queue is read only when the item changes or the window
        // is looked at again. A failed read keeps the rows shown rather than
        // silently deleting queued entries.
        let item = player.as_ref().filter(|player| player.item.is_some()).map(item_uri);
        let read = item.is_some_and(|uri| refresh || self.remote.lock().as_ref().is_some_and(|remote| remote.state.current_uri != uri));
        let queue = if read {
            match self.spotify_queue(host).await {
                Ok(queue) => Some(queue),
                Err(error) => {
                    if let Some(remote) = self.remote.lock().as_mut() { remote.refresh |= refresh; }
                    return Err(error);
                }
            }
        } else { None };
        if let Some(remote) = self.remote.lock().as_mut() {
            match &player {
                Some(player) => {
                    remote.adopt_transport(player);
                    remote.state.shuffle = player.shuffle_state;
                    remote.state.repeat.clone_from(&player.repeat_state);
                }
                None => {
                    remote.rebase();
                    remote.state.playing = false;
                    remote.state.error.clear();
                }
            }
            match (&queue, item) {
                (Some(queue), _) => remote.show_foreign(player.as_ref(), queue),
                (None, None) => remote.show_foreign(player.as_ref(), &[]),
                // The same item: the rows shown stand.
                (None, Some(_)) => {}
            }
        }
        self.publish_changed(host);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Local Spotify Soloist playback
    // -----------------------------------------------------------------------

    async fn run_soloist<H: Host>(&self, host: &H, action: Action) -> Result<(), String> {
        self.ensure_soloist(host);
        // A user command can beat the queued device_changed event to the lock.
        if !host.soloist_is_active() && self.soloist.lock().as_ref().is_some_and(|s| s.is_active) {
            self.release_soloist(host);
        }
        if self.soloist.lock().as_ref().is_some_and(|s| s.is_external_mode() && !s.is_active)
            && !matches!(action, Action::Play | Action::Toggle | Action::Queue(..) | Action::PlayDj
                | Action::ResumePlaylistQueue(..) | Action::PlayOnlyTrack(..) | Action::Pause | Action::Volume(_))
        {
            return Err(MOVED_AWAY.into());
        }
        match action {
            Action::Speed(_) | Action::Preview(..) | Action::RestorePreview(_) => {
                Err(SOLOIST_BUILTIN_ONLY.into())
            }
            Action::Play => self.soloist_play(host).await,
            Action::Pause => self.soloist_pause(host).await,
            Action::Toggle => {
                let playing = self.soloist.lock().as_ref().is_some_and(|s| s.state.playing);
                if playing { self.soloist_pause(host).await } else { self.soloist_play(host).await }
            }
            Action::Next => self.soloist_next(host).await,
            Action::Previous => self.soloist_previous(host).await,
            Action::Seek(position_ms) => self.soloist_seek(host, position_ms).await,
            Action::Volume(percent) => self.soloist_volume(host, percent).await,
            Action::Shuffle(enabled) => {
                let mode = self.soloist.lock().as_ref().map(|s| s.mode.clone());
                match mode {
                    Some(SoloistMode::Dj { .. }) => Err(DJ_QUEUE_MANAGED.into()),
                    Some(SoloistMode::Foreign { .. }) => self.soloist_foreign_shuffle(host, enabled).await,
                    _ => self.soloist_edit(host, EngineOp::Shuffle(enabled), Remap::Keep).await,
                }
            }
            Action::Repeat(mode) => {
                if !matches!(mode.as_str(), "off" | "context" | "track") {
                    return Err("invalid repeat mode".into());
                }
                let current_mode = self.soloist.lock().as_ref().map(|s| s.mode.clone());
                match current_mode {
                    Some(SoloistMode::Dj { .. }) => Err(DJ_QUEUE_MANAGED.into()),
                    Some(SoloistMode::Foreign { .. }) => self.soloist_foreign_repeat(host, &mode).await,
                    _ => self.soloist_edit(host, EngineOp::Repeat(&mode), Remap::Keep).await,
                }
            }
            Action::Queue(queue, index, context, automatic, paused) => {
                if !queue.is_empty() && !automatic {
                    let target = queue.get(index).ok_or("queue index is out of range")?;
                    validate_soloist_track(target)?;
                }
                let start_playing = !paused && !queue.is_empty();
                if start_playing {
                    host.soloist_logged_in()?;
                }
                self.save_soloist_cursor(host).await?;
                let view = host
                    .engine(Some(EngineOp::Restore {
                        queue: &queue,
                        index,
                        position_ms: 0,
                        context: &context,
                        automatic,
                    }))
                    .await?;
                self.soloist_install_view(host, view, start_playing).await
            }
            Action::Index(index) => {
                let mode = self.soloist.lock().as_ref().map(|s| s.mode.clone());
                match mode {
                    Some(SoloistMode::Dj { .. }) => {
                        return match index {
                            0 => self.soloist_seek(host, 0).await,
                            1 => self.soloist_next(host).await,
                            _ => Err(DJ_QUEUE_MANAGED.into()),
                        };
                    }
                    Some(SoloistMode::Foreign { .. }) => {
                        return match index {
                            0 => self.soloist_seek(host, 0).await,
                            1 => self.soloist_next(host).await,
                            _ => Err(FOREIGN_QUEUE.into()),
                        };
                    }
                    _ => {}
                }
                let prev = self.soloist.lock().as_ref().and_then(|s| s.state.current_index);
                self.soloist_start_row(host, index, 0, true).await?;
                if let Some(prev) = prev.filter(|&row| row != index) {
                    if let Some(soloist) = self.soloist.lock().as_mut() {
                        soloist.push_history(prev);
                    }
                }
                Ok(())
            }
            Action::Add(track, context) => {
                if self.soloist.lock().as_ref().is_some_and(SoloistLocal::is_external_mode) {
                    validate_remote_track(&track)?;
                    host.soloist_logged_in()?;
                    self.soloist_send(host, SoloistCommand::AddToQueue(track.uri.clone())).await?;
                    let _ = self.soloist_send(host, SoloistCommand::GetQueue(Some(20))).await;
                    return Ok(());
                }
                self.soloist_edit(host, EngineOp::Add(&track, &context), Remap::Keep).await
            }
            Action::AddBatch(tracks, _) if tracks.is_empty() => Ok(()),
            Action::AddBatch(tracks, context) => {
                if self.soloist.lock().as_ref().is_some_and(SoloistLocal::is_external_mode) {
                    for track in &tracks {
                        validate_remote_track(track)?;
                    }
                    host.soloist_logged_in()?;
                    for track in &tracks {
                        self.soloist_send(host, SoloistCommand::AddToQueue(track.uri.clone())).await?;
                    }
                    let _ = self.soloist_send(host, SoloistCommand::GetQueue(Some(20))).await;
                    return Ok(());
                }
                self.soloist_edit(host, EngineOp::AddBatch(&tracks, &context), Remap::Keep).await
            }
            Action::PlayNext(track, context) => {
                match self.soloist.lock().as_ref().map(|s| &s.mode) {
                    Some(SoloistMode::Dj { .. }) => return Err(DJ_QUEUE_MANAGED.into()),
                    Some(SoloistMode::Foreign { .. }) => return Err(FOREIGN_QUEUE.into()),
                    _ => {}
                }
                validate_soloist_track(&track)?;
                let (after_index, insert_at) = {
                    let guard = self.soloist.lock();
                    let soloist = guard.as_ref().ok_or(RELEASED)?;
                    let after = soloist.state.current_index;
                    let at = after.map_or(0, |row| row.saturating_add(1).min(soloist.state.queue.len()));
                    (after, at)
                };
                self.soloist_edit(host, EngineOp::PlayNext(&track, &context, after_index, insert_at), Remap::Insert(insert_at)).await
            }
            Action::Remove(index) => {
                match self.soloist.lock().as_ref().map(|s| &s.mode) {
                    Some(SoloistMode::Dj { .. }) => return Err(DJ_QUEUE_MANAGED.into()),
                    Some(SoloistMode::Foreign { .. }) => return Err(FOREIGN_QUEUE.into()),
                    _ => {}
                }
                self.soloist_edit(host, EngineOp::Remove(index), Remap::Remove(index)).await
            }
            Action::Move(from, to) => {
                match self.soloist.lock().as_ref().map(|s| &s.mode) {
                    Some(SoloistMode::Dj { .. }) => return Err(DJ_QUEUE_MANAGED.into()),
                    Some(SoloistMode::Foreign { .. }) => return Err(FOREIGN_QUEUE.into()),
                    _ => {}
                }
                self.soloist_edit(host, EngineOp::Move(from, to), Remap::Move(from, to)).await
            }
            Action::PlayOnlyTrack(track, context) => {
                validate_soloist_track(&track)?;
                host.soloist_logged_in()?;
                self.save_soloist_cursor(host).await?;
                let view = host.engine(Some(EngineOp::PlayOnlyTrack(&track, &context))).await?;
                self.soloist_install_view(host, view, true).await
            }
            Action::ResumePlaylistQueue(playlist_id, members) => {
                host.soloist_logged_in()?;
                self.save_soloist_cursor(host).await?;
                let view = host
                    .engine(Some(EngineOp::ResumePlaylistQueue(&playlist_id, members.as_deref())))
                    .await?;
                self.soloist_install_view(host, view, true).await
            }
            Action::PlayDj => self.soloist_play_dj(host).await,
        }
    }

    async fn play_soloist_playlist_row<H: Host>(
        &self,
        host: &H,
        selection: PlaylistRows<Vec<Track>>,
        index: usize,
        context: &str,
        start: PlaylistRowStart,
    ) -> Result<Option<PlayedPlaylistRow>, String> {
        self.ensure_soloist(host);
        let result: Result<Option<PlayedPlaylistRow>, String> = async {
            if let PlaylistRows::Rows(rows) = &selection {
                if !start.automatic {
                    validate_soloist_track(rows.get(index).ok_or("queue index is out of range")?)?;
                }
            }
            host.soloist_logged_in()?;
            let reused = matches!(&selection, PlaylistRows::Reuse(_));
            if !reused {
                self.save_soloist_cursor(host).await?;
            }
            let Some(played) = host
                .playlist_row(selection, index, context, "soloist", start)
                .await?
            else {
                return Ok(None);
            };
            let view = host.engine(None).await?;
            if !view.state.as_ref().is_some_and(|s| s.queue_revision == played.queue_revision) {
                if reused {
                    return Ok(None);
                }
                return Err("The engine queue changed before Soloist could start".into());
            }
            self.soloist_install_view(host, view, true).await?;
            Ok(Some(played))
        }
        .await;
        if !matches!(result, Ok(None)) {
            if let Err(error) = &result {
                self.report_error(host, error);
            } else {
                self.changed.notify_one();
            }
        }
        result
    }

    async fn save_soloist_cursor<H: Host>(&self, host: &H) -> Result<(), String> {
        let cursor = self.soloist.lock().as_ref().and_then(|soloist| {
            if soloist.is_external_mode() {
                return None;
            }
            let index = soloist.state.current_index?;
            soloist.state.queue.get(index).filter(|track| soloist_playable(track))?;
            Some((index, soloist.position()))
        });
        if let Some((index, position_ms)) = cursor {
            host.save_soloist_cursor(index, position_ms).await?;
        }
        Ok(())
    }

    async fn soloist_install_view<H: Host>(
        &self,
        host: &H,
        view: EngineView,
        start_playing: bool,
    ) -> Result<(), String> {
        let (target_row, position_ms, was_active, history) = {
            let mut guard = self.soloist.lock();
            let soloist = guard.as_mut().ok_or(RELEASED)?;
            let was_external = soloist.is_external_mode();
            let was_active = soloist.loaded_row.is_some() || was_external || soloist.state.playing;
            let history = soloist.finalize_history(false);
            soloist.file = None;
            soloist.loaded_row = None;
            soloist.prequeued = None;
            soloist.mode = SoloistMode::Local;
            if was_external {
                soloist.synced_session = false;
                soloist.synced_repeat = None;
            }
            soloist.context_upcoming.clear();
            soloist.history.clear();
            if let Some(plan) = view.state.as_ref().and_then(|state| state.queue_navigation.as_ref()) {
                soloist.history.extend(plan.previous_rows());
            }
            soloist.start = None;
            soloist.boundary_at = None;
            soloist.tick_backoff_until = None;
            soloist.adopt_view(view, Remap::Keep);
            (soloist.state.current_index, soloist.state.position_ms, was_active, history)
        };
        if let Some(event) = history {
            host.history(event);
        }
        let Some(row) = target_row else {
            if was_active {
                let _ = self.soloist_send(host, SoloistCommand::Pause).await;
            }
            if let Some(soloist) = self.soloist.lock().as_mut() {
                soloist.state.playing = false;
                soloist.state.buffering = false;
            }
            self.publish_soloist(host);
            return Ok(());
        };
        if start_playing {
            self.soloist_start_row(host, row, position_ms, false).await
        } else {
            if was_active {
                let _ = self.soloist_send(host, SoloistCommand::Pause).await;
            }
            if let Some(soloist) = self.soloist.lock().as_mut() {
                soloist.state.playing = false;
                soloist.state.buffering = false;
            }
            self.publish_soloist(host);
            Ok(())
        }
    }

    async fn soloist_play_dj<H: Host>(&self, host: &H) -> Result<(), String> {
        self.activate_soloist(host).await?;
        self.save_soloist_cursor(host).await?;
        let (volume, sync_session, history) = {
            let mut guard = self.soloist.lock();
            let soloist = guard.as_mut().ok_or(RELEASED)?;
            let history = soloist.finalize_history(false);
            soloist.file = None;
            soloist.loaded_row = None;
            soloist.prequeued = None;
            soloist.history.clear();
            soloist.boundary_at = None;
            soloist.tick_backoff_until = None;
            soloist.start = None;
            soloist.mode = SoloistMode::Dj { context_uri: AI_DJ_CONTEXT_URI.to_owned() };
            soloist.state.queue_navigation = None;
            soloist.context_upcoming.clear();
            soloist.dj_commentary_skips = 0;
            soloist.dj_last_commentary_skip = None;
            soloist.dj_reply = None;
            soloist.rebuild_external_queue(Some(dj_placeholder_track()));
            soloist.state.playing = true;
            soloist.state.buffering = true;
            soloist.state.position_ms = 0;
            soloist.anchored = Instant::now();
            soloist.state.error.clear();
            (soloist.state.volume, !soloist.synced_session, history)
        };
        if let Some(event) = history {
            host.history(event);
        }
        let send_res: Result<(), String> = async {
            if sync_session {
                self.soloist_send(host, SoloistCommand::SetVolume(volume)).await?;
            }
            self.soloist_send(host, SoloistCommand::PlayUri(AI_DJ_CONTEXT_URI.to_owned())).await?;
            Ok(())
        }
        .await;
        if let Err(error) = send_res {
            let history = if let Some(soloist) = self.soloist.lock().as_mut() {
                let (_, history) = soloist.reset_session();
                soloist.state.error = error.clone();
                history
            } else {
                None
            };
            if let Some(event) = history {
                host.history(event);
            }
            self.publish_soloist(host);
            return Err(error);
        }
        if let Some(soloist) = self.soloist.lock().as_mut() {
            soloist.synced_session = true;
            soloist.start = Some(SoloistStart {
                deadline: Instant::now() + SOLOIST_START_TIMEOUT,
                awaiting_item: true,
                playing_seen: false,
                seek_ms: None,
            });
        }
        self.publish_soloist(host);
        let _ = self.soloist_send(host, SoloistCommand::GetQueue(Some(20))).await;
        Ok(())
    }

    async fn soloist_start_row<H: Host>(
        &self,
        host: &H,
        row: usize,
        position_ms: u32,
        select: bool,
    ) -> Result<(), String> {
        let (uri, imported, consume_head, awaiting_item, repeat, volume, sync_session, sync_repeat, starting) = {
            let guard = self.soloist.lock();
            let soloist = guard.as_ref().ok_or(RELEASED)?;
            let track = soloist.state.queue.get(row).ok_or("queue index is out of range")?;
            validate_soloist_track(track)?;
            let repeat = soloist.soloist_repeat();
            // A direct play leaves the prepared entry in Spotify's queue. Consume
            // it when the user advances to that row before the natural handoff.
            let consume_head = soloist.prequeued.as_ref().is_some_and(|(prepared, uri)| {
                *prepared == Some(row) && *uri == track.uri
            }) && position_ms == 0 && soloist.state.playing && !soloist.state.buffering
                && soloist.loaded_row.is_some() && soloist.start.is_none()
                && soloist.boundary_at.is_none() && soloist.position() < soloist.state.duration_ms
                && soloist.state.repeat != "track" && soloist.next_row() == Some(row);
            (
                track.uri.clone(), is_import(track), consume_head,
                soloist.last_loaded_uri.as_deref() != Some(track.uri.as_str()),
                repeat,
                soloist.state.volume,
                !soloist.synced_session || soloist.is_external_mode(),
                soloist.synced_repeat != Some(repeat) || soloist.is_external_mode(),
                !soloist.state.playing || select || soloist.loaded_row.is_none(),
            )
        };
        host.soloist_logged_in()?;
        let op = if select { EngineOp::SelectPausedRow(row) }
            else { EngineOp::Cursor { index: row, position_ms, preserve_playlist: true } };
        let view = host.engine(Some(op)).await?;
        let history = {
            let mut guard = self.soloist.lock();
            let soloist = guard.as_mut().ok_or(RELEASED)?;
            let history = soloist.finalize_history(false);
            soloist.file = None;
            soloist.loaded_row = None;
            soloist.start = None;
            soloist.prequeued = None;
            soloist.mode = SoloistMode::Local;
            soloist.context_upcoming.clear();
            soloist.tick_backoff_until = None;
            soloist.boundary_at = None;
            soloist.adopt_view(view, Remap::Keep);
            soloist.show_row(Some(row));
            soloist.state.position_ms = position_ms;
            soloist.anchored = Instant::now();
            soloist.state.error.clear();
            history
        };
        if let Some(event) = history {
            host.history(event);
        }
        // A skip during uninterrupted playback can emit only track_changed.
        // A buffering event will clear this until Soloist resumes.
        let send_res: Result<Option<FilePlayback>, String> = async {
            if starting {
                self.activate_soloist(host).await?;
            } else if !host.soloist_is_active() {
                // An automatic transition must never reclaim a phone's session.
                return Err(MOVED_AWAY.into());
            }
            if imported {
                self.soloist_send(host, SoloistCommand::Pause).await?;
                let file = host.open_import(uri, position_ms, volume, self.changed.clone()).await?;
                if !host.soloist_is_active() { return Err(MOVED_AWAY.into()); }
                return Ok(Some(file));
            }
            if sync_session {
                self.soloist_send(host, SoloistCommand::SetShuffle(false)).await?;
                self.soloist_send(host, SoloistCommand::SetVolume(volume)).await?;
            }
            if sync_session || sync_repeat {
                self.soloist_send(host, SoloistCommand::SetRepeat(repeat.to_owned())).await?;
            }
            self.soloist_send(host, if consume_head { SoloistCommand::SkipNext } else { SoloistCommand::PlayUri(uri) }).await?;
            Ok(None)
        }
        .await;
        if let Err(error) = send_res {
            if let Some(soloist) = self.soloist.lock().as_mut() {
                soloist.state.playing = false;
                soloist.state.buffering = false;
                soloist.state.error = error.clone();
            }
            self.publish_soloist(host);
            return Err(error);
        }
        let history = {
            let mut guard = self.soloist.lock();
            let soloist = guard.as_mut().ok_or(RELEASED)?;
            if let Some(file) = send_res? {
                soloist.synced_session = false;
                soloist.synced_repeat = None;
                soloist.last_loaded_uri = None;
                file.play();
                soloist.file = Some(file);
            } else {
                soloist.synced_session = true;
                soloist.synced_repeat = Some(repeat);
                soloist.start = Some(SoloistStart {
                    deadline: Instant::now() + SOLOIST_START_TIMEOUT,
                    awaiting_item,
                    playing_seen: consume_head,
                    seek_ms: (position_ms > 0).then_some(position_ms),
                });
            }
            soloist.loaded_row = Some(row);
            soloist.state.playing = true;
            soloist.state.buffering = !imported;
            soloist.state.position_ms = position_ms;
            soloist.anchored = Instant::now();
            soloist.sync_history()
        };
        if let Some(event) = history { host.history(event); }
        self.publish_soloist(host);
        Ok(())
    }

    async fn soloist_play<H: Host>(&self, host: &H) -> Result<(), String> {
        let (current, position_ms, can_resume, playing, external_mode, dj_mode, imported) = {
            let guard = self.soloist.lock();
            let soloist = guard.as_ref().ok_or(RELEASED)?;
            let current = soloist.state.current_index;
            let pos = soloist.position();
            let at_end = soloist.state.duration_ms > 0 && pos >= soloist.state.duration_ms;
            let external_mode = soloist.is_external_mode();
            let dj_mode = soloist.is_dj_mode();
            let can_resume = external_mode || (soloist.is_active && host.soloist_is_active()
                && !soloist.file.as_ref().is_some_and(FilePlayback::ended)
                && current.is_some() && soloist.loaded_row == current && !at_end);
            let position = if at_end { 0 } else { pos };
            (current, position, can_resume, soloist.state.playing, external_mode, dj_mode, soloist.file.is_some())
        };
        if playing {
            return Ok(());
        }
        let confirmed = can_resume && host.soloist_confirm_active(self.soloist_session.load(Ordering::Relaxed)).await?;
        if can_resume && !confirmed {
            // A missed transfer invalidates the paused local occurrence.
            if let Some(local) = self.soloist.lock().as_mut() {
                local.is_active = false;
                local.last_loaded_uri = None;
            }
        }
        // A Spotify-managed queue has no matching engine row. Reclaim it
        // before resuming, while a local queue can reload its selected URI.
        if confirmed || external_mode {
            self.activate_soloist(host).await?;
            if !imported { self.soloist_send(host, SoloistCommand::Play).await?; }
            let history = if let Some(soloist) = self.soloist.lock().as_mut() {
                soloist.rebase();
                if let Some(file) = &soloist.file { file.play(); }
                soloist.state.playing = true;
                soloist.state.buffering = false;
                soloist.state.error.clear();
                soloist.sync_history()
            } else {
                None
            };
            if let Some(event) = history {
                host.history(event);
            }
            self.publish_soloist_transport(host);
            if external_mode && !(dj_mode && self.maybe_skip_dj_commentary(host).await) {
                let _ = self.soloist_send(host, SoloistCommand::GetState).await;
            }
            return Ok(());
        }
        let row = current.ok_or("No track is selected")?;
        self.soloist_start_row(host, row, position_ms, false).await
    }

    async fn soloist_pause<H: Host>(&self, host: &H) -> Result<(), String> {
        let (needs_pause, cursor, history) = {
            let mut guard = self.soloist.lock();
            let soloist = guard.as_mut().ok_or(RELEASED)?;
            soloist.rebase();
            let pos = soloist.state.position_ms;
            let external_mode = soloist.is_external_mode();
            if let Some(file) = &soloist.file { file.pause(); }
            let needs_pause = soloist.file.is_none()
                && (soloist.loaded_row.is_some() || (external_mode && soloist.is_active) || soloist.state.playing);
            soloist.state.playing = false;
            soloist.state.buffering = false;
            soloist.boundary_at = None;
            if soloist.start.take().is_some() {
                soloist.loaded_row = None;
                soloist.last_loaded_uri = None;
            }
            let history = soloist.sync_history();
            let cursor = if external_mode {
                None
            } else {
                soloist.state.current_index.map(|index| (index, pos))
            };
            (needs_pause, cursor, history)
        };
        if let Some(event) = history {
            host.history(event);
        }
        if needs_pause {
            let _ = self.soloist_send(host, SoloistCommand::Pause).await;
        }
        if let Some((index, position_ms)) = cursor {
            let _ = host.engine(Some(EngineOp::Cursor { index, position_ms, preserve_playlist: true })).await;
        }
        self.publish_soloist_transport(host);
        Ok(())
    }

    async fn soloist_seek<H: Host>(&self, host: &H, position_ms: u32) -> Result<(), String> {
        let seek = self.soloist.lock().as_ref().and_then(|s| {
            s.file.as_ref().map(|file| file.seek(position_ms.min(s.state.duration_ms)))
        });
        if let Some(seek) = seek { seek.await?; }
        let (index, clamped, send) = {
            let mut guard = self.soloist.lock();
            let soloist = guard.as_mut().ok_or(RELEASED)?;
            let clamped = if soloist.state.duration_ms > 0 {
                position_ms.min(soloist.state.duration_ms)
            } else {
                position_ms
            };
            soloist.state.position_ms = clamped;
            soloist.anchored = Instant::now();
            if let Some(start) = soloist.start.as_mut() {
                start.seek_ms = Some(clamped);
            }
            soloist.boundary_at = None;
            let save_index = if soloist.is_external_mode() { None } else { soloist.state.current_index };
            let can_seek = soloist.file.is_none() && (soloist.loaded_row.is_some() || soloist.is_external_mode()) && soloist.start.is_none();
            (save_index, clamped, can_seek)
        };
        if send {
            self.soloist_send(host, SoloistCommand::Seek(clamped)).await?;
        }
        if let Some(index) = index {
            host.save_soloist_cursor(index, clamped).await?;
        }
        self.publish_soloist_transport(host);
        Ok(())
    }

    async fn soloist_foreign_shuffle<H: Host>(&self, host: &H, enabled: bool) -> Result<(), String> {
        host.soloist_logged_in()?;
        self.soloist_send(host, SoloistCommand::SetShuffle(enabled)).await?;
        if let Some(soloist) = self.soloist.lock().as_mut() {
            soloist.state.shuffle = enabled;
            soloist.state.error.clear();
        }
        self.publish_soloist_transport(host);
        let _ = self.soloist_send(host, SoloistCommand::GetQueue(Some(20))).await;
        Ok(())
    }

    async fn soloist_foreign_repeat<H: Host>(&self, host: &H, mode: &str) -> Result<(), String> {
        host.soloist_logged_in()?;
        self.soloist_send(host, SoloistCommand::SetRepeat(mode.to_owned())).await?;
        if let Some(soloist) = self.soloist.lock().as_mut() {
            soloist.state.repeat = mode.to_owned();
            soloist.state.error.clear();
        }
        self.publish_soloist_transport(host);
        let _ = self.soloist_send(host, SoloistCommand::GetQueue(Some(20))).await;
        Ok(())
    }

    async fn soloist_volume<H: Host>(&self, host: &H, percent: u8) -> Result<(), String> {
        if percent > 100 {
            return Err("volume percent must be between 0 and 100".into());
        }
        if let Some(soloist) = self.soloist.lock().as_mut() {
            soloist.state.volume = percent;
            if let Some(file) = &soloist.file { file.volume(percent); }
        }
        host.soloist_set_initial_volume(percent);
        let _ = host.set_engine_volume(percent).await;
        if host.soloist_logged_in().is_ok() {
            self.soloist_send(host, SoloistCommand::SetVolume(percent)).await?;
        }
        self.publish_soloist_transport(host);
        Ok(())
    }

    async fn skip_soloist_external<H: Host>(&self, host: &H, command: SoloistCommand) -> Result<(), String> {
        host.soloist_logged_in()?;
        let position = {
            let mut guard = self.soloist.lock();
            let local = guard.as_mut().ok_or(RELEASED)?;
            local.cancel_dj_reply_for_manual_skip();
            local.position()
        };
        if command == SoloistCommand::SkipPrev && position >= 3000 {
            return self.soloist_seek(host, 0).await;
        }
        self.soloist_send(host, command).await?;
        let history = {
            let mut guard = self.soloist.lock();
            let local = guard.as_mut().ok_or(RELEASED)?;
            local.state.position_ms = 0;
            local.anchored = Instant::now();
            local.state.error.clear();
            local.finalize_history(false)
        };
        if let Some(event) = history { host.history(event); }
        // A seamless skip might only send track_changed. Keep the confirmed
        // transport until Soloist reports it, instead of latching buffering.
        self.publish_soloist_transport(host);
        let _ = self.soloist_send(host, SoloistCommand::GetState).await;
        Ok(())
    }

    async fn soloist_next<H: Host>(&self, host: &H) -> Result<(), String> {
        if self.soloist.lock().as_ref().is_some_and(SoloistLocal::is_external_mode) {
            return self.skip_soloist_external(host, SoloistCommand::SkipNext).await;
        }
        let (current, mut next_row, refill) = {
            let guard = self.soloist.lock();
            let soloist = guard.as_ref().ok_or(RELEASED)?;
            (soloist.state.current_index, soloist.next_row(),
                soloist.state.shuffle && soloist.state.repeat == "context" && !soloist.repeat_current_on_eof)
        };
        // Eligibility can change after the engine last refreshed its repeat-all lap.
        if let Some(index) = current.filter(|_| next_row.is_none() && refill) {
            let position_ms = self.soloist.lock().as_ref().ok_or(RELEASED)?.position();
            let view = host.engine(Some(EngineOp::Cursor { index, position_ms, preserve_playlist: true })).await?;
            let mut guard = self.soloist.lock();
            let soloist = guard.as_mut().ok_or(RELEASED)?;
            soloist.adopt_view(view, Remap::Keep);
            next_row = soloist.next_row();
        }
        let Some(next_row) = next_row else {
            return self.soloist_finish(host, false, true).await;
        };
        self.soloist_start_row(host, next_row, 0, false).await?;
        if let Some(prev) = current {
            if let Some(soloist) = self.soloist.lock().as_mut() {
                soloist.push_history(prev);
            }
        }
        Ok(())
    }

    async fn soloist_natural_end<H: Host>(&self, host: &H) -> Result<(), String> {
        if !host.soloist_is_active() {
            self.release_soloist(host);
            return Ok(());
        }
        let (replay, history) = self.soloist.lock().as_mut().map_or((None, None), |soloist| {
            let history = soloist.finalize_history(true);
            let replay = soloist.state.current_index.filter(|_| {
                soloist.state.repeat == "track" || soloist.repeat_current_on_eof
            });
            (replay, history)
        });
        if let Some(event) = history {
            host.history(event);
        }
        if let Some(row) = replay {
            self.soloist_start_row(host, row, 0, false).await
        } else {
            self.soloist_next(host).await
        }
    }

    async fn soloist_previous<H: Host>(&self, host: &H) -> Result<(), String> {
        if self.soloist.lock().as_ref().is_some_and(SoloistLocal::is_external_mode) {
            return self.skip_soloist_external(host, SoloistCommand::SkipPrev).await;
        }
        let (position_ms, target, popped_from_history) = {
            let mut guard = self.soloist.lock();
            let soloist = guard.as_mut().ok_or(RELEASED)?;
            let pos = soloist.position();
            if pos >= 3000 {
                (pos, None, None)
            } else {
                let mut prev = None;
                while let Some(row) = soloist.history.pop() {
                    if soloist.state.queue.get(row).is_some_and(soloist_playable) {
                        prev = Some(row);
                        break;
                    }
                }
                let fallback = prev.or_else(|| {
                    soloist
                        .state
                        .current_index
                        .and_then(|row| row.checked_sub(1))
                        .filter(|&row| soloist.state.queue.get(row).is_some_and(soloist_playable))
                });
                (pos, fallback, prev)
            }
        };
        if let Some(prev_row) = target {
            let res = self.soloist_start_row(host, prev_row, 0, false).await;
            if res.is_err() {
                if let Some(restored) = popped_from_history {
                    if let Some(soloist) = self.soloist.lock().as_mut() {
                        soloist.push_history(restored);
                    }
                }
            }
            res
        } else if position_ms > 0 {
            self.soloist_seek(host, 0).await
        } else {
            let current = self.soloist.lock().as_ref().and_then(|s| s.state.current_index);
            if let Some(current) = current {
                self.soloist_start_row(host, current, 0, false).await
            } else {
                Ok(())
            }
        }
    }

    async fn soloist_finish<H: Host>(&self, host: &H, was_loaded: bool, exhausted: bool) -> Result<(), String> {
        let needs_pause = self
            .soloist
            .lock()
            .as_ref()
            .is_some_and(|s| s.file.is_none() && (s.loaded_row.is_some() || s.state.playing));
        if needs_pause || was_loaded {
            let _ = self.soloist_send(host, SoloistCommand::Pause).await;
        }
        let (cursor, history) = self.soloist.lock().as_mut().map_or((None, None), |soloist| {
            let history = soloist.finalize_history(false);
            soloist.state.playing = false;
            soloist.state.buffering = false;
            soloist.state.position_ms = if exhausted { soloist.state.duration_ms } else { 0 };
            soloist.anchored = Instant::now();
            soloist.file = None;
            soloist.loaded_row = None;
            soloist.prequeued = None;
            soloist.start = None;
            soloist.boundary_at = None;
            (soloist.state.current_index.map(|index| (index, soloist.state.position_ms)), history)
        });
        if let Some(event) = history {
            host.history(event);
        }
        self.publish_soloist_transport(host);
        if let Some((index, position)) = cursor {
            host.save_soloist_cursor(index, position).await?;
        }
        Ok(())
    }

    async fn soloist_edit<H: Host>(&self, host: &H, op: EngineOp<'_>, remap: Remap) -> Result<(), String> {
        // Draining engine events can publish an empty queue before the edit
        // returns. Remember whether this edit removed the audible occurrence.
        let (removed_current, was_playing, was_loaded) = {
            let guard = self.soloist.lock();
            let soloist = guard.as_ref().ok_or(RELEASED)?;
            let removed_current = matches!((soloist.state.current_index, remap),
                (Some(current), Remap::Remove(removed)) if current == removed);
            (removed_current, soloist.state.playing, soloist.loaded_row.is_some())
        };
        let view = host.engine(Some(op)).await?;
        let (repeat_sync, removed_active) = {
            let mut guard = self.soloist.lock();
            let soloist = guard.as_mut().ok_or(RELEASED)?;
            soloist.adopt_view(view, remap);
            let repeat = soloist.soloist_repeat();
            let repeat_sync = if soloist.file.is_none() && soloist.loaded_row.is_some() && soloist.synced_repeat != Some(repeat) {
                Some(repeat)
            } else {
                None
            };
            let restart = if removed_current && was_playing {
                soloist.state.current_index
            } else {
                None
            };
            (repeat_sync, (removed_current, restart))
        };
        if let Some(repeat) = repeat_sync {
            if self.soloist_send(host, SoloistCommand::SetRepeat(repeat.to_owned())).await.is_ok() {
                if let Some(soloist) = self.soloist.lock().as_mut() {
                    soloist.synced_repeat = Some(repeat);
                }
            }
        }
        match removed_active {
            (true, Some(replacement)) => self.soloist_start_row(host, replacement, 0, false).await,
            (true, None) => {
                self.soloist_finish(host, was_loaded || was_playing, false).await?;
                self.publish_soloist(host);
                Ok(())
            }
            _ => {
                self.publish_soloist(host);
                Ok(())
            }
        }
    }

    async fn soloist_tick<H: Host>(&self, host: &H) {
        self.sync_soloist_session(host);
        enum Due {
            CheckQueue,
            Advance,
            FileError,
            StartTimeout,
            RetryDjSkip,
            None,
        }
        let dj_skip_commentary = self.dj_skip_commentary.load(Ordering::Relaxed);
        let due = {
            let guard = self.soloist.lock();
            let Some(soloist) = guard.as_ref() else { return; };
            let now = Instant::now();
            if let Some(file) = &soloist.file {
                if file.failed() { Due::FileError }
                else if file.ended() && soloist.state.playing { Due::Advance }
                else { Due::None }
            } else if let Some(start) = &soloist.start {
                if now >= start.deadline { Due::StartTimeout } else { Due::None }
            } else if soloist.is_dj_mode() {
                if soloist.dj_commentary_retry_at(dj_skip_commentary).is_some_and(|at| now >= at) {
                    Due::RetryDjSkip
                } else {
                    Due::None
                }
            } else if soloist.is_foreign_mode() {
                Due::None
            } else if soloist.transition_at().is_some_and(|at| now >= at) {
                Due::Advance
            } else if soloist.wake_at(dj_skip_commentary).is_some_and(|at| now >= at) {
                Due::CheckQueue
            } else {
                Due::None
            }
        };
        match due {
            Due::CheckQueue => {
                // PlayUri can leave old explicit entries in Spotify's queue.
                // Appending blindly would keep us one or more tracks behind forever.
                if let Some(soloist) = self.soloist.lock().as_mut() {
                    soloist.tick_backoff_until = Some(Instant::now() + SOLOIST_TICK_BACKOFF);
                }
                let _ = self.soloist_send(host, SoloistCommand::GetQueue(Some(1))).await;
            }
            Due::Advance => self.advance_soloist_after_end(host).await,
            Due::FileError => self.stop_soloist_with_error(host, "Local audio output was disconnected.").await,
            Due::StartTimeout => {
                host.recover_soloist("Soloist did not start the selected item in time");
                self.stop_soloist_with_error(host, "Spotify Soloist did not start the selected item (restarting Soloist). Press Play to retry.").await;
            }
            Due::RetryDjSkip => {
                self.maybe_skip_dj_commentary(host).await;
            }
            Due::None => {}
        }
    }

    async fn soloist_prequeue<H: Host>(&self, host: &H, first: Option<&str>, first_is_queued: bool) {
        if !host.soloist_is_active() { return; }
        let (row, uri) = {
            let mut guard = self.soloist.lock();
            let Some(soloist) = guard.as_mut() else { return; };
            // Spotify may remove a stale head after the original get_queue
            // reply. Re-read before adding anything, never append on a push.
            if soloist.prequeued.as_ref().is_some_and(|(row, uri)| {
                row.is_none() && first != Some(uri.as_str())
            }) {
                soloist.recheck_prequeue();
                if soloist.prequeued.is_none() {
                    self.changed.notify_one();
                }
                return;
            }
            if soloist.tick_backoff_until.is_none() || soloist.boundary_at.is_some()
                || !soloist.state.playing || soloist.state.buffering
                || soloist.state.duration_ms.saturating_sub(soloist.position()) > SOLOIST_PREQUEUE_LEAD_MS
            {
                return;
            }
            let Some((row, uri)) = soloist.prequeue_row() else { return; };
            if let Some(first) = first.filter(|first| first_is_queued || *first == uri) {
                // Reuse a matching head. Otherwise let the stale entry be consumed
                // once, using the same correction as for a locally removed row.
                soloist.prequeued = Some(((first == uri).then_some(row), first.to_owned()));
                soloist.tick_backoff_until = None;
                return;
            }
            (row, uri.to_owned())
        };
        if self.soloist_send(host, SoloistCommand::AddToQueue(uri.clone())).await.is_ok() {
            if let Some(soloist) = self.soloist.lock().as_mut() {
                soloist.prequeued = Some((Some(row), uri));
                soloist.tick_backoff_until = None;
            }
        }
    }

    async fn advance_soloist_after_end<H: Host>(&self, host: &H) {
        if let Err(error) = self.soloist_natural_end(host).await {
            self.stop_soloist_with_error(host, &error).await;
        }
        self.changed.notify_one();
    }

    async fn stop_soloist_with_error<H: Host>(&self, host: &H, error: &str) {
        if host.soloist_is_active() {
            let _ = self.soloist_send(host, SoloistCommand::Pause).await;
        }
        let history = self.soloist.lock().as_mut().and_then(|soloist| soloist.reset_session().1);
        if let Some(event) = history {
            host.history(event);
        }
        self.report_error(host, error);
    }

    fn soloist_idle<H: Host>(&self, host: &H) {
        let (publish, history) = {
            let mut guard = self.soloist.lock();
            let Some(soloist) = guard.as_mut() else { return; };
            if soloist.start.is_some() {
                return;
            }
            if soloist.is_external_mode() {
                soloist.rebase();
                soloist.state.playing = false;
                soloist.state.buffering = false;
                (true, soloist.sync_history())
            } else if soloist.loaded_row.is_none() {
                return;
            } else if soloist.within_end_window() {
                // Idle, position reset and track_changed can describe the same
                // handoff. Give the queued occurrence first chance to claim it.
                soloist.await_handoff(SOLOIST_HANDOFF_GRACE);
                (false, None)
            } else {
                soloist.rebase();
                soloist.state.playing = false;
                soloist.state.buffering = false;
                soloist.loaded_row = None;
                (true, soloist.finalize_history(false))
            }
        };
        if let Some(event) = history {
            host.history(event);
        }
        if publish {
            self.publish_soloist_transport(host);
        }
        self.changed.notify_one();
    }

    async fn set_dj_skip_commentary<H: Host>(&self, host: &H, enabled: bool) {
        let _operation = self.operation.lock().await;
        self.dj_skip_commentary.store(enabled, Ordering::Relaxed);
        if !enabled {
            if let Some(soloist) = self.soloist.lock().as_mut() {
                soloist.dj_reply = None;
            }
        }
        crate::log::info(&format!("DJ skip commentary set to {enabled}"));
        if enabled && self.remote.lock().is_none() && self.soloist_backend.load(Ordering::Relaxed) {
            self.maybe_skip_dj_commentary(host).await;
        }
        self.changed.notify_one();
    }

    async fn maybe_skip_dj_commentary<H: Host>(&self, host: &H) -> bool {
        let enabled = self.dj_skip_commentary.load(Ordering::Relaxed);
        let decision = self
            .soloist
            .lock()
            .as_mut()
            .map_or(DjSkipDecision::NotCommentary, |soloist| soloist.dj_commentary_skip_decision(enabled));
        let uri = match decision {
            DjSkipDecision::NotCommentary => return false,
            DjSkipDecision::Blocked(uri, reason) => {
                if enabled {
                    crate::log::info(&format!("DJ commentary auto-skip blocked for {uri}: {reason}"));
                }
                return false;
            }
            DjSkipDecision::Skip(uri) => uri,
        };
        match self.soloist_send(host, SoloistCommand::SkipNext).await {
            Ok(()) => {
                crate::log::info(&format!("DJ commentary auto-skip sent skip_next for {uri}"));
                let history = if let Some(soloist) = self.soloist.lock().as_mut() {
                    let history = soloist.finalize_history(false);
                    soloist.state.playing = true;
                    soloist.state.buffering = true;
                    soloist.state.position_ms = 0;
                    soloist.anchored = Instant::now();
                    soloist.state.error.clear();
                    history
                } else {
                    None
                };
                if let Some(event) = history {
                    host.history(event);
                }
                self.publish_soloist_transport(host);
                let _ = self.soloist_send(host, SoloistCommand::GetQueue(Some(20))).await;
                self.changed.notify_one();
                true
            }
            Err(error) => {
                crate::log::warn(&format!("DJ commentary auto-skip send failed for {uri}: {error}"));
                false
            }
        }
    }

    async fn adopt_soloist_foreign_track<H: Host>(&self, host: &H, item: &SoloistEntity) {
        let track = item.to_track();
        {
            let mut guard = self.soloist.lock();
            let Some(soloist) = guard.as_mut() else { return; };
            if !soloist.is_foreign_mode() {
                return;
            }
            soloist.rebuild_external_queue(track);
            soloist.state.position_ms = 0;
            soloist.state.buffering = false;
            soloist.anchored = Instant::now();
            soloist.state.error.clear();
        }
        self.publish_soloist(host);
        let _ = self.soloist_send(host, SoloistCommand::GetState).await;
        let _ = self.soloist_send(host, SoloistCommand::GetQueue(Some(20))).await;
        self.changed.notify_one();
    }

    async fn handle_soloist_external_track<H: Host>(&self, host: &H, item: &SoloistEntity) {
        let (is_dj, changed, seek_to, finalize, sync) = {
            let mut guard = self.soloist.lock();
            let Some(soloist) = guard.as_mut() else { return; };
            if !soloist.is_external_mode() {
                return;
            }
            let is_dj = soloist.is_dj_mode();
            let track = if is_dj {
                item.to_context_track(AI_DJ_LOCAL_CONTEXT)
            } else {
                item.to_track()
            };
            if let Some(start) = soloist.start.as_mut() {
                if track.is_some() {
                    start.awaiting_item = false;
                }
            }
            let prev_uri = soloist.state.current_uri.clone();
            if !is_dj {
                if let Some(incoming) = track.as_ref() {
                    // Consume the matching head eagerly so the queue does not briefly
                    // duplicate the incoming track before `get_queue` replies.
                    if soloist
                        .context_upcoming
                        .first()
                        .is_some_and(|next| !incoming.uri.is_empty() && next.uri == incoming.uri)
                    {
                        soloist.context_upcoming.remove(0);
                    }
                }
            }
            let changed = soloist.rebuild_external_queue(track);
            if prev_uri != soloist.state.current_uri {
                soloist.state.position_ms = 0;
                soloist.anchored = Instant::now();
            }
            soloist.state.error.clear();
            let seek_to = soloist.confirm_start();
            let finalize = if soloist.history_play.as_ref().is_some_and(|h| h.uri != soloist.state.current_uri) {
                soloist.finalize_history(is_dj)
            } else {
                None
            };
            let sync = soloist.sync_history();
            (is_dj, changed, seek_to, finalize, sync)
        };
        if let Some(event) = finalize {
            host.history(event);
        }
        if let Some(event) = sync {
            host.history(event);
        }
        if let Some(ms) = seek_to {
            let _ = self.soloist_send(host, SoloistCommand::Seek(ms)).await;
        }
        if changed {
            self.publish_soloist(host);
        } else {
            self.publish_soloist_transport(host);
        }
        if !(is_dj && self.maybe_skip_dj_commentary(host).await) {
            let _ = self.soloist_send(host, SoloistCommand::GetQueue(Some(20))).await;
        }
        self.changed.notify_one();
    }

    async fn handle_soloist_external_state<H: Host>(
        &self,
        host: &H,
        snap: crate::soloist::SoloistSnapshot,
        adopted: bool,
    ) {
        let (is_dj, changed, refresh_queue, seek_to, vol_changed, finalize, sync) = {
            let mut guard = self.soloist.lock();
            let Some(soloist) = guard.as_mut() else { return; };
            if !soloist.is_external_mode() {
                return;
            }
            let mut mode_switched = false;
            let mut switched_history = None;
            match &mut soloist.mode {
                SoloistMode::Dj { context_uri } => {
                    if !snap.context.uri.is_empty()
                        && !is_dj_context_uri(&snap.context.uri)
                        && soloist.start.is_none()
                    {
                        crate::log::info(&format!(
                            "Soloist mode switched from DJ to foreign: context={}",
                            snap.context.uri
                        ));
                        switched_history = soloist.enter_external_mode(SoloistMode::Foreign {
                            context_uri: snap.context.uri.clone(),
                        });
                        mode_switched = true;
                    } else if is_dj_context_uri(&snap.context.uri) {
                        context_uri.clone_from(&snap.context.uri);
                    }
                }
                SoloistMode::Foreign { context_uri } => {
                    if is_dj_context_uri(&snap.context.uri) && soloist.start.is_none() {
                        crate::log::info(&format!(
                            "Soloist mode switched from foreign to DJ: context={}",
                            snap.context.uri
                        ));
                        switched_history = soloist.enter_external_mode(SoloistMode::Dj {
                            context_uri: snap.context.uri.clone(),
                        });
                        mode_switched = true;
                    } else if !snap.context.uri.is_empty() {
                        context_uri.clone_from(&snap.context.uri);
                    }
                }
                SoloistMode::Local => return,
            }
            let is_dj = soloist.is_dj_mode();
            let track = if is_dj {
                snap.item.to_context_track(AI_DJ_LOCAL_CONTEXT)
            } else {
                snap.item.to_track()
            };
            let prev_uri = soloist.state.current_uri.clone();
            let queue_changed = soloist.rebuild_external_queue(track);
            let uri_changed = soloist.state.current_uri != prev_uri;
            let playing = snap.status == "playing";
            soloist.state.playing = playing || snap.status == "buffering";
            soloist.state.buffering = snap.status == "buffering";
            soloist.state.shuffle = snap.shuffle;
            soloist.state.repeat.clone_from(&snap.repeat);
            soloist.state.error.clear();
            if let Some(start) = soloist.start.as_mut() {
                start.playing_seen = playing;
                if playing && (!snap.item.is_empty() || !soloist.state.queue.is_empty()) {
                    start.awaiting_item = false;
                }
                soloist.state.buffering = !playing || start.awaiting_item;
            }
            let seek = soloist.confirm_start();
            if soloist.start.is_none() {
                let pos = seek.unwrap_or_else(|| snap.position.projected_now(playing));
                soloist.state.position_ms = if soloist.state.duration_ms > 0 {
                    pos.min(soloist.state.duration_ms)
                } else {
                    pos
                };
                soloist.anchored = Instant::now();
            }
            let vol_changed = if soloist.state.volume != snap.volume {
                soloist.state.volume = snap.volume;
                Some(snap.volume)
            } else {
                None
            };
            let finalize = switched_history.or_else(|| {
                if soloist.history_play.as_ref().is_some_and(|h| h.uri != soloist.state.current_uri) {
                    soloist.finalize_history(is_dj)
                } else {
                    None
                }
            });
            let sync = soloist.sync_history();
            (
                is_dj,
                queue_changed || adopted || mode_switched,
                uri_changed || adopted || mode_switched,
                seek,
                vol_changed,
                finalize,
                sync,
            )
        };
        if let Some(event) = finalize {
            host.history(event);
        }
        if let Some(event) = sync {
            host.history(event);
        }
        if let Some(vol) = vol_changed {
            host.soloist_set_initial_volume(vol);
            let _ = host.set_engine_volume(vol).await;
        }
        if let Some(ms) = seek_to {
            let _ = self.soloist_send(host, SoloistCommand::Seek(ms)).await;
        }
        if changed {
            self.publish_soloist(host);
        } else {
            self.publish_soloist_transport(host);
        }
        if !(is_dj && self.maybe_skip_dj_commentary(host).await) && refresh_queue {
            let _ = self.soloist_send(host, SoloistCommand::GetQueue(Some(20))).await;
        }
        self.changed.notify_one();
    }

    async fn handle_soloist_event<H: Host>(&self, host: &H, event: SoloistEvent) {
        if !self.soloist_backend.load(Ordering::Relaxed) { return; }
        let selected = self.remote.lock().as_ref().map(|remote| {
            remote.kind() != Kind::Prepared && !remote.transfer_pending()
                && !(remote.kind() == Kind::Owned && remote.pending.as_ref().is_some_and(|p| p.since.elapsed() < GRACE))
        });
        if let Some(can_return) = selected {
            // The phone may have handed playback to this PC while hidden,
            // with no cloud poll scheduled. The reader already knows whether
            // this event was superseded by another deactivation.
            if !can_return || !host.soloist_is_active() { return; }
            match event {
                SoloistEvent::PlaybackState(snap) if snap.is_active && snap.status != "idle" && !snap.item.is_empty() => {
                    if self.take_connect_session(None).is_ok() {
                        self.handle_soloist_external_state(host, snap, true).await;
                    }
                }
                SoloistEvent::DeviceChanged { is_active: true, .. } => {
                    if self.take_connect_session(None).is_ok() {
                        self.refresh_soloist_session(host).await;
                    }
                }
                SoloistEvent::AuthState { logged_in: true, is_active: true, .. } => {
                    let _ = self.soloist_send(host, SoloistCommand::GetState).await;
                }
                _ => {}
            }
            return;
        }
        // Pause echoes and position updates still describe the daemon's last
        // Spotify song. Only a transfer or confirmed new play takes ownership.
        if self.soloist.lock().as_ref().is_some_and(|s| s.file.is_some()) {
            match &event {
                SoloistEvent::DeviceChanged { is_active: false, .. }
                | SoloistEvent::AuthState { is_active: false, .. }
                | SoloistEvent::PlaybackState(crate::soloist::SoloistSnapshot { is_active: false, .. })
                | SoloistEvent::Disconnected | SoloistEvent::VolumeChanged { .. } => {}
                SoloistEvent::PlaybackChanged { status } if status == "playing" => {
                    let _ = self.soloist_send(host, SoloistCommand::GetState).await;
                    return;
                }
                SoloistEvent::PlaybackState(snap) if snap.status == "playing" && !snap.item.is_empty() => {
                    let history = self.soloist.lock().as_mut().and_then(|s|
                        s.enter_external_mode(SoloistMode::Foreign { context_uri: String::new() }));
                    if let Some(event) = history { host.history(event); }
                }
                _ => return,
            }
        }
        match event {
            SoloistEvent::AuthState { is_active: false, .. }
            | SoloistEvent::DeviceChanged { is_active: false, .. }
            | SoloistEvent::PlaybackState(crate::soloist::SoloistSnapshot { is_active: false, .. }) => {
                self.release_soloist(host);
            }
            SoloistEvent::AuthState { .. } | SoloistEvent::DeviceChanged { .. } => {
                if let Some(soloist) = self.soloist.lock().as_mut() {
                    soloist.is_active = true;
                }
            }
            // A late track or position from the device we just released
            // must not make the preserved Spotify queue look live again.
            _ if !matches!(event, SoloistEvent::PlaybackState(_) | SoloistEvent::Error { .. })
                && self.soloist.lock().as_ref().is_some_and(|s| !s.is_active && s.is_external_mode()) => return,
            SoloistEvent::PlaybackChanged { status } => {
                if status == "idle" {
                    self.soloist_idle(host);
                    return;
                }
                let (dj_mode, seek_to, publish, history) = {
                    let mut guard = self.soloist.lock();
                    let Some(soloist) = guard.as_mut() else { return; };
                    if soloist.loaded_row.is_none() && !soloist.is_external_mode() {
                        return;
                    }
                    let dj_mode = soloist.is_dj_mode();
                    match status.as_str() {
                        "playing" => {
                            soloist.rebase();
                            soloist.state.playing = true;
                            if let Some(start) = soloist.start.as_mut() {
                                start.playing_seen = true;
                            } else {
                                soloist.state.buffering = false;
                            }
                            soloist.state.error.clear();
                            let seek = soloist.confirm_start();
                            let history = soloist.sync_history();
                            (dj_mode, seek, true, history)
                        }
                        "paused" => {
                            if soloist.start.is_some() || soloist.boundary_at.is_some() {
                                (dj_mode, None, false, None)
                            } else {
                                soloist.rebase();
                                soloist.state.playing = false;
                                soloist.state.buffering = false;
                                let history = soloist.sync_history();
                                (dj_mode, None, true, history)
                            }
                        }
                        "buffering" => {
                            soloist.rebase();
                            if let Some(start) = soloist.start.as_mut() {
                                start.playing_seen = false;
                            }
                            soloist.state.buffering = true;
                            let history = soloist.sync_history();
                            (dj_mode, None, true, history)
                        }
                        _ => (dj_mode, None, false, None),
                    }
                };
                if let Some(event) = history {
                    host.history(event);
                }
                if let Some(ms) = seek_to {
                    let _ = self.soloist_send(host, SoloistCommand::Seek(ms)).await;
                }
                if publish {
                    self.publish_soloist_transport(host);
                }
                if status == "playing" && dj_mode {
                    self.maybe_skip_dj_commentary(host).await;
                }
                self.changed.notify_one();
            }
            SoloistEvent::PositionSync { position } => {
                let pos = {
                    let mut guard = self.soloist.lock();
                    let Some(soloist) = guard.as_mut() else { return; };
                    if (soloist.loaded_row.is_none() && !soloist.is_external_mode()) || soloist.start.is_some() {
                        return;
                    }
                    let projected = position.projected_now(soloist.state.playing);
                    let clamped = if soloist.state.duration_ms > 0 {
                        projected.min(soloist.state.duration_ms)
                    } else {
                        projected
                    };
                    if soloist.boundary_at.is_some() {
                        return;
                    }
                    if !soloist.is_external_mode() && soloist.rewound_at_end(clamped) && soloist.state.repeat != "track" {
                        soloist.await_handoff(SOLOIST_HANDOFF_GRACE);
                        self.changed.notify_one();
                        return;
                    }
                    soloist.state.position_ms = clamped;
                    soloist.anchored = Instant::now();
                    clamped
                };
                host.emit("position", pos);
                host.media_position(pos);
                self.changed.notify_one();
            }
            SoloistEvent::VolumeChanged { volume } => {
                let changed = {
                    let mut guard = self.soloist.lock();
                    let Some(soloist) = guard.as_mut() else { return; };
                    if soloist.state.volume == volume {
                        false
                    } else {
                        soloist.state.volume = volume;
                        if let Some(file) = &soloist.file { file.volume(volume); }
                        true
                    }
                };
                if changed {
                    host.soloist_set_initial_volume(volume);
                    let _ = host.set_engine_volume(volume).await;
                    self.publish_soloist_transport(host);
                }
            }
            SoloistEvent::TrackChanged { item } => {
                if self.soloist.lock().as_ref().is_some_and(SoloistLocal::is_external_mode) {
                    self.handle_soloist_external_track(host, &item).await;
                    return;
                }
                if item.uri.starts_with("spotify:media:") {
                    crate::log::info(&format!(
                        "Soloist media item arrived outside DJ context mode: {}",
                        item.uri
                    ));
                }
                match self.reconcile_soloist_item(host, &item.uri, item.duration_ms, None, true).await {
                    Reconciled::Advanced => {
                        if let Some(event) = self.soloist.lock().as_mut().and_then(SoloistLocal::sync_history) {
                            host.history(event);
                        }
                        self.publish_soloist(host);
                    }
                    Reconciled::Matched => {
                        let (seek_to, history) = self.soloist.lock().as_mut().map_or((None, None), |soloist| {
                            let seek = soloist.confirm_start();
                            (seek, soloist.sync_history())
                        });
                        if let Some(event) = history {
                            host.history(event);
                        }
                        if let Some(ms) = seek_to {
                            let _ = self.soloist_send(host, SoloistCommand::Seek(ms)).await;
                        }
                        self.publish_soloist_transport(host);
                    }
                    Reconciled::ForeignTakeover => {
                        self.adopt_soloist_foreign_track(host, &item).await;
                        return;
                    }
                    Reconciled::Ignored => return,
                }
                self.changed.notify_one();
            }
            SoloistEvent::PlaybackState(snap) => {
                let (external_mode, adopted, history) = {
                    let mut guard = self.soloist.lock();
                    if let Some(soloist) = guard.as_mut() {
                        soloist.is_active = snap.is_active;
                        if soloist.is_external_mode() {
                            (true, false, None)
                        } else if soloist.start.is_none()
                            && snap.is_active
                            && is_dj_context_uri(&snap.context.uri)
                            && (soloist.loaded_row.is_none()
                                || (!soloist.within_end_window()
                                    && (snap.item.is_empty() || snap.item.uri != soloist.state.current_uri)))
                        {
                            crate::log::info(&format!(
                                "DJ context mode adopted from playback_state: context={}",
                                snap.context.uri
                            ));
                            let history = soloist.enter_external_mode(SoloistMode::Dj {
                                context_uri: snap.context.uri.clone(),
                            });
                            (true, true, history)
                        } else if soloist.loaded_row.is_none()
                            && soloist.start.is_none()
                            && snap.is_active
                            && !snap.item.is_empty()
                            // A late playing snapshot for a cancelled load must
                            // not undo Pause or discard a deferred seek.
                            && !(soloist.synced_session && soloist.last_loaded_uri.is_none()
                                && snap.item.uri == soloist.state.current_uri)
                            && matches!(snap.status.as_str(), "playing" | "buffering")
                        {
                            crate::log::info(&format!(
                                "Soloist foreign mode adopted from playback_state: item={} context={}",
                                snap.item.uri,
                                snap.context.uri
                            ));
                            let history = soloist.enter_external_mode(SoloistMode::Foreign {
                                context_uri: snap.context.uri.clone(),
                            });
                            (true, true, history)
                        } else {
                            if snap.item.uri.starts_with("spotify:media:") {
                                crate::log::info(&format!(
                                    "Soloist media item in playback_state outside DJ context mode: item={} context={} active={} loaded={}",
                                    snap.item.uri,
                                    snap.context.uri,
                                    snap.is_active,
                                    soloist.loaded_row.is_some(),
                                ));
                            }
                            (false, false, None)
                        }
                    } else {
                        (false, false, None)
                    }
                };
                if let Some(event) = history {
                    host.history(event);
                }
                if external_mode {
                    self.handle_soloist_external_state(host, snap, adopted).await;
                    return;
                }
                if snap.status == "idle" {
                    self.soloist_idle(host);
                    return;
                }
                if snap.status == "paused" && self.soloist.lock().as_ref().is_some_and(|s| {
                    s.start.is_some() || s.boundary_at.is_some()
                }) {
                    return;
                }
                let advanced = match self.reconcile_soloist_item(
                    host,
                    &snap.item.uri,
                    snap.item.duration_ms,
                    Some(snap.position.position_ms),
                    snap.status == "playing" || snap.status == "buffering",
                ).await {
                    Reconciled::Advanced => true,
                    Reconciled::Matched => false,
                    Reconciled::ForeignTakeover => {
                        self.handle_soloist_external_state(host, snap, true).await;
                        return;
                    }
                    Reconciled::Ignored => return,
                };
                let (seek_to, vol_changed, history) = {
                    let mut guard = self.soloist.lock();
                    let Some(soloist) = guard.as_mut() else { return; };
                    if soloist.loaded_row.is_none() && !soloist.is_external_mode() {
                        return;
                    }
                    let playing = snap.status == "playing";
                    soloist.state.playing = playing || snap.status == "buffering";
                    soloist.state.buffering = soloist.start.is_some() || snap.status == "buffering";
                    if let Some(start) = soloist.start.as_mut() {
                        start.playing_seen = playing;
                    }
                    let seek = soloist.confirm_start();
                    if soloist.start.is_none() {
                        let pos = seek.unwrap_or_else(|| snap.position.projected_now(playing));
                        soloist.state.position_ms = if soloist.state.duration_ms > 0 {
                            pos.min(soloist.state.duration_ms)
                        } else {
                            pos
                        };
                        soloist.anchored = Instant::now();
                    }
                    let vol_changed = if soloist.state.volume != snap.volume {
                        soloist.state.volume = snap.volume;
                        Some(snap.volume)
                    } else {
                        None
                    };
                    let history = soloist.sync_history();
                    (seek, vol_changed, history)
                };
                if let Some(event) = history {
                    host.history(event);
                }
                if let Some(vol) = vol_changed {
                    host.soloist_set_initial_volume(vol);
                    let _ = host.set_engine_volume(vol).await;
                }
                if let Some(ms) = seek_to {
                    let _ = self.soloist_send(host, SoloistCommand::Seek(ms)).await;
                }
                if advanced {
                    self.publish_soloist(host);
                } else {
                    self.publish_soloist_transport(host);
                }
                self.changed.notify_one();
            }
            SoloistEvent::ContextChanged { context } => {
                enum ActionNeeded { None, SwitchToForeign(Option<HistoryEvent>), SwitchToDj, AdoptDj }
                let needed = {
                    let mut guard = self.soloist.lock();
                    if let Some(soloist) = guard.as_mut() {
                        match &mut soloist.mode {
                            SoloistMode::Dj { context_uri } => {
                                if !context.uri.is_empty()
                                    && !is_dj_context_uri(&context.uri)
                                    && soloist.start.is_none()
                                {
                                    crate::log::info(&format!(
                                        "Soloist mode switched from DJ to foreign via context_changed: context={}",
                                        context.uri
                                    ));
                                    let history = soloist.enter_external_mode(SoloistMode::Foreign {
                                        context_uri: context.uri.clone(),
                                    });
                                    soloist.rebuild_external_queue(None);
                                    ActionNeeded::SwitchToForeign(history)
                                } else {
                                    if is_dj_context_uri(&context.uri) {
                                        context_uri.clone_from(&context.uri);
                                    }
                                    ActionNeeded::None
                                }
                            }
                            SoloistMode::Foreign { context_uri } => {
                                if is_dj_context_uri(&context.uri) && soloist.start.is_none() {
                                    crate::log::info(&format!(
                                        "Soloist mode switched from foreign to DJ via context_changed: context={}",
                                        context.uri
                                    ));
                                    let _ = soloist.enter_external_mode(SoloistMode::Dj {
                                        context_uri: context.uri.clone(),
                                    });
                                    soloist.rebuild_external_queue(None);
                                    ActionNeeded::SwitchToDj
                                } else {
                                    if !context.uri.is_empty() {
                                        context_uri.clone_from(&context.uri);
                                    }
                                    ActionNeeded::None
                                }
                            }
                            SoloistMode::Local => {
                                if soloist.is_active && soloist.loaded_row.is_none() && is_dj_context_uri(&context.uri) {
                                    crate::log::info(&format!(
                                        "DJ context mode adopted from context_changed: context={}",
                                        context.uri
                                    ));
                                    let _ = soloist.enter_external_mode(SoloistMode::Dj {
                                        context_uri: context.uri.clone(),
                                    });
                                    soloist.rebuild_external_queue(None);
                                    ActionNeeded::AdoptDj
                                } else {
                                    ActionNeeded::None
                                }
                            }
                        }
                    } else {
                        ActionNeeded::None
                    }
                };
                match needed {
                    ActionNeeded::SwitchToForeign(history) => {
                        if let Some(event) = history {
                            host.history(event);
                        }
                        self.publish_soloist(host);
                        let _ = self.soloist_send(host, SoloistCommand::GetState).await;
                        let _ = self.soloist_send(host, SoloistCommand::GetQueue(Some(20))).await;
                        self.changed.notify_one();
                    }
                    ActionNeeded::SwitchToDj | ActionNeeded::AdoptDj => {
                        self.publish_soloist(host);
                        let _ = self.soloist_send(host, SoloistCommand::GetState).await;
                        let _ = self.soloist_send(host, SoloistCommand::GetQueue(Some(20))).await;
                        self.changed.notify_one();
                    }
                    ActionNeeded::None => {}
                }
            }
            SoloistEvent::QueueChanged { upcoming, first_is_queued } => {
                if !self.soloist.lock().as_ref().is_some_and(SoloistLocal::is_external_mode) {
                    self.soloist_prequeue(host, upcoming.first().map(|item| item.uri.as_str()), first_is_queued).await;
                    return;
                }
                let (changed, commentary_head) = {
                    let mut guard = self.soloist.lock();
                    if let Some(soloist) = guard.as_mut().filter(|s| s.is_external_mode()) {
                        let is_dj = soloist.is_dj_mode();
                        let prev_head = is_dj
                            .then(|| soloist.context_upcoming.first().map(|t| t.uri.clone()))
                            .flatten();
                        soloist.context_upcoming = upcoming
                            .iter()
                            .filter_map(|entity| {
                                if is_dj {
                                    entity.to_context_track(AI_DJ_LOCAL_CONTEXT)
                                } else {
                                    entity.to_track()
                                }
                            })
                            .collect();
                        let commentary_head = is_dj
                            .then(|| {
                                soloist
                                    .context_upcoming
                                    .first()
                                    .filter(|t| is_dj_commentary_uri(&t.uri) && prev_head.as_deref() != Some(t.uri.as_str()))
                                    .map(|t| (t.uri.clone(), t.name.clone()))
                            })
                            .flatten();
                        (soloist.rebuild_external_queue(None), commentary_head)
                    } else {
                        (false, None)
                    }
                };
                if let Some((uri, name)) = commentary_head {
                    crate::log::info(&format!("DJ queue head is commentary: uri={uri} name={name}"));
                }
                if changed {
                    self.publish_soloist(host);
                    self.changed.notify_one();
                }
            }
            SoloistEvent::OptionsChanged { shuffle, repeat } => {
                let changed = {
                    let mut guard = self.soloist.lock();
                    if let Some(soloist) = guard.as_mut().filter(|s| s.is_external_mode()) {
                        let diff = soloist.state.shuffle != shuffle || soloist.state.repeat != repeat;
                        soloist.state.shuffle = shuffle;
                        soloist.state.repeat = repeat;
                        diff
                    } else {
                        false
                    }
                };
                if changed {
                    self.publish_soloist_transport(host);
                }
            }
            SoloistEvent::CommandResult { command } if command == "skip_next" => {
                if self.soloist.lock().as_ref().is_some_and(SoloistLocal::is_dj_mode) {
                    crate::log::info("Soloist command_result: skip_next");
                }
            }
            SoloistEvent::Error { message } => {
                crate::log::warn(&format!("soloist error: {message}"));
                if crate::soloist::is_fatal_soloist_error(&message) {
                    host.recover_soloist(&message);
                }
                let history = if let Some(soloist) = self.soloist.lock().as_mut() {
                    if soloist.is_external_mode() && soloist.start.is_some() {
                        soloist.start = None;
                        soloist.state.playing = false;
                        soloist.state.buffering = false;
                    } else if soloist.start.is_none() {
                        soloist.state.buffering = false;
                    }
                    soloist.state.error = message.clone();
                    soloist.sync_history()
                } else {
                    None
                };
                if let Some(event) = history {
                    host.history(event);
                }
                host.emit("playback-action-error", message);
                self.publish_soloist_transport(host);
            }
            _ => {}
        }
    }

    /// Returns how the event relates to our item. The caller publishes once
    /// with the complete state for `Matched`, `Advanced`, and `ForeignTakeover`.
    async fn reconcile_soloist_item<H: Host>(
        &self, host: &H, uri: &str, duration_ms: u32, snapshot_position: Option<u32>, playing: bool,
    ) -> Reconciled {
        enum Outcome {
            Matched,
            GaplessAdvance(usize),
            TakeOverNext,
            ForeignTakeover(Option<HistoryEvent>),
            Released(Option<HistoryEvent>),
        }
        if uri.is_empty() {
            return Reconciled::Ignored;
        }
        let outcome = {
            let mut guard = self.soloist.lock();
            let Some(soloist) = guard.as_mut() else {
                return Reconciled::Ignored;
            };
            if soloist.loaded_row.is_none() {
                return Reconciled::Ignored;
            }
            // Even the last local row can crossfade into Spotify's own
            // queue. That transition must not pause the outgoing tail.
            let boundary = playing && snapshot_position.map_or_else(
                || soloist.within_end_window(),
                |pos| soloist.rewound_at_end(pos),
            );
            if soloist.state.current_uri != uri && soloist.start.is_some() {
                return Reconciled::Ignored;
            }
            // The daemon can already be mixing in our next song while a queue
            // reply is outstanding or still describes an older head. Trust the
            // actual playing item over that prediction and never restart it.
            let incoming = if playing && soloist.state.current_uri != uri
                && soloist.state.repeat != "track" && !soloist.repeat_current_on_eof
                && soloist.within_end_window()
            {
                soloist.next_row().filter(|&row| soloist.state.queue[row].uri == uri)
            } else {
                None
            };
            let prequeued_match = soloist
                .prequeued
                .as_ref()
                .is_some_and(|(_, pre_uri)| pre_uri == uri)
                && (soloist.state.current_uri != uri
                    || (soloist.state.repeat != "track" && soloist.start.is_none() && boundary));
            let outcome = if let Some(row) = incoming {
                soloist.prequeued = None;
                Outcome::GaplessAdvance(row)
            } else if prequeued_match {
                let (next_row, _) = soloist.prequeued.take().unwrap();
                if let Some(next_row) = next_row.filter(|&row| soloist.next_row() == Some(row) && soloist.state.repeat != "track") {
                    Outcome::GaplessAdvance(next_row)
                } else {
                    Outcome::TakeOverNext
                }
            } else if soloist.state.current_uri == uri {
                if soloist.state.repeat != "track" && soloist.start.is_none()
                    && (soloist.boundary_at.is_some() || (boundary && snapshot_position.is_some()))
                {
                    soloist.await_handoff(SOLOIST_HANDOFF_GRACE);
                    self.changed.notify_one();
                    return Reconciled::Ignored;
                }
                if soloist.last_loaded_uri.as_deref() != Some(uri) {
                    soloist.last_loaded_uri = Some(uri.to_owned());
                }
                if let Some(start) = soloist.start.as_mut() {
                    start.awaiting_item = false;
                }
                soloist.observe_item_duration(duration_ms);
                Outcome::Matched
            } else if boundary || soloist.boundary_at.is_some()
                || (playing && soloist.within_end_window()
                    && (soloist.prequeued.is_some() || soloist.tick_backoff_until.is_some()))
            {
                Outcome::TakeOverNext
            } else if soloist.is_active {
                // Another Spotify client (e.g. phone) switched tracks while Soloist
                // stayed the active Connect device. Mirror what Soloist actually plays
                // instead of leaving the previous local song stuck in the UI.
                let history = soloist.enter_external_mode(SoloistMode::Foreign {
                    context_uri: String::new(),
                });
                Outcome::ForeignTakeover(history)
            } else {
                // Another Spotify client took control away from Soloist. Keep our
                // queue staged without applying that client's transport to it.
                let (_, history) = soloist.reset_session();
                Outcome::Released(history)
            };
            // A stale queue entry may be announced when mixing starts, even
            // before a position reset. Never interrupt the outgoing audio with
            // PlayUri. A subsequent report of our next row wins until EOF.
            if matches!(outcome, Outcome::TakeOverNext) && soloist.within_end_window() {
                if soloist.boundary_at.is_none() {
                    let remaining = soloist.state.duration_ms.saturating_sub(soloist.position());
                    crate::log::warn(&format!("Soloist queue mismatch during handoff, waiting for track end ({remaining} ms left)"));
                    soloist.await_handoff(Duration::ZERO);
                    self.changed.notify_one();
                }
                return Reconciled::Ignored;
            }
            outcome
        };
        match outcome {
            Outcome::Matched => Reconciled::Matched,
            Outcome::GaplessAdvance(row) => {
                let view = match host.engine(Some(EngineOp::Cursor { index: row, position_ms: 0, preserve_playlist: true })).await {
                    Ok(view) => view,
                    Err(error) => {
                        self.stop_soloist_with_error(host, &error).await;
                        return Reconciled::Ignored;
                    }
                };
                let history = {
                    let mut guard = self.soloist.lock();
                    let Some(soloist) = guard.as_mut() else {
                        return Reconciled::Ignored;
                    };
                    let history = soloist.finalize_history(true);
                    if let Some(prev) = soloist.state.current_index {
                        soloist.push_history(prev);
                    }
                    soloist.loaded_row = Some(row);
                    soloist.adopt_view(view, Remap::Keep);
                    soloist.show_row(Some(row));
                    soloist.last_loaded_uri = Some(uri.to_owned());
                    soloist.start = None;
                    soloist.tick_backoff_until = None;
                    soloist.boundary_at = None;
                    soloist.observe_item_duration(duration_ms);
                    soloist.state.position_ms = 0;
                    soloist.state.playing = true;
                    soloist.state.buffering = false;
                    soloist.anchored = Instant::now();
                    history
                };
                if let Some(event) = history {
                    host.history(event);
                }
                Reconciled::Advanced
            }
            Outcome::TakeOverNext => {
                self.advance_soloist_after_end(host).await;
                Reconciled::Ignored
            }
            Outcome::ForeignTakeover(history) => {
                crate::log::info(&format!(
                    "Soloist foreign mode adopted while active: item={uri}"
                ));
                if let Some(event) = history {
                    host.history(event);
                }
                Reconciled::ForeignTakeover
            }
            Outcome::Released(history) => {
                crate::log::info(&format!(
                    "Soloist yielded to foreign item (is_active=false): item={uri}"
                ));
                if let Some(event) = history {
                    host.history(event);
                }
                self.publish_soloist_transport(host);
                self.changed.notify_one();
                Reconciled::Ignored
            }
        }
    }

    async fn watch_with_soloist<H: Host>(
        &self,
        host: &H,
        mut soloist_events: tokio::sync::broadcast::Receiver<SessionEvent>,
    ) {
        'watch: loop {
            let visible = self.visible.load(Ordering::Relaxed);
            let remote_delay = self
                .remote
                .lock()
                .as_ref()
                .filter(|remote| remote.polling)
                .and_then(|remote| reconcile_delay(remote, visible));
            let soloist_delay = if remote_delay.is_none()
                && self.remote.lock().is_none()
                && self.soloist_backend.load(Ordering::Relaxed)
            {
                let dj_skip_commentary = self.dj_skip_commentary.load(Ordering::Relaxed);
                self.soloist.lock().as_ref().and_then(|s| s.wake_at(dj_skip_commentary))
                    .map(|at| at.saturating_duration_since(Instant::now()))
            } else {
                None
            };
            let follow_delay = if remote_delay.is_none()
                && self.remote.lock().is_none()
                && self.enabled.load(Ordering::Relaxed)
            {
                self.follow_remote
                    .lock()
                    .as_ref()
                    .map(|follow| follow.at.saturating_duration_since(Instant::now()))
            } else {
                None
            };
            let timer = match (remote_delay.or(soloist_delay), follow_delay) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            // Frequent Soloist events must not restart a remote poll's
            // countdown. A change of output wakes us through `changed`.
            let wait = async {
                match timer {
                    Some(delay) => tokio::time::sleep(delay).await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(wait);
            loop {
                tokio::select! {
                    _ = self.changed.notified() => continue 'watch,
                    _ = &mut wait => break,
                    event = soloist_events.recv() => {
                        match event {
                            Ok(event) => self.handle_session_event(host, Some(event)).await,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break 'watch,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) =>
                                self.handle_session_event(host, None).await,
                        }
                        if remote_delay.is_none() { continue 'watch; }
                    }
                }
            }
            let _operation = self.operation.lock().await;
            if self.remote.lock().as_ref().is_some_and(|remote| remote.polling) {
                self.reconcile(host).await;
            } else if self.follow_remote_due() {
                self.poll_follow_remote(host).await;
            } else if self.remote.lock().is_none() && self.soloist_backend.load(Ordering::Relaxed) {
                self.soloist_tick(host).await;
            }
        }
    }

    async fn handle_session_event<H: Host>(&self, host: &H, event: Option<SessionEvent>) {
        let _operation = self.operation.lock().await;
        let current = self.sync_soloist_session(host);
        if let Some(event) = event.filter(|event| event.session_id == current) {
            // Activation waits for the WebSocket reader while the router is
            // locked. A preceding inactive reply may still be in our mailbox.
            if host.soloist_is_active() && matches!(&event.event,
                SoloistEvent::AuthState { is_active: false, .. }
                | SoloistEvent::DeviceChanged { is_active: false, .. }
                | SoloistEvent::PlaybackState(crate::soloist::SoloistSnapshot { is_active: false, .. })
            ) {
                return;
            }
            self.handle_soloist_event(host, event.event).await;
        }
    }

    async fn reconcile<H: Host>(&self, host: &H) {
        let Err(error) = self.sync(host).await else { return; };
        if !personal_api::is_transient(&error) {
            self.suspend(host, &error);
            return;
        }
        let surface = self.remote.lock().as_mut().is_some_and(|remote| {
            remote.failures = remote.failures.saturating_add(1);
            if remote.failures >= 3 { remote.state.error = error; true } else { false }
        });
        if surface { self.publish_transport(host); }
    }
}

/// When the watcher next reads the device; `None` waits for a change.
/// Commands are confirmed quickly with bounded retries. A visible window
/// reads the device regularly, playing or paused, and at the projected track
/// end. Hidden, only an owned window that plays is read, at its track end: it
/// must be extended, continue its repeat lap or stop autoplay, and the media
/// flyout and keys must stay right. Anything else hidden does no work.
fn reconcile_delay(remote: &Remote, visible: bool) -> Option<Duration> {
    if remote.failures > 0 { return Some(Duration::from_secs(1 << remote.failures.min(6)).min(MAX_BACKOFF)); }
    if let Some(pending) = &remote.pending { return Some(Duration::from_millis(750 << pending.retries.min(3))); }
    if remote.start_intent.is_some() || remote.repeat_dirty || remote.pause_dirty { return Some(Duration::from_millis(750)); }
    if remote.refresh { return Some(Duration::ZERO); }
    let track_end = (remote.state.playing && remote.state.duration_ms > 0).then(|| {
        Duration::from_millis(u64::from(remote.state.duration_ms.saturating_sub(remote.position())) + 750)
    });
    if visible { return Some(track_end.map_or(VISIBLE_POLL, |end| end.min(VISIBLE_POLL))); }
    track_end.filter(|_| remote.kind() == Kind::Owned)
}

/// The engine's order from the device's row `current`, derived from the
/// engine's own order after `anchor`. After the device's row was removed,
/// `current` is `None` and `cut` is where that row was. `None` when the
/// engine's order does not reach back that far (sequential, without repeat,
/// behind the engine's own row): the engine must be re-anchored.
fn order_from(anchor: Option<usize>, plan: &[usize], shuffle: bool, repeat: &str, current: Option<usize>, cut: usize, consumed: &HashSet<usize>) -> Option<Vec<usize>> {
    if shuffle {
        // Shuffle's plan is a bag of draws: the device has spent some of them.
        return Some(anchor.into_iter().chain(plan.iter().copied())
            .filter(|row| Some(*row) != current && !consumed.contains(row)).collect());
    }
    let after = |row: usize| match current { Some(current) => row > current, None => row >= cut };
    if repeat == "context" {
        // One sequential lap holds every eligible row once: begin it after the device's row.
        let mut lap = plan.to_vec();
        lap.sort_unstable();
        lap.dedup();
        let split = lap.partition_point(|row| !after(*row));
        lap.rotate_left(split);
        return Some(lap);
    }
    if anchor.is_some_and(|anchor| cut < anchor) { return None; }
    Some(anchor.into_iter().chain(plan.iter().copied()).filter(|row| after(*row)).collect())
}

/// The rows after the device's row that Spotify can play, as many as fit;
/// `cycle` repeats the order (one lap) until they do.
fn window_tail(rows: &[Track], order: &[usize], cycle: bool) -> Vec<usize> {
    let playable = order.iter().copied().filter(|row| rows.get(*row).is_some_and(remote_playable));
    if cycle { playable.cycle().take(WINDOW - 1).collect() } else { playable.take(WINDOW - 1).collect() }
}

/// Whether Spotify's remaining entries fall short of `tail`: a different
/// order, or running low while the order goes on.
fn window_differs(window: &Window, current: usize, tail: &[usize]) -> bool {
    if window.stale || window.rows.get(window.at) != Some(&Some(current)) { return true; }
    let held = &window.rows[window.at + 1..];
    let prefix = held.len() <= tail.len() && held.iter().zip(tail).all(|(held, row)| *held == Some(*row));
    !prefix || held.len() < LOW_WATER && tail.len() > held.len()
}

fn next_revision(revision: u64) -> u64 { revision % MAX_REVISION + 1 }

fn projected_position(state: &PlaybackState, elapsed: Duration) -> u32 {
    project(state.position_ms, state.playing, state.duration_ms, elapsed)
}

fn project(position_ms: u32, playing: bool, duration_ms: u32, elapsed: Duration) -> u32 {
    let position = if playing { position_ms.saturating_add(elapsed.as_millis().min(u32::MAX as u128) as u32) } else { position_ms };
    if duration_ms == 0 { position } else { position.min(duration_ms) }
}

fn item_uri(player: &PlayerState) -> &str {
    player.item.as_ref().and_then(|item| item["uri"].as_str()).unwrap_or_default()
}

fn remote_playable(track: &Track) -> bool { validate_remote_track(track).is_ok() }

fn soloist_playable(track: &Track) -> bool { validate_soloist_track(track).is_ok() }

fn validate_soloist_track(track: &Track) -> Result<(), String> {
    if !track.unavailable && is_import(track) { Ok(()) } else { validate_remote_track(track) }
}

fn validate_remote_track(track: &Track) -> Result<(), String> {
    if track.unavailable { return Err("This item is unavailable for playback".into()); }
    if is_import(track) { return Err("Select This computer to play local files.".into()); }
    let id = track.uri.strip_prefix("spotify:track:").or_else(|| track.uri.strip_prefix("spotify:episode:"));
    if !id.is_some_and(|id| !id.is_empty() && id.bytes().all(|c| c.is_ascii_alphanumeric())) {
        return Err("Remote playback requires a Spotify track or episode URI".into());
    }
    Ok(())
}

fn track_from_player(item: &Value) -> Result<Track, String> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let uri = item["uri"].as_str().ok_or("Spotify playback item has no URI")?;
    let episode = item["type"] == "episode";
    let album = if episode { &item["show"] } else { &item["album"] };
    let images = if episode { &item["images"] } else { &album["images"] };
    let artists = item["artists"].as_array();
    Ok(Track {
        id: text(&item["id"]), uri: uri.to_owned(), name: text(&item["name"]),
        artist_names: if episode { vec![text(&album["publisher"])] } else { artists.map(|a| a.iter().map(|v| text(&v["name"])).collect()).unwrap_or_default() },
        artist_ids: artists.map(|a| a.iter().map(|v| text(&v["id"])).collect()).unwrap_or_default(),
        artist_id: artists.and_then(|a| a.first()).map(|a| text(&a["id"])).unwrap_or_default(),
        album_id: text(&album["id"]), album_name: text(&album["name"]),
        cover_url: images.as_array().and_then(|a| a.first()).map(|image| text(&image["url"])).unwrap_or_default(),
        duration_ms: item["duration_ms"].as_u64().unwrap_or(0).min(u32::MAX as u64) as u32,
        ..Track::default()
    })
}

struct AppHost<'a> {
    app: &'a AppHandle,
    host: &'a EngineHost,
    personal: &'a PersonalApi,
    soloist: &'a Arc<SoloistManager>,
}

impl Host for AppHost<'_> {
    async fn spotify(&self, method: Method, path: String, body: Option<Value>) -> Result<Option<Value>, String> {
        self.personal.player(self.app, method, &path, body).await
    }

    async fn cloud_devices(&self) -> Result<Vec<Device>, String> { self.personal.devices(self.app).await }
    async fn discover_connect_devices(&self) -> Result<Vec<ConnectDevice>, String> { self.host.discover_connect_devices().await }
    async fn activate_connect_device(&self, device_id: &str) -> Result<(), String> { self.host.activate_connect_device(device_id).await }

    async fn engine(&self, op: Option<EngineOp<'_>>) -> Result<EngineView, String> {
        let mut lines = self.host.subscribe_lines();
        match op {
            None => {}
            Some(EngineOp::Restore { queue, index, position_ms, context, automatic }) => self.host.restore_queue(queue, index, position_ms, context, automatic, false).await?,
            Some(EngineOp::Cursor { index, position_ms, preserve_playlist }) => self.host.set_queue_cursor(index, position_ms, preserve_playlist).await?,
            Some(EngineOp::SelectPausedRow(index)) => self.host.select_paused_queue_row(index).await?,
            Some(EngineOp::Add(track, context)) => self.host.add_queue(track, context).await?,
            Some(EngineOp::AddBatch(tracks, context)) => self.host.add_queue_batch(tracks, context).await?,
            Some(EngineOp::PlayNext(track, context, after_index, _)) => self.host.play_next(track, context, after_index).await?,
            Some(EngineOp::Remove(index)) => self.host.remove_queue(index).await?,
            Some(EngineOp::Move(from, to)) => self.host.move_queue(from, to).await?,
            Some(EngineOp::Shuffle(enabled)) => self.host.set_shuffle(enabled).await?,
            Some(EngineOp::Repeat(mode)) => self.host.set_repeat(mode).await?,
            Some(EngineOp::PlayOnlyTrack(track, context)) => self.host.play_only_track_mode(track.clone(), context.to_owned(), false).await?,
            Some(EngineOp::ResumePlaylistQueue(id, members)) => self.host.resume_playlist_queue_mode(id.to_owned(), members.map(|m| m.to_vec()), false).await?,
        }
        let metadata = self.host.queue_metadata(None).await?;
        self.host.drain_events().await;
        let mut state = None;
        loop {
            match lines.try_recv() {
                Ok(StateLine::State(line)) => state = Some(line),
                Ok(_) | Err(TryRecvError::Lagged(_)) => {}
                Err(_) => break,
            }
        }
        if state.is_none() { state = self.host.current_state(); }
        Ok(EngineView { state, upcoming: metadata.upcoming, repeat_current_on_eof: metadata.repeat_current_on_eof })
    }

    async fn exclusions(&self, context: &str) -> Result<Vec<String>, String> {
        Ok(self.host.queue_metadata(Some(context)).await?.excluded_track_ids)
    }

    async fn pause_engine(&self) -> Result<(), String> {
        self.host.pause().await?;
        self.host.drain_events().await;
        Ok(())
    }

    async fn save_soloist_cursor(&self, index: usize, position_ms: u32) -> Result<(), String> {
        self.host.set_queue_cursor(index, position_ms, true).await?;
        self.host.drain_events().await;
        Ok(())
    }

    async fn local(&self, action: Action) -> Result<(), String> {
        match action {
            Action::Play => self.host.play().await,
            Action::Pause => self.host.pause().await,
            Action::Toggle => if self.host.is_playing() { self.host.pause().await } else { self.host.play().await },
            Action::Next => self.host.next().await,
            Action::Previous => self.host.previous().await,
            Action::Seek(ms) => self.host.seek(ms).await,
            Action::Volume(percent) => self.host.set_volume(percent).await,
            Action::Shuffle(enabled) => self.host.set_shuffle(enabled).await,
            Action::Repeat(mode) => self.host.set_repeat(&mode).await,
            Action::Speed(speed) => self.host.set_playback_speed(speed).await,
            Action::Queue(queue, index, context, automatic, paused) => self.host.play_queue(queue, index, 0, &context, automatic, paused).await,
            Action::Index(index) => self.host.play_queue_index(index).await,
            Action::Add(track, context) => self.host.add_queue(&track, &context).await,
            Action::AddBatch(tracks, context) => self.host.add_queue_batch(&tracks, &context).await,
            Action::PlayNext(track, context) => self.host.play_next(&track, &context, None).await,
            Action::Remove(index) => self.host.remove_queue(index).await,
            Action::Move(from, to) => self.host.move_queue(from, to).await,
            Action::Preview(track, cuts, loop_range, ms, lease) => self.host.preview_track_edit(&track, &cuts, loop_range, ms, lease).await,
            Action::RestorePreview(lease) => self.host.restore_preview(lease).await,
            Action::ResumePlaylistQueue(id, members) => self.host.resume_playlist_queue(id, members).await,
            Action::PlayOnlyTrack(track, context) => self.host.play_only_track(track, context).await,
            Action::PlayDj => Err(DJ_REQUIRES_SOLOIST.into()),
        }
    }

    async fn playlist_row(
        &self,
        selection: PlaylistRows<Vec<Track>>,
        index: usize,
        context: &str,
        output: &str,
        start: PlaylistRowStart,
    ) -> Result<Option<PlayedPlaylistRow>, String> {
        self.host.play_playlist_row(selection, index, context, output, start).await
    }

    fn local_state(&self) -> PlaybackState {
        let managed = self.app.state::<Mutex<AppState>>();
        let guard = managed.lock();
        if guard.playback.preview { return guard.playback.clone(); }
        self.host.current_state().unwrap_or_else(|| guard.playback.clone())
    }

    fn publish_local(&self) {
        let playback = self.app.state::<Mutex<AppState>>().lock().playback.clone();
        self.app.state::<Arc<PlaybackRouter>>().observe_autoplay(&playback);
        let _ = self.app.emit("state", PlaybackEvent::new(&playback, true, true));
        media_keys::update_state(&playback);
    }

    fn emit<S: Serialize + Clone>(&self, event: &str, payload: S) { let _ = self.app.emit(event, payload); }

    fn media(&self, state: &PlaybackState) {
        self.app.state::<Arc<PlaybackRouter>>().observe_autoplay(state);
        media_keys::update_state(state);
    }

    fn media_position(&self, position_ms: u32) { media_keys::update_position(position_ms); }

    fn soloist_logged_in(&self) -> Result<(), String> {
        let status = self.soloist.status();
        if self.soloist.is_connected() && status.logged_in {
            Ok(())
        } else {
            Err(self.soloist.not_ready_message())
        }
    }

    async fn open_import(&self, uri: String, position_ms: u32, volume: u8, changed: Arc<Notify>) -> Result<FilePlayback, String> {
        let account = self.app.state::<Mutex<AppState>>().lock().me_id.clone();
        FilePlayback::open(account, uri, position_ms, volume, changed).await
    }

    fn soloist_is_active(&self) -> bool { self.soloist.status().is_active }

    async fn soloist_device_id(&self) -> Option<String> { self.soloist.device_id().await }

    async fn soloist_confirm_active(&self, session_id: u64) -> Result<bool, String> {
        self.soloist.confirm_active(session_id).await
    }

    async fn soloist_activate(&self, session_id: u64) -> Result<bool, String> {
        self.soloist.activate(session_id).await
    }

    fn soloist_session_id(&self) -> u64 { self.soloist.session_id() }

    async fn soloist_send(&self, session_id: u64, cmd: SoloistCommand) -> Result<(), String> {
        self.soloist.send(session_id, cmd).await
    }

    fn soloist_set_initial_volume(&self, percent: u8) {
        self.soloist.set_initial_volume(percent);
    }

    async fn set_engine_volume(&self, percent: u8) -> Result<(), String> {
        self.host.set_volume(percent).await
    }

    fn history(&self, event: HistoryEvent) {
        self.host.record_history(event);
    }

    fn recover_soloist(&self, reason: &str) {
        self.soloist.trigger_recovery(reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use std::collections::VecDeque;
    use crate::types::QueueReceipt;

    fn track(id: &str) -> Track { Track { id: id.into(), uri: format!("spotify:track:{id}"), name: id.into(), duration_ms: 100_000, ..Track::default() } }

    #[test]
    fn remote_snapshots_cannot_reintroduce_invalidated_local_download_marks() {
        let core = Core::default();
        let row = Track { cached: true, ..track("a") };
        *core.remote.lock() = Some(Remote::new(PlaybackState { queue: vec![row].into(),
            cached_ids: Some(vec!["a".into()]), ..Default::default() }, true));
        core.apply_cache_marks(false, &["a".into()], &[]);
        assert!(!core.snapshot().unwrap().queue[0].cached);
        assert!(core.snapshot().unwrap().cached_ids.is_none());
        core.apply_cache_marks(false, &["a".into()], &["a".into()]);
        assert!(core.snapshot().unwrap().queue[0].cached);
        core.apply_cache_marks(true, &[], &[]);
        assert!(!core.snapshot().unwrap().queue[0].cached);
    }

    fn device() -> Value {
        json!({"id":"phone", "name":"Phone", "type":"Smartphone", "is_active":true, "is_private_session":false, "is_restricted":false, "volume_percent":35, "supports_volume":true})
    }

    fn reading(uri: &str, playing: bool, progress: u32) -> Value {
        json!({"device": device(), "is_playing": playing, "progress_ms": progress, "shuffle_state": false, "repeat_state": "off",
            "item": {"id": uri.rsplit(':').next(), "uri": uri, "name": uri, "type": "track", "duration_ms": 100_000}})
    }

    /// A local stand-in for the Spotify Web API: it answers player reads from
    /// what the test sets and records every request.
    #[derive(Default)]
    struct Spotify {
        player: Option<Value>,
        queue: Vec<Value>,
        devices: Option<Vec<Value>>,
        device_responses: VecDeque<Result<Vec<Value>, u16>>,
        failures: std::collections::VecDeque<u16>,
        write_failures: std::collections::VecDeque<u16>,
        write_acknowledgement: Option<String>,
        queue_failures: std::collections::VecDeque<u16>,
        log: Vec<(String, String, Option<Value>)>,
    }

    impl Spotify {
        /// Requests other than reads, as `METHOD path?query`.
        fn writes(&self) -> Vec<String> {
            self.log.iter().filter(|(method, ..)| method != "GET").map(|(method, path, _)| format!("{method} {path}")).collect()
        }
        fn last_play(&self) -> Option<Value> {
            self.log.iter().rev().find(|(method, path, _)| method == "PUT" && path.starts_with("me/player/play?")).and_then(|(.., body)| body.clone())
        }
        fn reads_of(&self, wanted: &str) -> usize {
            self.log.iter().filter(|(method, path, _)| method == "GET" && path.split('?').next() == Some(wanted)).count()
        }
    }

    /// The engine's queue semantics, sequential only, without audio.
    struct FakeEngine {
        rows: Vec<Track>,
        current: Option<usize>,
        repeat: String,
        revision: u64,
        playing: bool,
        position_ms: u32,
        volume: u8,
        ops: Vec<String>,
        excluded: HashSet<String>,
        repeat_current_on_eof: bool,
        suspended_playlist: Option<(Vec<Track>, usize, u32)>,
    }

    impl FakeEngine {
        fn upcoming(&self) -> Vec<usize> {
            if self.repeat_current_on_eof {
                return Vec::new();
            }
            let eligible = |row: &usize| !self.rows[*row].unavailable && !self.excluded.contains(&self.rows[*row].id);
            let Some(current) = self.current else { return (0..self.rows.len()).filter(eligible).collect(); };
            let mut upcoming: Vec<usize> = (current + 1..self.rows.len()).filter(eligible).collect();
            if self.repeat == "context" { upcoming.extend((0..=current).filter(eligible)); }
            upcoming
        }
        fn state(&self) -> PlaybackState {
            PlaybackState { queue: self.rows.as_slice().into(), current_index: self.current, queue_revision: self.revision, repeat: self.repeat.clone(),
                upcoming: self.upcoming().into(), playing: self.playing, position_ms: self.position_ms, auth_state: "ready".into(), ready: true,
                current_uri: self.current.map(|row| self.rows[row].uri.clone()).unwrap_or_default(),
                context: self.current.map(|row| self.rows[row].context.clone()).unwrap_or_default(),
                duration_ms: 100_000, volume: self.volume, ..PlaybackState::default() }
        }
        fn view(&self) -> EngineView {
            EngineView { state: Some(self.state()), upcoming: self.upcoming(),
                repeat_current_on_eof: self.repeat_current_on_eof }
        }
        fn apply(&mut self, op: Option<EngineOp<'_>>) -> EngineView {
            let Some(op) = op else { return self.view(); };
            match op {
                EngineOp::Cursor { index, position_ms, .. } => {
                    self.ops.push(format!("cursor {index} {position_ms}"));
                    self.current = Some(index);
                    self.position_ms = position_ms;
                    return self.view();
                }
                EngineOp::SelectPausedRow(index) => {
                    self.current = Some(index);
                    self.position_ms = 0;
                    return self.view();
                }
                EngineOp::Restore { queue, index, position_ms, .. } => {
                    self.ops.push(format!("restore {index} {position_ms}"));
                    self.rows = queue.to_vec();
                    self.current = (!queue.is_empty()).then_some(index);
                    self.position_ms = position_ms;
                }
                EngineOp::Add(track, _) => { self.ops.push(format!("add {}", track.id)); self.rows.push(track.clone()); }
                EngineOp::AddBatch(tracks, _) => { self.ops.push("add batch".into()); self.rows.extend_from_slice(tracks); }
                EngineOp::PlayNext(track, _, after_index, at) => {
                    self.ops.push(format!("play_next {} at {at}", track.id));
                    let pos = after_index.or(self.current).map_or(0, |row| row.saturating_add(1).min(self.rows.len()));
                    self.rows.insert(pos, track.clone());
                    if let Some(current) = self.current {
                        if pos <= current {
                            self.current = Some(current + 1);
                        }
                    }
                }
                EngineOp::Remove(row) => {
                    self.ops.push(format!("remove {row}"));
                    self.rows.remove(row);
                    self.current = self.current.and_then(|current| match Remap::Remove(row).apply(current) {
                        Some(current) => Some(current),
                        None => (!self.rows.is_empty()).then(|| row.min(self.rows.len() - 1)),
                    });
                }
                EngineOp::Move(from, to) => {
                    self.ops.push(format!("move {from} {to}"));
                    let track = self.rows.remove(from);
                    self.rows.insert(to, track);
                    self.current = self.current.map(|current| Remap::Move(from, to).apply(current).unwrap());
                }
                EngineOp::Shuffle(enabled) => self.ops.push(format!("shuffle {enabled}")),
                EngineOp::Repeat(mode) => { self.ops.push(format!("repeat {mode}")); self.repeat = mode.into(); }
                EngineOp::PlayOnlyTrack(track, _) => {
                    self.ops.push(format!("only {}", track.id));
                    let rows = std::mem::replace(&mut self.rows, vec![track.clone()]);
                    if let Some(current) = self.current.filter(|&row| rows[row].context.starts_with("playlist:")) {
                        self.suspended_playlist = Some((rows, current, self.position_ms));
                    }
                    self.current = Some(0);
                    self.position_ms = 0;
                }
                EngineOp::ResumePlaylistQueue(id, _) => {
                    self.ops.push(format!("resume {id}"));
                    if let Some((rows, current, position)) = self.suspended_playlist.take() {
                        self.rows = rows;
                        self.current = Some(current);
                        self.position_ms = position;
                    } else {
                        self.position_ms = 12_000;
                    }
                }
            }
            self.revision += 1;
            self.view()
        }
    }

    struct TestHost {
        spotify: Arc<Mutex<Spotify>>,
        engine: Mutex<FakeEngine>,
        local_shown: Mutex<u32>,
        events: Mutex<Vec<Value>>,
        discovery: Mutex<Result<Vec<ConnectDevice>, String>>,
        discoveries: Mutex<usize>,
        activation: Mutex<Result<(), String>>,
        activations: Mutex<Vec<String>>,
        device_read_state: Mutex<Vec<(bool, usize)>>,
        soloist_logged_in: Mutex<Result<(), String>>,
        soloist_is_active: AtomicBool,
        soloist_confirmed: AtomicBool,
        soloist_activation: Mutex<Result<bool, String>>,
        soloist_commands: Mutex<Vec<SoloistCommand>>,
        soloist_session: AtomicU64,
        soloist_recoveries: Mutex<Vec<String>>,
        history_events: Mutex<Vec<HistoryEvent>>,
        snapshot_error: Mutex<Option<String>>,
        engine_observer: Mutex<Option<Arc<Core>>>,
    }

    impl Host for TestHost {
        async fn spotify(&self, method: Method, path: String, body: Option<Value>) -> Result<Option<Value>, String> {
            let (status, answer) = {
                let mut spotify = self.spotify.lock();
                spotify.log.push((method.to_string(), path.clone(), body));
                match (method.as_str(), path.split('?').next().unwrap()) {
                    ("GET", "me/player") => match spotify.failures.pop_front() {
                        Some(status) => (status, None),
                        None => spotify.player.clone().map_or((204, None), |player| (200, Some(player))),
                    },
                    ("GET", "me/player/devices") => match spotify.device_responses.pop_front() {
                        Some(Ok(devices)) => (200, Some(json!({"devices": devices}))),
                        Some(Err(status)) => (status, None),
                        None => (200, Some(json!({"devices": spotify.devices.clone().unwrap_or_else(|| vec![device()])}))),
                    },
                    ("GET", "me/player/queue") => match spotify.queue_failures.pop_front() {
                        Some(status) => (status, None),
                        None => (200, Some(json!({"queue": spotify.queue}))),
                    },
                    _ => (
                        spotify.write_failures.pop_front().unwrap_or(if spotify.write_acknowledgement.is_some() { 200 } else { 204 }),
                        None,
                    ),
                }
            };
            let status = reqwest::StatusCode::from_u16(status).unwrap();
            if !status.is_success() {
                return Err(personal_api::spotify_error(status));
            }
            Ok(if method == Method::GET { answer } else { None })
        }
        async fn cloud_devices(&self) -> Result<Vec<Device>, String> {
            self.device_read_state.lock().push((self.engine.lock().playing, self.spotify.lock().writes().len()));
            let response = self.spotify(Method::GET, "me/player/devices".into(), None).await?.unwrap_or_default();
            serde_json::from_value(response["devices"].clone()).map_err(|_| "Spotify returned an invalid devices response".into())
        }
        async fn discover_connect_devices(&self) -> Result<Vec<ConnectDevice>, String> {
            *self.discoveries.lock() += 1;
            // Move rather than requiring the protocol DTO to implement Clone.
            std::mem::replace(&mut *self.discovery.lock(), Ok(Vec::new()))
        }
        async fn activate_connect_device(&self, device_id: &str) -> Result<(), String> {
            self.activations.lock().push(device_id.into());
            self.activation.lock().clone()
        }
        async fn engine(&self, op: Option<EngineOp<'_>>) -> Result<EngineView, String> {
            if op.is_none() {
                if let Some(error) = self.snapshot_error.lock().take() {
                    return Err(error);
                }
            }
            if let Some(EngineOp::Cursor { index, .. }) = &op {
                if *index >= self.engine.lock().rows.len() {
                    return Err(format!("queue index {index} is out of range"));
                }
            }
            let view = self.engine.lock().apply(op);
            if let Some(core) = self.engine_observer.lock().as_ref() {
                core.on_engine_state(self, view.state.as_ref().unwrap(), false);
            }
            Ok(view)
        }
        async fn exclusions(&self, _context: &str) -> Result<Vec<String>, String> { Ok(self.engine.lock().excluded.iter().cloned().collect()) }
        async fn pause_engine(&self) -> Result<(), String> {
            let mut engine = self.engine.lock();
            if engine.current.is_none() {
                return Err("the queue has no current track".into());
            }
            engine.playing = false;
            Ok(())
        }
        async fn save_soloist_cursor(&self, index: usize, position_ms: u32) -> Result<(), String> {
            self.engine.lock().apply(Some(EngineOp::Cursor { index, position_ms, preserve_playlist: true }));
            Ok(())
        }
        async fn local(&self, action: Action) -> Result<(), String> {
            if matches!(action, Action::Play) {
                self.engine.lock().playing = true;
            }
            Ok(())
        }
        async fn playlist_row(
            &self,
            selection: PlaylistRows<Vec<Track>>,
            index: usize,
            _: &str,
            output: &str,
            _: PlaylistRowStart,
        ) -> Result<Option<PlayedPlaylistRow>, String> {
            let mut engine = self.engine.lock();
            match selection {
                PlaylistRows::Rows(rows) => { engine.rows = rows; engine.revision += 1; }
                PlaylistRows::Reuse(receipt) if receipt.revision != engine.revision || receipt.install != output => return Ok(None),
                PlaylistRows::Reuse(_) => {}
            }
            engine.current = Some(index);
            engine.position_ms = 0;
            engine.playing = output.is_empty();
            Ok(Some(PlayedPlaylistRow {
                receipt: Some(QueueReceipt { revision: engine.revision, install: output.into() }),
                queue_revision: engine.revision,
            }))
        }
        fn local_state(&self) -> PlaybackState { self.engine.lock().state() }
        fn publish_local(&self) { *self.local_shown.lock() += 1; }
        fn emit<S: Serialize + Clone>(&self, event: &str, payload: S) {
            if event == "state" { self.events.lock().push(serde_json::to_value(payload).unwrap()); }
        }
        fn media(&self, _state: &PlaybackState) {}
        fn media_position(&self, _position_ms: u32) {}
        fn soloist_logged_in(&self) -> Result<(), String> { self.soloist_logged_in.lock().clone() }
        async fn open_import(&self, _: String, _: u32, _: u8, _: Arc<Notify>) -> Result<FilePlayback, String> {
            Ok(FilePlayback::silent())
        }
        fn soloist_is_active(&self) -> bool { self.soloist_is_active.load(Ordering::Relaxed) }
        async fn soloist_device_id(&self) -> Option<String> { Some("local-soloist".into()) }
        async fn soloist_confirm_active(&self, session_id: u64) -> Result<bool, String> {
            if session_id != self.soloist_session_id() { return Err(RELEASED.into()); }
            let active = self.soloist_confirmed.load(Ordering::Relaxed);
            self.soloist_is_active.store(active, Ordering::Relaxed);
            Ok(active)
        }
        async fn soloist_activate(&self, session_id: u64) -> Result<bool, String> {
            self.soloist_send(session_id, SoloistCommand::Activate).await?;
            let confirmed = self.soloist_activation.lock().clone()?;
            self.soloist_is_active.store(confirmed, Ordering::Relaxed);
            Ok(confirmed)
        }
        fn soloist_session_id(&self) -> u64 { self.soloist_session.load(Ordering::Relaxed) }
        async fn soloist_send(&self, session_id: u64, cmd: SoloistCommand) -> Result<(), String> {
            if session_id != self.soloist_session_id() {
                return Err("Soloist disconnected".into());
            }
            self.soloist_commands.lock().push(cmd);
            Ok(())
        }
        fn soloist_set_initial_volume(&self, _percent: u8) {}
        async fn set_engine_volume(&self, percent: u8) -> Result<(), String> {
            self.engine.lock().volume = percent;
            Ok(())
        }
        fn history(&self, event: HistoryEvent) {
            self.history_events.lock().push(event);
        }
        fn recover_soloist(&self, reason: &str) {
            self.soloist_recoveries.lock().push(reason.to_owned());
        }
    }

    async fn fixture(rows: usize, playing: bool) -> (Core, TestHost) {
        let spotify = Arc::new(Mutex::new(Spotify::default()));
        let engine = FakeEngine { rows: (0..rows).map(|row| track(&format!("t{row}"))).collect(),
            current: (rows > 0).then_some(0), repeat: "off".into(), revision: 1, playing, position_ms: 0,
            volume: 50, ops: Vec::new(), excluded: HashSet::new(), repeat_current_on_eof: false,
            suspended_playlist: None };
        let host = TestHost { spotify, engine: Mutex::new(engine),
            local_shown: Mutex::new(0), events: Mutex::new(Vec::new()), discovery: Mutex::new(Ok(Vec::new())),
            discoveries: Mutex::new(0), activation: Mutex::new(Err("Receiver was not discovered; refresh devices".into())),
            activations: Mutex::new(Vec::new()), device_read_state: Mutex::new(Vec::new()),
            soloist_logged_in: Mutex::new(Ok(())), soloist_is_active: AtomicBool::new(true),
            soloist_activation: Mutex::new(Ok(true)),
            soloist_confirmed: AtomicBool::new(true),
            soloist_commands: Mutex::new(Vec::new()),
            soloist_session: AtomicU64::new(0), soloist_recoveries: Mutex::new(Vec::new()),
            history_events: Mutex::new(Vec::new()),
            snapshot_error: Mutex::new(None), engine_observer: Mutex::new(None) };
        (Core::default(), host)
    }

    fn receiver() -> ConnectDevice {
        ConnectDevice { id: "receiver".into(), name: "Living room".into(), kind: "AVR".into() }
    }

    fn cloud_receiver() -> Value {
        let mut receiver = device();
        receiver["id"] = json!("receiver");
        receiver["name"] = json!("Living room");
        receiver["type"] = json!("AVR");
        receiver
    }

    #[test]
    fn local_discovery_merges_by_id_without_overriding_cloud_capabilities() {
        let mut cloud = cloud_receiver();
        cloud["is_restricted"] = json!(true);
        cloud["volume_percent"] = json!(71);
        cloud["name"] = json!("Cloud name");
        let devices = vec![serde_json::from_value(cloud.clone()).unwrap(), serde_json::from_value(cloud.clone()).unwrap()];
        let result = merge_devices(devices, Ok(vec![receiver(), receiver(),
            ConnectDevice { id: "other".into(), name: "Kitchen".into(), kind: "Speaker".into() }]), None);
        assert_eq!(result.devices.len(), 2);
        assert_eq!(serde_json::to_value(&result.devices[0]).unwrap(), cloud);
        assert_eq!(result.devices[1].id.as_deref(), Some("other"));
        assert_eq!(result.devices[1].volume_percent, None);
        assert!(!result.devices[1].supports_volume);
        assert!(result.discovery_error.is_none());
    }

    #[tokio::test]
    async fn connect_discovery_maps_soloist_by_id_and_observes_the_phone_without_taking_over() {
        let (core, host) = fixture(2, false).await;
        host.soloist_is_active.store(false, Ordering::Relaxed);
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        let mut local = device();
        local["id"] = json!("local-soloist");
        local["is_active"] = json!(false);
        let mut phone = device(); // Same name, different ID.
        host.spotify.lock().devices = Some(vec![local.clone(), phone.clone()]);
        let result = core.devices(&host, true).await.unwrap();
        assert_eq!(*host.discoveries.lock(), 0);
        assert_eq!(result.devices.len(), 1);
        assert_eq!(result.devices[0].id.as_deref(), Some("phone"));
        assert!(result.devices[0].is_active && !result.this_computer_active);
        assert!(core.remote.lock().is_none());
        assert!(!core.snapshot().unwrap().playing);

        local["is_active"] = json!(true);
        phone["is_active"] = json!(false);
        host.spotify.lock().devices = Some(vec![local, phone]);
        *host.discovery.lock() = Ok(vec![ConnectDevice { id: "local-soloist".into(), ..receiver() }, receiver()]);
        let result = core.devices(&host, false).await.unwrap();
        assert!(result.this_computer_active);
        assert_eq!(result.lan_ids, ["receiver"]);
        assert_eq!(result.devices.len(), 2);
        assert!(result.devices.iter().all(|d| !d.is_active));
        assert!(host.spotify.lock().writes().is_empty());
        assert!(host.soloist_commands.lock().is_empty());
    }

    #[tokio::test]
    async fn builtin_handback_only_pauses_a_playing_device_by_id() {
        let (core, host) = fixture(2, false).await;
        for playing in [false, true] {
            host.spotify.lock().player = Some(reading("spotify:track:phone", playing, 7_000));
            core.select(&host, None).await.unwrap();
            assert_eq!(host.spotify.lock().writes().len(), usize::from(playing));
        }
        assert_eq!(host.spotify.lock().writes(), ["PUT me/player/pause?device_id=phone"]);
        assert!(!host.engine.lock().playing);
    }

    #[tokio::test]
    async fn discovery_keeps_cloud_devices_and_exposes_lan_errors() {
        let (core, host) = fixture(2, true).await;
        *host.discovery.lock() = Err("Local network access denied".into());
        let result = core.devices(&host, false).await.unwrap();
        assert_eq!(result.devices.len(), 1);
        assert_eq!(result.devices[0].id.as_deref(), Some("phone"));
        assert_eq!(result.discovery_error.as_deref(), Some("Local network access denied"));
        assert_eq!(*host.discoveries.lock(), 1);
        assert!(host.engine.lock().playing);
        assert!(host.spotify.lock().writes().is_empty());
    }

    #[tokio::test]
    async fn disabled_or_unauthorized_devices_never_discover_or_activate() {
        for disabled in [false, true] {
            let (core, host) = fixture(2, true).await;
            if disabled { core.enabled.store(false, Ordering::Relaxed); }
            host.spotify.lock().device_responses.extend([Err(403), Err(403)]);
            assert!(core.devices(&host, false).await.is_err());
            assert!(core.select(&host, Some("receiver".into())).await.is_err());
            assert_eq!(*host.discoveries.lock(), 0);
            assert!(host.activations.lock().is_empty());
            assert!(host.engine.lock().playing);
            assert!(host.spotify.lock().writes().is_empty());
            if disabled { assert!(host.spotify.lock().log.is_empty()); }
        }
    }

    #[tokio::test]
    async fn local_only_receiver_activates_then_waits_for_cloud_before_queue_transfer() {
        let (core, host) = fixture(3, true).await;
        *host.activation.lock() = Ok(());
        host.spotify.lock().device_responses.extend([Ok(vec![]), Ok(vec![]), Ok(vec![cloud_receiver()])]);
        core.select(&host, Some("receiver".into())).await.unwrap();
        assert_eq!(&*host.activations.lock(), &["receiver"]);
        assert_eq!(&*host.device_read_state.lock(), &[(true, 0), (true, 0), (true, 0)],
            "local playback and all transfers must wait for cloud visibility");
        assert!(!host.engine.lock().playing);
        assert_eq!(core.snapshot().unwrap().output_device_id, "receiver");
        assert_eq!(core.snapshot().unwrap().volume, 35);
        let spotify = host.spotify.lock();
        assert_eq!(spotify.reads_of("me/player/devices"), 3);
        let play = spotify.last_play().unwrap();
        assert_eq!(uris(&play), ["spotify:track:t0", "spotify:track:t1", "spotify:track:t2"]);
        assert_eq!(spotify.writes()[0], "PUT me/player");
    }

    #[tokio::test]
    async fn activation_failure_preserves_local_playback_without_transfer() {
        let (core, host) = fixture(2, true).await;
        *host.activation.lock() = Err("Receiver refused activation".into());
        let error = core.select(&host, Some("receiver".into())).await.unwrap_err();
        assert!(error.contains("Receiver refused activation"));
        assert_eq!(&*host.activations.lock(), &["receiver"]);
        assert!(host.engine.lock().playing);
        assert!(host.spotify.lock().writes().is_empty());
        assert!(core.snapshot().is_none());
    }

    #[tokio::test]
    async fn activation_visibility_authorization_failure_does_not_pause_or_transfer() {
        let (core, host) = fixture(2, true).await;
        *host.activation.lock() = Ok(());
        host.spotify.lock().device_responses.extend([Ok(vec![]), Err(403)]);
        let error = core.select(&host, Some("receiver".into())).await.unwrap_err();
        assert_eq!(error, personal_api::spotify_error(reqwest::StatusCode::FORBIDDEN));
        assert!(host.engine.lock().playing);
        assert!(host.spotify.lock().writes().is_empty());
        assert!(core.snapshot().is_none());
    }

    #[tokio::test]
    async fn activation_visibility_deadline_preserves_local_playback() {
        let (core, host) = fixture(2, true).await;
        *host.activation.lock() = Ok(());
        let error = core.select(&host, Some("receiver".into())).await.unwrap_err();
        assert!(error.contains("did not become available"));
        assert_eq!(&*host.activations.lock(), &["receiver"]);
        assert!(host.engine.lock().playing);
        assert!(host.spotify.lock().writes().is_empty());
        assert!(core.snapshot().is_none());
    }

    #[tokio::test]
    async fn cloud_devices_skip_activation_and_keep_restrictions() {
        for restricted in [false, true] {
            let (core, host) = fixture(2, true).await;
            let mut target = cloud_receiver();
            target["is_restricted"] = json!(restricted);
            host.spotify.lock().devices = Some(vec![target]);
            let result = core.select(&host, Some("receiver".into())).await;
            assert_eq!(result.is_err(), restricted);
            assert!(host.activations.lock().is_empty());
            assert_eq!(*host.discoveries.lock(), 0);
            if restricted {
                assert!(host.engine.lock().playing);
                assert!(host.spotify.lock().writes().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn timer_guard_blocks_late_pauses_and_routes_expiry_to_connect() {
        let (core, host) = owned(3).await;
        host.spotify.lock().log.clear();
        core.run_if(&host, Action::Pause, || false).await.unwrap();
        assert!(host.spotify.lock().writes().is_empty());
        assert!(core.snapshot().unwrap().playing);
        core.run_if(&host, Action::Pause, || true).await.unwrap();
        assert!(!core.snapshot().unwrap().playing);
        assert_eq!(host.spotify.lock().writes().len(), 1);
    }

    #[tokio::test]
    async fn failed_receiver_activation_preserves_selected_output_and_queue() {
        let (core, host) = owned(3).await;
        host.spotify.lock().log.clear();
        let before = core.snapshot().unwrap();
        assert!(core.select(&host, Some("receiver".into())).await.is_err());
        let after = core.snapshot().unwrap();
        assert_eq!(after.output_device_id, before.output_device_id);
        assert_eq!(after.current_index, before.current_index);
        assert_eq!(after.playing, before.playing);
        assert!(host.spotify.lock().writes().is_empty());
    }

    #[tokio::test]
    async fn taking_over_phone_playback_accepts_opaque_success_acknowledgements_and_starts_our_queue() {
        let (core, host) = fixture(3, true).await;
        {
            let mut spotify = host.spotify.lock();
            spotify.player = Some(reading("spotify:track:phone-started", true, 9000));
            spotify.write_acknowledgement = Some("opaque-player-acknowledgment".into());
        }
        core.select(&host, Some("phone".into())).await.unwrap();
        let state = core.snapshot().unwrap();
        assert!(state.error.is_empty());
        assert!(state.playing);
        assert!(!host.engine.lock().playing);
        let play = host.spotify.lock().last_play().unwrap();
        assert_eq!(uris(&play), ["spotify:track:t0", "spotify:track:t1", "spotify:track:t2"]);
        core.run(&host, Action::Pause).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        assert!(core.snapshot().unwrap().playing);
    }

    #[tokio::test]
    async fn selecting_paused_outputs_seeds_actual_device_volume_without_polling_or_commands() {
        for playing in [false, true] {
            for (volume, supported) in [(Some(35), true), (None, true), (None, false), (Some(0), true), (Some(35), false)] {
                let (core, host) = fixture(2, playing).await;
                host.engine.lock().volume = 80;
                let mut target = device();
                target["volume_percent"] = json!(volume);
                target["supports_volume"] = json!(supported);
                host.spotify.lock().devices = Some(vec![target.clone()]);
                core.select(&host, Some("phone".into())).await.unwrap();
                assert_eq!(core.snapshot().unwrap().volume, volume.unwrap_or(80));
                assert_eq!(remote(&core, |remote| remote.supports_volume), supported);
                if playing { core.run(&host, Action::Pause).await.unwrap(); }
                // Different output, including a Prepared queue that will never
                // poll player state until explicit Play.
                remote(&core, |remote| remote.state.volume = 80);
                target["id"] = json!("other");
                target["name"] = json!("Other");
                host.spotify.lock().devices = Some(vec![target]);
                host.spotify.lock().log.clear();
                core.select(&host, Some("other".into())).await.unwrap();
                let state = core.snapshot().unwrap();
                assert_eq!(state.output_device_id, "other");
                assert_eq!(state.volume, volume.unwrap_or(80));
                assert!(!state.playing);
                assert_eq!(remote(&core, |remote| remote.supports_volume), supported);
                assert_eq!(host.spotify.lock().writes(), ["PUT me/player"]);
                assert_eq!(host.spotify.lock().reads_of("me/player"), 0);
                if !supported {
                    assert!(core.run(&host, Action::Volume(70)).await.is_err());
                    assert_eq!(core.snapshot().unwrap().volume, volume.unwrap_or(80));
                    assert_eq!(host.spotify.lock().writes(), ["PUT me/player"]);
                }
            }
        }
    }

    async fn duplicate_window() -> (Core, TestHost) {
        let (core, host) = fixture(4, true).await;
        host.engine.lock().rows = vec![track("a"), track("a"), track("a"), track("b")];
        core.select(&host, Some("phone".into())).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:a", true, 1000));
        core.sync(&host).await.unwrap();
        host.spotify.lock().log.clear();
        (core, host)
    }

    #[tokio::test]
    async fn duplicate_occurrences_only_advance_on_observed_reset_not_near_end_or_repeated_reset() {
        let (core, host) = duplicate_window().await;
        for (uri, progress, expected) in [
            ("a", 99_000, 0), ("a", 99_000, 0), ("a", 0, 1), ("a", 0, 1),
            ("a", 99_000, 1), ("a", 99_000, 1), ("a", 500, 2), ("a", 500, 2),
            ("b", 500, 3),
        ] {
            host.spotify.lock().player = Some(reading(&format!("spotify:track:{uri}"), true, progress));
            core.sync(&host).await.unwrap();
            assert_eq!(core.snapshot().unwrap().current_index, Some(expected));
            assert_eq!(host.engine.lock().current, Some(expected));
        }
        assert!(host.spotify.lock().writes().is_empty(), "observed transitions must not restart the window");
        assert_eq!(host.spotify.lock().reads_of("me/player/queue"), 0);
    }

    #[tokio::test]
    async fn sparse_or_missing_progress_and_command_confirmation_cannot_skip_another_duplicate() {
        let (core, host) = duplicate_window().await;
        remote(&core, |remote| remote.anchored -= Duration::from_secs(120));
        host.spotify.lock().player = Some(reading("spotify:track:a", true, 2000));
        core.sync(&host).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_index, Some(0), "projected end is not an observed reset");
        host.spotify.lock().player.as_mut().unwrap()["progress_ms"] = Value::Null;
        host.spotify.lock().player.as_mut().unwrap()["item"]["duration_ms"] = Value::Null;
        core.sync(&host).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_index, Some(0), "missing progress is not zero");
        host.spotify.lock().player = Some(reading("spotify:track:a", true, 99_000));
        core.sync(&host).await.unwrap();
        core.run(&host, Action::Next).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        // The old near-end reading is still pending; the reset confirms the
        // command's already-applied occurrence exactly once.
        core.sync(&host).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        host.spotify.lock().player = Some(reading("spotify:track:a", true, 0));
        core.sync(&host).await.unwrap();
        core.sync(&host).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        assert_eq!(host.spotify.lock().writes(), ["POST me/player/next?device_id=phone"]);
    }

    #[tokio::test]
    async fn removing_a_paused_current_row_stays_staged_until_explicit_or_device_resume() {
        for device_resume in [false, true] {
            let (core, host) = owned(3).await;
            core.run(&host, Action::Pause).await.unwrap();
            host.spotify.lock().player = Some(reading("spotify:track:t0", false, 1000));
            core.sync(&host).await.unwrap();
            host.spotify.lock().log.clear();
            core.run(&host, Action::Remove(0)).await.unwrap();
            for _ in 0..3 { core.sync(&host).await.unwrap(); }
            let state = core.snapshot().unwrap();
            assert!(!state.playing);
            assert_eq!(state.current_uri, "spotify:track:t1");
            assert_eq!(state.current_index, Some(0));
            assert_eq!(state.position_ms, 0);
            assert!(host.spotify.lock().writes().is_empty());
            if device_resume {
                host.spotify.lock().player = Some(reading("spotify:track:t0", true, 1000));
                core.sync(&host).await.unwrap();
            } else {
                core.run(&host, Action::Play).await.unwrap();
            }
            assert_eq!(uris(&host.spotify.lock().last_play().unwrap()), ["spotify:track:t1", "spotify:track:t2"]);
            assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:t1");
        }
    }

    #[tokio::test]
    async fn a_failed_replacement_retains_intent_without_relabeling_the_old_window() {
        let (core, host) = owned(2).await;
        host.spotify.lock().write_failures.extend([502, 502]);
        assert!(core.run(&host, Action::Queue(vec![track("new0"), track("new1")], 0, String::new(), false, false)).await.is_err());
        core.reconcile(&host).await;
        let state = core.snapshot().unwrap();
        assert_eq!(state.current_uri, "spotify:track:new0");
        assert!(!state.playing);
        assert!(!state.error.is_empty());
        remote(&core, |remote| {
            assert!(remote.start_intent.is_some());
            assert!(remote.polling);
            let Mode::Owned(window) = &remote.mode else { panic!("lost applied window"); };
            assert_eq!(window.uris, ["spotify:track:t0", "spotify:track:t1"]);
            assert_eq!(window.rows, [None, None]);
        });
        assert_eq!(host.spotify.lock().reads_of("me/player"), 0);
        core.reconcile(&host).await;
        assert_eq!(uris(&host.spotify.lock().last_play().unwrap()), ["spotify:track:new0", "spotify:track:new1"]);
        host.spotify.lock().player = Some(reading("spotify:track:new0", true, 200));
        core.sync(&host).await.unwrap();
        assert!(core.snapshot().unwrap().playing);
        assert!(core.snapshot().unwrap().error.is_empty());
        assert!(!remote(&core, |remote| remote.start_intent.is_some()));
        assert_eq!(remote(&core, |remote| remote.failures), 0);
    }

    #[tokio::test]
    async fn clearing_a_failed_replacement_stops_the_old_session_and_cancels_retry() {
        let (core, host) = owned(2).await;
        host.spotify.lock().write_failures.push_back(502);
        assert!(core.run(&host, Action::Queue(vec![track("new")], 0, String::new(), false, false)).await.is_err());
        assert!(!core.snapshot().unwrap().playing);
        host.spotify.lock().log.clear();
        core.run(&host, Action::Queue(Vec::new(), 0, String::new(), false, false)).await.unwrap();
        core.reconcile(&host).await;
        assert_eq!(host.spotify.lock().writes(), ["PUT me/player/pause?device_id=phone"]);
        assert!(core.snapshot().unwrap().queue.is_empty());
        assert!(!remote(&core, |remote| remote.polling || remote.start_intent.is_some()));
        assert!(host.engine.lock().rows.is_empty());
        assert!(!host.engine.lock().playing);
    }

    #[tokio::test]
    async fn a_failed_start_follows_occurrences_through_edits_and_seek_but_pause_cancels_it() {
        let (core, host) = owned(3).await;
        host.spotify.lock().write_failures.push_back(502);
        assert!(core.run(&host, Action::Index(1)).await.is_err());
        core.run(&host, Action::Move(1, 2)).await.unwrap();
        core.run(&host, Action::Seek(4321)).await.unwrap();
        core.reconcile(&host).await;
        let play = host.spotify.lock().last_play().unwrap();
        assert_eq!(uris(&play), ["spotify:track:t1"]);
        assert_eq!(play["position_ms"], 4321);

        host.spotify.lock().write_failures.push_back(502);
        assert!(core.run(&host, Action::Index(0)).await.is_err());
        core.run(&host, Action::Pause).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:t1", false, 4321));
        host.spotify.lock().log.clear();
        core.sync(&host).await.unwrap();
        assert!(!core.snapshot().unwrap().playing);
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:t0");
        assert!(host.spotify.lock().writes().is_empty());
        assert!(!remote(&core, |remote| remote.start_intent.is_some()));
    }

    #[tokio::test]
    async fn eligibility_changes_replace_playing_order_but_stage_paused_order() {
        for paused in [false, true] {
            let (core, host) = owned(3).await;
            if paused {
                core.run(&host, Action::Pause).await.unwrap();
                host.spotify.lock().player = Some(reading("spotify:track:t0", false, 4321));
                core.sync(&host).await.unwrap();
            } else {
                remote(&core, |remote| remote.state.position_ms = 4321);
            }
            host.spotify.lock().log.clear();
            host.engine.lock().excluded.insert("t1".into());
            core.eligibility_changed(&host).await;
            let state = core.snapshot().unwrap();
            assert_eq!(state.current_uri, "spotify:track:t0");
            assert_eq!(state.playing, !paused);
            assert_eq!(state.upcoming.as_ref(), [2]);
            if paused {
                assert_eq!(state.position_ms, 4321);
                assert!(host.spotify.lock().writes().is_empty());
                core.run(&host, Action::Play).await.unwrap();
            }
            let play = host.spotify.lock().last_play().unwrap();
            assert_eq!(uris(&play), ["spotify:track:t0", "spotify:track:t2"]);
            assert!((4321..5321).contains(&play["position_ms"].as_u64().unwrap()));
            host.spotify.lock().log.clear();
            core.run(&host, Action::Next).await.unwrap();
            assert_eq!(host.spotify.lock().writes(), ["POST me/player/next?device_id=phone"]);
            assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:t2");
        }
    }

    #[tokio::test]
    async fn volume_and_native_previous_do_not_replace_the_window_and_local_return_is_paused() {
        let (core, host) = owned(3).await;
        core.run(&host, Action::Volume(73)).await.unwrap();
        assert_eq!(core.snapshot().unwrap().volume, 73);
        assert_eq!(host.spotify.lock().writes(), ["PUT me/player/volume?device_id=phone&volume_percent=73"]);
        core.run(&host, Action::Next).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:t1", true, 100));
        core.sync(&host).await.unwrap();
        host.spotify.lock().log.clear();
        core.run(&host, Action::Previous).await.unwrap();
        assert_eq!(host.spotify.lock().writes(), ["POST me/player/previous?device_id=phone"]);
        assert_eq!(core.snapshot().unwrap().current_index, Some(0));
        core.select(&host, None).await.unwrap();
        assert!(!host.engine.lock().playing);
        assert_eq!(host.engine.lock().current, Some(0));
        assert!(core.snapshot().is_none());
    }

    #[test]
    fn a_visible_window_reads_regularly_and_a_hidden_one_only_at_an_owned_track_end() {
        let window = Window { rows: vec![Some(0)], uris: vec!["spotify:track:t0".into()], at: 0, stale: false, expired: false };
        let mut remote = Remote::new(PlaybackState { playing: true, position_ms: 20000, duration_ms: 100000, ..PlaybackState::default() }, true);
        remote.mode = Mode::Owned(window);
        assert_eq!(reconcile_delay(&remote, true), Some(VISIBLE_POLL));
        let hidden = reconcile_delay(&remote, false).unwrap();
        assert!((Duration::from_millis(80_000)..=Duration::from_millis(80_750)).contains(&hidden), "only the track end: {hidden:?}");
        remote.state.position_ms = 99000;
        assert!(reconcile_delay(&remote, true).unwrap() <= Duration::from_millis(1750));
        assert!(reconcile_delay(&remote, false).unwrap() <= Duration::from_millis(1750));

        remote.state.playing = false;
        assert_eq!(reconcile_delay(&remote, true), Some(VISIBLE_POLL), "paused, but looked at");
        assert_eq!(reconcile_delay(&remote, false), None, "hidden and paused does no work");
        remote.mode = Mode::Foreign;
        remote.state.playing = true;
        assert_eq!(reconcile_delay(&remote, false), None, "the phone's own session is not watched while hidden");
        assert!(reconcile_delay(&remote, true).unwrap() <= VISIBLE_POLL);

        remote.refresh = true;
        assert_eq!(reconcile_delay(&remote, false), Some(Duration::ZERO));
        remote.expect(None, Some(true));
        assert_eq!(reconcile_delay(&remote, false), Some(Duration::from_millis(750)), "a command is confirmed even while hidden");
        remote.pending.as_mut().unwrap().retries = 100;
        assert_eq!(reconcile_delay(&remote, false), Some(Duration::from_secs(6)));
    }

    #[tokio::test]
    async fn failed_window_write_retains_additions_and_reconciles_without_resetting_position() {
        let (core, host) = owned(2).await;
        host.spotify.lock().write_failures.push_back(502);
        assert!(core.run(&host, Action::Add(track("added"), String::new())).await.is_err());
        assert_eq!(host.engine.lock().rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["t0", "t1", "added"]);
        remote(&core, |remote| {
            assert_eq!(remote.kind(), Kind::Owned);
            assert!(matches!(&remote.mode, Mode::Owned(window) if window.stale));
            assert_eq!(remote.state.current_index, Some(0));
        });
        core.reconcile(&host).await;
        let play = host.spotify.lock().last_play().unwrap();
        assert_eq!(uris(&play), ["spotify:track:t0", "spotify:track:t1", "spotify:track:added"]);
        assert!(play["position_ms"].as_u64().unwrap() >= 1000);
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Owned);
    }

    #[tokio::test]
    async fn failed_foreign_queue_read_does_not_surrender_the_owned_order() {
        let (core, host) = owned(3).await;
        host.spotify.lock().player = Some(reading("spotify:track:phone", true, 100));
        host.spotify.lock().queue_failures.push_back(502);
        core.reconcile(&host).await;
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Owned);
        assert_eq!(core.snapshot().unwrap().queue.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["t0", "t1", "t2"]);
        core.reconcile(&host).await;
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Foreign);
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:phone");
        assert_eq!(host.engine.lock().current, Some(0));
    }

    #[tokio::test]
    async fn consecutive_copies_advance_occurrences_without_double_counting_own_next() {
        let (core, host) = fixture(3, true).await;
        host.engine.lock().rows[1] = track("t0");
        core.select(&host, Some("phone".into())).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:t0", true, 5000));
        core.sync(&host).await.unwrap();
        remote(&core, |remote| remote.anchored -= Duration::from_secs(100));
        host.spotify.lock().player = Some(reading("spotify:track:t0", true, 200));
        core.sync(&host).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        assert_eq!(host.engine.lock().current, Some(1));
        core.run(&host, Action::Previous).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:t0", true, 0));
        core.sync(&host).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_index, Some(0));
        core.run(&host, Action::Next).await.unwrap();
        core.sync(&host).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
    }

    #[tokio::test]
    async fn explicit_empty_queue_clears_both_arrays_and_never_restores_old_rows() {
        let (core, host) = owned(2).await;
        core.run(&host, Action::Queue(Vec::new(), 0, String::new(), false, false)).await.unwrap();
        let events = host.events.lock();
        let clear = events.iter().rev().find(|event| event.get("queue").is_some()).unwrap();
        assert_eq!(clear["queue"], json!([]));
        assert_eq!(clear["upcoming"], json!([]));
        drop(events);
        core.select(&host, None).await.unwrap();
        assert!(host.engine.lock().rows.is_empty());
        assert_eq!(host.engine.lock().current, None);
    }

    #[tokio::test]
    async fn a_paused_edit_stages_new_order_until_resume_and_clears_recovered_error() {
        let (core, host) = owned(3).await;
        core.run(&host, Action::Pause).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:t0", false, 1000));
        core.sync(&host).await.unwrap();
        host.spotify.lock().log.clear();
        core.run(&host, Action::Move(2, 1)).await.unwrap();
        assert!(host.spotify.lock().writes().is_empty());
        assert_eq!(core.snapshot().unwrap().upcoming.as_ref(), [1, 2]);
        remote(&core, |remote| remote.state.error = "old failure".into());
        core.run(&host, Action::Play).await.unwrap();
        let play = host.spotify.lock().last_play().unwrap();
        assert_eq!(uris(&play), ["spotify:track:t0", "spotify:track:t2", "spotify:track:t1"]);
        assert_eq!(play["position_ms"], 1000);
        assert!(core.snapshot().unwrap().error.is_empty());
    }

    #[tokio::test]
    async fn repeat_write_failure_retries_without_mistaking_old_setting_for_phone_takeover() {
        let (core, host) = owned(2).await;
        host.spotify.lock().write_failures.push_back(502);
        assert!(core.run(&host, Action::Repeat("track".into())).await.is_err());
        assert_eq!(host.engine.lock().repeat, "track");
        host.spotify.lock().player.as_mut().unwrap()["repeat_state"] = json!("track");
        core.reconcile(&host).await;
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Owned);
        assert!(!remote(&core, |remote| remote.repeat_dirty));
        assert!(core.snapshot().unwrap().error.is_empty());
    }

    #[tokio::test]
    async fn returning_local_never_overwrites_newer_canonical_rows() {
        let (core, host) = owned(2).await;
        // A canonical write landed outside the cached projection.
        host.engine.lock().rows.push(track("newer"));
        host.engine.lock().revision += 1;
        core.select(&host, None).await.unwrap();
        assert_eq!(host.engine.lock().rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["t0", "t1", "newer"]);
        assert_eq!(host.engine.lock().current, Some(0));
    }

    /// Whether anything has woken the watcher since the last look.
    async fn woken(core: &Core) -> bool {
        let notified = core.changed.notified();
        tokio::pin!(notified);
        std::future::poll_fn(|cx| std::task::Poll::Ready(
            notified.as_mut().poll(cx).is_ready()
        )).await
    }

    #[tokio::test]
    async fn devices_off_hands_playback_back_then_nothing_wakes_and_on_needs_no_new_grant() {
        let (core, host) = owned(3).await;
        woken(&core).await;
        core.set_enabled(&host, false).await;
        // The one hand-back path: the device is paused, and the engine takes
        // its row here, paused.
        assert_eq!(host.spotify.lock().writes(), ["PUT me/player/pause?device_id=phone"]);
        assert!(core.snapshot().is_none());
        assert!(!host.engine.lock().playing);
        assert_eq!(host.engine.lock().current, Some(0));
        woken(&core).await;
        host.spotify.lock().log.clear();

        // Off: a selection is refused before any request, the window's
        // visibility wakes nothing, local playback reaches no device, and the
        // watcher is never woken.
        assert_eq!(core.select(&host, Some("phone".into())).await.unwrap_err(), DEVICES_OFF,
            "the user is told devices are off, not that the device failed");
        core.set_visible(false, false);
        core.set_visible(true, true);
        core.run(&host, Action::Play).await.unwrap();
        assert!(host.spotify.lock().log.is_empty());
        assert!(!woken(&core).await);

        // On again is instant: the same grant serves the next selection.
        core.set_enabled(&host, true).await;
        core.select(&host, Some("phone".into())).await.unwrap();
        assert!(core.snapshot().is_some());
        assert!(woken(&core).await);
    }

    #[tokio::test]
    async fn clear_pause_failure_retries_while_preserving_explicit_empty_queue() {
        let (core, host) = owned(2).await;
        host.spotify.lock().write_failures.push_back(502);
        assert!(core.run(&host, Action::Queue(Vec::new(), 0, String::new(), false, false)).await.is_err());
        assert!(core.snapshot().unwrap().queue.is_empty());
        assert!(remote(&core, |remote| remote.pause_dirty && remote.polling));
        core.reconcile(&host).await;
        assert!(!remote(&core, |remote| remote.pause_dirty || remote.polling));
        assert!(host.engine.lock().rows.is_empty());
        assert!(core.snapshot().unwrap().error.is_empty());
    }

    #[tokio::test]
    async fn unavailable_direct_play_does_not_replace_the_current_canonical_queue() {
        let (core, host) = owned(2).await;
        let mut unavailable = track("blocked");
        unavailable.unavailable = true;
        assert!(core.run(&host, Action::Queue(vec![unavailable], 0, String::new(), false, false)).await.is_err());
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:t0");
        assert_eq!(host.engine.lock().rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["t0", "t1"]);
        assert!(host.spotify.lock().writes().is_empty());
    }

    /// A start paused before it landed reaches the device as a staged queue:
    /// the old window is stopped and nothing new sounds until Play.
    #[tokio::test]
    async fn a_paused_start_on_a_device_stages_the_queue_and_only_stops_the_old_one() {
        let (core, host) = owned(2).await;
        core.run(&host, Action::Queue(vec![track("a"), track("b")], 1, String::new(), false, true)).await.unwrap();
        let state = core.snapshot().unwrap();
        assert!(!state.playing);
        assert_eq!(state.current_uri, "spotify:track:b");
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Prepared);
        assert_eq!(host.spotify.lock().writes(), ["PUT me/player/pause?device_id=phone"], "nothing new sounds on the device");
        assert!(!host.engine.lock().playing);
        host.spotify.lock().log.clear();
        core.run(&host, Action::Play).await.unwrap();
        let play = host.spotify.lock().last_play().unwrap();
        assert_eq!(uris(&play)[0], "spotify:track:b", "Play starts the staged row");
    }

    #[tokio::test]
    async fn moved_or_restricted_devices_suspend_without_starting_local_audio() {
        for restricted in [false, true] {
            let (core, host) = owned(2).await;
            let mut player = reading("spotify:track:t0", true, 2000);
            if restricted { player["device"]["is_restricted"] = json!(true); }
            else { player["device"]["id"] = json!("elsewhere"); }
            host.spotify.lock().player = Some(player);
            core.reconcile(&host).await;
            assert!(!remote(&core, |remote| remote.polling));
            assert_eq!(remote(&core, |remote| remote.kind()), Kind::Owned);
            assert!(!host.engine.lock().playing);
            assert!(host.spotify.lock().writes().is_empty());
            // The user is told which of the two happened: one needs another
            // device, the other a reselection.
            let error = core.snapshot().unwrap().error;
            if restricted {
                assert_eq!(error, "Spotify does not allow controlling this device");
            } else {
                assert_eq!(error, MOVED_AWAY);
            }
        }
    }

    #[tokio::test]
    async fn playlist_row_restarts_the_remote_window_and_refuses_a_foreign_queue() {
        let (core, host) = owned(3).await;
        let rows = PlaylistRows::Rows(vec![track("dup"), track("other"), track("dup")]);
        let start = PlaylistRowStart::default;
        let first = core.play_playlist_row(&host, rows, 0, "playlist:p", start()).await.unwrap().unwrap();
        let reuse = PlaylistRows::Reuse(first.receipt.unwrap());
        let second = core.play_playlist_row(&host, reuse.clone(), 2, "playlist:p", start()).await.unwrap().unwrap();
        assert_eq!(first.queue_revision, second.queue_revision);
        assert_eq!(host.engine.lock().current, Some(2));
        assert!(!host.engine.lock().playing);
        assert_eq!(core.snapshot().unwrap().current_index, Some(2));
        remote(&core, |remote| remote.mode = Mode::Foreign);
        assert!(core.play_playlist_row(&host, reuse, 1, "playlist:p", start()).await.unwrap().is_none());
        assert_eq!(host.engine.lock().current, Some(2));
    }

    #[tokio::test]
    async fn local_queue_continuations_do_not_interrupt_a_spotify_device() {
        let (core, host) = owned(3).await;
        for action in [
            Action::ResumePlaylistQueue("p".into(), None),
            Action::PlayOnlyTrack(track("detour"), "playlist:p".into()),
        ] {
            assert!(core.run(&host, action).await.unwrap_err().contains("This computer"));
            assert_eq!(core.snapshot().unwrap().current_index, Some(0));
            assert!(host.spotify.lock().writes().is_empty());
        }
    }

    /// The router owns the phone, which plays `t0` of a queue of `rows`.
    async fn owned(rows: usize) -> (Core, TestHost) {
        let (core, host) = fixture(rows, true).await;
        core.select(&host, Some("phone".into())).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:t0", true, 1000));
        // Spotify confirms the start, settling the router's own expectation.
        core.sync(&host).await.unwrap();
        assert!(remote(&core, |remote| remote.pending.is_none()));
        host.spotify.lock().log.clear();
        (core, host)
    }

    fn remote<R>(core: &Core, read: impl FnOnce(&mut Remote) -> R) -> R { read(core.remote.lock().as_mut().unwrap()) }

    fn window_uris(remote: &Remote) -> Vec<String> {
        match &remote.mode { Mode::Owned(window) => window.uris.clone(), _ => panic!("the router does not own the device") }
    }

    fn uris(body: &Value) -> Vec<&str> { body["uris"].as_array().unwrap().iter().map(|uri| uri.as_str().unwrap()).collect() }

    #[tokio::test]
    async fn selecting_a_playing_queue_hands_spotify_a_window_of_the_engine_order() {
        let (core, host) = fixture(3, true).await;
        host.engine.lock().position_ms = 4321;
        core.select(&host, Some("phone".into())).await.unwrap();
        let spotify = host.spotify.lock();
        assert_eq!(spotify.writes(), [
            "PUT me/player", "PUT me/player/shuffle?device_id=phone&state=false",
            "PUT me/player/repeat?device_id=phone&state=off", "PUT me/player/play?device_id=phone",
        ]);
        let play = spotify.last_play().unwrap();
        assert_eq!(play, json!({"uris": ["spotify:track:t0", "spotify:track:t1", "spotify:track:t2"], "offset": {"position": 0}, "position_ms": 4321}));
        assert!(host.engine.lock().ops.is_empty(), "the engine queue is not touched by a handover");
        assert_eq!(remote(&core, |remote| remote.state.upcoming.to_vec()), [1, 2]);
    }

    #[tokio::test]
    async fn a_stale_reading_after_next_is_retried_and_never_takes_control_away() {
        let (core, host) = owned(3).await;
        core.sync(&host).await.unwrap();
        core.run(&host, Action::Next).await.unwrap();
        assert_eq!(host.spotify.lock().writes(), ["POST me/player/next?device_id=phone"]);
        assert_eq!(remote(&core, |remote| remote.state.current_index), Some(1));
        // Spotify still reports the item before the skip.
        core.sync(&host).await.unwrap();
        remote(&core, |remote| {
            assert_eq!(remote.kind(), Kind::Owned);
            assert_eq!(remote.state.current_index, Some(1));
            assert_eq!(remote.pending.as_ref().unwrap().retries, 1);
        });
        assert_eq!(host.spotify.lock().reads_of("me/player/queue"), 0, "a stale reading is not an outside change");
        host.spotify.lock().player = Some(reading("spotify:track:t1", true, 400));
        core.sync(&host).await.unwrap();
        remote(&core, |remote| {
            assert!(remote.pending.is_none());
            assert_eq!(remote.state.current_index, Some(1));
            assert!(matches!(&remote.mode, Mode::Owned(window) if window.at == 1));
        });
        assert_eq!(host.engine.lock().current, Some(1));
    }

    #[tokio::test]
    async fn adding_while_the_device_plays_reaches_spotify_without_restarting_the_song() {
        let (core, host) = owned(2).await;
        core.sync(&host).await.unwrap();
        remote(&core, |remote| remote.anchored -= Duration::from_secs(5));
        core.run(&host, Action::Add(track("added"), String::new())).await.unwrap();
        assert_eq!(host.engine.lock().ops, ["add added"]);
        let play = host.spotify.lock().last_play().expect("the short window is extended with the addition");
        assert_eq!(uris(&play), ["spotify:track:t0", "spotify:track:t1", "spotify:track:added"]);
        assert!(play["position_ms"].as_u64().unwrap() >= 6000, "resumes where the song was, not from 0");
        assert_eq!(remote(&core, |remote| remote.state.upcoming.to_vec()), [1, 2]);

        // A long window already holds enough: the addition waits for its turn.
        let (core, host) = owned(30).await;
        core.sync(&host).await.unwrap();
        core.run(&host, Action::Add(track("late"), String::new())).await.unwrap();
        assert!(host.spotify.lock().last_play().is_none());
        assert_eq!(remote(&core, |remote| remote.state.upcoming.last().copied()), Some(30));
    }

    #[tokio::test]
    async fn adding_while_the_phone_plays_its_own_queue_uses_spotifys_queue() {
        let (core, host) = owned(2).await;
        host.spotify.lock().player = Some(reading("spotify:track:phone", true, 30_000));
        core.sync(&host).await.unwrap();
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Foreign);
        host.spotify.lock().queue = vec![json!({"id": "added", "uri": "spotify:track:added", "name": "added", "duration_ms": 1000})];
        core.run(&host, Action::Add(track("added"), String::new())).await.unwrap();
        assert!(host.spotify.lock().writes().contains(&"POST me/player/queue?device_id=phone&uri=spotify%3Atrack%3Aadded".to_owned()));
        assert!(host.engine.lock().ops.is_empty(), "the phone's queue is not the engine's");
        assert_eq!(remote(&core, |remote| remote.state.queue.iter().map(|track| track.id.clone()).collect::<Vec<_>>()), ["phone", "added"]);
    }

    #[tokio::test]
    async fn a_transient_failure_backs_off_and_keeps_control() {
        let (core, host) = owned(3).await;
        core.sync(&host).await.unwrap();
        host.spotify.lock().failures.extend([502, 502]);
        core.reconcile(&host).await;
        remote(&core, |remote| {
            assert!(remote.polling);
            assert_eq!(remote.kind(), Kind::Owned);
            assert_eq!(remote.failures, 1);
            assert!(remote.state.error.is_empty(), "one failure is not worth a message");
            assert_eq!(reconcile_delay(remote, true), Some(Duration::from_secs(2)));
        });
        core.reconcile(&host).await;
        assert_eq!(remote(&core, |remote| reconcile_delay(remote, false)), Some(Duration::from_secs(4)));
        core.reconcile(&host).await;
        remote(&core, |remote| {
            assert_eq!(remote.failures, 0);
            assert!(remote.polling);
        });
        // A permanent failure still stops reconciling with a visible error.
        host.spotify.lock().failures.push_back(401);
        core.reconcile(&host).await;
        remote(&core, |remote| {
            assert!(!remote.polling);
            assert_eq!(remote.state.error, personal_api::spotify_error(reqwest::StatusCode::UNAUTHORIZED),
                "a permanent authorization failure tells the user to reconnect");
            assert!(remote.state.error.contains("authorization expired"));
        });
    }

    #[tokio::test]
    async fn the_device_plays_through_the_window_and_the_end_of_the_queue_is_seen() {
        let (core, host) = owned(2).await;
        core.sync(&host).await.unwrap();
        // Spotify moved on by itself: nothing is sent, the view follows.
        host.spotify.lock().player = Some(reading("spotify:track:t1", true, 800));
        core.sync(&host).await.unwrap();
        remote(&core, |remote| {
            assert_eq!(remote.state.current_index, Some(1));
            assert!(remote.state.playing);
            assert!(remote.state.upcoming.is_empty());
        });
        assert!(host.spotify.lock().writes().is_empty());
        // With autoplay off a finished single item can read as paused at 0.
        remote(&core, |remote| remote.anchored -= Duration::from_secs(120));
        host.spotify.lock().player = Some(reading("spotify:track:t1", false, 0));
        core.sync(&host).await.unwrap();
        remote(&core, |remote| {
            assert!(!remote.state.playing);
            assert_eq!(remote.kind(), Kind::Owned);
        });

        // With autoplay on, a song after the last entry is stopped, not adopted.
        let (core, host) = owned(2).await;
        host.spotify.lock().player = Some(reading("spotify:track:t1", true, 800));
        core.sync(&host).await.unwrap();
        remote(&core, |remote| remote.anchored -= Duration::from_secs(120));
        host.spotify.lock().player = Some(reading("spotify:track:autoplay", true, 900));
        core.sync(&host).await.unwrap();
        assert_eq!(host.spotify.lock().writes(), ["PUT me/player/pause?device_id=phone"]);
        remote(&core, |remote| {
            assert_eq!(remote.kind(), Kind::Owned);
            assert!(!remote.state.playing);
            assert_eq!(remote.state.current_index, Some(1));
        });
        assert_eq!(host.spotify.lock().reads_of("me/player/queue"), 0);
    }

    #[tokio::test]
    async fn a_track_change_near_the_end_of_the_window_extends_it() {
        let (core, host) = owned(150).await;
        core.sync(&host).await.unwrap();
        assert_eq!(remote(&core, |remote| window_uris(remote).len()), WINDOW);
        host.spotify.lock().player = Some(reading("spotify:track:t91", true, 1200));
        core.sync(&host).await.unwrap();
        let play = host.spotify.lock().last_play().expect("eight entries left is too few");
        let sent = uris(&play);
        assert_eq!(sent.len(), 59);
        assert_eq!((sent[0], sent[58]), ("spotify:track:t91", "spotify:track:t149"));
        assert!((1200..1300).contains(&play["position_ms"].as_u64().unwrap()));
        // The extension's own reading is pending until Spotify reports it.
        assert!(remote(&core, |remote| remote.pending.is_some()));
    }

    #[tokio::test]
    async fn the_phone_starting_something_else_is_shown_without_touching_the_engine() {
        let (core, host) = owned(3).await;
        core.sync(&host).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:podcast", true, 30_000));
        host.spotify.lock().queue = vec![json!({"id": "next", "uri": "spotify:track:next", "name": "next", "duration_ms": 1000})];
        core.sync(&host).await.unwrap();
        remote(&core, |remote| {
            assert_eq!(remote.kind(), Kind::Foreign);
            assert_eq!(remote.state.current_uri, "spotify:track:podcast");
            assert_eq!(remote.state.upcoming.as_ref(), [1]);
            assert!(remote.state.queue_revision <= MAX_REVISION);
        });
        assert!(host.engine.lock().ops.is_empty());
        // No more window: later readings are only shown.
        host.spotify.lock().player = Some(reading("spotify:track:podcast", false, 31_000));
        core.sync(&host).await.unwrap();
        assert!(host.spotify.lock().last_play().is_none());
        // This computer keeps the local queue the phone never played.
        core.select(&host, None).await.unwrap();
        assert!(core.remote.lock().is_none());
        assert!(host.engine.lock().ops.is_empty());
        assert_eq!(*host.local_shown.lock(), 1);
    }

    #[tokio::test]
    async fn this_computer_resumes_where_the_device_played_the_engine_order() {
        let (core, host) = owned(3).await;
        host.spotify.lock().player = Some(reading("spotify:track:t1", true, 42_000));
        core.sync(&host).await.unwrap();
        host.spotify.lock().log.clear();
        core.select(&host, None).await.unwrap();
        assert_eq!(host.spotify.lock().writes(), ["PUT me/player/pause?device_id=phone"]);
        let engine = host.engine.lock();
        assert_eq!(engine.current, Some(1));
        assert!((42_000..43_000).contains(&engine.position_ms));
        assert_eq!(engine.rows.iter().map(|track| track.id.as_str()).collect::<Vec<_>>(), ["t0", "t1", "t2"]);
    }

    #[tokio::test]
    async fn a_paused_selection_waits_for_play_and_edits_stay_in_the_engine() {
        let (core, host) = fixture(3, false).await;
        core.select(&host, Some("phone".into())).await.unwrap();
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Prepared);
        assert!(!remote(&core, |remote| remote.polling), "nothing to watch before Play");
        core.run(&host, Action::Move(2, 1)).await.unwrap();
        assert_eq!(host.engine.lock().ops, ["move 2 1"]);
        assert!(host.spotify.lock().last_play().is_none());
        core.run(&host, Action::Play).await.unwrap();
        let play = host.spotify.lock().last_play().unwrap();
        assert_eq!(uris(&play), ["spotify:track:t0", "spotify:track:t2", "spotify:track:t1"]);
    }

    #[tokio::test]
    async fn removing_the_playing_row_continues_with_the_next_one() {
        let (core, host) = owned(3).await;
        host.spotify.lock().player = Some(reading("spotify:track:t1", true, 5000));
        core.sync(&host).await.unwrap();
        core.run(&host, Action::Remove(1)).await.unwrap();
        let play = host.spotify.lock().last_play().unwrap();
        assert_eq!(uris(&play), ["spotify:track:t2"]);
        assert_eq!(play["position_ms"], 0);
        assert_eq!(remote(&core, |remote| remote.state.current_index), Some(1));
    }

    #[test]
    fn the_order_from_the_device_is_read_off_the_engine_order() {
        let none = HashSet::new();
        // Sequential: what follows the device's row.
        assert_eq!(order_from(Some(0), &[1, 2, 3], false, "off", Some(2), 2, &none), Some(vec![3]));
        // A removed row resumes at its position, the engine's row included.
        assert_eq!(order_from(Some(2), &[3, 4], false, "off", None, 2, &none), Some(vec![2, 3, 4]));
        // Behind the engine's own row nothing is known.
        assert_eq!(order_from(Some(2), &[3], false, "off", Some(1), 1, &none), None);
        // Repeat walks one lap from after the device's row.
        assert_eq!(order_from(Some(0), &[1, 2, 3, 0], false, "context", Some(2), 2, &none), Some(vec![3, 0, 1, 2]));
        // Shuffle: the remaining draws, without the ones the device spent.
        let spent = HashSet::from([0, 7]);
        assert_eq!(order_from(Some(0), &[7, 3, 5, 1], true, "off", Some(3), 3, &spent), Some(vec![5, 1]));
    }

    #[test]
    fn a_window_is_resent_only_when_spotify_holds_the_wrong_order_or_too_little() {
        let window = |rows: &[usize], at: usize| Window { rows: rows.iter().copied().map(Some).collect(), uris: Vec::new(), at, stale: false, expired: false };
        let long: Vec<usize> = (1..=20).collect();
        assert!(!window_differs(&window(&(0..=20).collect::<Vec<_>>(), 0), 0, &long));
        assert!(window_differs(&window(&(0..=20).collect::<Vec<_>>(), 0), 1, &long), "another row plays");
        let mut reordered: Vec<usize> = (0..=20).collect();
        reordered.swap(3, 4);
        assert!(window_differs(&window(&reordered, 0), 0, &long));
        assert!(window_differs(&window(&[0, 1, 2], 0), 0, &[1, 2, 3]), "low and the order goes on");
        assert!(!window_differs(&window(&[0, 1, 2], 0), 0, &[1, 2]), "low but nothing more to send");
    }

    #[test]
    fn edits_carry_rows_to_their_new_places() {
        assert_eq!((0..4).map(|row| Remap::Insert(1).apply(row).unwrap()).collect::<Vec<_>>(), [0, 2, 3, 4]);
        assert_eq!((0..4).map(|row| Remap::Remove(1).apply(row)).collect::<Vec<_>>(), [Some(0), None, Some(1), Some(2)]);
        assert_eq!((0..4).map(|row| Remap::Move(3, 0).apply(row).unwrap()).collect::<Vec<_>>(), [1, 2, 3, 0]);
        assert_eq!((0..4).map(|row| Remap::Move(0, 2).apply(row).unwrap()).collect::<Vec<_>>(), [2, 0, 1, 3]);
    }

    #[test]
    fn positions_do_not_drift_while_paused_or_past_the_end() {
        let mut state = PlaybackState { playing: false, position_ms: 90000, duration_ms: 100000, ..PlaybackState::default() };
        assert_eq!(projected_position(&state, Duration::from_secs(60)), 90000);
        state.playing = true;
        assert_eq!(projected_position(&state, Duration::from_secs(60)), 100000);
        assert_eq!(projected_position(&state, Duration::from_secs(2)), 92000);
    }

    #[test]
    fn the_phones_own_items_are_shown_with_their_details_and_duplicates() {
        let player: PlayerState = serde_json::from_value(json!({
            "device": device(), "is_playing": true, "progress_ms": 4321, "shuffle_state": false, "repeat_state": "off",
            "item": {"id":"episode", "uri":"spotify:episode:episode", "name":"New episode", "type":"episode", "duration_ms":500000, "images":[{"url":"cover"}], "show":{"id":"show", "name":"Show", "publisher":"Publisher"}}
        })).unwrap();
        let queue = vec![json!({"id":"a", "uri":"spotify:track:a", "name":"a", "duration_ms":100000}),
            json!({"id":"a", "uri":"spotify:track:a", "name":"a", "duration_ms":100000})];
        let mut remote = Remote::new(PlaybackState { queue: vec![track("old")].into(), current_index: Some(0), queue_revision: 7, ..PlaybackState::default() }, true);
        remote.show_foreign(Some(&player), &queue);
        assert_eq!(remote.state.current_uri, "spotify:episode:episode");
        assert_eq!(remote.state.queue[0].artist_names, vec!["Publisher"]);
        assert_eq!(remote.state.queue[0].cover_url, "cover");
        assert_eq!(remote.state.duration_ms, 500000);
        assert_eq!(remote.state.upcoming.as_ref(), [1, 2]);
        assert_eq!(remote.state.queue_revision, 8);
        remote.show_foreign(None, &[]);
        assert_eq!(remote.state.current_index, None);
        assert_eq!(remote.state.current_uri, "");
    }

    /// When the watcher would next read the device, as `watch` decides it.
    fn next_read(core: &Core) -> Option<Duration> {
        let visible = core.visible.load(Ordering::Relaxed);
        core.remote.lock().as_ref().filter(|remote| remote.polling).and_then(|remote| reconcile_delay(remote, visible))
    }

    #[tokio::test]
    async fn native_toggle_reads_a_hidden_device_that_resumed_in_spotify() {
        let (core, host) = owned(3).await;
        core.run(&host, Action::Pause).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:t0", false, 1000));
        core.sync(&host).await.unwrap();
        core.set_visible(false, false);
        assert_eq!(next_read(&core), None);
        {
            let mut spotify = host.spotify.lock();
            spotify.log.clear();
            spotify.player = Some(reading("spotify:track:t0", true, 2000));
        }
        core.run(&host, Action::Toggle).await.unwrap();
        assert_eq!(host.spotify.lock().reads_of("me/player"), 1);
        assert_eq!(host.spotify.lock().writes(), ["PUT me/player/pause?device_id=phone"]);
        assert!(!remote(&core, |remote| remote.state.playing));
    }

    #[tokio::test]
    async fn hiding_a_paused_window_stops_reading_and_showing_it_again_reads_at_once() {
        let (core, host) = owned(3).await;
        core.run(&host, Action::Pause).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:t0", false, 1000));
        core.sync(&host).await.unwrap();
        assert_eq!(next_read(&core), Some(VISIBLE_POLL));
        core.set_visible(false, false);
        assert_eq!(next_read(&core), None, "hidden and paused does no work");
        core.set_visible(true, false);
        assert_eq!(next_read(&core), Some(Duration::ZERO), "coming back into view reads at once");
        core.sync(&host).await.unwrap();
        assert_eq!(next_read(&core), Some(VISIBLE_POLL));
        core.set_visible(true, true);
        assert_eq!(next_read(&core), Some(Duration::ZERO), "focus reads at once");
        core.sync(&host).await.unwrap();

        // Hidden and playing, only the track end is read.
        core.set_visible(false, false);
        core.run(&host, Action::Play).await.unwrap();
        assert_eq!(next_read(&core), Some(Duration::from_millis(750)), "the command is confirmed");
        host.spotify.lock().player = Some(reading("spotify:track:t0", true, 40_000));
        core.sync(&host).await.unwrap();
        let end = next_read(&core).unwrap();
        assert!((Duration::from_millis(60_000)..=Duration::from_millis(60_750)).contains(&end), "{end:?}");
    }

    #[tokio::test]
    async fn the_phones_queue_is_read_only_for_a_new_item_or_a_fresh_look() {
        let (core, host) = owned(2).await;
        host.spotify.lock().player = Some(reading("spotify:track:phone", true, 30_000));
        core.sync(&host).await.unwrap();
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Foreign);
        assert_eq!(host.spotify.lock().reads_of("me/player/queue"), 1);
        for _ in 0..3 { core.sync(&host).await.unwrap(); }
        assert_eq!(host.spotify.lock().reads_of("me/player/queue"), 1, "the same item keeps its rows");
        core.set_visible(true, true);
        core.sync(&host).await.unwrap();
        assert_eq!(host.spotify.lock().reads_of("me/player/queue"), 2, "a fresh look reads it");
        host.spotify.lock().player = Some(reading("spotify:track:other", true, 100));
        core.sync(&host).await.unwrap();
        assert_eq!(host.spotify.lock().reads_of("me/player/queue"), 3, "a new item reads it");
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:other");
    }

    #[tokio::test]
    async fn a_reading_that_confirms_what_is_shown_publishes_nothing() {
        let (core, host) = owned(3).await;
        host.events.lock().clear();
        for _ in 0..3 { core.sync(&host).await.unwrap(); }
        assert!(host.events.lock().is_empty(), "the playhead moved as projected");
        host.spotify.lock().player.as_mut().unwrap()["device"]["volume_percent"] = json!(60);
        core.sync(&host).await.unwrap();
        assert_eq!(host.events.lock().len(), 1);
        // A seek on the phone moves the playhead away from its projection.
        host.spotify.lock().player.as_mut().unwrap()["progress_ms"] = json!(50_000);
        core.sync(&host).await.unwrap();
        let events = host.events.lock();
        assert_eq!(events.len(), 2);
        assert!(events[1]["position_ms"].as_u64().unwrap() >= 50_000);
    }

    #[tokio::test]
    async fn an_expired_start_waits_for_play_instead_of_starting_late() {
        let (core, host) = owned(2).await;
        host.spotify.lock().write_failures.push_back(502);
        assert!(core.run(&host, Action::Queue(vec![track("new0"), track("new1")], 0, String::new(), false, false)).await.is_err());
        remote(&core, |remote| remote.start_intent.as_mut().unwrap().since -= START_DEADLINE);
        // Spotify answers again, and the speaker still plays the old window.
        host.spotify.lock().log.clear();
        for _ in 0..3 { core.reconcile(&host).await; }
        assert!(host.spotify.lock().writes().is_empty(), "nothing starts long after it was chosen");
        let state = core.snapshot().unwrap();
        assert_eq!(state.current_uri, "spotify:track:new0");
        assert!(!state.playing);
        remote(&core, |remote| {
            assert!(remote.start_intent.is_none());
            assert!(matches!(&remote.mode, Mode::Owned(window) if window.stale && window.expired));
        });
        core.run(&host, Action::Play).await.unwrap();
        assert_eq!(uris(&host.spotify.lock().last_play().unwrap()), ["spotify:track:new0", "spotify:track:new1"]);
    }

    #[tokio::test]
    async fn under_repeat_a_short_queue_fills_the_window_with_laps() {
        let (core, host) = fixture(3, true).await;
        host.engine.lock().repeat = "context".into();
        core.select(&host, Some("phone".into())).await.unwrap();
        let play = host.spotify.lock().last_play().unwrap();
        let sent = uris(&play);
        assert_eq!(sent.len(), WINDOW);
        assert_eq!(sent[..5], ["spotify:track:t0", "spotify:track:t1", "spotify:track:t2", "spotify:track:t0", "spotify:track:t1"]);
        host.spotify.lock().player = Some(reading("spotify:track:t0", true, 1000));
        core.sync(&host).await.unwrap();
        for (row, uri) in [(1, "spotify:track:t1"), (2, "spotify:track:t2"), (0, "spotify:track:t0")] {
            host.spotify.lock().player = Some(reading(uri, true, 500));
            core.sync(&host).await.unwrap();
            assert_eq!(core.snapshot().unwrap().current_index, Some(row));
        }
        let plays = host.spotify.lock().log.iter().filter(|(method, path, _)| method == "PUT" && path.starts_with("me/player/play?")).count();
        assert_eq!(plays, 1, "the device plays its laps without a new window");
    }

    #[tokio::test]
    async fn a_remote_start_publishes_once_with_what_spotify_answered() {
        let (core, host) = owned(3).await;
        host.events.lock().clear();
        core.run(&host, Action::Index(2)).await.unwrap();
        core.run(&host, Action::Queue(vec![track("a"), track("b")], 1, String::new(), false, false)).await.unwrap();
        let events = host.events.lock();
        assert_eq!(events.len(), 2, "one publish per start");
        assert!(events.iter().all(|event| event["playing"] == json!(true)), "the play button never flickers to paused");
        assert_eq!(events[1]["current_uri"], "spotify:track:b");
    }

    #[tokio::test]
    async fn pausing_a_failed_staged_start_settles_to_no_work() {
        let (core, host) = fixture(3, false).await;
        core.select(&host, Some("phone".into())).await.unwrap();
        host.spotify.lock().write_failures.extend([502, 502]);
        assert!(core.run(&host, Action::Play).await.is_err());
        core.reconcile(&host).await;
        assert!(remote(&core, |remote| remote.failures) > 0);
        core.run(&host, Action::Pause).await.unwrap();
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Prepared);
        assert_eq!(next_read(&core), None, "nothing is left to watch");
    }

    #[tokio::test]
    async fn a_failed_window_write_after_an_exclusion_is_reported_and_retried() {
        let (core, host) = owned(3).await;
        host.spotify.lock().write_failures.push_back(502);
        host.engine.lock().excluded.insert("t1".into());
        core.eligibility_changed(&host).await;
        assert!(!core.snapshot().unwrap().error.is_empty());
        assert!(remote(&core, |remote| matches!(&remote.mode, Mode::Owned(window) if window.stale)));
        core.reconcile(&host).await;
        assert_eq!(uris(&host.spotify.lock().last_play().unwrap()), ["spotify:track:t0", "spotify:track:t2"]);
        assert!(core.snapshot().unwrap().error.is_empty());
    }

    async fn startup_preview(soloist: bool) -> (Core, TestHost) {
        let (_, host) = fixture(0, false).await;
        let core = Core::starting();
        core.soloist_backend.store(soloist, Ordering::Relaxed);
        let preview = PlaybackState {
            auth_state: "authenticating".into(), username: "cached".into(), queue: vec![track("saved")].into(),
            current_index: Some(0), current_uri: track("saved").uri, position_ms: 12_000,
            duration_ms: 100_000, ..PlaybackState::default()
        };
        core.on_engine_state(&host, &preview, false);
        (core, host)
    }

    fn restore_startup_track(core: &Core, host: &TestHost) {
        let mut restored = host.engine.lock().apply(Some(EngineOp::Restore {
            queue: &[track("saved"), track("next")], index: 0, position_ms: 12_000, context: "", automatic: false,
        })).state.unwrap();
        restored.username = "cached".into();
        core.on_engine_state(host, &restored, false);
    }

    #[tokio::test]
    async fn startup_play_waits_for_the_restored_queue_and_position() {
        let (core, host) = startup_preview(true).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(0));
        let mut play = std::pin::pin!(core.run(&host, Action::Play));
        assert_eq!(play.as_mut().now_or_never(), None);
        assert!(host.engine.lock().ops.is_empty());
        assert!(host.soloist_commands.lock().is_empty());
        restore_startup_track(&core, &host);
        assert_eq!(&*core.snapshot().unwrap().upcoming, &[1]);
        play.await.unwrap();
        assert_eq!(host.engine.lock().ops, ["restore 0 12000", "cursor 0 12000"]);
        assert_eq!(host.soloist_commands.lock().iter().filter(|cmd| {
            matches!(cmd, SoloistCommand::PlayUri(uri) if uri == "spotify:track:saved")
        }).count(), 1);
        assert!(core.snapshot().unwrap().playing);
    }

    #[tokio::test]
    async fn startup_play_uses_the_same_restore_barrier_for_built_in() {
        let (core, host) = startup_preview(false).await;
        let mut play = std::pin::pin!(core.run(&host, Action::Play));
        assert_eq!(play.as_mut().now_or_never(), None);
        assert!(!host.engine.lock().playing);
        restore_startup_track(&core, &host);
        play.await.unwrap();
        assert!(host.engine.lock().playing);
        assert!(host.soloist_commands.lock().is_empty());
    }

    #[tokio::test]
    async fn startup_pause_or_second_media_toggle_cancels_pending_play() {
        for cancel in [Action::Pause, Action::Toggle] {
            let (core, host) = startup_preview(true).await;
            let mut play = std::pin::pin!(core.run(&host, Action::Toggle));
            assert_eq!(play.as_mut().now_or_never(), None);
            assert_eq!(core.run(&host, cancel).now_or_never(), Some(Ok(())));
            assert_eq!(play.now_or_never(), Some(Ok(())));
            restore_startup_track(&core, &host);
            assert!(host.soloist_commands.lock().is_empty());
            assert!(!core.snapshot().unwrap().playing);
        }
    }

    #[tokio::test]
    async fn startup_playlist_selection_supersedes_play_and_waits_to_save_the_cursor() {
        let (core, host) = startup_preview(true).await;
        let mut play = std::pin::pin!(core.run(&host, Action::Play));
        assert_eq!(play.as_mut().now_or_never(), None);
        let mut select = std::pin::pin!(core.play_playlist_row(
            &host, PlaylistRows::Rows(vec![track("chosen")]), 0, "playlist:new", PlaylistRowStart::default(),
        ));
        assert!(select.as_mut().now_or_never().is_none());
        assert_eq!(play.now_or_never(), Some(Ok(())));
        assert!(host.engine.lock().ops.is_empty());
        restore_startup_track(&core, &host);
        assert!(select.await.unwrap().is_some());
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:chosen");
        assert!(!host.soloist_commands.lock().contains(&SoloistCommand::PlayUri("spotify:track:saved".into())));
    }

    #[tokio::test]
    async fn startup_play_does_not_survive_logout_account_change_or_failed_restore() {
        for (auth, account, failed) in [("needs_login", "", false), ("ready", "other", false), ("ready", "cached", true)] {
            let (core, host) = startup_preview(true).await;
            let mut play = std::pin::pin!(core.run(&host, Action::Play));
            assert_eq!(play.as_mut().now_or_never(), None);
            let state = PlaybackState { auth_state: auth.into(), username: account.into(), ..PlaybackState::default() };
            core.on_engine_state(&host, &state, failed);
            assert_eq!(play.now_or_never(), Some(Ok(())));
            assert!(host.soloist_commands.lock().is_empty());
            assert!(host.engine.lock().ops.is_empty());
        }
    }

    #[tokio::test]
    async fn soloist_backend_routes_transport_queue_and_gapless_advance() {
        let (core, host) = fixture(3, true).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        assert!(!host.engine.lock().playing, "switching to Soloist pauses the built-in engine");
        assert!(core.owns_playback());
        assert!(!core.snapshot().unwrap().playing);

        // Start playback: syncs shuffle=false, volume, repeat=off, play(uri).
        core.run(&host, Action::Play).await.unwrap();
        assert_eq!(
            *host.soloist_commands.lock(),
            vec![
                SoloistCommand::SetShuffle(false),
                SoloistCommand::SetVolume(50),
                SoloistCommand::SetRepeat("off".into()),
                SoloistCommand::PlayUri("spotify:track:t0".into()),
            ]
        );
        assert!(core.snapshot().unwrap().playing);
        assert!(core.snapshot().unwrap().buffering);

        // Soloist confirms playing + nears end of track (85s / 100s) -> prequeues t1.
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t0") }).await;
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        assert!(!core.snapshot().unwrap().buffering);
        core.handle_soloist_event(
            &host,
            SoloistEvent::PositionSync {
                position: crate::soloist::SoloistPosition { position_ms: 85_000, timestamp_ms: 0, speed: 1.0 },
            },
        ).await;
        check_soloist_queue(&core, &host, None).await;
        assert_eq!(
            host.soloist_commands.lock().last(),
            Some(&SoloistCommand::AddToQueue("spotify:track:t1".into()))
        );

        // Soloist emits track_changed for prequeued t1 -> gapless cursor advance!
        core.handle_soloist_event(
            &host,
            SoloistEvent::TrackChanged {
                item: crate::soloist::SoloistEntity {
                    uri: "spotify:track:t1".into(),
                    duration_ms: 100_000,
                    ..Default::default()
                },
            },
        ).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:t1");
        assert!(host.engine.lock().ops.contains(&"cursor 1 0".to_owned()));

        // Speed is rejected cleanly; PlayOnlyTrack and ResumePlaylistQueue work!
        assert!(core.run(&host, Action::Speed(1.5)).await.is_err());
        core.run(&host, Action::ResumePlaylistQueue("mix".into(), None)).await.unwrap();
        assert_eq!(core.snapshot().unwrap().position_ms, 12_000);
        // Deferred mid-track seek fires once Soloist confirms playing.
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::Seek(12_000)));

        core.run(&host, Action::PlayOnlyTrack(track("solo"), "search:x".into())).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:solo");

        // Switching back to Built-in pauses Soloist and restores engine view.
        core.set_soloist_backend(&host, false, async { Ok(()) }).await.unwrap();
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::Pause));
        assert!(!core.owns_playback());
        assert_eq!(*host.local_shown.lock(), 1);
    }

    #[tokio::test]
    async fn soloist_rejects_play_when_unpaired_without_leaving_buffering_stuck() {
        let (core, host) = fixture(2, false).await;
        *host.soloist_logged_in.lock() = Err("Pair once in Spotify".into());
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        let err = core.run(&host, Action::Play).await.unwrap_err();
        assert!(err.contains("Pair once"));
        let snap = core.snapshot().unwrap();
        assert!(!snap.playing);
        assert!(!snap.buffering);
        assert!(snap.error.contains("Pair once"));
    }

    #[tokio::test]
    async fn soloist_backend_can_be_selected_before_any_track_is_queued() {
        let (core, host) = fixture(0, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        let state = core.snapshot().unwrap();
        assert!(state.queue.is_empty() && state.current_index.is_none() && !state.playing);
    }

    #[tokio::test]
    async fn soloist_backend_switch_failure_keeps_the_current_output_and_audio() {
        let (core, host) = fixture(2, true).await;
        *host.snapshot_error.lock() = Some("queue metadata is unavailable".into());
        let result = core.set_soloist_backend(&host, true, async { Err::<(), _>("settings were written too early".into()) }).await;
        assert_eq!(result.unwrap_err(), "queue metadata is unavailable");
        assert!(!core.owns_playback() && host.engine.lock().playing);

        let result = core.set_soloist_backend(&host, true, async { Err::<(), _>("settings are read-only".into()) }).await;
        assert_eq!(result.unwrap_err(), "settings are read-only");
        assert!(!core.owns_playback() && host.engine.lock().playing);

        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        host.soloist_commands.lock().clear();
        let result = core.set_soloist_backend(&host, false, async { Err::<(), _>("settings are read-only".into()) }).await;
        assert_eq!(result.unwrap_err(), "settings are read-only");
        assert!(core.snapshot().unwrap().playing);
        assert!(host.soloist_commands.lock().is_empty(), "a failed switch does not pause Soloist");
    }

    #[tokio::test]
    async fn soloist_restart_requires_reloading_the_same_row_before_a_delayed_disconnect() {
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t0") }).await;
        host.soloist_commands.lock().clear();

        // The replacement can accept commands before the watcher handles the
        // previous connection's disconnect.
        host.soloist_session.store(1, Ordering::Relaxed);
        core.run(&host, Action::Play).await.unwrap();
        assert_eq!(*host.soloist_commands.lock(), [
            SoloistCommand::SetShuffle(false),
            SoloistCommand::SetVolume(50),
            SoloistCommand::SetRepeat("off".into()),
            SoloistCommand::PlayUri("spotify:track:t0".into()),
        ]);
        core.handle_session_event(&host, Some(SessionEvent { session_id: 1, event: SoloistEvent::Disconnected })).await;
        assert!(core.snapshot().unwrap().playing, "the delayed disconnect cannot stop the replacement session");
        assert_eq!(core.snapshot().unwrap().queue.len(), 2);
    }

    fn soloist_item(id: &str) -> crate::soloist::SoloistEntity {
        crate::soloist::SoloistEntity { uri: format!("spotify:track:{id}"), duration_ms: 100_000, ..Default::default() }
    }

    fn imported_track() -> Track {
        let id = "a".repeat(64);
        Track { id: format!("local-{id}"), uri: format!("spotify:local:::{id}:100"), ..track("import") }
    }

    #[tokio::test]
    async fn soloist_plays_import_in_order_and_resumes_spotify_on_file_end() {
        let (core, host) = fixture(3, false).await;
        host.engine.lock().rows[1] = imported_track();
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 99_900)).await;
        assert!(core.soloist.lock().as_ref().unwrap().prequeue_row().is_none());
        host.soloist_commands.lock().clear();
        core.soloist_natural_end(&host).await.unwrap();
        assert_eq!(*host.soloist_commands.lock(), [SoloistCommand::Pause]);
        assert_eq!(core.snapshot().unwrap().current_uri, imported_track().uri);
        assert_eq!(host.engine.lock().current, Some(1));
        assert!(!host.engine.lock().playing);
        for status in ["paused", "idle"] {
            core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: status.into() }).await;
        }
        assert!(core.snapshot().unwrap().playing);
        core.run(&host, Action::Pause).await.unwrap();
        assert!(!core.snapshot().unwrap().playing);
        core.run(&host, Action::Seek(5000)).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        assert!(core.snapshot().unwrap().position_ms >= 5000);
        assert_eq!(*host.soloist_commands.lock(), [SoloistCommand::Pause]);
        core.run(&host, Action::Volume(24)).await.unwrap();
        assert_eq!(core.snapshot().unwrap().volume, 24);
        core.soloist.lock().as_ref().unwrap().file.as_ref().unwrap().complete();
        core.soloist_tick(&host).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(2));
        assert!(core.soloist.lock().as_ref().unwrap().file.is_none());
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::PlayUri(track("t2").uri)));
        assert!(host.spotify.lock().log.is_empty());
    }

    #[tokio::test]
    async fn soloist_import_repeats_and_releases_when_phone_takes_over() {
        let (core, host) = fixture(0, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        let raw = Track { uri: "spotify:local:Artist:Album:Title:100".into(), ..imported_track() };
        assert!(core.run(&host, Action::Queue(vec![raw], 0, "local".into(), false, false)).await.is_err());
        core.run(&host, Action::Queue(vec![imported_track(), track("next")], 0, "local".into(), false, false)).await.unwrap();
        core.run(&host, Action::Repeat("track".into())).await.unwrap();
        core.soloist.lock().as_ref().unwrap().file.as_ref().unwrap().complete();
        core.soloist_tick(&host).await;
        assert!(!core.soloist.lock().as_ref().unwrap().file.as_ref().unwrap().ended());
        host.soloist_is_active.store(false, Ordering::Relaxed);
        core.handle_soloist_event(&host, SoloistEvent::DeviceChanged {
            is_active: false, device_name: "phone".into(),
        }).await;
        assert!(core.soloist.lock().as_ref().unwrap().file.is_none());
        assert!(!core.snapshot().unwrap().playing);
        assert!(!host.soloist_commands.lock().iter().any(|cmd| matches!(cmd, SoloistCommand::PlayUri(_))));
    }

    #[tokio::test]
    async fn transfer_mid_import_skips_to_next_eligible_spotify_track_and_resets_position() {
        let (core, host) = fixture(4, false).await;
        host.engine.lock().rows[0] = imported_track();
        host.engine.lock().rows[1] = imported_track();
        host.engine.lock().excluded.insert("t2".into());
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.run(&host, Action::Seek(25000)).await.unwrap();
        core.select(&host, Some("phone".into())).await.unwrap();
        let play = host.spotify.lock().last_play().unwrap();
        assert_eq!(play["uris"], json!(["spotify:track:t3"]));
        assert_eq!(play["position_ms"], 0);
        assert_eq!(core.snapshot().unwrap().current_index, Some(3));
        assert!(core.soloist.lock().is_none());
    }

    #[tokio::test]
    async fn remote_automatic_playlist_start_and_next_omit_all_imports() {
        let (core, host) = owned(2).await;
        let selection = PlaylistRows::Rows(vec![imported_track(), track("a"), imported_track(), track("b"), imported_track()]);
        let start = PlaylistRowStart { automatic: true, ..Default::default() };
        core.play_playlist_row(&host, selection, 0, "playlist:p", start).await.unwrap().unwrap();
        let play = host.spotify.lock().last_play().unwrap();
        assert_eq!(play["uris"], json!(["spotify:track:a", "spotify:track:b"]));
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        core.run(&host, Action::Next).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_index, Some(3));
        core.run(&host, Action::Next).await.unwrap();
        assert!(!core.snapshot().unwrap().playing);
        assert!(!format!("{:?}", host.spotify.lock().log).contains("spotify:local:"));
    }

    #[tokio::test]
    async fn transfer_on_last_import_leaves_phone_paused() {
        let (core, host) = fixture(1, false).await;
        host.engine.lock().rows[0] = imported_track();
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.select(&host, Some("phone".into())).await.unwrap();
        assert!(host.spotify.lock().last_play().is_none());
        let state = core.snapshot().unwrap();
        assert_eq!(state.output_device_id, "phone");
        assert!(state.current_index.is_none() && !state.playing);
        assert!(core.soloist.lock().is_none());
    }

    fn soloist_snapshot(id: &str, position_ms: u32) -> SoloistEvent {
        soloist_timed_snapshot(id, position_ms, 100_000)
    }

    fn soloist_timed_snapshot(id: &str, position_ms: u32, duration_ms: u32) -> SoloistEvent {
        SoloistEvent::PlaybackState(crate::soloist::SoloistSnapshot {
            is_active: true,
            item: SoloistEntity { duration_ms, ..soloist_item(id) },
            status: "playing".into(),
            position: crate::soloist::SoloistPosition { position_ms, timestamp_ms: 0, speed: 1.0 },
            volume: 50,
            ..Default::default()
        })
    }

    async fn check_soloist_queue(core: &Core, host: &TestHost, queued: Option<&str>) {
        core.soloist_tick(host).await;
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::GetQueue(Some(1))));
        core.handle_soloist_event(host, SoloistEvent::QueueChanged {
            upcoming: queued.map(soloist_item).into_iter().collect(),
            first_is_queued: queued.is_some(),
        }).await;
    }

    #[tokio::test]
    async fn soloist_queue_refresh_preserves_the_full_duration_during_a_mix() {
        let (core, host) = fixture(3, false).await;
        host.engine.lock().rows[0].duration_ms = 94_000;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 81_000)).await;
        check_soloist_queue(&core, &host, Some("old")).await;
        core.run(&host, Action::Repeat("off".into())).await.unwrap();
        core.handle_soloist_event(&host, soloist_timed_snapshot("t0", 94_000, 94_000)).await;
        host.soloist_commands.lock().clear();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("old") }).await;
        core.soloist_tick(&host).await;
        assert_eq!(core.snapshot().unwrap().duration_ms, 100_000);
        assert!(host.soloist_commands.lock().is_empty());
        core.handle_soloist_event(&host, soloist_snapshot("t1", 3_000)).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        assert!(host.soloist_commands.lock().is_empty());
    }

    #[tokio::test]
    async fn soloist_shortened_duration_does_not_pause_the_last_song_at_mix_start() {
        for event in [
            SoloistEvent::TrackChanged { item: soloist_item("autoplay") },
            soloist_snapshot("autoplay", 0),
            SoloistEvent::PlaybackChanged { status: "idle".into() },
        ] {
            let (core, host) = fixture(1, false).await;
            host.engine.lock().rows[0].duration_ms = 197_000;
            core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
            core.run(&host, Action::Play).await.unwrap();
            core.handle_soloist_event(&host, soloist_timed_snapshot("t0", 0, 197_000)).await;
            core.handle_soloist_event(&host, soloist_timed_snapshot("t0", 191_000, 191_000)).await;
            host.soloist_commands.lock().clear();
            core.handle_soloist_event(&host, event).await;
            core.soloist_tick(&host).await;
            assert!(host.soloist_commands.lock().is_empty(), "never pause the outgoing audio at 3:11");
            let state = core.snapshot().unwrap();
            assert!(state.playing);
            assert_eq!(state.duration_ms, 197_000);
            let mut deadline = core.soloist.lock().as_ref().unwrap().boundary_at.unwrap();
            assert!(deadline.saturating_duration_since(Instant::now()) > Duration::from_secs(5));
            deadline -= Duration::from_secs(8);
            core.soloist.lock().as_mut().unwrap().boundary_at = Some(deadline);
            core.soloist_tick(&host).await;
            assert_eq!(*host.soloist_commands.lock(), [SoloistCommand::Pause]);
            assert_eq!(host.engine.lock().position_ms, 197_000);
            assert!(!core.snapshot().unwrap().playing);
        }
    }

    #[tokio::test]
    async fn soloist_shortened_duration_does_not_restart_the_next_song_at_mix_start() {
        let (core, host) = fixture(3, false).await;
        host.engine.lock().rows[0].duration_ms = 163_000;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_timed_snapshot("t0", 0, 163_000)).await;
        core.run(&host, Action::Seek(156_000)).await.unwrap();
        check_soloist_queue(&core, &host, Some("old")).await;
        core.handle_soloist_event(&host, soloist_timed_snapshot("t0", 157_000, 157_000)).await;
        host.soloist_commands.lock().clear();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("old") }).await;
        core.soloist_tick(&host).await;
        assert!(host.soloist_commands.lock().is_empty(), "never send PlayUri at 2:37");
        assert_eq!(core.snapshot().unwrap().duration_ms, 163_000);
        core.handle_soloist_event(&host, soloist_timed_snapshot("t1", 450, 94_000)).await;
        assert_eq!(host.engine.lock().current, Some(1));
        assert_eq!(core.snapshot().unwrap().duration_ms, 100_000);
        assert!(host.soloist_commands.lock().is_empty());
    }

    #[tokio::test]
    async fn soloist_existing_queue_head_is_not_duplicated_or_restarted_at_crossfade() {
        let (core, host) = fixture(3, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 81_000)).await;
        host.soloist_commands.lock().clear();
        check_soloist_queue(&core, &host, Some("t1")).await;
        core.handle_soloist_event(&host, soloist_position(94_000)).await;
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t1") }).await;
        assert_eq!(host.engine.lock().current, Some(1));
        assert_eq!(host.soloist_commands.lock().as_slice(), [SoloistCommand::GetQueue(Some(1))]);
    }

    #[tokio::test]
    async fn soloist_manual_next_consumes_the_prepared_track_instead_of_leaving_it_queued() {
        let (core, host) = fixture(3, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 85_000)).await;
        check_soloist_queue(&core, &host, None).await;
        host.soloist_commands.lock().clear();

        core.run(&host, Action::Next).await.unwrap();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t1") }).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        assert!(!core.snapshot().unwrap().buffering);
        assert_eq!(host.soloist_commands.lock().as_slice(), [SoloistCommand::SkipNext]);
    }

    #[tokio::test]
    async fn soloist_crossfade_accepts_the_actual_next_track_even_if_the_queue_report_is_late() {
        for stale_head in [false, true] {
            for event in [
                soloist_snapshot("t1", 100),
                SoloistEvent::TrackChanged { item: soloist_item("t1") },
            ] {
                let (core, host) = fixture(3, false).await;
                core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
                core.run(&host, Action::Play).await.unwrap();
                core.handle_soloist_event(&host, soloist_snapshot("t0", 94_000)).await;
                if stale_head {
                    check_soloist_queue(&core, &host, Some("old")).await;
                } else {
                    core.soloist_tick(&host).await;
                }
                host.soloist_commands.lock().clear();
                core.handle_soloist_event(&host, event).await;
                assert!(host.soloist_commands.lock().is_empty(), "never restart the incoming track");
                assert_eq!(host.engine.lock().current, Some(1));
                assert!(core.snapshot().unwrap().playing);
                core.handle_soloist_event(&host, soloist_snapshot("t1", 81_000)).await;
                check_soloist_queue(&core, &host, None).await;
                assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::AddToQueue("spotify:track:t2".into())));
            }
        }
    }

    #[tokio::test]
    async fn soloist_stale_queue_drains_instead_of_displacing_every_following_song() {
        let (core, host) = fixture(3, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 85_000)).await;
        host.soloist_commands.lock().clear();
        check_soloist_queue(&core, &host, Some("old")).await;
        core.soloist_tick(&host).await;
        assert_eq!(host.soloist_commands.lock().as_slice(), [SoloistCommand::GetQueue(Some(1))]);
        core.handle_soloist_event(&host, soloist_position(94_000)).await;
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("old") }).await;
        let deadline = core.soloist.lock().as_ref().unwrap().boundary_at.unwrap();
        assert!(deadline.saturating_duration_since(Instant::now()) > Duration::from_secs(5));
        core.handle_soloist_event(&host, soloist_snapshot("old", 100)).await;
        core.handle_soloist_event(&host, soloist_position(0)).await;
        core.soloist_tick(&host).await;
        assert_eq!(core.soloist.lock().as_ref().unwrap().boundary_at, Some(deadline));
        assert_eq!(host.engine.lock().current, Some(0));
        assert_eq!(host.soloist_commands.lock().as_slice(), [SoloistCommand::GetQueue(Some(1))]);
        core.soloist.lock().as_mut().unwrap().boundary_at = Some(Instant::now());
        core.soloist_tick(&host).await;
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::PlayUri("spotify:track:t1".into())));

        core.handle_soloist_event(&host, soloist_snapshot("t1", 85_000)).await;
        host.soloist_commands.lock().clear();
        core.soloist_tick(&host).await;
        let autoplay = SoloistEvent::QueueChanged {
            upcoming: vec![soloist_item("suggestion")], first_is_queued: false,
        };
        core.handle_soloist_event(&host, autoplay.clone()).await;
        core.handle_soloist_event(&host, autoplay).await;
        core.handle_soloist_event(&host, soloist_snapshot("t2", 0)).await;
        assert_eq!(host.engine.lock().current, Some(2));
        assert_eq!(host.soloist_commands.lock().as_slice(), [
            SoloistCommand::GetQueue(Some(1)), SoloistCommand::AddToQueue("spotify:track:t2".into()),
        ]);
    }

    #[tokio::test]
    async fn soloist_rechecks_a_cleared_stale_head_before_the_crossfade() {
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 81_000)).await;
        check_soloist_queue(&core, &host, Some("old")).await;
        host.soloist_commands.lock().clear();
        core.handle_soloist_event(&host, SoloistEvent::QueueChanged {
            upcoming: vec![], first_is_queued: false,
        }).await;
        assert!(host.soloist_commands.lock().is_empty());
        check_soloist_queue(&core, &host, None).await;
        assert_eq!(host.soloist_commands.lock().as_slice(), [
            SoloistCommand::GetQueue(Some(1)), SoloistCommand::AddToQueue("spotify:track:t1".into()),
        ]);
    }

    #[tokio::test]
    async fn soloist_crossfade_toggle_rechecks_before_overlap_and_never_queues_twice() {
        let (core, host) = fixture(3, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 81_000)).await;
        host.soloist_commands.lock().clear();
        check_soloist_queue(&core, &host, Some("old")).await;
        // Off: the old head is gone. On again: Soloist kept the new one.
        core.soloist.lock().as_mut().unwrap().recheck_prequeue();
        check_soloist_queue(&core, &host, None).await;
        core.soloist.lock().as_mut().unwrap().recheck_prequeue();
        check_soloist_queue(&core, &host, Some("t1")).await;
        core.handle_soloist_event(&host, soloist_position(94_000)).await;
        core.soloist.lock().as_mut().unwrap().recheck_prequeue();
        core.soloist_tick(&host).await;
        assert_eq!(host.soloist_commands.lock().as_slice(), [
            SoloistCommand::GetQueue(Some(1)), SoloistCommand::GetQueue(Some(1)),
            SoloistCommand::AddToQueue("spotify:track:t1".into()), SoloistCommand::GetQueue(Some(1)),
        ]);
        host.soloist_commands.lock().clear();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("old") }).await;
        core.handle_soloist_event(&host, soloist_snapshot("t1", 750)).await;
        core.soloist_tick(&host).await;
        assert_eq!(host.engine.lock().current, Some(1));
        assert!(core.snapshot().unwrap().position_ms >= 750);
        assert!(host.soloist_commands.lock().is_empty());
    }

    #[tokio::test]
    async fn soloist_crossfade_protects_the_handoff_while_queue_check_is_pending() {
        for event in [
            SoloistEvent::PlaybackChanged { status: "idle".into() },
            soloist_snapshot("old", 0),
            SoloistEvent::TrackChanged { item: soloist_item("old") },
        ] {
            let (core, host) = fixture(2, false).await;
            core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
            core.run(&host, Action::Play).await.unwrap();
            core.handle_soloist_event(&host, soloist_snapshot("t0", 94_000)).await;
            core.soloist_tick(&host).await;
            host.soloist_commands.lock().clear();
            core.handle_soloist_event(&host, event).await;
            core.handle_soloist_event(&host, SoloistEvent::QueueChanged {
                upcoming: vec![], first_is_queued: false,
            }).await;
            core.handle_soloist_event(&host, soloist_snapshot("t1", 300)).await;
            assert_eq!(host.engine.lock().current, Some(1));
            assert!(host.soloist_commands.lock().is_empty());
        }
    }

    #[tokio::test]
    async fn soloist_duplicate_rows_advance_only_when_the_next_occurrence_starts() {
        let (core, host) = fixture(2, false).await;
        host.engine.lock().rows[1] = track("t0");
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 96_000)).await;
        check_soloist_queue(&core, &host, None).await;
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::AddToQueue("spotify:track:t0".into())));

        host.events.lock().clear();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 97_000)).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(0));
        assert_eq!(host.events.lock().len(), 1, "one complete state per matching snapshot");
        core.handle_soloist_event(&host, soloist_snapshot("t0", 200)).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        assert!((200..5_000).contains(&core.snapshot().unwrap().position_ms));
    }

    fn expire_soloist_boundary(core: &Core) {
        let mut guard = core.soloist.lock();
        *guard.as_mut().unwrap().boundary_at.as_mut().expect("handoff is pending") -= SOLOIST_HANDOFF_GRACE;
    }

    fn soloist_position(position_ms: u32) -> SoloistEvent {
        SoloistEvent::PositionSync {
            position: crate::soloist::SoloistPosition { position_ms, timestamp_ms: 0, speed: 1.0 },
        }
    }

    #[tokio::test]
    async fn soloist_idle_and_position_reset_wait_for_the_pending_gapless_handoff() {
        let (core, host) = fixture(3, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 99_000)).await;
        check_soloist_queue(&core, &host, None).await;
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::AddToQueue("spotify:track:t1".into())));
        host.soloist_commands.lock().clear();

        core.handle_soloist_event(&host, soloist_position(0)).await;
        core.handle_soloist_event(&host, SoloistEvent::PlaybackState(crate::soloist::SoloistSnapshot {
            status: "idle".into(), is_active: true, ..Default::default()
        })).await;
        core.soloist_tick(&host).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(0));

        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t1") }).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        assert_eq!(host.engine.lock().current, Some(1));
        assert!(host.soloist_commands.lock().is_empty(), "the daemon already started t1");
    }

    #[tokio::test]
    async fn soloist_early_idle_or_reset_cannot_force_a_restart_during_crossfade() {
        for event in [
            soloist_position(0),
            soloist_snapshot("t0", 0),
            SoloistEvent::PlaybackChanged { status: "idle".into() },
        ] {
            let (core, host) = fixture(2, false).await;
            core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
            core.run(&host, Action::Play).await.unwrap();
            core.handle_soloist_event(&host, soloist_snapshot("t0", 94_000)).await;
            check_soloist_queue(&core, &host, None).await;
            host.soloist_commands.lock().clear();
            core.handle_soloist_event(&host, event).await;
            // Simulate the old fallback deadline passing with 4.5s still audible.
            expire_soloist_boundary(&core);
            core.soloist_tick(&host).await;
            assert_eq!(core.snapshot().unwrap().current_index, Some(0));
            core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t1") }).await;
            assert_eq!(host.engine.lock().current, Some(1));
            assert!(host.soloist_commands.lock().is_empty());
        }
    }

    #[tokio::test]
    async fn soloist_prequeued_handoff_does_not_cut_off_after_1500ms_grace() {
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 99_000)).await;
        check_soloist_queue(&core, &host, None).await;
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::AddToQueue("spotify:track:t1".into())));
        host.soloist_commands.lock().clear();

        // Simulate 2s passing past duration_ms while Soloist is still active/crossfading
        // (no `idle` boundary yet): router must NOT hard-cut with `PlayUri`.
        {
            let mut guard = core.soloist.lock();
            guard.as_mut().unwrap().anchored -= Duration::from_secs(3);
        }
        core.soloist_tick(&host).await;
        assert!(host.soloist_commands.lock().is_empty(), "must let Soloist finish its transition without PlayUri cut");
        assert_eq!(core.snapshot().unwrap().current_index, Some(0));

        // When Soloist finishes crossfading/transitioning, TrackChanged advances cleanly.
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t1") }).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        assert!(host.soloist_commands.lock().is_empty());
    }

    #[tokio::test]
    async fn soloist_unexpected_same_song_restart_advances_after_handoff_grace() {
        for reset in [soloist_position(0), soloist_snapshot("t0", 0)] {
            let (core, host) = fixture(3, false).await;
            core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
            core.run(&host, Action::Play).await.unwrap();
            core.handle_soloist_event(&host, soloist_snapshot("t0", 100_000)).await;
            check_soloist_queue(&core, &host, None).await;
            host.soloist_commands.lock().clear();

            core.handle_soloist_event(&host, reset).await;
            expire_soloist_boundary(&core);
            core.soloist_tick(&host).await;
            // A delayed idle for t0 must not consume t1 too.
            core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "idle".into() }).await;
            assert_eq!(core.snapshot().unwrap().current_index, Some(1));
            assert_eq!(host.soloist_commands.lock().as_slice(), [SoloistCommand::PlayUri("spotify:track:t1".into())]);
            assert!(core.snapshot().unwrap().playing);
        }
    }

    #[tokio::test]
    async fn soloist_removed_prequeue_yields_to_the_current_engine_order() {
        let (core, host) = fixture(3, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 85_000)).await;
        check_soloist_queue(&core, &host, None).await;
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::AddToQueue("spotify:track:t1".into())));
        host.soloist_commands.lock().clear();

        core.run(&host, Action::Remove(1)).await.unwrap();
        core.soloist_tick(&host).await;
        assert!(host.soloist_commands.lock().is_empty(), "do not append behind a stale daemon entry");
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t1") }).await;

        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:t2");
        assert_eq!(host.soloist_commands.lock().as_slice(), [SoloistCommand::PlayUri("spotify:track:t2".into())]);
    }

    #[tokio::test]
    async fn soloist_seeking_back_near_the_end_is_not_an_eof() {
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 99_000)).await;
        core.run(&host, Action::Seek(0)).await.unwrap();
        core.handle_soloist_event(&host, soloist_position(0)).await;
        core.soloist_tick(&host).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(0));
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::Seek(0)));
        assert_eq!(host.engine.lock().position_ms, 0);
    }

    #[tokio::test]
    async fn soloist_start_timeout_keeps_the_selected_row_and_playhead_retryable() {
        let (core, host) = fixture(2, false).await;
        host.engine.lock().position_ms = 24_000;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        host.soloist_commands.lock().clear();

        // A URI-less event and the previous track's position cannot confirm this start.
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        core.handle_soloist_event(&host, soloist_position(0)).await;
        core.handle_soloist_event(&host, soloist_snapshot("elsewhere", 80_000)).await;
        let pending = core.snapshot().unwrap();
        assert!(pending.playing && pending.buffering);
        assert_eq!(pending.position_ms, 24_000);
        assert!(host.soloist_commands.lock().is_empty());

        {
            let mut guard = core.soloist.lock();
            let soloist = guard.as_mut().unwrap();
            let start = soloist.start.as_mut().unwrap();
            assert!(start.deadline > Instant::now());
            start.deadline -= SOLOIST_START_TIMEOUT;
        }
        core.soloist_tick(&host).await;
        let stopped = core.snapshot().unwrap();
        assert!(!stopped.playing && !stopped.buffering);
        assert_eq!((stopped.current_index, stopped.position_ms), (Some(0), 24_000));
        assert!(stopped.error.contains("Press Play to retry"));
        assert_eq!(host.soloist_commands.lock().as_slice(), [SoloistCommand::Pause]);
        assert_eq!(host.soloist_recoveries.lock().len(), 1);

        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 0)).await;
        let playing = core.snapshot().unwrap();
        assert!(playing.playing && !playing.buffering && playing.error.is_empty());
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::Seek(24_000)));
    }

    #[tokio::test]
    async fn soloist_pause_cancels_the_unconfirmed_start_and_preserves_a_deferred_seek() {
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.run(&host, Action::Seek(24_000)).await.unwrap();
        core.run(&host, Action::Pause).await.unwrap();
        host.soloist_commands.lock().clear();

        core.handle_soloist_event(&host, soloist_snapshot("t0", 0)).await;
        assert!(!core.snapshot().unwrap().playing);
        assert_eq!(core.snapshot().unwrap().position_ms, 24_000);
        assert!(host.soloist_commands.lock().is_empty());

        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        assert!(core.snapshot().unwrap().buffering);
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t0") }).await;
        assert!(!core.snapshot().unwrap().buffering);
        assert_eq!(host.soloist_commands.lock().as_slice(), [
            SoloistCommand::PlayUri("spotify:track:t0".into()), SoloistCommand::Seek(24_000)
        ]);
    }

    #[tokio::test]
    async fn soloist_foreign_snapshot_does_not_consume_a_seek_for_the_selected_track() {
        let (core, host) = fixture(1, false).await;
        host.engine.lock().position_ms = 16_000;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t0") }).await;
        host.soloist_commands.lock().clear();

        core.handle_soloist_event(&host, soloist_snapshot("elsewhere", 80_000)).await;
        let state = core.snapshot().unwrap();
        assert_eq!(state.current_uri, "spotify:track:t0");
        assert_eq!(state.position_ms, 16_000);
        assert!(state.buffering);
        assert!(host.soloist_commands.lock().is_empty(), "never seek the unrelated item");

        core.handle_soloist_event(&host, soloist_snapshot("t0", 0)).await;
        assert_eq!(host.soloist_commands.lock().as_slice(), [SoloistCommand::Seek(16_000)]);
        let SoloistEvent::PlaybackState(mut elsewhere) = soloist_snapshot("elsewhere", 80_000) else { unreachable!() };
        elsewhere.is_active = false;
        core.handle_soloist_event(&host, SoloistEvent::PlaybackState(elsewhere)).await;
        let state = core.snapshot().unwrap();
        assert_eq!(state.current_uri, "spotify:track:t0");
        assert!(!state.playing && !state.buffering, "yield to a foreign item after startup");
    }

    #[tokio::test]
    async fn soloist_singleton_repeat_uses_engine_eof_policy_not_manual_skip() {
        for repeat in [false, true] {
            let (core, host) = fixture(1, false).await;
            host.engine.lock().repeat_current_on_eof = repeat;
            core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
            core.run(&host, Action::Play).await.unwrap();
            core.handle_soloist_event(&host, soloist_snapshot("t0", 100_000)).await;
            host.soloist_commands.lock().clear();
            core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "idle".into() }).await;
            expire_soloist_boundary(&core);
            core.soloist_tick(&host).await;
            let expected = if repeat { SoloistCommand::PlayUri("spotify:track:t0".into()) } else { SoloistCommand::Pause };
            assert_eq!(host.soloist_commands.lock().as_slice(), [expected]);
            assert_eq!(core.snapshot().unwrap().playing, repeat);
            if repeat {
                core.run(&host, Action::Next).await.unwrap();
                assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::Pause));
                assert!(!core.snapshot().unwrap().playing);
            }
        }
    }

    #[tokio::test]
    async fn soloist_playlist_resumes_from_live_playhead_after_an_only_track_detour() {
        let (core, host) = fixture(1, false).await;
        host.engine.lock().rows[0].context = "playlist:mix".into();
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 42_000)).await;
        core.run(&host, Action::PlayOnlyTrack(track("detour"), "search".into())).await.unwrap();
        core.run(&host, Action::ResumePlaylistQueue("mix".into(), None)).await.unwrap();
        let state = core.snapshot().unwrap();
        assert_eq!(state.current_uri, "spotify:track:t0");
        assert!((42_000..43_000).contains(&state.position_ms));
    }

    #[tokio::test]
    async fn soloist_last_row_removal_pauses_even_when_engine_publishes_first() {
        let (core, host) = fixture(1, false).await;
        let core = Arc::new(core);
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        *host.engine_observer.lock() = Some(core.clone());
        core.run(&host, Action::Remove(0)).await.unwrap();
        let state = core.snapshot().unwrap();
        assert!(state.queue.is_empty() && !state.playing);
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::Pause));
    }

    #[tokio::test]
    async fn soloist_play_dj_streams_context_tracks_commentary_and_skips() {
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::PlayDj).await.unwrap();

        assert_eq!(
            host.soloist_commands.lock().as_slice(),
            [
                SoloistCommand::SetVolume(50),
                SoloistCommand::PlayUri(AI_DJ_CONTEXT_URI.into()),
                SoloistCommand::GetQueue(Some(20)),
            ]
        );
        let initial = core.snapshot().unwrap();
        assert!(initial.playing && initial.buffering);
        assert_eq!(initial.context, AI_DJ_LOCAL_CONTEXT);
        assert_eq!(initial.current_uri, AI_DJ_CONTEXT_URI);

        host.soloist_commands.lock().clear();
        let dj_context = crate::soloist::SoloistEntity {
            uri: AI_DJ_CONTEXT_URI.into(),
            entity_type: "playlist".into(),
            ..Default::default()
        };
        core.handle_soloist_event(
            &host,
            SoloistEvent::PlaybackState(crate::soloist::SoloistSnapshot {
                status: "playing".into(),
                item: crate::soloist::SoloistEntity {
                    name: "DJ Intro".into(),
                    duration_ms: 14_000,
                    ..Default::default()
                },
                context: dj_context.clone(),
                position: crate::soloist::SoloistPosition { position_ms: 1_000, timestamp_ms: 0, speed: 1.0 },
                volume: 50,
                is_active: true,
                shuffle: false,
                repeat: "off".into(),
            }),
        )
        .await;

        let commentary = core.snapshot().unwrap();
        assert!(commentary.playing && !commentary.buffering);
        assert_eq!(commentary.current_uri, "spotify:dj:commentary");
        assert_eq!(commentary.context, AI_DJ_LOCAL_CONTEXT);

        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("dj1") }).await;
        core.handle_soloist_event(
            &host,
            SoloistEvent::QueueChanged {
                upcoming: vec![soloist_item("dj1"), soloist_item("dj2")],
                first_is_queued: false,
            },
        )
        .await;
        let active = core.snapshot().unwrap();
        assert_eq!(active.current_uri, "spotify:track:dj1");
        assert_eq!(active.queue.iter().map(|t| t.uri.as_str()).collect::<Vec<_>>(), [
            "spotify:track:dj1",
            "spotify:track:dj2",
        ]);
        assert_eq!(active.upcoming.as_ref(), [1]);

        host.soloist_commands.lock().clear();
        core.run(&host, Action::Next).await.unwrap();
        assert_eq!(
            host.soloist_commands.lock().as_slice(),
            [SoloistCommand::SkipNext, SoloistCommand::GetState]
        );

        host.soloist_commands.lock().clear();
        core.run(&host, Action::Previous).await.unwrap();
        assert_eq!(
            host.soloist_commands.lock().as_slice(),
            [SoloistCommand::SkipPrev, SoloistCommand::GetState]
        );
        // Built-in engine's paused playlist cursor was never overwritten by DJ.
        assert_eq!(host.engine.lock().current, Some(0));
        assert_eq!(host.engine.lock().rows[0].id, "t0");
    }

    #[tokio::test]
    async fn remote_foreign_dj_commentary_is_shown_when_item_is_null() {
        let (core, host) = fixture(1, false).await;
        core.select(&host, Some("phone".into())).await.unwrap();
        remote(&core, |remote| remote.mode = Mode::Foreign);
        host.spotify.lock().player = Some(json!({
            "device": device(),
            "is_playing": true,
            "progress_ms": 2000,
            "shuffle_state": false,
            "repeat_state": "off",
            "context": { "uri": AI_DJ_CONTEXT_URI, "type": "playlist" },
            "item": null
        }));
        core.sync(&host).await.unwrap();
        let state = core.snapshot().unwrap();
        assert!(state.playing);
        assert_eq!(state.context, AI_DJ_LOCAL_CONTEXT);
        assert_eq!(state.current_uri, "spotify:dj:commentary");
        assert_eq!(state.queue[0].name, "DJ Commentary");
    }

    #[tokio::test]
    async fn builtin_engine_rejects_play_dj_with_soloist_guidance() {
        let (core, host) = fixture(1, false).await;
        let err = core.run(&host, Action::PlayDj).await.unwrap_err();
        assert!(err.contains("Spotify Soloist"));
    }

    #[tokio::test]
    async fn fatal_soloist_error_triggers_recovery_while_track_error_does_not() {
        let (core, host) = fixture(1, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();

        core.handle_soloist_event(
            &host,
            SoloistEvent::Error {
                message: "Track unavailable in your region".into(),
            },
        )
        .await;
        assert!(host.soloist_recoveries.lock().is_empty());

        core.handle_soloist_event(
            &host,
            SoloistEvent::Error {
                message: "Audio device initialization failed: broken pipe".into(),
            },
        )
        .await;
        assert_eq!(host.soloist_recoveries.lock().len(), 1);
    }

    #[tokio::test]
    async fn soloist_history_tracks_confirmed_plays_pause_buffering_skip_and_gapless_advance() {
        let (core, host) = fixture(3, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();

        // Starting before confirmation emits nothing.
        core.run(&host, Action::Play).await.unwrap();
        assert!(host.history_events.lock().is_empty());

        // Only TrackChanged without Playing still waits for confirmation.
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t0") }).await;
        assert!(host.history_events.lock().is_empty());

        // Playing confirms t0 and starts history; duplicate Playing is a no-op.
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        let events = std::mem::take(&mut *host.history_events.lock());
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], HistoryEvent::StartOrResume(t) if t.id == "t0"));

        // Pause -> Resume keeps the same entry (no Finalize).
        core.run(&host, Action::Pause).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        let events = std::mem::take(&mut *host.history_events.lock());
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], HistoryEvent::Pause);
        assert!(matches!(&events[1], HistoryEvent::StartOrResume(t) if t.id == "t0"));

        // Buffering pauses; resuming continues the same entry.
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "buffering".into() }).await;
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        let events = std::mem::take(&mut *host.history_events.lock());
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], HistoryEvent::Pause);
        assert!(matches!(&events[1], HistoryEvent::StartOrResume(t) if t.id == "t0"));

        // Manual skip finalizes t0 with completed = false; t1 starts only once confirmed.
        core.run(&host, Action::Next).await.unwrap();
        assert_eq!(*host.history_events.lock(), [HistoryEvent::Finalize { completed: false }]);
        host.history_events.lock().clear();

        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t1") }).await;
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        let events = std::mem::take(&mut *host.history_events.lock());
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], HistoryEvent::StartOrResume(t) if t.id == "t1"));

        // Natural gapless advance inside the end window completes t1 and starts t2.
        if let Some(s) = core.soloist.lock().as_mut() {
            s.state.position_ms = 98_000;
            s.anchored = Instant::now();
            s.prequeued = Some((Some(2), "spotify:track:t2".into()));
        }
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t2") }).await;
        let events = std::mem::take(&mut *host.history_events.lock());
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], HistoryEvent::Finalize { completed: true });
        assert!(matches!(&events[1], HistoryEvent::StartOrResume(t) if t.id == "t2"));

        // Switching back to built-in pauses (does not finalize) so built-in can resume the same play.
        core.set_soloist_backend(&host, false, async { Ok(()) }).await.unwrap();
        assert_eq!(*host.history_events.lock(), [HistoryEvent::Pause]);
    }

    #[tokio::test]
    async fn soloist_play_next_inserts_after_current_and_supersedes_prequeued_track() {
        let (core, host) = fixture(3, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t0") }).await;
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;

        if let Some(s) = core.soloist.lock().as_mut() {
            s.state.position_ms = 95_000;
            s.anchored = Instant::now();
            s.history = vec![2];
            s.prequeued = Some((Some(1), "spotify:track:t1".into()));
        }
        host.soloist_commands.lock().clear();

        core.run(&host, Action::PlayNext(track("next"), "search".into())).await.unwrap();
        {
            let guard = core.soloist.lock();
            let s = guard.as_ref().unwrap();
            assert_eq!(s.state.current_index, Some(0));
            assert_eq!(s.state.queue[1].id, "next");
            assert_eq!(s.state.upcoming.first().copied(), Some(1));
            assert_eq!(s.prequeued, Some((Some(2), "spotify:track:t1".into())));
            assert_eq!(s.history, vec![3]);
        }

        // When Soloist announces the already-prequeued t1 during the crossfade window,
        // wait for t0's end boundary rather than cutting it off, then take over with next.
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t1") }).await;
        assert!(host.soloist_commands.lock().is_empty());
        assert!(core.soloist.lock().as_ref().unwrap().boundary_at.is_some());
        if let Some(s) = core.soloist.lock().as_mut() {
            s.boundary_at = Some(Instant::now());
        }
        core.soloist_tick(&host).await;
        assert_eq!(host.soloist_commands.lock().as_slice(), [SoloistCommand::PlayUri("spotify:track:next".into())]);
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:next");

        // Unavailable tracks are rejected before mutating the engine.
        let mut unavailable = track("bad");
        unavailable.unavailable = true;
        assert!(core.run(&host, Action::PlayNext(unavailable, "search".into())).await.is_err());

        // DJ mode refuses Play Next with the standard DJ-managed message.
        if let Some(s) = core.soloist.lock().as_mut() {
            s.mode = SoloistMode::Dj { context_uri: AI_DJ_CONTEXT_URI.into() };
        }
        assert_eq!(
            core.run(&host, Action::PlayNext(track("later"), "search".into())).await.unwrap_err(),
            DJ_QUEUE_MANAGED
        );
    }

    #[tokio::test]
    async fn soloist_history_handles_repeat_queue_end_idle_takeover_and_remote_switch() {
        // Repeat track natural end completes first play and starts a second play of the same track.
        let (core, host) = fixture(1, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Repeat("track".into())).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t0") }).await;
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        host.history_events.lock().clear();

        core.soloist_natural_end(&host).await.unwrap();
        assert_eq!(*host.history_events.lock(), [HistoryEvent::Finalize { completed: true }]);
        host.history_events.lock().clear();
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        let events = std::mem::take(&mut *host.history_events.lock());
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], HistoryEvent::StartOrResume(t) if t.id == "t0"));

        // Manual skip at end of queue finalizes with completed = false.
        core.run(&host, Action::Repeat("off".into())).await.unwrap();
        core.run(&host, Action::Next).await.unwrap();
        assert_eq!(*host.history_events.lock(), [HistoryEvent::Finalize { completed: false }]);
        host.history_events.lock().clear();

        // Natural end at end of queue finalizes with completed = true and does not double-finalize.
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        host.history_events.lock().clear();
        core.soloist_natural_end(&host).await.unwrap();
        assert_eq!(*host.history_events.lock(), [HistoryEvent::Finalize { completed: true }]);
        host.history_events.lock().clear();

        // Idle outside end window finalizes with completed = false.
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        host.history_events.lock().clear();
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "idle".into() }).await;
        assert_eq!(*host.history_events.lock(), [HistoryEvent::Finalize { completed: false }]);
        host.history_events.lock().clear();

        // Switching from Soloist to a remote Connect device pauses then finalizes with completed = false.
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        host.history_events.lock().clear();
        core.select(&host, Some("phone".into())).await.unwrap();
        assert_eq!(*host.history_events.lock(), [HistoryEvent::Pause, HistoryEvent::Finalize { completed: false }]);
    }

    #[tokio::test]
    async fn soloist_history_skips_dj_commentary_and_tracks_real_dj_songs() {
        let (core, host) = fixture(1, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::PlayDj).await.unwrap();

        let dj_context = crate::soloist::SoloistEntity {
            uri: AI_DJ_CONTEXT_URI.into(),
            entity_type: "playlist".into(),
            name: "DJ".into(),
            ..Default::default()
        };
        // Commentary segment does not create a history row.
        core.handle_soloist_event(
            &host,
            SoloistEvent::PlaybackState(crate::soloist::SoloistSnapshot {
                status: "playing".into(),
                item: crate::soloist::SoloistEntity {
                    name: "DJ Intro".into(),
                    duration_ms: 14_000,
                    ..Default::default()
                },
                context: dj_context.clone(),
                position: crate::soloist::SoloistPosition { position_ms: 1_000, timestamp_ms: 0, speed: 1.0 },
                volume: 50,
                is_active: true,
                shuffle: false,
                repeat: "off".into(),
            }),
        )
        .await;
        assert!(host.history_events.lock().is_empty());

        // Real track inside AI DJ is recorded; duplicate echo does not restart it.
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("dj1") }).await;
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("dj1") }).await;
        let events = std::mem::take(&mut *host.history_events.lock());
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], HistoryEvent::StartOrResume(t) if t.id == "dj1" && t.context == AI_DJ_LOCAL_CONTEXT));

        // Natural transition to commentary completes dj1 without recording commentary.
        core.handle_soloist_event(
            &host,
            SoloistEvent::TrackChanged {
                item: crate::soloist::SoloistEntity {
                    name: "DJ Break".into(),
                    duration_ms: 8_000,
                    ..Default::default()
                },
            },
        )
        .await;
        assert_eq!(*host.history_events.lock(), [HistoryEvent::Finalize { completed: true }]);
        host.history_events.lock().clear();

        // Next song starts, and manual skip finalizes it with completed = false.
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("dj2") }).await;
        assert_eq!(host.history_events.lock().len(), 1);
        host.history_events.lock().clear();
        core.run(&host, Action::Next).await.unwrap();
        assert_eq!(*host.history_events.lock(), [HistoryEvent::Finalize { completed: false }]);

        // Switching back to built-in from DJ mode finalizes instead of leaving DJ resumable.
        host.history_events.lock().clear();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("dj3") }).await;
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        assert_eq!(host.history_events.lock().len(), 1);
        host.history_events.lock().clear();
        core.set_soloist_backend(&host, false, async { Ok(()) }).await.unwrap();
        assert_eq!(*host.history_events.lock(), [HistoryEvent::Finalize { completed: false }]);
    }

    #[tokio::test]
    async fn soloist_history_does_not_record_failed_start_and_finalizes_on_foreign_takeover_and_disconnect() {
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();

        // Start timeout without confirmation never creates a history entry.
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        if let Some(s) = core.soloist.lock().as_mut() {
            s.start.as_mut().unwrap().deadline = Instant::now() - Duration::from_secs(1);
        }
        core.soloist_tick(&host).await;
        assert!(host.history_events.lock().is_empty());

        // Foreign client takeover finalizes the active Soloist play.
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t0") }).await;
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        host.history_events.lock().clear();
        core.handle_soloist_event(&host, SoloistEvent::DeviceChanged { is_active: false, device_name: "Spotifine".into() }).await;
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("other") }).await;
        assert_eq!(*host.history_events.lock(), [HistoryEvent::Finalize { completed: false }]);
        host.history_events.lock().clear();

        // Disconnect finalizes the active Soloist play.
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t0") }).await;
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        host.history_events.lock().clear();
        core.disconnect(&host).await;
        assert_eq!(*host.history_events.lock(), [HistoryEvent::Finalize { completed: false }]);
    }

    #[tokio::test]
    async fn soloist_history_previous_after_3s_keeps_play_and_builtin_handoff_does_not_split() {
        // Switching from built-in (paused on t0) to Soloist emits no premature Finalize.
        let (core, host) = fixture(2, true).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        assert!(host.history_events.lock().is_empty());
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t0") }).await;
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        let events = std::mem::take(&mut *host.history_events.lock());
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], HistoryEvent::StartOrResume(t) if t.id == "t0"));

        // Previous at >= 3s seeks to 0 without finalizing.
        if let Some(s) = core.soloist.lock().as_mut() {
            s.state.position_ms = 5_000;
            s.anchored = Instant::now();
        }
        core.run(&host, Action::Previous).await.unwrap();
        assert!(host.history_events.lock().is_empty());
    }

    #[tokio::test]
    async fn soloist_dj_skip_commentary_skips_segments_with_cooldown_cap_and_reset() {
        let (core, host) = fixture(1, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.set_dj_skip_commentary(&host, true).await;
        core.run(&host, Action::PlayDj).await.unwrap();
        // Placeholder before first item is never auto-skipped.
        assert_eq!(
            host.soloist_commands.lock().iter().filter(|c| matches!(c, SoloistCommand::SkipNext)).count(),
            0
        );

        let dj_context = crate::soloist::SoloistEntity {
            uri: AI_DJ_CONTEXT_URI.into(),
            entity_type: "playlist".into(),
            name: "DJ".into(),
            ..Default::default()
        };
        let commentary = || crate::soloist::SoloistEntity {
            name: "DJ Intro".into(),
            duration_ms: 14_000,
            ..Default::default()
        };
        let commentary_snap = |status: &str| SoloistEvent::PlaybackState(crate::soloist::SoloistSnapshot {
            status: status.into(),
            item: commentary(),
            context: dj_context.clone(),
            position: crate::soloist::SoloistPosition { position_ms: 500, timestamp_ms: 0, speed: 1.0 },
            volume: 50,
            is_active: true,
            shuffle: false,
            repeat: "off".into(),
        });

        host.soloist_commands.lock().clear();
        // Commentary starts -> skipped once; duplicate snapshot within cooldown does not double-skip.
        core.handle_soloist_event(&host, commentary_snap("playing")).await;
        core.handle_soloist_event(&host, commentary_snap("playing")).await;
        assert_eq!(
            host.soloist_commands.lock().iter().filter(|c| matches!(c, SoloistCommand::SkipNext)).count(),
            1
        );
        assert!(host.history_events.lock().is_empty());

        // Real track resets the skip counter; next commentary skips immediately and completes the song.
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("dj1") }).await;
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        host.soloist_commands.lock().clear();
        host.history_events.lock().clear();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: commentary() }).await;
        assert_eq!(
            host.soloist_commands.lock().iter().filter(|c| matches!(c, SoloistCommand::SkipNext)).count(),
            1
        );
        assert_eq!(*host.history_events.lock(), [HistoryEvent::Finalize { completed: true }]);

        // Back-to-back commentary caps at MAX_CONSECUTIVE_DJ_SKIPS.
        for _ in 0..4 {
            if let Some(s) = core.soloist.lock().as_mut() {
                s.dj_last_commentary_skip = Some(Instant::now() - DJ_SKIP_COOLDOWN - Duration::from_millis(10));
            }
            core.handle_soloist_event(&host, commentary_snap("playing")).await;
        }
        assert_eq!(
            host.soloist_commands.lock().iter().filter(|c| matches!(c, SoloistCommand::SkipNext)).count(),
            MAX_CONSECUTIVE_DJ_SKIPS as usize
        );

        // Paused commentary is not skipped while off -> toggled on, then skipped immediately on Play.
        core.set_dj_skip_commentary(&host, false).await;
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("dj2") }).await;
        core.handle_soloist_event(&host, commentary_snap("paused")).await;
        host.soloist_commands.lock().clear();
        core.set_dj_skip_commentary(&host, true).await;
        assert_eq!(
            host.soloist_commands.lock().iter().filter(|c| matches!(c, SoloistCommand::SkipNext)).count(),
            0
        );
        core.run(&host, Action::Play).await.unwrap();
        assert_eq!(
            host.soloist_commands.lock().iter().filter(|c| matches!(c, SoloistCommand::SkipNext)).count(),
            1
        );

        // Toggling on while commentary is already playing skips immediately.
        core.set_dj_skip_commentary(&host, false).await;
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("dj3") }).await;
        core.handle_soloist_event(&host, commentary_snap("playing")).await;
        host.soloist_commands.lock().clear();
        core.set_dj_skip_commentary(&host, true).await;
        assert_eq!(
            host.soloist_commands.lock().iter().filter(|c| matches!(c, SoloistCommand::SkipNext)).count(),
            1
        );

        // Real Soloist AI DJ commentary segments arrive as spotify:media:* URIs with "Up next" / "Welcome".
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("dj4") }).await;
        host.soloist_commands.lock().clear();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged {
            item: crate::soloist::SoloistEntity {
                uri: "spotify:media:6oNLSQX8bcAdbCElZYju3v".into(),
                name: "Up next".into(),
                duration_ms: 0,
                ..Default::default()
            },
        }).await;
        assert_eq!(
            host.soloist_commands.lock().iter().filter(|c| matches!(c, SoloistCommand::SkipNext)).count(),
            1
        );

        // If Soloist leaves a natural-end spotify:media:* transition active after the first skip,
        // wake_at schedules a retry and soloist_tick sends another SkipNext once cooldown passes.
        assert!(core.soloist.lock().as_ref().unwrap().wake_at(true).is_some());
        assert!(core.soloist.lock().as_ref().unwrap().wake_at(false).is_none());
        core.soloist_tick(&host).await;
        assert_eq!(
            host.soloist_commands.lock().iter().filter(|c| matches!(c, SoloistCommand::SkipNext)).count(),
            1
        );
        if let Some(s) = core.soloist.lock().as_mut() {
            s.dj_last_commentary_skip = Some(Instant::now() - DJ_SKIP_COOLDOWN - Duration::from_millis(10));
        }
        core.soloist_tick(&host).await;
        assert_eq!(
            host.soloist_commands.lock().iter().filter(|c| matches!(c, SoloistCommand::SkipNext)).count(),
            2
        );
        // Once a real track starts, no further retry is scheduled.
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("dj5") }).await;
        assert!(core.soloist.lock().as_ref().unwrap().wake_at(true).is_none());
    }

    fn rich_soloist_item(id: &str, name: &str, artist: &str, album: &str, cover: &str, duration_ms: u32) -> SoloistEntity {
        SoloistEntity {
            uri: format!("spotify:track:{id}"),
            entity_type: "track".into(),
            name: name.into(),
            cover_url: cover.into(),
            parent_uri: format!("spotify:album:alb-{id}"),
            parent_name: album.into(),
            creator_names: vec![artist.into()],
            creator_ids: vec![format!("art-{id}")],
            duration_ms,
            explicit: false,
        }
    }

    #[tokio::test]
    async fn soloist_dj_request_follows_queue_changes_without_relative_skips() {
        let (core, host) = fixture(1, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.set_dj_skip_commentary(&host, true).await;
        let snapshot = |item| active_soloist_snapshot(item, AI_DJ_CONTEXT_URI, "playing", 0, false, "off", 50);
        core.handle_soloist_event(&host, snapshot(soloist_item("old"))).await;
        let mut reply = core.soloist.lock().as_mut().unwrap().watch_dj_reply();
        host.soloist_commands.lock().clear();
        assert!(reply.borrow().is_none());
        let voice = SoloistEntity { uri: DJ_REQUEST_MEDIA.into(), ..Default::default() };
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: voice.clone() }).await;
        let initial = (*reply.borrow_and_update()).expect("response is active");
        core.handle_soloist_event(&host, snapshot(voice)).await;
        core.handle_soloist_event(&host, SoloistEvent::QueueChanged {
            upcoming: vec![soloist_item("new")], first_is_queued: false,
        }).await;
        assert!(reply.has_changed().unwrap());
        assert_ne!(*reply.borrow_and_update(), Some(initial));
        assert!(core.soloist.lock().as_ref().unwrap().wake_at(true).is_none());
        core.soloist_tick(&host).await;
        core.handle_soloist_event(&host, snapshot(soloist_item("new"))).await;
        assert!(reply.has_changed().is_err());
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:new");
        assert!(!host.soloist_commands.lock().iter().any(|cmd| {
            matches!(cmd, SoloistCommand::SkipNext | SoloistCommand::SetVolume(_) | SoloistCommand::PlayUri(_))
        }));
    }

    #[tokio::test]
    async fn soloist_dj_request_cancels_on_replacement_disable_and_device_change() {
        let (core, host) = fixture(1, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.set_dj_skip_commentary(&host, true).await;
        let snapshot = |item| active_soloist_snapshot(item, AI_DJ_CONTEXT_URI, "playing", 0, false, "off", 50);
        core.handle_soloist_event(&host, snapshot(soloist_item("old"))).await;
        let listen = || core.soloist.lock().as_mut().unwrap().watch_dj_reply();
        let old = listen();
        let active = listen();
        assert!(old.has_changed().is_err());
        let voice = SoloistEntity { uri: DJ_REQUEST_MEDIA.into(), ..Default::default() };
        core.handle_soloist_event(&host, snapshot(voice.clone())).await;
        assert!(active.borrow().is_some());
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "paused".into() }).await;
        assert!(active.borrow().is_none());
        core.set_dj_skip_commentary(&host, false).await;
        assert!(active.has_changed().is_err());
        core.handle_soloist_event(&host, snapshot(soloist_item("music"))).await;
        core.set_dj_skip_commentary(&host, true).await;
        let active = listen();
        core.handle_soloist_event(&host, snapshot(voice)).await;
        core.handle_soloist_event(&host, SoloistEvent::DeviceChanged {
            is_active: false, device_name: String::new()
        }).await;
        assert!(active.has_changed().is_err());
        assert!(core.soloist.lock().as_ref().unwrap().wake_at(true).is_none());
    }

    #[tokio::test]
    async fn manual_next_during_dj_reply_cancels_the_jump_and_avoids_a_second_skip() {
        let (core, host) = fixture(1, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.set_dj_skip_commentary(&host, true).await;
        let snapshot = |item| active_soloist_snapshot(item, AI_DJ_CONTEXT_URI, "playing", 0, false, "off", 50);
        core.handle_soloist_event(&host, snapshot(soloist_item("old"))).await;
        let reply = core.soloist.lock().as_mut().unwrap().watch_dj_reply();
        let voice = SoloistEntity { uri: DJ_REQUEST_MEDIA.into(), ..Default::default() };
        core.handle_soloist_event(&host, snapshot(voice.clone())).await;
        host.soloist_commands.lock().clear();
        core.run(&host, Action::Next).await.unwrap();
        assert!(reply.has_changed().is_err());
        core.handle_soloist_event(&host, snapshot(voice)).await;
        core.soloist_tick(&host).await;
        assert_eq!(host.soloist_commands.lock().iter().filter(|cmd| **cmd == SoloistCommand::SkipNext).count(), 1);
        assert!(core.soloist.lock().as_ref().unwrap().wake_at(true).is_none());
    }

    fn active_soloist_snapshot(
        item: SoloistEntity,
        context_uri: &str,
        status: &str,
        position_ms: u32,
        shuffle: bool,
        repeat: &str,
        volume: u8,
    ) -> SoloistEvent {
        SoloistEvent::PlaybackState(crate::soloist::SoloistSnapshot {
            status: status.into(),
            item,
            context: SoloistEntity {
                uri: context_uri.into(),
                entity_type: if context_uri.is_empty() { String::new() } else { "playlist".into() },
                ..Default::default()
            },
            position: crate::soloist::SoloistPosition { position_ms, timestamp_ms: 0, speed: 1.0 },
            volume,
            is_active: true,
            shuffle,
            repeat: repeat.into(),
        })
    }

    #[tokio::test]
    async fn soloist_phone_track_change_updates_ui_and_queue_without_touching_local_engine() {
        let (core, host) = fixture(3, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, active_soloist_snapshot(soloist_item("t0"), "", "playing", 20_000, false, "off", 50)).await;
        host.soloist_commands.lock().clear();
        host.history_events.lock().clear();
        host.events.lock().clear();

        // Phone switches song while Soloist remains the active device (`TrackChanged` arrives first).
        let phone_track = rich_soloist_item("p1", "Phone Song", "Phone Artist", "Phone Album", "https://i.scdn.co/p1", 215_000);
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: phone_track }).await;

        let after_track = core.snapshot().unwrap();
        assert!(after_track.playing && !after_track.buffering);
        assert_eq!(after_track.current_index, Some(0));
        assert_eq!(after_track.current_uri, "spotify:track:p1");
        assert_eq!(after_track.context, "");
        assert_eq!(after_track.queue.len(), 1);
        assert_eq!(after_track.queue[0].name, "Phone Song");
        assert_eq!(after_track.queue[0].artist_names, vec!["Phone Artist"]);
        assert_eq!(after_track.queue[0].album_name, "Phone Album");
        assert_eq!(after_track.queue[0].cover_url, "https://i.scdn.co/p1");
        assert_eq!(after_track.duration_ms, 215_000);
        assert_eq!(after_track.position_ms, 0);
        assert!(after_track.queue_revision >= EXTERNAL_REVISION_BASE);
        assert!(after_track.order_revision >= EXTERNAL_REVISION_BASE);
        assert_eq!(*host.history_events.lock(), [HistoryEvent::Finalize { completed: false }]);
        assert_eq!(
            host.soloist_commands.lock().as_slice(),
            [SoloistCommand::GetState, SoloistCommand::GetQueue(Some(20))]
        );
        // Full queue payload was emitted to the frontend.
        assert!(host.events.lock().last().unwrap().get("queue").is_some());

        // Follow-up sparse PlaybackState keeps rich metadata, updates transport/options,
        // and does not send a redundant GetQueue when the URI did not change.
        host.soloist_commands.lock().clear();
        host.history_events.lock().clear();
        core.handle_soloist_event(
            &host,
            active_soloist_snapshot(soloist_item("p1"), "spotify:playlist:phone", "playing", 3_500, true, "context", 70),
        ).await;
        let synced = core.snapshot().unwrap();
        assert_eq!(synced.queue[0].name, "Phone Song");
        assert_eq!(synced.queue[0].cover_url, "https://i.scdn.co/p1");
        assert!(synced.shuffle);
        assert_eq!(synced.repeat, "context");
        assert_eq!(synced.volume, 70);
        assert!((3_500..4_500).contains(&synced.position_ms));
        assert!(host.history_events.lock().is_empty(), "foreign playback is not logged in local history");
        assert!(host.soloist_commands.lock().is_empty());

        // A duplicate TrackChanged for the same URI must not rewind position back to 0.
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("p1") }).await;
        assert!(core.snapshot().unwrap().position_ms >= 3_500);

        // QueueChanged preserves consecutive duplicate tracks in foreign mode.
        let p2 = rich_soloist_item("p2", "Next Song", "Next Artist", "Next Album", "https://i.scdn.co/p2", 180_000);
        core.handle_soloist_event(
            &host,
            SoloistEvent::QueueChanged {
                upcoming: vec![p2.clone(), p2.clone()],
                first_is_queued: false,
            },
        ).await;
        let queued = core.snapshot().unwrap();
        assert_eq!(queued.queue.iter().map(|t| t.uri.as_str()).collect::<Vec<_>>(), [
            "spotify:track:p1",
            "spotify:track:p2",
            "spotify:track:p2",
        ]);
        assert_eq!(queued.upcoming.as_ref(), [1, 2]);

        // Advancing to p2 eagerly pops the matching queue head so p2 is not briefly duplicated twice.
        host.soloist_commands.lock().clear();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: p2 }).await;
        let advanced = core.snapshot().unwrap();
        assert_eq!(advanced.current_uri, "spotify:track:p2");
        assert_eq!(advanced.queue.len(), 2);
        assert_eq!(host.soloist_commands.lock().as_slice(), [SoloistCommand::GetQueue(Some(20))]);

        // Engine state updates and eligibility refreshes do not overwrite the phone's queue.
        let empty_engine = PlaybackState { queue: vec![].into(), ready: true, auth_state: "ready".into(), ..Default::default() };
        core.on_engine_state(&host, &empty_engine, false);
        core.eligibility_changed(&host).await;
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:p2");

        // Foreign transport controls forward to Soloist without overwriting the local engine queue.
        host.soloist_commands.lock().clear();
        core.run(&host, Action::Shuffle(false)).await.unwrap();
        core.run(&host, Action::Repeat("track".into())).await.unwrap();
        core.run(&host, Action::Add(track("queued"), "search".into())).await.unwrap();
        core.run(&host, Action::Index(1)).await.unwrap();
        assert_eq!(core.run(&host, Action::PlayNext(track("next"), "search".into())).await.unwrap_err(), FOREIGN_QUEUE);
        assert_eq!(core.run(&host, Action::Remove(0)).await.unwrap_err(), FOREIGN_QUEUE);
        assert_eq!(core.run(&host, Action::Move(0, 1)).await.unwrap_err(), FOREIGN_QUEUE);
        assert_eq!(core.run(&host, Action::Index(2)).await.unwrap_err(), FOREIGN_QUEUE);
        assert_eq!(host.engine.lock().current, Some(0));
        assert_eq!(host.engine.lock().rows[0].id, "t0");
        assert_eq!(host.engine.lock().repeat, "off");
        assert_eq!(host.soloist_commands.lock().as_slice(), [
            SoloistCommand::SetShuffle(false),
            SoloistCommand::GetQueue(Some(20)),
            SoloistCommand::SetRepeat("track".into()),
            SoloistCommand::GetQueue(Some(20)),
            SoloistCommand::AddToQueue("spotify:track:queued".into()),
            SoloistCommand::GetQueue(Some(20)),
            SoloistCommand::SkipNext,
            SoloistCommand::GetState,
        ]);

        // Returning to a local Spotifine queue never collides with external revisions
        // and re-syncs shuffle=false and repeat to Soloist without saving the phone cursor.
        host.soloist_commands.lock().clear();
        host.engine.lock().ops.clear();
        core.run(&host, Action::Queue(vec![track("l0"), track("l1")], 0, "playlist:local".into(), false, false)).await.unwrap();
        let local = core.snapshot().unwrap();
        assert_eq!(local.current_uri, "spotify:track:l0");
        assert_eq!(local.queue.iter().map(|t| t.uri.as_str()).collect::<Vec<_>>(), ["spotify:track:l0", "spotify:track:l1"]);
        assert!(local.queue_revision < EXTERNAL_REVISION_BASE);
        assert!(local.order_revision < EXTERNAL_REVISION_BASE);
        assert_eq!(host.engine.lock().ops.as_slice(), ["restore 0 0", "cursor 0 0"]);
        assert_eq!(host.soloist_commands.lock().as_slice(), [
            SoloistCommand::SetShuffle(false),
            SoloistCommand::SetVolume(70),
            SoloistCommand::SetRepeat("off".into()),
            SoloistCommand::PlayUri("spotify:track:l0".into()),
        ]);
    }

    #[tokio::test]
    async fn soloist_phone_playback_state_takeover_idle_start_paused_switch_and_dj_transitions() {
        // Direct PlaybackState takeover (including when t0 is paused and phone loads p1 paused).
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, active_soloist_snapshot(soloist_item("t0"), "", "playing", 15_000, false, "off", 50)).await;
        core.run(&host, Action::Pause).await.unwrap();
        host.soloist_commands.lock().clear();
        core.handle_soloist_event(
            &host,
            active_soloist_snapshot(rich_soloist_item("p1", "Paused Phone", "Artist", "Album", "cover", 120_000), "spotify:playlist:abc", "paused", 5_000, false, "off", 55),
        ).await;
        let paused = core.snapshot().unwrap();
        assert!(!paused.playing && !paused.buffering);
        assert_eq!(paused.current_uri, "spotify:track:p1");
        assert_eq!(paused.position_ms, 5_000);
        assert_eq!(paused.volume, 55);
        assert_eq!(host.soloist_commands.lock().as_slice(), [SoloistCommand::GetQueue(Some(20))]);

        // Switching from foreign to AI DJ via PlaybackState adopts DJ context mode.
        host.soloist_commands.lock().clear();
        core.handle_soloist_event(
            &host,
            active_soloist_snapshot(soloist_item("dj1"), AI_DJ_CONTEXT_URI, "playing", 1_000, false, "off", 55),
        ).await;
        let dj = core.snapshot().unwrap();
        assert!(dj.playing);
        assert_eq!(dj.context, AI_DJ_LOCAL_CONTEXT);
        assert_eq!(dj.current_uri, "spotify:track:dj1");
        assert_eq!(host.soloist_commands.lock().as_slice(), [SoloistCommand::GetQueue(Some(20))]);

        // Switching from AI DJ to a normal playlist on phone via ContextChanged + PlaybackState
        // transitions back to foreign mode instead of freezing on the old DJ track.
        host.soloist_commands.lock().clear();
        core.handle_soloist_event(&host, SoloistEvent::ContextChanged {
            context: SoloistEntity { uri: "spotify:playlist:normal".into(), entity_type: "playlist".into(), ..Default::default() },
        }).await;
        let transitioning = core.snapshot().unwrap();
        assert_eq!(transitioning.context, "");
        assert_eq!(host.soloist_commands.lock().as_slice(), [SoloistCommand::GetState, SoloistCommand::GetQueue(Some(20))]);
        core.handle_soloist_event(
            &host,
            active_soloist_snapshot(rich_soloist_item("after-dj", "After DJ", "Artist", "Album", "cover2", 150_000), "spotify:playlist:normal", "playing", 0, false, "off", 55),
        ).await;
        let after_dj = core.snapshot().unwrap();
        assert!(after_dj.playing);
        assert_eq!(after_dj.context, "");
        assert_eq!(after_dj.current_uri, "spotify:track:after-dj");

        // Switching from foreign Soloist mode to a remote Connect device transfers the active session
        // without pausing, without overwriting the engine cursor, and without showing the stale engine track.
        host.engine.lock().ops.clear();
        host.soloist_commands.lock().clear();
        host.spotify.lock().log.clear();
        core.select(&host, Some("phone".into())).await.unwrap();
        assert!(host.engine.lock().ops.is_empty());
        assert!(!host.soloist_commands.lock().contains(&SoloistCommand::Pause));
        let transfer = host.spotify.lock().log.iter()
            .find(|(method, path, _)| method == "PUT" && path == "me/player")
            .and_then(|(_, _, body)| body.clone())
            .expect("expected PUT me/player transfer");
        assert_eq!(transfer, json!({ "device_ids": ["phone"], "play": true }));
        let remote_state = core.snapshot().unwrap();
        assert!(remote_state.playing);
        assert_eq!(remote_state.current_uri, "spotify:track:after-dj");
        assert_eq!(remote_state.output_device_id, "phone");
        assert_eq!(remote(&core, |r| r.kind()), Kind::Foreign);

        // Switching back to This computer (Soloist) keeps the foreign track and continues playing without pausing Phone.
        host.soloist_is_active.store(false, Ordering::Relaxed);
        host.soloist_commands.lock().clear();
        host.spotify.lock().log.clear();
        core.select(&host, None).await.unwrap();
        assert!(host.spotify.lock().writes().is_empty(), "must not pause Phone before transferring to Soloist");
        let commands = host.soloist_commands.lock().clone();
        assert_eq!(commands.first(), Some(&SoloistCommand::Activate));
        assert!(commands.contains(&SoloistCommand::Play));
        assert!(commands.contains(&SoloistCommand::GetState));
        let back_state = core.snapshot().unwrap();
        assert!(back_state.playing);
        assert_eq!(back_state.current_uri, "spotify:track:after-dj");
        assert!(back_state.output_device_id.is_empty());

        // Cold start (loaded_row == None): paused snapshot keeps restored local queue; playing adopts foreign.
        let (core2, host2) = fixture(2, false).await;
        core2.set_soloist_backend(&host2, true, async { Ok(()) }).await.unwrap();
        core2.handle_soloist_event(
            &host2,
            active_soloist_snapshot(soloist_item("stale-paused"), "spotify:playlist:old", "paused", 10_000, false, "off", 50),
        ).await;
        assert_eq!(core2.snapshot().unwrap().current_uri, "spotify:track:t0");
        assert!(!core2.snapshot().unwrap().playing);

        core2.handle_soloist_event(
            &host2,
            active_soloist_snapshot(soloist_item("phone-start"), "spotify:playlist:live", "playing", 2_000, false, "off", 50),
        ).await;
        assert_eq!(core2.snapshot().unwrap().current_uri, "spotify:track:phone-start");
        assert!(core2.snapshot().unwrap().playing);

        // Switching to built-in engine from foreign mode restores the local engine view cleanly.
        core2.set_soloist_backend(&host2, false, async { Ok(()) }).await.unwrap();
        assert_eq!(*host2.local_shown.lock(), 1);
    }

    #[tokio::test]
    async fn soloist_phone_handoff_same_song_reclaims_pc_before_play_and_restores_position() {
        for delayed in [false, true] {
            let (core, host) = fixture(2, false).await;
            core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
            core.run(&host, Action::Play).await.unwrap();
            core.handle_soloist_event(&host, soloist_snapshot("t0", 18_000)).await;
            core.run(&host, Action::Pause).await.unwrap();
            let position = core.snapshot().unwrap().position_ms;
            host.soloist_commands.lock().clear();
            host.soloist_is_active.store(false, Ordering::Relaxed);
            let inactive = SoloistEvent::DeviceChanged { is_active: false, device_name: "Spotifine".into() };
            if !delayed { core.handle_soloist_event(&host, inactive.clone()).await; }
            assert!(host.soloist_commands.lock().is_empty());
            core.run(&host, if delayed { Action::Toggle } else { Action::Play }).await.unwrap();
            if delayed {
                core.handle_session_event(&host, Some(SessionEvent { session_id: 0, event: inactive })).await;
            }
            assert!(core.snapshot().unwrap().buffering);
            core.handle_soloist_event(&host, soloist_snapshot("t0", 0)).await;
            let commands = host.soloist_commands.lock();
            assert_eq!(commands.first(), Some(&SoloistCommand::Activate));
            assert!(!commands.contains(&SoloistCommand::Play));
            assert!(commands.ends_with(&[SoloistCommand::PlayUri("spotify:track:t0".into()), SoloistCommand::Seek(position)]));
            assert!(host.spotify.lock().writes().is_empty());
        }
    }

    #[tokio::test]
    async fn soloist_missed_takeover_requires_activation_even_with_stale_active_flags() {
        for picker_opened in [false, true] {
            let (core, host) = fixture(2, false).await;
            core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
            core.run(&host, Action::Play).await.unwrap();
            core.handle_soloist_event(&host, soloist_snapshot("t0", 11_000)).await;
            core.run(&host, Action::Pause).await.unwrap();
            host.soloist_commands.lock().clear();
            if picker_opened {
                core.devices(&host, true).await.unwrap();
            } else {
                host.soloist_confirmed.store(false, Ordering::Relaxed);
            }
            assert!(host.soloist_commands.lock().is_empty());
            core.run(&host, Action::Play).await.unwrap();
            let commands = host.soloist_commands.lock();
            assert_eq!(commands.first(), Some(&SoloistCommand::Activate));
            assert_eq!(commands.last(), Some(&SoloistCommand::PlayUri("spotify:track:t0".into())));
            assert!(!commands.contains(&SoloistCommand::Play));
        }
    }

    #[tokio::test]
    async fn soloist_rejected_activation_never_plays_or_changes_remote_settings() {
        let (core, host) = fixture(2, false).await;
        host.soloist_is_active.store(false, Ordering::Relaxed);
        *host.soloist_activation.lock() = Err("activation failed".into());
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        assert_eq!(core.run(&host, Action::Play).await.unwrap_err(), "activation failed");
        assert_eq!(*host.soloist_commands.lock(), [SoloistCommand::Activate]);
        let state = core.snapshot().unwrap();
        assert!(!state.playing && !state.buffering);
        assert_eq!(state.current_uri, "spotify:track:t0");
        assert_eq!(state.queue.len(), 2);
        assert!(host.spotify.lock().writes().is_empty());
    }

    #[tokio::test]
    async fn connect_handback_recovers_repeated_unconfirmed_activations_without_forcing_play() {
        for playing in [true, false] {
            let (core, host) = fixture(2, false).await;
            host.soloist_is_active.store(false, Ordering::Relaxed);
            core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
            *host.soloist_activation.lock() = Ok(false);
            let mut computer = device();
            computer["id"] = json!("local-soloist");
            computer["is_active"] = json!(false);
            host.spotify.lock().devices = Some(vec![device(), computer]);
            host.spotify.lock().player = Some(reading("spotify:track:mobile", playing, 7_000));
            for _ in 0..3 {
                core.select(&host, Some("phone".into())).await.unwrap();
                host.soloist_is_active.store(false, Ordering::Relaxed);
                host.soloist_commands.lock().clear();
                host.spotify.lock().log.clear();
                core.select(&host, None).await.unwrap();
                let local = core.snapshot().unwrap();
                assert!(local.output_device_id.is_empty() && local.error.is_empty());
                assert_eq!(local.playing, playing);
                assert_eq!(local.current_uri, "spotify:track:mobile");
                assert!(host.engine.lock().ops.is_empty());
                assert_eq!(host.spotify.lock().writes(), ["PUT me/player"]);
                assert_eq!(host.spotify.lock().log.iter().find(|(method, ..)| method == "PUT").unwrap().2,
                    Some(json!({"device_ids": ["local-soloist"], "play": false})));
                assert_eq!(*host.soloist_commands.lock(), [
                    SoloistCommand::Activate, SoloistCommand::GetState, SoloistCommand::GetQueue(Some(20)),
                ]);
            }
        }
    }

    #[tokio::test]
    async fn connect_handback_after_restart_can_transfer_before_the_phone_is_followed() {
        let (core, host) = fixture(2, false).await;
        host.soloist_is_active.store(false, Ordering::Relaxed);
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        *host.soloist_activation.lock() = Ok(false);
        let mut computer = device();
        computer["id"] = json!("local-soloist");
        computer["is_active"] = json!(false);
        host.spotify.lock().devices = Some(vec![device(), computer]);
        host.spotify.lock().device_responses.push_back(Ok(vec![device()]));
        host.spotify.lock().player = Some(reading("spotify:track:mobile", false, 6_000));
        core.select(&host, None).await.unwrap();
        assert_eq!(host.spotify.lock().reads_of("me/player/devices"), 2);
        assert_eq!(host.spotify.lock().writes(), ["PUT me/player"]);
        assert_eq!(*host.soloist_commands.lock(), [
            SoloistCommand::Activate, SoloistCommand::GetState, SoloistCommand::GetQueue(Some(20)),
        ]);
        core.handle_soloist_event(&host, active_soloist_snapshot(
            soloist_item("mobile"), "", "paused", 7_000, false, "off", 50,
        )).await;
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:mobile");
        assert!(!core.snapshot().unwrap().playing);
        core.run(&host, Action::Play).await.unwrap();
        assert!(host.soloist_commands.lock().contains(&SoloistCommand::Play));
        assert!(host.engine.lock().ops.is_empty());
    }

    #[tokio::test]
    async fn connect_handback_requires_the_exact_available_computer_and_a_live_session() {
        for failure in ["different id", "restricted", "transfer failed", "activation rejected", "still inactive"] {
            let (core, host) = fixture(2, false).await;
            host.soloist_is_active.store(false, Ordering::Relaxed);
            core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
            host.spotify.lock().player = Some(reading("spotify:track:mobile", true, 8_000));
            core.select(&host, Some("phone".into())).await.unwrap();
            host.spotify.lock().log.clear();
            let mut computer = device();
            computer["id"] = json!(if failure == "different id" { "wrong" } else { "local-soloist" });
            computer["is_restricted"] = json!(failure == "restricted");
            computer["is_active"] = json!(false);
            host.spotify.lock().devices = Some(vec![device(), computer]);
            *host.soloist_activation.lock() = if failure == "activation rejected" {
                Err("activation failed".into())
            } else { Ok(false) };
            if failure == "transfer failed" { host.spotify.lock().write_failures.push_back(403); }
            host.soloist_confirmed.store(false, Ordering::Relaxed);
            assert!(core.select(&host, None).await.is_err(), "{failure}");
            assert_eq!(core.snapshot().unwrap().output_device_id, "phone");
            assert_eq!(*host.soloist_commands.lock(), [SoloistCommand::Activate]);
            if matches!(failure, "transfer failed" | "still inactive") {
                assert_eq!(host.spotify.lock().writes(), ["PUT me/player"]);
            } else {
                assert!(host.spotify.lock().writes().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn connect_handback_never_adopts_a_replacement_soloist_session() {
        let (core, host) = fixture(2, false).await;
        host.soloist_is_active.store(false, Ordering::Relaxed);
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        *host.soloist_activation.lock() = Ok(false);
        host.soloist_confirmed.store(false, Ordering::Relaxed);
        let mut computer = device();
        computer["id"] = json!("local-soloist");
        computer["is_active"] = json!(false);
        host.spotify.lock().devices = Some(vec![device(), computer]);
        host.spotify.lock().player = Some(reading("spotify:track:mobile", true, 6_000));
        core.select(&host, Some("phone".into())).await.unwrap();
        let mut transfer = std::pin::pin!(core.select(&host, None));
        assert!(transfer.as_mut().now_or_never().is_none());
        assert_eq!(host.spotify.lock().writes(), ["PUT me/player"]);
        host.soloist_session.store(1, Ordering::Relaxed);
        host.soloist_confirmed.store(true, Ordering::Relaxed);
        assert_eq!(transfer.await.unwrap_err(), RELEASED);
        assert_eq!(core.snapshot().unwrap().output_device_id, "phone");
        assert_eq!(*host.soloist_commands.lock(), [SoloistCommand::Activate]);
    }

    #[tokio::test]
    async fn connect_handback_keeps_an_owned_phone_window_on_failed_activation() {
        let (core, host) = owned(3).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        host.soloist_is_active.store(false, Ordering::Relaxed);
        *host.soloist_activation.lock() = Err("activation failed".into());
        assert_eq!(core.select(&host, None).await.unwrap_err(), "activation failed");
        assert_eq!(core.snapshot().unwrap().output_device_id, "phone");
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Owned);
        assert!(host.spotify.lock().writes().is_empty());
        *host.soloist_activation.lock() = Ok(true);
        core.select(&host, None).await.unwrap();
        assert!(core.snapshot().unwrap().output_device_id.is_empty());
        assert!(core.snapshot().unwrap().playing);
        assert!(host.spotify.lock().writes().is_empty());
    }

    #[tokio::test]
    async fn soloist_this_computer_activates_without_play_even_when_no_remote_was_selected() {
        let (core, host) = fixture(2, false).await;
        host.soloist_is_active.store(false, Ordering::Relaxed);
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.select(&host, None).await.unwrap();
        assert_eq!(*host.soloist_commands.lock(), [SoloistCommand::Activate, SoloistCommand::GetState]);
        assert!(!core.snapshot().unwrap().playing);
        host.soloist_commands.lock().clear();
        host.soloist_is_active.store(false, Ordering::Relaxed);
        core.set_enabled(&host, false).await;
        core.disconnect(&host).await;
        assert!(host.soloist_commands.lock().is_empty());
    }

    #[tokio::test]
    async fn soloist_inactive_snapshot_never_adopts_phone_transport_or_reclaims_at_track_end() {
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 95_000)).await;
        host.soloist_commands.lock().clear();
        host.soloist_is_active.store(false, Ordering::Relaxed);
        let SoloistEvent::PlaybackState(mut snap) = soloist_snapshot("t0", 10_000) else { unreachable!() };
        snap.is_active = false;
        core.handle_soloist_event(&host, SoloistEvent::PlaybackState(snap)).await;
        let state = core.snapshot().unwrap();
        assert!(!state.playing && !state.buffering && state.position_ms >= 95_000);
        core.soloist_natural_end(&host).await.unwrap();
        assert!(host.soloist_commands.lock().is_empty());
        assert_eq!(core.snapshot().unwrap().current_index, Some(0));
    }

    #[tokio::test]
    async fn soloist_device_deactivation_yields_without_showing_phone_speaker_track() {
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, active_soloist_snapshot(soloist_item("t0"), "", "playing", 10_000, false, "off", 50)).await;
        core.handle_soloist_event(&host, SoloistEvent::DeviceChanged { is_active: false, device_name: "Spotifine".into() }).await;
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("phone-speaker") }).await;
        let state = core.snapshot().unwrap();
        assert_eq!(state.current_uri, "spotify:track:t0");
        assert!(!state.playing && !state.buffering);
    }

    #[tokio::test]
    async fn soloist_local_to_dj_takeover_on_phone_switches_directly() {
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, active_soloist_snapshot(soloist_item("t0"), "", "playing", 20_000, false, "off", 50)).await;
        host.soloist_commands.lock().clear();
        host.history_events.lock().clear();

        core.handle_soloist_event(
            &host,
            active_soloist_snapshot(soloist_item("dj1"), AI_DJ_CONTEXT_URI, "playing", 0, false, "off", 50),
        ).await;
        let state = core.snapshot().unwrap();
        assert!(state.playing);
        assert_eq!(state.context, AI_DJ_LOCAL_CONTEXT);
        assert_eq!(state.current_uri, "spotify:track:dj1");
        assert_eq!(host.soloist_commands.lock().as_slice(), [SoloistCommand::GetQueue(Some(20))]);
        assert!(host.history_events.lock().contains(&HistoryEvent::Finalize { completed: false }));
    }

    #[tokio::test]
    async fn selecting_remote_while_local_paused_follows_or_transfers_active_spotify_session() {
        // Attaching to an actively playing phone keeps it playing and shows its track instead of stale local t0.
        let (core, host) = fixture(2, false).await;
        host.spotify.lock().player = Some(reading("spotify:track:phone-song", true, 12_000));
        host.spotify.lock().queue = vec![json!({
            "uri": "spotify:track:phone-next",
            "id": "phone-next",
            "name": "Phone Next",
            "duration_ms": 180_000,
            "type": "track",
            "artists": [{ "id": "ar1", "name": "Artist" }],
            "album": { "id": "al1", "name": "Album", "images": [] }
        })];
        core.select(&host, Some("phone".into())).await.unwrap();
        assert!(host.spotify.lock().writes().is_empty(), "already playing on target phone; must not pause or resend transfer");
        let attached = core.snapshot().unwrap();
        assert!(attached.playing);
        assert_eq!(attached.current_uri, "spotify:track:phone-song");
        assert_eq!(attached.position_ms, 12_000);
        assert_eq!(attached.queue.len(), 2);
        assert_eq!(remote(&core, |r| r.kind()), Kind::Foreign);

        // Transferring to a speaker while phone plays keeps playing and tolerates a stale device id during grace.
        let (core, host) = fixture(2, false).await;
        let mut speaker = device();
        speaker["id"] = json!("speaker");
        speaker["name"] = json!("Speaker");
        speaker["volume_percent"] = json!(60);
        host.spotify.lock().devices = Some(vec![device(), speaker]);
        host.spotify.lock().player = Some(reading("spotify:track:phone-song", true, 8_000));
        core.select(&host, Some("speaker".into())).await.unwrap();
        let transfer = host.spotify.lock().log.iter()
            .find(|(method, path, _)| method == "PUT" && path == "me/player")
            .and_then(|(_, _, body)| body.clone())
            .expect("expected PUT me/player transfer");
        assert_eq!(transfer, json!({ "device_ids": ["speaker"], "play": true }));
        let transferred = core.snapshot().unwrap();
        assert!(transferred.playing);
        assert_eq!(transferred.current_uri, "spotify:track:phone-song");
        assert_eq!(transferred.output_device_id, "speaker");
        assert_eq!(transferred.output_device_name, "Speaker");
        assert_eq!(transferred.volume, 60);
        // Stale GET me/player still naming "phone" during grace must not fail with MOVED_AWAY.
        assert!(core.sync(&host).await.is_ok());
        assert_eq!(remote(&core, |r| r.pending.as_ref().unwrap().retries), 1);

        // Clicking a paused active phone shows the phone's paused track without issuing writes.
        let (core, host) = fixture(2, false).await;
        host.spotify.lock().player = Some(reading("spotify:track:phone-paused", false, 4_000));
        core.select(&host, Some("phone".into())).await.unwrap();
        assert!(host.spotify.lock().writes().is_empty());
        let paused = core.snapshot().unwrap();
        assert!(!paused.playing);
        assert_eq!(paused.current_uri, "spotify:track:phone-paused");

        // A stale reading naming our own Soloist device ID is ignored (keeps local Prepared handover).
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        let mut own = reading("spotify:track:t0", true, 5_000);
        own["device"]["id"] = json!("local-soloist");
        host.spotify.lock().player = Some(own);
        core.select(&host, Some("phone".into())).await.unwrap();
        assert_eq!(remote(&core, |r| r.kind()), Kind::Prepared);
        assert!(!core.snapshot().unwrap().playing);
    }

    #[tokio::test]
    async fn phone_takeover_in_spotify_app_auto_follows_and_tracks_device_moves() {
        // Switching to Phone in the Spotify app triggers release_soloist -> bounded follow retries -> Mode::Foreign.
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, active_soloist_snapshot(soloist_item("t0"), "", "playing", 10_000, false, "off", 50)).await;
        host.soloist_is_active.store(false, Ordering::Relaxed);
        core.handle_soloist_event(&host, SoloistEvent::DeviceChanged { is_active: false, device_name: "Spotifine".into() }).await;
        assert!(core.follow_remote.lock().is_some(), "release_soloist must schedule follow_remote when devices are enabled");

        // Cloud briefly still names our own Soloist ID: must retry instead of dropping.
        let mut stale_own = reading("spotify:track:t0", true, 10_500);
        stale_own["device"]["id"] = json!("local-soloist");
        host.spotify.lock().player = Some(stale_own);
        core.poll_follow_remote(&host).await;
        assert!(core.remote.lock().is_none());
        assert!(core.follow_remote.lock().is_some());

        // Cloud updates to Phone playing another track (even if restricted): attaches in Mode::Foreign and stays synced.
        let mut phone_player = reading("spotify:track:phone-live", true, 15_000);
        phone_player["device"]["is_restricted"] = json!(true);
        host.spotify.lock().player = Some(phone_player);
        core.poll_follow_remote(&host).await;
        let followed = core.snapshot().unwrap();
        assert!(followed.playing);
        assert_eq!(followed.current_uri, "spotify:track:phone-live");
        assert_eq!(followed.output_device_id, "phone");
        assert_eq!(followed.output_device_name, "Phone");
        assert_eq!(followed.position_ms, 15_000);
        assert!(core.follow_remote.lock().is_none());

        // Switching from Phone to Speaker inside Spotify app is followed seamlessly instead of failing with MOVED_AWAY.
        let mut speaker_player = reading("spotify:track:speaker-live", true, 2_000);
        speaker_player["device"]["id"] = json!("speaker");
        speaker_player["device"]["name"] = json!("Living room speaker");
        host.spotify.lock().player = Some(speaker_player);
        core.sync(&host).await.unwrap();
        let moved = core.snapshot().unwrap();
        assert!(moved.playing);
        assert_eq!(moved.current_uri, "spotify:track:speaker-live");
        assert_eq!(moved.output_device_id, "speaker");
        assert_eq!(moved.output_device_name, "Living room speaker");
        assert!(moved.error.is_empty());

        // Switching back to our own Soloist ID inside Spotify app returns seamlessly without pausing or resetting to stale t0.
        let mut back_to_pc = reading("spotify:track:speaker-live", true, 6_000);
        back_to_pc["device"]["id"] = json!("local-soloist");
        back_to_pc["device"]["name"] = json!("Spotifine");
        host.spotify.lock().player = Some(back_to_pc);
        // A stale cloud reading alone cannot make an inactive daemon play.
        core.sync(&host).await.unwrap();
        assert_eq!(core.snapshot().unwrap().output_device_id, "speaker");
        host.soloist_is_active.store(true, Ordering::Relaxed);
        core.sync(&host).await.unwrap();
        assert!(core.remote.lock().is_none());
        let local_again = core.snapshot().unwrap();
        assert!(local_again.playing);
        assert_eq!(local_again.current_uri, "spotify:track:speaker-live");
        assert!(local_again.output_device_id.is_empty());
        core.set_visible(true, true);
        core.run(&host, Action::Toggle).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.run(&host, Action::Next).await.unwrap();
        let commands = host.soloist_commands.lock();
        assert!(commands.contains(&SoloistCommand::Pause));
        assert!(commands.contains(&SoloistCommand::Play));
        assert!(commands.contains(&SoloistCommand::SkipNext));
        assert!(host.spotify.lock().writes().is_empty());
    }

    #[tokio::test]
    async fn connect_handback_snapshot_routes_transport_locally_even_while_hidden() {
        for status in ["playing", "paused"] {
            let (core, host) = fixture(2, false).await;
            host.soloist_is_active.store(false, Ordering::Relaxed);
            core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
            host.spotify.lock().player = Some(reading("spotify:track:phone", true, 6_000));
            core.select(&host, Some("phone".into())).await.unwrap();
            core.set_visible(false, false);
            host.soloist_commands.lock().clear();
            host.spotify.lock().log.clear();
            host.soloist_is_active.store(true, Ordering::Relaxed);
            let event = active_soloist_snapshot(soloist_item("back"), "spotify:playlist:p", status, 1_000, false, "off", 50);
            core.handle_session_event(&host, Some(SessionEvent { session_id: 0, event })).await;
            let local = core.snapshot().unwrap();
            assert!(local.output_device_id.is_empty());
            assert_eq!(local.current_uri, "spotify:track:back");
            assert_eq!(local.playing, status == "playing");
            assert_eq!(host.events.lock().last().unwrap()["output_device_id"], "");
            // Focus can still see the old phone playing after a paused return.
            core.set_visible(true, true);
            core.poll_follow_remote(&host).await;
            assert!(core.snapshot().unwrap().output_device_id.is_empty());
            host.spotify.lock().log.clear();
            core.run(&host, Action::Toggle).await.unwrap();
            core.run(&host, Action::Next).await.unwrap();
            core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("next") }).await;
            let next = core.snapshot().unwrap();
            assert_eq!(next.current_uri, "spotify:track:next");
            assert!(!next.buffering);
            assert_eq!(next.playing, status == "paused");
            let commands = host.soloist_commands.lock();
            assert!(commands.contains(&if status == "playing" { SoloistCommand::Pause } else { SoloistCommand::Play }));
            assert!(commands.contains(&SoloistCommand::SkipNext));
            assert!(host.spotify.lock().log.is_empty(), "the cloud still reports the old phone");
            assert!(host.engine.lock().ops.is_empty());
        }
    }

    #[tokio::test]
    async fn connect_handback_rejects_stale_events_and_honors_an_outgoing_transfer() {
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.handle_soloist_event(&host, active_soloist_snapshot(soloist_item("song"), "", "playing", 1_000, false, "off", 50)).await;
        core.select(&host, Some("phone".into())).await.unwrap();
        let active = SoloistEvent::DeviceChanged { is_active: true, device_name: "Spotifine".into() };
        core.handle_soloist_event(&host, active.clone()).await;
        assert_eq!(core.snapshot().unwrap().output_device_id, "phone");
        host.soloist_is_active.store(false, Ordering::Relaxed);
        host.spotify.lock().player = Some(reading("spotify:track:song", true, 2_000));
        core.sync(&host).await.unwrap();
        core.handle_soloist_event(&host, active.clone()).await;
        assert_eq!(core.snapshot().unwrap().output_device_id, "phone");
        host.soloist_is_active.store(true, Ordering::Relaxed);
        core.handle_session_event(&host, Some(SessionEvent { session_id: 1, event: active.clone() })).await;
        assert_eq!(core.snapshot().unwrap().output_device_id, "phone");
        host.soloist_commands.lock().clear();
        core.handle_soloist_event(&host, active).await;
        assert!(core.snapshot().unwrap().output_device_id.is_empty());
        assert!(host.soloist_commands.lock().contains(&SoloistCommand::GetState));
        core.run(&host, Action::Next).await.unwrap();
        assert!(host.soloist_commands.lock().contains(&SoloistCommand::SkipNext));
    }

    #[tokio::test]
    async fn connect_handback_preserves_a_prepared_output_and_follows_a_playing_one() {
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.select(&host, Some("phone".into())).await.unwrap();
        let snapshot = active_soloist_snapshot(soloist_item("t0"), "", "playing", 2_000, false, "off", 50);
        core.handle_soloist_event(&host, snapshot.clone()).await;
        assert_eq!(remote(&core, |r| r.kind()), Kind::Prepared);
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, snapshot.clone()).await;
        assert_eq!(remote(&core, |r| r.kind()), Kind::Owned);
        host.spotify.lock().player = Some(reading("spotify:track:t0", true, 1_000));
        core.sync(&host).await.unwrap();
        host.spotify.lock().log.clear();
        core.handle_soloist_event(&host, snapshot).await;
        assert!(core.snapshot().unwrap().output_device_id.is_empty());
        core.run(&host, Action::Next).await.unwrap();
        assert!(host.soloist_commands.lock().contains(&SoloistCommand::SkipNext));
        assert!(host.spotify.lock().writes().is_empty());
    }

    #[tokio::test]
    async fn connect_handback_during_a_pending_owned_pause_resumes_control_from_cloud_confirmation() {
        let (core, host) = owned(3).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Pause).await.unwrap();
        host.spotify.lock().log.clear();
        let mut player = reading("spotify:track:t1", false, 1_000);
        player["device"]["id"] = json!("local-soloist");
        host.spotify.lock().player = Some(player);
        core.reconcile(&host).await;
        let local = core.snapshot().unwrap();
        assert!(local.output_device_id.is_empty() && local.error.is_empty());
        assert_eq!(local.current_uri, "spotify:track:t1");
        assert!(!local.playing);
        core.run(&host, Action::Play).await.unwrap();
        assert!(host.soloist_commands.lock().contains(&SoloistCommand::Play));
        assert!(host.spotify.lock().writes().is_empty());
    }

    #[tokio::test]
    async fn picking_the_active_phone_during_handoff_does_not_send_a_stale_pause() {
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.handle_soloist_event(&host, active_soloist_snapshot(soloist_item("before"), "", "playing", 1_000, false, "off", 50)).await;
        host.soloist_is_active.store(false, Ordering::Relaxed);
        core.handle_soloist_event(&host, SoloistEvent::DeviceChanged { is_active: false, device_name: "Spotifine".into() }).await;
        host.spotify.lock().player = Some(reading("spotify:track:after", true, 2_000));
        core.select(&host, Some("phone".into())).await.unwrap();
        assert!(host.spotify.lock().writes().is_empty());
        let phone = core.snapshot().unwrap();
        assert!(phone.playing);
        assert_eq!(phone.current_uri, "spotify:track:after");
    }

    #[tokio::test]
    async fn position_events_cannot_postpone_remote_command_confirmation_forever() {
        let (core, host) = fixture(2, false).await;
        host.soloist_is_active.store(false, Ordering::Relaxed);
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:p", true, 500));
        core.select(&host, Some("phone".into())).await.unwrap();
        core.run(&host, Action::Pause).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:p", false, 700));
        let (sender, events) = tokio::sync::broadcast::channel(16);
        let noise = async {
            while remote(&core, |r| r.pending.is_some()) {
                let event = SoloistEvent::PositionSync { position: Default::default() };
                assert!(sender.send(SessionEvent { session_id: 0, event }).is_ok());
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            drop(sender);
        };
        tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(core.watch_with_soloist(&host, events), noise);
        }).await.expect("position events starved the pending pause");
        assert!(!core.snapshot().unwrap().playing);
    }

    #[tokio::test]
    async fn skip_during_external_handoff_never_advances_the_unrelated_engine_queue() {
        let (core, host) = fixture(3, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.handle_soloist_event(&host, active_soloist_snapshot(soloist_item("p"), "", "playing", 1_000, false, "off", 50)).await;
        host.soloist_is_active.store(false, Ordering::Relaxed);
        core.handle_soloist_event(&host, SoloistEvent::DeviceChanged { is_active: false, device_name: "Spotifine".into() }).await;
        host.soloist_commands.lock().clear();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("late") }).await;
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:p");
        assert_eq!(core.run(&host, Action::Next).await.unwrap_err(), MOVED_AWAY);
        core.save_soloist_cursor(&host).await.unwrap();
        assert!(host.engine.lock().ops.is_empty());
        assert!(host.soloist_commands.lock().is_empty());
        host.spotify.lock().player = Some(reading("spotify:track:p", true, 2_000));
        core.run(&host, Action::Next).await.unwrap();
        assert_eq!(host.spotify.lock().writes(), ["POST me/player/next?device_id=phone"]);
        assert_eq!(core.snapshot().unwrap().output_device_id, "phone");
        assert!(host.engine.lock().ops.is_empty());
    }

    #[tokio::test]
    async fn release_soloist_keeps_external_track_and_follows_paused_phone_handoff() {
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.handle_soloist_event(
            &host,
            active_soloist_snapshot(soloist_item("dj-live"), AI_DJ_CONTEXT_URI, "playing", 4_000, false, "off", 50),
        ).await;
        host.soloist_is_active.store(false, Ordering::Relaxed);
        core.handle_soloist_event(&host, SoloistEvent::DeviceChanged { is_active: false, device_name: "Spotifine".into() }).await;
        // Does not flash stale local t0 while waiting for Spotify cloud to report the phone.
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:dj-live");

        // Even if the handoff arrives paused on Phone, follow_remote mirrors the phone's song & paused state.
        host.spotify.lock().player = Some(reading("spotify:track:dj-live", false, 4_500));
        core.poll_follow_remote(&host).await;
        let followed = core.snapshot().unwrap();
        assert!(!followed.playing);
        assert_eq!(followed.current_uri, "spotify:track:dj-live");
        assert_eq!(followed.output_device_id, "phone");
    }

    #[tokio::test]
    async fn device_discovery_schedules_follow_and_local_play_cancels_it() {
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        let mut phone = device();
        phone["is_active"] = json!(true);
        host.spotify.lock().devices = Some(vec![phone]);
        core.devices(&host, true).await.unwrap();
        assert!(core.follow_remote.lock().is_some());
        core.run(&host, Action::Play).await.unwrap();
        assert!(core.follow_remote.lock().is_none());
    }

    #[test]
    fn local_focus_and_restore_schedule_discovery_without_blocking_transport() {
        // A recursive parking_lot lock blocks the thread, including a Tokio timer.
        let (done, result) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let core = Core::default();
            core.set_visible(true, true);
            assert!(core.follow_remote_due());
            core.clear_follow_remote();
            core.set_visible(false, false);
            assert!(!core.follow_remote_due());
            core.set_visible(true, false);
            assert!(core.follow_remote_due());
            assert!(!core.owns_playback());
            done.send(()).unwrap();
        });
        result.recv_timeout(Duration::from_secs(3)).expect("local focus blocked the router");
        worker.join().unwrap();
    }
}
