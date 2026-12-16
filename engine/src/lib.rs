pub mod atomic;
mod audio;
mod auth;
pub mod browse;
mod cache_index;
pub mod collection;
pub mod connect;
mod customization;
pub mod edits;
mod engine;
pub mod follow;
mod history;
mod playlist_queue;
#[cfg(any(windows, target_os = "macos"))]
mod output_device;
mod resample;
mod spotify_listening;
mod spotify_reporting;
mod time_stretch;
pub mod types;
mod waveform;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use engine::{AuthSignal, Engine, PlayerSignal};
use librespot_audio::AudioFetchParams;
use librespot_core::cache::Cache;
use tokio::sync::{mpsc, oneshot};
use waveform::WaveformService;

pub use engine::{EngineCommand, EngineEvent, MAX_CROSSFADE_MS, QueueNavigation};
pub use librespot_core::Session;
use types::{
    ConnectDevice, HistoryPage, HistoryQuery, LoopRange, QueueMetadata, TimeRange,
    TrackEditDefinition, TrackEditStatus, TrackWaveform,
};

pub const DEFAULT_AUDIO_CACHE_LIMIT_BYTES: u64 = 1024 * 1024 * 1024;
const AUDIO_READ_AHEAD_DURING_PLAYBACK: Duration = Duration::from_secs(3);
const AUDIO_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(3);
const AUDIO_CACHE_VERSION: &str = "2";
const WAVEFORM_IPC_MAGIC: &[u8; 4] = b"SFWF";
static SELECTED_AUDIO_FORMAT: std::sync::OnceLock<parking_lot::RwLock<Option<(String, String, bool)>>> =
    std::sync::OnceLock::new();

fn selected_audio_format() -> &'static parking_lot::RwLock<Option<(String, String, bool)>> {
    SELECTED_AUDIO_FORMAT.get_or_init(|| parking_lot::RwLock::new(None))
}

pub(crate) fn set_selected_audio_format(
    uri: &str,
    format: librespot_metadata::audio::AudioFileFormat,
) {
    use librespot_metadata::audio::AudioFileFormat::*;
    let (name, lossless) = match format {
        OGG_VORBIS_96 => ("Ogg Vorbis · 96 kbps", false),
        OGG_VORBIS_160 => ("Ogg Vorbis · 160 kbps", false),
        OGG_VORBIS_320 => ("Ogg Vorbis · 320 kbps", false),
        MP3_96 => ("MP3 · 96 kbps", false),
        MP3_160 | MP3_160_ENC => ("MP3 · 160 kbps", false),
        MP3_256 => ("MP3 · 256 kbps", false),
        MP3_320 => ("MP3 · 320 kbps", false),
        AAC_24 => ("AAC · 24 kbps", false),
        AAC_48 => ("AAC · 48 kbps", false),
        AAC_160 => ("AAC · 160 kbps", false),
        AAC_320 => ("AAC · 320 kbps", false),
        XHE_AAC_12 => ("xHE-AAC · 12 kbps", false),
        XHE_AAC_16 => ("xHE-AAC · 16 kbps", false),
        XHE_AAC_24 => ("xHE-AAC · 24 kbps", false),
        FLAC_FLAC => ("FLAC · lossless", true),
        FLAC_FLAC_24BIT => ("FLAC · 24-bit lossless", true),
        MP4_128 => ("MP4 · 128 kbps", false),
        OTHER5 => ("Other audio format", false),
    };
    *selected_audio_format().write() = Some((uri.to_owned(), name.to_owned(), lossless));
}

pub fn current_audio_format(uri: &str) -> Option<(String, bool)> {
    selected_audio_format().read().as_ref()
        .filter(|(selected_uri, _, _)| selected_uri == uri)
        .map(|(_, format, lossless)| (format.clone(), *lossless))
}

