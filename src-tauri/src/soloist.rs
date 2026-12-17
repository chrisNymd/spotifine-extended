//! Spotify Soloist local playback backend: official binary download/update,
//! OS-keyring API key storage, headless daemon supervision, and local WebSocket
//! JSON control/event client.
//!
//! Spotifine never bundles or redistributes Spotify Soloist binaries. When the
//! user selects Soloist, the official release archive is downloaded directly
//! from Spotify's CDN into Spotifine's app data directory, configured via
//! `soloist setup-api-key --data-dir ...` over stdin (keeping the key out of
//! process command lines), and supervised with `--ws 127.0.0.1:0`.

use std::collections::{HashMap, VecDeque};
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
const AUDIO_PROBE_WARMUP_MS: u64 = 4_000;
const AUDIO_PROBE_STEADY_WINDOW_GAP: Duration = Duration::from_secs(2);
const AUDIO_PROBE_STALE_TIMEOUT: Duration = Duration::from_secs(20);
const AUDIO_PROBE_BUFFERED_MS: u64 = 9_000;
const AUDIO_PROBE_BUFFERED_MAX_BYTES: u64 = 131_072;
const CACHE_HEADER_ALLOWANCE_BYTES: u64 = 4_096;
const CACHE_MIN_ENTRY_BYTES: u64 = 65_536;
const CACHE_TRACK_MATCH_MIN_BYTES: u64 = 200_000;
const CACHE_RECENT_PRELOAD_GRACE: Duration = Duration::from_secs(30);
const METADATA_RETRY_BACKOFF: Duration = Duration::from_secs(8);
const METADATA_CACHE_MAX: usize = 64;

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

struct TempArchive(PathBuf);

impl Drop for TempArchive {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(all(test, windows))]
pub fn extract_binary_from_archive(
    archive_bytes: &[u8],
    binary_name: &str,
    dest: &Path,
) -> Result<(), String> {
    extract_binary_from_reader(std::io::Cursor::new(archive_bytes), binary_name, dest)
}

#[cfg(windows)]
fn extract_binary_from_file(
    archive_path: &Path,
    binary_name: &str,
    dest: &Path,
) -> Result<(), String> {
    let file = std::fs::File::open(archive_path)
        .map_err(|e| format!("could not open downloaded Soloist archive: {e}"))?;
    extract_binary_from_reader(std::io::BufReader::new(file), binary_name, dest)
}

#[cfg(windows)]
fn extract_binary_from_reader<R: std::io::Read + std::io::Seek>(
    reader: R,
    binary_name: &str,
    dest: &Path,
) -> Result<(), String> {
    let mut archive = zip::ZipArchive::new(reader)
        .map_err(|e| format!("could not open Spotify Soloist zip archive: {e}"))?;
    let mut found = None;
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| format!("could not read archive entry: {e}"))?;
        let name = entry.name().rsplit(['/', '\\']).next().unwrap_or("");
        if name.eq_ignore_ascii_case(binary_name) && !entry.is_dir() {
            found = Some(i);
            break;
        }
    }
    let index = found.ok_or_else(|| {
        format!("Spotify Soloist archive did not contain {binary_name}")
    })?;
    let mut entry = archive
        .by_index(index)
        .map_err(|e| format!("could not open {binary_name} in archive: {e}"))?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create Soloist directory: {e}"))?;
    }
    let tmp = dest.with_extension("new");
    let mut file = std::fs::File::create(&tmp)
        .map_err(|e| format!("could not write temporary Soloist binary: {e}"))?;
    let copy_res = std::io::copy(&mut entry, &mut file)
        .and_then(|n| file.flush().map(|()| n));
    drop(file);
    let written = match copy_res {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("could not extract Soloist binary: {e}"));
        }
    };
    if written == 0 {
        let _ = std::fs::remove_file(&tmp);
        return Err("Extracted Soloist binary was empty".to_owned());
    }
    replace_file(&tmp, dest)
}

#[cfg(all(test, not(windows)))]
pub fn extract_binary_from_archive(
    archive_bytes: &[u8],
    binary_name: &str,
    dest: &Path,
) -> Result<(), String> {
    extract_binary_from_reader(std::io::Cursor::new(archive_bytes), binary_name, dest)
}

#[cfg(not(windows))]
fn extract_binary_from_file(
    archive_path: &Path,
    binary_name: &str,
    dest: &Path,
) -> Result<(), String> {
    let file = std::fs::File::open(archive_path)
        .map_err(|e| format!("could not open downloaded Soloist archive: {e}"))?;
    extract_binary_from_reader(std::io::BufReader::new(file), binary_name, dest)
}

#[cfg(not(windows))]
fn extract_binary_from_reader<R: std::io::Read>(
    reader: R,
    binary_name: &str,
    dest: &Path,
) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let gz = flate2::read::GzDecoder::new(reader);
    let mut archive = tar::Archive::new(gz);
    let entries = archive
        .entries()
        .map_err(|e| format!("could not read Spotify Soloist tar archive: {e}"))?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create Soloist directory: {e}"))?;
    }
    let tmp = dest.with_extension("new");
    for entry in entries {
        let mut entry =
            entry.map_err(|e| format!("could not read archive entry: {e}"))?;
        let matches = {
            let path = entry
                .path()
                .map_err(|e| format!("could not read entry path: {e}"))?;
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == binary_name)
        };
        if !matches || !entry.header().entry_type().is_file() {
            continue;
        }
        let mut file = std::fs::File::create(&tmp)
            .map_err(|e| format!("could not write temporary Soloist binary: {e}"))?;
        let copy_res = std::io::copy(&mut entry, &mut file)
            .and_then(|n| file.flush().map(|()| n));
        drop(file);
        let written = match copy_res {
            Ok(n) => n,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("could not extract Soloist binary: {e}"));
            }
        };
        if written == 0 {
            let _ = std::fs::remove_file(&tmp);
            return Err("Extracted Soloist binary was empty".to_owned());
        }
        if let Err(e) = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("could not mark Soloist executable: {e}"));
        }
        return replace_file(&tmp, dest);
    }
    Err(format!(
        "Spotify Soloist archive did not contain {binary_name}"
    ))
}

