//! Read-only Spotify Connect diagnostics. Only the current bitrate level is
//! evidence of playback quality. Device capabilities and target levels are not.

use std::collections::HashMap;
use std::time::Duration;

use http::{HeaderMap, HeaderValue, Method};
use librespot_core::Session;
use librespot_protocol::{connect::Cluster, player::BitrateLevel};
use protobuf::{Enum, Message};
use serde::Deserialize;

#[derive(Clone, Copy)]
pub enum Output<'a> {
    Soloist(&'a str),
    Remote(&'a str),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Unavailable {
    Request,
    WrongDevice,
    WrongTrack,
    NoQuality,
}

#[derive(Debug, PartialEq, Eq)]
pub struct StreamQuality {
    pub label: &'static str,
    pub lossless: bool,
}

#[derive(Deserialize)]
struct Snapshot {
    active_device_id: String,
    #[serde(default, alias = "device")]
    devices: HashMap<String, Device>,
    player_state: Player,
}

#[derive(Deserialize)]
struct Device {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct Player {
    track: Option<Track>,
    #[serde(default)]
    is_buffering: Option<bool>,
    #[serde(default)]
    is_paused: Option<bool>,
    is_playing: Option<bool>,
    playback_quality: Option<Quality>,
}

#[derive(Deserialize)]
struct Track {
    uri: String,
}

#[derive(Deserialize)]
struct Quality {
    bitrate_level: Option<serde_json::Value>,
}

fn level(value: &serde_json::Value) -> Option<BitrateLevel> {
    if let Some(n) = value.as_i64() {
        return BitrateLevel::from_i32(n.try_into().ok()?);
    }
    let name = value.as_str()?.trim().to_ascii_lowercase();
    let name = name.strip_prefix("bitrate_level_").unwrap_or(&name);
    match name {
        "hifi_24" | "hifi-24" => Some(BitrateLevel::hifi24),
        _ => BitrateLevel::from_str(name)
            .or_else(|| name.parse().ok().and_then(BitrateLevel::from_i32)),
    }
}

fn read_quality(bytes: &[u8], uri: &str, output: Output<'_>) -> Result<StreamQuality, Unavailable> {
    use Unavailable::*;
    // JSON is requested explicitly. Some Connect responses use the native
    // Cluster protobuf instead. Read the same fields in either representation.
    let (active, name, track, playing, actual) =
        if let Ok(snapshot) = serde_json::from_slice::<Snapshot>(bytes) {
            let player = snapshot.player_state;
            let name = snapshot
                .devices
                .get(&snapshot.active_device_id)
                .map(|d| d.name.clone());
            let actual = player
                .playback_quality
                .and_then(|q| level(q.bitrate_level.as_ref()?));
            (
                snapshot.active_device_id,
                name,
                player.track.map(|t| t.uri).unwrap_or_default(),
                player.is_playing != Some(false)
                    && !player.is_paused.unwrap_or(false)
                    && !player.is_buffering.unwrap_or(false),
                actual,
            )
        } else {
            let cluster = Cluster::parse_from_bytes(bytes).map_err(|_| NoQuality)?;
            let player = cluster.player_state.as_ref().ok_or(NoQuality)?;
            let name = cluster
                .device
                .get(&cluster.active_device_id)
                .map(|d| d.name.clone());
            let actual = player
                .playback_quality
                .as_ref()
                .and_then(|q| q.bitrate_level.enum_value().ok());
            (
                cluster.active_device_id,
                name,
                player.track.uri.clone(),
                player.is_playing && !player.is_paused && !player.is_buffering,
                actual,
            )
        };
    let matches_output = match output {
        Output::Soloist(expected) => !expected.is_empty() && name.as_deref() == Some(expected),
        Output::Remote(id) => active == id,
    };
    if active.is_empty() || !matches_output {
        return Err(WrongDevice);
    }
    if uri.is_empty() || track != uri || !playing {
        return Err(WrongTrack);
    }
    let (label, lossless) = match actual.ok_or(NoQuality)? {
        BitrateLevel::hifi24 => ("HiFi · 24-bit", true),
        BitrateLevel::hifi => ("HiFi", true),
        BitrateLevel::very_high => ("Very High", false),
        BitrateLevel::high => ("High", false),
        BitrateLevel::normal => ("Normal", false),
        BitrateLevel::low => ("Low", false),
        BitrateLevel::unknown_bitrate_level => return Err(NoQuality),
    };
    Ok(StreamQuality { label, lossless })
}

pub async fn current(
    session: &Session,
    uri: &str,
    output: Output<'_>,
) -> Result<StreamQuality, Unavailable> {
    let bytes = cluster_bytes(session).await?;
    read_quality(&bytes, uri, output)
}

pub(crate) async fn cluster_bytes(session: &Session) -> Result<bytes::Bytes, Unavailable> {
    let mut headers = HeaderMap::new();
    let hint = format!("{:016x}", rand::random::<u64>());
    headers.insert("x-cache-hint", HeaderValue::from_str(&hint).unwrap());
    let primary = tokio::time::timeout(
        Duration::from_secs(6),
        session.spclient().request_as_json(
            &Method::GET,
            "/connect-state/v1/cluster",
            Some(headers),
            None,
        ),
    )
    .await;
    let bytes = match primary {
        Ok(Ok(bytes)) => bytes,
        _ => {
            // Regional spclient can return transient 503s; fall back to the gateway.
            let token = session
                .login5()
                .auth_token()
                .await
                .map_err(|_| Unavailable::Request)?;
            let fallback_hint = format!("{:016x}", rand::random::<u64>());
            let mut req = http::Request::get(
                "https://spclient.wg.spotify.com/connect-state/v1/cluster",
            )
            .header(
                "authorization",
                format!("{} {}", token.token_type, token.access_token),
            )
            .header("accept", "application/json")
            .header("x-cache-hint", fallback_hint);
            if let Ok(client_token) = session.spclient().client_token().await {
                req = req.header("client-token", client_token.as_str());
            }
            let req = req
                .body(bytes::Bytes::new())
                .map_err(|_| Unavailable::Request)?;
            tokio::time::timeout(
                Duration::from_secs(6),
                session.http_client().request_body(req),
            )
            .await
            .map_err(|_| Unavailable::Request)?
            .map_err(|_| Unavailable::Request)?
        }
    };
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snapshot() -> serde_json::Value {
        json!({
            "active_device_id": "local",
            "devices": {"local": {"name": "Soloist"}},
            "player_state": {
                "track": {"uri": "spotify:track:current"},
                "is_playing": true,
                "playback_quality": {"target_bitrate_level": "VERY_HIGH", "bitrate_level": "HIFI24"}
            }
        })
    }

    fn check(value: &serde_json::Value) -> Result<StreamQuality, Unavailable> {
        read_quality(
            &serde_json::to_vec(value).unwrap(),
            "spotify:track:current",
            Output::Soloist("Soloist"),
        )
    }

    #[test]
    fn actual_level_wins_over_the_target_in_both_directions() {
        let mut value = snapshot();
        assert_eq!(
            check(&value).unwrap(),
            StreamQuality {
                label: "HiFi · 24-bit",
                lossless: true
            }
        );
        for actual in [json!("hifi"), json!(5), json!(6)] {
            value["player_state"]["playback_quality"]["bitrate_level"] = actual;
            assert!(check(&value).unwrap().lossless);
        }
        value["player_state"]["playback_quality"] =
            json!({"target_bitrate_level": "HIFI", "hifi_status": "on"});
        assert_eq!(check(&value), Err(Unavailable::NoQuality));
        for actual in [json!("very_high"), json!(1), json!(2), json!(3), json!(4)] {
            value["player_state"]["playback_quality"]["bitrate_level"] = actual;
            assert!(!check(&value).unwrap().lossless);
        }
    }

    #[test]
    fn reject_other_devices_previous_tracks_and_ambiguous_quality() {
        let mut value = snapshot();
        for actual in [json!(0), json!(99), json!("UNKNOWN"), json!(null)] {
            value["player_state"]["playback_quality"]["bitrate_level"] = actual;
            assert_eq!(check(&value), Err(Unavailable::NoQuality));
        }
        let mut value = snapshot();
        value["player_state"]["is_buffering"] = json!(true);
        assert_eq!(check(&value), Err(Unavailable::WrongTrack));
        value["player_state"]["is_buffering"] = json!(false);
        value["player_state"]["track"]["uri"] = json!("spotify:track:previous");
        assert_eq!(check(&value), Err(Unavailable::WrongTrack));
        value["active_device_id"] = json!("other");
        assert_eq!(check(&value), Err(Unavailable::WrongDevice));
    }

    #[test]
    fn connect_protobuf_checks_active_device_and_actual_quality() {
        let mut cluster = Cluster::default();
        cluster.active_device_id = "local".into();
        let player = cluster.player_state.mut_or_insert_default();
        player.is_playing = true;
        player.track.mut_or_insert_default().uri = "spotify:track:current".into();
        player
            .playback_quality
            .mut_or_insert_default()
            .bitrate_level = BitrateLevel::hifi.into();
        let bytes = cluster.write_to_bytes().unwrap();
        assert!(
            read_quality(&bytes, "spotify:track:current", Output::Remote("local"))
                .unwrap()
                .lossless
        );
        assert_eq!(
            read_quality(&bytes, "spotify:track:current", Output::Remote("other")),
            Err(Unavailable::WrongDevice)
        );
    }

    #[test]
    fn json_null_flags_and_hifi24_alias_still_parse() {
        let mut value = snapshot();
        value["player_state"]["is_buffering"] = json!(null);
        value["player_state"]["is_paused"] = json!(null);
        value["player_state"]["playback_quality"]["bitrate_level"] = json!("HIFI_24");
        assert_eq!(
            check(&value).unwrap(),
            StreamQuality {
                label: "HiFi · 24-bit",
                lossless: true,
            }
        );
        value["player_state"]["track"] = json!(null);
        assert_eq!(check(&value), Err(Unavailable::WrongTrack));
    }
}