pub fn received_audio_bytes() -> u64 {
    librespot_audio::audio_bytes_received()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackFormatFile {
    pub format_label: &'static str,
    pub lossless: bool,
    pub is_24bit: bool,
    pub file_id_hex: String,
    pub size_bytes: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackStreamMetadata {
    pub uri: String,
    pub duration_ms: u32,
    pub has_any_lossless: bool,
    pub formats: Vec<TrackFormatFile>,
}

fn describe_audio_file_format(format: librespot_metadata::audio::AudioFileFormat) -> (&'static str, bool, bool) {
    use librespot_metadata::audio::AudioFileFormat::*;
    match format {
        FLAC_FLAC_24BIT => ("FLAC · 24-bit lossless", true, true),
        FLAC_FLAC => ("FLAC · lossless", true, false),
        OGG_VORBIS_320 => ("Ogg Vorbis · 320 kbps", false, false),
        OGG_VORBIS_160 => ("Ogg Vorbis · 160 kbps", false, false),
        OGG_VORBIS_96 => ("Ogg Vorbis · 96 kbps", false, false),
        MP3_320 => ("MP3 · 320 kbps", false, false),
        MP3_256 => ("MP3 · 256 kbps", false, false),
        MP3_160 | MP3_160_ENC => ("MP3 · 160 kbps", false, false),
        MP3_96 => ("MP3 · 96 kbps", false, false),
        AAC_320 => ("AAC · 320 kbps", false, false),
        AAC_160 => ("AAC · 160 kbps", false, false),
        AAC_48 => ("AAC · 48 kbps", false, false),
        AAC_24 => ("AAC · 24 kbps", false, false),
        XHE_AAC_24 => ("xHE-AAC · 24 kbps", false, false),
        XHE_AAC_16 => ("xHE-AAC · 16 kbps", false, false),
        XHE_AAC_12 => ("xHE-AAC · 12 kbps", false, false),
        MP4_128 => ("MP4 · 128 kbps", false, false),
        OTHER5 => ("Other audio format", false, false),
    }
}

fn parse_content_range_total(header_value: &str) -> Option<u64> {
    let (_, total) = header_value.rsplit_once('/')?;
    total.trim().parse::<u64>().ok().filter(|&n| n > 0)
}

async fn resolve_cdn_file_size(
    session: &Session,
    file_id: librespot_core::FileId,
) -> Option<u64> {
    use futures_util::StreamExt;
    use http::header::{CONTENT_LENGTH, CONTENT_RANGE};
    use librespot_core::cdn_url::CdnUrl;

    let cdn_url = tokio::time::timeout(
        Duration::from_secs(3),
        CdnUrl::new(file_id).resolve_audio(session),
    )
    .await
    .ok()?
    .ok()?;
    let urls = cdn_url.try_get_urls().ok()?;
    for url in urls {
        let Ok(mut streamer) = session.spclient().stream_from_cdn(url, 0, 1) else {
            continue;
        };
        let Ok(Some(Ok(response))) =
            tokio::time::timeout(Duration::from_secs(3), streamer.next()).await
        else {
            continue;
        };
        if let Some(total) = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range_total)
        {
            return Some(total);
        }
        if response.status() == http::StatusCode::OK {
            if let Some(total) = response
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .filter(|&n| n > 0)
            {
                return Some(total);
            }
        }
    }
    None
}

/// Queries Spotify's internal audio item metadata (and CDN byte lengths when FLAC
/// is offered) for Settings diagnostics.
pub async fn probe_track_stream_metadata(
    session: &Session,
    uri: &str,
) -> Result<TrackStreamMetadata, String> {
    use futures_util::future::join_all;
    use librespot_core::SpotifyUri;
    use librespot_metadata::audio::{AudioFileFormat, AudioItem};

    let track_uri = SpotifyUri::from_uri(uri)
        .map_err(|error| format!("invalid Spotify URI: {error}"))?;
    let mut item = tokio::time::timeout(
        Duration::from_secs(3),
        AudioItem::get_file(session, track_uri),
    )
    .await
    .map_err(|_| "timed out loading Spotify track metadata".to_owned())?
    .map_err(|error| format!("could not load Spotify track metadata: {error}"))?;

    if item.files.is_empty() {
        if let Some(alternatives) = item.alternatives.take() {
            for alt in alternatives.0 {
                if let Ok(Ok(candidate)) = tokio::time::timeout(
                    Duration::from_secs(3),
                    AudioItem::get_file(session, alt),
                )
                .await
                {
                    if candidate.availability.is_ok() && !candidate.files.is_empty() {
                        item = candidate;
                        break;
                    }
                }
            }
        }
    }

    let candidate_order = [
        AudioFileFormat::FLAC_FLAC_24BIT,
        AudioFileFormat::FLAC_FLAC,
        AudioFileFormat::OGG_VORBIS_320,
        AudioFileFormat::OGG_VORBIS_160,
        AudioFileFormat::OGG_VORBIS_96,
        AudioFileFormat::MP3_320,
        AudioFileFormat::MP3_256,
        AudioFileFormat::MP3_160,
        AudioFileFormat::MP3_160_ENC,
        AudioFileFormat::MP3_96,
        AudioFileFormat::AAC_320,
        AudioFileFormat::AAC_160,
        AudioFileFormat::AAC_48,
        AudioFileFormat::AAC_24,
        AudioFileFormat::XHE_AAC_24,
        AudioFileFormat::XHE_AAC_16,
        AudioFileFormat::XHE_AAC_12,
        AudioFileFormat::MP4_128,
        AudioFileFormat::OTHER5,
    ];

    let mut present = Vec::new();
    for format in candidate_order {
        if let Some(&file_id) = item.files.get(&format) {
            present.push((format, file_id));
        }
    }

    let has_any_lossless = present.iter().any(|(format, _)| {
        matches!(
            format,
            AudioFileFormat::FLAC_FLAC | AudioFileFormat::FLAC_FLAC_24BIT
        )
    });

    let size_targets: Vec<Option<librespot_core::FileId>> = present
        .iter()
        .map(|&(format, file_id)| {
            (has_any_lossless
                && matches!(
                    format,
                    AudioFileFormat::FLAC_FLAC_24BIT
                        | AudioFileFormat::FLAC_FLAC
                        | AudioFileFormat::OGG_VORBIS_320
                        | AudioFileFormat::OGG_VORBIS_160
                ))
            .then_some(file_id)
        })
        .collect();

    let sizes = join_all(size_targets.into_iter().map(|opt| async move {
        match opt {
            Some(file_id) => resolve_cdn_file_size(session, file_id).await,
            None => None,
        }
    }))
    .await;

    let mut formats = Vec::with_capacity(present.len());
    for ((format, file_id), size_bytes) in present.into_iter().zip(sizes) {
        let Ok(file_id_hex) = file_id.to_base16() else {
            continue;
        };
        let (format_label, lossless, is_24bit) = describe_audio_file_format(format);
        formats.push(TrackFormatFile {
            format_label,
            lossless,
            is_24bit,
            file_id_hex,
            size_bytes,
        });
    }

    Ok(TrackStreamMetadata {
        uri: uri.to_owned(),
        duration_ms: u32::try_from(item.duration_ms).unwrap_or(0),
        has_any_lossless,
        formats,
    })
}

fn push_pb_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn encode_pb_field_entry(field_id: u64, value_tag: u8, value_payload: u64, changed_at_ms: u64) -> Vec<u8> {
    let mut field_value = Vec::with_capacity(8);
    field_value.push(value_tag);
    push_pb_varint(&mut field_value, value_payload);

    let mut field = Vec::with_capacity(24);
    field.push(0x08); // Field.id (tag 1, varint)
    push_pb_varint(&mut field, field_id);
    field.push(0x12); // Field.value (tag 2, length-delimited)
    push_pb_varint(&mut field, field_value.len() as u64);
    field.extend_from_slice(&field_value);
    if changed_at_ms > 0 {
        field.push(0x18); // Field.changed_at_ms (tag 3, varint)
        push_pb_varint(&mut field, changed_at_ms);
    }
    field
}

/// Encodes `spotify.playbacksettings.WriteUserSettingValueRequest` updating
/// `CROSSFADE` (10) and `CROSSFADE_DURATION_MS` (11).
fn encode_write_user_crossfade_request(enabled: bool, duration_ms: u32, changed_at_ms: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(48);
    let entries = [
        encode_pb_field_entry(10, 0x10, u64::from(enabled), changed_at_ms), // FieldValue.bool_value = 2
        encode_pb_field_entry(11, 0x18, u64::from(duration_ms), changed_at_ms), // FieldValue.int_value = 3
    ];
    for entry in entries {
        out.push(0x0a); // WriteUserSettingValueRequest.user_settings (tag 1, length-delimited)
        push_pb_varint(&mut out, entry.len() as u64);
        out.extend_from_slice(&entry);
    }
    out
}

/// Updates the Spotify account-wide crossfade preference via `PlaybackSettingsService`.
pub async fn write_account_crossfade(
    session: &Session,
    enabled: bool,
    duration_ms: u32,
) -> Result<(), String> {
    use http::header::{ACCEPT, CONTENT_TYPE};
    use http::{HeaderMap, HeaderValue, Method};

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let body = encode_write_user_crossfade_request(enabled, duration_ms, now_ms);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/x-protobuf"));
    headers.insert(ACCEPT, HeaderValue::from_static("application/x-protobuf"));

    tokio::time::timeout(
        Duration::from_secs(6),
        session.spclient().request(
            &Method::POST,
            "/playback-settings/spotify.playbacksettings.PlaybackSettingsService/WriteUserSettingValue",
            Some(headers),
            Some(&body),
        ),
    )
    .await
    .map_err(|_| "Timed out updating Spotify account crossfade.".to_owned())?
    .map_err(|error| format!("Could not update Spotify account crossfade: {error}"))?;
    Ok(())
}

/// Active default OS audio output mix format (sampled on demand in Settings).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct OutputDeviceFormat {
    pub device_name: String,
    pub sample_rate_hz: u32,
    pub bit_depth: u16,
    pub sample_format: String,
    pub channels: u16,
    pub supports_lossless: bool,
}

