//! Parsers for external SRT, WebVTT and plain-text ASS subtitle overlays.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubtitleEncoding {
    #[default]
    Auto,
    Gb18030,
    Big5,
    ShiftJis,
    Windows1252,
}

impl SubtitleEncoding {
    pub const ALL: [Self; 5] = [
        Self::Auto,
        Self::Gb18030,
        Self::Big5,
        Self::ShiftJis,
        Self::Windows1252,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "自动（UTF-8 / UTF-16 BOM）",
            Self::Gb18030 => "简体中文（GB18030 / GBK）",
            Self::Big5 => "繁体中文（Big5）",
            Self::ShiftJis => "日文（Shift_JIS）",
            Self::Windows1252 => "西欧（Windows-1252）",
        }
    }
}

pub fn read_subtitle(path: &Path, encoding: SubtitleEncoding) -> io::Result<String> {
    let bytes = std::fs::read(path)?;
    if encoding != SubtitleEncoding::Auto {
        let decoder = match encoding {
            SubtitleEncoding::Gb18030 => encoding_rs::GB18030,
            SubtitleEncoding::Big5 => encoding_rs::BIG5,
            SubtitleEncoding::ShiftJis => encoding_rs::SHIFT_JIS,
            SubtitleEncoding::Windows1252 => encoding_rs::WINDOWS_1252,
            SubtitleEncoding::Auto => unreachable!(),
        };
        return decoder
            .decode_without_bom_handling_and_without_replacement(&bytes)
            .map(|text| text.into_owned())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("无法按 {} 解码，请切换字幕编码", encoding.label()),
                )
            });
    }
    if bytes.starts_with(&[0xff, 0xfe, 0x00, 0x00]) || bytes.starts_with(&[0x00, 0x00, 0xfe, 0xff])
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "UTF-32 subtitles are not supported",
        ));
    }
    let (data, little_endian) = if let Some(data) = bytes.strip_prefix(&[0xff, 0xfe]) {
        (data, true)
    } else if let Some(data) = bytes.strip_prefix(&[0xfe, 0xff]) {
        (data, false)
    } else {
        return String::from_utf8(bytes).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "不是有效的 UTF-8，请切换字幕编码",
            )
        });
    };
    if data.len() % 2 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "incomplete UTF-16 subtitle",
        ));
    }
    let units: Vec<u16> = data
        .chunks_exact(2)
        .map(|pair| {
            let bytes = [pair[0], pair[1]];
            if little_endian {
                u16::from_le_bytes(bytes)
            } else {
                u16::from_be_bytes(bytes)
            }
        })
        .collect();
    String::from_utf16(&units).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[derive(Debug, Clone, Default)]
pub struct SubtitleFile {
    cues: Vec<Cue>,
}

#[derive(Debug, Clone)]
struct Cue {
    start: f64,
    end: f64,
    text: String,
}

impl SubtitleFile {
    pub fn is_empty(&self) -> bool {
        self.cues.is_empty()
    }

    pub fn push(&mut self, start: f64, end: f64, text: String) {
        let index = self.cues.partition_point(|cue| cue.start <= start);
        self.cues.insert(index, Cue { start, end, text });
    }

