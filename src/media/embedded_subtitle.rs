//! Background discovery and decoding of embedded text subtitles.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use ffmpeg_next as ffmpeg;

use super::subtitle::strip_ass_tags;

#[derive(Debug, Clone)]
pub struct SubtitleTrack {
    pub index: usize,
    pub label: String,
    pub supported: bool,
}

#[derive(Debug)]
pub enum SubtitleEvent {
    Tracks(Vec<SubtitleTrack>),
    Cue { start: f64, end: f64, text: String },
    Complete,
    Failed(String),
}

pub struct EmbeddedSubtitleService {
    receiver: Option<mpsc::Receiver<SubtitleEvent>>,
    cancelled: Arc<AtomicBool>,
}

impl EmbeddedSubtitleService {
    pub fn new() -> Self {
        Self {
            receiver: None,
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    fn start(&mut self, path: String, track: Option<usize>) {
        self.cancel();
        let cancelled = Arc::new(AtomicBool::new(false));
        self.cancelled = cancelled.clone();
        let (sender, receiver) = mpsc::sync_channel(64);
        self.receiver = Some(receiver);
        thread::spawn(move || {
            let result = if let Some(index) = track {
                decode(&path, index, &sender, &cancelled)
            } else {
                probe(&path, &sender, &cancelled)
            };
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            let event = match result {
                Ok(()) => SubtitleEvent::Complete,
                Err(error) => SubtitleEvent::Failed(error),
            };
            send(&sender, &cancelled, event);
        });
    }

    pub fn probe(&mut self, path: String) {
        self.start(path, None);
    }

    pub fn decode(&mut self, path: String, index: usize) {
        self.start(path, Some(index));
    }

    pub fn cancel(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.receiver = None;
    }

    pub fn is_running(&self) -> bool {
        self.receiver.is_some()
    }

    pub fn poll(&mut self) -> Option<SubtitleEvent> {
        let receiver = self.receiver.as_ref()?;
        match receiver.try_recv() {
            Ok(event) => {
                if matches!(event, SubtitleEvent::Complete | SubtitleEvent::Failed(_)) {
                    self.receiver = None;
                }
                Some(event)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.receiver = None;
                Some(SubtitleEvent::Failed("字幕解码线程意外退出".into()))
            }
        }
    }
}

impl Default for EmbeddedSubtitleService {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for EmbeddedSubtitleService {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn send(
    sender: &mpsc::SyncSender<SubtitleEvent>,
    cancelled: &AtomicBool,
    mut event: SubtitleEvent,
) {
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return;
        }
        match sender.try_send(event) {
            Ok(()) | Err(mpsc::TrySendError::Disconnected(_)) => return,
            Err(mpsc::TrySendError::Full(returned)) => {
                event = returned;
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn open(path: &str) -> Result<ffmpeg::format::context::Input, String> {
    ffmpeg::init().map_err(|error| format!("初始化 FFmpeg 失败: {error}"))?;
    ffmpeg::format::input(&path).map_err(|error| format!("打开字幕轨道失败: {error}"))
}

fn probe(
    path: &str,
    sender: &mpsc::SyncSender<SubtitleEvent>,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    let input = open(path)?;
    let tracks = input
        .streams()
        .filter(|stream| stream.parameters().medium() == ffmpeg::media::Type::Subtitle)
        .map(|stream| {
            let metadata = stream.metadata();
            let language = metadata.get("language").unwrap_or("未知语言");
            let title = metadata.get("title").unwrap_or("");
            let codec = stream.parameters().id().name();
            let supported = !matches!(
                stream.parameters().id(),
                ffmpeg::codec::Id::DVD_SUBTITLE
                    | ffmpeg::codec::Id::DVB_SUBTITLE
                    | ffmpeg::codec::Id::HDMV_PGS_SUBTITLE
                    | ffmpeg::codec::Id::XSUB
            );
            let mut label = if title.is_empty() {
                format!("{} · {language} · {codec}", stream.index())
            } else {
                format!("{} · {language} · {title} · {codec}", stream.index())
            };
            if !supported {
                label.push_str("（图片字幕暂不支持）");
            }
            SubtitleTrack {
                index: stream.index(),
                label,
                supported,
            }
        })
        .collect();
    send(sender, cancelled, SubtitleEvent::Tracks(tracks));
    Ok(())
}

fn decode(
    path: &str,
    index: usize,
    sender: &mpsc::SyncSender<SubtitleEvent>,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    let mut input = open(path)?;
    let stream = input
        .stream(index)
        .filter(|stream| stream.parameters().medium() == ffmpeg::media::Type::Subtitle)
        .ok_or_else(|| format!("字幕轨道 {index} 不存在"))?;
    let time_base = stream.time_base();
    if time_base.denominator() == 0 {
        return Err("字幕轨道时间基准无效".into());
    }
    let seconds_per_tick = f64::from(time_base.numerator()) / f64::from(time_base.denominator());
    let context = ffmpeg::codec::context::Context::from_parameters(stream.parameters())
        .map_err(|error| format!("创建字幕解码器失败: {error}"))?;
    let mut decoder = context
        .decoder()
        .subtitle()
        .map_err(|error| format!("打开字幕解码器失败: {error}"))?;
    let mut bitmap_seen = false;
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut packet = ffmpeg::Packet::empty();
        match packet.read(&mut input) {
            Ok(()) => {}
            Err(ffmpeg::Error::Eof) => break,
            Err(error) => return Err(format!("读取字幕失败: {error}")),
        }
        if packet.stream() != index {
            continue;
        }
        let Some(pts) = packet.pts().or_else(|| packet.dts()) else {
            continue;
        };
        let mut subtitle = ffmpeg::Subtitle::new();
        let decoded = decoder.decode(&packet, &mut subtitle);
        if matches!(decoded, Ok(true)) {
            let base = subtitle
                .pts()
                .map(|pts| pts as f64 / f64::from(ffmpeg::ffi::AV_TIME_BASE))
                .unwrap_or(pts as f64 * seconds_per_tick);
            let start = base + f64::from(subtitle.start()) / 1000.0;
            let end = if subtitle.end() > subtitle.start() {
                base + f64::from(subtitle.end()) / 1000.0
            } else {
                base + packet.duration() as f64 * seconds_per_tick
            };
            for rect in subtitle.rects() {
                let text = match rect {
                    ffmpeg::codec::subtitle::Rect::Text(text) => text.get().to_owned(),
                    ffmpeg::codec::subtitle::Rect::Ass(ass) => {
                        let event = ass.get().splitn(9, ',').nth(8).unwrap_or(ass.get());
                        strip_ass_tags(event)
                    }
                    ffmpeg::codec::subtitle::Rect::Bitmap(_) => {
                        bitmap_seen = true;
                        continue;
                    }
                    ffmpeg::codec::subtitle::Rect::None(_) => continue,
                };
                if !text.trim().is_empty() && end > start {
                    send(sender, cancelled, SubtitleEvent::Cue { start, end, text });
                } else if end <= start {
                    tracing::warn!("Subtitle cue has no usable duration at {start:.3}s");
                }
            }
        }
        // ffmpeg-next does not free AVSubtitle rectangles on drop.
        unsafe { ffmpeg::ffi::avsubtitle_free(subtitle.as_mut_ptr()) };
        decoded.map_err(|error| format!("解码字幕失败: {error}"))?;
        if bitmap_seen {
            return Err("暂不支持图片格式的内嵌字幕".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn collect(service: &mut EmbeddedSubtitleService) -> Vec<SubtitleEvent> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut events = Vec::new();
        while service.is_running() && Instant::now() < deadline {
            if let Some(event) = service.poll() {
                if let SubtitleEvent::Failed(error) = &event {
                    panic!("{error}");
                }
                events.push(event);
            } else {
                thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(!service.is_running(), "subtitle worker timed out");
        events
    }

    #[test]
    fn discovers_and_decodes_selected_subtitle_track() {
        let mut service = EmbeddedSubtitleService::new();
        let path = "/tmp/test_subtitles.mkv".to_string();
        service.probe(path.clone());
        let events = collect(&mut service);
        let tracks = events
            .iter()
            .find_map(|event| match event {
                SubtitleEvent::Tracks(tracks) => Some(tracks),
                _ => None,
            })
            .unwrap();
        assert_eq!(tracks.len(), 3);
        assert!(tracks[1].label.contains("zho"));
        service.decode(path, tracks[1].index);
        let events = collect(&mut service);
        assert!(
            events.iter().any(|event| match event {
                SubtitleEvent::Cue { start, end, text } => {
                    (*start - 1.0).abs() < 0.01
                        && (*end - 2.0).abs() < 0.01
                        && text == "Second track"
                }
                _ => false,
            }),
            "{events:?}"
        );
        service.decode("/tmp/test_subtitles.mkv".to_string(), tracks[2].index);
        let events = collect(&mut service);
        assert!(
            events.iter().any(|event| matches!(
                event,
                SubtitleEvent::Cue { start, end, text }
                    if (*start - 0.5).abs() < 0.01
                        && (*end - 2.0).abs() < 0.01
                        && text == "Styled\nSubtitle, with comma"
            )),
            "{events:?}"
        );
        service.decode("/tmp/test_subtitles.mkv".to_string(), tracks[0].index);
        service.decode("/tmp/test_subtitles.mkv".to_string(), tracks[1].index);
        let events = collect(&mut service);
        assert!(events.iter().any(|event| matches!(
            event,
            SubtitleEvent::Cue { text, .. } if text == "Second track"
        )));
        assert!(!events.iter().any(|event| matches!(
            event,
            SubtitleEvent::Cue { text, .. } if text == "First track"
        )));
    }
}