fn replace_file(tmp: &Path, dest: &Path) -> Result<(), String> {
    match std::fs::rename(tmp, dest) {
        Ok(()) => Ok(()),
        Err(_) => {
            if dest.exists() {
                let _ = std::fs::remove_file(dest);
            }
            std::fs::rename(tmp, dest).map_err(|e| {
                let _ = std::fs::remove_file(tmp);
                format!("could not install Soloist binary: {e}")
            })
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

fn configure_hidden_std(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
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

/// Probes `soloist --version` synchronously on startup/install.
pub fn probe_version_sync(binary: &Path) -> Option<String> {
    if !binary.is_file() {
        return None;
    }
    let mut cmd = std::process::Command::new(binary);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    configure_hidden_std(&mut cmd);
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let line = raw.lines().next()?.trim();
    if line.is_empty() {
        None
    } else {
        Some(line.to_owned())
    }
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SoloistAudioObservation {
    pub received_audio_bytes: u64,
    pub estimated_kbps: Option<u32>,
    pub quality_label: Option<String>,
    pub verdict: &'static str,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoloistCacheEntry {
    pub stem: String,
    pub len: u64,
    pub modified: Option<SystemTime>,
}

/// Scans Soloist's own audio cache (`<cache_dir>/cache/<2hex>/<stem>.file`) when
/// Settings diagnostics are open.
pub fn scan_soloist_cache_files(cache_dir: &Path) -> Vec<SoloistCacheEntry> {
    let root = cache_dir.join("cache");
    let Ok(buckets) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for bucket in buckets.flatten() {
        let Ok(file_type) = bucket.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let Ok(files) = std::fs::read_dir(bucket.path()) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            if path.extension().and_then(|e| e.to_str()) != Some("file") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let Ok(meta) = file.metadata() else {
                continue;
            };
            let len = meta.len();
            if len < CACHE_MIN_ENTRY_BYTES {
                continue;
            }
            entries.push(SoloistCacheEntry {
                stem: stem.to_ascii_lowercase(),
                len,
                modified: meta.modified().ok(),
            });
        }
    }
    entries
}

fn cache_file_matches_format_size(entry_len: u64, expected_size: u64) -> bool {
    entry_len >= expected_size && entry_len <= expected_size.saturating_add(CACHE_HEADER_ALLOWANCE_BYTES)
}

fn match_cache_and_metadata(
    meta: Option<&renderer_engine::TrackStreamMetadata>,
    entries: Option<&[SoloistCacheEntry]>,
    track_started_wall: Option<SystemTime>,
    cache_baseline: Option<&HashMap<String, u64>>,
    track_bytes: u64,
    duration_ms: u32,
    session_bytes: u64,
) -> (Option<SoloistAudioObservation>, u64, Option<u64>, Option<u32>) {
    let effective_duration = duration_ms.max(meta.map_or(0, |m| m.duration_ms));
    let mut cache_delta_bytes = 0u64;

    if let (Some(entries), Some(baseline)) = (entries, cache_baseline) {
        for entry in entries {
            let prev = baseline.get(&entry.stem).copied().unwrap_or(0);
            if entry.len > prev {
                cache_delta_bytes = cache_delta_bytes.saturating_add(entry.len - prev);
            }
        }
    }

    let lossy_ceiling = meta.and_then(|m| {
        m.formats
            .iter()
            .filter(|f| !f.lossless)
            .filter_map(|f| f.size_bytes)
            .max()
    });
    let best_lossless_est = meta.and_then(|m| {
        m.formats
            .iter()
            .find(|f| f.lossless && !f.is_24bit)
            .or_else(|| m.formats.iter().find(|f| f.lossless))
            .and_then(|f| f.size_bytes)
            .and_then(|sz| (effective_duration > 0).then(|| ((sz as u128 * 8) / u128::from(effective_duration)) as u32))
    });

    if let Some(m) = meta {
        if let Some(entries) = entries {
            // 1. Direct FileId filename match in Soloist cache.
            for fmt in &m.formats {
                if let Some(hit) = entries
                    .iter()
                    .find(|e| e.stem.eq_ignore_ascii_case(&fmt.file_id_hex))
                {
                    let kbps = (effective_duration > 0)
                        .then(|| ((hit.len as u128 * 8) / u128::from(effective_duration)) as u32);
                    let mb = hit.len as f64 / 1_048_576.0;
                    let kbps_note = kbps.map_or_else(String::new, |k| format!(" · ~{k} kbps"));
                    return (
                        Some(SoloistAudioObservation {
                            received_audio_bytes: session_bytes.max(cache_delta_bytes),
                            estimated_kbps: kbps,
                            quality_label: Some(fmt.format_label.to_owned()),
                            verdict: if fmt.lossless { "verified_lossless" } else { "verified_lossy" },
                            detail: format!(
                                "Verified {} ({mb:.1} MB{kbps_note}) in Soloist cache.",
                                fmt.format_label
                            ),
                        }),
                        cache_delta_bytes,
                        lossy_ceiling,
                        kbps,
                    );
                }
            }
        }

        // 2. Spotify internal metadata API shows this track has no FLAC stream at all.
        if !m.has_any_lossless {
            let best_label = m
                .formats
                .first()
                .map_or("Compressed stream", |f| f.format_label);
            return (
                Some(SoloistAudioObservation {
                    received_audio_bytes: session_bytes.max(cache_delta_bytes),
                    estimated_kbps: None,
                    quality_label: Some(best_label.to_owned()),
                    verdict: "verified_lossy",
                    detail: format!(
                        "Spotify stream metadata offers no FLAC stream for this track (max {best_label})."
                    ),
                }),
                cache_delta_bytes,
                lossy_ceiling,
                None,
            );
        }

        // 3. Match a freshly written/grown Soloist cache file's exact byte size against CDN lengths.
        if let Some(entries) = entries {
            let window_start = track_started_wall
                .map(|started| started.checked_sub(CACHE_RECENT_PRELOAD_GRACE).unwrap_or(started));
            let mut candidates: Vec<&SoloistCacheEntry> = entries
                .iter()
                .filter(|entry| {
                    if entry.len < CACHE_TRACK_MATCH_MIN_BYTES {
                        return false;
                    }
                    let grew = cache_baseline
                        .is_some_and(|b| entry.len > b.get(&entry.stem).copied().unwrap_or(0));
                    let recent = match (entry.modified, window_start) {
                        (Some(mtime), Some(start)) => mtime >= start,
                        _ => false,
                    };
                    grew || recent
                })
                .collect();
            candidates.sort_by(|a, b| b.modified.cmp(&a.modified));

            for entry in candidates {
                let matches: Vec<&renderer_engine::TrackFormatFile> = m
                    .formats
                    .iter()
                    .filter(|fmt| {
                        fmt.size_bytes
                            .is_some_and(|expected| cache_file_matches_format_size(entry.len, expected))
                    })
                    .collect();
                if matches.is_empty() {
                    continue;
                }
                let all_lossless = matches.iter().all(|f| f.lossless);
                let all_lossy = matches.iter().all(|f| !f.lossless);
                if all_lossless != all_lossy {
                    let chosen = matches[0];
                    let expected = chosen.size_bytes.unwrap_or(entry.len);
                    let kbps = (effective_duration > 0)
                        .then(|| ((expected as u128 * 8) / u128::from(effective_duration)) as u32);
                    let mb = expected as f64 / 1_048_576.0;
                    let kb_s = (effective_duration > 0)
                        .then(|| format!(" ({:.0} KB/s)", (expected as f64 / 1024.0) / (f64::from(effective_duration) / 1000.0)))
                        .unwrap_or_default();
                    return (
                        Some(SoloistAudioObservation {
                            received_audio_bytes: session_bytes.max(cache_delta_bytes),
                            estimated_kbps: kbps,
                            quality_label: Some(chosen.format_label.to_owned()),
                            verdict: if chosen.lossless { "verified_lossless" } else { "verified_lossy" },
                            detail: format!(
                                "Matched Spotify {} stream ({mb:.1} MB{kb_s}) in Soloist cache.",
                                chosen.format_label
                            ),
                        }),
                        cache_delta_bytes,
                        lossy_ceiling,
                        kbps,
                    );
                }
            }
        }
    }

    // 4. Actual bytes downloaded/written during this track exceed Spotify's 320 kbps Ogg file size.
    let actual_bytes = cache_delta_bytes.max(track_bytes);
    if let Some(ceiling) = lossy_ceiling {
        if effective_duration >= 15_000 && actual_bytes > ceiling.saturating_add(131_072) {
            let kbps = ((actual_bytes as u128 * 8) / u128::from(effective_duration)) as u32;
            let kb_s = (actual_bytes as f64 / 1024.0) / (f64::from(effective_duration) / 1000.0);
            let dl_mb = actual_bytes as f64 / 1_048_576.0;
            let ogg_mb = ceiling as f64 / 1_048_576.0;
            return (
                Some(SoloistAudioObservation {
                    received_audio_bytes: session_bytes.max(cache_delta_bytes),
                    estimated_kbps: Some(best_lossless_est.unwrap_or(kbps)),
                    quality_label: Some(format!("FLAC · ~{} kbps (est.)", best_lossless_est.unwrap_or(kbps))),
                    verdict: "estimated_lossless",
                    detail: format!(
                        "Downloaded {dl_mb:.1} MB ({kb_s:.0} KB/s over track duration) — exceeds Spotify's {ogg_mb:.1} MB 320 kbps Ogg file."
                    ),
                }),
                cache_delta_bytes,
                lossy_ceiling,
                best_lossless_est.or(Some(kbps)),
            );
        }
    }

    (None, cache_delta_bytes, lossy_ceiling, best_lossless_est)
}

#[derive(Default)]
struct SoloistAudioProbe {
    active: bool,
    last_poll_at: Option<Instant>,
    pid: Option<u32>,
    last_read_bytes: u64,
    last_write_bytes: u64,
    track_uri: String,
    track_duration_ms: u32,
    track_position_ms: u32,
    track_started_wall: Option<SystemTime>,
    cache_baseline: Option<HashMap<String, u64>>,
    cache_delta_bytes: u64,
    track_bytes: u64,
    track_played_ms: u64,
    steady_bytes: u64,
    steady_played_ms: u64,
    steady_windows: u32,
    last_steady_mark: Option<Instant>,
    session_bytes: u64,
    session_played_ms: u64,
    session_steady_bytes: u64,
    session_steady_played_ms: u64,
    session_steady_windows: u32,
    last_sample_at: Option<Instant>,
    last_playing: bool,
    track_hint: Option<(&'static str, bool)>,
    settled: Option<SoloistAudioObservation>,
}

impl SoloistAudioProbe {
    fn reset_counters_for_track(&mut self) {
        self.track_bytes = 0;
        self.cache_delta_bytes = 0;
        self.cache_baseline = None;
        self.track_played_ms = 0;
        self.steady_bytes = 0;
        self.steady_played_ms = 0;
        self.steady_windows = 0;
        self.last_steady_mark = None;
        self.track_hint = None;
        self.settled = None;
    }

    fn set_active(&mut self, active: bool, pid: Option<u32>, now: Instant) {
        if !active {
            *self = Self::default();
            return;
        }
        if self.active {
            self.last_poll_at = Some(now);
            return;
        }
        *self = Self::default();
        self.active = true;
        self.last_poll_at = Some(now);
        self.last_sample_at = Some(now);
        self.pid = pid;
        let (read, write) = pid.and_then(read_process_io_bytes).unwrap_or((0, 0));
        self.last_read_bytes = read;
        self.last_write_bytes = write;
    }

    fn is_stale(&self, now: Instant) -> bool {
        self.active
            && self
                .last_poll_at
                .is_some_and(|t| now.saturating_duration_since(t) > AUDIO_PROBE_STALE_TIMEOUT)
    }

    fn observe_log_line(&mut self, line: &str) {
        if !self.active {
            return;
        }
        if let Some(hint) = parse_codec_hint(line) {
            self.track_hint = Some(hint);
        }
    }

    fn update_position_only(&mut self, position_ms: u32, now: Instant) {
        if !self.active || self.track_uri.is_empty() {
            return;
        }
        let backward_seek = position_ms.saturating_add(3_000) < self.track_position_ms;
        let forward_seek = position_ms > self.track_position_ms.saturating_add(12_000);
        if backward_seek || forward_seek {
            self.reset_counters_for_track();
            self.last_sample_at = Some(now);
        }
        self.track_position_ms = position_ms;
    }

    fn update(
        &mut self,
        pid: Option<u32>,
        uri: &str,
        duration_ms: u32,
        playing: bool,
        position_ms: u32,
        now: Instant,
    ) -> SoloistAudioObservation {
        self.update_with_context(pid, uri, duration_ms, playing, position_ms, now, None, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn update_with_context(
        &mut self,
        pid: Option<u32>,
        uri: &str,
        duration_ms: u32,
        playing: bool,
        position_ms: u32,
        now: Instant,
        metadata: Option<&renderer_engine::TrackStreamMetadata>,
        cache_entries: Option<&[SoloistCacheEntry]>,
    ) -> SoloistAudioObservation {
        if pid != self.pid {
            self.pid = pid;
            let (read, write) = pid.and_then(read_process_io_bytes).unwrap_or((0, 0));
            self.last_read_bytes = read;
            self.last_write_bytes = write;
            self.reset_counters_for_track();
            self.session_bytes = 0;
            self.session_played_ms = 0;
            self.session_steady_bytes = 0;
            self.session_steady_played_ms = 0;
            self.session_steady_windows = 0;
            self.last_sample_at = Some(now);
            self.last_playing = playing;
        }

        let mut dt_ms = 0u64;
        if let Some(prev) = self.last_sample_at {
            if self.last_playing && !self.track_uri.is_empty() {
                dt_ms = u64::try_from(now.saturating_duration_since(prev).as_millis()).unwrap_or(0);
                self.track_played_ms = self.track_played_ms.saturating_add(dt_ms);
                self.session_played_ms = self.session_played_ms.saturating_add(dt_ms);
            }
        }
        self.last_sample_at = Some(now);
        self.last_playing = playing;

        let io_delta = if let Some((read, write)) = pid.and_then(read_process_io_bytes) {
            let r_delta = read.saturating_sub(self.last_read_bytes);
            let w_delta = write.saturating_sub(self.last_write_bytes);
            self.last_read_bytes = read;
            self.last_write_bytes = write;
            r_delta.max(w_delta)
        } else {
            0
        };

        if !uri.is_empty() && uri != self.track_uri {
            let had_track = !self.track_uri.is_empty();
            if had_track {
                self.session_bytes = self.session_bytes.saturating_add(io_delta);
            }
            self.track_uri = uri.to_owned();
            self.track_duration_ms = duration_ms;
            self.track_position_ms = position_ms;
            self.track_started_wall = Some(
                SystemTime::now()
                    .checked_sub(Duration::from_millis(u64::from(position_ms)))
                    .unwrap_or_else(SystemTime::now),
            );
            self.reset_counters_for_track();
            if had_track {
                self.track_bytes = io_delta;
            }
        } else if !self.track_uri.is_empty() {
            if duration_ms > 0 {
                self.track_duration_ms = duration_ms;
            }
            if self.track_started_wall.is_none() {
                self.track_started_wall = Some(
                    SystemTime::now()
                        .checked_sub(Duration::from_millis(u64::from(position_ms)))
                        .unwrap_or_else(SystemTime::now),
                );
            }
            let backward_seek = position_ms.saturating_add(3_000) < self.track_position_ms;
            let forward_seek = position_ms > self.track_position_ms.saturating_add(12_000);
            if backward_seek || forward_seek {
                self.reset_counters_for_track();
            } else {
                self.track_bytes = self.track_bytes.saturating_add(io_delta);
                self.session_bytes = self.session_bytes.saturating_add(io_delta);
                if dt_ms > 0 && self.track_played_ms > AUDIO_PROBE_WARMUP_MS {
                    self.steady_bytes = self.steady_bytes.saturating_add(io_delta);
                    self.steady_played_ms = self.steady_played_ms.saturating_add(dt_ms);
                    self.session_steady_bytes = self.session_steady_bytes.saturating_add(io_delta);
                    self.session_steady_played_ms =
                        self.session_steady_played_ms.saturating_add(dt_ms);
                    if io_delta >= 16_384
                        && self.last_steady_mark.is_none_or(|t| {
                            now.saturating_duration_since(t) >= AUDIO_PROBE_STEADY_WINDOW_GAP
                        })
                    {
                        self.steady_windows = self.steady_windows.saturating_add(1);
                        self.session_steady_windows =
                            self.session_steady_windows.saturating_add(1);
                        self.last_steady_mark = Some(now);
                    }
                }
            }
            self.track_position_ms = position_ms;
        }

        if let Some(entries) = cache_entries {
            if self.cache_baseline.is_none() && !self.track_uri.is_empty() {
                let mut map = HashMap::with_capacity(entries.len());
                for entry in entries {
                    map.insert(entry.stem.clone(), entry.len);
                }
                self.cache_baseline = Some(map);
            }
        }

        let (matched_obs, cache_delta, _lossy_ceiling, _meta_kbps) = match_cache_and_metadata(
            metadata,
            cache_entries,
            self.track_started_wall,
            self.cache_baseline.as_ref(),
            self.track_bytes,
            self.track_duration_ms,
            self.session_bytes,
        );
        self.cache_delta_bytes = self.cache_delta_bytes.max(cache_delta);

        if let Some(obs) = matched_obs {
            let is_settled = matches!(
                obs.verdict,
                "verified_lossless" | "verified_lossy" | "estimated_lossless" | "estimated_lossy"
            );
            if is_settled {
                self.settled = Some(obs.clone());
            }
            return obs;
        }

        let effective_track_bytes = self.track_bytes.max(self.cache_delta_bytes);
        let obs = evaluate_soloist_observation(
            &self.track_uri,
            self.track_duration_ms,
            self.track_position_ms,
            effective_track_bytes,
            self.track_played_ms,
            self.steady_bytes,
            self.steady_played_ms,
            self.steady_windows,
            self.session_bytes.max(self.cache_delta_bytes),
            self.session_played_ms,
            self.session_steady_bytes,
            self.session_steady_played_ms,
            self.session_steady_windows,
            playing,
            self.track_hint,
        );
        let settled_verdict = matches!(
            obs.verdict,
            "verified_lossless" | "verified_lossy" | "estimated_lossless" | "estimated_lossy"
        );
        if settled_verdict {
            self.settled = Some(obs.clone());
            return obs;
        }
        if let Some(prev) = &self.settled {
            return SoloistAudioObservation {
                received_audio_bytes: obs.received_audio_bytes,
                ..prev.clone()
            };
        }
        obs
    }
}

fn parse_codec_hint(line: &str) -> Option<(&'static str, bool)> {
    let lower = line.to_ascii_lowercase();
    if lower.contains("flac_24bit") || (lower.contains("flac") && lower.contains("24-bit")) {
        return Some(("FLAC · 24-bit lossless", true));
    }
    if lower.contains("flac") || lower.contains("lossless") {
        return Some(("FLAC · lossless", true));
    }
    if lower.contains("vorbis") && lower.contains("320") {
        return Some(("Ogg Vorbis · 320 kbps", false));
    }
    if lower.contains("vorbis") && lower.contains("160") {
        return Some(("Ogg Vorbis · 160 kbps", false));
    }
    None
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

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn evaluate_soloist_quality(
    uri: &str,
    duration_ms: u32,
    position_ms: u32,
    track_bytes: u64,
    track_played_ms: u64,
    session_bytes: u64,
    session_played_ms: u64,
    hint: Option<(&'static str, bool)>,
) -> SoloistAudioObservation {
    evaluate_soloist_observation(
        uri,
        duration_ms,
        position_ms,
        track_bytes,
        track_played_ms,
        0,
        0,
        0,
        session_bytes,
        session_played_ms,
        0,
        0,
        0,
        true,
        hint,
    )
}

#[allow(clippy::too_many_arguments)]
fn evaluate_soloist_observation(
    uri: &str,
    duration_ms: u32,
    position_ms: u32,
    track_bytes: u64,
    track_played_ms: u64,
    steady_bytes: u64,
    steady_played_ms: u64,
    steady_windows: u32,
    session_bytes: u64,
    session_played_ms: u64,
    session_steady_bytes: u64,
    session_steady_played_ms: u64,
    session_steady_windows: u32,
    playing: bool,
    hint: Option<(&'static str, bool)>,
) -> SoloistAudioObservation {
    if uri.is_empty() {
        return SoloistAudioObservation {
            received_audio_bytes: session_bytes,
            estimated_kbps: None,
            quality_label: None,
            verdict: "idle",
            detail: "Start playback to inspect the delivered audio stream.".to_owned(),
        };
    }

    if let Some((label, lossless)) = hint {
        return SoloistAudioObservation {
            received_audio_bytes: session_bytes,
            estimated_kbps: None,
            quality_label: Some(label.to_owned()),
            verdict: if lossless { "verified_lossless" } else { "verified_lossy" },
            detail: format!("Detected {label} from Soloist."),
        };
    }

    let full_track_kbps = (duration_ms >= 15_000 && track_bytes >= 256_000)
        .then(|| ((track_bytes as u128 * 8) / u128::from(duration_ms)) as u32);
    let steady_kbps = (steady_played_ms >= 12_000 && steady_windows >= 3 && steady_bytes >= 650_000)
        .then(|| ((steady_bytes as u128 * 8) / u128::from(steady_played_ms)) as u32);
    let session_steady_kbps = (session_steady_played_ms >= 25_000
        && session_steady_windows >= 4
        && session_steady_bytes >= 1_500_000)
        .then(|| ((session_steady_bytes as u128 * 8) / u128::from(session_steady_played_ms)) as u32);
    let session_kbps = (session_played_ms >= 60_000 && session_bytes >= 512_000)
        .then(|| ((session_bytes as u128 * 8) / u128::from(session_played_ms)) as u32);

    if let Some(kbps) = full_track_kbps.filter(|&k| k >= 430) {
        return SoloistAudioObservation {
            received_audio_bytes: session_bytes,
            estimated_kbps: Some(kbps),
            quality_label: Some(format!("FLAC · ~{kbps} kbps (est.)")),
            verdict: "estimated_lossless",
            detail: format!(
                "Estimated ~{kbps} kbps across the track duration — above the 320 kbps lossy ceiling."
            ),
        };
    }

    if let Some(kbps) = steady_kbps.filter(|&k| k >= 460) {
        return SoloistAudioObservation {
            received_audio_bytes: session_bytes,
            estimated_kbps: Some(kbps),
            quality_label: Some(format!("FLAC · ~{kbps} kbps (est.)")),
            verdict: "estimated_lossless",
            detail: format!(
                "Sustained ~{kbps} kbps Soloist audio I/O while in Settings — above the 320 kbps lossy ceiling."
            ),
        };
    }

    if let Some(kbps) = session_steady_kbps.filter(|&k| k >= 460) {
        return SoloistAudioObservation {
            received_audio_bytes: session_bytes,
            estimated_kbps: Some(kbps),
            quality_label: Some(format!("FLAC · ~{kbps} kbps (est.)")),
            verdict: "estimated_lossless",
            detail: format!(
                "Sustained ~{kbps} kbps Soloist I/O — above the 320 kbps lossy ceiling."
            ),
        };
    }

    if session_played_ms >= 120_000 {
        if let Some(kbps) = session_kbps.filter(|&k| k >= 480) {
            return SoloistAudioObservation {
                received_audio_bytes: session_bytes,
                estimated_kbps: Some(kbps),
                quality_label: Some(format!("FLAC · ~{kbps} kbps (est.)")),
                verdict: "estimated_lossless",
                detail: format!(
                    "Estimated ~{kbps} kbps sustained Soloist I/O — above the 320 kbps lossy ceiling."
                ),
            };
        }
    }

    let track_settled = duration_ms >= 15_000
        && position_ms >= duration_ms.saturating_mul(85) / 100
        && track_played_ms >= u64::from(duration_ms.saturating_mul(60) / 100)
        && track_bytes >= 400_000;
    if track_settled {
        if let Some(kbps) = full_track_kbps.filter(|&k| k <= 380) {
            return SoloistAudioObservation {
                received_audio_bytes: session_bytes,
                estimated_kbps: Some(kbps),
                quality_label: Some(format!("Lossy · ~{kbps} kbps (est.)")),
                verdict: "estimated_lossy",
                detail: format!(
                    "Estimated ~{kbps} kbps across the track — consistent with compressed audio (≤320 kbps)."
                ),
            };
        }
    }

    if steady_played_ms >= 30_000 && steady_windows >= 4 && steady_bytes >= 800_000 {
        if let Some(kbps) = steady_kbps.filter(|&k| (120..=370).contains(&k)) {
            return SoloistAudioObservation {
                received_audio_bytes: session_bytes,
                estimated_kbps: Some(kbps),
                quality_label: Some(format!("Lossy · ~{kbps} kbps (est.)")),
                verdict: "estimated_lossy",
                detail: format!(
                    "Sustained ~{kbps} kbps Soloist I/O — consistent with compressed audio (≤320 kbps)."
                ),
            };
        }
    }

    if session_played_ms >= 150_000 && session_bytes >= 2_000_000 {
        if let Some(kbps) = session_kbps.filter(|&k| k <= 380) {
            return SoloistAudioObservation {
                received_audio_bytes: session_bytes,
                estimated_kbps: Some(kbps),
                quality_label: Some(format!("Lossy · ~{kbps} kbps (est.)")),
                verdict: "estimated_lossy",
                detail: format!(
                    "Estimated ~{kbps} kbps sustained Soloist I/O — consistent with compressed audio (≤320 kbps)."
                ),
            };
        }
    }

    if playing && track_played_ms >= AUDIO_PROBE_BUFFERED_MS && track_bytes < AUDIO_PROBE_BUFFERED_MAX_BYTES {
        return SoloistAudioObservation {
            received_audio_bytes: session_bytes,
            estimated_kbps: None,
            quality_label: Some("Buffered in Soloist".to_owned()),
            verdict: "buffered",
            detail: "Current track was already buffered before opening Settings. Skip or wait for the next track to measure bitrate.".to_owned(),
        };
    }

    if !playing {
        return SoloistAudioObservation {
            received_audio_bytes: session_bytes,
            estimated_kbps: None,
            quality_label: None,
            verdict: "paused",
            detail: "Playback is paused. Press play while in Settings to measure stream bitrate.".to_owned(),
        };
    }

    SoloistAudioObservation {
        received_audio_bytes: session_bytes,
        estimated_kbps: full_track_kbps
            .filter(|_| track_played_ms >= 30_000)
            .or_else(|| steady_kbps.filter(|_| steady_played_ms >= 8_000)),
        quality_label: Some("Measuring bitrate…".to_owned()),
        verdict: "measuring",
        detail: "Sampling Soloist audio I/O while Settings is open to distinguish FLAC from ≤320 kbps lossy audio.".to_owned(),
    }
}

/// Manages the Spotify Soloist binary, API key, background daemon process, and
/// local WebSocket session.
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
    crossfade_ms: AtomicU64,
    initial_volume: AtomicU8,
    device_name: Mutex<String>,
    audio_probe_active: AtomicBool,
    audio_probe: Mutex<SoloistAudioProbe>,
    stream_metadata: Mutex<MetadataCache>,
    last_recovery: Mutex<Option<Instant>>,
}

#[derive(Default)]
struct MetadataCache {
    order: VecDeque<String>,
    entries: HashMap<String, renderer_engine::TrackStreamMetadata>,
    failures: HashMap<String, Instant>,
}

impl SoloistManager {
    /// Creates a manager backed by `root_dir` (normally `data_dir().join("soloist")`).
    /// Never runs synchronous subprocesses or OS keyring prompts on the main thread.
    pub fn new(root_dir: PathBuf, cache_limit_mb: u64) -> Arc<Self> {
        let paths = SoloistPaths::new(root_dir);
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
            crossfade_ms: AtomicU64::new(0),
            initial_volume: AtomicU8::new(100),
            device_name: Mutex::new(DEFAULT_DEVICE_NAME.to_owned()),
            audio_probe_active: AtomicBool::new(false),
            audio_probe: Mutex::new(SoloistAudioProbe::default()),
            stream_metadata: Mutex::new(MetadataCache::default()),
            last_recovery: Mutex::new(None),
        })
    }

    pub fn cache_dir(&self) -> &Path {
        &self.paths.cache_dir
    }

    pub fn cached_stream_metadata(&self, uri: &str) -> Option<renderer_engine::TrackStreamMetadata> {
        self.stream_metadata.lock().entries.get(uri).cloned()
    }

    pub fn should_fetch_stream_metadata(&self, uri: &str) -> bool {
        let mut cache = self.stream_metadata.lock();
        if cache.entries.contains_key(uri) {
            return false;
        }
        if let Some(at) = cache.failures.get(uri) {
            if Instant::now().saturating_duration_since(*at) < METADATA_RETRY_BACKOFF {
                return false;
            }
            cache.failures.remove(uri);
        }
        true
    }

    pub fn store_stream_metadata(&self, uri: &str, meta: renderer_engine::TrackStreamMetadata) {
        let mut cache = self.stream_metadata.lock();
        cache.failures.remove(uri);
        if !cache.entries.contains_key(uri) {
            while cache.order.len() >= METADATA_CACHE_MAX {
                if let Some(old) = cache.order.pop_front() {
                    cache.entries.remove(&old);
                }
            }
            cache.order.push_back(uri.to_owned());
        }
        cache.entries.insert(uri.to_owned(), meta);
    }

    pub fn note_stream_metadata_failure(&self, uri: &str) {
        self.stream_metadata.lock().failures.insert(uri.to_owned(), Instant::now());
    }

    /// Enables or disables Soloist I/O sampling so measurements only run while Settings is open.
    pub fn set_audio_probe_active(&self, active: bool) {
        let pid = if active { self.child_pid() } else { None };
        let mut probe = self.audio_probe.lock();
        probe.set_active(active, pid, Instant::now());
        self.audio_probe_active.store(active, Ordering::Relaxed);
        if !active {
            *self.stream_metadata.lock() = MetadataCache::default();
        }
    }

    /// Samples `soloist.exe` I/O and returns a best-effort lossless vs. lossy check.
    pub fn audio_observation(
        &self,
        uri: &str,
        duration_ms: u32,
        playing: bool,
        position_ms: u32,
    ) -> SoloistAudioObservation {
        self.observe_audio_with_context(uri, duration_ms, playing, position_ms, None, None)
    }

    /// Evaluates Soloist output quality using Spotify internal track metadata,
    /// `soloist/cache` audio files, and measured download bytes/s while Settings is open.
    pub fn observe_audio_with_context(
        &self,
        uri: &str,
        duration_ms: u32,
        playing: bool,
        position_ms: u32,
        metadata: Option<&renderer_engine::TrackStreamMetadata>,
        cache_entries: Option<&[SoloistCacheEntry]>,
    ) -> SoloistAudioObservation {
        let now = Instant::now();
        let pid = self.child_pid();
        let mut probe = self.audio_probe.lock();
        probe.set_active(true, pid, now);
        self.audio_probe_active.store(true, Ordering::Relaxed);
        probe.update_with_context(pid, uri, duration_ms, playing, position_ms, now, metadata, cache_entries)
    }

    pub fn status(&self) -> SoloistStatus {
        self.status.lock().clone()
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

    /// Sets Spotify's crossfade preferences for Soloist (`prefs`) so the daemon
    /// reflects the user's configured duration on startup.
    pub async fn set_crossfade_ms(&self, crossfade_ms: u32) -> Result<(), String> {
        self.crossfade_ms.store(u64::from(crossfade_ms), Ordering::Relaxed);
        self.apply_crossfade_preferences().await
    }

    async fn apply_crossfade_preferences(&self) -> Result<(), String> {
        let crossfade_ms = self.crossfade_ms.load(Ordering::Relaxed) as u32;
        let enabled = crossfade_ms > 0;
        let crossfade_time = crossfade_ms.to_string();
        let preferences = [
            ("audio.crossfade_v2", if enabled { "1" } else { "0" }),
            ("audio.crossfade.time_v2", crossfade_time.as_str()),
        ];
        let settings_dir = self.paths.data_dir.join("settings");
        tokio::fs::create_dir_all(&settings_dir)
            .await
            .map_err(|error| format!("Could not prepare Soloist preferences: {error}"))?;
        update_soloist_preferences(&settings_dir.join("prefs"), &preferences).await?;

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
                update_soloist_preferences(&entry.path().join("prefs"), &preferences).await?;
            }
        }
        Ok(())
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
        Ok(self.status())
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

    /// Checks whether a newer official Soloist build is available on Spotify's
    /// CDN (via `ETag` / `Last-Modified`), downloading and replacing the binary
    /// only when missing or actually updated.
    pub async fn install_or_update(self: &Arc<Self>) -> Result<SoloistUpdateOutcome, String> {
        let _op = self.op_lock.lock().await;
        let build = platform_build()
            .ok_or_else(|| "Spotify Soloist has no official build for this platform.".to_owned())?;
        let already_installed = self.paths.binary.is_file();

        let cached_tag = if already_installed {
            tokio::fs::read_to_string(self.paths.release_tag_path())
                .await
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        if let Some(cached) = cached_tag.as_deref() {
            if let Ok(resp) = Self::build_http_client().head(build.url).send().await {
                if resp.status().is_success() {
                    if let Some(remote_tag) = response_release_tag(&resp) {
                        if remote_tag == cached {
                            return Ok(SoloistUpdateOutcome {
                                status: self.status(),
                                updated: false,
                                message: "Already on the latest version.".to_owned(),
                            });
                        }
                    }
                }
            }
        }

        let (was_enabled, previous_version, previous_state) = {
            let st = self.status.lock();
            (st.enabled, st.version.clone(), st.state.clone())
        };
        let phase = if already_installed { "updating" } else { "downloading" };
        let (archive, release_tag) = match self.fetch_archive(build.url, phase).await {
            Ok(fetched) => fetched,
            Err(error) => {
                // Keep the existing running daemon untouched and restore its previous state.
                if already_installed {
                    self.update_status(|s| {
                        s.state = previous_state;
                    });
                } else {
                    self.update_status(|s| {
                        s.state = "error".to_owned();
                        s.error = error.clone();
                    });
                }
                return Err(error);
            }
        };

        self.stop_locked().await;
        let dest = self.paths.binary.clone();
        let binary_name = build.binary_name;
        let extracted = tokio::task::spawn_blocking(move || -> Result<String, String> {
            let archive = archive;
            extract_binary_from_file(&archive.0, binary_name, &dest)?;
            Ok(probe_version_sync(&dest).unwrap_or_default())
        })
        .await
        .map_err(|e| format!("Soloist extraction task failed: {e}"))?;

        let version = match extracted {
            Ok(v) => v,
            Err(error) => {
                self.update_status(|s| {
                    s.state = "error".to_owned();
                    s.logged_in = false;
                    s.is_active = false;
                    s.error = error.clone();
                });
                return Err(error);
            }
        };
        if let Some(tag) = release_tag.as_deref() {
            let _ = tokio::fs::write(self.paths.release_tag_path(), tag).await;
        }
        self.update_status(|s| {
            s.installed = true;
            s.version = version.clone();
            s.error.clear();
        });
        if was_enabled && self.status.lock().has_api_key {
            self.start_supervisor_locked().await;
        } else {
            self.update_status(|s| {
                s.state = if s.enabled {
                    "setup_required".to_owned()
                } else {
                    "off".to_owned()
                };
            });
        }
        let updated = !already_installed
            || version != previous_version
            || (release_tag.is_some() && release_tag != cached_tag);
        let message = if !already_installed {
            "Downloaded Spotify Soloist.".to_owned()
        } else if updated {
            "Updated to the latest version.".to_owned()
        } else {
            "Already on the latest version.".to_owned()
        };
        Ok(SoloistUpdateOutcome {
            status: self.status(),
            updated,
            message,
        })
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
        self.set_audio_probe_active(false);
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

    async fn stop_locked(&self) {
        self.request_stop(&mut self.control.lock());
        let mut task = self.supervisor_task.lock().await;
        if let Some(handle) = task.as_mut() {
            let _ = handle.await;
            *task = None;
        }
        // A stopped supervisor may have dispatched extraction to the blocking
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

    async fn fetch_archive(&self, url: &str, phase: &str) -> Result<(TempArchive, Option<String>), String> {
        self.update_status(|s| {
            s.state = phase.to_owned();
            s.error.clear();
        });
        log::info(&format!("downloading Spotify Soloist from {url}"));
        let mut response = Self::build_http_client()
            .get(url)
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
        if let Some(parent) = self.paths.binary.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("Could not create Soloist directory: {e}"))?;
        }
        let archive_path = self.paths.binary.with_extension(format!("download.{}.tmp", std::process::id()));
        let temp = TempArchive(archive_path.clone());
        let mut file = tokio::fs::File::create(&archive_path)
            .await
            .map_err(|e| format!("Could not create temporary Soloist archive: {e}"))?;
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
        Ok((temp, release_tag))
    }

    async fn download_and_extract(&self, phase: &str) -> Result<String, String> {
        let build = platform_build()
            .ok_or_else(|| "Spotify Soloist has no official build for this platform.".to_owned())?;
        let (archive, release_tag) = self.fetch_archive(build.url, phase).await?;
        let dest = self.paths.binary.clone();
        let binary_name = build.binary_name;
        let tag_path = self.paths.release_tag_path();
        let install = Arc::clone(&self.binary_install).lock_owned().await;
        let version = tokio::task::spawn_blocking(move || -> Result<String, String> {
            let _install = install;
            let archive = archive;
            extract_binary_from_file(&archive.0, binary_name, &dest)?;
            if let Some(tag) = release_tag {
                let _ = std::fs::write(tag_path, tag);
            }
            Ok(probe_version_sync(&dest).unwrap_or_default())
        })
        .await
        .map_err(|e| format!("Soloist extraction task failed: {e}"))??;
        log::info(&format!("installed Spotify Soloist: {version}"));
        self.update_status(|s| {
            s.installed = true;
            s.version = version.clone();
            s.error.clear();
        });
        Ok(version)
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
            let bin = self.paths.binary.clone();
            if let Ok(Some(version)) = tokio::task::spawn_blocking(move || probe_version_sync(&bin)).await {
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
            let _ = tokio::fs::remove_file(self.paths.ws_addr_path()).await;
            let _ = tokio::fs::remove_file(self.paths.ws_port_path()).await;

            let cache_mb = clamp_cache_size_mb(self.cache_limit_mb.load(Ordering::Relaxed));
            let initial_vol = self.initial_volume.load(Ordering::Relaxed).min(100);

            let mut cmd = tokio::process::Command::new(&self.paths.binary);
            cmd.arg("-n")
                .arg(self.device_name.lock().clone())
                .arg("-D")
                .arg(&self.paths.data_dir)
                .arg("-C")
                .arg(&self.paths.cache_dir)
                .arg("-z")
                .arg(cache_mb.to_string())
                .arg("-i")
                .arg(initial_vol.to_string())
                .arg("-w")
                .arg("127.0.0.1:0")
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

            let last_stderr = Arc::new(Mutex::new(String::new()));
            if let Some(stderr) = stderr {
                let last = Arc::clone(&last_stderr);
                let manager = Arc::clone(&self);
                tokio::spawn(async move {
                    let mut lines = BufReader::new(stderr).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            log::warn(&format!("soloist: {trimmed}"));
                            if manager.audio_probe_active.load(Ordering::Relaxed) {
                                manager.audio_probe.lock().observe_log_line(trimmed);
                            }
                            *last.lock() = trimmed.to_owned();
                        }
                    }
                });
            }
            if let Some(stdout) = stdout {
                let manager = Arc::clone(&self);
                tokio::spawn(async move {
                    let mut lines = BufReader::new(stdout).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            log::info(&format!("soloist: {trimmed}"));
                            if manager.audio_probe_active.load(Ordering::Relaxed) {
                                manager.audio_probe.lock().observe_log_line(trimmed);
                            }
                        }
                    }
                });
            }

            match self.wait_for_ws_endpoint().await {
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
                    let detail = last_stderr.lock().clone();
                    let message = if detail.is_empty() {
                        format!("Spotify Soloist exited unexpectedly (code {:?}).", code)
                    } else {
                        format!("Spotify Soloist stopped: {detail}")
                    };
                    if code == Some(1) {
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
                    if crash_count > MAX_CRASH_RETRIES {
                        self.set_supervisor_error(
                            "Spotify Soloist started but did not open its local WebSocket API."
                                .to_owned(),
                        );
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(u64::from(crash_count) * 2)).await;
                    continue;
                }
                WsDiscovery::Ready(ws_url) => {
                    log::info(&format!("connecting to Spotify Soloist at {ws_url}"));
                    let session_started = Instant::now();
                    self.run_ws_session(&ws_url).await;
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
                        if crash_count > MAX_CRASH_RETRIES {
                            let detail = last_stderr.lock().clone();
                            self.set_supervisor_error(if detail.is_empty() {
                                format!("Spotify Soloist exited (code {:?}).", code)
                            } else {
                                format!("Spotify Soloist stopped: {detail}")
                            });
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
                        if crash_count > MAX_CRASH_RETRIES {
                            self.set_supervisor_error(
                                "Lost connection to Spotify Soloist local API.".to_owned(),
                            );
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
                                let pid = ctl.child.as_ref().and_then(tokio::process::Child::id);
                                self.apply_event_to_status(&event, pid);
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

    fn apply_event_to_status(&self, event: &SoloistEvent, pid: Option<u32>) {
        match event {
            SoloistEvent::AuthState {
                logged_in,
                is_active,
                device_name,
            } => {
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
                if self.audio_probe_active.load(Ordering::Relaxed) {
                    let now = Instant::now();
                    let mut probe = self.audio_probe.lock();
                    if probe.is_stale(now) {
                        probe.set_active(false, None, now);
                        self.audio_probe_active.store(false, Ordering::Relaxed);
                    } else {
                        probe.update(
                            pid,
                            &snapshot.item.uri,
                            snapshot.item.duration_ms,
                            snapshot.status == "playing",
                            snapshot.position.position_ms,
                            now,
                        );
                    }
                }
            }
            SoloistEvent::TrackChanged { item } => {
                if self.audio_probe_active.load(Ordering::Relaxed) {
                    let now = Instant::now();
                    let mut probe = self.audio_probe.lock();
                    if probe.is_stale(now) {
                        probe.set_active(false, None, now);
                        self.audio_probe_active.store(false, Ordering::Relaxed);
                    } else {
                        probe.update(pid, &item.uri, item.duration_ms, true, 0, now);
                    }
                }
            }
            SoloistEvent::PlaybackChanged { status } => {
                if self.audio_probe_active.load(Ordering::Relaxed) {
                    let now = Instant::now();
                    let mut probe = self.audio_probe.lock();
                    if probe.is_stale(now) {
                        probe.set_active(false, None, now);
                        self.audio_probe_active.store(false, Ordering::Relaxed);
                    } else {
                        let uri = probe.track_uri.clone();
                        let dur = probe.track_duration_ms;
                        let pos = probe.track_position_ms;
                        probe.update(pid, &uri, dur, status == "playing", pos, now);
                    }
                }
            }
            SoloistEvent::PositionSync { position } => {
                if self.audio_probe_active.load(Ordering::Relaxed) {
                    let now = Instant::now();
                    let mut probe = self.audio_probe.lock();
                    if probe.is_stale(now) {
                        probe.set_active(false, None, now);
                        self.audio_probe_active.store(false, Ordering::Relaxed);
                    } else {
                        probe.update_position_only(position.position_ms, now);
                    }
                }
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
        .map_err(|error| format!("Could not save Soloist crossfade preference: {error}"))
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
    fn soloist_stopped_position_does_not_spend_the_crossfade_window() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
        let stopped = SoloistPosition { position_ms: 94_000, timestamp_ms: now - 6_000, speed: 0.0 };
        assert_eq!(stopped.projected_now(true), 94_000);
        assert!((SoloistPosition { speed: 1.0, ..stopped }).projected_now(true) >= 100_000);
    }

    #[test]
    fn encodes_every_soloist_wire_command_accurately() {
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
    fn extracts_windows_zip_archive() {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut buf);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer.start_file("CHANGELOG.md", options).unwrap();
            writer.write_all(b"changelog").unwrap();
            writer.start_file("soloist.exe", options).unwrap();
            writer.write_all(b"MZ-fake-soloist-binary").unwrap();
            writer.finish().unwrap();
        }
        let dir = std::env::temp_dir().join(format!(
            "spotifine-soloist-zip-test-{}",
            std::process::id()
        ));
        let dest = dir.join("bin").join("soloist.exe");
        extract_binary_from_archive(buf.get_ref(), "soloist.exe", &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"MZ-fake-soloist-binary");
        let _ = std::fs::remove_dir_all(&dir);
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
    fn soloist_quality_estimator_distinguishes_flac_from_lossy() {
        let flac = evaluate_soloist_quality(
            "spotify:track:a",
            200_000,
            25_000,
            22_500_000,
            25_000,
            22_500_000,
            25_000,
            None,
        );
        assert_eq!(flac.verdict, "estimated_lossless");
        assert!(flac.estimated_kbps.unwrap() >= 850);

        let early_unknown = evaluate_soloist_quality(
            "spotify:track:b",
            200_000,
            30_000,
            6_000_000,
            30_000,
            6_000_000,
            30_000,
            None,
        );
        assert_eq!(early_unknown.verdict, "measuring");

        let settled_lossy = evaluate_soloist_quality(
            "spotify:track:c",
            200_000,
            180_000,
            8_000_000,
            180_000,
            8_000_000,
            180_000,
            None,
        );
        assert_eq!(settled_lossy.verdict, "estimated_lossy");
        assert!(settled_lossy.estimated_kbps.unwrap() <= 350);

        let sustained_mid_track_flac = evaluate_soloist_observation(
            "spotify:track:d",
            240_000,
            75_000,
            1_600_000,
            20_000,
            1_400_000,
            16_000,
            4,
            1_600_000,
            20_000,
            1_400_000,
            16_000,
            4,
            true,
            None,
        );
        assert_eq!(sustained_mid_track_flac.verdict, "estimated_lossless");
        assert!(sustained_mid_track_flac.estimated_kbps.unwrap() >= 650);

        let buffered = evaluate_soloist_observation(
            "spotify:track:e",
            200_000,
            90_000,
            8_192,
            10_000,
            0,
            6_000,
            0,
            8_192,
            10_000,
            0,
            6_000,
            0,
            true,
            None,
        );
        assert_eq!(buffered.verdict, "buffered");

        let paused = evaluate_soloist_observation(
            "spotify:track:f",
            200_000,
            20_000,
            100_000,
            2_000,
            0,
            0,
            0,
            100_000,
            2_000,
            0,
            0,
            0,
            false,
            None,
        );
        assert_eq!(paused.verdict, "paused");
    }

    #[test]
    fn audio_probe_stays_inactive_until_settings_enables_it() {
        let root = std::env::temp_dir().join(format!(
            "spotifine-soloist-probe-gate-{}",
            std::process::id()
        ));
        let manager = SoloistManager::new(root, 1024);
        assert!(!manager.audio_probe_active.load(Ordering::Relaxed));

        let snapshot = SoloistEvent::PlaybackState(SoloistSnapshot {
            status: "playing".into(),
            item: SoloistEntity {
                uri: "spotify:track:gated".into(),
                duration_ms: 180_000,
                ..SoloistEntity::default()
            },
            position: SoloistPosition {
                position_ms: 5_000,
                ..SoloistPosition::default()
            },
            is_active: true,
            ..SoloistSnapshot::default()
        });
        manager.apply_event_to_status(&snapshot, Some(std::process::id()));
        assert!(!manager.audio_probe_active.load(Ordering::Relaxed));
        assert!(manager.audio_probe.lock().track_uri.is_empty());

        manager.set_audio_probe_active(true);
        assert!(manager.audio_probe_active.load(Ordering::Relaxed));
        manager.apply_event_to_status(&snapshot, Some(std::process::id()));
        assert_eq!(manager.audio_probe.lock().track_uri, "spotify:track:gated");

        manager.set_audio_probe_active(false);
        assert!(!manager.audio_probe_active.load(Ordering::Relaxed));
        assert!(manager.audio_probe.lock().track_uri.is_empty());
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
        let _ = manager.audio_observation("spotify:track:t2", 200_000, false, 0);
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

    #[test]
    fn soloist_cache_and_metadata_verify_lossless_and_lossy() {
        let meta_lossless = renderer_engine::TrackStreamMetadata {
            uri: "spotify:track:lossless".into(),
            duration_ms: 210_000,
            has_any_lossless: true,
            formats: vec![
                renderer_engine::TrackFormatFile {
                    format_label: "FLAC · 24-bit lossless",
                    lossless: true,
                    is_24bit: true,
                    file_id_hex: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                    size_bytes: Some(54_634_518),
                },
                renderer_engine::TrackFormatFile {
                    format_label: "Ogg Vorbis · 320 kbps",
                    lossless: false,
                    is_24bit: false,
                    file_id_hex: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
                    size_bytes: Some(8_400_000),
                },
            ],
        };

        let now = SystemTime::now();
        let entries = vec![SoloistCacheEntry {
            stem: "c2358b63a3e9338991693780c9fc5a194ae4cd17".into(),
            len: 54_634_614, // +96-byte cache header
            modified: Some(now),
        }];
        let (obs, _, _, _) = match_cache_and_metadata(
            Some(&meta_lossless),
            Some(&entries),
            Some(now - Duration::from_secs(20)),
            None,
            0,
            210_000,
            0,
        );
        let obs = obs.expect("size match verifies lossless mid-track");
        assert_eq!(obs.verdict, "verified_lossless");
        assert_eq!(obs.quality_label.as_deref(), Some("FLAC · 24-bit lossless"));

        let direct = vec![SoloistCacheEntry {
            stem: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            len: 54_634_518,
            modified: None,
        }];
        let (obs, _, _, _) = match_cache_and_metadata(
            Some(&meta_lossless),
            Some(&direct),
            None,
            None,
            0,
            210_000,
            0,
        );
        assert_eq!(obs.unwrap().verdict, "verified_lossless");

        let meta_lossy_only = renderer_engine::TrackStreamMetadata {
            uri: "spotify:track:lossyonly".into(),
            duration_ms: 210_000,
            has_any_lossless: false,
            formats: vec![renderer_engine::TrackFormatFile {
                format_label: "Ogg Vorbis · 320 kbps",
                lossless: false,
                is_24bit: false,
                file_id_hex: "cccccccccccccccccccccccccccccccccccccccc".into(),
                size_bytes: None,
            }],
        };
        let (obs, _, _, _) = match_cache_and_metadata(
            Some(&meta_lossy_only),
            None,
            None,
            None,
            0,
            210_000,
            0,
        );
        assert_eq!(obs.unwrap().verdict, "verified_lossy");

        let (obs, _, _, _) = match_cache_and_metadata(
            Some(&meta_lossless),
            Some(&[]),
            Some(now),
            None,
            10_000_000, // exceeds 8.4 MB Ogg 320 file
            210_000,
            10_000_000,
        );
        assert_eq!(obs.unwrap().verdict, "estimated_lossless");
    }

    #[test]
    fn scans_soloist_cache_directory_entries() {
        let root = std::env::temp_dir().join(format!(
            "spotifine-soloist-cache-scan-{}",
            std::process::id()
        ));
        let cache_bucket = root.join("cache").join("c2");
        std::fs::create_dir_all(&cache_bucket).unwrap();
        let audio_file = cache_bucket.join("c2358b63a3e9338991693780c9fc5a194ae4cd17.file");
        let small_file = cache_bucket.join("0000.file");
        std::fs::write(&audio_file, vec![0u8; 70_000]).unwrap();
        std::fs::write(&small_file, vec![0u8; 1_024]).unwrap();

        let entries = scan_soloist_cache_files(&root);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].stem, "c2358b63a3e9338991693780c9fc5a194ae4cd17");
        assert_eq!(entries[0].len, 70_000);
        let _ = std::fs::remove_dir_all(&root);
    }
}
