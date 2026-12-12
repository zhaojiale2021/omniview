//! Single demuxer thread that probes streams and routes audio/video packets
//! to per-stream bounded channels.
//!
//! The demuxer opens the file, probes for the best video and audio streams,
//! reports metadata via `ready_tx`, then enters a loop reading packets from
//! ffmpeg and routing them by stream index.  Commands (Stop) are drained
//! via `try_recv` each iteration so they are never blocked by a full packet
//! channel.  Reaching end-of-file is reported via a one-shot `eof_tx`
//! signal so the controller can transition to `PlaybackState::Ended`.
//!
//! When a packet channel is full (e.g. paused decoder), the demux **holds**
//! the current packet, keeps draining commands, sleeps briefly, and retries
//! the send — it does NOT exit.  The thread only exits on EOF, a `Stop`
//! command, or a disconnected receiver.

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use ffmpeg_next as ffmpeg;
use ffmpeg_next::{format, media};

#[derive(Debug, Clone)]
pub struct TrackInfo {
    pub index: usize,
    pub language: Option<String>,
    pub title: Option<String>,
    pub codec: String,
}

impl TrackInfo {
    pub fn label(&self, kind: &str) -> String {
        let mut parts = vec![format!("{kind} {}", self.index)];
        if let Some(language) = &self.language {
            parts.push(language.clone());
        }
        if let Some(title) = &self.title {
            parts.push(title.clone());
        }
        parts.push(self.codec.clone());
        parts.join(" · ")
    }
}

// ── Public types ────────────────────────────────────────────────────

/// Stream metadata gathered during the probe phase.
///
/// `width`/`height`/`fps`/`has_audio` are informational metadata: consumed
/// by tests and available for future UI indicators; playback itself only
/// needs `has_video` and `duration`.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct DemuxInfo {
    pub has_video: bool,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub duration: f64,
    pub has_audio: bool,
    pub audio_tracks: Vec<TrackInfo>,
    pub video_tracks: Vec<TrackInfo>,
}

/// Commands sent to the demux thread.
pub enum DemuxCmd {
    Stop,
}

/// A demuxer that spawns a background thread to read and route packets.
///
/// The struct holds the *receiving* ends of the packet channels; the thread
/// owns the two `SyncSender`s.  Call `take_channels()` to claim the receivers
/// and hand them off to decoders.
pub struct Demux {
    ready_rx: mpsc::Receiver<Result<DemuxInfo, String>>,
    video_pkt_rx: Option<mpsc::Receiver<ffmpeg::Packet>>,
    cmd_tx: mpsc::Sender<DemuxCmd>,
    eof_rx: mpsc::Receiver<()>,
    _thread: Option<thread::JoinHandle<()>>,
}

impl Demux {
    /// Spawn the demux thread.  Returns immediately — the thread probes
    /// streams first and reports via `poll_ready()`.
    pub fn open(path: &str, start_pos: f64, video_track: Option<usize>) -> Self {
        let (ready_tx, ready_rx) = mpsc::channel();
        // Bounded channels (cap 64) so a paused decoder doesn't cause
        // unbounded memory growth; the demux thread uses send_timeout
        // to avoid blocking forever.
        // Large read-ahead channels: ~3s of video (180 @ 60fps) and ~5s
        // of audio (220 @ ~43fps).  The demux blocks (not busy-polls) when
        // a channel is full, so video backpressure can't starve the audio.
        // Large read-ahead channel: ~10s of video (600 @ 60fps).  The
        // audio stream is read by the audio decoder itself (decoupled), so
        // video backpressure can never starve the audio.
        let (video_pkt_tx, video_pkt_rx) = mpsc::sync_channel::<ffmpeg::Packet>(600);
        let (cmd_tx, cmd_rx) = mpsc::channel::<DemuxCmd>();
        let (eof_tx, eof_rx) = mpsc::channel::<()>();

        let p = path.to_string();
        let handle = thread::spawn(move || {
            demux_loop(
                &p,
                start_pos,
                ready_tx,
                video_pkt_tx,
                cmd_rx,
                eof_tx,
                video_track,
            );
        });

        Demux {
            ready_rx,
            video_pkt_rx: Some(video_pkt_rx),
            cmd_tx,
            eof_rx,
            _thread: Some(handle),
        }
    }

