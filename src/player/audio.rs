//! Sound-device boundary. Production talks to rodio on a private thread.
//! Tests use [`FakeAudio`] and never open a device.

use std::path::Path;

pub(super) enum AudioFault {
    Unavailable,
    Decode,
}

/// Open a device, play one file, pause, resume, stop, and ask whether the
/// current file has finished. Implementors are `Send` so the player can keep
/// them on the async runtime. The rodio device handle is not.
pub(super) trait AudioOutput: Send {
    fn open_device(&mut self) -> Result<(), AudioFault>;
    fn play_file(&mut self, path: &Path) -> Result<(), AudioFault>;
    fn pause(&mut self);
    fn resume(&mut self);
    fn stop(&mut self);
    fn is_finished(&self) -> bool;
}

#[cfg(test)]
#[derive(Clone)]
pub(super) struct FakeAudio {
    inner: std::sync::Arc<std::sync::Mutex<FakeState>>,
}

#[cfg(test)]
struct FakeState {
    fail_open: bool,
    fail_decode: bool,
    opened: bool,
    playing: bool,
    paused: bool,
    finished: bool,
}

#[cfg(test)]
impl FakeAudio {
    fn new(fail_open: bool, fail_decode: bool) -> Self {
        Self {
            inner: std::sync::Arc::new(std::sync::Mutex::new(FakeState {
                fail_open,
                fail_decode,
                opened: false,
                playing: false,
                paused: false,
                finished: false,
            })),
        }
    }

    pub(super) fn successful() -> Self {
        Self::new(false, false)
    }

    pub(super) fn device_unavailable() -> Self {
        Self::new(true, false)
    }

    pub(super) fn decode_fails() -> Self {
        Self::new(false, true)
    }

    pub(super) fn mark_finished(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        if guard.playing && !guard.paused {
            guard.finished = true;
        }
    }
}

#[cfg(test)]
impl AudioOutput for FakeAudio {
    fn open_device(&mut self) -> Result<(), AudioFault> {
        let mut guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        if guard.fail_open {
            return Err(AudioFault::Unavailable);
        }
        guard.opened = true;
        Ok(())
    }

    fn play_file(&mut self, _path: &Path) -> Result<(), AudioFault> {
        let mut guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        if !guard.opened {
            if guard.fail_open {
                return Err(AudioFault::Unavailable);
            }
            guard.opened = true;
        }
        if guard.fail_decode {
            return Err(AudioFault::Decode);
        }
        guard.playing = true;
        guard.paused = false;
        guard.finished = false;
        Ok(())
    }

    fn pause(&mut self) {
        let mut guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        if guard.playing {
            guard.paused = true;
        }
    }

    fn resume(&mut self) {
        let mut guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        guard.paused = false;
    }

    fn stop(&mut self) {
        let mut guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        guard.playing = false;
        guard.paused = false;
        guard.finished = false;
    }

    fn is_finished(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .finished
    }
}

/// rodio's device handle (`MixerDeviceSink`, the 0.23 name of `OutputStream`)
/// is not `Send`. It stays on this thread. Callers only hold a channel.
#[cfg(not(test))]
pub(super) struct RodioOutput {
    tx: Option<std::sync::mpsc::Sender<Cmd>>,
}

#[cfg(not(test))]
enum Cmd {
    Open(std::sync::mpsc::Sender<Result<(), AudioFault>>),
    Play(
        std::path::PathBuf,
        std::sync::mpsc::Sender<Result<(), AudioFault>>,
    ),
    Pause,
    Resume,
    Stop,
    Finished(std::sync::mpsc::Sender<bool>),
}

#[cfg(not(test))]
struct Session {
    /// Kept alive for as long as playback should be possible. Dropping it
    /// closes the device. Never moved off this thread.
    sink: Option<rodio::MixerDeviceSink>,
    player: Option<rodio::Player>,
}

