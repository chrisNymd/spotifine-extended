//! Account-scoped imports. Only native file dialogs supply external paths.
//! The queue holds stable opaque IDs even when an edit replaces the audio copy.
use crate::{
    app::{self, AppState},
    types::Track,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use lofty::{
    config::WriteOptions,
    file::FileType,
    picture::{Picture, PictureType},
    prelude::*,
    tag::Tag,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Cursor, Read},
    path::{Path, PathBuf},
};
use tauri::State;

type App<'a> = State<'a, Mutex<AppState>>;
static FILES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const LIMIT: usize = 8 * 1024 * 1024;

#[derive(Default, Serialize, Deserialize, Clone, Debug)]
pub struct Tags {
    title: String,
    artist: String,
    album: String,
    genre: String,
    year: Option<u32>,
    number: Option<u32>,
}

#[derive(Serialize, Deserialize)]
pub struct Entry {
    track: Track,
    tags: Tags,
    original: Tags,
    format: String,
    filename: String,
}

fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn directory(state: &App) -> Result<(PathBuf, u64), String> {
    let state = state.lock();
    if state.me_id.is_empty() {
        return Err("Sign in to open local files.".into());
    }
    Ok((
        state.library_dir().join("local-files"),
        state.account_generation,
    ))
}

fn read_entry(dir: &Path, id: &str) -> Option<Entry> {
    if !valid_id(id) {
        return None;
    }
    let entry: Entry =
        serde_json::from_slice(&fs::read(dir.join(format!("{id}.json"))).ok()?).ok()?;
    let file = &entry.filename;
    if !file.starts_with(&format!("{id}-"))
        || file.contains(['/', '\\', ':'])
        || !(file.ends_with(".mp3") || file.ends_with(".flac"))
        || !fs::symlink_metadata(dir.join(file)).ok()?.is_file()
    {
        return None;
    }
    Some(entry)
}

fn managed_id(uri: &str) -> Option<&str> {
    let (id, seconds) = uri.strip_prefix("spotify:local:::")?.split_once(':')?;
    (valid_id(id) && seconds.parse::<u32>().ok()? > 0).then_some(id)
}

pub(crate) fn is_import(track: &Track) -> bool {
    managed_id(&track.uri).is_some_and(|id| track.id.strip_prefix("local-") == Some(id))
}

fn lookup(dir: &Path, uri: &str) -> Option<PathBuf> {
    let id = managed_id(uri)?;
    let entry = read_entry(dir, id)?;
    (entry.track.uri == uri).then(|| dir.join(entry.filename))
}

pub fn resolve(account: &str, uri: &str) -> Option<PathBuf> {
    if account.is_empty() {
        return None;
    }
    lookup(
        &app::library_dir_for(&app::data_dir(), account).join("local-files"),
        uri,
    )
}

pub async fn cover(dir: &Path, key: &str) -> Option<Vec<u8>> {
    let id = key.strip_prefix("local-cover-")?;
    if !valid_id(id) {
        return None;
    }
    let data = tokio::fs::read(dir.join("local-files").join(format!("{id}.jpg")))
        .await
        .ok()?;
    data.starts_with(&[0xff, 0xd8, 0xff]).then_some(data)
}

fn err(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn decode_cover(bytes: &[u8]) -> Result<image::DynamicImage, String> {
    if bytes.len() > LIMIT {
        return Err("Choose a cover under 8 MB.".into());
    }
    let format = image::guess_format(bytes).map_err(err)?;
    if !matches!(format, image::ImageFormat::Png | image::ImageFormat::Jpeg) {
        return Err("Choose a JPEG or PNG cover.".into());
    }
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(6000);
    limits.max_image_height = Some(6000);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().map_err(err)
}

fn thumbnail(dir: &Path, bytes: &[u8]) -> Result<String, String> {
    let image = decode_cover(bytes)?.thumbnail(512, 512).to_rgb8();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 88)
        .encode_image(&image)
        .map_err(err)?;
    let hash = format!("{:x}", Sha256::digest(&jpeg));
    renderer_engine::atomic::write_bytes_atomic(&dir.join(format!("{hash}.jpg")), &jpeg, false)
        .map_err(err)?;
    Ok(format!("local-cover-{hash}"))
}