/// Queries the default audio output device's native/shared mix format.
pub fn default_output_audio_format() -> Option<OutputDeviceFormat> {
    use cpal::traits::{DeviceTrait, HostTrait};
    let host = cpal::default_host();
    let device = host.default_output_device()?;
    let device_name = device.name().ok().filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| "Default output".to_owned());
    let config = device.default_output_config().ok()?;
    let (bit_depth, sample_format) = match config.sample_format() {
        cpal::SampleFormat::F64 => (64, "64-bit float".to_owned()),
        cpal::SampleFormat::F32 => (32, "32-bit float".to_owned()),
        cpal::SampleFormat::I32 | cpal::SampleFormat::U32 => (32, "32-bit PCM".to_owned()),
        cpal::SampleFormat::I24 => (24, "24-bit PCM".to_owned()),
        cpal::SampleFormat::I16 | cpal::SampleFormat::U16 => (16, "16-bit PCM".to_owned()),
        cpal::SampleFormat::I8 | cpal::SampleFormat::U8 => (8, "8-bit PCM".to_owned()),
        other => (0, format!("{other:?}")),
    };
    let sample_rate_hz = config.sample_rate().0;
    let channels = config.channels();
    let supports_lossless = sample_rate_hz >= 44_100 && bit_depth >= 16 && channels >= 2;
    Some(OutputDeviceFormat {
        device_name,
        sample_rate_hz,
        bit_depth,
        sample_format,
        channels,
        supports_lossless,
    })
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub state_directory: PathBuf,
    pub audio_cache_limit_bytes: Option<u64>,
    pub normalisation: bool,
    pub crossfade_ms: u32,
    pub spotify_listening_enabled: bool,
    pub presentation: bool,
}

/// Result of executing a playback/session command on the engine actor.
/// Track commands report the accepted queue/playhead; the decoder may still be paced.
#[derive(Debug, Clone, Copy)]
pub struct CommandOutcome {
    pub changed: bool,
    pub rows_revision: u64,
    pub auth_generation: u64,
}

