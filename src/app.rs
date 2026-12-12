use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use winit::{
    application::ApplicationHandler,
    dpi::PhysicalPosition,
    event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow},
    keyboard::{KeyCode, PhysicalKey},
    window::{Window, WindowId},
};

use serde::{Deserialize, Serialize};

use crate::media::embedded_subtitle::{EmbeddedSubtitleService, SubtitleEvent, SubtitleTrack};
use crate::media::playback::PlaybackController;
use crate::media::subtitle::{SubtitleEncoding, SubtitleFile, read_subtitle};
use crate::media::thumb::{THUMB_MAX_H, THUMB_MAX_W, ThumbnailService};
use crate::media::types::{Command, PlaybackState, VideoFrame};
use crate::renderer::{AspectMode, Renderer, Rotation};
use crate::ui::{PLAYBACK_SPEEDS, PlayerUI, PlaylistAction, SubtitleColor, Theme};

/// In fullscreen, hide the bars after this long without mouse activity.
const UI_HIDE_DELAY: Duration = Duration::from_secs(3);
/// Seek step for the arrow keys (seconds).
const SEEK_STEP: f64 = 5.0;
/// Volume step for the up/down keys.
const VOLUME_STEP: f32 = 0.1;
/// How often to persist the resume-position state.
const STATE_SAVE_INTERVAL: Duration = Duration::from_secs(5);
/// How long an arrow key must be held before continuous seek repeats.
const SEEK_REPEAT_INTERVAL: Duration = Duration::from_millis(250);
/// Window/saved-state version key.
const STATE_MAX_RESUME: usize = 30;
const MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "webm", "mkv", "avi", "mov", "m4v", "mp3", "m4a", "aac", "flac", "wav", "ogg", "opus",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WindowState {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
enum PlaylistMode {
    #[default]
    Normal,
    RepeatAll,
    RepeatOne,
    Shuffle,
}

impl PlaylistMode {
    fn next(self) -> Self {
        match self {
            Self::Normal => Self::RepeatAll,
            Self::RepeatAll => Self::RepeatOne,
            Self::RepeatOne => Self::Shuffle,
            Self::Shuffle => Self::Normal,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Normal => "顺序",
            Self::RepeatAll => "列表循环",
            Self::RepeatOne => "单曲循环",
            Self::Shuffle => "随机",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PlayerState {
    resume: HashMap<String, f64>,
    volume: f32,
    #[serde(default = "default_volume")]
    last_volume: f32,
    speed: f64,
    is_360: bool,
    window: Option<WindowState>,
    #[serde(default)]
    playlist: Vec<String>,
    #[serde(default)]
    playlist_index: usize,
    #[serde(default)]
    playlist_mode: PlaylistMode,
    #[serde(default)]
    recent_files: Vec<String>,
    #[serde(default = "subtitles_enabled_by_default")]
    subtitles_enabled: bool,
    #[serde(default)]
    subtitle_encoding: SubtitleEncoding,
    #[serde(default)]
    night_mode: bool,
    #[serde(default)]
    equalizer: [f32; 5],
    #[serde(default)]
    subtitle_delay: f64,
    #[serde(default = "default_subtitle_size")]
    subtitle_size: f32,
    #[serde(default)]
    subtitle_color: SubtitleColor,
    #[serde(default = "default_subtitle_background")]
    subtitle_background: f32,
    #[serde(default)]
    subtitle_offset: f32,
    #[serde(default)]
    aspect_mode: AspectMode,
    #[serde(default)]
    theme: Theme,
}

fn subtitles_enabled_by_default() -> bool {
    true
}

fn default_volume() -> f32 {
    0.8
}

fn default_subtitle_size() -> f32 {
    22.0
}

fn default_subtitle_background() -> f32 {
    110.0 / 255.0
}

impl Default for PlayerState {
    fn default() -> Self {
        Self {
            resume: HashMap::new(),
            volume: default_volume(),
            last_volume: default_volume(),
            speed: 1.0,
            is_360: false,
            window: None,
            playlist: Vec::new(),
            playlist_index: 0,
            playlist_mode: PlaylistMode::Normal,
            recent_files: Vec::new(),
            subtitles_enabled: true,
            subtitle_encoding: SubtitleEncoding::Auto,
            night_mode: false,
            equalizer: [0.0; 5],
            subtitle_delay: 0.0,
            subtitle_size: default_subtitle_size(),
            subtitle_color: SubtitleColor::White,
            subtitle_background: default_subtitle_background(),
            subtitle_offset: 0.0,
            aspect_mode: AspectMode::Fit,
            theme: Theme::Dark,
        }
    }
}

struct StateWriter {
    sender: Option<mpsc::Sender<(PathBuf, String)>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl StateWriter {
    fn new() -> Self {
        let (sender, receiver) = mpsc::channel::<(PathBuf, String)>();
        let worker = std::thread::spawn(move || {
            while let Ok((path, json)) = receiver.recv() {
                if let Err(error) = std::fs::write(&path, json) {
                    tracing::error!("Failed to save player state {}: {error}", path.display());
                }
            }
        });
        Self {
            sender: Some(sender),
            worker: Some(worker),
        }
    }

    fn save(&self, path: PathBuf, json: String) {
        if let Some(sender) = &self.sender
            && let Err(error) = sender.send((path, json))
        {
            tracing::error!("Failed to queue player state: {error}");
        }
    }
}

impl Drop for StateWriter {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take()
            && let Err(error) = worker.join()
        {
            tracing::error!("Player state writer failed: {error:?}");
        }
    }
}

fn loop_target(range: Option<(f64, f64)>, position: f64, state: &PlaybackState) -> Option<f64> {
    let (start, end) = range?;
    if matches!(state, PlaybackState::Ended)
        || (matches!(state, PlaybackState::Playing) && position >= end)
    {
        Some(start)
    } else {
        None
    }
}

pub struct App {
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    ctl: PlaybackController,
    ui: Option<PlayerUI>,
    dragging: bool,
    last_cursor: Option<PhysicalPosition<f64>>,
    /// Any window event arrived since the last `about_to_wait` —
    /// forces a render even when paused (UI interaction must be drawn).
    input_seen: bool,
    /// Time of the last user input — drives fullscreen auto-hide.
    last_input: Instant,
    /// While fullscreen transition is in flight, keep polling and
    /// re-syncing the surface size every frame so the old window image
    /// never lingers as a fullscreen "window print".
    fullscreen_sync_until: Option<Instant>,
    /// Desired fullscreen state after the latest toggle; if the platform
    /// hasn't reached it yet, `sync_fullscreen_state` retries the request.
    fullscreen_pending: Option<bool>,
    /// When the fullscreen request was last (re)issued.
    last_fullscreen_retry: Option<Instant>,
    /// File to open once the window is ready.
    pending_file: Option<String>,
    /// Whether the OS cursor is currently visible.
    cursor_visible: bool,

    // ── Resume position + player settings (remembered across sessions) ──
    state: PlayerState,
    state_path: PathBuf,
    last_state_save: Instant,
    state_writer: StateWriter,
    resume_position: Option<f64>,

    // ── Playlist ────────────────────────────────────────────────
    playlist: Vec<String>,
    playlist_index: usize,
    playlist_mode: PlaylistMode,
    pending_playlist: Option<Vec<String>>,
    pending_open_notice: Option<String>,
    /// Guards the automatic "play next" transition so Ended is handled once.
    end_handled: bool,

    // ── Held-arrow continuous seek ─────────────────────────────
    arrow_left_held: bool,
    arrow_right_held: bool,
    last_seek_repeat: Option<Instant>,

    // ── Subtitle overlay ───────────────────────────────────────
    subtitles: Option<SubtitleFile>,
    subtitle_path: Option<PathBuf>,
    embedded_subtitles: SubtitleFile,
    subtitle_tracks: Vec<SubtitleTrack>,
    subtitle_track: Option<usize>,
    subtitle_service: EmbeddedSubtitleService,
    operation_error: Option<String>,
    notice: Option<(String, Instant)>,

    // ── Stutter diagnostics ─────────────────────────────────────
    /// Last `about_to_wait` time; a large gap while playing means the main
    /// thread was blocked (the classic "stutters every few seconds").
    last_render: Option<Instant>,
    /// Throttles diagnostic log spam.
    last_diag_log: Instant,
    /// Audio ring-underflow count seen at the last check.
    last_underruns: u64,

    // ── Screenshots ────────────────────────────────────────────
    shot_dir: PathBuf,

    // ── Seek-preview thumbnails ────────────────────────────────
    thumb_service: ThumbnailService,

    // ── One-shot error logging ─────────────────────────────────
    error_logged: bool,
}

impl App {
    pub fn new(initial_file: Option<String>) -> Self {
        Self {
            window: None,
            renderer: None,
            ctl: PlaybackController::new(),
            ui: None,
            dragging: false,
            last_cursor: None,
            input_seen: false,
            last_input: Instant::now(),
            fullscreen_sync_until: None,
            fullscreen_pending: None,
            last_fullscreen_retry: None,
            pending_file: initial_file,
            cursor_visible: true,
            state: PlayerState::default(),
            state_path: PathBuf::from("player_state.json"),
            last_state_save: Instant::now(),
            state_writer: StateWriter::new(),
            resume_position: None,
            playlist: Vec::new(),
            playlist_index: 0,
            playlist_mode: PlaylistMode::Normal,
            pending_playlist: None,
            pending_open_notice: None,
            end_handled: true,
            arrow_left_held: false,
            arrow_right_held: false,
            last_seek_repeat: None,
            subtitles: None,
            subtitle_path: None,
            embedded_subtitles: SubtitleFile::default(),
            subtitle_tracks: Vec::new(),
            subtitle_track: None,
            subtitle_service: EmbeddedSubtitleService::new(),
            operation_error: None,
            notice: None,
            last_render: None,
            last_diag_log: Instant::now(),
            last_underruns: 0,
            shot_dir: PathBuf::from("."),
            thumb_service: ThumbnailService::new(),
            error_logged: false,
        }
    }

    fn open_file(&mut self, path: &str) {
        self.begin_open(path, true);
    }

    fn begin_open(&mut self, path: &str, add_to_playlist: bool) -> bool {
        self.pending_playlist = None;
        self.pending_open_notice = None;
        if self.ctl.file_path().is_some_and(|current| current != path) {
            self.save_state();
        }
        self.operation_error = None;
        if let Err(e) = self.ctl.apply(Command::Open(path.into())) {
            tracing::error!("Open failed: {e}");
            self.operation_error = Some(format!("打开文件失败: {e}"));
            return false;
        }
        if let Some(renderer) = &mut self.renderer {
            renderer.clear_video_frame();
            renderer.rotation = Rotation::None;
        }
        self.pending_open_notice = Some(path.to_string());
        if add_to_playlist {
            self.add_to_playlist(path);
        }
        self.resume_position = self.state.resume.get(path).copied();
        // Auto-play to preserve the old UX (opening a file started playback).
        // Playback always starts at 0; the saved position is available via
        // the resume button in the transport bar.
        if let Err(error) = self.ctl.apply(Command::Play) {
            tracing::warn!("Failed to start playback: {error}");
            self.operation_error = Some(format!("开始播放失败: {error}"));
        }
        // Thumbnails belong to the previous file; drop them immediately.
        if let Some(ui) = &mut self.ui {
            ui.clear_thumbnails();
            ui.rotation = Rotation::None;
            ui.loop_start = None;
            ui.loop_end = None;
        }
        self.end_handled = false;
        self.load_subtitle_for(path);
        self.embedded_subtitles = SubtitleFile::default();
        self.subtitle_tracks.clear();
        self.subtitle_track = None;
        self.subtitle_service.probe(path.to_string());
        true
    }

    fn open_files(&mut self, paths: Vec<String>) {
        if paths.is_empty() {
            return;
        }
        self.end_handled = true;
        if self.begin_open(&paths[0], false) {
            self.pending_playlist = Some(paths);
        }
    }

    fn finish_open(&mut self) {
        match self.ctl.state() {
            PlaybackState::Ready
            | PlaybackState::Playing
            | PlaybackState::Paused
            | PlaybackState::Ended => {
                if let Some(paths) = self.pending_playlist.take() {
                    self.playlist = paths;
                    self.playlist_index = 0;
                }
                if let Some(path) = self.pending_open_notice.take() {
                    self.state.recent_files.retain(|entry| entry != &path);
                    self.state.recent_files.insert(0, path.clone());
                    self.state.recent_files.truncate(10);
                    let name = std::path::Path::new(&path)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or(path);
                    self.notice = Some((
                        format!("已打开: {name}"),
                        Instant::now() + Duration::from_secs(3),
                    ));
                }
            }
            PlaybackState::Error(_) | PlaybackState::Idle => {
                self.pending_playlist = None;
                self.pending_open_notice = None;
            }
            _ => {}
        }
    }

    fn add_to_playlist(&mut self, path: &str) {
        if self.playlist.is_empty() {
            self.playlist = vec![path.to_string()];
            self.playlist_index = 0;
        } else if let Some(index) = self.playlist.iter().position(|p| p == path) {
            self.playlist_index = index;
        } else {
            self.playlist.push(path.to_string());
            self.playlist_index = self.playlist.len() - 1;
        }
    }

    fn append_to_playlist(&mut self, paths: Vec<String>) {
        for path in paths {
            if !self.playlist.contains(&path) {
                self.playlist.push(path);
            }
        }
    }

    fn move_playlist_item(&mut self, from: usize, to: usize) {
        if from >= self.playlist.len() || to >= self.playlist.len() || from == to {
            return;
        }
        self.playlist.swap(from, to);
        if self.playlist_index == from {
            self.playlist_index = to;
        } else if self.playlist_index == to {
            self.playlist_index = from;
        }
    }

    fn remove_playlist_item(&mut self, index: usize) {
        if index >= self.playlist.len() {
            return;
        }
        let was_current = self.ctl.file_path() == Some(self.playlist[index].as_str());
        self.playlist.remove(index);
        if self.playlist.is_empty() {
            self.playlist_index = 0;
        } else if index < self.playlist_index {
            self.playlist_index -= 1;
        } else {
            self.playlist_index = self.playlist_index.min(self.playlist.len() - 1);
        }
        if was_current && !self.playlist.is_empty() {
            let next = self.playlist[self.playlist_index].clone();
            self.open_file(&next);
        }
    }

    fn play_next(&mut self) {
        if !self.playlist.is_empty()
            && !self
                .ctl
                .file_path()
                .is_some_and(|path| self.playlist.iter().any(|item| item == path))
        {
            let first = self.playlist[0].clone();
            self.open_file(&first);
            return;
        }
        if self.playlist.is_empty() || self.playlist_index + 1 >= self.playlist.len() {
            return;
        }
        self.playlist_index += 1;
        let next = self.playlist[self.playlist_index].clone();
        self.end_handled = true;
        self.open_file(&next);
    }

    fn play_prev(&mut self) {
        if self.playlist.is_empty() || self.playlist_index == 0 {
            return;
        }
        self.playlist_index -= 1;
        let prev = self.playlist[self.playlist_index].clone();
        self.end_handled = true;
        self.open_file(&prev);
    }

    fn cycle_playlist_mode(&mut self) {
        self.playlist_mode = self.playlist_mode.next();
        tracing::info!("playlist mode: {}", self.playlist_mode.label());
    }

    fn open_folder(&mut self, folder: &str) {
        let entries = match std::fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(error) => {
                let message = format!("无法打开文件夹 {folder}: {error}");
                tracing::warn!("{message}");
                self.operation_error = Some(message);
                return;
            }
        };
        let mut files = Vec::new();
        for entry in entries {
            let e = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    let message = format!("读取文件夹 {folder} 失败: {error}");
                    tracing::warn!("{message}");
                    self.operation_error = Some(message);
                    return;
                }
            };
            let path = e.path();
            if path.is_file()
                && path
                    .extension()
                    .and_then(|x| x.to_str())
                    .map(|x| MEDIA_EXTENSIONS.contains(&x.to_ascii_lowercase().as_str()))
                    .unwrap_or(false)
            {
                files.push(path.to_string_lossy().into_owned());
            }
        }
        files.sort();
        if files.is_empty() {
            let message = format!("文件夹中没有支持的视频: {folder}");
            tracing::warn!("{message}");
            self.operation_error = Some(message);
            return;
        }
        self.open_files(files);
    }

    /// Load an external subtitle file with the same stem as the
    /// video (e.g. `movie.mp4` -> `movie.srt`).  Missing file is not an
    /// error: the player simply runs without subtitles.
    fn load_subtitle_for(&mut self, video_path: &str) {
        let path = PathBuf::from(video_path);
        self.subtitles = None;
        self.subtitle_path = None;
        let mut first_error = None;
        for extension in ["srt", "ass", "vtt"] {
            let subtitle_path = path.with_extension(extension);
            let subtitles =
                match Self::decode_subtitle(&subtitle_path, self.state.subtitle_encoding) {
                    Ok(subtitles) => subtitles,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        tracing::warn!(
                            "Failed to read subtitle {}: {error}",
                            subtitle_path.display()
                        );
                        if first_error.is_none() {
                            first_error = Some((subtitle_path, error));
                        }
                        continue;
                    }
                };
            tracing::info!("Loaded subtitle file: {}", subtitle_path.display());
            self.subtitles = Some(subtitles);
            self.subtitle_path = Some(subtitle_path);
            return;
        }
        if let Some((path, error)) = first_error {
            self.operation_error = Some(format!("无法加载外挂字幕 {}: {error}", path.display()));
            self.subtitle_path = Some(path);
        }
    }

    fn decode_subtitle(
        path: &std::path::Path,
        encoding: SubtitleEncoding,
    ) -> std::io::Result<SubtitleFile> {
        let text = read_subtitle(path, encoding)?;
        let extension = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default();
        let subtitles = if extension.eq_ignore_ascii_case("ass") {
            SubtitleFile::parse_ass(&text)
        } else if extension.eq_ignore_ascii_case("vtt") {
            SubtitleFile::parse_vtt(&text)
        } else {
            SubtitleFile::parse(&text)
        };
        if subtitles.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "字幕文件没有可显示的内容",
            ));
        }
        Ok(subtitles)
    }

    fn open_subtitle(&mut self, path: &std::path::Path) {
        self.subtitle_path = Some(path.to_owned());
        match Self::decode_subtitle(path, self.state.subtitle_encoding) {
            Ok(subtitles) => {
                self.subtitles = Some(subtitles);
                if self.subtitle_track.take().is_some() {
                    self.subtitle_service.cancel();
                }
                self.operation_error = None;
                if let Some(ui) = &mut self.ui {
                    ui.subtitles_enabled = true;
                }
            }
            Err(error) => {
                let previous = if self.subtitles.is_some() {
                    "；保留之前加载的字幕"
                } else {
                    ""
                };
                let message = format!("无法读取字幕 {}: {error}{previous}", path.display());
                tracing::error!("{message}");
                self.operation_error = Some(message);
            }
        }
    }

    fn set_subtitle_encoding(&mut self, encoding: SubtitleEncoding) {
        self.state.subtitle_encoding = encoding;
        if let Some(path) = self.subtitle_path.clone() {
            self.open_subtitle(&path);
        }
    }

    fn select_subtitle_track(&mut self, track: Option<usize>) {
        self.subtitle_track = track;
        self.operation_error = None;
        self.embedded_subtitles = SubtitleFile::default();
        if let Some(index) = track
            && let Some(path) = self.ctl.file_path()
        {
            self.subtitle_service.decode(path.to_owned(), index);
        } else {
            self.subtitle_service.cancel();
        }
        if let Some(ui) = &mut self.ui {
            ui.subtitles_enabled = true;
        }
    }

    fn poll_subtitles(&mut self) {
        while let Some(event) = self.subtitle_service.poll() {
            self.input_seen = true;
            match event {
                SubtitleEvent::Tracks(tracks) => {
                    self.subtitle_tracks = tracks;
                    if self.subtitles.is_none()
                        && let Some(track) =
                            self.subtitle_tracks.iter().find(|track| track.supported)
                        && let Some(path) = self.ctl.file_path()
                    {
                        self.subtitle_track = Some(track.index);
                        self.subtitle_service.decode(path.to_owned(), track.index);
                    }
                }
                SubtitleEvent::Cue { start, end, text } => {
                    self.embedded_subtitles.push(start, end, text);
                }
                SubtitleEvent::Failed(error) => {
                    tracing::warn!("Embedded subtitle: {error}");
                    if self.subtitle_track.is_some() {
                        self.operation_error = Some(error);
                    }
                }
                SubtitleEvent::Complete => {}
            }
        }
    }

    /// While the left/right arrow key is held, keep seeking after a short
    /// repeat interval instead of only on the initial key press.
    fn maybe_repeat_seek(&mut self) {
        if !self.arrow_left_held && !self.arrow_right_held {
            self.last_seek_repeat = None;
            return;
        }
        if let Some(t) = self.last_seek_repeat
            && t.elapsed() < SEEK_REPEAT_INTERVAL
        {
            return;
        }
        self.last_seek_repeat = Some(Instant::now());
        let pos = if self.arrow_left_held {
            self.ctl.position() - SEEK_STEP
        } else {
            self.ctl.position() + SEEK_STEP
        };
        let _ = self.ctl.apply(Command::Seek(pos));
    }

    fn toggle_fullscreen(&mut self) {
        if let Some(w) = &self.window {
            // If a previous toggle hasn't been applied by the compositor
            // yet, base the new target on the PENDING state, not on
            // `w.fullscreen()` (which may still report the old state).
            let want_fullscreen = match self.fullscreen_pending {
                Some(desired) => !desired,
                None => w.fullscreen().is_none(),
            };
            if want_fullscreen {
                // Prefer the window's current monitor explicitly; some
                // compositors treat Borderless(None) as a no-op.
                w.set_fullscreen(Some(winit::window::Fullscreen::Borderless(
                    w.current_monitor(),
                )));
            } else {
                w.set_fullscreen(None);
            }
            // Remember the desired state so `sync_fullscreen_state` can
            // retry if the platform ignores/loses the first request, and
            // keep Polling for a short while until the OS applies it.
            self.fullscreen_pending = Some(want_fullscreen);
            self.last_fullscreen_retry = Some(Instant::now());
            w.request_redraw();
        }
        self.fullscreen_sync_until = Some(Instant::now() + Duration::from_millis(800));
        self.last_input = Instant::now();
    }

    /// Reconfigure the renderer to the window's actual current size.
    /// Called every frame; cheap when the size already matches.  This is
    /// what makes fullscreen transitions robust: even if the platform never
    /// sends a `Resized` event for `set_fullscreen`, the next frame still
    /// picks up the new size and clears/redraws at fullscreen dimensions.
    fn sync_renderer_size(&mut self) {
        if let (Some(w), Some(r)) = (&self.window, &mut self.renderer) {
            let s = w.inner_size();
            let new_size = (s.width.max(1), s.height.max(1));
            if r.size != new_size {
                r.resize(new_size.0, new_size.1);
                r.camera.dirty = true;
                r.update_camera_uniform();
            }
        }
    }

    /// If `set_fullscreen` was requested but the window hasn't reached the
    /// desired state yet (some WSLg/Wayland compositors apply the request
    /// late or drop it), re-issue the request a few times instead of
    /// leaving the window in a half-windowed "window print" state.
    fn sync_fullscreen_state(&mut self) {
        let Some(desired) = self.fullscreen_pending else {
            return;
        };
        let Some(w) = &self.window else {
            return;
        };
        let actual = w.fullscreen().is_some();
        if actual == desired {
            self.fullscreen_pending = None;
            self.last_fullscreen_retry = None;
            return;
        }
        let should_retry = self
            .last_fullscreen_retry
            .map(|t| t.elapsed() >= Duration::from_millis(250))
            .unwrap_or(true);
        if should_retry {
            tracing::debug!(
                "fullscreen state not reached (desired={desired}, actual={actual}); retrying"
            );
            if desired {
                w.set_fullscreen(Some(winit::window::Fullscreen::Borderless(
                    w.current_monitor(),
                )));
            } else {
                w.set_fullscreen(None);
            }
            self.last_fullscreen_retry = Some(Instant::now());
        }
    }

    fn screenshot(&mut self) {
        let ts = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            Ok(duration) => duration.as_nanos(),
            Err(error) => {
                let message = format!("获取截图时间失败: {error}");
                tracing::warn!("{message}");
                self.operation_error = Some(message);
                return;
            }
        };
        let path = self.shot_dir.join(format!("screenshot_{ts}.png"));
        let result = match &mut self.renderer {
            Some(renderer) => renderer.save_frame_png(&path),
            None => Err("播放器尚未准备好".into()),
        };
        match result {
            Ok(()) => {
                let message = format!("截图已保存: {}", path.display());
                tracing::info!("{message}");
                self.operation_error = None;
                self.notice = Some((message, Instant::now() + Duration::from_secs(3)));
            }
            Err(error) => {
                let message = format!("{error} ({})", path.display());
                tracing::warn!("{message}");
                self.notice = None;
                self.operation_error = Some(message);
            }
        }
    }

    fn load_state(&mut self) {
        let s = match std::fs::read_to_string(&self.state_path) {
            Ok(s) => s,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                tracing::error!(
                    "Failed to read player state {}: {error}",
                    self.state_path.display()
                );
                return;
            }
        };
        if let Ok(state) = serde_json::from_str::<PlayerState>(&s) {
            self.state = state;
            tracing::info!(
                "Loaded player state ({} resume positions)",
                self.state.resume.len()
            );
        } else if let Ok(map) = serde_json::from_str::<HashMap<String, f64>>(&s) {
            // Backwards compatibility: the previous format was a plain map
            // of path -> position.
            self.state = PlayerState {
                resume: map,
                ..Default::default()
            };
            tracing::info!(
                "Loaded legacy player state ({} resume positions)",
                self.state.resume.len()
            );
        } else {
            tracing::error!("Invalid player state in {}", self.state_path.display());
        }
    }

    /// Persist playback position, volume, speed, 360 mode and window
    /// bounds so the next session can restore them.
    fn save_state(&mut self) {
        if let Some(path) = self.ctl.file_path().map(|s| s.to_string()) {
            let pos = self.ctl.position();
            let dur = self.ctl.duration();
            if pos > 5.0 && dur > 10.0 && pos < dur - 5.0 {
                self.state.resume.insert(path.clone(), pos);
                if self.state.resume.len() > STATE_MAX_RESUME {
                    let cur = self.state.resume.remove(&path);
                    self.state.resume.clear();
                    if let Some(v) = cur {
                        self.state.resume.insert(path, v);
                    }
                }
            } else if matches!(self.ctl.state(), PlaybackState::Ended) {
                self.state.resume.remove(&path);
            }
        }
        self.state.volume = self.ctl.volume();
        self.state.speed = self.ctl.speed();
        self.state.is_360 = self.renderer.as_ref().map(|r| r.is_360).unwrap_or(false);
        if let Some(renderer) = &self.renderer {
            self.state.aspect_mode = renderer.aspect_mode;
        }
        self.state.playlist.clone_from(&self.playlist);
        self.state.playlist_index = self.playlist_index;
        self.state.playlist_mode = self.playlist_mode;
        self.state.night_mode = self.ctl.night_mode();
        self.state.equalizer = self.ctl.equalizer();
        if let Some(ui) = &self.ui {
            self.state.subtitles_enabled = ui.subtitles_enabled;
            self.state.subtitle_delay = ui.subtitle_delay;
            self.state.subtitle_size = ui.subtitle_size;
            self.state.subtitle_color = ui.subtitle_color;
            self.state.subtitle_background = ui.subtitle_background;
            self.state.subtitle_offset = ui.subtitle_offset;
            self.state.last_volume = ui.last_audible_volume();
            self.state.theme = ui.theme;
        }
        if let Some(w) = &self.window
            && let Ok(pos) = w.outer_position()
        {
            let size = w.inner_size();
            self.state.window = Some(WindowState {
                x: pos.x,
                y: pos.y,
                width: size.width.max(1),
                height: size.height.max(1),
            });
        }

        match serde_json::to_string(&self.state) {
            Ok(json) => self.state_writer.save(self.state_path.clone(), json),
            Err(error) => tracing::error!("Failed to serialize player state: {error}"),
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        // Paths live next to the executable.  Load state BEFORE creating
        // the window so saved size/position can be restored.
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()));
        self.state_path = exe_dir
            .as_ref()
            .map(|d| d.join("player_state.json"))
            .unwrap_or_else(|| PathBuf::from("player_state.json"));
        self.shot_dir = exe_dir.unwrap_or_else(|| PathBuf::from("."));
        self.load_state();
        self.playlist.clone_from(&self.state.playlist);
        self.playlist_index = self
            .state
            .playlist_index
            .min(self.playlist.len().saturating_sub(1));
        self.playlist_mode = self.state.playlist_mode;

        // Window title from the command-line file.  Set at CREATION: a
        // runtime set_title is flaky on WSLg/X11 (the property change
        // occasionally kills the X connection and the event loop).
        let title = self
            .pending_file
            .as_deref()
            .and_then(|p| std::path::Path::new(p).file_name())
            .map(|n| format!("{} — Omniview", n.to_string_lossy()))
            .unwrap_or_else(|| "Omniview".to_string());
        let mut attrs = Window::default_attributes().with_title(title);
        if let Some(ws) = &self.state.window {
            attrs = attrs
                .with_inner_size(winit::dpi::PhysicalSize::new(
                    ws.width.max(1),
                    ws.height.max(1),
                ))
                .with_position(winit::dpi::Position::Physical(PhysicalPosition::new(
                    ws.x, ws.y,
                )));
        } else {
            attrs = attrs.with_inner_size(winit::dpi::LogicalSize::new(1280.0, 720.0));
        }

        let window = Arc::new(event_loop.create_window(attrs).unwrap());
        let renderer = pollster::block_on(Renderer::new(window.clone()));
        let ui = PlayerUI::new(&renderer.egui_ctx());
        self.window = Some(window);
        self.renderer = Some(renderer);
        self.ui = Some(ui);

        // Restore saved player settings.
        let saved_volume = self.state.volume.clamp(0.0, 1.0);
        let saved_speed = if self.state.speed > 0.0 {
            self.state.speed
        } else {
            1.0
        };
        let _ = self.ctl.apply(Command::SetVolume(saved_volume));
        let _ = self.ctl.apply(Command::SetSpeed(saved_speed));
        let _ = self.ctl.apply(Command::SetNightMode(self.state.night_mode));
        if let Err(error) = self.ctl.apply(Command::SetEqualizer(self.state.equalizer)) {
            tracing::warn!("Failed to restore equalizer: {error}");
            self.operation_error = Some(format!("恢复均衡器设置失败: {error}"));
        }
        if let Some(ref mut ui) = self.ui {
            ui.set_volume(saved_volume);
            ui.set_theme(self.state.theme);
            if saved_volume <= 0.001 {
                ui.set_last_audible_volume(self.state.last_volume);
            }
            ui.speed = saved_speed;
            ui.is_360 = self.state.is_360;
            ui.aspect_mode = self.state.aspect_mode;
            ui.subtitles_enabled = self.state.subtitles_enabled;
            ui.subtitle_encoding = self.state.subtitle_encoding;
            ui.night_mode = self.state.night_mode;
            ui.equalizer = self.ctl.equalizer();
            ui.subtitle_delay = self.state.subtitle_delay.clamp(-30.0, 30.0);
            ui.subtitle_size = self.state.subtitle_size.clamp(12.0, 48.0);
            ui.subtitle_color = self.state.subtitle_color;
            ui.subtitle_background = self.state.subtitle_background.clamp(0.0, 1.0);
            ui.subtitle_offset = self.state.subtitle_offset.clamp(0.0, 200.0);
        }

        // Open file from command line if provided
        if let Some(ref path) = self.pending_file.take() {
            self.open_file(path);
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        self.input_seen = true;
        self.last_input = Instant::now();

        // ── Lifecycle ──────────────────────────────────────────
        if matches!(&event, WindowEvent::CloseRequested) {
            self.save_state();
            event_loop.exit();
            return;
        }

        // ── Resize ─────────────────────────────────────────────
        if let WindowEvent::Resized(s) = &event
            && let Some(r) = &mut self.renderer
        {
            r.resize(s.width, s.height);
            // Aspect ratio changed — force a uniform refresh.
            r.camera.dirty = true;
            r.update_camera_uniform();
        }

        let pointer_over_ui = self
            .ui
            .as_ref()
            .is_some_and(|ui| ui.ui_visible && ui.ctx.is_pointer_over_area());

        // ── Mouse input ────────────────────────────────────────
        if let WindowEvent::MouseInput {
            state,
            button: MouseButton::Left,
            ..
        } = &event
        {
            self.dragging = *state == ElementState::Pressed && !pointer_over_ui;
            if !self.dragging {
                self.last_cursor = None;
            }
        }

        // ── Cursor movement BEFORE egui ────────────────────────
        if let WindowEvent::CursorMoved { position, .. } = &event {
            if self.dragging
                && let Some(r) = &mut self.renderer
                && r.is_360
            {
                let dx = position.x - self.last_cursor.map(|p| p.x).unwrap_or(position.x);
                let dy = position.y - self.last_cursor.map(|p| p.y).unwrap_or(position.y);
                r.camera.handle_mouse(dx, dy, r.size.0 as f64);
                r.update_camera_uniform();
            }
            self.last_cursor = Some(*position);
        }

        // ── Mouse wheel = zoom (360 mode) ──────────────────────
        if let WindowEvent::MouseWheel { delta, .. } = &event
            && !pointer_over_ui
            && let Some(r) = &mut self.renderer
            && r.is_360
        {
            let d = match delta {
                MouseScrollDelta::LineDelta(_, y) => *y,
                MouseScrollDelta::PixelDelta(p) => p.y as f32 / 50.0,
            };
            r.camera.handle_scroll(d);
            r.update_camera_uniform();
        }

        // ── Drag & drop a video file onto the window ───────────
        if let WindowEvent::DroppedFile(p) = &event
            && let Some(s) = p.to_str()
        {
            self.open_file(s);
        }

        // ── egui input ─────────────────────────────────────────
        let consumed = if let (Some(w), Some(r)) = (&self.window, &mut self.renderer) {
            r.egui_state.on_window_event(w, &event).consumed
        } else {
            false
        };

        if consumed {
            return;
        }

        // ── Keyboard shortcuts ─────────────────────────────────
        if let WindowEvent::KeyboardInput {
            event:
                KeyEvent {
                    physical_key: PhysicalKey::Code(kc),
                    state,
                    ..
                },
            ..
        } = event
        {
            let pressed = state == ElementState::Pressed;
            match kc {
                KeyCode::KeyO if pressed => {
                    if let Some(paths) = rfd::FileDialog::new()
                        .add_filter("媒体文件", MEDIA_EXTENSIONS)
                        .pick_files()
                    {
                        let files = paths
                            .iter()
                            .filter_map(|p| p.to_str().map(|s| s.to_string()))
                            .collect::<Vec<_>>();
                        self.open_files(files);
                    }
                }
                KeyCode::Space if pressed => {
                    let _ = self.ctl.apply(Command::Toggle);
                }
                KeyCode::KeyF if pressed => {
                    self.toggle_fullscreen();
                }
                KeyCode::KeyR if pressed => {
                    if let Some(r) = &mut self.renderer {
                        r.camera.reset();
                        r.update_camera_uniform();
                    }
                }
                KeyCode::KeyS if pressed => {
                    self.screenshot();
                }
                KeyCode::Period if pressed => {
                    if let Err(error) = self.ctl.apply(Command::StepFrame) {
                        tracing::warn!("逐帧播放失败: {error}");
                        self.operation_error = Some(error);
                    }
                }
                KeyCode::KeyM if pressed => {
                    if let Some(ref mut ui) = self.ui {
                        ui.mute_clicked = true;
                    }
                }
                KeyCode::KeyN if pressed => {
                    let on = !self.ctl.night_mode();
                    let _ = self.ctl.apply(Command::SetNightMode(on));
                    if let Some(ref mut ui) = self.ui {
                        ui.night_mode = on;
                    }
                }
                KeyCode::KeyL if pressed => {
                    self.cycle_playlist_mode();
                }
                KeyCode::Minus if pressed => {
                    if let Some(speed) = PLAYBACK_SPEEDS
                        .iter()
                        .rev()
                        .copied()
                        .find(|speed| *speed < self.ctl.speed() - 0.001)
                        && let Err(error) = self.ctl.apply(Command::SetSpeed(speed))
                    {
                        tracing::warn!("Failed to change speed: {error}");
                    }
                }
                KeyCode::Equal if pressed => {
                    if let Some(speed) = PLAYBACK_SPEEDS
                        .iter()
                        .copied()
                        .find(|speed| *speed > self.ctl.speed() + 0.001)
                        && let Err(error) = self.ctl.apply(Command::SetSpeed(speed))
                    {
                        tracing::warn!("Failed to change speed: {error}");
                    }
                }
                KeyCode::ArrowLeft => {
                    self.arrow_left_held = pressed;
                    if pressed {
                        self.last_seek_repeat = Some(Instant::now());
                        let pos = self.ctl.position() - SEEK_STEP;
                        let _ = self.ctl.apply(Command::Seek(pos));
                    } else {
                        self.last_seek_repeat = None;
                    }
                }
                KeyCode::ArrowRight => {
                    self.arrow_right_held = pressed;
                    if pressed {
                        self.last_seek_repeat = Some(Instant::now());
                        let pos = self.ctl.position() + SEEK_STEP;
                        let _ = self.ctl.apply(Command::Seek(pos));
                    } else {
                        self.last_seek_repeat = None;
                    }
                }
                KeyCode::ArrowUp if pressed => {
                    let v = (self.ctl.volume() + VOLUME_STEP).min(1.0);
                    let _ = self.ctl.apply(Command::SetVolume(v));
                    if let Some(ref mut ui) = self.ui {
                        ui.set_volume(v);
                    }
                }
                KeyCode::ArrowDown if pressed => {
                    let v = (self.ctl.volume() - VOLUME_STEP).max(0.0);
                    let _ = self.ctl.apply(Command::SetVolume(v));
                    if let Some(ref mut ui) = self.ui {
                        ui.set_volume(v);
                    }
                }
                KeyCode::BracketLeft if pressed => {
                    self.play_prev();
                }
                KeyCode::BracketRight if pressed => {
                    self.play_next();
                }
                KeyCode::Escape if pressed => {
                    // Exit fullscreen first; a second Escape quits.
                    if self
                        .window
                        .as_ref()
                        .map(|w| w.fullscreen().is_some())
                        .unwrap_or(false)
                    {
                        self.toggle_fullscreen();
                    } else {
                        self.save_state();
                        event_loop.exit();
                    }
                }
                _ => {}
            }
        }
    }

    fn device_event(
        &mut self,
        _el: &ActiveEventLoop,
        _id: winit::event::DeviceId,
        _event: winit::event::DeviceEvent,
    ) {
    }

    fn about_to_wait(&mut self, _event_loop: &ActiveEventLoop) {
        // Re-sync the surface size before doing anything else.  This is
        // cheap when nothing changed and is the safety net for fullscreen
        // transitions whose `Resized` event may arrive late or not at all.
        self.sync_renderer_size();
        self.sync_fullscreen_state();
        self.maybe_repeat_seek();

        let loop_range = self
            .ui
            .as_ref()
            .and_then(|ui| ui.loop_start.zip(ui.loop_end));
        if let Some(start) = loop_target(loop_range, self.ctl.position(), self.ctl.state()) {
            let ended = matches!(self.ctl.state(), PlaybackState::Ended);
            if let Err(error) = self.ctl.apply(Command::Seek(start)) {
                tracing::error!("A-B loop seek failed: {error}");
                self.operation_error = Some(format!("循环播放失败: {error}"));
                if let Some(ui) = &mut self.ui {
                    ui.loop_start = None;
                    ui.loop_end = None;
                }
            } else if ended && let Err(error) = self.ctl.apply(Command::Play) {
                tracing::error!("A-B loop playback failed: {error}");
                self.operation_error = Some(format!("循环播放失败: {error}"));
            }
        }

        // ── Auto-advance playlist at end of file ───────────────
        if matches!(self.ctl.state(), PlaybackState::Ended) && !self.end_handled {
            self.end_handled = true;
            if self.playlist.is_empty() {
                // nothing to do
            } else if !self
                .ctl
                .file_path()
                .is_some_and(|path| self.playlist.iter().any(|item| item == path))
            {
                let first = self.playlist[0].clone();
                self.open_file(&first);
            } else {
                match self.playlist_mode {
                    PlaylistMode::Normal => {
                        if self.playlist_index + 1 < self.playlist.len() {
                            self.play_next();
                        }
                    }
                    PlaylistMode::RepeatAll => {
                        if self.playlist_index + 1 < self.playlist.len() {
                            self.play_next();
                        } else {
                            self.playlist_index = 0;
                            let first = self.playlist[0].clone();
                            self.end_handled = true;
                            self.open_file(&first);
                        }
                    }
                    PlaylistMode::RepeatOne => {
                        let cur = self.playlist[self.playlist_index].clone();
                        self.end_handled = true;
                        self.open_file(&cur);
                    }
                    PlaylistMode::Shuffle => {
                        if self.playlist.len() == 1 {
                            let cur = self.playlist[0].clone();
                            self.end_handled = true;
                            self.open_file(&cur);
                        } else {
                            let mut idx = self.playlist_index;
                            while idx == self.playlist_index {
                                let nanos = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.subsec_nanos() as usize)
                                    .unwrap_or(0);
                                idx = nanos % self.playlist.len();
                            }
                            self.playlist_index = idx;
                            let next = self.playlist[idx].clone();
                            self.end_handled = true;
                            self.open_file(&next);
                        }
                    }
                }
            }
        }

        // ── Receive latest video frame ──────────────────────────
        // The upload happens inside render() (after surface acquire),
        // so a failing surface can't leak staging buffers.  The lookahead
        // is the time until the next present (the texture swap takes
        // effect at that vsync), scaled by playback speed.
        let vsync_ahead = self
            .renderer
            .as_ref()
            .map(|r| r.next_vsync_in())
            .unwrap_or(1.0 / 60.0);
        let mut frame: Option<VideoFrame> =
            self.ctl.next_video_frame(vsync_ahead * self.ctl.speed());
        let frame_uploaded = frame.is_some();

        if let Some(error) = self.ctl.take_step_error() {
            self.operation_error = Some(error);
            self.input_seen = true;
        }
        self.finish_open();
        self.poll_subtitles();

        // ── Stutter diagnostics (periodic, throttled) ─────────────
        if let Some(t) = self.last_render {
            let gap = t.elapsed();
            if gap > Duration::from_millis(100)
                && self.last_diag_log.elapsed() > Duration::from_secs(10)
                && !self.ctl.paused()
            {
                tracing::warn!(
                    "render gap: {}ms | video_buffered={} | audio_underruns={}",
                    gap.as_millis(),
                    self.ctl.buffered_frames(),
                    self.ctl.audio_underruns()
                );
                self.last_diag_log = Instant::now();
            }
        }
        // Playing but no frame available and nothing buffered ahead means
        // the decoder cannot keep up with the media clock.  Exempt the
        // first seconds after open/seek while fresh decoders fill up.
        if !self.ctl.paused()
            && frame.is_none()
            && self.ctl.buffered_frames() == 0
            && !matches!(
                self.ctl.state(),
                PlaybackState::Ended
                    | PlaybackState::Error(_)
                    | PlaybackState::Loading
                    | PlaybackState::Seeking
            )
            && !self.ctl.startup_grace()
            && self.last_diag_log.elapsed() > Duration::from_secs(10)
        {
            tracing::warn!("video starvation: no frame and empty queue while playing");
            self.last_diag_log = Instant::now();
        }

        // ── Sync UI state from controller (skip fields driven by UI) ──
        let seeking = self.ui.as_ref().map(|u| u.seeking).unwrap_or(false);
        // Saved position for the current file, shown as the resume button.
        let resume_pos = self.resume_position;
        // Treat Ended like paused for UI purposes: playback is over, the
        // transport shows stopped, and the control bars stay visible.
        let ended = matches!(self.ctl.state(), PlaybackState::Ended);
        let paused = !matches!(
            self.ctl.state(),
            PlaybackState::Playing | PlaybackState::Loading | PlaybackState::Seeking
        );

        // ── Thumbnail service results ─────────────────────────────
        // The service runs on a background thread; this is the only place
        // where its results enter egui (load_texture must happen on the
        // render thread).
        while let Some(result) = self.thumb_service.poll() {
            match result {
                Ok(thumb) => {
                    // A slow decode from the previously open file may
                    // arrive after the user has opened another one.
                    if self.ctl.file_path() == Some(thumb.path.as_str())
                        && let Some(ref mut ui) = self.ui
                    {
                        ui.store_thumbnail(thumb.pos, thumb.rgba, thumb.width, thumb.height);
                    }
                }
                Err(e) => tracing::debug!("thumbnail decode failed: {e}"),
            }
        }

        if self
            .notice
            .as_ref()
            .is_some_and(|(_, until)| *until <= Instant::now())
        {
            self.notice = None;
            self.input_seen = true;
        }
        if let Some(ref mut ui) = self.ui {
            if !seeking {
                ui.position = self.ctl.position();
            }
            ui.duration = self.ctl.duration();
            ui.playing = !paused;
            ui.speed = self.ctl.speed();
            ui.resume_available = resume_pos.is_some();
            ui.resume_position = resume_pos.unwrap_or(0.0);
            // Top-bar title: show the actual file name.
            ui.set_file_name(
                self.ctl
                    .file_path()
                    .and_then(|p| std::path::Path::new(p).file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            );
            ui.set_file_path(self.ctl.file_path().unwrap_or("").to_string());
            ui.subtitle_tracks.clone_from(&self.subtitle_tracks);
            ui.subtitle_track = self.subtitle_track;
            ui.external_subtitle_available = self.subtitles.is_some();
            ui.subtitle_loading =
                self.subtitle_track.is_some() && self.subtitle_service.is_running();
            ui.subtitle_text = if ui.subtitles_enabled {
                let subtitles = if self.subtitle_track.is_some() {
                    Some(&self.embedded_subtitles)
                } else {
                    self.subtitles.as_ref()
                };
                subtitles
                    .and_then(|subs| subs.text_for_time(self.ctl.position() - ui.subtitle_delay))
            } else {
                None
            };
            ui.audio_tracks = self.ctl.audio_tracks().to_vec();
            ui.video_tracks = self.ctl.video_tracks().to_vec();
            ui.audio_only = !ui.audio_tracks.is_empty() && ui.video_tracks.is_empty();
            ui.audio_track = self.ctl.audio_track();
            ui.video_track = self.ctl.video_track();
            ui.night_mode = self.ctl.night_mode();
            ui.playlist_mode_label = self.playlist_mode.label().to_string();
            ui.playlist.clone_from(&self.playlist);
            ui.recent_files.clone_from(&self.state.recent_files);
            ui.playlist_index = self
                .ctl
                .file_path()
                .and_then(|path| self.playlist.iter().position(|item| item == path));
            ui.error_message = match self.ctl.state() {
                PlaybackState::Error(message) => Some(message.clone()),
                _ => self.operation_error.clone(),
            };
            ui.error_dismissible = !matches!(self.ctl.state(), PlaybackState::Error(_));
            ui.notice_message = self.notice.as_ref().map(|(message, _)| message.clone());
            ui.warning_message = self.ctl.audio_warning().map(str::to_string);

            // Buffering: only right after open/seek (startup grace) while
            // the frame queue is still empty.  During steady playback the
            // queue legitimately drains to 0 between pops, so showing the
            // hint then would just flicker.
            ui.buffering = matches!(
                self.ctl.state(),
                PlaybackState::Loading | PlaybackState::Seeking
            ) || (self.ctl.startup_grace()
                && !self.ctl.paused()
                && !ended
                && !ui.audio_only
                && self.ctl.buffered_frames() == 0);
        }

        // ── Error surfacing (one-shot) ────────────────────────────
        if let PlaybackState::Error(msg) = self.ctl.state() {
            if !self.error_logged {
                tracing::error!("Playback error: {msg}");
                self.error_logged = true;
            }
        } else {
            self.error_logged = false;
        }

        // ── Fullscreen auto-hide ─────────────────────────────────
        // Bars hide in fullscreen after UI_HIDE_DELAY without input
        // (unless paused or interacting); any mouse/key activity shows
        // them again immediately.
        let fullscreen = self
            .window
            .as_ref()
            .map(|w| w.fullscreen().is_some())
            .unwrap_or(false);
        let ui_visible = !fullscreen
            || paused
            || seeking
            || self.dragging
            || self
                .ui
                .as_ref()
                .is_some_and(|ui| ui.playlist_visible || ui.settings_visible)
            || self.last_input.elapsed() < UI_HIDE_DELAY;

        // ── Hide the cursor with the bars in idle fullscreen ──────
        let cursor_visible = !(fullscreen && !ui_visible && !paused);
        if self.cursor_visible != cursor_visible {
            if let Some(w) = &self.window {
                w.set_cursor_visible(cursor_visible);
            }
            self.cursor_visible = cursor_visible;
        }

        // ── Gather UI actions ────────────────────────────────────
        let mut open_action = false;
        let mut open_folder_action = false;
        let mut open_subtitle_action = false;
        let mut subtitle_track_action = None;
        let mut playlist_selected = None;
        let mut recent_selected = None;
        let mut clear_recent = false;
        let mut playlist_action = None;
        let mut playlist_mode_action = false;
        let mut dismiss_error_action = false;
        let mut seek_action: Option<f64> = None;
        let mut pause_action = false;
        let mut speed_action: Option<f64> = None;
        let mut volume_action: Option<f32> = None;
        let mut fullscreen_action = false;
        let mut reset_camera_action = false;
        let mut resume_action = false;
        let mut prev_action = false;
        let mut next_action = false;
        let mut step_action = false;
        let mut night_mode_action: Option<bool> = None;
        let mut equalizer_action = None;
        let mut subtitle_encoding_action = None;
        let mut audio_track_action: Option<Option<usize>> = None;
        let mut video_track_action: Option<Option<usize>> = None;
        let mut thumb_request: Option<f64> = None;

        let renderer = &mut self.renderer;
        if let (Some(w), Some(r), Some(ui)) = (&self.window, renderer, &mut self.ui) {
            ui.is_fullscreen = fullscreen;
            ui.ui_visible = ui_visible;

            let raw = r.egui_state.take_egui_input(w);
            r.egui_state.egui_ctx().begin_pass(raw);
            let out = ui.update();
            if r.is_360 != ui.is_360 || r.aspect_mode != ui.aspect_mode || r.rotation != ui.rotation
            {
                r.is_360 = ui.is_360;
                r.aspect_mode = ui.aspect_mode;
                r.rotation = ui.rotation;
                r.camera.dirty = true;
            }
            r.egui_state
                .handle_platform_output(w, out.platform_output.clone());
            let prims = r
                .egui_state
                .egui_ctx()
                .tessellate(out.shapes.clone(), out.pixels_per_point);

            open_action = ui.open_file_clicked;
            ui.open_file_clicked = false;
            open_folder_action = ui.open_folder_clicked;
            ui.open_folder_clicked = false;
            open_subtitle_action = ui.open_subtitle_clicked;
            ui.open_subtitle_clicked = false;
            subtitle_track_action = ui.subtitle_track_selected.take();
            playlist_selected = ui.playlist_selected.take();
            recent_selected = ui.recent_selected.take();
            clear_recent = ui.clear_recent_clicked;
            ui.clear_recent_clicked = false;
            playlist_action = ui.playlist_action.take();
            playlist_mode_action = ui.playlist_mode_clicked;
            ui.playlist_mode_clicked = false;
            dismiss_error_action = ui.error_dismiss_clicked;
            ui.error_dismiss_clicked = false;
            fullscreen_action = ui.fullscreen_clicked;
            ui.fullscreen_clicked = false;
            reset_camera_action = ui.reset_camera_clicked;
            ui.reset_camera_clicked = false;
            resume_action = ui.resume_clicked;
            ui.resume_clicked = false;
            seek_action = ui.seek_to.take();
            if ui.speed_changed {
                ui.speed_changed = false;
                speed_action = Some(ui.speed);
            }
            if ui.volume_changed {
                ui.volume_changed = false;
                volume_action = Some(ui.volume);
            }
            thumb_request = ui.thumbnail_request.take();
            if ui.night_mode_changed {
                ui.night_mode_changed = false;
                night_mode_action = Some(ui.night_mode);
            }
            if ui.equalizer_changed {
                ui.equalizer_changed = false;
                equalizer_action = Some(ui.equalizer);
            }
            if ui.subtitle_encoding_changed {
                ui.subtitle_encoding_changed = false;
                subtitle_encoding_action = Some(ui.subtitle_encoding);
            }
            if ui.audio_track_changed {
                ui.audio_track_changed = false;
                audio_track_action = Some(ui.audio_track);
            }
            if ui.video_track_changed {
                ui.video_track_changed = false;
                video_track_action = Some(ui.video_track);
            }
            prev_action = ui.prev_clicked;
            ui.prev_clicked = false;
            next_action = ui.next_clicked;
            ui.next_clicked = false;
            step_action = ui.step_clicked;
            ui.step_clicked = false;
            if ui.playing == paused {
                pause_action = true;
            }

            // ── Render (unless paused and nothing changed) ──────
            // Playback advancing, UI interaction, egui needing a
            // repaint, or a fresh frame all keep the loop at Poll; a
            // static paused screen drops to Wait and renders on
            // demand (near-zero CPU).
            let fullscreen_syncing = self
                .fullscreen_sync_until
                .map(|t| t > Instant::now())
                .unwrap_or(false)
                || self.fullscreen_pending.is_some();
            if self
                .fullscreen_sync_until
                .is_none_or(|t| t <= Instant::now())
            {
                self.fullscreen_sync_until = None;
            }
            let interactive = self.input_seen
                || self.dragging
                || ui.seeking
                || fullscreen_syncing
                || r.egui_state.egui_ctx().has_requested_repaint();
            // Ended (like paused) drops the loop to Wait.  The old
            // position-based `at_end` heuristic is gone — the controller
            // now reports Ended itself when the demuxer reaches EOF.
            if !paused || interactive || frame_uploaded {
                _event_loop.set_control_flow(ControlFlow::Poll);
                if let Err(e) = r.render(
                    &prims,
                    &out.textures_delta,
                    out.pixels_per_point,
                    frame.take(),
                ) {
                    match e {
                        wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated => {
                            let s = r.size;
                            r.resize(s.0, s.1);
                        }
                        wgpu::SurfaceError::OutOfMemory => tracing::error!("GPU OOM"),
                        wgpu::SurfaceError::Timeout => {}
                    }
                }
            } else if self.ctl.stepping()
                || self.subtitle_service.is_running()
                || self.notice.is_some()
            {
                _event_loop.set_control_flow(ControlFlow::WaitUntil(
                    if self.ctl.stepping() || self.subtitle_service.is_running() {
                        Instant::now() + Duration::from_millis(100)
                    } else {
                        self.notice.as_ref().expect("notice exists").1
                    },
                ));
            } else {
                _event_loop.set_control_flow(ControlFlow::Wait);
            }
        } else if let Some(r) = &mut self.renderer
            && let Err(e) = r.render(&[], &egui::TexturesDelta::default(), 1.0, None)
        {
            match e {
                wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated => {
                    let s = r.size;
                    r.resize(s.0, s.1);
                }
                wgpu::SurfaceError::OutOfMemory => {}
                wgpu::SurfaceError::Timeout => {}
            }
        }

        self.input_seen = false;

        // ── Apply actions ────────────────────────────────────────
        if step_action && let Err(error) = self.ctl.apply(Command::StepFrame) {
            tracing::warn!("逐帧播放失败: {error}");
            self.operation_error = Some(error);
        }
        if self.ctl.stepping() {
            _event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + Duration::from_millis(25),
            ));
        }
        if pause_action && matches!(self.ctl.state(), PlaybackState::Idle) {
            pause_action = false;
            if self.playlist.is_empty() {
                open_action = true;
            } else {
                self.play_next();
            }
        }
        if open_action
            && let Some(paths) = rfd::FileDialog::new()
                .add_filter("媒体文件", MEDIA_EXTENSIONS)
                .pick_files()
        {
            let files = paths
                .iter()
                .filter_map(|p| p.to_str().map(|s| s.to_string()))
                .collect::<Vec<_>>();
            self.open_files(files);
        }
        if open_folder_action && let Some(folder) = rfd::FileDialog::new().pick_folder() {
            self.open_folder(&folder.to_string_lossy());
        }
        if open_subtitle_action
            && let Some(path) = rfd::FileDialog::new()
                .add_filter("Subtitles", &["srt", "ass", "vtt"])
                .pick_file()
        {
            self.open_subtitle(&path);
        }
        if let Some(track) = subtitle_track_action {
            self.select_subtitle_track(track);
        }
        if let Some(index) = playlist_selected
            && let Some(path) = self.playlist.get(index).cloned()
        {
            self.open_file(&path);
        }
        if clear_recent {
            self.state.recent_files.clear();
        }
        if let Some(path) = recent_selected {
            self.open_file(&path);
        }
        let playlist_changed = playlist_action.is_some();
        if let Some(action) = playlist_action {
            match action {
                PlaylistAction::Add => {
                    if let Some(paths) = rfd::FileDialog::new()
                        .add_filter("媒体文件", MEDIA_EXTENSIONS)
                        .pick_files()
                    {
                        self.append_to_playlist(
                            paths
                                .into_iter()
                                .map(|path| path.to_string_lossy().into_owned())
                                .collect(),
                        );
                    }
                }
                PlaylistAction::Remove(index) => self.remove_playlist_item(index),
                PlaylistAction::MoveUp(index) if index > 0 => {
                    self.move_playlist_item(index, index - 1)
                }
                PlaylistAction::MoveDown(index) => self.move_playlist_item(index, index + 1),
                PlaylistAction::Clear => {
                    self.playlist.clear();
                    self.playlist_index = 0;
                }
                PlaylistAction::MoveUp(_) => {}
            }
        }
        if playlist_mode_action {
            self.cycle_playlist_mode();
        }
        if dismiss_error_action {
            self.operation_error = None;
        }
        if open_action
            || open_folder_action
            || open_subtitle_action
            || subtitle_track_action.is_some()
            || audio_track_action.is_some()
            || video_track_action.is_some()
            || playlist_selected.is_some()
            || playlist_mode_action
            || dismiss_error_action
            || playlist_changed
        {
            self.input_seen = true;
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
        if fullscreen_action {
            self.toggle_fullscreen();
        }
        if reset_camera_action && let Some(renderer) = &mut self.renderer {
            renderer.camera.reset();
            renderer.update_camera_uniform();
        }
        if resume_action && let Some(pos) = self.resume_position.take() {
            let _ = self.ctl.apply(Command::Seek(pos));
            let _ = self.ctl.apply(Command::Play);
        }
        if prev_action {
            self.play_prev();
        }
        if next_action {
            self.play_next();
        }
        if let Some(pos) = seek_action {
            let _ = self.ctl.apply(Command::Seek(pos));
        }
        if pause_action {
            let _ = self.ctl.apply(Command::Toggle);
        }
        if let Some(spd) = speed_action {
            let _ = self.ctl.apply(Command::SetSpeed(spd));
        }
        if let Some(vol) = volume_action {
            let _ = self.ctl.apply(Command::SetVolume(vol));
        }
        if let Some(on) = night_mode_action {
            let _ = self.ctl.apply(Command::SetNightMode(on));
        }
        if let Some(gains) = equalizer_action
            && let Err(error) = self.ctl.apply(Command::SetEqualizer(gains))
        {
            tracing::warn!("Failed to set equalizer: {error}");
            self.operation_error = Some(format!("设置均衡器失败: {error}"));
            if let Some(ui) = &mut self.ui {
                ui.equalizer = self.ctl.equalizer();
            }
            if let Some(encoding) = subtitle_encoding_action {
                self.set_subtitle_encoding(encoding);
            }
        }
        if let Some(t) = audio_track_action
            && let Err(error) = self.ctl.apply(Command::SetAudioTrack(t))
        {
            tracing::warn!("Failed to switch audio track: {error}");
            self.operation_error = Some(format!("切换音轨失败: {error}"));
        }
        if let Some(t) = video_track_action
            && let Err(error) = self.ctl.apply(Command::SetVideoTrack(t))
        {
            tracing::warn!("Failed to switch video track: {error}");
            self.operation_error = Some(format!("切换视频轨失败: {error}"));
        }
        if let Some(pos) = thumb_request
            && let Some(path) = self.ctl.file_path()
        {
            self.thumb_service
                .request(path.to_string(), pos, THUMB_MAX_W, THUMB_MAX_H);
        }

        // ── Persist resume position + periodic diagnostics ──────
        if self.last_state_save.elapsed() >= STATE_SAVE_INTERVAL {
            self.last_state_save = Instant::now();
            self.save_state();

            // ── Audio underflow diagnostics ─────────────────────
            let u = self.ctl.audio_underruns();
            if u > self.last_underruns {
                tracing::warn!(
                    "audio underflows: {} total (+{} since last check)",
                    u,
                    u - self.last_underruns
                );
                self.last_underruns = u;
            }
        }

        self.last_render = Some(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_existing_playlist_item_updates_current_index() {
        let mut app = App::new(None);
        app.add_to_playlist("first.mp4");
        app.add_to_playlist("second.mp4");
        app.add_to_playlist("first.mp4");

        assert_eq!(app.playlist, ["first.mp4", "second.mp4"]);
        assert_eq!(app.playlist_index, 0);
    }

    #[test]
    fn screenshot_without_renderer_reports_failure() {
        let mut app = App::new(None);
        app.screenshot();
        assert!(
            app.operation_error
                .as_deref()
                .unwrap()
                .contains("尚未准备好")
        );
        assert!(app.notice.is_none());
    }

    #[test]
    fn playlist_edits_keep_current_index_consistent() {
        let mut app = App::new(None);
        app.append_to_playlist(vec!["a".into(), "b".into(), "c".into(), "b".into()]);
        app.playlist_index = 1;
        app.move_playlist_item(1, 2);
        assert_eq!(app.playlist, ["a", "c", "b"]);
        assert_eq!(app.playlist_index, 2);
        app.remove_playlist_item(0);
        assert_eq!(app.playlist, ["c", "b"]);
        assert_eq!(app.playlist_index, 1);
        app.remove_playlist_item(1);
        assert_eq!(app.playlist_index, 0);
    }

    #[test]
    fn replacing_playlist_waits_for_successful_open() {
        fn finish(app: &mut App) {
            let deadline = Instant::now() + Duration::from_secs(8);
            while app.pending_playlist.is_some() && Instant::now() < deadline {
                app.ctl.poll_pending();
                app.finish_open();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(app.pending_playlist.is_none());
        }

        let mut failed = App::new(None);
        failed.playlist = vec!["old-a".into(), "old-b".into()];
        failed.playlist_index = 1;
        failed.open_files(vec!["/tmp/omniview-missing-video.mkv".into()]);
        assert_eq!(failed.playlist, ["old-a", "old-b"]);
        finish(&mut failed);
        assert!(matches!(failed.ctl.state(), PlaybackState::Error(_)));
        assert_eq!(failed.playlist, ["old-a", "old-b"]);
        assert_eq!(failed.playlist_index, 1);
        assert!(failed.notice.is_none());

        let mut success = App::new(None);
        success.playlist = vec!["old".into()];
        success.state.recent_files = (0..10).map(|i| format!("old-{i}")).collect();
        success.state.recent_files[4] = "/tmp/test_v.mp4".into();
        success.open_files(vec!["/tmp/test_v.mp4".into(), "next".into()]);
        assert_eq!(success.playlist, ["old"]);
        finish(&mut success);
        assert_eq!(success.playlist, ["/tmp/test_v.mp4", "next"]);
        assert_eq!(success.playlist_index, 0);
        assert!(success.notice.as_ref().unwrap().0.contains("test_v.mp4"));
        assert_eq!(success.state.recent_files.len(), 10);
        assert_eq!(success.state.recent_files[0], "/tmp/test_v.mp4");
        assert_eq!(
            success
                .state
                .recent_files
                .iter()
                .filter(|path| path.as_str() == "/tmp/test_v.mp4")
                .count(),
            1
        );
    }

    #[test]
    fn player_state_reads_legacy_settings_and_round_trips_playlist() {
        let mut state: PlayerState = serde_json::from_str(
            r#"{"resume":{},"volume":0.4,"speed":1.0,"is_360":false,"window":null}"#,
        )
        .unwrap();
        assert!(state.subtitles_enabled);
        assert!(state.playlist.is_empty());
        assert!(state.recent_files.is_empty());
        assert_eq!(state.last_volume, 0.8);
        assert_eq!(state.equalizer, [0.0; 5]);
        assert_eq!(state.subtitle_encoding, SubtitleEncoding::Auto);
        assert_eq!(state.theme, Theme::Dark);
        assert_eq!(state.subtitle_color, SubtitleColor::White);
        assert_eq!(state.subtitle_offset, 0.0);
        state.playlist = vec!["a.mp4".into(), "b.mp4".into()];
        state.playlist_index = 1;
        state.playlist_mode = PlaylistMode::Shuffle;
        state.recent_files = vec!["recent.mp4".into()];
        state.night_mode = true;
        state.equalizer = [-3.0, 0.0, 1.0, 4.0, 6.0];
        state.subtitle_encoding = SubtitleEncoding::Gb18030;
        state.volume = 0.0;
        state.last_volume = 0.35;
        state.theme = Theme::Light;
        state.subtitle_color = SubtitleColor::Yellow;
        state.subtitle_background = 0.25;
        state.subtitle_offset = 40.0;
        let restored: PlayerState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(restored.playlist, state.playlist);
        assert_eq!(restored.playlist_index, 1);
        assert_eq!(restored.playlist_mode, PlaylistMode::Shuffle);
        assert_eq!(restored.recent_files, ["recent.mp4"]);
        assert!(restored.night_mode);
        assert_eq!(restored.equalizer, state.equalizer);
        assert_eq!(restored.subtitle_encoding, SubtitleEncoding::Gb18030);
        assert_eq!(restored.volume, 0.0);
        assert_eq!(restored.last_volume, 0.35);
        assert_eq!(restored.theme, Theme::Light);
        assert_eq!(restored.subtitle_color, SubtitleColor::Yellow);
        assert_eq!(restored.subtitle_background, 0.25);
        assert_eq!(restored.subtitle_offset, 40.0);
        assert!(serde_json::from_str::<PlayerState>(r#"{"movie.mp4":42.0}"#).is_err());
    }

    #[test]
    fn state_writer_flushes_latest_snapshot_on_drop() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "omniview-state-{}-{unique}.json",
            std::process::id()
        ));
        {
            let writer = StateWriter::new();
            writer.save(path.clone(), "first".to_string());
            writer.save(path.clone(), "second".to_string());
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn ab_loop_seeks_only_at_boundary_or_end() {
        let range = Some((2.0, 4.0));
        assert_eq!(loop_target(range, 3.9, &PlaybackState::Playing), None);
        assert_eq!(loop_target(range, 4.0, &PlaybackState::Playing), Some(2.0));
        assert_eq!(loop_target(range, 4.0, &PlaybackState::Paused), None);
        assert_eq!(loop_target(range, 2.0, &PlaybackState::Seeking), None);
        assert_eq!(loop_target(range, 3.9, &PlaybackState::Ended), Some(2.0));
        assert_eq!(loop_target(None, 4.0, &PlaybackState::Playing), None);
    }

    #[test]
    fn embedded_subtitle_tracks_can_be_switched_without_losing_external_subtitles() {
        let mut app = App::new(None);
        let path = "/tmp/test_subtitles.mkv";
        app.ctl.apply(Command::Open(path.into())).unwrap();
        app.subtitle_service.probe(path.to_string());
        let wait_for_subtitles = |app: &mut App| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while app.subtitle_service.is_running() && Instant::now() < deadline {
                app.poll_subtitles();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!app.subtitle_service.is_running());
            assert!(app.operation_error.is_none());
        };
        wait_for_subtitles(&mut app);
        assert_eq!(app.subtitle_tracks.len(), 3);
        assert_eq!(
            app.embedded_subtitles.text_for_time(1.0).as_deref(),
            Some("First track")
        );

        app.subtitles = Some(SubtitleFile::parse(
            "1\n00:00:00,000 --> 00:00:02,000\nExternal\n",
        ));
        let second = app.subtitle_tracks[1].index;
        app.select_subtitle_track(Some(second));
        wait_for_subtitles(&mut app);
        assert_eq!(
            app.embedded_subtitles.text_for_time(1.5).as_deref(),
            Some("Second track")
        );
        app.select_subtitle_track(None);
        assert_eq!(
            app.subtitles
                .as_ref()
                .unwrap()
                .text_for_time(1.0)
                .as_deref(),
            Some("External")
        );
    }

    #[test]
    fn empty_sidecar_does_not_hide_embedded_subtitles() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let video = std::env::temp_dir().join(format!(
            "omniview-empty-subtitle-{}-{unique}.mp4",
            std::process::id()
        ));
        let subtitle = video.with_extension("srt");
        std::fs::write(&subtitle, "invalid subtitle").unwrap();
        let mut app = App::new(None);
        app.load_subtitle_for(video.to_str().unwrap());
        assert!(app.subtitles.is_none());
        std::fs::remove_file(subtitle).unwrap();
    }

    #[test]
    fn vtt_subtitles_can_be_discovered_and_opened_manually() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let video =
            std::env::temp_dir().join(format!("omniview-vtt-{}-{unique}.mp4", std::process::id()));
        let subtitle = video.with_extension("vtt");
        std::fs::write(&subtitle, "WEBVTT\n\n00:01.000 --> 00:02.000\nHello\n").unwrap();
        let mut app = App::new(None);
        app.load_subtitle_for(video.to_str().unwrap());
        assert_eq!(
            app.subtitles
                .as_ref()
                .unwrap()
                .text_for_time(1.5)
                .as_deref(),
            Some("Hello")
        );
        app.subtitles = None;
        app.open_subtitle(&subtitle);
        assert!(app.operation_error.is_none());
        assert_eq!(
            app.subtitles
                .as_ref()
                .unwrap()
                .text_for_time(1.5)
                .as_deref(),
            Some("Hello")
        );
        std::fs::remove_file(subtitle).unwrap();
    }

    #[test]
    fn changing_subtitle_encoding_reloads_failed_sidecar() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let video =
            std::env::temp_dir().join(format!("omniview-gbk-{}-{unique}.mp4", std::process::id()));
        let subtitle = video.with_extension("srt");
        let mut bytes = b"1\n00:00:01,000 --> 00:00:02,000\n".to_vec();
        bytes.extend_from_slice(&[0xd7, 0xd6, 0xc4, 0xbb, b'\n']);
        std::fs::write(&subtitle, bytes).unwrap();
        let mut app = App::new(None);
        app.load_subtitle_for(video.to_str().unwrap());
        assert!(app.subtitles.is_none());
        assert!(
            app.operation_error
                .as_ref()
                .unwrap()
                .contains("切换字幕编码")
        );
        app.set_subtitle_encoding(SubtitleEncoding::Gb18030);
        assert!(app.operation_error.is_none());
        assert_eq!(
            app.subtitles
                .as_ref()
                .unwrap()
                .text_for_time(1.5)
                .as_deref(),
            Some("字幕")
        );
        app.set_subtitle_encoding(SubtitleEncoding::Auto);
        assert!(
            app.operation_error
                .as_ref()
                .unwrap()
                .contains("保留之前加载")
        );
        assert_eq!(
            app.subtitles
                .as_ref()
                .unwrap()
                .text_for_time(1.5)
                .as_deref(),
            Some("字幕")
        );
        std::fs::remove_file(subtitle).unwrap();
    }

    #[test]
    fn opening_media_resets_manual_rotation() {
        let ctx = egui::Context::default();
        let mut app = App::new(None);
        let mut ui = PlayerUI::new(&ctx);
        ui.rotation = Rotation::Clockwise90;
        app.ui = Some(ui);
        assert!(app.begin_open("/tmp/test_v.mp4", true));
        assert_eq!(app.ui.as_ref().unwrap().rotation, Rotation::None);
    }
}