fn inspect(dir: &Path, path: &Path, id: &str, fallback: &str) -> Result<Entry, String> {
    let audio = lofty::read_from_path(path).map_err(err)?;
    let format = match audio.file_type() {
        FileType::Mpeg => "mp3",
        FileType::Flac => "flac",
        _ => return Err("Only MP3 and FLAC are supported.".into()),
    };
    let p = audio.properties();
    if p.sample_rate() != Some(44100) || p.channels() != Some(2) {
        return Err("The built-in player needs 44.1 kHz stereo audio.".into());
    }
    let duration_ms = u32::try_from(p.duration().as_millis()).map_err(err)?;
    if duration_ms == 0 {
        return Err("Cannot read the track length.".into());
    }
    renderer_engine::check_local_audio(path, format)?;
    let mut tags = Tags::default();
    let mut cover_url = String::new();
    if let Some(tag) = audio.primary_tag().or_else(|| audio.first_tag()) {
        tags = Tags {
            title: tag.title().unwrap_or_default().trim().into(),
            artist: tag.artist().unwrap_or_default().trim().into(),
            album: tag.album().unwrap_or_default().trim().into(),
            genre: tag.genre().unwrap_or_default().trim().into(),
            year: tag.year(),
            number: tag.track(),
        };
        if let Some(pic) = tag
            .get_picture_type(PictureType::CoverFront)
            .or_else(|| tag.pictures().first())
        {
            cover_url = thumbnail(dir, pic.data()).unwrap_or_default();
        }
    }
    if tags.title.is_empty() {
        tags.title = fallback.to_owned();
    }
    let track = Track {
        id: format!("local-{id}"),
        uri: format!("spotify:local:::{id}:{}", (duration_ms / 1000).max(1)),
        name: tags.title.clone(),
        artist_names: vec![tags.artist.clone()],
        album_name: tags.album.clone(),
        cover_url,
        duration_ms,
        ..Track::default()
    };
    Ok(Entry {
        track,
        original: tags.clone(),
        tags,
        format: format.into(),
        filename: String::new(),
    })
}

// The manifest is the commit point. Failed tag writes leave the previous copy playable.
fn publish(
    dir: &Path,
    id: &str,
    mut entry: Entry,
    file: tempfile::NamedTempFile,
) -> Result<(), String> {
    entry.filename = file
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    file.as_file().sync_all().map_err(err)?;
    let json = serde_json::to_vec(&entry).map_err(err)?;
    let path = file.into_temp_path().keep().map_err(err)?;
    if let Err(error) =
        renderer_engine::atomic::write_bytes_atomic(&dir.join(format!("{id}.json")), &json, true)
    {
        let _ = fs::remove_file(path);
        return Err(err(error));
    }
    Ok(())
}

fn copy_to_library(
    dir: &Path,
    source: &Path,
    id: &str,
    format: &str,
) -> Result<tempfile::NamedTempFile, String> {
    let mut file = tempfile::Builder::new()
        .prefix(&format!("{id}-"))
        .suffix(&format!(".{format}"))
        .tempfile_in(dir)
        .map_err(err)?;
    io::copy(&mut fs::File::open(source).map_err(err)?, &mut file).map_err(err)?;
    Ok(file)
}

