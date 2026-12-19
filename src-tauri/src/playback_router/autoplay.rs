//! Prefetch during the penultimate song and extend the canonical local queue
//! only when its last playable occurrence is active. No WebView timers.
use super::{Host, PlaybackRouter, Remap, AI_DJ_LOCAL_CONTEXT};
use crate::types::{PlaybackState, Track};
use renderer_engine::browse;
use std::time::Duration;
use tauri::AppHandle;
use tokio::sync::watch;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Source {
    Playlist(String),
    Radio(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Request {
    source: Source,
    account: String,
    rows: u64,
    order: u64,
    soloist: bool,
    prefetch: bool,
}

impl Request {
    fn from_state(state: &PlaybackState, soloist: bool) -> Option<Self> {
        if !state.ready
            || !state.playing
            || state.preview
            || state.repeat != "off"
            || !state.output_device_id.is_empty()
            || state.upcoming.len() > 1
            || state.context == AI_DJ_LOCAL_CONTEXT
            || state.username.is_empty()
        {
            return None;
        }
        let current = state.queue.get(state.current_index?)?;
        let source = if let Some(id) = state
            .queue_navigation
            .as_ref()
            .and_then(|nav| nav.playlist_id())
        {
            Source::Playlist(id.to_owned())
        } else if state.context.starts_with("recommendations:") && state.upcoming.is_empty() {
            Source::Radio(current.id.clone())
        } else {
            return None;
        };
        Some(Self {
            source,
            account: state.username.clone(),
            rows: state.queue_revision,
            order: state.order_revision,
            soloist,
            prefetch: !state.upcoming.is_empty(),
        })
    }

    fn same_page(&self, other: &Self) -> bool {
        self.account == other.account
            && self.source == other.source
            && self.rows == other.rows
            && self.soloist == other.soloist
    }
}

pub(super) struct Autoplay(watch::Sender<Option<Request>>);

impl Default for Autoplay {
    fn default() -> Self {
        Self(watch::Sender::new(None))
    }
}

impl PlaybackRouter {
    pub(crate) fn observe_autoplay(&self, state: &PlaybackState) {
        if crate::presentation::active() {
            return;
        }
        let next = Request::from_state(state, self.is_soloist_backend());
        self.autoplay.0.send_if_modified(|previous| {
            if *previous == next {
                return false;
            }
            *previous = next;
            true
        });
    }

    async fn recommendations(&self, request: &Request) -> Result<Vec<Track>, String> {
        let session = self.host.session().await?;
        if session.username() != request.account {
            return Ok(Vec::new());
        }
        match &request.source {
            Source::Playlist(id) => Ok(browse::playlist_recommendations_browse(&session, id)
                .await?
                .tracks),
            Source::Radio(seed) => Ok(browse::radio_browse(&session, seed).await?.tracks),
        }
    }

    pub(super) async fn watch_autoplay(&self, app: &AppHandle) {
        let mut pending = self.autoplay.0.subscribe();
        let mut prepared: Option<(Request, Vec<Track>)> = None;
        loop {
            let request = pending.borrow_and_update().clone();
            if let Some(request) = request {
                let ready = prepared.take().filter(|(old, _)| old.same_page(&request));
                let tracks = if let Some((_, tracks)) = ready {
                    tracks
                } else {
                    // A change of playlist or output cancels a stale read immediately.
                    tokio::select! {
                        _ = pending.changed() => continue,
                        result = tokio::time::timeout(Duration::from_secs(20), self.recommendations(&request)) => {
                            match result {
                                Ok(Ok(tracks)) => tracks,
                                _ => {
                                    crate::log::warn("Spotify playlist autoplay recommendations unavailable");
                                    Vec::new()
                                }
                            }
                        }
                    }
                };
                if !tracks.is_empty() {
                    if request.prefetch {
                        prepared = Some((request, tracks));
                    } else if self.extend_autoplay(app, &request, tracks).await.is_err() {
                        crate::log::warn("could not extend the local queue with recommendations");
                    }
                }
            } else {
                prepared = None;
            }
            if pending.changed().await.is_err() {
                break;
            }
        }
    }

    async fn extend_autoplay(
        &self,
        app: &AppHandle,
        request: &Request,
        tracks: Vec<Track>,
    ) -> Result<(), String> {
        // Never hold the playback operation lock during a network call.
        let _operation = self.core.operation.lock().await;
        if self.is_remote() || self.is_soloist_backend() != request.soloist {
            return Ok(());
        }
        let host = self.app_host(app);
        let state = if request.soloist {
            let Some(state) = self.snapshot() else {
                return Ok(());
            };
            state
        } else {
            host.local_state()
        };
        if Request::from_state(&state, request.soloist).as_ref() != Some(request) {
            return Ok(());
        }
        let added = self
            .host
            .append_recommendations(request.rows, request.order, tracks)
            .await?;
        if added && request.soloist {
            let view = host.engine(None).await?;
            if let Some(local) = self.core.soloist.lock().as_mut() {
                local.adopt_view(view, Remap::Keep);
            }
            self.core.publish_soloist(&host);
            self.core.changed.notify_one();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn playlist() -> PlaybackState {
        let nav = serde_json::from_value(serde_json::json!({
            "kind": {"playlist": {"id": "p", "ranks": [0, 0]}},
            "shuffle_pool": [], "history": []
        }))
        .unwrap();
        PlaybackState {
            ready: true,
            playing: true,
            username: "test".into(),
            current_index: Some(0),
            queue: vec![Track::default(), Track::default()].into(),
            context: "playlist:p".into(),
            queue_navigation: Some(Arc::new(nav)),
            queue_revision: 3,
            order_revision: 5,
            upcoming: vec![1].into(),
            ..Default::default()
        }
    }

    #[test]
    fn playlist_autoplay_prefetch_and_append_are_bound_to_one_queue() {
        let mut state = playlist();
        let prefetch = Request::from_state(&state, true).unwrap();
        assert_eq!(prefetch.source, Source::Playlist("p".into()));
        assert!(prefetch.prefetch);
        state.current_index = Some(1);
        state.upcoming = Arc::from([]);
        state.order_revision += 1;
        let last = Request::from_state(&state, true).unwrap();
        assert!(!last.prefetch);
        assert!(last.same_page(&prefetch));
        assert_ne!(last, prefetch);
        assert!(!last.same_page(&Request::from_state(&state, false).unwrap()));
        state.queue_revision += 1;
        assert!(!last.same_page(&Request::from_state(&state, true).unwrap()));
        state.queue_revision -= 1;
        state.username = "other".into();
        assert!(!last.same_page(&Request::from_state(&state, true).unwrap()));
    }

    #[test]
    fn playlist_autoplay_ignores_detours_previews_repeat_and_other_devices() {
        let mut state = playlist();
        for mode in ["context", "track"] {
            state.repeat = mode.into();
            assert!(Request::from_state(&state, false).is_none());
        }
        state.repeat = "off".into();
        state.playing = false;
        assert!(Request::from_state(&state, false).is_none());
        state.playing = true;
        state.preview = true;
        assert!(Request::from_state(&state, false).is_none());
        state.preview = false;
        state.output_device_id = "other".into();
        assert!(Request::from_state(&state, true).is_none());
        state.output_device_id.clear();
        state.queue_navigation = None;
        assert!(Request::from_state(&state, false).is_none());
        state.context = "recommendations:p".into();
        state.upcoming = Arc::from([]);
        Arc::make_mut(&mut state.queue)[0].id = "seed".into();
        assert_eq!(
            Request::from_state(&state, false).unwrap().source,
            Source::Radio("seed".into())
        );
    }
}