    /// Non-blocking poll for the probe result.
    pub fn poll_ready(&self) -> Option<Result<DemuxInfo, String>> {
        self.ready_rx.try_recv().ok()
    }

    /// Take the video packet-channel receiver.  Returns `None` if already
    /// taken.  (Audio is read by the audio decoder itself, not routed here.)
    pub fn take_channels(&mut self) -> Option<mpsc::Receiver<ffmpeg::Packet>> {
        self.video_pkt_rx.take()
    }

    /// Ask the demux thread to stop.
    pub fn stop(&self) {
        let _ = self.cmd_tx.send(DemuxCmd::Stop);
    }

    /// Whether the demuxer has reached the end of the file (one-shot).
    pub fn poll_eof(&self) -> bool {
        matches!(self.eof_rx.try_recv(), Ok(()))
    }
}

// ── Demux loop (runs in background thread) ─────────────────────────

/// Drain pending commands (non-blocking).  Returns `true` when the demux
/// thread should stop: a `Stop` command arrived, or the command channel
/// disconnected (the controller dropped `cmd_tx`).
fn drain_cmds(cmd_rx: &mpsc::Receiver<DemuxCmd>) -> bool {
    match cmd_rx.try_recv() {
        Ok(DemuxCmd::Stop) => true,
        Err(mpsc::TryRecvError::Empty) => false,
        Err(mpsc::TryRecvError::Disconnected) => true,
    }
}