fn import(dir: &Path, path: &Path) -> Result<bool, String> {
    let format = path
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !matches!(format.as_str(), "mp3" | "flac") || !path.is_file() {
        return Err("Choose an MP3 or FLAC file.".into());
    }
    fs::create_dir_all(dir).map_err(err)?;
    let mut hash = Sha256::new();
    let mut source = fs::File::open(path).map_err(err)?;
    let mut buf = vec![0; 65536];
    loop {
        let n = source.read(&mut buf).map_err(err)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    let id = format!("{:x}", hash.finalize());
    if read_entry(dir, &id).is_some() {
        return Ok(false);
    }
    let file = copy_to_library(dir, path, &id, &format)?;
    let name = path
        .file_stem()
        .and_then(|v| v.to_str())
        .unwrap_or("Untitled");
    let entry = inspect(dir, file.path(), &id, name)?;
    if format != entry.format {
        return Err("The extension does not match the audio.".into());
    }
    publish(dir, &id, entry, file)?;
    Ok(true)
}

fn edit(dir: &Path, id: &str, tags: Tags, cover: Option<String>) -> Result<(), String> {
    let old = read_entry(dir, id).ok_or("File missing. Import it again.")?;
    if tags.title.trim().is_empty()
        || [&tags.title, &tags.artist, &tags.album, &tags.genre]
            .iter()
            .any(|s| s.len() > 2048)
        || tags.year.is_some_and(|v| !(1..=9999).contains(&v))
        || tags.number.is_some_and(|v| !(1..=9999).contains(&v))
    {
        return Err("Check the title, year and track number.".into());
    }
    let path = dir.join(old.filename);
    let file = copy_to_library(dir, &path, id, &old.format)?;
    let mut audio = lofty::read_from_path(file.path()).map_err(err)?;
    if audio.primary_tag().is_none() {
        audio.insert_tag(Tag::new(audio.primary_tag_type()));
    }
    let tag = audio.primary_tag_mut().ok_or("No writable tags.")?;
    tag.set_title(tags.title.trim().into());
    tag.set_artist(tags.artist.trim().into());
    tag.set_album(tags.album.trim().into());
    tag.set_genre(tags.genre.trim().into());
    if let Some(year) = tags.year {
        tag.set_year(year);
    } else {
        tag.remove_year();
    }
    if let Some(number) = tags.number {
        tag.set_track(number);
    } else {
        tag.remove_track();
    }
    if let Some(data) = cover {
        // Some taggers store the front image as an untyped picture.
        if tag.get_picture_type(PictureType::CoverFront).is_none() && !tag.pictures().is_empty() {
            tag.remove_picture(0);
        }
        tag.remove_picture_type(PictureType::CoverFront);
        if !data.is_empty() {
            if data.len() > LIMIT * 4 / 3 + 4 {
                return Err("Cover too large.".into());
            }
            let bytes = STANDARD.decode(data).map_err(err)?;
            decode_cover(&bytes)?;
            let mut picture = Picture::from_reader(&mut Cursor::new(bytes)).map_err(err)?;
            picture.set_pic_type(PictureType::CoverFront);
            tag.push_picture(picture);
        }
    }
    audio
        .save_to_path(file.path(), WriteOptions::default())
        .map_err(err)?;
    let mut entry = inspect(dir, file.path(), id, &tags.title)?;
    entry.original = old.original;
    entry.track.uri = old.track.uri;
    publish(dir, id, entry, file)?;
    let _ = fs::remove_file(path);
    Ok(())
}

#[derive(Serialize)]
pub struct Library {
    entries: Vec<Entry>,
    references: Vec<(String, String, String)>,
    syncing: bool,
}

#[tauri::command]
pub async fn local_library(state: App<'_>, entries_only: Option<bool>) -> Result<Library, String> {
    let (dir, generation) = directory(&state)?;
    let (memberships, names, syncing) = if entries_only == Some(true) {
        (Vec::new(), std::collections::HashMap::new(), false)
    } else {
        let guard = state.lock();
        (
            guard.memberships.clone(),
            guard
                .playlists
                .iter()
                .filter(|p| app::playlist_qualifies(p, &guard.me_id))
                .map(|p| (p.id.clone(), p.name.clone()))
                .collect::<std::collections::HashMap<_, _>>(),
            guard.membership_fetching,
        )
    };
    let result = tokio::task::spawn_blocking(move || {
        let mut references = Vec::new();
        for list in memberships {
            if let Some(name) = names.get(&list.id) {
                for uri in list.uris.iter().filter(|s| s.starts_with("spotify:local:")) {
                    references.push((uri.clone(), list.id.clone(), name.clone()));
                }
            }
        }
        let mut entries = Vec::new();
        if dir.exists() {
            for item in fs::read_dir(&dir).map_err(err)? {
                let item = item.map_err(err)?;
                if let Some(entry) = item
                    .file_name()
                    .to_str()
                    .and_then(|s| s.strip_suffix(".json"))
                    .and_then(|id| read_entry(&dir, id))
                {
                    entries.push(entry);
                }
            }
        }
        Ok::<_, String>(Library {
            entries,
            references,
            syncing,
        })
    })
    .await
    .map_err(err)??;
    state.lock().check_account_generation(generation)?;
    Ok(result)
}

#[derive(Default, Serialize)]
pub struct Imported {
    added: usize,
    duplicates: usize,
    errors: Vec<String>,
}

#[tauri::command]
pub async fn import_local_files(state: App<'_>) -> Result<Imported, String> {
    let (dir, generation) = directory(&state)?;
    #[cfg(any(windows, target_os = "macos"))]
    let paths = rfd::AsyncFileDialog::new()
        .add_filter("Audio", &["mp3", "flac"])
        .pick_files()
        .await
        .unwrap_or_default();
    #[cfg(not(any(windows, target_os = "macos")))]
    let paths: Vec<PathBuf> = return Err("File picker unavailable.".into());
    let _lock = FILES.lock().await;
    state.lock().check_account_generation(generation)?;
    let result = tokio::task::spawn_blocking(move || {
        let mut result = Imported::default();
        for path in paths {
            #[cfg(any(windows, target_os = "macos"))]
            let path = path.path();
            match import(&dir, path.as_ref()) {
                Ok(true) => result.added += 1,
                Ok(false) => result.duplicates += 1,
                Err(message) => result.errors.push(format!(
                    "{} — {message}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                )),
            }
        }
        result
    })
    .await
    .map_err(err)?;
    state.lock().check_account_generation(generation)?;
    Ok(result)
}

#[tauri::command]
pub async fn save_local_tags(
    state: App<'_>,
    id: String,
    tags: Tags,
    cover: Option<String>,
) -> Result<(), String> {
    let (dir, generation) = directory(&state)?;
    let _lock = FILES.lock().await;
    state.lock().check_account_generation(generation)?;
    tokio::task::spawn_blocking(move || edit(&dir, &id, tags, cover))
        .await
        .map_err(err)??;
    state.lock().check_account_generation(generation)
}

#[tauri::command]
pub async fn export_local_file(state: App<'_>, id: String) -> Result<bool, String> {
    let (dir, generation) = directory(&state)?;
    let (source, format) = tokio::task::spawn_blocking(move || {
        read_entry(&dir, &id).map(|e| (dir.join(e.filename), e.format))
    })
    .await
    .map_err(err)?
    .ok_or("File missing.")?;
    #[cfg(any(windows, target_os = "macos"))]
    {
        let Some(dest) = rfd::AsyncFileDialog::new()
            .set_file_name(format!("Track.{format}"))
            .add_filter("Audio", &[&format])
            .save_file()
            .await
        else {
            return Ok(false);
        };
        state.lock().check_account_generation(generation)?;
        let mut input = tokio::fs::File::open(source).await.map_err(err)?;
        let mut output = tokio::fs::File::create_new(dest.path())
            .await
            .map_err(|_| "Choose a new, writable filename.")?;
        tokio::io::copy(&mut input, &mut output)
            .await
            .map_err(err)?;
        output.sync_all().await.map_err(err)?;
        Ok(true)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    Err("File picker unavailable.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mp3_import_edit_cover_duplicate_and_playback_lookup() {
        let mut frame = vec![0; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
        round_trip("mp3", frame.repeat(100));
    }

    #[test]
    fn flac_import_edit_cover_duplicate_and_playback_lookup() {
        // 8192 stereo frames of 44.1 kHz digital silence, encoded with libFLAC.
        let audio = STANDARD.decode("ZkxhQwAAACIQABAAAAAOAAAOCsRC8AAAIAC7ffBOGwolcGV1J6fhCK4jhAAAKCAAAAByZWZlcmVuY2UgbGliRkxBQyAxLjQuMyAyMDIzMDYyMwAAAAD/+MkYAMIAAAAAAAC47v/4yRgBxQAAAAAAAC+b").unwrap();
        round_trip("flac", audio);
    }

    fn round_trip(format: &str, audio: Vec<u8>) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("library");
        let source = root.path().join(format!("Silence.{format}"));
        fs::write(&source, &audio).unwrap();
        let id = format!("{:x}", Sha256::digest(&audio));
        assert!(import(&dir, &source).unwrap());
        let initial = read_entry(&dir, &id).unwrap();
        assert!(is_import(&initial.track));
        assert_eq!(initial.tags.title, "Silence");
        let uri = initial.track.uri;
        let before = lookup(&dir, &uri).unwrap();
        assert!(lookup(&dir, "spotify:local:::../x:1").is_none());
        assert!(lookup(root.path(), &uri).is_none());
        let tags = Tags {
            title: "Nacht".into(),
            artist: "Künstler".into(),
            album: "EP".into(),
            genre: "Jazz".into(),
            year: Some(2026),
            number: Some(4),
        };
        assert!(edit(&dir, &id, tags.clone(), Some("invalid".into())).is_err());
        assert_eq!(lookup(&dir, &uri).unwrap(), before);
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(5, 5)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        edit(
            &dir,
            &id,
            tags.clone(),
            Some(STANDARD.encode(png.into_inner())),
        )
        .unwrap();
        assert!(!import(&dir, &source).unwrap());
        let after = lookup(&dir, &uri).unwrap();
        // Soloist's local output uses the same managed copy after tag edits.
        let mut decoder = rodio::Decoder::try_from(fs::File::open(&after).unwrap()).unwrap();
        rodio::Source::try_seek(&mut decoder, std::time::Duration::from_millis(10)).unwrap();
        assert!(decoder.next().is_some());
        drop(decoder);
        let result = inspect(&dir, &after, &id, "").unwrap();
        assert_eq!(result.tags.title, "Nacht");
        assert_eq!(result.tags.artist, "Künstler");
        assert_eq!(result.tags.year, Some(2026));
        assert_eq!(result.tags.number, Some(4));
        assert!(result.track.cover_url.starts_with("local-cover-"));
        assert_eq!(read_entry(&dir, &id).unwrap().original.title, "Silence");
        assert!(!before.exists());
        edit(&dir, &id, tags, Some(String::new())).unwrap();
        assert_eq!(read_entry(&dir, &id).unwrap().track.cover_url, "");
        assert_eq!(fs::read(&source).unwrap(), audio);
    }
}
