//! Spotify Soloist local playback backend: official binary download/update,
//! OS-keyring API key storage, headless daemon supervision, and local WebSocket
//! JSON control/event client.
//!
//! Spotifine never bundles or redistributes Spotify Soloist binaries. When the
//! user selects Soloist, the official release archive is downloaded directly
//! from Spotify's CDN into Spotifine's app data directory, configured via
//! `soloist setup-api-key --data-dir ...` over stdin (keeping the key out of
//! process command lines), and supervised with `--ws 127.0.0.1:0`.

use std::ffi::OsString;
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc, watch, Mutex as AsyncMutex};
use tokio_tungstenite::tungstenite::Message;

use crate::log;
use crate::presentation;
use crate::types::Track;

/// Spotify Connect device name advertised by the managed Soloist daemon.
pub const DEFAULT_DEVICE_NAME: &str = "Spotifine";

/// Default Spotify Soloist streaming quality written to `prefs`.
pub const DEFAULT_AUDIO_QUALITY: &str = "very_high";

/// Normalizes a Soloist streaming quality identifier.
pub fn normalize_audio_quality(raw: &str) -> Result<String, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" | "low" | "normal" | "high" | "very_high" | "lossless" => {
            Ok(raw.trim().to_ascii_lowercase())
        }
        _ => Err(
            "Streaming quality must be one of: auto, low, normal, high, very_high, or lossless."
                .to_owned(),
        ),
    }
}

/// Maps a normalized streaming quality identifier to Spotify's `prefs`
/// `audio.play_bitrate_*_enumeration` value.
pub fn audio_quality_enum_value(quality: &str) -> Option<u8> {
    match quality {
        "auto" => Some(0),
        "low" => Some(1),
        "normal" => Some(2),
        "high" => Some(3),
        "very_high" => Some(4),
        "lossless" => Some(5),
        _ => None,
    }
}

/// Maps Spotify's `prefs` / `PlaybackSettingsService` quality enum (`0..=5`)
/// back to the normalized string identifier.
pub fn audio_quality_from_enum(code: u8) -> Option<&'static str> {
    match code {
        0 => Some("auto"),
        1 => Some("low"),
        2 => Some("normal"),
        3 => Some("high"),
        4 => Some("very_high"),
        5 => Some("lossless"),
        _ => None,
    }
}

/// Exit code documented by Spotify Soloist when a 90-day build has expired.
pub const EXPIRED_EXIT_CODE: i32 = 10;

/// Minimum non-zero cache size accepted by `soloist --cache-size`.
const MIN_CACHE_SIZE_MB: u64 = 100;

/// Maximum time to wait for `ws.addr` and `ws.port` after spawning the daemon.
const WS_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);
const WS_DISCOVERY_POLL: Duration = Duration::from_millis(50);

/// WebSocket healthcheck parameters used to detect a hung/frozen Soloist daemon.
const WS_IDLE_PING_INTERVAL: Duration = Duration::from_secs(15);
const WS_PONG_TIMEOUT: Duration = Duration::from_secs(10);
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const CHILD_KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const RECOVERY_COOLDOWN: Duration = Duration::from_secs(30);

/// Maximum consecutive unexpected daemon crashes before surfacing an error.
const MAX_CRASH_RETRIES: u32 = 3;

/// Marker inside `data_dir` recording that the current key has been installed
/// via `soloist setup-api-key`. Contains no secret material.
const API_KEY_MARKER: &str = ".spotifine_api_key_ready";

/// Cached HTTP validator (`ETag` / `Last-Modified`) for the installed binary,
/// allowing update checks to skip re-downloading when already on the latest build.
const RELEASE_TAG_FILE: &str = ".release_tag";

const VAULT_SERVICE: &str = "spotifine";
const VAULT_USER: &str = "soloist-api-key";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Official Spotify Soloist archive specification for the current platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlatformBuild {
    pub url: &'static str,
    pub binary_name: &'static str,
}

/// Returns the official Spotify CDN download specification for this platform,
/// or `None` when Spotify does not publish a Soloist build for this target.
pub const fn platform_build() -> Option<PlatformBuild> {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        Some(PlatformBuild {
            url: "https://soloist-builds.spotifycdn.com/soloist_release_windows_x86_64.zip",
            binary_name: "soloist.exe",
        })
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Some(PlatformBuild {
            url: "https://soloist-builds.spotifycdn.com/soloist_release_osx_arm64.tar.gz",
            binary_name: "soloist",
        })
    }
    #[cfg(not(any(
        all(windows, target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
    )))]
    {
        None
    }
}

/// Normalizes an audio cache limit in MB to what `soloist --cache-size` accepts:
/// `0` (unlimited) or at least `100`.
pub fn clamp_cache_size_mb(mb: u64) -> u64 {
    if mb == 0 {
        0
    } else {
        mb.max(MIN_CACHE_SIZE_MB)
    }
}

pub fn normalize_device_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err("The Spotify Connect name must be 1–64 characters and cannot contain control characters.".to_owned());
    }
    Ok(name.to_owned())
}

/// Validates a user-pasted Spotify Soloist API key without echoing it in errors.
pub fn validate_api_key(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter your Spotify Soloist API key.".to_owned());
    }
    if trimmed.len() < 16 || trimmed.len() > 512 {
        return Err("That does not look like a valid Spotify Soloist API key.".to_owned());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("The Soloist API key cannot contain spaces or line breaks.".to_owned());
    }
    Ok(trimmed.to_owned())
}

/// App-owned directories for the managed Soloist binary and runtime state.
#[derive(Clone, Debug)]
pub struct SoloistPaths {
    pub binary: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl SoloistPaths {
    pub fn new(root: PathBuf) -> Self {
        let bin_name = platform_build().map_or("soloist", |b| b.binary_name);
        Self {
            binary: root.join("bin").join(bin_name),
            data_dir: root.join("data"),
            cache_dir: root.join("cache"),
        }
    }

    fn ws_addr_path(&self) -> PathBuf {
        self.data_dir.join("ws.addr")
    }

    fn ws_port_path(&self) -> PathBuf {
        self.data_dir.join("ws.port")
    }

    fn key_marker_path(&self) -> PathBuf {
        self.data_dir.join(API_KEY_MARKER)
    }

    fn release_tag_path(&self) -> PathBuf {
        self.binary
            .parent()
            .unwrap_or(self.binary.as_path())
            .join(RELEASE_TAG_FILE)
    }
}

/// Result of checking for or applying a Spotify Soloist binary update.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SoloistUpdateOutcome {
    pub status: SoloistStatus,
    pub updated: bool,
    pub message: String,
}

/// Frontend-facing status snapshot for Spotify Soloist.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SoloistStatus {
    pub supported: bool,
    pub enabled: bool,
    pub installed: bool,
    pub version: String,
    pub has_api_key: bool,
    /// Lifecycle state:
    /// `"off" | "setup_required" | "downloading" | "starting" | "needs_pairing" | "ready" | "updating" | "error"`
    pub state: String,
    pub logged_in: bool,
    pub is_active: bool,
    pub device_name: String,
    pub error: String,
}

impl SoloistStatus {
    fn initial(supported: bool, installed: bool, version: String, has_api_key: bool) -> Self {
        Self {
            supported,
            enabled: false,
            installed,
            version,
            has_api_key,
            state: "off".to_owned(),
            logged_in: false,
            is_active: false,
            device_name: DEFAULT_DEVICE_NAME.to_owned(),
            error: String::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Wire protocol: commands & events
// ---------------------------------------------------------------------------

/// High-level commands sent over Soloist's local JSON WebSocket API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SoloistCommand {
    Activate,
    Play,
    PlayUri(String),
    Pause,
    SkipNext,
    SkipPrev,
    Seek(u32),
    SetVolume(u8),
    SetShuffle(bool),
    /// `"off" | "context" | "track"` — expands to two wire commands.
    SetRepeat(String),
    AddToQueue(String),
    GetState,
    GetQueue(Option<usize>),
    GetAuthState,
}

/// Encodes one high-level command into the exact JSON text frame(s) expected by
/// Spotify Soloist's WebSocket API (verified against `soloist ctl`).
pub fn encode_commands(command: &SoloistCommand) -> Vec<String> {
    match command {
        SoloistCommand::Activate => vec![json!({"type": "command", "command": "activate"}).to_string()],
        SoloistCommand::Play => vec![json!({"type": "command", "command": "play"}).to_string()],
        SoloistCommand::PlayUri(uri) => {
            vec![json!({"type": "command", "command": "play", "uri": uri}).to_string()]
        }
        SoloistCommand::Pause => vec![json!({"type": "command", "command": "pause"}).to_string()],
        SoloistCommand::SkipNext => {
            vec![json!({"type": "command", "command": "skip_next"}).to_string()]
        }
        SoloistCommand::SkipPrev => {
            vec![json!({"type": "command", "command": "skip_prev"}).to_string()]
        }
        SoloistCommand::Seek(position_ms) => vec![json!({
            "type": "command",
            "command": "seek",
            "position_ms": position_ms,
        })
        .to_string()],
        SoloistCommand::SetVolume(volume) => vec![json!({
            "type": "command",
            "command": "set_volume",
            "volume": (*volume).min(100),
        })
        .to_string()],
        SoloistCommand::SetShuffle(enabled) => vec![json!({
            "type": "command",
            "command": "set_shuffle",
            "enabled": enabled,
        })
        .to_string()],
        SoloistCommand::SetRepeat(mode) => match mode.as_str() {
            "track" => vec![
                json!({"type": "command", "command": "set_repeat_context", "enabled": false})
                    .to_string(),
                json!({"type": "command", "command": "set_repeat_track", "enabled": true})
                    .to_string(),
            ],
            "context" => vec![
                json!({"type": "command", "command": "set_repeat_track", "enabled": false})
                    .to_string(),
                json!({"type": "command", "command": "set_repeat_context", "enabled": true})
                    .to_string(),
            ],
            _ => vec![
                json!({"type": "command", "command": "set_repeat_track", "enabled": false})
                    .to_string(),
                json!({"type": "command", "command": "set_repeat_context", "enabled": false})
                    .to_string(),
            ],
        },
        SoloistCommand::AddToQueue(uri) => vec![json!({
            "type": "command",
            "command": "add_to_queue",
            "uri": uri,
        })
        .to_string()],
        SoloistCommand::GetState => {
            vec![json!({"type": "command", "command": "get_state"}).to_string()]
        }
        SoloistCommand::GetQueue(limit) => {
            let payload = match limit {
                Some(n) => json!({"type": "command", "command": "get_queue", "limit": n}),
                None => json!({"type": "command", "command": "get_queue"}),
            };
            vec![payload.to_string()]
        }
        SoloistCommand::GetAuthState => {
            vec![json!({"type": "command", "command": "get_auth_state"}).to_string()]
        }
    }
}

/// Position object emitted in `playback_state` and `position_sync` events.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SoloistPosition {
    pub position_ms: u32,
    pub timestamp_ms: u64,
    pub speed: f64,
}

impl SoloistPosition {
    /// Projects the reported position to the current wall clock when playing
    /// and `timestamp_ms` is a recent epoch timestamp.
    pub fn projected_now(&self, playing: bool) -> u32 {
        // A stopped anchor can arrive before playback_changed. Counting its
        // age as played audio would move the handoff deadline forward.
        if !playing || self.speed == 0.0 || self.timestamp_ms == 0 {
            return self.position_ms;
        }
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        if now_ms <= self.timestamp_ms {
            return self.position_ms;
        }
        let delta = now_ms.saturating_sub(self.timestamp_ms);
        // Ignore implausibly stale timestamps (> 5 minutes) to avoid bogus jumps.
        if delta > 300_000 {
            return self.position_ms;
        }
        let speed = if self.speed.is_finite() && self.speed > 0.0 {
            self.speed
        } else {
            1.0
        };
        let advance = (delta as f64 * speed).round().min(u32::MAX as f64) as u32;
        self.position_ms.saturating_add(advance)
    }
}

/// Common entity envelope used by Soloist for items, contexts, and queue rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SoloistEntity {
    pub uri: String,
    pub entity_type: String,
    pub name: String,
    pub cover_url: String,
    pub parent_uri: String,
    pub parent_name: String,
    pub creator_names: Vec<String>,
    pub creator_ids: Vec<String>,
    pub duration_ms: u32,
    pub explicit: bool,
}

impl SoloistEntity {
    pub fn is_empty(&self) -> bool {
        self.uri.is_empty()
    }

    pub fn to_track(&self) -> Option<Track> {
        if self.uri.is_empty() {
            return None;
        }
        let id = spotify_uri_id(&self.uri).unwrap_or_default().to_owned();
        let album_id = spotify_uri_id(&self.parent_uri).unwrap_or_default().to_owned();
        let artist_id = self.creator_ids.first().cloned().unwrap_or_default();
        Some(Track {
            id,
            uri: self.uri.clone(),
            name: self.name.clone(),
            artist_names: self.creator_names.clone(),
            artist_ids: self.creator_ids.clone(),
            artist_id,
            album_id,
            album_name: self.parent_name.clone(),
            cover_url: self.cover_url.clone(),
            duration_ms: self.duration_ms,
            ..Track::default()
        })
    }

    /// Converts a Soloist entity into a queue `Track` tagged with `context`,
    /// preserving DJ voice commentary segments that lack a standard Spotify URI.
    pub fn to_context_track(&self, context: &str) -> Option<Track> {
        if let Some(mut track) = self.to_track() {
            if track.name.is_empty() {
                track.name = "DJ".to_owned();
            }
            if track.artist_names.is_empty() {
                track.artist_names = vec!["Spotify DJ".to_owned()];
            }
            if track.id.is_empty() {
                track.id = "dj-segment".to_owned();
            }
            track.context = context.to_owned();
            return Some(track);
        }
        if self.name.is_empty() && self.duration_ms == 0 && self.cover_url.is_empty() {
            return None;
        }
        Some(Track {
            id: "dj-commentary".to_owned(),
            uri: "spotify:dj:commentary".to_owned(),
            name: if self.name.is_empty() {
                "DJ Commentary".to_owned()
            } else {
                self.name.clone()
            },
            artist_names: if self.creator_names.is_empty() {
                vec!["Spotify DJ".to_owned()]
            } else {
                self.creator_names.clone()
            },
            artist_ids: self.creator_ids.clone(),
            artist_id: self.creator_ids.first().cloned().unwrap_or_default(),
            album_name: self.parent_name.clone(),
            cover_url: self.cover_url.clone(),
            duration_ms: self.duration_ms,
            context: context.to_owned(),
            ..Track::default()
        })
    }
}

/// Full playback snapshot emitted by Soloist's `playback_state` event.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SoloistSnapshot {
    pub status: String,
    pub item: SoloistEntity,
    pub context: SoloistEntity,
    pub position: SoloistPosition,
    pub volume: u8,
    pub is_active: bool,
    pub shuffle: bool,
    pub repeat: String,
}

/// Parsed inbound WebSocket events from Soloist (plus internal disconnect notice).
#[derive(Clone, Debug, PartialEq)]
pub enum SoloistEvent {
    AuthState {
        logged_in: bool,
        is_active: bool,
        device_name: String,
    },
    PlaybackState(SoloistSnapshot),
    TrackChanged {
        item: SoloistEntity,
    },
    PlaybackChanged {
        status: String,
    },
    PositionSync {
        position: SoloistPosition,
    },
    VolumeChanged {
        volume: u8,
    },
    DeviceChanged {
        is_active: bool,
        device_name: String,
    },
    ContextChanged {
        context: SoloistEntity,
    },
    OptionsChanged {
        shuffle: bool,
        repeat: String,
    },
    QueueChanged {
        upcoming: Vec<SoloistEntity>,
        /// Explicit queue entries precede context and autoplay suggestions.
        first_is_queued: bool,
    },
    CommandResult {
        command: String,
    },
    Error {
        message: String,
    },
    Disconnected,
}

fn spotify_uri_id(uri: &str) -> Option<&str> {
    let mut parts = uri.split(':');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("spotify"), Some(_kind), Some(id), None) if !id.is_empty() => Some(id),
        _ => None,
    }
}

fn pick_cover_url(covers: Option<&Vec<Value>>) -> String {
    let Some(covers) = covers else {
        return String::new();
    };
    let rank = |size: &str| match size {
        "large" => 0,
        "default" => 1,
        "xlarge" => 2,
        "small" => 3,
        _ => 4,
    };
    covers
        .iter()
        .filter_map(|entry| {
            let url = entry.get("url").and_then(Value::as_str)?.trim();
            if url.is_empty() {
                return None;
            }
            let size = entry.get("size").and_then(Value::as_str).unwrap_or("");
            Some((rank(size), url))
        })
        .min_by_key(|(priority, _)| *priority)
        .map(|(_, url)| url.to_owned())
        .unwrap_or_default()
}

