//! Minimal mp3 player: one directory, three modes, no volume or seek.
//!
//! The sound device sits behind [`audio::AudioOutput`]. The HTTP layer only
//! sees [`Player`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};

mod audio;
mod queue;

use audio::{AudioFault, AudioOutput};
use queue::{advance, scan, ScanError, Track};

pub use queue::PlayMode;

const POLL_EVERY: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    Stopped,
    Playing,
    Paused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackError {
    DirUnreadable,
    NoTracks,
    AudioUnavailable,
    DecodeFailed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TrackView {
    pub index: usize,
    pub total: usize,
    pub name: String,
}

/// One row of `GET /player/tracks`. `index` is the position in the player's
/// own list; `name` is the same string [`TrackView::name`] uses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TrackListItem {
    pub index: usize,
    pub name: String,
}

/// Wire body of every player route that succeeds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlayerState {
    pub state: Transport,
    pub mode: PlayMode,
    pub dir: Option<String>,
    pub track: Option<TrackView>,
    pub error: Option<PlaybackError>,
}

#[derive(Debug)]
pub(crate) enum CommandError {
    NoLibrary,
    DirUnreadable(String),
    NoTracks,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PlayTrackError {
    NoLibrary,
    BadIndex,
}

#[derive(Deserialize, Serialize)]
struct Saved {
    dir: Option<String>,
    mode: PlayMode,
}

struct Model {
    transport: Transport,
    mode: PlayMode,
    dir: Option<String>,
    tracks: Vec<Track>,
    index: Option<usize>,
    error: Option<PlaybackError>,
}

impl Default for Model {
    fn default() -> Self {
        Self {
            transport: Transport::Stopped,
            mode: PlayMode::Sequential,
            dir: None,
            tracks: Vec::new(),
            index: None,
            error: None,
        }
    }
}

impl Model {
    fn view(&self) -> PlayerState {
        let track = self.index.and_then(|index| {
            let track = self.tracks.get(index)?;
            Some(TrackView {
                index,
                total: self.tracks.len(),
                name: track.name.clone(),
            })
        });
        PlayerState {
            state: self.transport,
            mode: self.mode,
            dir: self.dir.clone(),
            track,
            error: self.error,
        }
    }
}

struct Shared {
    model: Mutex<Model>,
    audio: Mutex<Box<dyn AudioOutput>>,
    persist: Option<PathBuf>,
}

/// Clone shares the same player. Restarting the process builds a new one
/// from `player.json` and always comes back `stopped`.
#[derive(Clone)]
pub struct Player {
    shared: Arc<Shared>,
}

impl Player {
    /// Production player. Unit tests get a fake device that does not open
    /// the sound card. The macOS binary gets rodio; other platforms report
    /// the device as unavailable.
    pub(crate) fn start(persist: Option<PathBuf>) -> Self {
        Self::with_output(persist, default_output(), true)
    }

    fn with_output(persist: Option<PathBuf>, output: Box<dyn AudioOutput>, poll: bool) -> Self {
        let mut model = Model::default();
        if let Some(path) = &persist {
            if let Some(saved) = load_saved(path) {
                model.mode = saved.mode;
                if let Some(dir) = saved.dir {
                    apply_dir(&mut model, &dir);
                }
            }
        }
        let player = Self {
            shared: Arc::new(Shared {
                model: Mutex::new(model),
                audio: Mutex::new(output),
                persist,
            }),
        };
        if poll {
            player.spawn_poller();
        }
        player
    }

    pub(crate) fn snapshot(&self) -> PlayerState {
        self.lock_model().view()
    }

    pub(crate) fn set_library(&self, dir: &str) -> Result<PlayerState, CommandError> {
        let tracks = match scan(Path::new(dir)) {
            Ok(tracks) => tracks,
            Err(ScanError::Unreadable(detail)) => {
                return Err(CommandError::DirUnreadable(detail));
            }
            Err(ScanError::NoTracks) => return Err(CommandError::NoTracks),
        };
        let mut model = self.lock_model();
        let mut audio = self.lock_audio();
        audio.stop();
        model.dir = Some(dir.to_owned());
        model.tracks = tracks;
        model.index = Some(0);
        model.transport = Transport::Stopped;
        model.error = None;
        self.save(&model);
        Ok(model.view())
    }

    pub(crate) fn set_mode(&self, mode: PlayMode) -> PlayerState {
        let mut model = self.lock_model();
        model.mode = mode;
        self.save(&model);
        model.view()
    }

