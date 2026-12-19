use bytes::Bytes;
use librespot_core::Session;
use protobuf::CodedInputStream;
use std::time::Duration;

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

fn encode_pb_field_entry(
    field_id: u64,
    value_tag: u8,
    value_payload: u64,
    changed_at_ms: u64,
) -> Vec<u8> {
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
fn encode_write_user_crossfade_request(
    enabled: bool,
    duration_ms: u32,
    changed_at_ms: u64,
) -> Vec<u8> {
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

// The regional spclient route can return 503 for this service. Use Spotify's
// gateway directly, with the same session and client token as browsing.
const SERVICE: &str = "https://spclient.wg.spotify.com/playback-settings/spotify.playbacksettings.PlaybackSettingsService/";

async fn request(session: &Session, method: &str, body: Bytes) -> Result<Bytes, String> {
    let token = session
        .login5()
        .auth_token()
        .await
        .map_err(|e| e.to_string())?;
    let mut req = http::Request::post(format!("{SERVICE}{method}"))
        .header(
            "authorization",
            format!("{} {}", token.token_type, token.access_token),
        )
        .header("content-type", "application/x-protobuf")
        .header("accept", "application/x-protobuf");
    if let Ok(client_token) = session.spclient().client_token().await {
        req = req.header("client-token", client_token.as_str());
    }
    let req = req.body(body).map_err(|e| e.to_string())?;
    session
        .http_client()
        .request_body(req)
        .await
        .map_err(|e| format!("{method} failed: {e}"))
}

// GetSettingsDeviceSelectionResponse.user_settings is a proto3 UserSettings.
// A disabled switch may be omitted and Spotify can retain its previous duration.
fn confirmed(bytes: &[u8], duration_ms: u32) -> protobuf::Result<bool> {
    let mut response = CodedInputStream::from_bytes(bytes);
    let mut present = false;
    let mut enabled = false;
    let mut duration = 0;
    while let Some(tag) = response.read_raw_tag_or_eof()? {
        if tag != 0x1a {
            protobuf::rt::skip_field_for_tag(tag, &mut response)?;
            continue;
        }
        present = true;
        let settings = response.read_bytes()?;
        let mut input = CodedInputStream::from_bytes(&settings);
        while let Some(tag) = input.read_raw_tag_or_eof()? {
            match tag {
                0x50 => enabled = input.read_bool()?,
                0x58 => duration = input.read_uint32()?,
                other => protobuf::rt::skip_field_for_tag(other, &mut input)?,
            }
        }
    }
    Ok(present && enabled == (duration_ms > 0) && (!enabled || duration == duration_ms))
}

pub async fn write_account_crossfade(session: &Session, duration_ms: u32) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(8), async {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let body = encode_write_user_crossfade_request(duration_ms > 0, duration_ms, now_ms);
        request(session, "WriteUserSettingValue", body.into()).await?;
        // The write response is empty. Request fields 10 and 11 and include_user_settings.
        let query = Bytes::from_static(&[0x12, 2, 10, 11, 0x28, 1]);
        for delay in [0, 250, 750] {
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            let response = request(session, "GetSettingsDeviceSelection", query.clone()).await?;
            if confirmed(&response, duration_ms).map_err(|e| e.to_string())? {
                return Ok(());
            }
        }
        Err("Spotify did not return the requested crossfade setting.".to_owned())
    })
    .await
    .map_err(|_| "Timed out syncing Spotify account crossfade.".to_owned())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_switch_and_exact_duration() {
        let six = [0x1a, 7, 0x48, 1, 0x50, 1, 0x58, 0xf0, 0x2e];
        assert!(confirmed(&six, 6000).unwrap());
        assert!(!confirmed(&six, 5000).unwrap());
        assert!(!confirmed(&six, 0).unwrap());
        assert!(!confirmed(&[0x1a, 2, 0x50, 1], 6000).unwrap());
        assert!(confirmed(&[0x1a, 3, 0x58, 0xf0, 0x2e], 0).unwrap());
        assert!(!confirmed(&[0x1a, 3, 0x58, 0xf0, 0x2e], 6000).unwrap());
        assert!(!confirmed(&[], 0).unwrap());
        assert!(confirmed(&six[..7], 6000).is_err());
    }

    #[test]
    fn encodes_write_user_crossfade_request() {
        let encoded = encode_write_user_crossfade_request(false, 0, 0);
        assert_eq!(
            encoded,
            vec![
                0x0a, 0x06, 0x08, 0x0a, 0x12, 0x02, 0x10, 0x00, 0x0a, 0x06, 0x08, 0x0b, 0x12, 0x02,
                0x18, 0x00,
            ]
        );
    }
}