    pub fn parse_ass(ass: &str) -> Self {
        let mut cues = Vec::new();
        for line in ass.lines() {
            let line = line.trim();
            if !line.starts_with("Dialogue:") {
                continue;
            }
            // Dialogue: layer,start,end,style,name,marginL,marginR,marginV,effect,text
            let fields = line.splitn(10, ',').collect::<Vec<_>>();
            if fields.len() < 10 {
                continue;
            }
            let Some(start) = parse_time_ass(fields[1].trim()) else {
                continue;
            };
            let Some(end) = parse_time_ass(fields[2].trim()) else {
                continue;
            };
            let text = strip_ass_tags(fields[9].trim());
            if !text.is_empty() {
                cues.push(Cue { start, end, text });
            }
        }
        cues.sort_by(|a, b| {
            a.start
                .partial_cmp(&b.start)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Self { cues }
    }

    pub fn parse(srt: &str) -> Self {
        let mut cues = Vec::new();
        let normalized = srt.trim_start_matches('\u{feff}').replace("\r\n", "\n");
        for block in normalized.split("\n\n") {
            let mut lines = block.lines();
            let Some(first) = lines.next() else {
                continue;
            };
            let time_line = if first.contains("-->") {
                first
            } else if let Some(line) = lines.next() {
                line
            } else {
                continue;
            };
            let Some((start, end)) = parse_time_range(time_line) else {
                continue;
            };
            let text = lines.collect::<Vec<_>>().join("\n").trim().to_string();
            if !text.is_empty() {
                cues.push(Cue { start, end, text });
            }
        }
        cues.sort_by(|a, b| {
            a.start
                .partial_cmp(&b.start)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Self { cues }
    }

    pub fn parse_vtt(vtt: &str) -> Self {
        let normalized = vtt.trim_start_matches('\u{feff}').replace("\r\n", "\n");
        let mut cues = Vec::new();
        for block in normalized.split("\n\n") {
            let mut lines = block.lines();
            let Some(first) = lines.next().map(str::trim) else {
                continue;
            };
            if first.starts_with("WEBVTT")
                || first == "NOTE"
                || first.starts_with("NOTE ")
                || first == "STYLE"
                || first == "REGION"
            {
                continue;
            }
            let time_line = if first.contains("-->") {
                first
            } else if let Some(line) = lines.next() {
                line
            } else {
                continue;
            };
            let Some((start, end)) = parse_time_range(time_line) else {
                continue;
            };
            let text = strip_vtt_tags(&lines.collect::<Vec<_>>().join("\n"));
            if !text.trim().is_empty() {
                cues.push(Cue { start, end, text });
            }
        }
        cues.sort_by(|a, b| a.start.total_cmp(&b.start));
        Self { cues }
    }

    /// Return the first active subtitle, retained for library callers.
    #[allow(dead_code)]
    pub fn for_time(&self, pos_secs: f64) -> Option<&str> {
        self.active_texts(pos_secs).next()
    }

    /// Return all subtitle text active at `pos_secs`.
    pub fn text_for_time(&self, pos_secs: f64) -> Option<String> {
        let mut texts = self.active_texts(pos_secs);
        let mut result = texts.next()?.to_owned();
        for text in texts {
            result.push('\n');
            result.push_str(text);
        }
        Some(result)
    }

    fn active_texts(&self, pos_secs: f64) -> impl Iterator<Item = &str> {
        let end = self.cues.partition_point(|cue| cue.start <= pos_secs);
        self.cues[..end]
            .iter()
            .filter(move |cue| pos_secs < cue.end)
            .map(|cue| cue.text.as_str())
    }
}

/// Parse an ASS timestamp `H:MM:SS.cc`.
fn parse_time_ass(s: &str) -> Option<f64> {
    let mut parts = s.split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let secs: f64 = parts.next()?.parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + secs)
}

/// Remove `{\...}` override blocks and convert `\N` to a newline.
pub(super) fn strip_ass_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '{' {
            while let Some(&n) = chars.peek() {
                chars.next();
                if n == '}' {
                    break;
                }
            }
        } else if c == '\\' && chars.peek() == Some(&'N') {
            chars.next();
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

fn parse_time_range(s: &str) -> Option<(f64, f64)> {
    let mut parts = s.split("-->");
    let a = parse_time(parts.next()?.trim())?;
    let b = parse_time(parts.next()?.trim())?;
    Some((a, b))
}

fn parse_time(s: &str) -> Option<f64> {
    let s = s.split_whitespace().next()?.replace(',', ".");
    let parts: Vec<_> = s.split(':').collect();
    let (h, m, secs): (f64, f64, f64) = match parts.as_slice() {
        [m, secs] => (0.0, m.parse().ok()?, secs.parse().ok()?),
        [h, m, secs] => (h.parse().ok()?, m.parse().ok()?, secs.parse().ok()?),
        _ => return None,
    };
    if !h.is_finite() || !m.is_finite() || !secs.is_finite() {
        return None;
    }
    Some(h * 3600.0 + m * 60.0 + secs)
}

fn strip_vtt_tags(text: &str) -> String {
    let mut output = String::new();
    let mut in_tag = false;
    for c in text.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => output.push(c),
            _ => {}
        }
    }
    output
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", "\u{a0}")
        .replace("&lrm;", "\u{200e}")
        .replace("&rlm;", "\u{200f}")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_srt() {
        let srt = "1\n00:00:01,000 --> 00:00:04,000\nHello\nWorld\n\n2\n00:00:05,000 --> 00:00:06,500\nSecond\n";
        let subs = SubtitleFile::parse(srt);
        assert_eq!(subs.text_for_time(0.0), None);
        assert_eq!(subs.text_for_time(1.5).as_deref(), Some("Hello\nWorld"));
        assert_eq!(subs.text_for_time(5.2).as_deref(), Some("Second"));
    }

    #[test]
    fn renders_overlapping_cues_without_repeating_adjacent_boundaries() {
        let srt = "1\n00:00:01,000 --> 00:00:03,000\nFirst\n\n\
                   2\n00:00:02,000 --> 00:00:04,000\nSecond\n\n\
                   3\n00:00:04,000 --> 00:00:05,000\nThird\n";
        let subs = SubtitleFile::parse(srt);
        assert_eq!(subs.text_for_time(0.0), None);
        assert_eq!(subs.text_for_time(2.5).as_deref(), Some("First\nSecond"));
        assert_eq!(subs.text_for_time(3.0).as_deref(), Some("Second"));
        assert_eq!(subs.text_for_time(4.0).as_deref(), Some("Third"));
        assert_eq!(subs.text_for_time(5.0), None);
    }

    #[test]
    fn parses_windows_srt_and_fractional_timestamps() {
        let srt = "\u{feff}1\r\n00:00:01,5 --> 00:00:02,25\r\nFirst\r\n\r\n00:00:03.000 --> 00:00:04.000 X1:0\r\nSecond\r\n";
        let subs = SubtitleFile::parse(srt);
        assert_eq!(subs.text_for_time(1.4), None);
        assert_eq!(subs.text_for_time(1.6).as_deref(), Some("First"));
        assert_eq!(subs.text_for_time(3.5).as_deref(), Some("Second"));
    }

    #[test]
    fn parses_vtt_identifiers_settings_and_markup() {
        let vtt = "\u{feff}WEBVTT\r\n\r\nNOTE ignore this\r\n\
                   not a cue\r\n\r\nid-1\r\n00:01.500 --> 00:02.500 align:start\r\n\
                   <v Speaker>Hello &amp; <b>world</b> &amp;lt;\r\n\r\n\
                   01:02:03.000 --> 01:02:04.000\r\nLater\r\n";
        let subs = SubtitleFile::parse_vtt(vtt);
        assert_eq!(subs.text_for_time(1.0), None);
        assert_eq!(
            subs.text_for_time(2.0).as_deref(),
            Some("Hello & world &lt;")
        );
        assert_eq!(subs.text_for_time(3723.5).as_deref(), Some("Later"));
    }

    #[test]
    fn reads_utf16_subtitles_and_rejects_malformed_input() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "omniview-subtitle-{}-{unique}.srt",
            std::process::id()
        ));
        let text = "1\n00:00:01,000 --> 00:00:02,000\n字幕\n";
        for little_endian in [true, false] {
            let mut bytes = if little_endian {
                vec![0xff, 0xfe]
            } else {
                vec![0xfe, 0xff]
            };
            for unit in text.encode_utf16() {
                bytes.extend_from_slice(&if little_endian {
                    unit.to_le_bytes()
                } else {
                    unit.to_be_bytes()
                });
            }
            std::fs::write(&path, bytes).unwrap();
            let decoded = read_subtitle(&path, SubtitleEncoding::Auto).unwrap();
            assert_eq!(
                SubtitleFile::parse(&decoded).text_for_time(1.5).as_deref(),
                Some("字幕")
            );
        }
        std::fs::write(&path, [0xff, 0xfe, 0x00]).unwrap();
        assert_eq!(
            read_subtitle(&path, SubtitleEncoding::Auto)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn reads_selected_legacy_encodings_without_replacing_invalid_bytes() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "omniview-encoding-{}-{unique}.srt",
            std::process::id()
        ));
        for (encoding, bytes, expected) in [
            (
                SubtitleEncoding::Gb18030,
                &[0xd7, 0xd6, 0xc4, 0xbb][..],
                "字幕",
            ),
            (
                SubtitleEncoding::Big5,
                &[0xa4, 0xa4, 0xa4, 0xe5][..],
                "中文",
            ),
            (
                SubtitleEncoding::ShiftJis,
                &[0x93, 0xfa, 0x96, 0x7b][..],
                "日本",
            ),
            (
                SubtitleEncoding::Windows1252,
                &[0x63, 0x61, 0x66, 0xe9][..],
                "café",
            ),
        ] {
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(read_subtitle(&path, encoding).unwrap(), expected);
        }
        std::fs::write(&path, [0x81]).unwrap();
        assert_eq!(
            read_subtitle(&path, SubtitleEncoding::Gb18030)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            read_subtitle(&path, SubtitleEncoding::Auto)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        std::fs::remove_file(path).unwrap();
    }
}