    pub(crate) fn play(&self) -> Result<PlayerState, CommandError> {
        let mut model = self.lock_model();
        if model.dir.is_none() {
            return Err(CommandError::NoLibrary);
        }
        if model.tracks.is_empty() {
            model.transport = Transport::Stopped;
            if model.error.is_none() {
                model.error = Some(PlaybackError::NoTracks);
            }
            return Ok(model.view());
        }
        let mut audio = self.lock_audio();
        if model.transport == Transport::Paused {
            audio.resume();
            model.transport = Transport::Playing;
            model.error = None;
            return Ok(model.view());
        }
        if model.transport == Transport::Playing {
            return Ok(model.view());
        }
        let index = model.index.unwrap_or(0).min(model.tracks.len() - 1);
        start_index(&mut model, &mut audio, index);
        Ok(model.view())
    }

    /// Names in the same order as the internal list. No folder, or a folder
    /// that produced no rows, is an empty vec.
    pub(crate) fn tracks(&self) -> Vec<TrackListItem> {
        self.lock_model()
            .tracks
            .iter()
            .enumerate()
            .map(|(index, track)| TrackListItem {
                index,
                name: track.name.clone(),
            })
            .collect()
    }

    /// Start `index` now. Mode stays as it is, so the next button and
    /// auto-advance continue from this track under the current mode.
    pub(crate) fn play_track(&self, index: usize) -> Result<PlayerState, PlayTrackError> {
        let mut model = self.lock_model();
        if model.dir.is_none() {
            return Err(PlayTrackError::NoLibrary);
        }
        if index >= model.tracks.len() {
            return Err(PlayTrackError::BadIndex);
        }
        let mut audio = self.lock_audio();
        start_index(&mut model, &mut audio, index);
        Ok(model.view())
    }

    pub(crate) fn pause(&self) -> PlayerState {
        let mut model = self.lock_model();
        if model.transport == Transport::Playing {
            self.lock_audio().pause();
            model.transport = Transport::Paused;
        }
        model.view()
    }

    pub(crate) fn next(&self) -> PlayerState {
        let mut model = self.lock_model();
        if model.tracks.is_empty() {
            return model.view();
        }
        let index = model.index.unwrap_or(0);
        let next = advance(model.mode, index, model.tracks.len(), true);
        let mut audio = self.lock_audio();
        start_index(&mut model, &mut audio, next);
        model.view()
    }

    /// One poll of "did the current file end?". The background task calls
    /// this about every 500ms. Tests call it directly.
    pub(crate) fn poll(&self) {
        let mut model = self.lock_model();
        if model.transport != Transport::Playing || model.tracks.is_empty() {
            return;
        }
        let mut audio = self.lock_audio();
        if !audio.is_finished() {
            return;
        }
        let index = model.index.unwrap_or(0);
        let next = advance(model.mode, index, model.tracks.len(), false);
        start_index(&mut model, &mut audio, next);
    }

    fn spawn_poller(&self) {
        let player = self.clone();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!("sin90 player: no tokio runtime; tracks will not auto-advance");
            return;
        };
        runtime.spawn(async move {
            let mut ticker = tokio::time::interval(POLL_EVERY);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                player.poll();
            }
        });
    }

    fn save(&self, model: &Model) {
        let Some(path) = &self.shared.persist else {
            return;
        };
        let saved = Saved {
            dir: model.dir.clone(),
            mode: model.mode,
        };
        let Ok(bytes) = serde_json::to_vec(&saved) else {
            return;
        };
        if let Some(parent) = path.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                tracing::warn!(path = %path.display(), "sin90 player: cannot create data dir");
                return;
            }
        }
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, bytes).is_err() || std::fs::rename(&tmp, path).is_err() {
            tracing::warn!(path = %path.display(), "sin90 player: cannot write player.json");
        }
    }

    fn lock_model(&self) -> MutexGuard<'_, Model> {
        self.shared
            .model
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    fn lock_audio(&self) -> MutexGuard<'_, Box<dyn AudioOutput>> {
        self.shared
            .audio
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }
}

fn start_file(audio: &mut Box<dyn AudioOutput>, path: &Path) -> Result<(), AudioFault> {
    audio.open_device()?;
    audio.play_file(path)
}

