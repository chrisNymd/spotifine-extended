//! Interactive requests for an existing Spotify DJ session. Never start, transfer,
//! or replace playback here. The receiver continues to manage its own queue.
//! Protocol references: Spotify Web Player (Connect signal) and
//! https://github.com/Shinsha1337/djx-spicetify (DJ protobuf field numbers).

use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use http::StatusCode;
use http_body_util::BodyExt;
use librespot_core::Session;
use librespot_protocol::connect::Cluster;
use protobuf::{CodedInputStream, CodedOutputStream, Message};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::timeout;

pub const AI_DJ_CONTEXT_URI: &str = "spotify:playlist:37i9dQZF1EYkqdzj48dyYq";
const SUGGESTIONS: &str = "https://spclient.wg.spotify.com/dj-interaction-manager/spotify.dj.interactionmanager.v0.DJInteractionManagerService/GetSuggestedPrompts";
const MAX_PROMPT: usize = 500;

pub fn is_dj_context_uri(uri: &str) -> bool {
    matches!(uri, AI_DJ_CONTEXT_URI | "spotify:lexicon:your-dj")
        || uri.starts_with("spotify:internal:dj")
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Error {
    InvalidPrompt,
    Inactive,
    Unavailable,
    Offline,
    Unconfirmed,
}

// GetSuggestedPromptsRequest and PromptSignalPayload both encode a string
// followed by an enum. Omitting user_prompt explicitly lets DJ choose.
fn encode(text: Option<&str>, kind: i32) -> Result<Vec<u8>, Error> {
    let mut buf = Vec::new();
    let mut out = CodedOutputStream::vec(&mut buf);
    if let Some(text) = text {
        out.write_string(1, text)
            .map_err(|_| Error::InvalidPrompt)?;
    }
    out.write_enum(2, kind)
        .and_then(|_| out.flush())
        .map_err(|_| Error::InvalidPrompt)?;
    drop(out);
    Ok(buf)
}

fn valid_prompt(text: &str) -> bool {
    !text.is_empty() && text.encode_utf16().count() <= MAX_PROMPT
}

fn suggestions_from(bytes: &[u8]) -> protobuf::Result<Vec<String>> {
    let mut input = CodedInputStream::from_bytes(bytes);
    let mut ideas = Vec::new();
    while let Some(tag) = input.read_raw_tag_or_eof()? {
        if tag != 0x0a {
            protobuf::rt::skip_field_for_tag(tag, &mut input)?;
            continue;
        }
        let text = input.read_string()?.trim().to_owned();
        if valid_prompt(&text) && !ideas.contains(&text) {
            ideas.push(text);
            if ideas.len() == 3 {
                break;
            }
        }
    }
    Ok(ideas)
}

// Use one attempt, including on 429. Replaying a delayed signal could change
// the set twice or deliver a request after the listener has switched devices.
async fn post(
    session: &Session,
    url: &str,
    mime: &str,
    body: Bytes,
) -> Result<(StatusCode, Bytes), Error> {
    let token = session
        .login5()
        .auth_token()
        .await
        .map_err(|_| Error::Offline)?;
    let mut req = http::Request::post(url)
        .header(
            "authorization",
            format!("{} {}", token.token_type, token.access_token),
        )
        .header("content-type", mime)
        .header("accept", mime)
        .header("content-length", body.len());
    if let Ok(client_token) = session.spclient().client_token().await {
        req = req.header("client-token", client_token.as_str());
    }
    let req = req.body(body).map_err(|_| Error::Unavailable)?;
    let response = session
        .http_client()
        .request_fut(req)
        .map_err(|_| Error::Offline)?
        .await
        .map_err(|_| Error::Unconfirmed)?;
    let status = response.status();
    if !status.is_success() {
        return Err(match status {
            StatusCode::NOT_FOUND | StatusCode::GONE => Error::Inactive,
            StatusCode::TOO_MANY_REQUESTS => Error::Offline,
            _ => Error::Unavailable,
        });
    }
    let bytes = response
        .into_body()
        .collect()
        .await
        .map_err(|_| Error::Unconfirmed)?
        .to_bytes();
    Ok((status, bytes))
}

pub async fn suggestions(session: &Session, track: &str) -> Result<Vec<String>, Error> {
    if !track.starts_with("spotify:track:") {
        return Ok(Vec::new());
    }
    let body = encode(Some(track), 0)?;
    let (_, bytes) = timeout(
        Duration::from_secs(5),
        post(session, SUGGESTIONS, "application/x-protobuf", body.into()),
    )
    .await
    .map_err(|_| Error::Offline)??;
    suggestions_from(&bytes).map_err(|_| Error::Unavailable)
}

fn dj_player(bytes: &[u8], target: &str) -> Result<Value, Error> {
    if target.is_empty()
        || !target
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(Error::Inactive);
    }
    let player = if let Ok(mut snapshot) = serde_json::from_slice::<Value>(bytes) {
        if snapshot["active_device_id"] != target {
            return Err(Error::Inactive);
        }
        snapshot
            .get_mut("player_state")
            .map(Value::take)
            .ok_or(Error::Inactive)?
    } else {
        let cluster = Cluster::parse_from_bytes(bytes).map_err(|_| Error::Offline)?;
        if cluster.active_device_id != target {
            return Err(Error::Inactive);
        }
        let player = cluster.player_state.as_ref().ok_or(Error::Inactive)?;
        let json = protobuf_json_mapping::print_to_string_with_options(
            player,
            &protobuf_json_mapping::PrintOptions {
                proto_field_name: true,
                ..Default::default()
            },
        )
        .map_err(|_| Error::Unavailable)?;
        serde_json::from_str(&json).map_err(|_| Error::Unavailable)?
    };
    if !is_dj_context_uri(player["context_uri"].as_str().unwrap_or_default()) {
        return Err(Error::Inactive);
    }
    Ok(player)
}

