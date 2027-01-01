//! One imported file at a time. The router owns the queue and the playback
//! clock. Keep the output stream and file handles on their own thread.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Sender},
    Arc,
};
use std::time::Duration;

use rodio::{Decoder, OutputStreamBuilder, Sink, Source};
use tokio::sync::{oneshot, Notify};

enum Signal {
    End,
    OutputError,
    Stop,
}

pub(crate) struct FilePlayback {
    sink: Arc<Sink>,
    stop: Sender<Signal>,
    ended: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
}

impl Drop for FilePlayback {
    fn drop(&mut self) {
        self.sink.stop();
        let _ = self.stop.send(Signal::Stop);
    }
}

impl FilePlayback {
    pub async fn open(
        account: String,
        uri: String,
        position_ms: u32,
        volume: u8,
        changed: Arc<Notify>,
    ) -> Result<Self, String> {
        Self::open_resolved(
            move || crate::local_files::resolve(&account, &uri),
            position_ms,
            volume,
            changed,
        )
        .await
    }

    async fn open_resolved(
        resolve: impl FnOnce() -> Option<std::path::PathBuf> + Send + 'static,
        position_ms: u32,
        volume: u8,
        changed: Arc<Notify>,
    ) -> Result<Self, String> {
        let (ready, result) = oneshot::channel();
        std::thread::Builder::new()
            .name("local-audio".into())
            .spawn(move || {
                let (tx, rx) = mpsc::channel();
                let prepare = || {
                    let path = resolve()
                        .ok_or("Local file is missing. Import it again on this computer.")?;
                    let file =
                        std::fs::File::open(path).map_err(|_| "Could not open the local file.")?;
                    let mut source =
                        Decoder::try_from(file).map_err(|_| "Could not decode the local file.")?;
                    if position_ms != 0 {
                        source
                            .try_seek(Duration::from_millis(position_ms.into()))
                            .map_err(|_| "Could not seek in the local file.")?;
                    }
                    let errors = tx.clone();
                    let mut stream = OutputStreamBuilder::from_default_device()
                        .map_err(|_| "No default audio output is available.")?
                        .with_error_callback(move |_| {
                            let _ = errors.send(Signal::OutputError);
                        })
                        .open_stream()
                        .map_err(|_| {
                            "Could not open the default audio output for local playback."
                        })?;
                    stream.log_on_drop(false);
                    let sink = Arc::new(Sink::connect_new(stream.mixer()));
                    sink.pause();
                    sink.set_volume(gain(volume));
                    sink.append(source);
                    let end = tx.clone();
                    sink.append(rodio::source::EmptyCallback::new(Box::new(move || {
                        let _ = end.send(Signal::End);
                    })));
                    Ok::<_, &str>((stream, sink))
                };
                let (_stream, sink) = match prepare() {
                    Ok(output) => output,
                    Err(error) => {
                        let _ = ready.send(Err(error.to_owned()));
                        return;
                    }
                };
                let ended = Arc::new(AtomicBool::new(false));
                let failed = Arc::new(AtomicBool::new(false));
                let file = Self {
                    sink,
                    stop: tx,
                    ended: ended.clone(),
                    failed: failed.clone(),
                };
                if ready.send(Ok(file)).is_err() {
                    return;
                }
                match rx.recv() {
                    Ok(Signal::End) => {}
                    Ok(Signal::OutputError) => failed.store(true, Ordering::Release),
                    _ => return,
                }
                ended.store(true, Ordering::Release);
                changed.notify_one();
            })
            .map_err(|error| error.to_string())?;
        result.await.map_err(|_| "Local audio could not start.")?
    }

    pub fn ended(&self) -> bool {
        self.ended.load(Ordering::Acquire)
    }
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }
    pub fn pause(&self) {
        self.sink.pause();
    }
    pub fn play(&self) {
        self.sink.play();
    }
    pub fn volume(&self, percent: u8) {
        self.sink.set_volume(gain(percent));
    }

    pub fn seek(
        &self,
        ms: u32,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send + 'static {
        let sink = self.sink.clone();
        async move {
            tokio::task::spawn_blocking(move || sink.try_seek(Duration::from_millis(ms.into())))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())
        }
    }

    #[cfg(test)]
    pub(super) fn silent() -> Self {
        Self {
            sink: Arc::new(Sink::new().0),
            stop: mpsc::channel().0,
            ended: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg(test)]
    pub(super) fn complete(&self) {
        self.ended.store(true, Ordering::Release);
    }
}

// Same cubic response as the built-in output.
fn gain(percent: u8) -> f32 {
    if percent == 0 {
        0.0
    } else {
        (0.1 + 0.9 * f32::from(percent.min(100)) / 100.0).powi(3)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires a default output device"]
    async fn native_local_file_pause_seek_and_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("silence.mp3");
        let mut frame = vec![0; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
        std::fs::write(&path, frame.repeat(100)).unwrap();
        let changed = Arc::new(Notify::new());
        let file = FilePlayback::open_resolved(move || Some(path), 100, 0, changed.clone())
            .await
            .unwrap();
        file.play();
        tokio::time::sleep(Duration::from_millis(150)).await;
        file.pause();
        file.seek(2000).await.unwrap();
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(!file.ended());
        file.play();
        tokio::time::timeout(Duration::from_secs(2), changed.notified())
            .await
            .unwrap();
        assert!(file.ended() && !file.failed());
    }
}