fn parse_entity(value: Option<&Value>) -> SoloistEntity {
    let Some(obj) = value.and_then(Value::as_object) else {
        return SoloistEntity::default();
    };
    let uri = obj
        .get("uri")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let entity_type = obj
        .get("entity_type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let decorations = obj.get("decorations");
    let name = decorations
        .and_then(|d| d.get("identity"))
        .and_then(|i| i.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let cover_url = pick_cover_url(
        decorations
            .and_then(|d| d.get("visual_identity"))
            .and_then(|v| v.get("cover"))
            .and_then(Value::as_array),
    );
    let parent_entity = decorations
        .and_then(|d| d.get("parent"))
        .and_then(|p| p.get("entity"));
    let parent_uri = parent_entity
        .and_then(|p| p.get("uri"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let parent_name = parent_entity
        .and_then(|p| p.get("decorations"))
        .and_then(|d| d.get("identity"))
        .and_then(|i| i.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut creator_names = Vec::new();
    let mut creator_ids = Vec::new();
    if let Some(creators) = decorations
        .and_then(|d| d.get("creators"))
        .and_then(Value::as_array)
    {
        for creator in creators {
            let entity = creator.get("entity").unwrap_or(creator);
            let cname = entity
                .get("decorations")
                .and_then(|d| d.get("identity"))
                .and_then(|i| i.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !cname.is_empty() {
                creator_names.push(cname.to_owned());
                let cid = entity
                    .get("uri")
                    .and_then(Value::as_str)
                    .and_then(spotify_uri_id)
                    .unwrap_or_default()
                    .to_owned();
                creator_ids.push(cid);
            }
        }
    }
    let playback = decorations.and_then(|d| d.get("playback"));
    let duration_ms = playback
        .and_then(|p| p.get("duration_ms"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(u64::from(u32::MAX)) as u32;
    let explicit = playback
        .and_then(|p| p.get("content_ratings"))
        .and_then(Value::as_array)
        .is_some_and(|ratings| {
            ratings
                .iter()
                .any(|r| r.as_str().is_some_and(|s| s.eq_ignore_ascii_case("explicit")))
        });
    SoloistEntity {
        uri,
        entity_type,
        name,
        cover_url,
        parent_uri,
        parent_name,
        creator_names,
        creator_ids,
        duration_ms,
        explicit,
    }
}

fn parse_position(value: Option<&Value>) -> SoloistPosition {
    let Some(obj) = value.and_then(Value::as_object) else {
        return SoloistPosition::default();
    };
    SoloistPosition {
        position_ms: obj
            .get("position_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(u64::from(u32::MAX)) as u32,
        timestamp_ms: obj
            .get("timestamp_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        speed: obj.get("speed").and_then(Value::as_f64).unwrap_or(1.0),
    }
}

fn normalize_repeat(raw: Option<&str>) -> String {
    match raw {
        Some("track") => "track".to_owned(),
        Some("context") => "context".to_owned(),
        _ => "off".to_owned(),
    }
}

/// Parses one JSON text frame emitted by Soloist's WebSocket server.
pub fn parse_event(text: &str) -> Option<SoloistEvent> {
    let value: Value = serde_json::from_str(text).ok()?;
    let event_type = value.get("type").and_then(Value::as_str)?;
    match event_type {
        "auth_state" => Some(SoloistEvent::AuthState {
            logged_in: value
                .get("logged_in")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            is_active: value
                .get("is_active")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            device_name: value
                .get("device_name")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_DEVICE_NAME)
                .to_owned(),
        }),
        "playback_state" => {
            let options = value.get("options");
            Some(SoloistEvent::PlaybackState(SoloistSnapshot {
                status: value
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("idle")
                    .to_owned(),
                item: parse_entity(value.get("item")),
                context: parse_entity(value.get("context")),
                position: parse_position(value.get("position")),
                volume: value
                    .get("volume")
                    .and_then(Value::as_u64)
                    .unwrap_or(100)
                    .min(100) as u8,
                is_active: value
                    .get("is_active")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                shuffle: options
                    .and_then(|o| o.get("shuffle"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                repeat: normalize_repeat(
                    options.and_then(|o| o.get("repeat")).and_then(Value::as_str),
                ),
            }))
        }
        "track_changed" => Some(SoloistEvent::TrackChanged {
            item: parse_entity(value.get("item")),
        }),
        "playback_changed" => Some(SoloistEvent::PlaybackChanged {
            status: value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("idle")
                .to_owned(),
        }),
        "position_sync" => Some(SoloistEvent::PositionSync {
            position: parse_position(value.get("position")),
        }),
        "volume_changed" => Some(SoloistEvent::VolumeChanged {
            volume: value
                .get("volume")
                .and_then(Value::as_u64)
                .unwrap_or(100)
                .min(100) as u8,
        }),
        "device_changed" => Some(SoloistEvent::DeviceChanged {
            is_active: value
                .get("is_active")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            device_name: value
                .get("device_name")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_DEVICE_NAME)
                .to_owned(),
        }),
        "context_changed" => Some(SoloistEvent::ContextChanged {
            context: parse_entity(value.get("context")),
        }),
        "options_changed" => {
            let options = value.get("options");
            Some(SoloistEvent::OptionsChanged {
                shuffle: options
                    .and_then(|o| o.get("shuffle"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                repeat: normalize_repeat(
                    options.and_then(|o| o.get("repeat")).and_then(Value::as_str),
                ),
            })
        }
        "queue_changed" => {
            let entries = value.get("upcoming")?.as_array()?;
            let first_is_queued = entries.first().is_some_and(|entry| entry["source"] == "queue");
            let upcoming = entries.iter()
                .map(|entry| parse_entity(entry.get("item").or(Some(entry))))
                .filter(|entity| !entity.is_empty())
                .collect();
            Some(SoloistEvent::QueueChanged { upcoming, first_is_queued })
        }
        "command_result" => Some(SoloistEvent::CommandResult {
            command: value
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        }),
        "error" => Some(SoloistEvent::Error {
            message: value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Spotify Soloist reported an error")
                .to_owned(),
        }),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// OS keyring API key vault
// ---------------------------------------------------------------------------

fn vault() -> Result<keyring::Entry, String> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        keyring::Entry::new(VAULT_SERVICE, VAULT_USER)
            .map_err(|_| "native credential store unavailable".to_owned())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Err("native credential store unavailable on this platform".to_owned())
    }
}

fn load_api_key_sync() -> Result<Option<String>, String> {
    if presentation::active() {
        return Ok(None);
    }
    match vault()?.get_password() {
        Ok(key) if !key.trim().is_empty() => Ok(Some(key)),
        Ok(_) | Err(keyring::Error::NoEntry) => Ok(None),
        Err(_) => Err("could not read the stored Soloist API key".to_owned()),
    }
}

fn save_api_key_sync(key: &str) -> Result<(), String> {
    vault()?
        .set_password(key)
        .map_err(|_| "could not save the Soloist API key to the system credential store".to_owned())
}

fn erase_api_key_sync() -> Result<(), String> {
    match vault()?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(_) => Err("could not remove the stored Soloist API key".to_owned()),
    }
}

async fn vault_blocking<T: Send + 'static>(
    join_error: &'static str,
    op: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(op)
        .await
        .map_err(|_| join_error.to_owned())?
}

// ---------------------------------------------------------------------------
// Binary download, extraction, version probe, and setup-api-key
// ---------------------------------------------------------------------------

struct StagedRelease {
    binary: tempfile::TempPath,
    version: String,
    release_tag: Option<String>,
}

#[cfg(windows)]
fn extract_binary(
    reader: impl std::io::Read + std::io::Seek,
    binary_name: &str,
    file: &mut impl Write,
) -> Result<u64, String> {
    let mut archive = zip::ZipArchive::new(reader)
        .map_err(|e| format!("could not open Spotify Soloist zip archive: {e}"))?;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("could not read archive entry: {e}"))?;
        let name = entry.name().rsplit(['/', '\\']).next().unwrap_or("");
        if name.eq_ignore_ascii_case(binary_name) && !entry.is_dir() {
            return std::io::copy(&mut entry, file)
                .map_err(|e| format!("could not extract Soloist binary: {e}"));
        }
    }
    Err(format!("Spotify Soloist archive did not contain {binary_name}"))
}

#[cfg(not(windows))]
fn extract_binary(
    reader: impl std::io::Read,
    binary_name: &str,
    file: &mut impl Write,
) -> Result<u64, String> {
    let gz = flate2::read::GzDecoder::new(reader);
    let mut archive = tar::Archive::new(gz);
    let entries = archive
        .entries()
        .map_err(|e| format!("could not read Spotify Soloist tar archive: {e}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("could not read archive entry: {e}"))?;
        let path = entry.path().map_err(|e| format!("could not read entry path: {e}"))?;
        if path.file_name().is_some_and(|name| name == binary_name)
            && entry.header().entry_type().is_file()
        {
            return std::io::copy(&mut entry, file)
                .map_err(|e| format!("could not extract Soloist binary: {e}"));
        }
    }
    Err(format!("Spotify Soloist archive did not contain {binary_name}"))
}

// CDN metadata can change without a new executable. Compare in bounded chunks
// so a repackaged archive never interrupts a running playback session.
fn same_binary(installed: &Path, candidate: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let mut old = match std::fs::File::open(installed) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let mut new = std::fs::File::open(candidate)?;
    let mut remaining = new.metadata()?.len();
    if old.metadata()?.len() != remaining {
        return Ok(false);
    }
    let mut a = [0; 32 * 1024];
    let mut b = [0; 32 * 1024];
    while remaining > 0 {
        let len = remaining.min(a.len() as u64) as usize;
        old.read_exact(&mut a[..len])?;
        new.read_exact(&mut b[..len])?;
        if a[..len] != b[..len] {
            return Ok(false);
        }
        remaining -= len as u64;
    }
    Ok(true)
}

fn stage_binary(
    mut archive: std::fs::File,
    binary_name: &str,
    dest: &Path,
) -> Result<Option<tempfile::TempPath>, String> {
    use std::io::Seek;
    archive.rewind().map_err(|e| format!("Could not read Soloist archive: {e}"))?;
    let mut file = tempfile::Builder::new()
        .prefix("soloist-")
        .suffix(std::env::consts::EXE_SUFFIX)
        .tempfile_in(dest.parent().expect("Soloist binary has a parent directory"))
        .map_err(|e| format!("Could not create temporary Soloist binary: {e}"))?;
    if extract_binary(std::io::BufReader::new(archive), binary_name, &mut file)? == 0 {
        return Err("Extracted Soloist binary was empty.".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file().set_permissions(std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("Could not mark Soloist executable: {e}"))?;
    }
    // Close the write handle before trying to run the candidate on Windows.
    let binary = file.into_temp_path();
    if same_binary(dest, &binary).map_err(|e| format!("Could not compare Soloist binaries: {e}"))? {
        return Ok(None);
    }
    Ok(Some(binary))
}

// Windows can keep an executable mapped even after the child has exited.
// In that case MoveFileEx cannot overwrite it, but ReplaceFile can move
// the old image to a backup while publishing the new one at the same path.
#[cfg(windows)]
fn replace_mapped_binary(candidate: &Path, dest: &Path) -> std::io::Result<()> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::Storage::FileSystem::{
        ReplaceFileW, SetFileAttributesW, FILE_ATTRIBUTE_NORMAL,
    };
    let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let backup = dest.with_extension("previous");
    let (to, from, old) = (wide(dest), wide(candidate), wide(&backup));
    // TempPath::persist restores the temporary attribute after a failed move.
    // All buffers below are NUL-terminated and live for both synchronous calls.
    let ok = unsafe {
        SetFileAttributesW(from.as_ptr(), FILE_ATTRIBUTE_NORMAL) != 0
            && ReplaceFileW(to.as_ptr(), from.as_ptr(), old.as_ptr(), 0, ptr::null(), ptr::null()) != 0
    };
    if !ok {
        let err = std::io::Error::last_os_error();
        // ERROR_UNABLE_TO_MOVE_REPLACEMENT_2 leaves the original at the backup path.
        if err.raw_os_error() == Some(1177) {
            std::fs::rename(backup, dest)?;
        }
        return Err(err);
    }
    // A mapped backup may only become removable on the next launch.
    let _ = std::fs::remove_file(backup);
    Ok(())
}

// Retry transient sharing violations. Never unlink the working copy to make room.
fn replace_binary(mut binary: tempfile::TempPath, dest: &Path) -> Result<(), String> {
    let mut delays = [50, 100, 200, 400, 800, 1600].into_iter();
    loop {
        match binary.persist(dest) {
            Ok(()) => return Ok(()),
            Err(e) => {
                #[cfg(windows)]
                if matches!(e.error.raw_os_error(), Some(5 | 1224)) && dest.is_file()
                    && replace_mapped_binary(&e.path, dest).is_ok()
                {
                    return Ok(());
                }
                if cfg!(windows) && matches!(e.error.raw_os_error(), Some(5 | 32 | 33 | 1224)) {
                    if let Some(ms) = delays.next() {
                        binary = e.path;
                        std::thread::sleep(Duration::from_millis(ms));
                        continue;
                    }
                    return Err(format!(
                        "Windows blocked the Soloist update. Close any other copies of Spotifine or Soloist and try again. ({})",
                        e.error
                    ));
                }
                return Err(format!("Could not install Spotify Soloist: {}", e.error));
            }
        }
    }
}

fn configure_hidden(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

#[cfg(windows)]
struct ProcessTreeJob {
    handle: isize,
}

#[cfg(windows)]
impl ProcessTreeJob {
    fn for_child(child: &tokio::process::Child) -> Option<Self> {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        let raw_process = child.raw_handle()?;
        unsafe {
            let job = CreateJobObjectW(None, None).ok()?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if !ok.as_bool() {
                let _ = CloseHandle(job);
                return None;
            }
            if !AssignProcessToJobObject(job, HANDLE(raw_process as isize)).as_bool() {
                let _ = CloseHandle(job);
                return None;
            }
            Some(Self { handle: job.0 })
        }
    }

    fn terminate(self) {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::TerminateJobObject;

        if self.handle != 0 {
            unsafe {
                let _ = TerminateJobObject(HANDLE(self.handle), 1);
            }
        }
        // `Drop` closes `self.handle`.
    }
}

#[cfg(windows)]
impl Drop for ProcessTreeJob {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        if self.handle != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(self.handle));
            }
            self.handle = 0;
        }
    }
}

#[cfg(not(windows))]
struct ProcessTreeJob;

#[cfg(not(windows))]
impl ProcessTreeJob {
    fn for_child(_child: &tokio::process::Child) -> Option<Self> {
        None
    }

    fn terminate(self) {}
}

#[cfg(windows)]
fn terminate_process_subtree(root_pid: u32) {
    use std::collections::HashSet;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};

    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return;
    };
    let mut entry = PROCESSENTRY32W::default();
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut pairs = Vec::new();
    unsafe {
        if Process32FirstW(snapshot, &mut entry).as_bool() {
            loop {
                pairs.push((entry.th32ProcessID, entry.th32ParentProcessID));
                if !Process32NextW(snapshot, &mut entry).as_bool() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }

    let mut pids = HashSet::new();
    pids.insert(root_pid);
    loop {
        let prev = pids.len();
        for &(pid, parent) in &pairs {
            if pids.contains(&parent) {
                pids.insert(pid);
            }
        }
        if pids.len() == prev {
            break;
        }
    }

    for pid in pids {
        if let Ok(proc) = unsafe { OpenProcess(PROCESS_TERMINATE, false, pid) } {
            unsafe {
                let _ = TerminateProcess(proc, 1);
                let _ = CloseHandle(proc);
            }
        }
    }
}

#[cfg(not(windows))]
fn terminate_process_subtree(_root_pid: u32) {}

fn daemon_args(
    paths: &SoloistPaths,
    device_name: &str,
    cache_mb: u64,
    initial_volume: u8,
    exclusive_mode: bool,
    exclusive_output: &str,
) -> Vec<OsString> {
    let mut args = vec![
        "-n".into(), device_name.into(),
        "-D".into(), paths.data_dir.as_os_str().to_owned(),
        "-C".into(), paths.cache_dir.as_os_str().to_owned(),
        "-z".into(), clamp_cache_size_mb(cache_mb).to_string().into(),
        "-i".into(), initial_volume.min(100).to_string().into(),
        "-w".into(), "127.0.0.1:0".into(),
    ];
    if exclusive_mode {
        args.push("--exclusive".into());
        if !exclusive_output.is_empty() {
            args.push("--audio-device".into());
            args.push(exclusive_output.into());
        }
    }
    args
}

// Older Soloist binaries silently accept unknown long options, even alongside
// --version. Require a real option declaration from the binary we will run.
fn advertises_exclusive(help: &str) -> bool {
    help.lines().any(|line| {
        let mut words = line.split_whitespace();
        match words.next() {
            Some("--exclusive") => true,
            Some("-e," | "-e") => words.next() == Some("--exclusive"),
            _ => false,
        }
    })
}

async fn probe_exclusive_support(binary: &Path) -> Result<bool, String> {
    let mut cmd = tokio::process::Command::new(binary);
    cmd.arg("--help").stdin(Stdio::null()).kill_on_drop(true);
    configure_hidden(&mut cmd);
    let output = tokio::time::timeout(Duration::from_secs(5), cmd.output()).await
        .map_err(|_| "Timed out checking Soloist exclusive audio support.")?
        .map_err(|e| format!("Could not check Soloist exclusive audio support: {e}"))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(format!("Soloist --help failed ({}): {}", output.status, stderr.trim()));
    }
    Ok(advertises_exclusive(&String::from_utf8_lossy(&output.stdout)) || advertises_exclusive(&stderr))
}

fn exclusive_failure(message: &str) -> bool {
    let text = message.to_ascii_lowercase();
    // WASAPI can reject the first sample format and accept the next one.
    // Only explicit device failures or a fallback should stop the player.
    text.contains("audclnt_e_device_in_use")
        || text.contains("audclnt_e_exclusive_mode_not_allowed")
        || text.contains("failed to initialize audio device (iaudioclient")
        || text.contains("could not activate iaudioclient")
        || (text.contains("shared") && (text.contains("falling back") || text.contains("fallback")))
        || (text.contains("exclusive")
            && ["error", "failed", "denied", "unavailable", "unsupported", "not supported",
                "unknown option", "not allowed", "could not", "cannot", "unable", "in use", "busy"]
                .iter().any(|needle| text.contains(needle)))
}

// An audio device may only be opened at Play, well after the websocket is ready.
// Report an explicit rejection or fallback immediately, even if the daemon lives on.
async fn read_daemon_stderr(
    stderr: impl tokio::io::AsyncRead + Unpin,
    exclusive_mode: bool,
    failed: mpsc::Sender<String>,
) -> String {
    let mut detail = String::new();
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim();
        if line.is_empty() { continue; }
        log::warn(&format!("soloist: {line}"));
        if exclusive_mode && exclusive_failure(line) {
            let _ = failed.try_send(line.to_owned());
            return line.to_owned();
        }
        // An option error can be followed by the entire CLI usage text.
        if line.starts_with("Error:") || !detail.starts_with("Error:") {
            detail = line.to_owned();
        }
    }
    detail
}

async fn stderr_detail(reader: tokio::task::JoinHandle<String>, fallback: String) -> String {
    // The exit notification can beat the last line from the pipe.
    match tokio::time::timeout(Duration::from_millis(500), reader).await {
        Ok(Ok(detail)) if !detail.is_empty() => format!("Spotify Soloist stopped: {detail}"),
        _ => fallback,
    }
}

async fn probe_version(binary: &Path) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new(binary);
    cmd.arg("--version").stdin(Stdio::null()).kill_on_drop(true);
    configure_hidden(&mut cmd);
    let output = tokio::time::timeout(Duration::from_secs(8), cmd.output()).await
        .map_err(|_| "Timed out checking the Spotify Soloist version.".to_owned())?
        .map_err(|e| format!("Could not check the Spotify Soloist version: {e}"))?;
    let raw = String::from_utf8_lossy(&output.stdout);
    let line = raw.lines().next().unwrap_or_default().trim();
    if !output.status.success() || line.is_empty() {
        return Err("Spotify Soloist did not return a valid version.".to_owned());
    }
    Ok(line.to_owned())
}

/// Runs `soloist setup-api-key --data-dir <data_dir>` piping the API key via
/// stdin so it never appears in process command lines or logs.
async fn apply_api_key_to_data_dir(
    binary: &Path,
    data_dir: &Path,
    marker: &Path,
    api_key: &str,
) -> Result<(), String> {
    tokio::fs::create_dir_all(data_dir)
        .await
        .map_err(|e| format!("could not create Soloist data directory: {e}"))?;
    let mut cmd = tokio::process::Command::new(binary);
    cmd.arg("setup-api-key")
        .arg("--data-dir")
        .arg(data_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    configure_hidden(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("could not start Soloist to save the API key: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let mut payload = String::with_capacity(api_key.len() + 1);
        payload.push_str(api_key);
        payload.push('\n');
        stdin
            .write_all(payload.as_bytes())
            .await
            .map_err(|e| format!("could not pass API key to Soloist: {e}"))?;
        let _ = stdin.shutdown().await;
    }
    let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .map_err(|_| "Timed out while configuring Spotify Soloist API key.".to_owned())?
        .map_err(|e| format!("could not finish Soloist API key setup: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("Soloist rejected the API key");
        return Err(format!("Soloist API key setup failed: {}", detail.trim()));
    }
    let _ = tokio::fs::write(marker, b"1").await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Supervisor & WebSocket client
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ControlState {
    ws_tx: Option<mpsc::Sender<SoloistCommand>>,
    session_id: u64,
    stop_tx: Option<watch::Sender<bool>>,
    child: Option<tokio::process::Child>,
    job: Option<ProcessTreeJob>,
    closed: bool,
}

impl ControlState {
    fn stopping(&self) -> bool {
        self.closed || self.stop_tx.as_ref().is_some_and(|tx| *tx.borrow())
    }
}

#[derive(Clone)]
pub(crate) struct SessionEvent {
    pub(crate) session_id: u64,
    pub(crate) event: SoloistEvent,
}

// Process I/O includes cache and control traffic. It cannot identify a codec.
#[derive(Default)]
struct ProcessIo {
    baseline: Option<(u32, u64, u64)>,
}

impl ProcessIo {
    fn sample(&mut self, pid: u32, read: u64, written: u64) -> u64 {
        match self.baseline {
            Some((previous, r, w)) if previous == pid && read >= r && written >= w => {
                (read - r).saturating_add(written - w)
            }
            _ => {
                self.baseline = Some((pid, read, written));
                0
            }
        }
    }
}

fn read_process_io_bytes(pid: u32) -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{
            GetProcessIoCounters, OpenProcess, IO_COUNTERS, PROCESS_QUERY_LIMITED_INFORMATION,
        };

        let process = unsafe {
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?
        };
        let mut counters = IO_COUNTERS::default();
        let ok = unsafe { GetProcessIoCounters(process, &mut counters) };
        unsafe { let _ = CloseHandle(process); }
        ok.as_bool().then_some((counters.ReadTransferCount, counters.WriteTransferCount))
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        None
    }
}

/// Manages the Spotify Soloist binary, API key, background daemon process, and
/// local WebSocket session.
#[derive(Default)]
struct AudioQualitySyncState {
    /// `(device_id, code)` most recently observed from `cache/device_settings`.
    last_cache: Option<(String, u8)>,
    /// Timestamped quality written by Spotifine to avoid reverting during a
    /// brief Dealer push delay.
    last_write: Option<(u8, Instant)>,
    /// Rate-limit live repair writes per `(device_id, code)` when Soloist's
    /// local cache disagrees with Spotify's `GetSettingsDeviceSelection`.
    last_repair: Option<(String, u8, Instant)>,
    /// Tracks a single unconfirmed live cache/server mismatch so a brief
    /// Spotify replica lag is not overwritten, while a persistent Soloist
    /// local glitch is repaired on the next poll.
    pending_mismatch: Option<(String, u8)>,
    /// Start/login timestamp of the active Soloist process; during
    /// `QUALITY_STARTUP_GUARD`, Soloist is known to reset its local
    /// `cache/device_settings` to `2` (`normal`) before syncing.
    last_session_start: Option<Instant>,
}

/// Outcome of querying Spotify's `GetSettingsDeviceSelection`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerQualityRead {
    /// Server returned a known quality enum (`0..=5`).
    Value(u8),
    /// Server responded without a usable `0..=5` code (omitted or unknown value).
    Unknown,
    /// Query failed (offline, transient error, or device not listed yet).
    Failed,
}

/// Decision returned by [`SoloistManager::plan_quality_refresh`].
#[derive(Debug, PartialEq, Eq)]
pub enum QualityRefreshDecision {
    /// Keep local `settings.json` and `prefs` untouched.
    Keep,
    /// Persist `code` locally without pushing back to Spotify.
    Accept(u8),
    /// Server reports `code` while Soloist's local cache is stale/different:
    /// persist `code` locally and re-push `WriteDeviceValue(code)` to Soloist.
    RepairRemote(u8),
}

const QUALITY_WRITE_GUARD: Duration = Duration::from_secs(10);
const QUALITY_STARTUP_GUARD: Duration = Duration::from_secs(15);
const QUALITY_REPAIR_COOLDOWN: Duration = Duration::from_secs(20);

pub struct SoloistManager {
    paths: SoloistPaths,
    status: Mutex<SoloistStatus>,
    status_tx: broadcast::Sender<SoloistStatus>,
    events_tx: broadcast::Sender<SessionEvent>,
    control: Mutex<ControlState>,
    supervisor_task: AsyncMutex<Option<tokio::task::JoinHandle<()>>>,
    op_lock: AsyncMutex<()>,
    binary_install: Arc<AsyncMutex<()>>,
    cache_limit_mb: AtomicU64,
    exclusive_mode: AtomicBool,
    exclusive_output: Mutex<String>,
    crossfade_ms: AtomicU64,
    audio_quality: Mutex<String>,
    quality_sync: Mutex<AudioQualitySyncState>,
    initial_volume: AtomicU8,
    device_name: Mutex<String>,
    process_io: Mutex<ProcessIo>,
    last_recovery: Mutex<Option<Instant>>,
}

impl SoloistManager {
    /// Creates a manager backed by `root_dir` (normally `data_dir().join("soloist")`).
    /// Never runs synchronous subprocesses or OS keyring prompts on the main thread.
    pub fn new(root_dir: PathBuf, cache_limit_mb: u64) -> Arc<Self> {
        let paths = SoloistPaths::new(root_dir);
        #[cfg(windows)]
        {
            let backup = paths.binary.with_extension("previous");
            if backup.is_file() {
                if paths.binary.is_file() {
                    let _ = std::fs::remove_file(backup);
                } else {
                    let _ = std::fs::rename(backup, &paths.binary);
                }
            }
        }
        let supported = platform_build().is_some();
        let installed = paths.binary.is_file();
        let has_api_key = !presentation::active() && paths.key_marker_path().is_file();
        let (status_tx, _) = broadcast::channel(32);
        let (events_tx, _) = broadcast::channel(32);
        Arc::new(Self {
            paths,
            status: Mutex::new(SoloistStatus::initial(
                supported,
                installed,
                String::new(),
                has_api_key,
            )),
            status_tx,
            events_tx,
            control: Mutex::new(ControlState::default()),
            supervisor_task: AsyncMutex::new(None),
            op_lock: AsyncMutex::new(()),
            binary_install: Arc::new(AsyncMutex::new(())),
            cache_limit_mb: AtomicU64::new(cache_limit_mb),
            exclusive_mode: AtomicBool::new(false),
            exclusive_output: Mutex::new(String::new()),
            crossfade_ms: AtomicU64::new(0),
            audio_quality: Mutex::new(DEFAULT_AUDIO_QUALITY.to_owned()),
            quality_sync: Mutex::new(AudioQualitySyncState::default()),
            initial_volume: AtomicU8::new(100),
            device_name: Mutex::new(DEFAULT_DEVICE_NAME.to_owned()),
            process_io: Mutex::new(ProcessIo::default()),
            last_recovery: Mutex::new(None),
        })
    }

    pub fn process_io_bytes(&self) -> Option<u64> {
        let pid = self.child_pid()?;
        let (read, written) = read_process_io_bytes(pid)?;
        Some(self.process_io.lock().sample(pid, read, written))
    }

    pub fn reset_process_io(&self) {
        *self.process_io.lock() = ProcessIo::default();
    }

    pub fn status(&self) -> SoloistStatus {
        self.status.lock().clone()
    }

    /// Settings can check the installed binary without stopping a running player.
    pub(crate) async fn supports_exclusive(&self) -> Result<bool, String> {
        let _op = self.op_lock.lock().await;
        probe_exclusive_support(&self.paths.binary).await
    }

    /// Returns the OS process ID of the managed `soloist` daemon while running.
    pub fn child_pid(&self) -> Option<u32> {
        self.control.lock().child.as_ref().and_then(tokio::process::Child::id)
    }

    pub fn subscribe_status(&self) -> broadcast::Receiver<SoloistStatus> {
        self.status_tx.subscribe()
    }

    pub(crate) fn subscribe_events(&self) -> broadcast::Receiver<SessionEvent> {
        self.events_tx.subscribe()
    }

    pub fn set_cache_limit_mb(&self, mb: u64) {
        self.cache_limit_mb.store(mb, Ordering::Relaxed);
    }

    pub(crate) fn cache_limit_bytes(&self) -> Option<u64> {
        let mb = self.cache_limit_mb.load(Ordering::Relaxed);
        (mb != 0).then_some(mb * 1024 * 1024)
    }

    pub(crate) fn write_counter(&self) -> Option<(u32, u64)> {
        let pid = self.child_pid()?;
        read_process_io_bytes(pid).map(|(_, written)| (pid, written))
    }

    /// Sets Spotify's crossfade preferences for Soloist (`prefs`) so the daemon
    /// reflects the user's configured duration on startup.
    pub async fn set_crossfade_ms(&self, crossfade_ms: u32) -> Result<(), String> {
        self.crossfade_ms.store(u64::from(crossfade_ms), Ordering::Relaxed);
        self.apply_crossfade_preferences().await
    }

    async fn write_soloist_preferences(&self, preferences: &[(&str, &str)]) -> Result<(), String> {
        let settings_dir = self.paths.data_dir.join("settings");
        tokio::fs::create_dir_all(&settings_dir)
            .await
            .map_err(|error| format!("Could not prepare Soloist preferences: {error}"))?;
        update_soloist_preferences(&settings_dir.join("prefs"), preferences).await?;

        let users_dir = settings_dir.join("Users");
        let mut users = match tokio::fs::read_dir(&users_dir).await {
            Ok(users) => users,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("Could not read Soloist user preferences: {error}")),
        };
        while let Some(entry) = users.next_entry().await.map_err(|error| {
            format!("Could not read Soloist user preferences: {error}")
        })? {
            if entry.file_type().await.map(|kind| kind.is_dir()).unwrap_or(false) {
                update_soloist_preferences(&entry.path().join("prefs"), preferences).await?;
            }
        }
        Ok(())
    }

    async fn apply_crossfade_preferences(&self) -> Result<(), String> {
        let crossfade_ms = self.crossfade_ms.load(Ordering::Relaxed) as u32;
        let enabled = crossfade_ms > 0;
        let crossfade_time = crossfade_ms.to_string();
        let preferences = [
            ("audio.crossfade_v2", if enabled { "1" } else { "0" }),
            ("audio.crossfade.time_v2", crossfade_time.as_str()),
        ];
        self.write_soloist_preferences(&preferences).await
    }

    async fn apply_audio_quality_preferences(&self) -> Result<(), String> {
        let quality = self.audio_quality.lock().clone();
        let code = audio_quality_enum_value(&quality).unwrap_or(0).to_string();
        let preferences = [
            ("audio.play_bitrate_non_metered_migrated", "true"),
            ("audio.play_bitrate_enumeration", code.as_str()),
            ("audio.play_bitrate_non_metered_enumeration", code.as_str()),
        ];
        self.write_soloist_preferences(&preferences).await
    }

    /// Reads Soloist's persisted Connect device ID from `data/.device_id`.
    pub async fn device_id(&self) -> Option<String> {
        let raw = tokio::fs::read_to_string(self.paths.data_dir.join(".device_id"))
            .await
            .ok()?;
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    /// Reads `(device_id, code)` from Soloist's live `data/cache/device_settings`
    /// cache for its active `.device_id`.
    pub async fn read_cached_audio_quality_entry(&self) -> Option<(String, u8)> {
        let device_id = self.device_id().await?;
        let bytes = tokio::fs::read(self.paths.data_dir.join("cache").join("device_settings"))
            .await
            .ok()?;
        let code = renderer_engine::parse_cached_device_quality(&bytes, &device_id)?;
        Some((device_id, code))
    }

    #[cfg(test)]
    pub async fn read_cached_audio_quality(&self) -> Option<String> {
        let (_, code) = self.read_cached_audio_quality_entry().await?;
        audio_quality_from_enum(code).map(str::to_owned)
    }

    pub fn note_quality_session_start(&self) {
        let mut sync = self.quality_sync.lock();
        sync.last_session_start = Some(Instant::now());
        sync.pending_mismatch = None;
        sync.last_repair = None;
    }

    pub fn note_quality_write(&self, code: u8) {
        self.quality_sync.lock().last_write = Some((code, Instant::now()));
    }

    pub fn clear_quality_write(&self, code: u8) {
        let mut sync = self.quality_sync.lock();
        if matches!(sync.last_write, Some((w, _)) if w == code) {
            sync.last_write = None;
        }
    }

    pub fn needs_server_quality_check(
        &self,
        cached: Option<&(String, u8)>,
        settings_code: u8,
        now: Instant,
    ) -> bool {
        let sync = self.quality_sync.lock();
        let Some((did, code)) = cached else {
            return true;
        };
        let Some((prev_did, prev_code)) = sync.last_cache.as_ref() else {
            return true;
        };
        if prev_did != did || *code != settings_code {
            return true;
        }
        if *prev_code != *code {
            if sync
                .last_session_start
                .is_some_and(|at| now.duration_since(at) < QUALITY_STARTUP_GUARD)
            {
                return true;
            }
            if let Some((w, at)) = sync.last_write {
                if now.duration_since(at) < QUALITY_WRITE_GUARD && *code != w {
                    return true;
                }
            }
        }
        false
    }

    /// Reconciles Soloist's local `cache/device_settings` with Spotify's
    /// `GetSettingsDeviceSelection` so a stale startup cache never resets
    /// `settings.json` back to an older quality (e.g. `normal`).
    pub fn plan_quality_refresh(
        &self,
        cached: Option<(String, u8)>,
        server: ServerQualityRead,
        settings_code: u8,
        now: Instant,
    ) -> QualityRefreshDecision {
        let mut sync = self.quality_sync.lock();
        if let Some((w, at)) = sync.last_write {
            if now.duration_since(at) >= QUALITY_WRITE_GUARD
                || cached.as_ref().map(|(_, c)| *c) == Some(w)
            {
                sync.last_write = None;
            }
        }
        let server_code = match server {
            ServerQualityRead::Value(code) => Some(code),
            ServerQualityRead::Unknown | ServerQualityRead::Failed => None,
        };
        let in_startup_window = sync
            .last_session_start
            .is_some_and(|at| now.duration_since(at) < QUALITY_STARTUP_GUARD);
        let prev_cache = sync.last_cache.clone();
        let cache_changed_live = match (&prev_cache, &cached) {
            (Some((pd, pc)), Some((cd, cc))) => pd == cd && pc != cc,
            _ => false,
        };
        if cache_changed_live {
            let (cd, c) = cached.as_ref().unwrap().clone();
            if in_startup_window {
                // Soloist can reset cache/device_settings to 2 (normal) during startup;
                // never treat that as a phone change.
                if let Some(s) = server_code {
                    sync.pending_mismatch = None;
                    sync.last_cache = cached;
                    if let Some((w, _)) = sync.last_write {
                        if s != w {
                            return QualityRefreshDecision::Keep;
                        }
                    }
                    if c != s {
                        let cooled_down = match sync.last_repair.as_ref() {
                            Some((rd, rc, at)) => {
                                rd != &cd
                                    || *rc != s
                                    || now.duration_since(*at) >= QUALITY_REPAIR_COOLDOWN
                            }
                            None => true,
                        };
                        if cooled_down {
                            sync.last_repair = Some((cd, s, now));
                            return QualityRefreshDecision::RepairRemote(s);
                        }
                    }
                    return if s == settings_code {
                        QualityRefreshDecision::Keep
                    } else {
                        QualityRefreshDecision::Accept(s)
                    };
                }
                return QualityRefreshDecision::Keep;
            }
            if server == ServerQualityRead::Failed {
                return QualityRefreshDecision::Keep;
            }
            if let Some((w, _)) = sync.last_write {
                if c != w {
                    if server_code == Some(c) {
                        sync.last_write = None;
                        sync.pending_mismatch = None;
                        sync.last_cache = cached;
                        return if c == settings_code {
                            QualityRefreshDecision::Keep
                        } else {
                            QualityRefreshDecision::Accept(c)
                        };
                    }
                    return QualityRefreshDecision::Keep;
                }
            }
            if let Some(s) = server_code {
                if s != c {
                    // Defer once in case a genuine phone change hasn't reached the
                    // read endpoint yet; if it persists on the next poll, let the
                    // server-authority block repair Soloist instead of overwriting settings.
                    if sync.pending_mismatch.as_ref() != Some(&(cd.clone(), c)) {
                        sync.pending_mismatch = Some((cd, c));
                        return QualityRefreshDecision::Keep;
                    }
                }
            }
            if server == ServerQualityRead::Unknown || server_code == Some(c) {
                sync.pending_mismatch = None;
                sync.last_cache = cached;
                return if c == settings_code {
                    QualityRefreshDecision::Keep
                } else {
                    QualityRefreshDecision::Accept(c)
                };
            }
        }
        sync.pending_mismatch = None;
        if let Some(s) = server_code {
            let cached_code = cached.as_ref().map(|(_, c)| *c);
            let cached_did = cached.as_ref().map(|(d, _)| d.clone());
            sync.last_cache = cached;
            if let Some((w, _)) = sync.last_write {
                if s != w {
                    return QualityRefreshDecision::Keep;
                }
            }
            if cached_code != Some(s) {
                let did = cached_did.unwrap_or_default();
                let cooled_down = match sync.last_repair.as_ref() {
                    Some((rd, rc, at)) => {
                        rd != &did
                            || *rc != s
                            || now.duration_since(*at) >= QUALITY_REPAIR_COOLDOWN
                    }
                    None => true,
                };
                if cooled_down {
                    sync.last_repair = Some((did, s, now));
                    return QualityRefreshDecision::RepairRemote(s);
                }
            }
            if s == settings_code && cached_code == Some(s) {
                return QualityRefreshDecision::Keep;
            }
            return QualityRefreshDecision::Accept(s);
        }
        // Without a valid server answer on first read (or unchanged cache),
        // never let a stale local cache overwrite the user's saved setting.
        if prev_cache.as_ref().map(|(d, _)| d.as_str())
            != cached.as_ref().map(|(d, _)| d.as_str())
        {
            sync.last_cache = cached;
        }
        QualityRefreshDecision::Keep
    }

    /// Sets Spotify's streaming quality preference for Soloist (`prefs`) so
    /// startup reflects the user's choice. Live changes are synced directly via
    /// Spotify's `PlaybackSettingsService/WriteDeviceValue` without restarting.
    pub async fn set_audio_quality(self: &Arc<Self>, raw_quality: String) -> Result<SoloistStatus, String> {
        let quality = normalize_audio_quality(&raw_quality)?;
        let _op = self.op_lock.lock().await;
        *self.audio_quality.lock() = quality;
        self.apply_audio_quality_preferences().await?;
        Ok(self.status())
    }

    pub fn set_initial_volume(&self, volume: u8) {
        self.initial_volume
            .store(volume.min(100), Ordering::Relaxed);
    }

    pub async fn set_device_name(self: &Arc<Self>, raw_name: String) -> Result<SoloistStatus, String> {
        let name = normalize_device_name(&raw_name)?;
        let _op = self.op_lock.lock().await;
        if *self.device_name.lock() == name {
            return Ok(self.status());
        }
        *self.device_name.lock() = name.clone();
        self.update_status(|status| status.device_name = name);
        self.restart_if_configured_locked().await;
        Ok(self.status())
    }

    /// An empty WASAPI endpoint ID lets Soloist follow the system default.
    pub(crate) async fn set_exclusive_output(self: &Arc<Self>, id: String) {
        let _op = self.op_lock.lock().await;
        {
            let mut current = self.exclusive_output.lock();
            if *current == id {
                return;
            }
            *current = id;
        }
        if self.exclusive_mode.load(Ordering::Relaxed) {
            self.restart_if_configured_locked().await;
        }
    }

    pub(crate) async fn set_exclusive_mode(self: &Arc<Self>, enabled: bool) {
        let _op = self.op_lock.lock().await;
        if self.exclusive_mode.swap(enabled, Ordering::Relaxed) == enabled {
            return;
        }
        self.restart_if_configured_locked().await;
    }

    async fn restart_if_configured_locked(self: &Arc<Self>) {
        let current = self.status();
        if current.enabled && current.has_api_key {
            self.stop_locked().await;
            self.update_status(|status| {
                status.state = "starting".to_owned();
                status.logged_in = false;
                status.is_active = false;
                status.error.clear();
            });
            self.start_supervisor_locked().await;
        }
    }

    pub fn is_connected(&self) -> bool {
        self.control.lock().ws_tx.is_some()
    }

    pub(crate) fn session_id(&self) -> u64 {
        self.control.lock().session_id
    }

    fn update_status(&self, mutate: impl FnOnce(&mut SoloistStatus)) -> SoloistStatus {
        let (changed, next) = {
            let mut guard = self.status.lock();
            let before = guard.clone();
            mutate(&mut guard);
            let changed = *guard != before;
            (changed, guard.clone())
        };
        if changed {
            let _ = self.status_tx.send(next.clone());
        }
        next
    }

    /// Sends only to the session the caller prepared its command for.
    pub(crate) async fn send(&self, session_id: u64, command: SoloistCommand) -> Result<(), String> {
        let tx = {
            let ctl = self.control.lock();
            if ctl.session_id != session_id {
                return Err("Spotify Soloist disconnected. Try again in a moment.".to_owned());
            }
            ctl.ws_tx.clone()
        };
        let Some(tx) = tx else {
            return Err(self.not_ready_message());
        };
        tx.send(command)
            .await
            .map_err(|_| self.not_ready_message())
    }

    /// Check the daemon immediately before a URI-less resume. A cached
    /// device_changed event can predate a transfer on another client.
    pub(crate) async fn confirm_active(&self, session_id: u64) -> Result<bool, String> {
        const UNCONFIRMED: &str = "Could not confirm the Spotify Connect device. Try again.";
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut events = self.subscribe_events();
            self.send(session_id, SoloistCommand::GetAuthState).await?;
            loop {
                let event = events.recv().await.map_err(|_| UNCONFIRMED.to_owned())?;
                if event.session_id != session_id || self.session_id() != session_id {
                    return Err(UNCONFIRMED.to_owned());
                }
                match event.event {
                    SoloistEvent::AuthState { logged_in: true, is_active, .. } => {
                        return Ok(is_active && self.status.lock().is_active);
                    }
                    SoloistEvent::Disconnected | SoloistEvent::AuthState { .. } => return Err(self.not_ready_message()),
                    SoloistEvent::Error { message } => return Err(message),
                    _ => {}
                }
            }
        }).await.map_err(|_| UNCONFIRMED.to_owned())?
    }

    /// Activate once without starting playback. Only a fresh active event
    /// confirms the handoff. A live session that stays unconfirmed returns false.
    pub(crate) async fn activate(&self, session_id: u64) -> Result<bool, String> {
        const DISCONNECTED: &str = "Spotify Soloist disconnected. Try again in a moment.";
        let session_active = || {
            let ctl = self.control.lock();
            if ctl.session_id != session_id || ctl.stopping()
                || ctl.ws_tx.as_ref().is_none_or(|tx| tx.is_closed())
            {
                return Err(DISCONNECTED.to_owned());
            }
            let status = self.status.lock();
            if !status.logged_in {
                drop(status);
                return Err(self.not_ready_message());
            }
            Ok(status.is_active)
        };
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            let mut events = self.subscribe_events();
            self.send(session_id, SoloistCommand::Activate).await?;
            // The first reply can still describe the phone, and neither an
            // acknowledgement nor device_changed is guaranteed. Probe on an
            // independent timer so unrelated events cannot delay the checks.
            let mut queried = false;
            let mut probe_at = tokio::time::Instant::now() + Duration::from_millis(250);
            let mut delay = Duration::from_millis(350);
            loop {
                tokio::select! {
                    _ = tokio::time::sleep_until(probe_at) => {}
                    event = events.recv() => {
                        let event = event.map_err(|_| "Could not confirm the Spotify Connect device. Try again.".to_owned())?;
                        if event.session_id != session_id {
                            return Err(DISCONNECTED.to_owned());
                        }
                        match event.event {
                            SoloistEvent::Disconnected => return Err(DISCONNECTED.to_owned()),
                            SoloistEvent::AuthState { logged_in: false, .. } => return Err(self.not_ready_message()),
                            SoloistEvent::Error { message } => return Err(message),
                            SoloistEvent::CommandResult { command } if command == "activate" && !queried => {}
                            SoloistEvent::AuthState { is_active: true, .. }
                            | SoloistEvent::DeviceChanged { is_active: true, .. }
                            | SoloistEvent::PlaybackState(SoloistSnapshot { is_active: true, .. }) if queried => {
                                // The WebSocket reader can already have superseded the event.
                                if session_active()? { return Ok(true); }
                                continue;
                            }
                            _ => continue,
                        }
                    }
                }
                self.send(session_id, SoloistCommand::GetAuthState).await?;
                queried = true;
                probe_at = tokio::time::Instant::now() + delay;
                delay *= 2;
            }
        }).await;
        match result {
            Ok(outcome) => outcome,
            Err(_) => session_active().map(|_| false),
        }
    }

    /// Returns a clear user-facing explanation when Soloist cannot yet play.
    pub fn not_ready_message(&self) -> String {
        let status = self.status();
        if !status.supported {
            return "Spotify Soloist is not supported on this platform.".to_owned();
        }
        if !status.has_api_key {
            return "Add your Spotify Soloist API key in Settings to use Soloist playback."
                .to_owned();
        }
        match status.state.as_str() {
            "downloading" => "Spotify Soloist is still downloading. Try again in a moment."
                .to_owned(),
            "updating" => "Spotify Soloist is updating. Try again in a moment.".to_owned(),
            "starting" => "Spotify Soloist is starting up. Try again in a moment.".to_owned(),
            "needs_pairing" => format!(
                "Pair once in the Spotify app: select \"{}\" in Spotify's device picker to start Soloist playback.",
                status.device_name
            ),
            "error" if !status.error.is_empty() => status.error,
            _ => "Spotify Soloist is not connected yet.".to_owned(),
        }
    }

    /// Enables or disables the managed Soloist daemon.
    pub(crate) async fn set_enabled(self: &Arc<Self>, enabled: bool) -> SoloistStatus {
        let _op = self.op_lock.lock().await;
        if presentation::active() {
            return self.update_status(|s| {
                s.enabled = false;
                s.state = "off".to_owned();
            });
        }
        if !enabled {
            self.stop_locked().await;
            return self.update_status(|s| {
                s.enabled = false;
                s.state = "off".to_owned();
                s.logged_in = false;
                s.is_active = false;
                s.error.clear();
            });
        }
        let current = self.status();
        if current.enabled || !current.supported {
            return current;
        }
        let has_key = self.refresh_has_api_key().await;
        let installed = self.paths.binary.is_file();
        let status = self.update_status(|s| {
            s.enabled = true;
            s.has_api_key = has_key;
            s.installed = installed;
            s.error.clear();
            s.state = if !has_key {
                "setup_required".to_owned()
            } else if installed {
                "starting".to_owned()
            } else {
                "downloading".to_owned()
            };
        });
        if !has_key {
            return status;
        }
        self.start_supervisor_locked().await;
        self.status()
    }

    /// Saves a Soloist API key into the OS credential store, configures Soloist
    /// via stdin when installed, and starts/restarts the daemon if enabled.
    pub async fn set_api_key(self: &Arc<Self>, raw_key: String) -> Result<SoloistStatus, String> {
        let _op = self.op_lock.lock().await;
        let key = validate_api_key(&raw_key)?;
        let key_for_vault = key.clone();
        vault_blocking("Soloist credential store task failed", move || {
            save_api_key_sync(&key_for_vault)
        })
        .await?;
        let _ = tokio::fs::remove_file(self.paths.key_marker_path()).await;
        let installed = self.paths.binary.is_file();
        let enabled = self.status.lock().enabled;
        self.update_status(|s| {
            s.has_api_key = true;
            s.installed = installed;
            s.error.clear();
            if enabled {
                s.state = if installed {
                    "starting".to_owned()
                } else {
                    "downloading".to_owned()
                };
            }
        });
        if enabled {
            self.stop_locked().await;
            self.start_supervisor_locked().await;
        } else if installed {
            apply_api_key_to_data_dir(
                &self.paths.binary,
                &self.paths.data_dir,
                &self.paths.key_marker_path(),
                &key,
            )
            .await?;
        }
        Ok(self.status())
    }

    /// Removes the stored API key and stops any running Soloist daemon.
    pub async fn clear_api_key(self: &Arc<Self>) -> Result<SoloistStatus, String> {
        let _op = self.op_lock.lock().await;
        self.stop_locked().await;
        vault_blocking("Soloist credential store task failed", erase_api_key_sync).await?;
        if self.paths.data_dir.exists() {
            let _ = tokio::fs::remove_dir_all(&self.paths.data_dir).await;
        }
        Ok(self.update_status(|s| {
            s.has_api_key = false;
            s.logged_in = false;
            s.is_active = false;
            s.error.clear();
            s.state = if s.enabled {
                "setup_required".to_owned()
            } else {
                "off".to_owned()
            };
        }))
    }

    /// A manual check must not change the player's state until a different,
    /// runnable executable is ready. The UI tracks the pending check separately.
    pub async fn install_or_update(self: &Arc<Self>) -> Result<SoloistUpdateOutcome, String> {
        let _op = self.op_lock.lock().await;
        let build = platform_build()
            .ok_or_else(|| "Spotify Soloist has no official build for this platform.".to_owned())?;
        let install = Arc::clone(&self.binary_install).lock_owned().await;
        let already_installed = self.paths.binary.is_file();
        let cached_tag = if already_installed {
            tokio::fs::read_to_string(self.paths.release_tag_path()).await.ok()
        } else {
            None
        };
        let latest = || SoloistUpdateOutcome {
            status: self.status(),
            updated: false,
            message: "Already on the latest version.".to_owned(),
        };
        if let Some(tag) = cached_tag.as_deref().map(str::trim).filter(|tag| !tag.is_empty()) {
            if let Ok(resp) = Self::build_http_client().head(build.url).send().await {
                if resp.status().is_success() && response_release_tag(&resp).as_deref() == Some(tag) {
                    return Ok(latest());
                }
            }
        }
        let Some(release) = self.prepare_update(build).await? else {
            return Ok(latest());
        };
        self.apply_manual_update(release, install).await?;
        Ok(SoloistUpdateOutcome {
            status: self.status(),
            updated: true,
            message: if already_installed {
                "Updated to the latest version.".to_owned()
            } else {
                "Downloaded Spotify Soloist.".to_owned()
            },
        })
    }

    async fn apply_manual_update(
        self: &Arc<Self>,
        release: StagedRelease,
        install: tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<(), String> {
        self.stop_supervisor().await;
        self.update_status(|s| {
            s.state = "updating".to_owned();
            s.logged_in = false;
            s.is_active = false;
            s.error.clear();
        });
        let result = self.commit_update(release, install).await;

        // A failed swap leaves the previous executable and version intact.
        // Restart it before reporting the update error to the settings view.
        let installed = self.paths.binary.is_file();
        let status = self.update_status(|s| {
            s.installed = installed;
            if !s.enabled {
                s.state = "off".to_owned();
            } else if !s.has_api_key {
                s.state = "setup_required".to_owned();
            } else if installed {
                s.state = "starting".to_owned();
            } else if let Err(error) = &result {
                s.state = "error".to_owned();
                s.error = error.clone();
            }
        });
        if status.enabled && status.has_api_key && installed {
            self.start_supervisor_locked().await;
        }
        result
    }

    /// Clears the paired Spotify Connect session in Soloist's data directory
    /// while keeping the API key, then restarts so the user can re-pair.
    pub async fn reset_session(self: &Arc<Self>) -> Result<SoloistStatus, String> {
        let _op = self.op_lock.lock().await;
        let was_enabled = self.status.lock().enabled;
        self.stop_locked().await;
        if self.paths.data_dir.exists() {
            let _ = tokio::fs::remove_dir_all(&self.paths.data_dir).await;
        }
        self.update_status(|s| {
            s.logged_in = false;
            s.is_active = false;
            s.error.clear();
        });
        if was_enabled && self.status.lock().has_api_key {
            self.start_supervisor_locked().await;
        }
        Ok(self.status())
    }

    /// Triggers an asynchronous kill + restart of the Soloist daemon when a
    /// problem is detected (e.g. hung playback or fatal daemon error), guarded
    /// by a cooldown so repeated failures cannot cause a tight restart loop.
    pub fn trigger_recovery(self: &Arc<Self>, reason: impl Into<String>) -> bool {
        let reason = reason.into();
        {
            let status = self.status.lock();
            if !status.enabled || !status.has_api_key || !status.supported {
                return false;
            }
        }
        if self.control.lock().closed {
            return false;
        }
        let now = Instant::now();
        {
            let mut last = self.last_recovery.lock();
            if last.is_some_and(|at| now.saturating_duration_since(at) < RECOVERY_COOLDOWN) {
                return false;
            }
            *last = Some(now);
        }
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            manager.recover_now(&reason).await;
        });
        true
    }

    async fn recover_now(self: &Arc<Self>, reason: &str) {
        let Ok(_op) = self.op_lock.try_lock() else {
            return;
        };
        let status = self.status();
        if !status.enabled || !status.has_api_key || self.control.lock().closed {
            return;
        }
        log::warn(&format!("killing and restarting Spotify Soloist: {reason}"));
        self.stop_locked().await;
        if self.control.lock().closed {
            return;
        }
        self.update_status(|s| {
            s.state = "starting".to_owned();
            s.logged_in = false;
            s.is_active = false;
            s.error.clear();
        });
        self.start_supervisor_locked().await;
    }

    /// Synchronously stops any running Soloist child process (and its process
    /// tree on Windows) on app exit so no orphan daemon is ever left behind.
    pub fn shutdown_sync(&self) {
        let mut ctl = self.control.lock();
        ctl.closed = true;
        self.request_stop(&mut ctl);
        if let Some(mut child) = ctl.child.take() {
            let _ = child.try_wait();
        }
        drop(ctl);
        let _ = std::fs::remove_file(self.paths.ws_addr_path());
        let _ = std::fs::remove_file(self.paths.ws_port_path());
    }

    async fn refresh_has_api_key(&self) -> bool {
        if self.paths.key_marker_path().is_file() {
            return true;
        }
        vault_blocking("Soloist credential read failed", load_api_key_sync)
            .await
            .ok()
            .flatten()
            .is_some()
    }

    fn request_stop(&self, ctl: &mut ControlState) {
        if let Some(tx) = &ctl.stop_tx {
            tx.send_replace(true);
        }
        self.end_session(ctl);
        if let Some(job) = ctl.job.take() {
            job.terminate();
        }
        if let Some(child) = ctl.child.as_mut() {
            let pid = child.id();
            if let Some(pid) = pid {
                terminate_process_subtree(pid);
            }
            let _ = child.start_kill();
        }
    }

    fn end_session(&self, ctl: &mut ControlState) {
        if ctl.ws_tx.take().is_none() {
            return;
        }
        // Advance on disconnect, before any replacement session can be used.
        ctl.session_id = ctl.session_id.wrapping_add(1);
        self.update_status(|s| {
            s.logged_in = false;
            s.is_active = false;
        });
        let _ = self.events_tx.send(SessionEvent {
            session_id: ctl.session_id,
            event: SoloistEvent::Disconnected,
        });
    }

    // The manual updater already owns binary_install while it stops the daemon.
    async fn stop_supervisor(&self) {
        self.request_stop(&mut self.control.lock());
        let mut task = self.supervisor_task.lock().await;
        if let Some(handle) = task.as_mut() {
            let _ = handle.await;
            *task = None;
        }
    }

    async fn stop_locked(&self) {
        self.stop_supervisor().await;
        // A stopped supervisor may have dispatched a swap to the blocking
        // pool. Don't let it race the next lifecycle operation.
        let _install = self.binary_install.lock().await;
    }

    /// Holds the lifecycle lock so a backend change cannot restart the daemon
    /// halfway through audio cache deletion.
    pub(crate) async fn with_cache_stopped<T, F: Future<Output = T>>(
        self: &Arc<Self>,
        clear: F,
    ) -> T {
        let _op = self.op_lock.lock().await;
        self.stop_locked().await;
        let result = clear.await;
        let status = self.status();
        if status.enabled && status.has_api_key {
            self.start_supervisor_locked().await;
        }
        result
    }

    fn build_http_client() -> reqwest::Client {
        reqwest::Client::builder()
            .user_agent("Spotifine")
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(120))
            .pool_max_idle_per_host(1)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    }

    async fn prepare_update(&self, build: PlatformBuild) -> Result<Option<StagedRelease>, String> {
        log::info(&format!("downloading Spotify Soloist from {}", build.url));
        let mut response = Self::build_http_client()
            .get(build.url)
            .send()
            .await
            .map_err(|e| format!("Could not download Spotify Soloist: {e}"))?;
        if !response.status().is_success() {
            return Err(format!(
                "Spotify Soloist download returned HTTP {}",
                response.status().as_u16()
            ));
        }
        let release_tag = response_release_tag(&response);
        let parent = self.paths.binary.parent().expect("Soloist binary has a parent directory");
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("Could not create Soloist directory: {e}"))?;
        let archive = tempfile::tempfile_in(parent)
            .map_err(|e| format!("Could not create temporary Soloist archive: {e}"))?;
        let mut file = tokio::fs::File::from_std(archive);
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| format!("Could not read Spotify Soloist download: {e}"))?
        {
            file.write_all(&chunk)
                .await
                .map_err(|e| format!("Could not write temporary Soloist archive: {e}"))?;
        }
        file.flush()
            .await
            .map_err(|e| format!("Could not flush temporary Soloist archive: {e}"))?;
        let archive = file.into_std().await;
        let dest = self.paths.binary.clone();
        let staged = tokio::task::spawn_blocking(move || stage_binary(archive, build.binary_name, &dest))
            .await
            .map_err(|e| format!("Soloist extraction task failed: {e}"))??;
        let Some(binary) = staged else {
            self.cache_release_tag(release_tag).await;
            return Ok(None);
        };
        let version = probe_version(&binary).await?;
        Ok(Some(StagedRelease { binary, version, release_tag }))
    }

    async fn cache_release_tag(&self, tag: Option<String>) {
        let path = self.paths.release_tag_path();
        if let Some(tag) = tag {
            let _ = tokio::fs::write(path, tag).await;
        } else {
            let _ = tokio::fs::remove_file(path).await;
        }
    }

    async fn commit_update(
        &self,
        release: StagedRelease,
        install: tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<(), String> {
        let StagedRelease { binary, version, release_tag } = release;
        let dest = self.paths.binary.clone();
        let _install = tokio::task::spawn_blocking(move || {
            replace_binary(binary, &dest)?;
            Ok::<_, String>(install)
        })
        .await
        .map_err(|e| format!("Soloist installation task failed: {e}"))??;
        self.cache_release_tag(release_tag).await;
        log::info(&format!("installed Spotify Soloist: {version}"));
        self.update_status(|s| {
            s.installed = true;
            s.version = version;
            s.error.clear();
        });
        Ok(())
    }

    async fn download_and_extract(&self, phase: &str) -> Result<(), String> {
        let build = platform_build()
            .ok_or_else(|| "Spotify Soloist has no official build for this platform.".to_owned())?;
        let install = Arc::clone(&self.binary_install).lock_owned().await;
        self.update_status(|s| {
            s.state = phase.to_owned();
            s.error.clear();
        });
        if let Some(release) = self.prepare_update(build).await? {
            self.commit_update(release, install).await?;
        }
        Ok(())
    }

    async fn ensure_key_applied(&self) -> Result<(), String> {
        if self.paths.key_marker_path().is_file() {
            return Ok(());
        }
        let key = vault_blocking("Soloist credential read failed", load_api_key_sync)
            .await?
            .ok_or_else(|| {
                "No Spotify Soloist API key saved. Paste your key in Settings.".to_owned()
            })?;
        apply_api_key_to_data_dir(
            &self.paths.binary,
            &self.paths.data_dir,
            &self.paths.key_marker_path(),
            &key,
        )
        .await
    }

    async fn start_supervisor_locked(self: &Arc<Self>) {
        self.start_task_locked(Self::run_supervisor).await;
    }

    async fn start_task_locked<F: Future<Output = ()> + Send + 'static>(
        self: &Arc<Self>,
        run: impl FnOnce(Arc<Self>) -> F,
    ) {
        self.stop_locked().await;
        let mut task = self.supervisor_task.lock().await;
        let mut ctl = self.control.lock();
        if ctl.closed {
            return;
        }
        let (stop_tx, mut stop_rx) = watch::channel(false);
        ctl.stop_tx = Some(stop_tx);
        let run = run(Arc::clone(self));
        let manager = Arc::clone(self);
        *task = Some(tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = stop_rx.changed() => {}
                _ = run => {}
            }
            manager.end_session(&mut manager.control.lock());
            manager.kill_child().await;
        }));
    }

    async fn run_supervisor(self: Arc<Self>) {
        if !self.paths.binary.is_file() {
            if let Err(error) = self.download_and_extract("downloading").await {
                log::error(&format!("Soloist download failed: {error}"));
                self.update_status(|s| {
                    s.state = "error".to_owned();
                    s.error = error;
                });
                return;
            }
        } else if self.status.lock().version.is_empty() {
            if let Ok(version) = probe_version(&self.paths.binary).await {
                self.update_status(|s| {
                    s.installed = true;
                    s.version = version;
                });
            }
        }
        if let Err(error) = self.ensure_key_applied().await {
            log::error(&format!("Soloist key setup failed: {error}"));
            self.update_status(|s| {
                s.state = "error".to_owned();
                s.error = error;
            });
            return;
        }

        let mut crash_count: u32 = 0;
        let mut updated_for_expiry = false;

        loop {
            self.update_status(|s| {
                s.state = "starting".to_owned();
                s.logged_in = false;
                s.is_active = false;
                s.error.clear();
            });

            // Repeat after an automatic binary update too. Never retry without the requested flag.
            let exclusive_mode = self.exclusive_mode.load(Ordering::Relaxed);
            if exclusive_mode {
                match probe_exclusive_support(&self.paths.binary).await {
                    Ok(true) => {}
                    Ok(false) => {
                        self.set_supervisor_error("This version of Soloist lacks --exclusive. Update Soloist in Settings → Playback or turn off Exclusive audio mode.".to_owned());
                        return;
                    }
                    Err(error) => {
                        self.set_supervisor_error(error);
                        return;
                    }
                }
            }
            if let Err(e) = tokio::fs::create_dir_all(&self.paths.data_dir).await {
                self.set_supervisor_error(format!("Could not create Soloist data dir: {e}"));
                return;
            }
            if let Err(e) = tokio::fs::create_dir_all(&self.paths.cache_dir).await {
                self.set_supervisor_error(format!("Could not create Soloist cache dir: {e}"));
                return;
            }
            if let Err(error) = self.apply_crossfade_preferences().await {
                log::warn(&format!("could not refresh Soloist crossfade preferences before startup: {error}"));
            }
            if let Err(error) = self.apply_audio_quality_preferences().await {
                log::warn(&format!("could not refresh Soloist audio quality preferences before startup: {error}"));
            }
            self.note_quality_session_start();
            let _ = tokio::fs::remove_file(self.paths.ws_addr_path()).await;
            let _ = tokio::fs::remove_file(self.paths.ws_port_path()).await;

            let mut cmd = tokio::process::Command::new(&self.paths.binary);
            cmd.args(daemon_args(
                &self.paths, &self.device_name.lock(),
                self.cache_limit_mb.load(Ordering::Relaxed),
                self.initial_volume.load(Ordering::Relaxed), exclusive_mode,
                &self.exclusive_output.lock(),
            ))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            configure_hidden(&mut cmd);

            let (stdout, stderr) = {
                let mut ctl = self.control.lock();
                if ctl.stopping() {
                    return;
                }
                let mut child = match cmd.spawn() {
                    Ok(child) => child,
                    Err(error) => {
                        self.set_supervisor_error(format!("Could not start Spotify Soloist: {error}"));
                        return;
                    }
                };
                let job = ProcessTreeJob::for_child(&child);
                let pipes = (child.stdout.take(), child.stderr.take());
                ctl.job = job;
                ctl.child = Some(child);
                pipes
            };

            let (failed, mut failures) = mpsc::channel(1);
            let stderr = tokio::spawn(read_daemon_stderr(
                stderr.expect("Soloist stderr is piped"), exclusive_mode, failed,
            ));
            if let Some(stdout) = stdout {
                tokio::spawn(async move {
                    let mut lines = BufReader::new(stdout).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            log::info(&format!("soloist: {trimmed}"));
                        }
                    }
                });
            }

            let discovery = tokio::select! {
                biased;
                Some(error) = failures.recv() => {
                    self.set_supervisor_error(error);
                    return;
                }
                result = self.wait_for_ws_endpoint() => result,
            };
            match discovery {
                WsDiscovery::Exited(code) => {
                    if self.control.lock().stopping() {
                        return;
                    }
                    if code == Some(EXPIRED_EXIT_CODE) && !updated_for_expiry {
                        log::info("Spotify Soloist build expired (exit code 10); updating automatically");
                        updated_for_expiry = true;
                        match self.download_and_extract("updating").await {
                            Ok(_) => continue,
                            Err(error) => {
                                self.set_supervisor_error(error);
                                return;
                            }
                        }
                    }
                    let message = stderr_detail(stderr,
                        format!("Spotify Soloist exited unexpectedly (code {:?}).", code)).await;
                    if code == Some(1) || exclusive_mode {
                        // Exit code 1 typically indicates a configuration or API-key error;
                        // surface it immediately rather than looping.
                        self.set_supervisor_error(message);
                        return;
                    }
                    crash_count += 1;
                    if crash_count > MAX_CRASH_RETRIES {
                        self.set_supervisor_error(message);
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(u64::from(crash_count) * 2)).await;
                    continue;
                }
                WsDiscovery::TimedOut => {
                    log::warn("Spotify Soloist timed out opening its local WebSocket API; killing and restarting");
                    self.kill_child().await;
                    if self.control.lock().stopping() {
                        return;
                    }
                    crash_count += 1;
                    if exclusive_mode || crash_count > MAX_CRASH_RETRIES {
                        self.set_supervisor_error(stderr_detail(stderr,
                            "Spotify Soloist started but did not open its local WebSocket API.".to_owned()).await);
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(u64::from(crash_count) * 2)).await;
                    continue;
                }
                WsDiscovery::Ready(ws_url) => {
                    log::info(&format!("connecting to Spotify Soloist at {ws_url}"));
                    let session_started = Instant::now();
                    tokio::select! {
                        biased;
                        Some(error) = failures.recv() => {
                            self.set_supervisor_error(error);
                            return;
                        }
                        _ = self.run_ws_session(&ws_url) => {}
                    }
                    if exclusive_mode && self.status.lock().state == "error" {
                        return;
                    }
                    {
                        let mut ctl = self.control.lock();
                        self.end_session(&mut ctl);
                        if ctl.stopping() {
                            return;
                        }
                    }
                    if session_started.elapsed() >= Duration::from_secs(5) {
                        crash_count = 0;
                    }

                    // Give an exiting daemon (e.g., 90-day expiry exit code 10) a brief
                    // window to finish exiting before forcefully killing it.
                    let exit_code = self.wait_for_child_exit().await;

                    if let Some(code) = exit_code {
                        if code == Some(EXPIRED_EXIT_CODE) && !updated_for_expiry {
                            log::info("Spotify Soloist build expired; updating automatically");
                            updated_for_expiry = true;
                            match self.download_and_extract("updating").await {
                                Ok(_) => continue,
                                Err(error) => {
                                    self.set_supervisor_error(error);
                                    return;
                                }
                            }
                        }
                        crash_count += 1;
                        if exclusive_mode || crash_count > MAX_CRASH_RETRIES {
                            self.set_supervisor_error(stderr_detail(stderr,
                                format!("Spotify Soloist exited (code {:?}).", code)).await);
                            return;
                        }
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    } else {
                        // Daemon is still running (or unresponsive); forcefully terminate and restart cleanly.
                        self.kill_child().await;
                        if self.control.lock().stopping() {
                            return;
                        }
                        crash_count += 1;
                        if exclusive_mode || crash_count > MAX_CRASH_RETRIES {
                            self.set_supervisor_error(stderr_detail(stderr,
                                "Lost connection to Spotify Soloist local API.".to_owned()).await);
                            return;
                        }
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        }
    }

    fn set_supervisor_error(&self, error: String) {
        self.update_status(|s| {
            s.state = "error".to_owned();
            s.logged_in = false;
            s.is_active = false;
            s.error = error;
        });
    }

    async fn kill_child(&self) {
        let child = {
            let mut ctl = self.control.lock();
            if let Some(job) = ctl.job.take() {
                job.terminate();
            }
            // Never take a live child out of reach of synchronous shutdown
            // without first terminating it through the owned process handle.
            if let Some(proc) = ctl.child.as_mut() {
                if let Some(pid) = proc.id() {
                    terminate_process_subtree(pid);
                }
                let _ = proc.start_kill();
            }
            ctl.child.take()
        };
        if let Some(mut proc) = child {
            if tokio::time::timeout(CHILD_KILL_WAIT_TIMEOUT, proc.wait())
                .await
                .is_err()
            {
                log::warn("timed out waiting for killed Spotify Soloist child process to exit");
            }
        }
        let _ = tokio::fs::remove_file(self.paths.ws_addr_path()).await;
        let _ = tokio::fs::remove_file(self.paths.ws_port_path()).await;
    }

    fn reap_child_if_exited(&self) -> Option<Option<i32>> {
        let mut ctl = self.control.lock();
        let status = ctl.child.as_mut()?.try_wait().ok()??;
        ctl.child = None;
        Some(status.code())
    }

    async fn wait_for_child_exit(&self) -> Option<Option<i32>> {
        let deadline = Instant::now() + Duration::from_millis(300);
        loop {
            if let Some(code) = self.reap_child_if_exited() {
                return Some(code);
            }
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(WS_DISCOVERY_POLL).await;
        }
    }

    async fn wait_for_ws_endpoint(&self) -> WsDiscovery {
        let deadline = Instant::now() + WS_DISCOVERY_TIMEOUT;
        loop {
            if let (Ok(addr), Ok(port)) = (
                tokio::fs::read_to_string(self.paths.ws_addr_path()).await,
                tokio::fs::read_to_string(self.paths.ws_port_path()).await,
            ) {
                let addr = addr.trim();
                let port: u16 = port.trim().parse().unwrap_or(0);
                if !addr.is_empty() && port > 0 {
                    return WsDiscovery::Ready(format!("ws://{addr}:{port}"));
                }
            }
            if let Some(code) = self.reap_child_if_exited() {
                return WsDiscovery::Exited(code);
            }
            if Instant::now() >= deadline {
                return WsDiscovery::TimedOut;
            }
            tokio::time::sleep(WS_DISCOVERY_POLL).await;
        }
    }

    async fn run_ws_session(&self, ws_url: &str) {
        self.run_ws_session_with_heartbeat(
            ws_url,
            WS_IDLE_PING_INTERVAL,
            WS_PONG_TIMEOUT,
            WS_SEND_TIMEOUT,
        )
        .await;
    }

    async fn run_ws_session_with_heartbeat(
        &self,
        ws_url: &str,
        ping_interval: Duration,
        pong_timeout: Duration,
        send_timeout: Duration,
    ) {
        let mut stream = None;
        for attempt in 0..5u8 {
            match tokio_tungstenite::connect_async(ws_url).await {
                Ok((ws, _)) => {
                    stream = Some(ws);
                    break;
                }
                Err(error) => {
                    if attempt == 4 {
                        log::warn(&format!("could not connect to Soloist WebSocket {ws_url}: {error}"));
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
            }
        }
        let Some(stream) = stream else {
            return;
        };

        let (mut write, mut read) = stream.split();
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<SoloistCommand>(64);
        {
            let mut ctl = self.control.lock();
            if ctl.stopping() {
                return;
            }
            ctl.ws_tx = Some(cmd_tx);
        }

        // Request auth_state proactively (Soloist also sends it on connect).
        let init_frame = encode_commands(&SoloistCommand::GetAuthState)
            .into_iter()
            .next()
            .unwrap_or_default();
        if !matches!(
            tokio::time::timeout(send_timeout, write.send(Message::Text(init_frame.into()))).await,
            Ok(Ok(()))
        ) {
            log::warn("Spotify Soloist WebSocket failed initial handshake send; restarting");
            return;
        }

        let mut last_activity = Instant::now();
        let mut awaiting_pong: Option<Instant> = None;

        loop {
            let next_deadline = match awaiting_pong {
                Some(sent_at) => sent_at + pong_timeout,
                None => last_activity + ping_interval,
            };
            let sleep_dur = next_deadline.saturating_duration_since(Instant::now());

            tokio::select! {
                _ = tokio::time::sleep(sleep_dur) => {
                    if let Some(sent_at) = awaiting_pong {
                        if sent_at.elapsed() >= pong_timeout {
                            log::warn("Spotify Soloist WebSocket heartbeat timed out; restarting Soloist");
                            return;
                        }
                    } else if last_activity.elapsed() >= ping_interval {
                        match tokio::time::timeout(send_timeout, write.send(Message::Ping(Vec::new().into()))).await {
                            Ok(Ok(())) => awaiting_pong = Some(Instant::now()),
                            _ => {
                                log::warn("Spotify Soloist WebSocket ping failed; restarting Soloist");
                                return;
                            }
                        }
                    }
                }
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else { return; };
                    for frame in encode_commands(&cmd) {
                        if !matches!(
                            tokio::time::timeout(send_timeout, write.send(Message::Text(frame.into()))).await,
                            Ok(Ok(()))
                        ) {
                            log::warn("Spotify Soloist WebSocket send timed out or closed; restarting Soloist");
                            return;
                        }
                    }
                }
                incoming = read.next() => {
                    match incoming {
                        Some(Ok(Message::Text(text))) => {
                            last_activity = Instant::now();
                            awaiting_pong = None;
                            if let Some(event) = parse_event(&text) {
                                let ctl = self.control.lock();
                                if ctl.stopping() {
                                    return;
                                }
                                if let SoloistEvent::Error { message } = &event {
                                    if self.exclusive_mode.load(Ordering::Relaxed) && exclusive_failure(message) {
                                        self.set_supervisor_error(message.clone());
                                        return;
                                    }
                                }
                                self.apply_event_to_status(&event);
                                let _ = self.events_tx.send(SessionEvent {
                                    session_id: ctl.session_id,
                                    event,
                                });
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            last_activity = Instant::now();
                            awaiting_pong = None;
                            if !matches!(
                                tokio::time::timeout(send_timeout, write.send(Message::Pong(payload))).await,
                                Ok(Ok(()))
                            ) {
                                return;
                            }
                        }
                        Some(Ok(Message::Pong(_))) | Some(Ok(Message::Binary(_))) => {
                            last_activity = Instant::now();
                            awaiting_pong = None;
                        }
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                        Some(Ok(_)) => {}
                    }
                }
            }
        }
    }

    fn apply_event_to_status(&self, event: &SoloistEvent) {
        match event {
            SoloistEvent::AuthState {
                logged_in,
                is_active,
                device_name,
            } => {
                let was_logged_in = self.status.lock().logged_in;
                if !was_logged_in && *logged_in {
                    self.note_quality_session_start();
                }
                self.update_status(|s| {
                    s.logged_in = *logged_in;
                    s.is_active = *is_active;
                    if !device_name.is_empty() {
                        s.device_name = device_name.clone();
                    }
                    s.error.clear();
                    s.state = if *logged_in {
                        "ready".to_owned()
                    } else {
                        "needs_pairing".to_owned()
                    };
                });
            }
            SoloistEvent::DeviceChanged {
                is_active,
                device_name,
            } => {
                let was_active = self.status.lock().is_active;
                if !was_active && *is_active {
                    // Allow one fresh repair push once Soloist actually connects
                    // to Spotify Connect, in case an earlier startup push missed Dealer.
                    self.quality_sync.lock().last_repair = None;
                }
                self.update_status(|s| {
                    s.is_active = *is_active;
                    if !device_name.is_empty() {
                        s.device_name = device_name.clone();
                    }
                });
            }
            SoloistEvent::PlaybackState(snapshot) => {
                self.update_status(|s| {
                    s.logged_in = true;
                    s.is_active = snapshot.is_active;
                    s.state = "ready".to_owned();
                    s.error.clear();
                });
            }
            _ => {}
        }
    }

    /// Runs the real session lifecycle against a local test WebSocket.
    #[cfg(test)]
    pub(crate) async fn connect_ws_for_test(self: &Arc<Self>, ws_url: String) {
        let _op = self.op_lock.lock().await;
        self.start_task_locked(move |manager| async move {
            manager.run_ws_session(&ws_url).await;
        }).await;
        for _ in 0..40 {
            if self.is_connected() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

async fn update_soloist_preferences(
    path: &Path,
    preferences: &[(&str, &str)],
) -> Result<(), String> {
    let existing = match tokio::fs::read_to_string(path).await {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("Could not read Soloist preferences: {error}")),
    };
    let mut lines: Vec<String> = existing
        .lines()
        .filter(|line| !preferences.iter().any(|(key, _)| line.starts_with(&format!("{key}="))))
        .map(str::to_owned)
        .collect();
    lines.extend(preferences.iter().map(|(key, value)| format!("{key}={value}")));
    tokio::fs::write(path, lines.join("\n") + "\n")
        .await
        .map_err(|error| format!("Could not save Soloist preference: {error}"))
}

fn response_release_tag(response: &reqwest::Response) -> Option<String> {
    if let Some(etag) = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(format!("etag:{etag}"));
    }
    response
        .headers()
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|lm| format!("lm:{lm}"))
}

enum WsDiscovery {
    Ready(String),
    Exited(Option<i32>),
    TimedOut,
}

/// Returns whether a Soloist runtime error indicates a broken daemon/session/audio
/// state where killing and restarting `soloist.exe` can recover playback.
pub(crate) fn is_fatal_soloist_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "connection",
        "disconnected",
        "session",
        "token",
        "auth",
        "not logged in",
        "device",
        "audio",
        "timeout",
        "timed out",
        "failed to init",
        "internal",
        "socket",
        "websocket",
        "broken pipe",
        "crash",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn daemon_options_request_exclusive_output_only_when_enabled() {
        let paths = SoloistPaths::new(PathBuf::from("Demo Ü"));
        let endpoint = "{0.0.0.00000000}.{01234567-89ab-cdef-0123-456789abcdef}";
        let shared = daemon_args(&paths, "My desktop", 20, 120, false, "");
        assert_eq!(shared, vec![
            OsString::from("-n"), "My desktop".into(),
            "-D".into(), paths.data_dir.as_os_str().to_owned(),
            "-C".into(), paths.cache_dir.as_os_str().to_owned(),
            "-z".into(), "100".into(), "-i".into(), "100".into(),
            "-w".into(), "127.0.0.1:0".into(),
        ]);
        assert_eq!(daemon_args(&paths, "My desktop", 20, 120, false, endpoint), shared);
        let mut exclusive = daemon_args(&paths, "My desktop", 20, 120, true, "");
        let mut selected = daemon_args(&paths, "My desktop", 20, 120, true, endpoint);
        assert_eq!(selected.pop().unwrap(), endpoint);
        assert_eq!(selected.pop().unwrap(), "--audio-device");
        assert_eq!(selected, exclusive);
        assert_eq!(exclusive.pop().unwrap(), "--exclusive");
        assert_eq!(exclusive, shared);
    }

    #[tokio::test]
    async fn exclusive_output_change_restarts_only_a_configured_exclusive_player() {
        let root = tempfile::tempdir().unwrap();
        let mut manager = SoloistManager::new(root.path().to_owned(), 1024);
        Arc::get_mut(&mut manager).unwrap().paths.binary = std::env::current_exe().unwrap();
        assert!(manager.exclusive_output.lock().is_empty());
        manager.set_exclusive_mode(true).await;
        manager.set_exclusive_output("output-1".into()).await;
        manager.update_status(|s| s.enabled = true);
        manager.set_exclusive_output("output-2".into()).await;
        assert!(manager.supervisor_task.lock().await.is_none());

        manager.set_exclusive_mode(false).await;
        manager.update_status(|s| {
            s.has_api_key = true;
            s.state = "ready".into();
            s.version = "test".into();
        });
        manager.start_task_locked(|_| std::future::pending()).await;
        let original = manager.supervisor_task.lock().await.as_ref().unwrap().id();
        manager.set_exclusive_output("output-3".into()).await;
        assert_eq!(*manager.exclusive_output.lock(), "output-3");
        assert_eq!(manager.supervisor_task.lock().await.as_ref().unwrap().id(), original);

        manager.exclusive_mode.store(true, Ordering::Relaxed);
        manager.set_exclusive_output("output-3".into()).await;
        assert_eq!(manager.supervisor_task.lock().await.as_ref().unwrap().id(), original);
        manager.set_exclusive_output(String::new()).await;
        assert!(manager.exclusive_output.lock().is_empty());
        assert_ne!(manager.supervisor_task.lock().await.as_ref().unwrap().id(), original);
        manager.stop_locked().await;
    }

    #[test]
    fn exclusive_support_requires_an_option_declaration() {
        assert!(advertises_exclusive("Options:\n  -e, --exclusive   Request exclusive output"));
        assert!(advertises_exclusive("    --exclusive\tUse exclusive access"));
        for help in ["", "  -e, --example", "  --exclusive-device id",
            "Error: unknown option --exclusive", "  -w, --ws <addr>:<port>"] {
            assert!(!advertises_exclusive(help));
        }
    }

    #[tokio::test]
    async fn exclusive_probe_does_not_change_settings_or_stop_playback() {
        let root = tempfile::tempdir().unwrap();
        let mut manager = SoloistManager::new(root.path().to_owned(), 1024);
        assert!(manager.supports_exclusive().await.is_err());
        Arc::get_mut(&mut manager).unwrap().paths.binary = std::env::current_exe().unwrap();
        manager.update_status(|s| {
            s.enabled = true;
            s.has_api_key = true;
            s.state = "ready".into();
        });
        manager.start_task_locked(|_| std::future::pending()).await;
        let original = manager.supervisor_task.lock().await.as_ref().unwrap().id();
        assert!(!manager.supports_exclusive().await.unwrap());
        assert_eq!(manager.supervisor_task.lock().await.as_ref().unwrap().id(), original);
        assert_eq!(manager.status().state, "ready");
        assert!(!manager.exclusive_mode.load(Ordering::Relaxed));
        manager.stop_locked().await;
    }

    #[tokio::test]
    async fn exclusive_change_only_restarts_a_configured_daemon_and_refuses_unverified_builds() {
        let root = tempfile::tempdir().unwrap();
        let mut manager = SoloistManager::new(root.path().to_owned(), 1024);
        // The test runner supports --help but has no --exclusive option.
        Arc::get_mut(&mut manager).unwrap().paths.binary = std::env::current_exe().unwrap();
        assert!(!manager.exclusive_mode.load(Ordering::Relaxed));
        manager.set_exclusive_mode(true).await;
        assert!(manager.supervisor_task.lock().await.is_none());
        manager.update_status(|s| s.enabled = true);
        manager.set_exclusive_mode(false).await;
        assert!(manager.supervisor_task.lock().await.is_none());

        std::fs::create_dir_all(&manager.paths.data_dir).unwrap();
        std::fs::write(manager.paths.key_marker_path(), b"1").unwrap();
        manager.update_status(|s| {
            s.has_api_key = true;
            s.version = "test".into();
            s.state = "ready".into();
        });
        manager.start_task_locked(|_| std::future::pending()).await;
        let original = manager.supervisor_task.lock().await.as_ref().unwrap().id();
        manager.set_exclusive_mode(false).await;
        assert_eq!(manager.supervisor_task.lock().await.as_ref().unwrap().id(), original);
        manager.set_exclusive_mode(true).await;
        let mut task = manager.supervisor_task.lock().await.take().unwrap();
        assert_ne!(task.id(), original);
        tokio::time::timeout(Duration::from_secs(8), &mut task).await.unwrap().unwrap();
        assert_eq!(manager.status().state, "error");
        assert!(manager.status().error.contains("--exclusive"));
        assert!(manager.exclusive_mode.load(Ordering::Relaxed));
        assert!(manager.control.lock().child.is_none());
        manager.set_exclusive_mode(true).await;
        assert!(manager.supervisor_task.lock().await.is_none());
        assert!(manager.not_ready_message().contains("--exclusive"));
    }

    #[tokio::test]
    async fn exclusive_stderr_preserves_the_failure_and_rejects_shared_fallback() {
        assert!(!exclusive_failure("WASAPI: AUDCLNT_E_UNSUPPORTED_FORMAT, trying next format"));
        assert!(!exclusive_failure("Exclusive mode, format supported = 0"));
        for reason in ["Error: Unknown option: --exclusive", "WASAPI: AUDCLNT_E_DEVICE_IN_USE",
            "Failed to initialize exclusive mode as user has disabled exclusive mode access",
            "Failed to initialize audio device (IAudioClient3: 1): Device in use",
            "Exclusive audio failed", "Falling back to shared mode"] {
            let (tx, mut rx) = mpsc::channel(1);
            let input = format!("Starting WASAPI exclusive output\n{reason}\nUsage: ...\n");
            let task = tokio::spawn(read_daemon_stderr(std::io::Cursor::new(input), true, tx));
            assert_eq!(rx.recv().await.as_deref(), Some(reason));
            assert!(stderr_detail(task, "exited".into()).await.contains(reason));
        }
        let (tx, mut rx) = mpsc::channel(1);
        let detail = read_daemon_stderr(&b"Error: bad setting\nUsage: ...\n"[..], false, tx).await;
        assert_eq!(detail, "Error: bad setting");
        assert_eq!(rx.recv().await, None);
    }

    #[test]
    fn soloist_stopped_position_does_not_spend_the_crossfade_window() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
        let stopped = SoloistPosition { position_ms: 94_000, timestamp_ms: now - 6_000, speed: 0.0 };
        assert_eq!(stopped.projected_now(true), 94_000);
        assert!((SoloistPosition { speed: 1.0, ..stopped }).projected_now(true) >= 100_000);
    }

    #[tokio::test]
    async fn soloist_crossfade_off_then_on_updates_global_and_user_preferences() {
        let root = std::env::temp_dir().join(format!("spotifine-crossfade-{}", std::process::id()));
        let manager = SoloistManager::new(root.clone(), 1024);
        let settings = manager.paths.data_dir.join("settings");
        let profile = settings.join("Users").join("test");
        tokio::fs::create_dir_all(&profile).await.unwrap();
        let files = [settings.join("prefs"), profile.join("prefs")];
        for file in &files {
            tokio::fs::write(file, "other=true\naudio.crossfade_v2=0\n").await.unwrap();
        }
        for ms in [6_000, 0, 6_000] {
            manager.set_crossfade_ms(ms).await.unwrap();
            for file in &files {
                let expected = format!("other=true\naudio.crossfade_v2={}\naudio.crossfade.time_v2={ms}\n", u8::from(ms > 0));
                assert_eq!(tokio::fs::read_to_string(file).await.unwrap(), expected);
            }
        }
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn soloist_audio_quality_updates_global_and_user_preferences() {
        assert_eq!(normalize_audio_quality(" Auto ").unwrap(), "auto");
        assert_eq!(normalize_audio_quality("VERY_HIGH").unwrap(), "very_high");
        assert!(normalize_audio_quality("extreme").is_err());
        assert_eq!(audio_quality_enum_value("auto"), Some(0));
        assert_eq!(audio_quality_enum_value("low"), Some(1));
        assert_eq!(audio_quality_enum_value("normal"), Some(2));
        assert_eq!(audio_quality_enum_value("high"), Some(3));
        assert_eq!(audio_quality_enum_value("very_high"), Some(4));
        assert_eq!(audio_quality_enum_value("lossless"), Some(5));
        assert_eq!(audio_quality_from_enum(0), Some("auto"));
        assert_eq!(audio_quality_from_enum(2), Some("normal"));
        assert_eq!(audio_quality_from_enum(5), Some("lossless"));
        assert_eq!(audio_quality_from_enum(6), None);

        let root = std::env::temp_dir().join(format!("spotifine-quality-{}", std::process::id()));
        let manager = SoloistManager::new(root.clone(), 1024);
        let cache = manager.paths.data_dir.join("cache");
        tokio::fs::create_dir_all(&cache).await.unwrap();
        assert_eq!(manager.read_cached_audio_quality().await, None);
        tokio::fs::write(manager.paths.data_dir.join(".device_id"), "dev-1\n").await.unwrap();
        // Repeated entry: device_id (field 1 -> field 3 = "dev-1"), setting_id=1, int_value=2 (normal)
        let entry: [u8; 16] = [
            0x0a, 0x0e, 0x0a, 0x07, 0x1a, 0x05, b'd', b'e', b'v', b'-', b'1', 0x10, 0x01, 0x1a,
            0x02, 0x18,
        ];
        let mut payload = entry.to_vec();
        payload.push(0x02);
        payload[1] = 0x0f;
        tokio::fs::write(cache.join("device_settings"), payload).await.unwrap();
        assert_eq!(manager.read_cached_audio_quality().await.as_deref(), Some("normal"));
        let settings = manager.paths.data_dir.join("settings");
        let profile = settings.join("Users").join("test");
        tokio::fs::create_dir_all(&profile).await.unwrap();
        let files = [settings.join("prefs"), profile.join("prefs")];
        for file in &files {
            tokio::fs::write(file, "audio.crossfade_v2=1\naudio.play_bitrate_enumeration=4\n")
                .await
                .unwrap();
        }
        for (quality, code) in [("auto", 0), ("very_high", 4), ("lossless", 5)] {
            manager.set_audio_quality(quality.to_owned()).await.unwrap();
            for file in &files {
                let expected = format!(
                    "audio.crossfade_v2=1\naudio.play_bitrate_non_metered_migrated=true\naudio.play_bitrate_enumeration={code}\naudio.play_bitrate_non_metered_enumeration={code}\n"
                );
                assert_eq!(tokio::fs::read_to_string(file).await.unwrap(), expected);
            }
        }
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[test]
    fn quality_refresh_ignores_stale_startup_cache_and_repairs_from_server() {
        let root = std::env::temp_dir().join(format!("spotifine-qsync-{}", std::process::id()));
        let manager = SoloistManager::new(root, 1024);
        let t0 = Instant::now();
        let dev = |code| Some(("dev-1".to_owned(), code));

        // Startup with stale cache=2 while Spotify server says 5 (lossless): repair!
        assert!(manager.needs_server_quality_check(dev(2).as_ref(), 2, t0));
        assert_eq!(
            manager.plan_quality_refresh(dev(2), ServerQualityRead::Value(5), 2, t0),
            QualityRefreshDecision::RepairRemote(5)
        );
        // Within cooldown, do not spam WriteDeviceValue again.
        assert_eq!(
            manager.plan_quality_refresh(
                dev(2),
                ServerQualityRead::Value(5),
                5,
                t0 + Duration::from_secs(5)
            ),
            QualityRefreshDecision::Accept(5)
        );
        // Once cache matches server and settings, steady-state skips network checks.
        assert_eq!(
            manager.plan_quality_refresh(
                dev(5),
                ServerQualityRead::Value(5),
                5,
                t0 + Duration::from_secs(6)
            ),
            QualityRefreshDecision::Keep
        );
        assert!(!manager.needs_server_quality_check(dev(5).as_ref(), 5, t0 + Duration::from_secs(10)));

        // Live phone change from 5 -> 2 (server returns Unknown/6) is accepted immediately.
        assert_eq!(
            manager.plan_quality_refresh(
                dev(2),
                ServerQualityRead::Unknown,
                5,
                t0 + Duration::from_secs(12)
            ),
            QualityRefreshDecision::Accept(2)
        );

        // First read when server is unavailable never clobbers saved setting.
        let manager2 = SoloistManager::new(std::env::temp_dir().join("spotifine-qsync-2"), 1024);
        assert_eq!(
            manager2.plan_quality_refresh(dev(2), ServerQualityRead::Failed, 5, t0),
            QualityRefreshDecision::Keep
        );

        // Active user write guards against a stale cache change briefly.
        manager2.note_quality_write(5);
        assert_eq!(
            manager2.plan_quality_refresh(
                dev(4),
                ServerQualityRead::Value(5),
                5,
                t0 + Duration::from_secs(1)
            ),
            QualityRefreshDecision::Keep
        );
        assert_eq!(
            manager2.plan_quality_refresh(
                dev(4),
                ServerQualityRead::Value(4),
                5,
                t0 + Duration::from_secs(2)
            ),
            QualityRefreshDecision::Accept(4)
        );

        // Live cache drop while server stays on 5 defers once, then repairs without overwriting settings.
        let manager3 = SoloistManager::new(std::env::temp_dir().join("spotifine-qsync-3"), 1024);
        assert_eq!(
            manager3.plan_quality_refresh(dev(5), ServerQualityRead::Value(5), 5, t0),
            QualityRefreshDecision::Keep
        );
        assert_eq!(
            manager3.plan_quality_refresh(
                dev(2),
                ServerQualityRead::Value(5),
                5,
                t0 + Duration::from_secs(5)
            ),
            QualityRefreshDecision::Keep
        );
        assert_eq!(
            manager3.plan_quality_refresh(
                dev(2),
                ServerQualityRead::Value(5),
                5,
                t0 + Duration::from_secs(10)
            ),
            QualityRefreshDecision::RepairRemote(5)
        );

        // Exact 07:00:40 Settings-startup race: cache jumps 5 -> 2 during startup window.
        let manager4 = SoloistManager::new(std::env::temp_dir().join("spotifine-qsync-4"), 1024);
        manager4.note_quality_session_start();
        let s0 = manager4.quality_sync.lock().last_session_start.unwrap();
        assert_eq!(
            manager4.plan_quality_refresh(dev(5), ServerQualityRead::Failed, 5, s0),
            QualityRefreshDecision::Keep
        );
        assert_eq!(
            manager4.plan_quality_refresh(
                dev(2),
                ServerQualityRead::Failed,
                5,
                s0 + Duration::from_secs(1)
            ),
            QualityRefreshDecision::Keep
        );
        assert_eq!(
            manager4.plan_quality_refresh(
                dev(2),
                ServerQualityRead::Value(5),
                5,
                s0 + Duration::from_secs(2)
            ),
            QualityRefreshDecision::RepairRemote(5)
        );
    }

    #[test]
    fn encodes_every_soloist_wire_command_accurately() {
        assert_eq!(
            encode_commands(&SoloistCommand::Activate),
            vec![r#"{"command":"activate","type":"command"}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::Play),
            vec![r#"{"command":"play","type":"command"}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::PlayUri("spotify:track:abc".into())),
            vec![r#"{"command":"play","type":"command","uri":"spotify:track:abc"}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::Pause),
            vec![r#"{"command":"pause","type":"command"}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::Seek(42_500)),
            vec![r#"{"command":"seek","position_ms":42500,"type":"command"}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::SetVolume(150)),
            vec![r#"{"command":"set_volume","type":"command","volume":100}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::SetShuffle(true)),
            vec![r#"{"command":"set_shuffle","enabled":true,"type":"command"}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::AddToQueue("spotify:track:xyz".into())),
            vec![r#"{"command":"add_to_queue","type":"command","uri":"spotify:track:xyz"}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::SkipNext),
            vec![r#"{"command":"skip_next","type":"command"}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::SkipPrev),
            vec![r#"{"command":"skip_prev","type":"command"}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::GetState),
            vec![r#"{"command":"get_state","type":"command"}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::GetQueue(Some(20))),
            vec![r#"{"command":"get_queue","limit":20,"type":"command"}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::SetRepeat("off".into())),
            vec![
                r#"{"command":"set_repeat_track","enabled":false,"type":"command"}"#,
                r#"{"command":"set_repeat_context","enabled":false,"type":"command"}"#,
            ]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::SetRepeat("context".into())),
            vec![
                r#"{"command":"set_repeat_track","enabled":false,"type":"command"}"#,
                r#"{"command":"set_repeat_context","enabled":true,"type":"command"}"#,
            ]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::SetRepeat("track".into())),
            vec![
                r#"{"command":"set_repeat_context","enabled":false,"type":"command"}"#,
                r#"{"command":"set_repeat_track","enabled":true,"type":"command"}"#,
            ]
        );
    }

    #[test]
    fn parses_playback_state_and_entity_into_track() {
        let raw = r#"{
            "type": "playback_state",
            "status": "playing",
            "item": {
                "uri": "spotify:track:2JRo0gjbX4GrCqBYdRohoo",
                "entity_type": "track",
                "decorations": {
                    "identity": { "name": "My Song" },
                    "visual_identity": {
                        "cover": [
                            { "url": "https://i.scdn.co/small", "size": "small" },
                            { "url": "https://i.scdn.co/large", "size": "large" }
                        ]
                    },
                    "parent": {
                        "entity": {
                            "uri": "spotify:album:4aawyAB9vmqN3uQ7FjRGTy",
                            "entity_type": "album",
                            "decorations": { "identity": { "name": "Album Name" } }
                        }
                    },
                    "creators": [
                        {
                            "entity": {
                                "uri": "spotify:artist:12345",
                                "entity_type": "artist",
                                "decorations": { "identity": { "name": "Artist One" } }
                            }
                        }
                    ],
                    "playback": { "duration_ms": 210000, "content_ratings": ["explicit"] }
                }
            },
            "context": {
                "uri": "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M",
                "entity_type": "playlist"
            },
            "position": { "position_ms": 45000, "timestamp_ms": 0, "speed": 1.0 },
            "volume": 65,
            "is_active": true,
            "options": { "shuffle": false, "repeat": "context" }
        }"#;

        let event = parse_event(raw).expect("valid playback_state");
        let SoloistEvent::PlaybackState(snap) = event else {
            panic!("expected PlaybackState");
        };
        assert_eq!(snap.status, "playing");
        assert_eq!(snap.volume, 65);
        assert!(snap.is_active);
        assert_eq!(snap.repeat, "context");
        assert_eq!(snap.position.position_ms, 45_000);

        let track = snap.item.to_track().expect("track conversion");
        assert_eq!(track.id, "2JRo0gjbX4GrCqBYdRohoo");
        assert_eq!(track.name, "My Song");
        assert_eq!(track.cover_url, "https://i.scdn.co/large");
        assert_eq!(track.album_id, "4aawyAB9vmqN3uQ7FjRGTy");
        assert_eq!(track.album_name, "Album Name");
        assert_eq!(track.artist_names, vec!["Artist One"]);
        assert_eq!(track.artist_ids, vec!["12345"]);
        assert_eq!(track.duration_ms, 210_000);
        assert!(snap.item.explicit);

        let commentary = SoloistEntity {
            name: "DJ Intro".into(),
            duration_ms: 12_000,
            ..Default::default()
        };
        let dj_track = commentary.to_context_track("playlist:37i9dQZF1EYkqdzj48dyYq").expect("commentary conversion");
        assert_eq!(dj_track.uri, "spotify:dj:commentary");
        assert_eq!(dj_track.name, "DJ Intro");
        assert_eq!(dj_track.artist_names, vec!["Spotify DJ"]);
        assert_eq!(dj_track.context, "playlist:37i9dQZF1EYkqdzj48dyYq");
    }

    #[test]
    fn parses_granular_events() {
        for (source, queued) in [("queue", true), ("autoplay", false), ("context", false)] {
            let frame = json!({"type": "queue_changed", "upcoming": [
                {"source": source, "item": {"uri": "spotify:track:next"}}
            ]});
            let Some(SoloistEvent::QueueChanged { upcoming, first_is_queued }) =
                parse_event(&frame.to_string()) else { panic!("missing queue") };
            assert_eq!(first_is_queued, queued);
            assert_eq!(upcoming[0].uri, "spotify:track:next");
        }
        assert_eq!(
            parse_event(r#"{"type":"auth_state","logged_in":false,"is_active":false,"device_name":"Spotifine"}"#),
            Some(SoloistEvent::AuthState {
                logged_in: false,
                is_active: false,
                device_name: "Spotifine".into(),
            })
        );
        assert_eq!(
            parse_event(r#"{"type":"playback_changed","status":"paused"}"#),
            Some(SoloistEvent::PlaybackChanged {
                status: "paused".into()
            })
        );
        assert_eq!(
            parse_event(r#"{"type":"volume_changed","volume":42}"#),
            Some(SoloistEvent::VolumeChanged { volume: 42 })
        );
        assert_eq!(
            parse_event(r#"{"type":"options_changed","options":{"shuffle":true,"repeat":"track"}}"#),
            Some(SoloistEvent::OptionsChanged {
                shuffle: true,
                repeat: "track".into()
            })
        );
        assert_eq!(
            parse_event(r#"{"type":"error","message":"Not logged in"}"#),
            Some(SoloistEvent::Error {
                message: "Not logged in".into()
            })
        );
    }

    #[test]
    fn clamps_cache_size_and_validates_api_key() {
        assert_eq!(clamp_cache_size_mb(0), 0);
        assert_eq!(clamp_cache_size_mb(1), 100);
        assert_eq!(clamp_cache_size_mb(99), 100);
        assert_eq!(clamp_cache_size_mb(1024), 1024);

        assert!(validate_api_key("").is_err());
        assert!(validate_api_key("short").is_err());
        assert!(validate_api_key("has space in key 123456").is_err());
        assert_eq!(
            validate_api_key("  valid_api_key_1234567890  ").unwrap(),
            "valid_api_key_1234567890"
        );
    }

    #[cfg(windows)]
    #[test]
    fn stages_windows_archive_and_keeps_a_locked_identical_installation() {
        use std::os::windows::fs::OpenOptionsExt;
        fn archive(bytes: &[u8]) -> std::fs::File {
            let mut writer = zip::ZipWriter::new(tempfile::tempfile().unwrap());
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer.start_file("CHANGELOG.md", options).unwrap();
            writer.write_all(b"changelog").unwrap();
            writer.start_file("soloist.exe", options).unwrap();
            writer.write_all(bytes).unwrap();
            writer.finish().unwrap()
        }
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("soloist.exe");
        let mut bytes = vec![1; 65537];
        let stage = || stage_binary(archive(&bytes), "soloist.exe", &dest);
        let binary = stage().unwrap().unwrap();
        assert!(!dest.exists());
        replace_binary(binary, &dest).unwrap();
        // FILE_SHARE_READ denies deletion/replacement, as with a running image.
        let _lock = std::fs::File::options().read(true).share_mode(1).open(&dest).unwrap();
        assert!(stage().unwrap().is_none());
        assert!(stage_binary(archive(&[]), "soloist.exe", &dest).is_err());
        assert!(stage_binary(archive(b"x"), "missing.exe", &dest).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), bytes);
        *bytes.last_mut().unwrap() = 2;
        let candidate = stage_binary(archive(&bytes), "soloist.exe", &dest).unwrap().unwrap();
        assert_eq!(std::fs::read(&candidate).unwrap(), bytes);
        assert_ne!(std::fs::read(&dest).unwrap(), bytes);
        drop(candidate);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    fn staged_update(dest: &Path) -> StagedRelease {
        let mut file = tempfile::NamedTempFile::new_in(dest.parent().unwrap()).unwrap();
        file.write_all(b"new").unwrap();
        StagedRelease {
            binary: file.into_temp_path(),
            version: "new".into(),
            release_tag: Some("new-tag".into()),
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_update_moves_a_mapped_executable_aside_without_killing_its_owner() {
        let root = tempfile::tempdir().unwrap();
        let paths = SoloistPaths::new(root.path().to_owned());
        std::fs::create_dir_all(paths.binary.parent().unwrap()).unwrap();
        let sort = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/sort.exe");
        std::fs::copy(sort, &paths.binary).unwrap();
        // An open stdin keeps this private test process alive with its image mapped.
        let mut cmd = tokio::process::Command::new(&paths.binary);
        configure_hidden(&mut cmd);
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null())
            .kill_on_drop(true).spawn().unwrap();
        let replacement = staged_update(&paths.binary);
        replace_binary(replacement.binary, &paths.binary).unwrap();
        assert!(child.try_wait().unwrap().is_none());
        assert_eq!(std::fs::read(&paths.binary).unwrap(), b"new");
        child.kill().await.unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_update_recovers_the_original_only_when_the_target_is_missing() {
        let root = tempfile::tempdir().unwrap();
        let paths = SoloistPaths::new(root.path().to_owned());
        let backup = paths.binary.with_extension("previous");
        std::fs::create_dir_all(paths.binary.parent().unwrap()).unwrap();
        std::fs::write(&backup, b"old").unwrap();
        assert!(SoloistManager::new(root.path().to_owned(), 1024).status().installed);
        assert_eq!(std::fs::read(&paths.binary).unwrap(), b"old");
        std::fs::write(&backup, b"stale").unwrap();
        std::fs::write(&paths.binary, b"new").unwrap();
        assert!(SoloistManager::new(root.path().to_owned(), 1024).status().installed);
        assert_eq!(std::fs::read(&paths.binary).unwrap(), b"new");
        assert!(!backup.exists());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn update_retries_a_transient_windows_lock_before_publishing_the_new_version() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tempfile::tempdir().unwrap();
        let paths = SoloistPaths::new(root.path().to_owned());
        std::fs::create_dir_all(paths.binary.parent().unwrap()).unwrap();
        std::fs::write(&paths.binary, b"old").unwrap();
        let manager = SoloistManager::new(root.path().to_owned(), 1024);
        let lock = std::fs::File::options().read(true).share_mode(1).open(&paths.binary).unwrap();
        let release = staged_update(&paths.binary);
        let install = Arc::clone(&manager.binary_install).lock_owned().await;
        let (result, ()) = tokio::join!(manager.apply_manual_update(release, install), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(std::fs::read(&paths.binary).unwrap(), b"old");
            assert!(!paths.release_tag_path().exists());
            drop(lock);
        });
        result.unwrap();
        assert_eq!(std::fs::read(&paths.binary).unwrap(), b"new");
        assert_eq!(std::fs::read(paths.release_tag_path()).unwrap(), b"new-tag");
        assert_eq!(manager.status().version, "new");
        assert_eq!(manager.status().state, "off");
    }

    #[tokio::test]
    async fn failed_update_preserves_binary_and_tag_and_restarts_the_previous_player() {
        let root = tempfile::tempdir().unwrap();
        let paths = SoloistPaths::new(root.path().to_owned());
        std::fs::create_dir_all(paths.binary.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        std::fs::write(paths.key_marker_path(), b"1").unwrap();
        std::fs::write(&paths.binary, b"old").unwrap();
        std::fs::write(paths.release_tag_path(), b"old-tag").unwrap();
        let manager = SoloistManager::new(root.path().to_owned(), 1024);
        manager.update_status(|s| {
            s.enabled = true;
            s.has_api_key = true;
            s.version = "old".into();
            s.state = "ready".into();
        });
        manager.start_task_locked(|_| std::future::pending()).await;
        let original = manager.supervisor_task.lock().await.as_ref().unwrap().id();
        let release = staged_update(&paths.binary);
        // A disappearing candidate used to cause deletion of the working copy.
        std::fs::remove_file(&release.binary).unwrap();
        let install = Arc::clone(&manager.binary_install).lock_owned().await;
        assert!(manager.apply_manual_update(release, install).await.is_err());
        let status = manager.status();
        assert_eq!(status.version, "old");
        assert_eq!(status.state, "starting");
        assert!(status.installed && status.error.is_empty());
        assert_ne!(manager.supervisor_task.lock().await.as_ref().unwrap().id(), original);
        manager.stop_locked().await;
        assert_eq!(std::fs::read(paths.release_tag_path()).unwrap(), b"old-tag");
        assert_eq!(std::fs::read(&paths.binary).unwrap(), b"old");
    }

    #[tokio::test]
    async fn websocket_client_handles_pairing_state_and_commands() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let received = Arc::new(Mutex::new(Vec::<Value>::new()));
        let received_srv = Arc::clone(&received);

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let (mut write, mut read) = ws.split();

            // First emit unpaired auth_state, then paired auth_state + playback_state.
            write
                .send(Message::Text(
                    json!({
                        "type": "auth_state",
                        "logged_in": false,
                        "is_active": false,
                        "device_name": "Spotifine"
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();

            // Wait for get_auth_state + 3 test commands (play_uri, set_repeat (2 frames)).
            let mut count = 0usize;
            while let Some(Ok(Message::Text(text))) = read.next().await {
                let parsed: Value = serde_json::from_str(&text).unwrap();
                received_srv.lock().push(parsed.clone());
                count += 1;
                if count == 1 {
                    write
                        .send(Message::Text(
                            json!({
                                "type": "auth_state",
                                "logged_in": true,
                                "is_active": true,
                                "device_name": "Spotifine"
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                }
                if count >= 4 {
                    break;
                }
            }
        });

        let root = std::env::temp_dir().join(format!(
            "spotifine-soloist-ws-test-{}",
            std::process::id()
        ));
        let manager = SoloistManager::new(root.clone(), 1024);
        let mut events = manager.subscribe_events();
        manager.connect_ws_for_test(format!("ws://{addr}")).await;

        // First auth_state (unpaired)
        let first = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            first.event,
            SoloistEvent::AuthState {
                logged_in: false,
                ..
            }
        ));

        // Second auth_state (paired)
        let second = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            second.event,
            SoloistEvent::AuthState {
                logged_in: true,
                is_active: true,
                ..
            }
        ));
        assert_eq!(manager.status().state, "ready");

        manager
            .send(manager.session_id(), SoloistCommand::PlayUri("spotify:track:abc123".into()))
            .await
            .unwrap();
        manager
            .send(manager.session_id(), SoloistCommand::SetRepeat("track".into()))
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        manager.stop_locked().await;

        let frames = received.lock().clone();
        assert_eq!(frames[0]["command"], "get_auth_state");
        assert_eq!(frames[1]["command"], "play");
        assert_eq!(frames[1]["uri"], "spotify:track:abc123");
        assert_eq!(frames[2]["command"], "set_repeat_context");
        assert_eq!(frames[2]["enabled"], false);
        assert_eq!(frames[3]["command"], "set_repeat_track");
        assert_eq!(frames[3]["enabled"], true);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn websocket_activation_requires_fresh_confirmation_before_playback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let root = std::env::temp_dir().join(format!("spotifine-activate-{}", std::process::id()));
        let manager = SoloistManager::new(root, 1024);
        let mut events = manager.subscribe_events();
        let server = async {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            // Stale active status and an accepted command must not suffice.
            let ack = r#"{"type":"command_result","command":"activate"}"#;
            let inactive = r#"{"type":"auth_state","logged_in":true,"is_active":false}"#;
            let exchange: &[(&str, &[&str])] = &[
                ("get_auth_state", &[r#"{"type":"auth_state","logged_in":true,"is_active":true}"#]),
                ("get_auth_state", &[inactive]),
                ("activate", &[ack]),
                ("get_auth_state", &[inactive, r#"{"type":"error","message":"activation failed"}"#]),
                ("activate", &[ack]),
                ("get_auth_state", &[inactive, r#"{"type":"device_changed","is_active":true}"#]),
                ("get_auth_state", &[r#"{"type":"auth_state","logged_in":true,"is_active":true}"#]),
                ("activate", &[r#"{"type":"auth_state","logged_in":false,"is_active":false}"#]),
            ];
            for &(expected, replies) in exchange {
                let text = socket.next().await.unwrap().unwrap().into_text().unwrap();
                assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["command"], expected);
                for &reply in replies {
                    socket.send(Message::Text(reply.into())).await.unwrap();
                }
            }
            // Keep the connection alive until the logout has been handled.
            let _ = socket.next().await;
        };
        let client = async {
            manager.connect_ws_for_test(url).await;
            let session_id = events.recv().await.unwrap().session_id;
            assert!(manager.status().is_active);
            assert!(!manager.confirm_active(session_id).await.unwrap());
            assert_eq!(manager.activate(session_id).await.unwrap_err(), "activation failed");
            assert!(manager.activate(session_id).await.unwrap());
            assert!(manager.status().is_active);
            assert!(manager.confirm_active(session_id).await.unwrap());
            assert!(manager.activate(session_id).await.is_err());
            assert!(!manager.status().logged_in);
            manager.stop_locked().await;
        };
        tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(server, client) }).await.unwrap();
    }

    #[tokio::test]
    async fn websocket_activation_rechecks_inactive_state_even_without_ack_or_device_change() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let root = std::env::temp_dir().join(format!("spotifine-activate-retry-{}", std::process::id()));
        let manager = SoloistManager::new(root, 1024);
        let mut events = manager.subscribe_events();
        let server = async {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let ack = r#"{"type":"command_result","command":"activate"}"#;
            let active = r#"{"type":"auth_state","logged_in":true,"is_active":true}"#;
            let inactive = r#"{"type":"auth_state","logged_in":true,"is_active":false}"#;
            // Both handoffs start with a stale positive cache. Only the second
            // explicit read confirms each transfer. Never resend activate or play.
            for (expected, reply) in [
                ("get_auth_state", Some(active)),
                ("activate", Some(ack)),
                ("get_auth_state", Some(inactive)),
                ("get_auth_state", Some(active)),
                ("activate", None),
                ("get_auth_state", Some(inactive)),
                ("get_auth_state", Some(active)),
            ] {
                let text = socket.next().await.unwrap().unwrap().into_text().unwrap();
                assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["command"], expected);
                if let Some(reply) = reply {
                    socket.send(Message::Text(reply.into())).await.unwrap();
                }
            }
            let _ = socket.next().await;
        };
        let client = async {
            manager.connect_ws_for_test(url).await;
            let session_id = events.recv().await.unwrap().session_id;
            for _ in 0..2 {
                assert!(manager.status().is_active);
                assert!(manager.activate(session_id).await.unwrap());
            }
            manager.stop_locked().await;
        };
        tokio::time::timeout(Duration::from_secs(4), async { tokio::join!(server, client) }).await.unwrap();
    }

    #[tokio::test]
    async fn activation_cannot_follow_a_replacement_session() {
        let root = std::env::temp_dir().join(format!("spotifine-activation-stop-{}", std::process::id()));
        let manager = SoloistManager::new(root, 1024);
        let (tx, mut commands) = mpsc::channel(2);
        manager.control.lock().ws_tx = Some(tx);
        let session_id = manager.session_id();
        let (result, ()) = tokio::join!(manager.activate(session_id), async {
            assert_eq!(commands.recv().await, Some(SoloistCommand::Activate));
            manager.end_session(&mut manager.control.lock());
        });
        assert!(result.unwrap_err().contains("disconnected"));
        assert!(manager.activate(session_id).await.is_err());
    }

    #[tokio::test]
    async fn early_daemon_exit_leaves_no_child_for_shutdown() {
        let root = std::env::temp_dir().join(format!("spotifine-soloist-early-exit-{}", std::process::id()));
        let manager = SoloistManager::new(root, 1024);
        let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
        cmd.arg("--list").stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
        configure_hidden(&mut cmd);
        manager.control.lock().child = Some(cmd.spawn().unwrap());

        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(10), manager.wait_for_ws_endpoint()).await.unwrap(),
            WsDiscovery::Exited(Some(0))
        ));
        assert!(manager.control.lock().child.is_none(), "endpoint discovery reaped the owned process");
        manager.shutdown_sync();
    }

    #[tokio::test]
    async fn websocket_stop_and_close_emit_one_disconnect_and_fence_old_commands() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (close_tx, close_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut first = tokio_tungstenite::accept_async(tcp).await.unwrap();
            close_rx.await.unwrap();
            let _ = first.close(None).await;

            let (tcp, _) = listener.accept().await.unwrap();
            let mut second = tokio_tungstenite::accept_async(tcp).await.unwrap();
            second.next().await.unwrap().unwrap(); // get_auth_state
            let frame = second.next().await.unwrap().unwrap().into_text().unwrap();
            let command: Value = serde_json::from_str(&frame).unwrap();
            assert_eq!(command["uri"], "spotify:track:current");
        });
        let root = std::env::temp_dir().join(format!("spotifine-soloist-stop-{}", std::process::id()));
        let manager = SoloistManager::new(root, 1024);
        let mut events = manager.subscribe_events();
        manager.connect_ws_for_test(url.clone()).await;
        let first = manager.session_id();
        close_tx.send(()).unwrap();
        manager.stop_locked().await;

        let disconnected = events.try_recv().unwrap();
        assert_eq!(disconnected.event, SoloistEvent::Disconnected);
        assert!(events.try_recv().is_err(), "close and stop must not end the same session twice");

        manager.connect_ws_for_test(url).await;
        assert!(manager.send(first, SoloistCommand::Play).await.is_err());
        manager.send(disconnected.session_id, SoloistCommand::PlayUri("spotify:track:current".into())).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), server).await.unwrap().unwrap();
        manager.stop_locked().await;
    }

    #[test]
    fn process_io_counts_reads_and_writes_only_for_the_current_process() {
        let mut io = ProcessIo::default();
        assert_eq!(io.sample(123, 80, 90), 0);
        assert_eq!(io.sample(123, 100, 120), 50);
        assert_eq!(io.sample(321, 500, 300), 0);
        assert_eq!(io.sample(321, 505, 310), 15);
    }

    #[tokio::test]
    async fn playback_events_do_not_deadlock_control_mutex_while_sampling_child_pid() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.next().await.unwrap().unwrap(); // get_auth_state
            ws.send(Message::Text(
                serde_json::json!({
                    "type": "playback_state",
                    "status": "playing",
                    "is_active": true,
                    "volume": 80,
                    "shuffle": false,
                    "repeat": "off",
                    "position": { "position_ms": 1200, "timestamp_ms": 0, "speed": 1.0 },
                    "item": { "uri": "spotify:track:t1", "entity_type": "track", "name": "Track 1", "duration_ms": 180000 }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                serde_json::json!({
                    "type": "track_changed",
                    "item": { "uri": "spotify:track:t2", "entity_type": "track", "name": "Track 2", "duration_ms": 200000 }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                serde_json::json!({ "type": "playback_changed", "status": "paused" })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        });

        let root = std::env::temp_dir().join(format!("spotifine-soloist-no-deadlock-{}", std::process::id()));
        let manager = SoloistManager::new(root, 1024);
        let mut events = manager.subscribe_events();
        manager.connect_ws_for_test(url).await;

        let mut received = 0;
        for _ in 0..3 {
            let ev = tokio::time::timeout(Duration::from_secs(2), events.recv())
                .await
                .expect("playback events must not deadlock control lock")
                .unwrap();
            if matches!(
                ev.event,
                SoloistEvent::PlaybackState(_)
                    | SoloistEvent::TrackChanged { .. }
                    | SoloistEvent::PlaybackChanged { .. }
            ) {
                received += 1;
            }
        }
        assert_eq!(received, 3);
        assert!(manager.child_pid().is_none());
        assert_eq!(manager.process_io_bytes(), None);
        tokio::time::timeout(Duration::from_secs(2), server).await.unwrap().unwrap();
        manager.stop_locked().await;
    }

    #[tokio::test]
    async fn unresponsive_websocket_heartbeat_times_out_and_ends_session() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (_hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _ = ws.next().await; // consume get_auth_state, then never read/respond again.
            let _ = hold_rx.await;
        });

        let root = std::env::temp_dir().join(format!(
            "spotifine-soloist-heartbeat-timeout-{}",
            std::process::id()
        ));
        let manager = SoloistManager::new(root.clone(), 1024);
        tokio::time::timeout(
            Duration::from_secs(2),
            manager.run_ws_session_with_heartbeat(
                &url,
                Duration::from_millis(30),
                Duration::from_millis(40),
                Duration::from_millis(500),
            ),
        )
        .await
        .expect("hung WebSocket session must time out and return for daemon restart");
        drop(_hold_tx);
        let _ = server.await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn kill_child_terminates_stalled_daemon_and_cleans_ws_files() {
        let root = std::env::temp_dir().join(format!(
            "spotifine-soloist-kill-stalled-{}",
            std::process::id()
        ));
        let manager = SoloistManager::new(root.clone(), 1024);
        tokio::fs::create_dir_all(&manager.paths.data_dir).await.unwrap();
        tokio::fs::write(manager.paths.ws_addr_path(), "127.0.0.1")
            .await
            .unwrap();
        tokio::fs::write(manager.paths.ws_port_path(), "12345")
            .await
            .unwrap();

        #[cfg(windows)]
        let mut cmd = {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/C", "ping -n 10 127.0.0.1 >nul"]);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = tokio::process::Command::new("sleep");
            c.arg("10");
            c
        };
        cmd.stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
        configure_hidden(&mut cmd);
        let child = cmd.spawn().unwrap();
        let job = ProcessTreeJob::for_child(&child);
        {
            let mut ctl = manager.control.lock();
            ctl.job = job;
            ctl.child = Some(child);
        }
        assert!(manager.child_pid().is_some());

        manager.kill_child().await;
        assert!(manager.child_pid().is_none());
        assert!(!manager.paths.ws_addr_path().exists());
        assert!(!manager.paths.ws_port_path().exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn shutdown_sync_terminates_process_tree_including_grandchildren() {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        };

        let root = std::env::temp_dir().join(format!(
            "spotifine-soloist-tree-kill-{}",
            std::process::id()
        ));
        let manager = SoloistManager::new(root.clone(), 1024);

        let mut cmd = tokio::process::Command::new("cmd");
        cmd.args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        configure_hidden(&mut cmd);
        let child = cmd.spawn().unwrap();
        let parent_pid = child.id().expect("child pid");
        let job = ProcessTreeJob::for_child(&child);
        {
            let mut ctl = manager.control.lock();
            ctl.job = job;
            ctl.child = Some(child);
        }

        // Wait briefly for `cmd.exe` to spawn `PING.EXE`.
        let mut grandchild_pid = None;
        for _ in 0..30 {
            let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).unwrap() };
            let mut entry = PROCESSENTRY32W::default();
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            unsafe {
                if Process32FirstW(snap, &mut entry).as_bool() {
                    loop {
                        if entry.th32ParentProcessID == parent_pid {
                            grandchild_pid = Some(entry.th32ProcessID);
                            break;
                        }
                        if !Process32NextW(snap, &mut entry).as_bool() {
                            break;
                        }
                    }
                }
                let _ = CloseHandle(snap);
            }
            if grandchild_pid.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        manager.shutdown_sync();
        assert!(manager.child_pid().is_none());

        if let Some(child_pid) = grandchild_pid {
            let mut alive = true;
            for _ in 0..20 {
                let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).unwrap() };
                let mut entry = PROCESSENTRY32W::default();
                entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
                let mut found = false;
                unsafe {
                    if Process32FirstW(snap, &mut entry).as_bool() {
                        loop {
                            if entry.th32ProcessID == child_pid {
                                found = true;
                                break;
                            }
                            if !Process32NextW(snap, &mut entry).as_bool() {
                                break;
                            }
                        }
                    }
                    let _ = CloseHandle(snap);
                }
                if !found {
                    alive = false;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(!alive, "grandchild process {child_pid} must be killed with its parent");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