enum ActorRequest {
    Command {
        command: EngineCommand,
        reply: oneshot::Sender<Result<CommandOutcome, String>>,
    },
    Session {
        reply: oneshot::Sender<Result<Session, String>>,
    },
    SessionAndExclusions {
        playlist_id: String,
        reply: oneshot::Sender<Result<(Session, Vec<String>), String>>,
    },
    TrackEditStatus {
        track_id: String,
        playlist_id: Option<String>,
        reply: oneshot::Sender<TrackEditStatus>,
    },
    SaveTrackEdit {
        track_id: String,
        duration_ms: u32,
        cuts: Vec<TimeRange>,
        loop_range: Option<LoopRange>,
        reply: oneshot::Sender<Result<TrackEditDefinition, String>>,
    },
    DeleteTrackEdit {
        track_id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    SetPlaylistTrackEditEnabled {
        playlist_id: String,
        track_id: String,
        enabled: bool,
        reply: oneshot::Sender<Result<(), String>>,
    },
    SetPlaylistTrackExcluded {
        playlist_id: String,
        track_id: String,
        excluded: bool,
        reply: oneshot::Sender<Result<(), String>>,
    },
    QueueMetadata {
        context: Option<String>,
        reply: oneshot::Sender<Result<QueueMetadata, String>>,
    },
    PlaylistQueueStatus {
        playlist_id: String,
        reply: oneshot::Sender<&'static str>,
    },
    CheckpointPlaylistQueue {
        reply: oneshot::Sender<Result<(), String>>,
    },
    GetHistory {
        query: HistoryQuery,
        reply: oneshot::Sender<Result<HistoryPage, String>>,
    },
    ClearHistory {
        reply: oneshot::Sender<Result<bool, String>>,
    },
    GetTrackWaveform {
        track_id: String,
        reply: oneshot::Sender<Result<Vec<u8>, String>>,
    },
    CancelTrackWaveform {
        track_id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    DiscoverConnectDevices {
        reply: oneshot::Sender<Result<Vec<ConnectDevice>, String>>,
    },
    ActivateConnectDevice {
        device_id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// Cheaply cloneable handle to the in-process playback engine actor.
#[derive(Clone)]
pub struct EngineHandle {
    requests: mpsc::UnboundedSender<ActorRequest>,
}

impl EngineHandle {
    async fn call<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<T>) -> ActorRequest,
    ) -> Result<T, String> {
        let (tx, rx) = oneshot::channel();
        self.requests
            .send(build(tx))
            .map_err(|_| "playback engine is stopped".to_owned())?;
        rx.await
            .map_err(|_| "playback engine stopped before replying".to_owned())
    }

    pub async fn command(&self, command: EngineCommand) -> Result<CommandOutcome, String> {
        self.call(|reply| ActorRequest::Command { command, reply })
            .await?
    }

    pub async fn session(&self) -> Result<Session, String> {
        self.call(|reply| ActorRequest::Session { reply }).await?
    }

    pub async fn session_and_exclusions(
        &self,
        playlist_id: String,
    ) -> Result<(Session, Vec<String>), String> {
        self.call(|reply| ActorRequest::SessionAndExclusions { playlist_id, reply })
            .await?
    }

    pub async fn track_edit_status(
        &self,
        track_id: String,
        playlist_id: Option<String>,
    ) -> Result<TrackEditStatus, String> {
        self.call(|reply| ActorRequest::TrackEditStatus {
            track_id,
            playlist_id,
            reply,
        })
        .await
    }

    pub async fn save_track_edit(
        &self,
        track_id: String,
        duration_ms: u32,
        cuts: Vec<TimeRange>,
        loop_range: Option<LoopRange>,
    ) -> Result<TrackEditDefinition, String> {
        self.call(|reply| ActorRequest::SaveTrackEdit {
            track_id,
            duration_ms,
            cuts,
            loop_range,
            reply,
        })
        .await?
    }

    pub async fn delete_track_edit(&self, track_id: String) -> Result<(), String> {
        self.call(|reply| ActorRequest::DeleteTrackEdit { track_id, reply })
            .await?
    }

    pub async fn set_playlist_track_edit_enabled(
        &self,
        playlist_id: String,
        track_id: String,
        enabled: bool,
    ) -> Result<(), String> {
        self.call(|reply| ActorRequest::SetPlaylistTrackEditEnabled {
            playlist_id,
            track_id,
            enabled,
            reply,
        })
        .await?
    }

    pub async fn set_playlist_track_excluded(
        &self,
        playlist_id: String,
        track_id: String,
        excluded: bool,
    ) -> Result<(), String> {
        self.call(|reply| ActorRequest::SetPlaylistTrackExcluded {
            playlist_id,
            track_id,
            excluded,
            reply,
        })
        .await?
    }

    pub async fn queue_metadata(&self, context: Option<String>) -> Result<QueueMetadata, String> {
        self.call(|reply| ActorRequest::QueueMetadata { context, reply })
            .await?
    }

    /// Reports an active run, a saved run, a current one-song detour, or no run.
    pub async fn playlist_queue_status(&self, playlist_id: String) -> Result<&'static str, String> {
        self.call(|reply| ActorRequest::PlaylistQueueStatus { playlist_id, reply }).await
    }

    /// Persists an exact bookmark without interrupting the current local run.
    pub async fn checkpoint_playlist_queue(&self) -> Result<(), String> {
        self.call(|reply| ActorRequest::CheckpointPlaylistQueue { reply }).await?
    }

    pub async fn get_history(&self, query: HistoryQuery) -> Result<HistoryPage, String> {
        self.call(|reply| ActorRequest::GetHistory { query, reply })
            .await?
    }

    pub async fn clear_history(&self) -> Result<bool, String> {
        self.call(|reply| ActorRequest::ClearHistory { reply })
            .await?
    }

    pub async fn get_track_waveform_sfwf(&self, track_id: String) -> Result<Vec<u8>, String> {
        self.call(|reply| ActorRequest::GetTrackWaveform { track_id, reply })
            .await?
    }

    pub async fn cancel_track_waveform(&self, track_id: String) -> Result<(), String> {
        self.call(|reply| ActorRequest::CancelTrackWaveform { track_id, reply })
            .await?
    }

    pub async fn discover_connect_devices(&self) -> Result<Vec<ConnectDevice>, String> {
        self.call(|reply| ActorRequest::DiscoverConnectDevices { reply })
            .await?
    }

    pub async fn activate_connect_device(&self, device_id: String) -> Result<(), String> {
        self.call(|reply| ActorRequest::ActivateConnectDevice { device_id, reply })
            .await?
    }

    pub async fn shutdown(&self) {
        let _ = self.call(|reply| ActorRequest::Shutdown { reply }).await;
    }
}

/// Starts the in-process playback engine actor on the given Tokio runtime.
/// Audio output (`cpal`), librespot's player thread, waveform decoding, and OS
/// default-output notifications each run on their own background threads off the UI thread.
pub fn start(
    runtime: &tokio::runtime::Handle,
    config: EngineConfig,
) -> Result<(EngineHandle, mpsc::UnboundedReceiver<EngineEvent>), String> {
    let (cache, temporary_directory, credentials_file) = create_state(&config.state_directory)?;
    let (waveform_service, waveform_receiver) =
        WaveformService::new(cache.clone(), &config.state_directory)?;

    let (requests_tx, requests_rx) = mpsc::unbounded_channel();
    let (events_tx, events_rx) = mpsc::unbounded_channel();

    runtime.spawn(run_actor(
        requests_rx,
        events_tx,
        cache,
        temporary_directory,
        credentials_file,
        config,
        waveform_service,
        waveform_receiver,
    ));

    Ok((EngineHandle { requests: requests_tx }, events_rx))
}

fn audio_fetch_params() -> AudioFetchParams {
    AudioFetchParams {
        read_ahead_during_playback: AUDIO_READ_AHEAD_DURING_PLAYBACK,
        download_timeout: AUDIO_DOWNLOAD_TIMEOUT,
        ..AudioFetchParams::default()
    }
}

fn drain_audio_cache_events(
    engine: &mut Engine,
    receiver: &mut mpsc::UnboundedReceiver<librespot_audio::AudioCacheEvent>,
) -> bool {
    let mut changed = false;
    while let Ok(event) = receiver.try_recv() {
        changed |= engine.on_audio_cache_event(event);
    }
    cache_index::save_if_dirty();
    changed
}

async fn finish_cache_install(task: &mut Option<tokio::task::JoinHandle<()>>) {
    if let Some(handle) = task.take() {
        if let Err(error) = handle.await {
            log::warn!("audio cache initialization worker failed: {error}");
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_actor(
    mut requests: mpsc::UnboundedReceiver<ActorRequest>,
    events: mpsc::UnboundedSender<EngineEvent>,
    cache: Cache,
    temporary_directory: PathBuf,
    credentials_file: PathBuf,
    config: EngineConfig,
    mut waveform_service: WaveformService,
    mut waveform_receiver: mpsc::UnboundedReceiver<waveform::WorkerOutcome>,
) {
    let (auth_sender, mut auth_receiver) = mpsc::unbounded_channel::<AuthSignal>();
    let (player_sender, mut player_receiver) = mpsc::unbounded_channel::<PlayerSignal>();
    let (audio_sender, mut audio_receiver) = mpsc::unbounded_channel();
    let (output_sender, mut output_receiver) = mpsc::unbounded_channel();
    let (cache_sender, mut cache_receiver) = mpsc::unbounded_channel();
    let (audio_cache_sender, mut audio_cache_receiver) = mpsc::unbounded_channel();

    let _ = AudioFetchParams::set(audio_fetch_params());
    audio::install_signal_sender(audio_sender);
    librespot_audio::install_cache_event_sender(audio_cache_sender);
    let connect_service = connect::ConnectService::default();

    let state_directory = config.state_directory.clone();
    let cache_for_install = cache.clone();
    let cache_limit = config.audio_cache_limit_bytes;
    let cache_index_path = state_directory.join("audio-index.json");
    let mut engine = Engine::new(
        events,
        cache,
        temporary_directory,
        credentials_file,
        config.state_directory,
        config.normalisation,
        audio::default_sink_opener(),
        audio::default_device_presence(),
        config.presentation,
    );
    engine.set_spotify_listening_enabled(config.spotify_listening_enabled && !config.presentation);
    engine.set_crossfade_ms(config.crossfade_ms);
    engine.set_cache_sender(cache_sender);

    #[cfg(any(windows, target_os = "macos"))]
    let _output_watcher = match output_device::watch(output_sender) {
        Ok(watcher) => Some(watcher),
        Err(error) => {
            log::warn!("could not watch default audio output changes: {error}");
            None
        }
    };
    #[cfg(any(windows, target_os = "macos"))]
    engine.set_device_notifications(_output_watcher.is_some());
    #[cfg(not(any(windows, target_os = "macos")))]
    drop(output_sender);

    // Start Spotify authentication immediately, then walk the audio and
    // waveform caches concurrently on blocking workers so cold-start login is
    // never stalled behind directory crawls.
    engine.start_authentication(auth_sender.clone());
    let mut cache_install_task = Some(tokio::task::spawn_blocking(move || {
        let cached_files = librespot_audio::install_audio_cache(&cache_for_install, cache_limit);
        cache_index::install(cache_index_path, cached_files);
    }));
    waveform_service.warm_disk_cache();

    if engine.emit_state().is_err() {
        finish_cache_install(&mut cache_install_task).await;
        engine.shutdown();
        return;
    }

    let mut next_waveform_id = 1u64;
    let mut pending_waveforms: HashMap<String, oneshot::Sender<Result<Vec<u8>, String>>> =
        HashMap::new();

    loop {
        let deadline = engine.next_work_deadline();
        tokio::select! {
            request = requests.recv() => {
                let Some(request) = request else {
                    for id in waveform_service.shutdown() {
                        if let Some(tx) = pending_waveforms.remove(&id) {
                            let _ = tx.send(Err("waveform service is shutting down".to_owned()));
                        }
                    }
                    finish_cache_install(&mut cache_install_task).await;
                    engine.drain_spotify_listening(&mut player_receiver).await;
                    engine.shutdown();
                    break;
                };
                if !matches!(request, ActorRequest::Shutdown { .. })
                    && engine.tick_session_health(&auth_sender)
                    && engine.emit_state().is_err()
                {
                    finish_cache_install(&mut cache_install_task).await;
                    engine.shutdown();
                    break;
                }
                match request {
                    ActorRequest::Shutdown { reply } => {
                        for id in waveform_service.shutdown() {
                            if let Some(tx) = pending_waveforms.remove(&id) {
                                let _ = tx.send(Err("waveform service is shutting down".to_owned()));
                            }
                        }
                        finish_cache_install(&mut cache_install_task).await;
                        engine.drain_spotify_listening(&mut player_receiver).await;
                        engine.shutdown();
                        let _ = engine.flush_playlist_checkpoints().await;
                        let _ = reply.send(());
                        break;
                    }
                    ActorRequest::Session { reply } => {
                        let _ = reply.send(engine.browse_session_clone());
                    }
                    ActorRequest::SessionAndExclusions { playlist_id, reply } => {
                        let result = engine.browse_session_clone().and_then(|session| {
                            let excluded = engine.playlist_excluded_track_ids(&playlist_id)?;
                            Ok((session, excluded))
                        });
                        let _ = reply.send(result);
                    }
                    ActorRequest::TrackEditStatus { track_id, playlist_id, reply } => {
                        let _ = reply.send(engine.track_edit_status(&track_id, playlist_id.as_deref()));
                    }
                    ActorRequest::SaveTrackEdit { track_id, duration_ms, cuts, loop_range, reply } => {
                        let _ = reply.send(engine.save_track_edit(track_id, duration_ms, cuts, loop_range));
                    }
                    ActorRequest::DeleteTrackEdit { track_id, reply } => {
                        let _ = reply.send(engine.delete_track_edit(&track_id));
                    }
                    ActorRequest::SetPlaylistTrackEditEnabled { playlist_id, track_id, enabled, reply } => {
                        let _ = reply.send(engine.set_playlist_track_edit_enabled(&playlist_id, &track_id, enabled));
                    }
                    ActorRequest::SetPlaylistTrackExcluded { playlist_id, track_id, excluded, reply } => {
                        let _ = reply.send(engine.set_playlist_track_excluded(&playlist_id, &track_id, excluded));
                    }
                    ActorRequest::QueueMetadata { context, reply } => {
                        let _ = reply.send(engine.queue_metadata(context.as_deref()));
                    }
                    ActorRequest::PlaylistQueueStatus { playlist_id, reply } => {
                        let _ = reply.send(engine.playlist_queue_status(&playlist_id));
                    }
                    ActorRequest::CheckpointPlaylistQueue { reply } => {
                        let _ = reply.send(engine.checkpoint_playlist_queue().await);
                    }
                    ActorRequest::GetHistory { query, reply } => {
                        let reader = engine.history_reader();
                        tokio::task::spawn_blocking(move || {
                            let _ = reply.send(reader.page(&query));
                        });
                    }
                    ActorRequest::ClearHistory { reply } => {
                        let _ = reply.send(engine.clear_history());
                    }
                    ActorRequest::GetTrackWaveform { track_id, reply } => {
                        match engine.browse_session_clone() {
                            Ok(session) => {
                                let id = next_waveform_id.to_string();
                                next_waveform_id = next_waveform_id.wrapping_add(1);
                                pending_waveforms.insert(id.clone(), reply);
                                waveform_service.request(id, track_id, session);
                            }
                            Err(error) => {
                                let _ = reply.send(Err(error));
                            }
                        }
                    }
                    ActorRequest::CancelTrackWaveform { track_id, reply } => {
                        for id in waveform_service.cancel(&track_id) {
                            if let Some(tx) = pending_waveforms.remove(&id) {
                                let _ = tx.send(Err("waveform request was cancelled".to_owned()));
                            }
                        }
                        let _ = reply.send(Ok(()));
                    }
                    ActorRequest::DiscoverConnectDevices { reply } => {
                        match engine.browse_session_clone() {
                            Ok(session) => {
                                let service = connect_service.clone();
                                tokio::spawn(async move {
                                    let _ = reply.send(service.discover(&session).await);
                                });
                            }
                            Err(error) => {
                                let _ = reply.send(Err(error));
                            }
                        }
                    }
                    ActorRequest::ActivateConnectDevice { device_id, reply } => {
                        match engine.browse_session_clone() {
                            Ok(session) => {
                                let service = connect_service.clone();
                                tokio::spawn(async move {
                                    let _ = reply.send(service.activate(&session, &device_id).await);
                                });
                            }
                            Err(error) => {
                                let _ = reply.send(Err(error));
                            }
                        }
                    }
                    ActorRequest::Command { command, reply } => {
                        if matches!(command, EngineCommand::ClearAudioCache) {
                            finish_cache_install(&mut cache_install_task).await;
                        }
                        let result = engine.process_command(command, &auth_sender).await;
                        let changed = matches!(result, Ok(true));
                        let outcome = result.map(|changed| CommandOutcome {
                            changed,
                            rows_revision: engine.rows_revision(),
                            auth_generation: engine.auth_generation(),
                        });
                        if changed && engine.emit_state().is_err() {
                            let _ = reply.send(outcome);
                            finish_cache_install(&mut cache_install_task).await;
                            engine.shutdown();
                            break;
                        }
                        let _ = reply.send(outcome);
                    }
                }
            }
            Some(signal) = auth_receiver.recv() => {
                // Ensure the audio cache index and size limiter finish initializing
                // before the authenticated session or player is exposed.
                finish_cache_install(&mut cache_install_task).await;
                if engine.on_auth_signal(signal, player_sender.clone()) {
                    engine.load_playlist_checkpoints().await;
                    if engine.emit_state().is_err() {
                        engine.shutdown();
                        break;
                    }
                }
            }
            Some(signal) = player_receiver.recv() => {
                let mut changed = drain_audio_cache_events(&mut engine, &mut audio_cache_receiver);
                changed |= engine.on_player_signal(signal);
                if changed && engine.emit_state().is_err() {
                    engine.shutdown();
                    break;
                }
            }
            Some(signal) = audio_receiver.recv() => {
                let mut changed = drain_audio_cache_events(&mut engine, &mut audio_cache_receiver);
                changed |= engine.on_audio_signal(signal);
                if changed && engine.emit_state().is_err() {
                    engine.shutdown();
                    break;
                }
            }
            Some(signal) = cache_receiver.recv() => {
                if engine.on_cache_signal(signal) && engine.emit_state().is_err() {
                    engine.shutdown();
                    break;
                }
            }
            Some(event) = audio_cache_receiver.recv() => {
                let mut changed = engine.on_audio_cache_event(event);
                changed |= drain_audio_cache_events(&mut engine, &mut audio_cache_receiver);
                if changed && engine.emit_state().is_err() {
                    engine.shutdown();
                    break;
                }
            }
            Some(outcome) = waveform_receiver.recv() => {
                if let Some((request_ids, result)) = waveform_service.complete(outcome) {
                    let waiters: Vec<_> = request_ids
                        .into_iter()
                        .filter_map(|id| pending_waveforms.remove(&id))
                        .collect();
                    if !waiters.is_empty() {
                        let state_dir = state_directory.clone();
                        tokio::task::spawn_blocking(move || {
                            let encoded = result.and_then(|wf| encode_waveform_sfwf(&state_dir, &wf));
                            for tx in waiters {
                                let _ = tx.send(encoded.clone());
                            }
                        });
                    }
                }
            }
            Some(()) = output_receiver.recv() => {
                while output_receiver.try_recv().is_ok() {}
                if engine.on_default_output_changed() {
                    if engine.emit_state().is_err() {
                        engine.shutdown();
                        break;
                    }
                    engine.tick_audio_device(&auth_sender);
                }
            }
            _ = wait_for_work(deadline) => {
                let active_tick = engine.take_active_tick();
                engine.tick_volume_persist();
                engine.tick_output_drain();
                let mut changed = false;
                changed |= engine.tick_session_health(&auth_sender);
                changed |= engine.tick_audio_device(&auth_sender);
                changed |= engine.tick_playback_health();
                if changed && engine.emit_state().is_err() {
                    engine.shutdown();
                    break;
                }
                if active_tick && engine.tick_position() && engine.emit_position().is_err() {
                    engine.shutdown();
                    break;
                }
            }
        }
    }
    let _ = engine.flush_playlist_checkpoints().await;
}

async fn wait_for_work(deadline: Option<std::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending::<()>().await,
    }
}

/// Reads the validated waveform artifact directly off disk and frames it as
/// the binary `SFWF` response consumed by the WebView — no base64 round-trip.
pub fn encode_waveform_sfwf(
    state_directory: &Path,
    waveform: &TrackWaveform,
) -> Result<Vec<u8>, String> {
    let file_id = waveform
        .file_id
        .as_deref()
        .ok_or_else(|| "waveform artifact key is missing".to_owned())?;
    if file_id.is_empty()
        || file_id.len() > 64
        || !file_id.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("waveform artifact key is invalid".to_owned());
    }
    let expected_len = usize::try_from(waveform.bin_count)
        .ok()
        .and_then(|bins| bins.checked_mul(4))
        .ok_or_else(|| "waveform bin count overflowed".to_owned())?;
    let track_id_bytes = waveform.track_id.as_bytes();
    let track_id_len = u16::try_from(track_id_bytes.len())
        .map_err(|_| "waveform track id is too long".to_owned())?;
    let peaks_offset = (16 + track_id_bytes.len() + 3) & !3;
    let path = state_directory
        .join("waveforms")
        .join("v1")
        .join(format!("{file_id}.wfm"));
    let mut frame = waveform::read_artifact_with_prefix(
        &path,
        waveform.duration_ms,
        peaks_offset,
        Some(expected_len),
    )?
    .ok_or_else(|| "waveform cache artifact is missing".to_owned())?;
    frame[0..4].copy_from_slice(WAVEFORM_IPC_MAGIC);
    frame[4..8].copy_from_slice(&waveform.duration_ms.to_le_bytes());
    frame[8..12].copy_from_slice(&waveform.bin_count.to_le_bytes());
    frame[12..14].copy_from_slice(&waveform.interval_ms.to_le_bytes());
    frame[14..16].copy_from_slice(&track_id_len.to_le_bytes());
    frame[16..16 + track_id_bytes.len()].copy_from_slice(track_id_bytes);
    Ok(frame)
}

pub fn encode_waveform_frame(waveform: &TrackWaveform, peaks: &[u8]) -> Result<Vec<u8>, String> {
    let expected_len = usize::try_from(waveform.bin_count)
        .ok()
        .and_then(|bins| bins.checked_mul(4))
        .ok_or_else(|| "waveform bin count overflowed".to_owned())?;
    if peaks.len() != expected_len {
        return Err("waveform peak buffer length mismatch".to_owned());
    }
    let track_id_bytes = waveform.track_id.as_bytes();
    let track_id_len = u16::try_from(track_id_bytes.len())
        .map_err(|_| "waveform track id is too long".to_owned())?;
    let header_unaligned = 16 + track_id_bytes.len();
    let peaks_offset = (header_unaligned + 3) & !3;
    let mut frame = Vec::with_capacity(peaks_offset + peaks.len());
    frame.extend_from_slice(WAVEFORM_IPC_MAGIC);
    frame.extend_from_slice(&waveform.duration_ms.to_le_bytes());
    frame.extend_from_slice(&waveform.bin_count.to_le_bytes());
    frame.extend_from_slice(&waveform.interval_ms.to_le_bytes());
    frame.extend_from_slice(&track_id_len.to_le_bytes());
    frame.extend_from_slice(track_id_bytes);
    frame.resize(peaks_offset, 0);
    frame.extend_from_slice(peaks);
    Ok(frame)
}

fn version_audio_cache(state_directory: &Path) -> Result<(), String> {
    let audio = state_directory.join("audio");
    std::fs::create_dir_all(&audio)
        .map_err(|error| format!("could not create audio cache directory: {error}"))?;
    let marker = audio.join("cache-version");
    let expected = format!("{AUDIO_CACHE_VERSION}\n");
    if std::fs::read_to_string(&marker).ok().as_deref() != Some(expected.as_str()) {
        for entry in std::fs::read_dir(&audio)
            .map_err(|error| format!("could not read audio cache directory: {error}"))?
            .flatten()
        {
            let path = entry.path();
            if path == marker {
                continue;
            }
            let is_directory = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            let result = if is_directory {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            if let Err(error) = result {
                log::warn!("could not clear stale audio cache entry {}: {error}", path.display());
            }
        }
        std::fs::write(&marker, expected)
            .map_err(|error| format!("could not write the audio cache version marker: {error}"))?;
    }
    Ok(())
}

fn create_state(state_directory: &Path) -> Result<(Cache, PathBuf, PathBuf), String> {
    std::fs::create_dir_all(state_directory)
        .map_err(|error| format!("could not create state directory: {error}"))?;
    let credentials = state_directory.join("credentials");
    let volume = state_directory.join("volume");
    let audio = state_directory.join("audio");
    let temporary = state_directory.join("tmp");
    std::fs::create_dir_all(&temporary)
        .map_err(|error| format!("could not create temporary directory: {error}"))?;
    sweep_temporary_directory(&temporary);
    version_audio_cache(state_directory)?;
    let cache = Cache::new(Some(credentials), Some(volume), Some(audio), None)
        .map_err(|error| format!("could not initialize the app-owned cache: {error}"))?;
    let credentials_file = state_directory.join("credentials").join("credentials.json");
    Ok((cache, temporary, credentials_file))
}

fn sweep_temporary_directory(temporary: &Path) {
    let Ok(entries) = std::fs::read_dir(temporary) else {
        return;
    };
    let mut removed = 0u64;
    let mut bytes = 0u64;
    for entry in entries.flatten() {
        let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
        if std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
            bytes += size;
        }
    }
    if removed > 0 {
        log::info!(
            "cleared {removed} abandoned download(s) from the scratch directory ({:.1} MB)",
            bytes as f64 / (1024.0 * 1024.0)
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    /// Process-global lock for tests that touch the std::panic hook.
    pub(crate) static TEST_PANIC_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct ScratchDir {
        directory: PathBuf,
    }

    impl ScratchDir {
        fn new() -> Self {
            let directory = std::env::temp_dir().join(format!(
                "sr_engine_cache_test_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_nanos())
                    .unwrap_or(0)
            ));
            Self { directory }
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }

    #[test]
    fn audio_cache_version_bump_clears_stale_entries_once() {
        let scratch = ScratchDir::new();
        let audio = scratch.directory.join("audio");
        fs::create_dir_all(audio.join("ab")).expect("fixture subdir");
        fs::write(audio.join("ab").join("deadbeef"), b"truncated").expect("fixture file");
        fs::write(audio.join("0123456789abcdef"), b"junk").expect("fixture file");

        version_audio_cache(&scratch.directory).expect("version bump succeeds");
        assert!(!audio.join("0123456789abcdef").exists());
        assert!(!audio.join("ab").exists());
        assert_eq!(
            fs::read_to_string(audio.join("cache-version")).expect("marker written"),
            format!("{AUDIO_CACHE_VERSION}\n")
        );

        fs::write(audio.join("fresh-entry"), b"data").expect("fresh entry");
        version_audio_cache(&scratch.directory).expect("steady-state start");
        assert!(audio.join("fresh-entry").exists());

        fs::write(audio.join("cache-version"), "1\n").expect("stale marker");
        version_audio_cache(&scratch.directory).expect("second bump");
        assert!(!audio.join("fresh-entry").exists());
    }

    #[test]
    fn waveform_sfwf_frame_aligns_peaks_and_validates_length() {
        let wf = TrackWaveform {
            track_id: "abc".to_owned(),
            duration_ms: 120_000,
            interval_ms: 50,
            bin_count: 2,
            file_id: None,
        };
        let peaks = vec![1, 2, 3, 4, 5, 6, 7, 8];
        let frame = encode_waveform_frame(&wf, &peaks).expect("valid frame");
        assert_eq!(&frame[0..4], b"SFWF");
        assert_eq!(u32::from_le_bytes(frame[4..8].try_into().unwrap()), 120_000);
        assert_eq!(u32::from_le_bytes(frame[8..12].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(frame[12..14].try_into().unwrap()), 50);
        assert_eq!(u16::from_le_bytes(frame[14..16].try_into().unwrap()), 3);
        assert_eq!(&frame[16..19], b"abc");
        assert_eq!(frame[19], 0, "4-byte alignment padding");
        assert_eq!(&frame[20..], peaks.as_slice());
        assert!(encode_waveform_frame(&wf, &[1, 2, 3]).is_err());
    }

    #[test]
    fn parses_content_range_total_sizes() {
        assert_eq!(parse_content_range_total("bytes 0-0/54634518"), Some(54_634_518));
        assert_eq!(parse_content_range_total("bytes 0-16383/0"), None);
        assert_eq!(parse_content_range_total("bytes 0-16383/*"), None);
    }

    #[test]
    fn encodes_write_user_crossfade_request() {
        let encoded = encode_write_user_crossfade_request(false, 0, 0);
        assert_eq!(
            encoded,
            vec![
                0x0a, 0x06, 0x08, 0x0a, 0x12, 0x02, 0x10, 0x00,
                0x0a, 0x06, 0x08, 0x0b, 0x12, 0x02, 0x18, 0x00,
            ]
        );
    }
}
