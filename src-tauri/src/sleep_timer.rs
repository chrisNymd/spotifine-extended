//! One cancellable alarm for the signed-in account. No WebView timers are needed
//! for playback, even when the window is hidden in the tray.
use crate::{app::AppState, playback_router::PlaybackRouter};
use parking_lot::Mutex;
use serde::Serialize;
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::oneshot;

#[derive(Default, Debug)]
pub(crate) struct Timer {
    status: Status,
    stop: Option<oneshot::Sender<()>>,
}

#[derive(Default, Debug, Copy, Clone, Serialize)]
pub struct Status {
    revision: u64,
    deadline: Option<u64>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl Timer {
    pub(crate) fn cancel(&mut self) {
        self.status.revision = self.status.revision.wrapping_add(1);
        self.status.deadline = None;
        self.stop = None;
    }

    fn set(
        &mut self,
        minutes: Option<u32>,
        extend: bool,
    ) -> Result<Option<oneshot::Receiver<()>>, String> {
        let Some(minutes) = minutes else {
            self.cancel();
            return Ok(None);
        };
        let start = now();
        let base = if extend {
            self.status
                .deadline
                .filter(|end| *end > start)
                .ok_or("The timer has already ended.")?
        } else {
            start
        };
        let end = base + u64::from(minutes) * 60_000;
        if minutes == 0 || end - start > 24 * 60 * 60_000 {
            return Err("Choose 1 to 1440 minutes.".into());
        }
        self.cancel();
        let (stop, receiver) = oneshot::channel();
        self.stop = Some(stop);
        self.status.deadline = Some(end);
        Ok(Some(receiver))
    }

    pub(crate) fn take_due(&mut self, revision: u64) -> bool {
        if self.status.revision != revision || self.status.deadline.is_none() {
            return false;
        }
        self.cancel();
        true
    }
}

async fn wait_until(end: u64, mut stopped: oneshot::Receiver<()>) -> bool {
    loop {
        let left = end.saturating_sub(now());
        if left == 0 {
            return true;
        }
        // Some platforms stop the monotonic clock during suspend. Recheck wall
        // time at most 15 seconds after waking, without polling the player.
        tokio::select! {
            _ = &mut stopped => return false,
            _ = tokio::time::sleep(Duration::from_millis(left.min(15_000))) => {}
        }
    }
}

#[tauri::command]
pub fn get_sleep_timer(state: State<'_, Mutex<AppState>>) -> Status {
    state.lock().sleep_timer.status
}

#[tauri::command]
pub async fn set_sleep_timer(
    app: AppHandle,
    state: State<'_, Mutex<AppState>>,
    minutes: Option<u32>,
    extend: bool,
) -> Result<Status, String> {
    let (status, stop) = {
        let mut state = state.lock();
        if state.me_id.is_empty() {
            return Err("Sign in to set a sleep timer.".into());
        }
        let stop = state.sleep_timer.set(minutes, extend)?;
        (state.sleep_timer.status, stop)
    };
    if let (Some(stop), Some(end)) = (stop, status.deadline) {
        tauri::async_runtime::spawn(async move {
            if !wait_until(end, stop).await {
                return;
            }
            let router = app.state::<Arc<PlaybackRouter>>();
            if let Err(message) = router.pause_for_timer(&app, status.revision).await {
                let _ = app.emit("sleep-timer-error", message);
            }
            let current = get_sleep_timer(app.state());
            let _ = app.emit("sleep-timer-changed", current);
        });
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn cancellation_replacement_extension_and_one_shot_expiry() {
        let mut timer = Timer::default();
        assert!(timer.set(Some(0), false).is_err());
        assert!(timer.set(Some(1441), false).is_err());
        assert!(timer.set(Some(1), true).is_err());
        let first = timer.set(Some(10), false).unwrap().unwrap();
        let previous = timer.status;
        let second = timer.set(Some(5), true).unwrap().unwrap();
        assert_eq!(
            timer.status.deadline.unwrap(),
            previous.deadline.unwrap() + 300_000
        );
        assert!(!wait_until(previous.deadline.unwrap(), first).await);
        assert!(!timer.take_due(previous.revision));
        timer.set(None, false).unwrap();
        assert!(!wait_until(now() + 1000, second).await);
        let last = timer.set(Some(1440), false).unwrap().unwrap();
        let revision = timer.status.revision;
        assert!(wait_until(now() + 10, last).await);
        assert!(timer.take_due(revision));
        assert!(!timer.take_due(revision));
        assert!(timer.status.deadline.is_none());
    }
}