// A prompt can leave the old queue visible while DJ prepares its answer.
// Never jump to an item from that queue or replay a previously sent skip.
#[derive(Debug, PartialEq, Eq)]
pub struct PreviousSet(Vec<String>);

fn check_target(bytes: &[u8], target: &str) -> Result<PreviousSet, Error> {
    let player = dj_player(bytes, target)?;
    if player["restrictions"]["disallow_signals"]
        .get("prompt")
        .is_some()
    {
        return Err(Error::Unavailable);
    }
    let old = std::iter::once(&player["track"])
        .chain(player["next_tracks"].as_array().into_iter().flatten())
        .filter_map(|t| t["uri"].as_str())
        .filter(|uri| uri.starts_with("spotify:track:"))
        .map(str::to_owned)
        .collect();
    Ok(PreviousSet(old))
}

pub const DJ_REQUEST_MEDIA: &str = "spotify:media:0000000000000000000000";

fn restricted(reasons: &Value) -> bool {
    !reasons.is_null() && !reasons.as_array().is_some_and(Vec::is_empty)
}

impl PreviousSet {
    // Soloist exposes no track-targeted skip. Connect's SkipNextCommand accepts
    // a ProvidedTrack from the current queue, leaving the DJ context intact.
    fn jump(&self, player: &Value) -> Result<Option<Value>, Error> {
        if player["is_paused"] == true {
            return Err(Error::Inactive);
        }
        let voice = player["track"]["uri"].as_str().unwrap_or_default();
        if !voice.starts_with("spotify:media:") && voice != "spotify:dj:commentary" {
            return Ok(None);
        }
        if player["is_playing"] != true || player["is_buffering"] == true {
            return Ok(None);
        }
        for restrictions in [
            &player["restrictions"],
            &player["context_restrictions"],
            &player["track"]["restrictions"],
        ] {
            if restricted(&restrictions["disallow_remote_control_reasons"]) {
                return Err(Error::Unavailable);
            }
            if restricted(&restrictions["disallow_skipping_next_reasons"]) {
                return Ok(None);
            }
        }
        for track in player["next_tracks"].as_array().into_iter().flatten() {
            let Some(uri) = track["uri"].as_str() else {
                return Ok(None);
            };
            if uri.starts_with("spotify:media:") || uri == "spotify:dj:commentary" {
                continue;
            }
            // Only the first music item is eligible, never a later suggestion.
            if !uri
                .strip_prefix("spotify:track:")
                .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
                || self.0.iter().any(|old| old == uri)
                || restricted(&track["blocked"])
                || restricted(&track["removed"])
                || restricted(&track["disallow_reasons"])
                || track["provider"] == "queue"
            {
                return Ok(None);
            }
            let mut item = json!({"uri":uri});
            for key in ["uid", "provider"] {
                if let Some(value) = track[key].as_str().filter(|v| !v.is_empty()) {
                    item[key] = json!(value);
                }
            }
            return Ok(Some(json!({"command": {
                "endpoint": "skip_next", "track": item,
                "logging_params": { "command_id": uuid::Uuid::new_v4().to_string() }
            }})));
        }
        Ok(None)
    }
}

