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
    let req = req
        .header("content-length", body.len().to_string())
        .body(body)
        .map_err(|e| e.to_string())?;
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

fn push_pb_bytes_field(out: &mut Vec<u8>, tag: u8, bytes: &[u8]) {
    out.push(tag);
    push_pb_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn encode_device_identifier(device_id: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(device_id.len() + 2);
    push_pb_bytes_field(&mut out, 0x0a, device_id.as_bytes());
    out
}

/// Encodes `WriteDeviceValueRequest` updating device field `1`
/// (`non_metered_quality`) with `FieldValue.int_value = quality_code` (`0..=5`).
fn encode_write_device_quality_request(
    device_id: &str,
    quality_code: u8,
    changed_at_ms: u64,
) -> Vec<u8> {
    let device = encode_device_identifier(device_id);
    let field = encode_pb_field_entry(1, 0x18, u64::from(quality_code), changed_at_ms);
    let mut out = Vec::with_capacity(device.len() + field.len() + 8);
    push_pb_bytes_field(&mut out, 0x0a, &device);
    push_pb_bytes_field(&mut out, 0x12, &field);
    out
}

/// Encodes `GetSettingsDeviceSelectionRequest` for device field `1`
/// (`non_metered_quality`) on the given Spotify Connect device ID.
fn encode_get_device_quality_request(device_id: &str) -> Vec<u8> {
    let device = encode_device_identifier(device_id);
    let mut out = Vec::with_capacity(device.len() + 6);
    out.extend_from_slice(&[0x12, 1, 1]);
    push_pb_bytes_field(&mut out, 0x1a, &device);
    out
}

// GetSettingsDeviceSelectionResponse.device_settings (tag 1) is proto3.
// A zero enum value (0 = Automatic) may be omitted when field 1 is present.
fn parse_device_quality(bytes: &[u8]) -> protobuf::Result<Option<u8>> {
    let mut response = CodedInputStream::from_bytes(bytes);
    let mut present = false;
    let mut value = 0u64;
    while let Some(tag) = response.read_raw_tag_or_eof()? {
        if tag != 0x0a {
            protobuf::rt::skip_field_for_tag(tag, &mut response)?;
            continue;
        }
        present = true;
        let device_settings = response.read_bytes()?;
        let mut input = CodedInputStream::from_bytes(&device_settings);
        while let Some(tag) = input.read_raw_tag_or_eof()? {
            match tag {
                0x08 => value = input.read_uint64()?,
                other => protobuf::rt::skip_field_for_tag(other, &mut input)?,
            }
        }
    }
    if !present {
        return Ok(None);
    }
    Ok(u8::try_from(value).ok().filter(|code| *code <= 5))
}

/// Parses Soloist's local `data/cache/device_settings` protobuf file and returns
/// the `non_metered_quality` (`setting_id = 1`, `0..=5`) for `expected_device_id`.
/// Returns `None` when absent, for another device, invalid, or outside `0..=5`.
pub fn parse_cached_device_quality(bytes: &[u8], expected_device_id: &str) -> Option<u8> {
    let expected = expected_device_id.trim();
    if expected.is_empty() {
        return None;
    }
    let mut root = CodedInputStream::from_bytes(bytes);
    let mut matched = None;
    while let Some(tag) = root.read_raw_tag_or_eof().ok()? {
        if tag != 0x0a {
            protobuf::rt::skip_field_for_tag(tag, &mut root).ok()?;
            continue;
        }
        let entry_bytes = root.read_bytes().ok()?;
        let mut entry = CodedInputStream::from_bytes(&entry_bytes);
        let mut device_id = String::new();
        let mut setting_id = None;
        let mut has_value_msg = false;
        let mut int_value = None;
        let mut other_value = false;
        while let Some(tag) = entry.read_raw_tag_or_eof().ok()? {
            match tag {
                0x0a => {
                    let id_bytes = entry.read_bytes().ok()?;
                    let mut id_input = CodedInputStream::from_bytes(&id_bytes);
                    while let Some(id_tag) = id_input.read_raw_tag_or_eof().ok()? {
                        match id_tag {
                            0x1a => device_id = id_input.read_string().ok()?,
                            other => protobuf::rt::skip_field_for_tag(other, &mut id_input).ok()?,
                        }
                    }
                }
                0x10 => setting_id = Some(entry.read_uint64().ok()?),
                0x1a => {
                    has_value_msg = true;
                    let value_bytes = entry.read_bytes().ok()?;
                    let mut value_input = CodedInputStream::from_bytes(&value_bytes);
                    while let Some(val_tag) = value_input.read_raw_tag_or_eof().ok()? {
                        match val_tag {
                            0x18 => {
                                int_value = Some(value_input.read_uint64().ok()?);
                                other_value = false;
                            }
                            0x10 | 0x25 | 0x22 => {
                                other_value = true;
                                protobuf::rt::skip_field_for_tag(val_tag, &mut value_input).ok()?;
                            }
                            other => protobuf::rt::skip_field_for_tag(other, &mut value_input).ok()?,
                        }
                    }
                }
                other => protobuf::rt::skip_field_for_tag(other, &mut entry).ok()?,
            }
        }
        if setting_id == Some(1) && device_id == expected {
            matched = if other_value {
                None
            } else {
                // Proto3 may omit a zero enum (0 = Automatic) inside FieldValue.
                let code = match (has_value_msg, int_value) {
                    (_, Some(v)) => v,
                    (true, None) | (false, None) => 0,
                };
                u8::try_from(code).ok().filter(|code| *code <= 5)
            };
        }
    }
    matched
}

fn confirmed_device_quality(bytes: &[u8], expected_code: u8) -> protobuf::Result<bool> {
    Ok(parse_device_quality(bytes)? == Some(expected_code))
}

fn select_connect_device_id(body: &[u8], device_name: &str) -> Option<String> {
    if let Ok(snapshot) = serde_json::from_slice::<serde_json::Value>(body) {
        let active_id = snapshot
            .get("active_device_id")
            .and_then(serde_json::Value::as_str);
        if let Some(devices) = snapshot
            .get("devices")
            .or_else(|| snapshot.get("device"))
            .and_then(serde_json::Value::as_object)
        {
            if let Some(active) = active_id.filter(|id| !id.is_empty()) {
                if devices
                    .get(active)
                    .and_then(|dev| dev.get("name"))
                    .and_then(serde_json::Value::as_str)
                    == Some(device_name)
                {
                    return Some(active.to_owned());
                }
            }
            for (id, dev) in devices {
                if dev.get("name").and_then(serde_json::Value::as_str) == Some(device_name) {
                    return Some(id.clone());
                }
            }
        }
    } else if let Ok(cluster) =
        <librespot_protocol::connect::Cluster as protobuf::Message>::parse_from_bytes(body)
    {
        if !cluster.active_device_id.is_empty()
            && cluster
                .device
                .get(&cluster.active_device_id)
                .is_some_and(|dev| dev.name == device_name)
        {
            return Some(cluster.active_device_id);
        }
        for (id, dev) in cluster.device {
            if dev.name == device_name {
                return Some(id);
            }
        }
    }
    None
}

async fn find_connect_device_id(session: &Session, device_name: &str) -> Result<String, String> {
    if device_name.trim().is_empty() {
        return Err("Spotify Connect device name is empty.".to_owned());
    }
    let token = session
        .login5()
        .auth_token()
        .await
        .map_err(|e| e.to_string())?;
    let hint = format!("{:016x}", rand::random::<u64>());
    let mut req = http::Request::get("https://spclient.wg.spotify.com/connect-state/v1/cluster")
        .header(
            "authorization",
            format!("{} {}", token.token_type, token.access_token),
        )
        .header("accept", "application/json")
        .header("x-cache-hint", hint);
    if let Ok(client_token) = session.spclient().client_token().await {
        req = req.header("client-token", client_token.as_str());
    }
    let req = req.body(Bytes::new()).map_err(|e| e.to_string())?;
    let body = session
        .http_client()
        .request_body(req)
        .await
        .map_err(|e| format!("Could not read Spotify Connect devices: {e}"))?;

    select_connect_device_id(&body, device_name).ok_or_else(|| {
        format!(
            "Could not find Spotify Connect device \"{device_name}\". Make sure Soloist is paired and online."
        )
    })
}

/// Reads a Spotify Connect device's current streaming quality (`0..=5`) from
/// Spotify's `PlaybackSettingsService/GetSettingsDeviceSelection` using a known
/// Connect device ID (works before the device appears in `/connect-state/v1/cluster`).
pub async fn read_account_device_quality_by_id(
    session: &Session,
    device_id: &str,
) -> Result<Option<u8>, String> {
    let device_id = device_id.trim();
    if device_id.is_empty() {
        return Err("Spotify Connect device ID is empty.".to_owned());
    }
    tokio::time::timeout(Duration::from_secs(8), async {
        let query = Bytes::from(encode_get_device_quality_request(device_id));
        let response = request(session, "GetSettingsDeviceSelection", query).await?;
        parse_device_quality(&response).map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "Timed out reading Spotify streaming quality.".to_owned())?
}

/// Reads a Spotify Connect device's current streaming quality (`0..=5`) from
/// Spotify's `PlaybackSettingsService/GetSettingsDeviceSelection`.
pub async fn read_account_device_quality(
    session: &Session,
    device_name: &str,
) -> Result<Option<u8>, String> {
    let device_id = tokio::time::timeout(
        Duration::from_secs(8),
        find_connect_device_id(session, device_name),
    )
    .await
    .map_err(|_| "Timed out reading Spotify streaming quality.".to_owned())??;
    read_account_device_quality_by_id(session, &device_id).await
}

/// Syncs a Spotify Connect device's streaming quality (`0..=5`) via Spotify's
/// `PlaybackSettingsService/WriteDeviceValue` using a known Connect device ID
/// and confirms via `GetSettingsDeviceSelection`.
pub async fn write_account_device_quality_by_id(
    session: &Session,
    device_id: &str,
    quality_code: u8,
) -> Result<(), String> {
    let device_id = device_id.trim();
    if device_id.is_empty() {
        return Err("Spotify Connect device ID is empty.".to_owned());
    }
    if quality_code > 5 {
        return Err("Invalid streaming quality code.".to_owned());
    }
    tokio::time::timeout(Duration::from_secs(8), async {
        // Omit Field.changed_at_ms (tag 0x18): Spotify rejects client timestamps
        // on WriteDeviceValue with HTTP 503 while accepting omitted timestamps
        // and updating both server and Soloist cache immediately.
        let body = encode_write_device_quality_request(device_id, quality_code, 0);
        request(session, "WriteDeviceValue", body.into()).await?;
        let query = Bytes::from(encode_get_device_quality_request(device_id));
        for delay in [0, 250, 750] {
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            let response = request(session, "GetSettingsDeviceSelection", query.clone()).await?;
            if confirmed_device_quality(&response, quality_code).map_err(|e| e.to_string())? {
                return Ok(());
            }
        }
        Err("Spotify did not return the requested streaming quality.".to_owned())
    })
    .await
    .map_err(|_| "Timed out syncing Spotify streaming quality.".to_owned())?
}

/// Syncs a Spotify Connect device's streaming quality (`0..=5`) via Spotify's
/// `PlaybackSettingsService/WriteDeviceValue` and confirms via
/// `GetSettingsDeviceSelection`.
pub async fn write_account_device_quality(
    session: &Session,
    device_name: &str,
    quality_code: u8,
) -> Result<(), String> {
    if quality_code > 5 {
        return Err("Invalid streaming quality code.".to_owned());
    }
    let device_id = tokio::time::timeout(
        Duration::from_secs(8),
        find_connect_device_id(session, device_name),
    )
    .await
    .map_err(|_| "Timed out syncing Spotify streaming quality.".to_owned())??;
    write_account_device_quality_by_id(session, &device_id, quality_code).await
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

    #[test]
    fn encodes_and_confirms_device_quality_requests() {
        assert_eq!(
            encode_write_device_quality_request("abc", 3, 0),
            vec![
                0x0a, 0x05, 0x0a, 0x03, b'a', b'b', b'c',
                0x12, 0x06, 0x08, 0x01, 0x12, 0x02, 0x18, 0x03,
            ]
        );
        assert_eq!(
            encode_get_device_quality_request("abc"),
            vec![0x12, 0x01, 0x01, 0x1a, 0x05, 0x0a, 0x03, b'a', b'b', b'c']
        );
        let normal = [0x0a, 0x08, 0x08, 0x02, 0x10, 0x01, 0x60, 0x01, 0x68, 0x01];
        assert!(confirmed_device_quality(&normal, 2).unwrap());
        assert!(!confirmed_device_quality(&normal, 5).unwrap());
        assert!(!confirmed_device_quality(&normal, 0).unwrap());
        // Proto3 may omit field 1 when Automatic (0).
        let auto_omitted = [0x0a, 0x02, 0x10, 0x01];
        assert!(confirmed_device_quality(&auto_omitted, 0).unwrap());
        assert!(!confirmed_device_quality(&auto_omitted, 2).unwrap());
        assert!(!confirmed_device_quality(&[], 0).unwrap());
        assert_eq!(parse_device_quality(&[]).unwrap(), None);
        assert_eq!(parse_device_quality(&normal).unwrap(), Some(2));
        assert_eq!(parse_device_quality(&auto_omitted).unwrap(), Some(0));
        assert_eq!(parse_device_quality(&[0x0a, 0x02, 0x08, 0x09]).unwrap(), None);
        assert!(confirmed_device_quality(&normal[..5], 2).is_err());
    }

    fn encode_cached_entry(device_id: &str, setting_id: u64, value_bytes: Option<&[u8]>) -> Vec<u8> {
        let mut dev = Vec::new();
        push_pb_bytes_field(&mut dev, 0x1a, device_id.as_bytes());
        let mut entry = Vec::new();
        push_pb_bytes_field(&mut entry, 0x0a, &dev);
        entry.push(0x10);
        push_pb_varint(&mut entry, setting_id);
        if let Some(value) = value_bytes {
            push_pb_bytes_field(&mut entry, 0x1a, value);
        }
        let mut out = Vec::new();
        push_pb_bytes_field(&mut out, 0x0a, &entry);
        out
    }

    #[test]
    fn parses_cached_device_settings_and_prefers_active_connect_device() {
        let id = "8ea4e5a1-a89a-42e2-b484-9fd64f601561";
        let mut bytes = Vec::new();
        bytes.extend(encode_cached_entry("other-id", 1, Some(&[0x18, 0x05])));
        bytes.extend(encode_cached_entry(id, 2, Some(&[0x10, 0x01])));
        bytes.extend(encode_cached_entry(id, 1, Some(&[0x18, 0x02])));
        assert_eq!(parse_cached_device_quality(&bytes, id), Some(2));
        assert_eq!(parse_cached_device_quality(&bytes, "missing"), None);
        assert_eq!(parse_cached_device_quality(&bytes, ""), None);

        // Later matching entry wins, including proto3 zero/omitted Automatic (0).
        bytes.extend(encode_cached_entry(id, 1, Some(&[0x18, 0x00])));
        assert_eq!(parse_cached_device_quality(&bytes, id), Some(0));
        bytes.extend(encode_cached_entry(id, 1, Some(&[])));
        assert_eq!(parse_cached_device_quality(&bytes, id), Some(0));
        bytes.extend(encode_cached_entry(id, 1, None));
        assert_eq!(parse_cached_device_quality(&bytes, id), Some(0));

        // Out-of-range, non-int, and truncated payloads are rejected.
        bytes.extend(encode_cached_entry(id, 1, Some(&[0x18, 0x06])));
        assert_eq!(parse_cached_device_quality(&bytes, id), None);
        bytes.extend(encode_cached_entry(id, 1, Some(&[0x10, 0x01])));
        assert_eq!(parse_cached_device_quality(&bytes, id), None);
        assert_eq!(parse_cached_device_quality(&bytes[..5], id), None);

        let cluster = serde_json::json!({
            "active_device_id": "new-id",
            "devices": {
                "a-old-id": { "name": "Spotifine" },
                "new-id": { "name": "Spotifine" }
            }
        });
        assert_eq!(
            select_connect_device_id(&serde_json::to_vec(&cluster).unwrap(), "Spotifine").as_deref(),
            Some("new-id")
        );
    }
}