fn demux_loop(
    path: &str,
    start_pos: f64,
    ready_tx: mpsc::Sender<Result<DemuxInfo, String>>,
    video_pkt_tx: mpsc::SyncSender<ffmpeg::Packet>,
    cmd_rx: mpsc::Receiver<DemuxCmd>,
    eof_tx: mpsc::Sender<()>,
    video_track: Option<usize>,
) {
    // Init ffmpeg (once per process is fine, but safe to call again).
    if let Err(e) = ffmpeg::init() {
        tracing::error!("ffmpeg init: {e}");
        let _ = ready_tx.send(Err(format!("ffmpeg init: {e}")));
        return;
    }

    // Open the input file.
    let mut input = match format::input(&path) {
        Ok(i) => i,
        Err(e) => {
            tracing::error!("Open input failed: {e}");
            let _ = ready_tx.send(Err(format!("Open input failed: {e}")));
            return;
        }
    };

    // ── Probe streams ──────────────────────────────────────────────

    let mut audio_tracks = Vec::new();
    let mut video_tracks = Vec::new();
    for s in input.streams() {
        let metadata = s.metadata();
        let track = TrackInfo {
            index: s.index(),
            language: metadata
                .get("language")
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            title: metadata
                .get("title")
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            codec: s.parameters().id().name().to_string(),
        };
        match s.parameters().medium() {
            media::Type::Audio => audio_tracks.push(track),
            media::Type::Video => video_tracks.push(track),
            _ => {}
        }
    }

    let video_stream = match video_track {
        Some(idx) => input.streams().find(|s| s.index() == idx),
        None => input.streams().best(media::Type::Video),
    };
    let audio_stream = input.streams().best(media::Type::Audio);
    if video_stream.is_none() && audio_stream.is_none() {
        let message = "文件中没有可播放的音频或视频轨道".to_string();
        tracing::error!("{message}: {path}");
        let _ = ready_tx.send(Err(message));
        return;
    }

    let duration = video_stream
        .as_ref()
        .or(audio_stream.as_ref())
        .and_then(|stream| {
            let time_base = stream.time_base();
            (stream.duration() > 0 && time_base.numerator() > 0 && time_base.denominator() > 0)
                .then(|| {
                    stream.duration() as f64 * time_base.numerator() as f64
                        / time_base.denominator() as f64
                })
        })
        .or_else(|| {
            (input.duration() > 0)
                .then(|| input.duration() as f64 / f64::from(ffmpeg::ffi::AV_TIME_BASE))
        })
        .unwrap_or_else(|| {
            tracing::warn!("No usable duration found for {path}");
            0.0
        });

    let (has_video, width, height, fps) = if let Some(ref vs) = video_stream {
        let rate = vs.rate();
        let fps_val = if rate.denominator() > 0 {
            rate.numerator() as f64 / rate.denominator() as f64
        } else {
            0.0
        };
        // Open decoder briefly to get width/height.
        let ctx = match ffmpeg::codec::context::Context::from_parameters(vs.parameters()) {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("Open decoder context failed: {e}");
                let _ = ready_tx.send(Err(msg.clone()));
                tracing::error!("{msg}");
                return;
            }
        };
        let decoder = match ctx.decoder().video() {
            Ok(d) => d,
            Err(e) => {
                let msg = format!("Open video decoder failed: {e}");
                let _ = ready_tx.send(Err(msg.clone()));
                tracing::error!("{msg}");
                return;
            }
        };
        (true, decoder.width(), decoder.height(), fps_val)
    } else {
        (false, 0, 0, 0.0)
    };

    let has_audio = audio_stream.is_some();

    // Extract stream indices *now* — `video_stream` / `audio_stream` are
    // dropped after this line, which releases the immutable borrow on
    // `input` before the mutable `input.as_mut_ptr()` calls below.
    let video_stream_index = video_stream.as_ref().map(|s| s.index());

    let info = DemuxInfo {
        has_video,
        width,
        height,
        fps,
        duration,
        has_audio,
        audio_tracks,
        video_tracks,
    };

    tracing::info!(
        "Demux: {}x{} @ {:.2}fps, {:.1}s, video={}, audio={}",
        width,
        height,
        fps,
        duration,
        has_video,
        has_audio
    );
    let _ = ready_tx.send(Ok(info));

    // ── Seek to start position ─────────────────────────────────────

    if start_pos > 0.01 {
        let ts = (start_pos * 1_000_000.0) as i64;
        let rc = unsafe {
            ffmpeg::ffi::av_seek_frame(
                input.as_mut_ptr(),
                -1,
                ts,
                ffmpeg::ffi::AVSEEK_FLAG_BACKWARD,
            )
        };
        if rc < 0 {
            tracing::warn!("Demux seek to {start_pos:.1}s failed (rc {rc})");
        }
    }

    // ── Main packet-routing loop ───────────────────────────────────

    let mut reached_eof = false;
    let mut routed_video = 0u64;
    let mut read_errors = 0u64;
    let mut route_log = std::time::Instant::now();

    'outer: loop {
        // (1) Drain commands BEFORE reading the next packet.
        if drain_cmds(&cmd_rx) {
            break 'outer;
        }

        // (2) Read the next packet from the container.  The iterator API
        // spins silently on any non-EOF error, so read manually: EOF ends
        // the loop, other errors are logged and retried.
        let mut packet = ffmpeg::codec::packet::Packet::empty();
        match packet.read(&mut input) {
            Ok(()) => {}
            Err(ffmpeg::Error::Eof) => {
                reached_eof = true;
                break; // EOF
            }
            Err(e) => {
                read_errors += 1;
                tracing::warn!("demux read error (retrying): {e}");
                thread::sleep(Duration::from_millis(10));
                continue;
            }
        }

        let stream_index = packet.stream();

        // Only route VIDEO — audio is read by the audio decoder itself.
        if Some(stream_index) != video_stream_index {
            continue; // skip audio and other streams
        }
        if video_pkt_tx.send(packet).is_err() {
            break 'outer;
        }
        routed_video += 1;

        if route_log.elapsed().as_secs() >= 5 {
            tracing::info!("Demux routing: video={routed_video} (read_errors={read_errors})");
            route_log = std::time::Instant::now();
        }
    }

    if reached_eof {
        let _ = eof_tx.send(());
    }
    tracing::info!(
        "Demux thread finished: eof={reached_eof} video_pkts={routed_video} read_errors={read_errors}"
    );
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_streams() {
        let d = Demux::open("/tmp/test_v.mp4", 0.0, None);
        let info = d
            .poll_ready()
            .unwrap_or_else(|| {
                let dl = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    if let Some(r) = d.poll_ready() {
                        return r;
                    }
                    if std::time::Instant::now() > dl {
                        panic!("probe timeout");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            })
            .unwrap();
        assert!(info.width > 0 && info.height > 0 && info.duration > 0.0);
        assert!(info.has_video);
    }

    #[test]
    fn probes_audio_only_duration() {
        let demux = Demux::open("/tmp/test_audio.wav", 0.0, None);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let info = loop {
            if let Some(result) = demux.poll_ready() {
                break result.unwrap();
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(info.has_audio);
        assert!(!info.has_video);
        assert!((info.duration - 2.0).abs() < 0.05);
    }
}