fn signal(prompt: Option<&str>) -> Result<Value, Error> {
    let text = prompt.map(str::trim);
    if text.is_some_and(|s| !valid_prompt(s)) {
        return Err(Error::InvalidPrompt);
    }
    let parameters = STANDARD.encode(encode(text, 2)?); // TEXT
    Ok(json!({"command": {
        "endpoint": "signal",
        "signal_id": "prompt",
        "parameters": parameters,
        "logging_params": { "command_id": uuid::Uuid::new_v4().to_string() }
    }}))
}

fn accepted(status: StatusCode, bytes: &[u8]) -> bool {
    // An acknowledgement means submitted, not that DJ has played the set.
    status == StatusCode::ACCEPTED
        || (status == StatusCode::OK
            && serde_json::from_slice::<Value>(bytes)
                .is_ok_and(|v| v["ack_id"].as_str().is_some_and(|id| !id.is_empty())))
}

pub async fn request(
    session: &Session,
    target: &str,
    prompt: Option<&str>,
) -> Result<PreviousSet, Error> {
    let body = signal(prompt)?.to_string();
    let cluster = timeout(
        Duration::from_secs(9),
        crate::stream_quality::cluster_bytes(session),
    )
    .await
    .map_err(|_| Error::Offline)?
    .map_err(|_| Error::Offline)?;
    let before = check_target(&cluster, target)?;
    command(session, target, body).await?;
    Ok(before)
}

async fn command(session: &Session, target: &str, body: String) -> Result<(), Error> {
    let url = format!(
        "https://spclient.wg.spotify.com/connect-state/v1/player/command/from/{}/to/{target}",
        session.device_id()
    );
    let (status, bytes) = timeout(
        Duration::from_secs(8),
        post(session, &url, "application/json", body.into()),
    )
    .await
    .map_err(|_| Error::Unconfirmed)??;
    if accepted(status, &bytes) {
        Ok(())
    } else {
        Err(Error::Unconfirmed)
    }
}

/// Wake on the first spoken response and on any queue change. Connect can
/// lag behind Soloist, so allow a bounded number of read-only refreshes.
/// A new request or a song change drops the sender and cancels the follow-up.
pub async fn skip_reply(
    session: &Session,
    target: &str,
    before: PreviousSet,
    voice: tokio::sync::watch::Receiver<Option<u64>>,
) -> Result<(), Error> {
    let follow = follow_reply(
        voice,
        || async {
            let bytes = crate::stream_quality::cluster_bytes(session)
                .await
                .map_err(|_| Error::Offline)?;
            before.jump(&dj_player(&bytes, target)?)
        },
        |body| async move {
            log::info!("DJ reply: sending targeted Connect skip to first new song");
            command(session, target, body).await?;
            log::info!("DJ reply: Connect acknowledged targeted skip");
            Ok(())
        },
    );
    timeout(Duration::from_secs(8), follow)
        .await
        .unwrap_or(Ok(()))
}