#[cfg(not(test))]
impl RodioOutput {
    pub(super) fn spawn() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        match std::thread::Builder::new()
            .name("sin90-player".into())
            .spawn(move || audio_thread(rx))
        {
            Ok(_) => Self { tx: Some(tx) },
            Err(err) => {
                tracing::warn!(%err, "sin90 player: failed to start audio thread");
                Self { tx: None }
            }
        }
    }

    fn rpc<T>(
        &self,
        make: impl FnOnce(std::sync::mpsc::Sender<T>) -> Cmd,
    ) -> Result<T, AudioFault> {
        let Some(tx) = &self.tx else {
            return Err(AudioFault::Unavailable);
        };
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        tx.send(make(reply_tx))
            .map_err(|_| AudioFault::Unavailable)?;
        reply_rx.recv().map_err(|_| AudioFault::Unavailable)
    }

    fn send(&self, cmd: Cmd) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(cmd);
        }
    }
}

#[cfg(not(test))]
impl AudioOutput for RodioOutput {
    fn open_device(&mut self) -> Result<(), AudioFault> {
        self.rpc(Cmd::Open)?
    }

    fn play_file(&mut self, path: &Path) -> Result<(), AudioFault> {
        let path = path.to_path_buf();
        self.rpc(move |reply| Cmd::Play(path, reply))?
    }

    fn pause(&mut self) {
        self.send(Cmd::Pause);
    }

    fn resume(&mut self) {
        self.send(Cmd::Resume);
    }

    fn stop(&mut self) {
        self.send(Cmd::Stop);
    }

    fn is_finished(&self) -> bool {
        // A dead audio thread counts as finished so the poller can stop
        // the transport instead of leaving it on `playing`.
        self.rpc(Cmd::Finished).unwrap_or(true)
    }
}

#[cfg(not(test))]
fn audio_thread(rx: std::sync::mpsc::Receiver<Cmd>) {
    let mut session = Session {
        sink: None,
        player: None,
    };
    while let Ok(cmd) = rx.recv() {
        match cmd {
            Cmd::Open(reply) => {
                let _ = reply.send(session.open());
            }
            Cmd::Play(path, reply) => {
                let _ = reply.send(session.play(&path));
            }
            Cmd::Pause => session.pause(),
            Cmd::Resume => session.resume(),
            Cmd::Stop => session.stop(),
            Cmd::Finished(reply) => {
                let _ = reply.send(session.finished());
            }
        }
    }
}

#[cfg(not(test))]
impl Session {
    fn open(&mut self) -> Result<(), AudioFault> {
        if self.player.is_some() {
            return Ok(());
        }
        match rodio::DeviceSinkBuilder::open_default_sink() {
            Ok(sink) => {
                let player = rodio::Player::connect_new(sink.mixer());
                self.sink = Some(sink);
                self.player = Some(player);
                Ok(())
            }
            Err(err) => {
                tracing::warn!(%err, "sin90 player: audio device unavailable");
                Err(AudioFault::Unavailable)
            }
        }
    }

    fn play(&mut self, path: &Path) -> Result<(), AudioFault> {
        self.open()?;
        let player = self.player.as_ref().ok_or(AudioFault::Unavailable)?;
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(err) => {
                tracing::warn!(%err, path = %path.display(), "sin90 player: cannot open file");
                return Err(AudioFault::Decode);
            }
        };
        let source = match rodio::Decoder::try_from(std::io::BufReader::new(file)) {
            Ok(source) => source,
            Err(err) => {
                tracing::warn!(%err, path = %path.display(), "sin90 player: mp3 decode failed");
                return Err(AudioFault::Decode);
            }
        };
        player.stop();
        player.append(source);
        player.play();
        Ok(())
    }

    fn pause(&mut self) {
        if let Some(player) = &self.player {
            player.pause();
        }
    }

    fn resume(&mut self) {
        if let Some(player) = &self.player {
            player.play();
        }
    }

    fn stop(&mut self) {
        if let Some(player) = &self.player {
            player.stop();
        }
    }

    fn finished(&self) -> bool {
        match &self.player {
            Some(player) => !player.is_paused() && player.empty(),
            None => false,
        }
    }
}