/// Start one track the same way [`Player::play`] (from stopped) and
/// [`Player::next`] do: open the file, mark transport playing, clear any
/// previous error. Does not touch [`Model::mode`].
fn start_index(model: &mut Model, audio: &mut Box<dyn AudioOutput>, index: usize) {
    model.index = Some(index);
    let path = model.tracks[index].path.clone();
    match start_file(audio, &path) {
        Ok(()) => {
            model.transport = Transport::Playing;
            model.error = None;
        }
        Err(fault) => {
            model.transport = Transport::Stopped;
            model.error = Some(fault_error(fault));
        }
    }
}

fn fault_error(fault: AudioFault) -> PlaybackError {
    match fault {
        AudioFault::Unavailable => PlaybackError::AudioUnavailable,
        AudioFault::Decode => PlaybackError::DecodeFailed,
    }
}

fn load_saved(path: &Path) -> Option<Saved> {
    let bytes = std::fs::read(path).ok()?;
    match serde_json::from_slice(&bytes) {
        Ok(saved) => Some(saved),
        Err(err) => {
            tracing::warn!(%err, path = %path.display(), "sin90 player: ignoring player.json");
            None
        }
    }
}

fn apply_dir(model: &mut Model, dir: &str) {
    model.dir = Some(dir.to_owned());
    model.transport = Transport::Stopped;
    match scan(Path::new(dir)) {
        Ok(tracks) => {
            model.tracks = tracks;
            model.index = Some(0);
            model.error = None;
        }
        Err(ScanError::Unreadable(_)) => {
            model.tracks.clear();
            model.index = None;
            model.error = Some(PlaybackError::DirUnreadable);
        }
        Err(ScanError::NoTracks) => {
            model.tracks.clear();
            model.index = None;
            model.error = Some(PlaybackError::NoTracks);
        }
    }
}

#[cfg(test)]
fn default_output() -> Box<dyn AudioOutput> {
    Box::new(audio::FakeAudio::successful())
}

#[cfg(all(not(test), target_os = "macos"))]
fn default_output() -> Box<dyn AudioOutput> {
    Box::new(audio::RodioOutput::spawn())
}