async fn follow_reply<Read, Send>(
    mut voice: tokio::sync::watch::Receiver<Option<u64>>,
    mut read: impl FnMut() -> Read,
    send: impl FnOnce(String) -> Send,
) -> Result<(), Error>
where
    Read: std::future::Future<Output = Result<Option<Value>, Error>>,
    Send: std::future::Future<Output = Result<(), Error>>,
{
    const LIMIT: u64 = 7;
    for attempt in 1..=LIMIT {
        if voice.wait_for(Option::is_some).await.is_err() {
            break;
        }
        let jump = tokio::select! {
            biased;
            change = voice.changed() => {
                if change.is_err() { break; }
                continue;
            },
            result = read() => result?,
        };
        if let Some(jump) = jump {
            // A late second skip would interrupt the first song. Dispatch once,
            // cancelling even during auth if the session has already ended.
            return tokio::select! {
                biased;
                _ = voice.wait_for(Option::is_none) => Ok(()),
                result = send(jump.to_string()) => result,
            };
        }
        if attempt == LIMIT {
            log::info!("DJ reply: no new skippable song confirmed by Connect");
            break;
        }
        tokio::select! {
            change = voice.changed() => if change.is_err() { break; },
            _ = tokio::time::sleep(Duration::from_millis(250 * attempt)) => {},
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_is_a_text_signal_and_only_none_lets_dj_pick() {
        let cmd = &signal(Some("  Für dich  ")).unwrap()["command"];
        assert_eq!(cmd["endpoint"], "signal");
        assert_eq!(cmd["signal_id"], "prompt");
        assert_eq!(
            STANDARD
                .decode(cmd["parameters"].as_str().unwrap())
                .unwrap(),
            b"\x0a\x09F\xc3\xbcr dich\x10\x02"
        );
        assert_eq!(signal(None).unwrap()["command"]["parameters"], "EAI=");
        assert_eq!(signal(Some("  ")), Err(Error::InvalidPrompt));
        assert!(signal(Some(&"🎵".repeat(250))).is_ok());
        assert_eq!(signal(Some(&"🎵".repeat(251))), Err(Error::InvalidPrompt));
    }

    #[test]
    fn suggestion_wire_format_bounds_filters_and_skips_unknown_fields() {
        assert_eq!(encode(Some("abc"), 0).unwrap(), b"\x0a\x03abc\x10\0");
        let bytes = b"\x0a\x03 A \x10\x01\x0a\0\x0a\x01A\x0a\x01B\x0a\x01C\x0a\x01D";
        assert_eq!(suggestions_from(bytes).unwrap(), ["A", "B", "C"]);
        assert!(suggestions_from(b"\x0a\x04A").is_err());
    }

    #[test]
    fn only_the_current_dj_device_can_receive_a_signal() {
        let mut state =
            json!({"active_device_id":"local", "player_state":{"context_uri": AI_DJ_CONTEXT_URI}});
        let check = |s: &Value, id: &str| check_target(s.to_string().as_bytes(), id);
        assert!(check(&state, "local").is_ok());
        assert_eq!(check(&state, "phone"), Err(Error::Inactive));
        state["player_state"]["restrictions"] =
            json!({"disallow_signals":{"prompt":{"reasons":["unsupported"]}}});
        assert_eq!(check(&state, "local"), Err(Error::Unavailable));
        state["player_state"]["context_uri"] = json!("spotify:playlist:normal");
        assert_eq!(check(&state, "local"), Err(Error::Inactive));

        let mut cluster = Cluster::new();
        cluster.active_device_id = "local".into();
        cluster.player_state.mut_or_insert_default().context_uri = "spotify:lexicon:your-dj".into();
        let bytes = cluster.write_to_bytes().unwrap();
        assert!(check_target(&bytes, "local").is_ok());
        assert_eq!(check_target(&bytes, "other"), Err(Error::Inactive));
        assert!(check_target(&[], "local").is_err());
    }

    fn response_player() -> Value {
        json!({
            "context_uri": AI_DJ_CONTEXT_URI, "is_playing":true,
            "track":{"uri":DJ_REQUEST_MEDIA},
            "next_tracks":[
                {"uri":"spotify:media:intro"},
                {"uri":"spotify:track:new", "uid":"row1", "provider":"context"},
                {"uri":"spotify:track:later"}
            ]
        })
    }

    #[test]
    fn dj_jump_uses_first_new_queue_item_and_respects_restrictions() {
        let before = check_target(
            &serde_json::to_vec(&json!({
                "active_device_id":"local",
                "player_state":{"context_uri":AI_DJ_CONTEXT_URI,
                    "track":{"uri":"spotify:track:current"},
                    "next_tracks":[{"uri":"spotify:track:old"}]}
            }))
            .unwrap(),
            "local",
        )
        .unwrap();
        let jump = before.jump(&response_player()).unwrap().unwrap();
        assert_eq!(jump["command"]["endpoint"], "skip_next");
        assert_eq!(
            jump["command"]["track"],
            json!({"uri":"spotify:track:new","uid":"row1","provider":"context"})
        );
        for uri in [
            "spotify:track:old",
            "spotify:track:current",
            "spotify:episode:test",
            "spotify:track:",
        ] {
            let mut player = response_player();
            player["next_tracks"][1]["uri"] = json!(uri);
            assert_eq!(before.jump(&player), Ok(None));
        }
        let mut player = response_player();
        player["track"]["uri"] = json!("spotify:track:new");
        assert_eq!(before.jump(&player), Ok(None));
        let mut player = response_player();
        player["restrictions"]["disallow_skipping_next_reasons"] = json!(["no_next_track"]);
        assert_eq!(before.jump(&player), Ok(None));
        let mut player = response_player();
        player["next_tracks"][1]["provider"] = json!("queue");
        assert_eq!(before.jump(&player), Ok(None));
        player["is_paused"] = json!(true);
        assert_eq!(before.jump(&player), Err(Error::Inactive));
    }

    #[test]
    fn dj_jump_supports_binary_connect_state() {
        let mut cluster = Cluster::new();
        cluster.active_device_id = "local".into();
        let player = cluster.player_state.mut_or_insert_default();
        player.context_uri = AI_DJ_CONTEXT_URI.into();
        player.track.mut_or_insert_default().uri = DJ_REQUEST_MEDIA.into();
        player.is_playing = true;
        let mut song = librespot_protocol::player::ProvidedTrack::new();
        song.uri = "spotify:track:new".into();
        song.uid = "row".into();
        player.next_tracks.push(song);
        let bytes = cluster.write_to_bytes().unwrap();
        let parsed = dj_player(&bytes, "local").unwrap();
        let jump = PreviousSet(vec![]).jump(&parsed).unwrap().unwrap();
        assert_eq!(jump["command"]["track"]["uid"], "row");
        assert_eq!(dj_player(&bytes, "other"), Err(Error::Inactive));
    }

    #[tokio::test(start_paused = true)]
    async fn dj_jump_wakes_on_queue_change_and_never_resends() {
        let (tx, rx) = tokio::sync::watch::channel(None);
        let reads = std::cell::Cell::new(0);
        let sends = std::cell::Cell::new(0);
        let follow = follow_reply(
            rx,
            || {
                reads.set(reads.get() + 1);
                std::future::ready(Ok((reads.get() == 2).then(|| json!({"command":"test"}))))
            },
            |_| {
                sends.set(sends.get() + 1);
                std::future::ready(Err(Error::Unconfirmed))
            },
        );
        let start = tokio::time::Instant::now();
        let trigger = async {
            tokio::task::yield_now().await;
            assert_eq!(reads.get(), 0);
            tx.send_replace(Some(1));
            tokio::task::yield_now().await;
            assert_eq!(reads.get(), 1);
            tx.send_replace(Some(2));
        };
        let (result, _) = tokio::join!(follow, trigger);
        assert_eq!(result, Err(Error::Unconfirmed));
        assert_eq!(sends.get(), 1);
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test]
    async fn dj_jump_cancels_outstanding_read_on_song_change() {
        let (tx, rx) = tokio::sync::watch::channel(Some(1));
        let follow = follow_reply(rx, std::future::pending, |_| async {
            panic!("must not send a late skip")
        });
        let end = async {
            tokio::task::yield_now().await;
            drop(tx);
        };
        assert_eq!(tokio::join!(follow, end).0, Ok(()));
    }

    #[test]
    fn connect_submission_checks_status_and_acknowledgement() {
        assert!(accepted(StatusCode::ACCEPTED, b""));
        assert!(accepted(StatusCode::OK, br#"{"ack_id":"1"}"#));
        assert!(!accepted(StatusCode::OK, b"{}"));
        assert!(!accepted(StatusCode::FORBIDDEN, br#"{"ack_id":"1"}"#));
    }
}