#[cfg(all(not(test), not(target_os = "macos")))]
fn default_output() -> Box<dyn AudioOutput> {
    Box::new(audio::UnavailableOutput)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::audio::FakeAudio;

    fn touch_tree(root: &Path, names: &[&str]) {
        for name in names {
            let path = root.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, b"mp3").unwrap();
        }
    }

    fn temp_dir(prefix: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", crate::core::ulid()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn finishing_a_track_starts_the_next_one() {
        let root = temp_dir("sin90-auto");
        touch_tree(&root, &["a.mp3", "b.mp3", "c.mp3"]);
        let fake = FakeAudio::successful();
        let player = Player::with_output(None, Box::new(fake.clone()), false);
        player.set_library(root.to_str().unwrap()).unwrap();
        let playing = player.play().unwrap();
        assert_eq!(playing.state, Transport::Playing);
        assert_eq!(playing.track.unwrap().name, "a.mp3");

        fake.mark_finished();
        player.poll();
        let state = player.snapshot();
        assert_eq!(state.state, Transport::Playing);
        assert_eq!(state.track.unwrap().name, "b.mp3");

        fake.mark_finished();
        player.poll();
        assert_eq!(player.snapshot().track.unwrap().name, "c.mp3");

        fake.mark_finished();
        player.poll();
        assert_eq!(player.snapshot().track.unwrap().name, "a.mp3");

        player.set_mode(PlayMode::RepeatOne);
        fake.mark_finished();
        player.poll();
        let again = player.snapshot();
        assert_eq!(again.track.unwrap().name, "a.mp3");
        assert_eq!(again.state, Transport::Playing);

        player.set_mode(PlayMode::Shuffle);
        // Two-track library: shuffle's only legal choice is the other file.
        let two = temp_dir("sin90-shuffle");
        touch_tree(&two, &["a.mp3", "b.mp3"]);
        let fake = FakeAudio::successful();
        let player = Player::with_output(None, Box::new(fake.clone()), false);
        player.set_library(two.to_str().unwrap()).unwrap();
        player.set_mode(PlayMode::Shuffle);
        player.play().unwrap();
        fake.mark_finished();
        player.poll();
        assert_eq!(player.snapshot().track.unwrap().name, "b.mp3");
        fake.mark_finished();
        player.poll();
        assert_eq!(player.snapshot().track.unwrap().name, "a.mp3");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&two);
    }

    #[test]
    fn a_closed_device_stops_instead_of_panicking() {
        let root = temp_dir("sin90-nodev");
        touch_tree(&root, &["a.mp3"]);
        let player = Player::with_output(None, Box::new(FakeAudio::device_unavailable()), false);
        player.set_library(root.to_str().unwrap()).unwrap();
        let state = player.play().unwrap();
        assert_eq!(state.state, Transport::Stopped);
        assert_eq!(state.error, Some(PlaybackError::AudioUnavailable));

        let player = Player::with_output(None, Box::new(FakeAudio::decode_fails()), false);
        player.set_library(root.to_str().unwrap()).unwrap();
        let state = player.play().unwrap();
        assert_eq!(state.state, Transport::Stopped);
        assert_eq!(state.error, Some(PlaybackError::DecodeFailed));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn directory_and_mode_survive_a_new_player() {
        let root = temp_dir("sin90-persist");
        let data = temp_dir("sin90-persist-data");
        touch_tree(&root, &["a.mp3"]);
        let file = data.join("player.json");
        let dir = root.to_str().unwrap().to_owned();
        let player =
            Player::with_output(Some(file.clone()), Box::new(FakeAudio::successful()), false);
        player.set_library(&dir).unwrap();
        player.set_mode(PlayMode::RepeatOne);
        drop(player);

        let restored = Player::with_output(Some(file), Box::new(FakeAudio::successful()), false);
        let state = restored.snapshot();
        assert_eq!(state.state, Transport::Stopped);
        assert_eq!(state.mode, PlayMode::RepeatOne);
        assert_eq!(state.dir.as_deref(), Some(dir.as_str()));
        assert_eq!(state.track.unwrap().name, "a.mp3");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn tracks_follow_the_internal_list_and_are_empty_without_a_library() {
        let player = Player::with_output(None, Box::new(FakeAudio::successful()), false);
        assert!(player.tracks().is_empty());

        let root = temp_dir("sin90-list");
        touch_tree(&root, &["b.mp3", "a.mp3", "nested/c.mp3"]);
        player.set_library(root.to_str().unwrap()).unwrap();
        let listed = player.tracks();
        assert_eq!(
            listed,
            vec![
                TrackListItem {
                    index: 0,
                    name: "a.mp3".into(),
                },
                TrackListItem {
                    index: 1,
                    name: "b.mp3".into(),
                },
                TrackListItem {
                    index: 2,
                    name: "c.mp3".into(),
                },
            ]
        );
        let playing = player.play().unwrap();
        assert_eq!(playing.track.unwrap().name, listed[0].name);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn play_track_starts_that_index_and_keeps_the_mode() {
        let root = temp_dir("sin90-pick");
        touch_tree(&root, &["a.mp3", "b.mp3", "c.mp3"]);
        let fake = FakeAudio::successful();
        let player = Player::with_output(None, Box::new(fake.clone()), false);
        player.set_library(root.to_str().unwrap()).unwrap();
        player.set_mode(PlayMode::RepeatOne);

        let state = player.play_track(1).unwrap();
        assert_eq!(state.state, Transport::Playing);
        assert_eq!(state.mode, PlayMode::RepeatOne);
        assert_eq!(state.error, None);
        let track = state.track.unwrap();
        assert_eq!(track.index, 1);
        assert_eq!(track.name, "b.mp3");

        fake.mark_finished();
        player.poll();
        assert_eq!(player.snapshot().track.unwrap().name, "b.mp3");

        let jumped = player.next();
        assert_eq!(jumped.mode, PlayMode::RepeatOne);
        assert_eq!(jumped.state, Transport::Playing);
        assert_eq!(jumped.track.unwrap().name, "c.mp3");

        player.set_mode(PlayMode::Sequential);
        player.play_track(0).unwrap();
        fake.mark_finished();
        player.poll();
        assert_eq!(player.snapshot().track.unwrap().name, "b.mp3");

        assert_eq!(player.play_track(3), Err(PlayTrackError::BadIndex));
        assert_eq!(player.snapshot().track.unwrap().name, "b.mp3");
        assert_eq!(player.snapshot().mode, PlayMode::Sequential);

        let bare = Player::with_output(None, Box::new(FakeAudio::successful()), false);
        assert_eq!(bare.play_track(0), Err(PlayTrackError::NoLibrary));
        assert!(bare.tracks().is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }
}
