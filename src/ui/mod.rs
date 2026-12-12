use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::media::audio::EQUALIZER_GAIN_LIMIT;
use crate::media::demux::TrackInfo;
use crate::media::embedded_subtitle::SubtitleTrack;
use crate::media::subtitle::SubtitleEncoding;
use crate::renderer::{AspectMode, Rotation};
use egui::Context;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Theme {
    #[default]
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubtitleColor {
    #[default]
    White,
    Yellow,
}

/// Thumbnail buckets are one second wide; the preview image shows the
/// nearest decoded frame for the hovered position.
const THUMB_STEP: f64 = 1.0;
/// How long to wait before re-requesting the same thumbnail bucket if the
/// background decoder hasn't returned it yet.
const THUMB_RETRY: Duration = Duration::from_millis(800);
/// Keep at most this many decoded preview textures.  A 160x90 RGBA frame
/// is ~57 KB of GPU texture, so 128 entries are only a few MB.
const THUMB_CACHE_MAX: usize = 128;
pub(crate) const PLAYBACK_SPEEDS: [f64; 11] =
    [0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0];

/// Install a system CJK font as a fallback so Chinese UI text ("缓冲中…",
/// "续播") renders instead of tofu boxes.  egui's default fonts have no
/// CJK glyphs, so we load a single-face TTF/OTF from the usual system
/// locations.  Windows fonts are also reachable from WSL via /mnt/c.
/// Note: .ttc collections are skipped — ab_glyph (egui's font backend)
/// cannot parse them.  Returns the path that was loaded.
pub fn install_cjk_font(ctx: &egui::Context) -> Option<std::path::PathBuf> {
    const CANDIDATES: &[&str] = &[
        // Windows (native build)
        "C:\\Windows\\Fonts\\msyh.ttf",
        "C:\\Windows\\Fonts\\simhei.ttf",
        "C:\\Windows\\Fonts\\Deng.ttf",
        // WSL (Windows fonts are mounted under /mnt/c)
        "/mnt/c/Windows/Fonts/msyh.ttf",
        "/mnt/c/Windows/Fonts/simhei.ttf",
        "/mnt/c/Windows/Fonts/Deng.ttf",
        // Linux
        "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
        "/usr/share/fonts/opentype/noto/NotoSansCJKsc-Regular.otf",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.otf",
        "/usr/share/fonts/opentype/source-han-sans/SourceHanSansSC-Regular.otf",
    ];

    for path in CANDIDATES {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        // A real CJK font is megabytes; anything smaller is not it.
        if bytes.len() < 500_000 {
            continue;
        }
        // Skip font collections ('ttcf') and anything that is not a
        // single-face sfnt container — egui would panic later on bad data.
        let magic = &bytes[..4];
        if magic == b"ttcf" || magic == b"wOFF" || magic == b"wOF2" {
            continue;
        }
        if magic != [0x00, 0x01, 0x00, 0x00]
            && magic != b"OTTO"
            && magic != b"true"
            && magic != b"typ1"
        {
            continue;
        }
        let mut fonts = egui::FontDefinitions::default();
        fonts
            .font_data
            .insert("cjk".to_owned(), egui::FontData::from_owned(bytes));
        // Push to the END of each family so Latin text keeps the default
        // fonts and only missing (CJK) glyphs fall through to this one.
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .push("cjk".to_owned());
        }
        ctx.set_fonts(fonts);
        return Some(std::path::PathBuf::from(path));
    }
    tracing::warn!("no system CJK font found; Chinese UI text will render as boxes");
    None
}

/// Player style: blue accent, slider trailing fill, slightly beefier
/// slider rail and consistent widget rounding.
fn apply_style(ctx: &egui::Context, theme: Theme) {
    let mut style = (*ctx.style()).clone();
    style.visuals = match theme {
        Theme::Dark => egui::Visuals::dark(),
        Theme::Light => egui::Visuals::light(),
    };
    let accent = egui::Color32::from_rgb(112, 137, 255);
    style.visuals.selection.bg_fill = accent;
    style.visuals.hyperlink_color = accent;
    // NOTE: egui 0.29 only offers TRAILING slider fill (colors the part
    // after the handle) — the opposite of the player convention where the
    // played portion is filled.  Keep it off; the handle itself takes the
    // accent color.
    style.visuals.slider_trailing_fill = false;
    if theme == Theme::Dark {
        style.visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(37, 42, 56);
        style.visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(55, 62, 82);
        style.visuals.widgets.active.bg_fill = egui::Color32::from_rgb(72, 81, 110);
    }
    style.visuals.widgets.inactive.rounding = egui::Rounding::same(6.0);
    style.visuals.widgets.hovered.rounding = egui::Rounding::same(6.0);
    style.visuals.widgets.active.rounding = egui::Rounding::same(6.0);
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.slider_rail_height = 6.0;
    ctx.set_style(style);
}

/// One-shot diagnostic: log which UI glyphs the current font stack can
/// render (runs right after font installation).
pub fn audit_glyphs(ctx: &egui::Context) {
    for s in [
        "缓冲中…",
        "续播",
        "🎬",
        "📂",
        "⏸",
        "▶",
        "🔇",
        "🔉",
        "🔊",
        "⛶",
        "×",
        "360°",
    ] {
        let ok = ctx
            .fonts(|f| f.has_glyphs(&egui::FontId::new(14.0, egui::FontFamily::Proportional), s));
        tracing::info!("glyph {s:?} renderable: {ok}");
    }
}

pub enum PlaylistAction {
    Add,
    Remove(usize),
    MoveUp(usize),
    MoveDown(usize),
    Clear,
}

/// Player controls laid out like Windows Media Player:
/// - top bar: title · open · speed · 360° toggle
/// - bottom transport bar (single row): play/pause · seek bar ·
///   time · volume(mute) · fullscreen
/// - fullscreen auto-hides the bars after a few idle seconds while
///   playing; any input brings them back.
pub struct PlayerUI {
    pub ctx: Context,
    pub playing: bool,
    pub position: f64,
    pub duration: f64,
    pub volume: f32,
    pub seek_to: Option<f64>,
    pub open_file_clicked: bool,
    pub open_folder_clicked: bool,
    pub open_subtitle_clicked: bool,
    pub subtitles_enabled: bool,
    pub subtitle_encoding: SubtitleEncoding,
    pub subtitle_encoding_changed: bool,
    pub subtitle_delay: f64,
    pub subtitle_size: f32,
    pub subtitle_color: SubtitleColor,
    pub subtitle_background: f32,
    pub subtitle_offset: f32,
    pub subtitle_tracks: Vec<SubtitleTrack>,
    pub subtitle_track: Option<usize>,
    pub subtitle_track_selected: Option<Option<usize>>,
    pub external_subtitle_available: bool,
    pub subtitle_loading: bool,
    pub loop_start: Option<f64>,
    pub loop_end: Option<f64>,
    pub playlist_visible: bool,
    pub playlist: Vec<String>,
    pub playlist_index: Option<usize>,
    pub playlist_selected: Option<usize>,
    pub playlist_action: Option<PlaylistAction>,
    pub playlist_mode_clicked: bool,
    pub recent_files: Vec<String>,
    pub recent_selected: Option<String>,
    pub clear_recent_clicked: bool,
    pub settings_visible: bool,
    pub theme: Theme,
    pub error_message: Option<String>,
    pub error_dismissible: bool,
    pub error_dismiss_clicked: bool,
    pub notice_message: Option<String>,
    pub warning_message: Option<String>,
    pub is_360: bool,
    pub aspect_mode: AspectMode,
    pub rotation: Rotation,
    pub speed: f64,
    pub speed_changed: bool,
    pub volume_changed: bool,
    pub seeking: bool,
    /// True while the window is fullscreen.
    pub is_fullscreen: bool,
    /// True when the bars should be drawn (false = hidden, e.g. an
    /// idle fullscreen video).
    pub ui_visible: bool,
    /// Set by the UI when the user clicks the fullscreen toggle.
    pub fullscreen_clicked: bool,
    pub reset_camera_clicked: bool,
    /// Set (by the UI or the M key) to toggle mute on the next update.
    pub mute_clicked: bool,
    /// Whether a saved resume position exists for the current file.
    pub resume_available: bool,
    /// Saved position (seconds) for the current file.
    pub resume_position: f64,
    /// Set when the user clicks the resume button.
    pub resume_clicked: bool,
    /// True while playing with an empty frame queue (buffering after
    /// open/seek, or a transient stall).  Shown as a hint over the video.
    pub buffering: bool,
    /// Current subtitle text to draw over the video.
    pub subtitle_text: Option<String>,
    /// Set when the user clicks the previous/next playlist buttons.
    pub prev_clicked: bool,
    pub next_clicked: bool,
    pub step_clicked: bool,
    /// Audio/video track selection (stream indices).
    pub audio_tracks: Vec<TrackInfo>,
    pub video_tracks: Vec<TrackInfo>,
    pub audio_only: bool,
    pub audio_track: Option<usize>,
    pub video_track: Option<usize>,
    pub audio_track_changed: bool,
    pub video_track_changed: bool,
    /// Night-mode limiter toggle.
    pub night_mode: bool,
    pub night_mode_changed: bool,
    pub equalizer: [f32; 5],
    pub equalizer_changed: bool,
    /// Playlist mode label shown in the transport bar.
    pub playlist_mode_label: String,
    file_name: String,
    /// Full path of the current media file, used for thumbnail requests.
    file_path: String,
    /// Set during `update` when the seek preview needs a thumbnail at the
    /// given position.  The app consumes it and sends a background request.
    pub thumbnail_request: Option<f64>,
    /// Decoded seek-preview images, keyed by one-second bucket.
    thumb_cache: HashMap<u64, egui::TextureHandle>,
    /// Last thumbnail request sent, for retry throttling.
    thumb_last_req: Option<(String, u64, Instant)>,
    /// Glyph audit has run once (fonts only exist after the first pass).
    audited: bool,
    /// Position saved at drag start, used to detect actual changes.
    drag_start_pos: f64,
    /// Mute state; clicking the volume icon toggles it.
    pub muted: bool,
    /// Volume remembered before muting.
    last_volume: f32,
}

impl PlayerUI {
    pub fn new(ctx: &Context) -> Self {
        if let Some(path) = install_cjk_font(ctx) {
            tracing::info!("CJK font loaded from {}", path.display());
        }

        apply_style(ctx, Theme::Dark);

        Self {
            ctx: ctx.clone(),
            playing: false,
            position: 0.0,
            duration: 0.0,
            volume: 0.8,
            seek_to: None,
            open_file_clicked: false,
            open_folder_clicked: false,
            open_subtitle_clicked: false,
            subtitles_enabled: true,
            subtitle_encoding: SubtitleEncoding::Auto,
            subtitle_encoding_changed: false,
            subtitle_delay: 0.0,
            subtitle_size: 22.0,
            subtitle_color: SubtitleColor::White,
            subtitle_background: 110.0 / 255.0,
            subtitle_offset: 0.0,
            subtitle_tracks: Vec::new(),
            subtitle_track: None,
            subtitle_track_selected: None,
            external_subtitle_available: false,
            subtitle_loading: false,
            loop_start: None,
            loop_end: None,
            playlist_visible: false,
            playlist: Vec::new(),
            playlist_index: None,
            playlist_selected: None,
            playlist_action: None,
            playlist_mode_clicked: false,
            recent_files: Vec::new(),
            recent_selected: None,
            clear_recent_clicked: false,
            settings_visible: false,
            theme: Theme::Dark,
            error_message: None,
            error_dismissible: false,
            error_dismiss_clicked: false,
            notice_message: None,
            warning_message: None,
            is_360: false,
            aspect_mode: AspectMode::Fit,
            rotation: Rotation::None,
            speed: 1.0,
            speed_changed: false,
            volume_changed: false,
            seeking: false,
            buffering: false,
            is_fullscreen: false,
            ui_visible: true,
            fullscreen_clicked: false,
            reset_camera_clicked: false,
            mute_clicked: false,
            resume_available: false,
            resume_position: 0.0,
            resume_clicked: false,
            subtitle_text: None,
            prev_clicked: false,
            next_clicked: false,
            step_clicked: false,
            audio_tracks: Vec::new(),
            video_tracks: Vec::new(),
            audio_only: false,
            audio_track: None,
            video_track: None,
            audio_track_changed: false,
            video_track_changed: false,
            night_mode: false,
            night_mode_changed: false,
            equalizer: [0.0; 5],
            equalizer_changed: false,
            playlist_mode_label: "顺序".to_string(),
            audited: false,
            file_name: String::new(),
            file_path: String::new(),
            thumbnail_request: None,
            thumb_cache: HashMap::new(),
            thumb_last_req: None,
            drag_start_pos: 0.0,
            muted: false,
            last_volume: 0.8,
        }
    }

    /// Set the media file name shown in the top bar.
    pub fn set_file_name(&mut self, name: String) {
        self.file_name = name;
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
        apply_style(&self.ctx, theme);
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume;
        self.muted = volume <= 0.001;
        if !self.muted {
            self.last_volume = volume;
        }
    }

    pub fn last_audible_volume(&self) -> f32 {
        self.last_volume
    }

    pub fn set_last_audible_volume(&mut self, volume: f32) {
        if volume.is_finite() && volume > 0.0 {
            self.last_volume = volume.clamp(0.05, 1.0);
        }
    }

    /// Set the full path of the current media file.  When it changes, the
    /// thumbnail cache is invalidated because previews belong to the old
    /// file.
    pub fn set_file_path(&mut self, path: String) {
        if self.file_path != path {
            self.file_path = path;
            self.clear_thumbnails();
        }
    }

    /// Drop all decoded seek-preview textures (e.g. when opening a new file).
    pub fn clear_thumbnails(&mut self) {
        self.thumb_cache.clear();
        self.thumb_last_req = None;
        self.thumbnail_request = None;
    }

    /// Store a decoded thumbnail from the background service as an egui
    /// texture.  Called by the app on the render thread before `update`.
    pub fn store_thumbnail(&mut self, pos: f64, rgba: Vec<u8>, width: u32, height: u32) {
        let bucket = (pos.max(0.0) / THUMB_STEP).floor() as u64;
        let image =
            egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &rgba);
        let name = format!("thumb_{bucket}");
        if self.thumb_cache.len() >= THUMB_CACHE_MAX && !self.thumb_cache.contains_key(&bucket) {
            self.thumb_cache.clear();
        }
        let handle = self
            .ctx
            .load_texture(name, image, egui::TextureOptions::LINEAR);
        self.thumb_cache.insert(bucket, handle);
    }

    fn fmt_time(secs: f64) -> String {
        let s = secs.max(0.0) as u64;
        format!("{:01}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    }

    /// A small icon button sized for the transport bar.
    fn icon_button(ui: &mut egui::Ui, icon: &str, size: f32, hint: &str) -> egui::Response {
        ui.add_sized(
            [34.0, 26.0],
            egui::Button::new(egui::RichText::new(icon).size(size)).rounding(3.0),
        )
        .on_hover_text(hint)
    }

    fn toggle_mute(&mut self) {
        if self.muted || self.volume <= 0.001 {
            self.muted = false;
            self.volume = self.last_volume.max(0.05);
        } else {
            self.muted = true;
            self.last_volume = self.volume;
            self.volume = 0.0;
        }
        self.volume_changed = true;
    }

    fn subtitle_encoding_control(
        ui: &mut egui::Ui,
        id: &str,
        encoding: &mut SubtitleEncoding,
    ) -> bool {
        let previous = *encoding;
        ui.label("外挂字幕编码（切换后重新加载）");
        egui::ComboBox::from_id_salt(id)
            .selected_text(encoding.label())
            .show_ui(ui, |ui| {
                for value in SubtitleEncoding::ALL {
                    ui.selectable_value(encoding, value, value.label());
                }
            });
        previous != *encoding
    }

    fn draw_subtitle(&self) {
        if let Some(text) = &self.subtitle_text
            && !text.is_empty()
        {
            let bottom = if self.ui_visible { -96.0 } else { -32.0 } - self.subtitle_offset;
            let color = match self.subtitle_color {
                SubtitleColor::White => egui::Color32::WHITE,
                SubtitleColor::Yellow => egui::Color32::YELLOW,
            };
            let background = (self.subtitle_background.clamp(0.0, 1.0) * 255.0).round() as u8;
            egui::Area::new(egui::Id::new("subtitle_overlay"))
                .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, bottom))
                .order(egui::Order::Foreground)
                .show(&self.ctx, |ui| {
                    egui::Frame::popup(ui.style())
                        .fill(egui::Color32::from_black_alpha(background))
                        .stroke(egui::Stroke::NONE)
                        .rounding(egui::Rounding::same(4.0))
                        .inner_margin(egui::Margin::symmetric(14.0, 6.0))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(text)
                                    .size(self.subtitle_size)
                                    .strong()
                                    .color(color),
                            );
                        });
                });
        }
    }

    fn draw_warning(&self) {
        if let Some(message) = &self.warning_message {
            egui::Area::new(egui::Id::new("playback_warning"))
                .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 100.0))
                .show(&self.ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        let color = if ui.visuals().dark_mode {
                            egui::Color32::YELLOW
                        } else {
                            egui::Color32::from_rgb(125, 70, 0)
                        };
                        ui.colored_label(color, message);
                    });
                });
        }
    }

    fn draw_audio_placeholder(&self) {
        if self.audio_only && !self.buffering && self.error_message.is_none() {
            egui::Area::new(egui::Id::new("audio_player"))
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .show(&self.ctx, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.heading(egui::RichText::new("音频播放").color(egui::Color32::WHITE));
                        ui.label(egui::RichText::new(&self.file_name).color(egui::Color32::WHITE));
                    });
                });
        }
    }

    fn handle_video_double_click(&mut self) {
        let double_clicked = self.ctx.input(|input| {
            input
                .pointer
                .button_double_clicked(egui::PointerButton::Primary)
        });
        if double_clicked && (!self.ui_visible || !self.ctx.is_pointer_over_area()) {
            if self.is_360 {
                self.reset_camera_clicked = true;
            } else {
                self.fullscreen_clicked = true;
            }
        }
    }

    pub fn update(&mut self) -> egui::FullOutput {
        // One-shot glyph audit: fonts only exist after the first egui
        // pass, so this cannot run from `new`.
        if !self.audited {
            self.audited = true;
            audit_glyphs(&self.ctx);
        }

        // Process a pending mute toggle before borrowing ctx.
        if self.mute_clicked {
            self.mute_clicked = false;
            self.toggle_mute();
        }

        let ctx = self.ctx.clone();
        let ctx = &ctx;

        self.draw_warning();
        self.draw_audio_placeholder();
        // Keep subtitles visible when the fullscreen controls auto-hide.
        if !self.ui_visible {
            self.draw_subtitle();
            self.handle_video_double_click();
            return ctx.end_pass();
        }

        let is_dark = ctx.style().visuals.dark_mode;
        let panel_color = if is_dark {
            egui::Color32::from_rgba_unmultiplied(19, 22, 32, 240)
        } else {
            egui::Color32::from_rgba_unmultiplied(245, 247, 252, 245)
        };

        // ── Top bar ────────────────────────────────────────────
        egui::TopBottomPanel::top("toolbar")
            .frame(egui::Frame {
                fill: panel_color,
                inner_margin: egui::Margin::symmetric(14.0, 8.0),
                ..Default::default()
            })
            .min_height(28.0)
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let title = if self.file_name.is_empty() {
                        "OMNIVIEW".to_string()
                    } else {
                        format!("OMNIVIEW  /  {}", self.file_name)
                    };
                    let title_width = (ui.available_width() - 520.0).clamp(72.0, 260.0);
                    ui.add_sized(
                        [title_width, 22.0],
                        egui::Label::new(egui::RichText::new(&title).size(13.0)).truncate(),
                    )
                    .on_hover_text(&title);

                    if ui
                        .selectable_label(self.playlist_visible, "播放列表")
                        .clicked()
                    {
                        self.playlist_visible = !self.playlist_visible;
                    }
                    ui.menu_button("最近播放", |ui| {
                        if self.recent_files.is_empty() {
                            ui.label("暂无最近播放");
                        } else {
                            for path in &self.recent_files {
                                let name = std::path::Path::new(path)
                                    .file_name()
                                    .map(|name| name.to_string_lossy())
                                    .unwrap_or_else(|| path.as_str().into());
                                if ui.button(name).on_hover_text(path).clicked() {
                                    self.recent_selected = Some(path.clone());
                                    ui.close_menu();
                                }
                            }
                            ui.separator();
                            if ui.button("清空最近播放").clicked() {
                                self.clear_recent_clicked = true;
                                ui.close_menu();
                            }
                        }
                    });
                    if ui.button("设置").clicked() {
                        self.settings_visible = true;
                    }
                    ui.menu_button("字幕", |ui| {
                        if ui.button("打开字幕文件…").clicked() {
                            self.open_subtitle_clicked = true;
                            ui.close_menu();
                        }
                        ui.checkbox(&mut self.subtitles_enabled, "显示字幕");
                        if Self::subtitle_encoding_control(
                            ui,
                            "subtitle_menu_encoding",
                            &mut self.subtitle_encoding,
                        ) {
                            self.subtitle_encoding_changed = true;
                        }
                        if self.subtitle_loading {
                            ui.label("正在加载内嵌字幕…");
                        }
                        if !self.subtitle_tracks.is_empty() {
                            ui.separator();
                            ui.label("字幕轨道");
                            if ui
                                .add_enabled(
                                    self.external_subtitle_available,
                                    egui::Button::new("外挂字幕")
                                        .selected(self.subtitle_track.is_none()),
                                )
                                .clicked()
                            {
                                self.subtitle_track_selected = Some(None);
                                ui.close_menu();
                            }
                            for track in &self.subtitle_tracks {
                                if ui
                                    .add_enabled(
                                        track.supported,
                                        egui::Button::new(&track.label)
                                            .selected(self.subtitle_track == Some(track.index)),
                                    )
                                    .clicked()
                                {
                                    self.subtitle_track_selected = Some(Some(track.index));
                                    ui.close_menu();
                                }
                            }
                        }
                        ui.add(
                            egui::Slider::new(&mut self.subtitle_delay, -30.0..=30.0)
                                .suffix(" 秒")
                                .text("字幕延迟"),
                        );
                        ui.add(
                            egui::Slider::new(&mut self.subtitle_size, 12.0..=48.0)
                                .suffix(" px")
                                .text("字幕字号"),
                        );
                        ui.horizontal(|ui| {
                            ui.label("字幕颜色");
                            ui.selectable_value(
                                &mut self.subtitle_color,
                                SubtitleColor::White,
                                "白",
                            );
                            ui.selectable_value(
                                &mut self.subtitle_color,
                                SubtitleColor::Yellow,
                                "黄",
                            );
                        });
                        ui.add(
                            egui::Slider::new(&mut self.subtitle_background, 0.0..=1.0)
                                .text("背景不透明度"),
                        );
                        ui.add(
                            egui::Slider::new(&mut self.subtitle_offset, 0.0..=200.0)
                                .suffix(" px")
                                .text("向上偏移"),
                        );
                        if ui.button("重置字幕设置").clicked() {
                            self.subtitle_delay = 0.0;
                            self.subtitle_size = 22.0;
                            self.subtitle_color = SubtitleColor::White;
                            self.subtitle_background = 110.0 / 255.0;
                            self.subtitle_offset = 0.0;
                        }
                    });
                    ui.menu_button("A-B 循环", |ui| {
                        ui.set_min_width(190.0);
                        let start = self
                            .loop_start
                            .map(Self::fmt_time)
                            .unwrap_or_else(|| "未设置".into());
                        let end = self
                            .loop_end
                            .map(Self::fmt_time)
                            .unwrap_or_else(|| "未设置".into());
                        ui.label(format!("A: {start}    B: {end}"));
                        if ui
                            .add_enabled(self.duration > 0.0, egui::Button::new("将当前位置设为 A"))
                            .clicked()
                        {
                            self.loop_start = Some(self.position);
                            self.loop_end = None;
                        }
                        let can_set_end = self
                            .loop_start
                            .is_some_and(|start| self.position > start + 0.1);
                        if ui
                            .add_enabled(can_set_end, egui::Button::new("将当前位置设为 B"))
                            .clicked()
                        {
                            self.loop_end = Some(self.position);
                        }
                        if ui.button("取消循环").clicked() {
                            self.loop_start = None;
                            self.loop_end = None;
                        }
                    });
                    ui.menu_button("画面", |ui| {
                        ui.add_enabled_ui(!self.is_360, |ui| {
                            ui.selectable_value(&mut self.aspect_mode, AspectMode::Fit, "适应窗口");
                            ui.selectable_value(
                                &mut self.aspect_mode,
                                AspectMode::Fill,
                                "填充窗口（裁剪）",
                            );
                            ui.selectable_value(
                                &mut self.aspect_mode,
                                AspectMode::Stretch,
                                "拉伸填充",
                            );
                            ui.separator();
                            ui.label("画面旋转");
                            ui.selectable_value(&mut self.rotation, Rotation::None, "原始方向");
                            ui.selectable_value(
                                &mut self.rotation,
                                Rotation::Clockwise90,
                                "顺时针 90°",
                            );
                            ui.selectable_value(
                                &mut self.rotation,
                                Rotation::Clockwise180,
                                "旋转 180°",
                            );
                            ui.selectable_value(
                                &mut self.rotation,
                                Rotation::Clockwise270,
                                "逆时针 90°",
                            );
                        });
                        if self.is_360 {
                            ui.label("画面适配和旋转仅适用于普通视频");
                        }
                    });
                    // ── Audio/video track combos ──────────────
                    if self.audio_tracks.len() > 1 {
                        let label = self
                            .audio_track
                            .map(|t| format!("音轨 {t}"))
                            .unwrap_or_else(|| "音轨: 默认".to_string());
                        egui::ComboBox::from_id_salt("audio_track")
                            .selected_text(label)
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(self.audio_track.is_none(), "默认")
                                    .clicked()
                                {
                                    self.audio_track = None;
                                    self.audio_track_changed = true;
                                }
                                for t in &self.audio_tracks {
                                    if ui
                                        .selectable_label(
                                            self.audio_track == Some(t.index),
                                            t.label("音轨"),
                                        )
                                        .clicked()
                                    {
                                        self.audio_track = Some(t.index);
                                        self.audio_track_changed = true;
                                    }
                                }
                            });
                    }
                    if self.video_tracks.len() > 1 {
                        let label = self
                            .video_track
                            .map(|t| format!("视频轨 {t}"))
                            .unwrap_or_else(|| "视频轨: 默认".to_string());
                        egui::ComboBox::from_id_salt("video_track")
                            .selected_text(label)
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(self.video_track.is_none(), "默认")
                                    .clicked()
                                {
                                    self.video_track = None;
                                    self.video_track_changed = true;
                                }
                                for t in &self.video_tracks {
                                    if ui
                                        .selectable_label(
                                            self.video_track == Some(t.index),
                                            t.label("视频轨"),
                                        )
                                        .clicked()
                                    {
                                        self.video_track = Some(t.index);
                                        self.video_track_changed = true;
                                    }
                                }
                            });
                    }

                    // ── 360° toggle ───────────────────────────
                    if ui
                        .add_sized(
                            [58.0, 24.0],
                            egui::Button::new("360°").selected(self.is_360),
                        )
                        .on_hover_text("切换普通 / 360° 播放")
                        .clicked()
                    {
                        self.is_360 = !self.is_360;
                    }

                    // ── Speed (combo) ─────────────────────────
                    let speed_label = if (self.speed - 1.0).abs() < 0.01 {
                        "1×".to_string()
                    } else {
                        format!("{}×", self.speed)
                    };
                    egui::ComboBox::from_id_salt("speed")
                        .selected_text(speed_label)
                        .show_ui(ui, |ui| {
                            for s in PLAYBACK_SPEEDS {
                                let label = if (s - 1.0).abs() < 0.01 {
                                    "1×".to_string()
                                } else {
                                    format!("{s}×")
                                };
                                if ui
                                    .selectable_label((self.speed - s).abs() < 0.01, label)
                                    .clicked()
                                {
                                    self.speed = s;
                                    self.speed_changed = true;
                                }
                            }
                        });

                    // ── Open file / folder (icons) ──────────
                    let open = ui.button("打开").on_hover_text("打开文件 (O)");
                    if open.clicked() {
                        self.open_file_clicked = true;
                    }
                    let open_folder = ui.button("文件夹").on_hover_text("打开文件夹");
                    if open_folder.clicked() {
                        self.open_folder_clicked = true;
                    }
                });
            });

        // ── Bottom controls (Windows Media Player layout) ─────────
        // WMP has the seek bar as a thin full-width strip ABOVE the
        // transport row: play/pause on the left, time/volume/fullscreen
        // on the right.
        egui::TopBottomPanel::bottom("controls")
            .frame(egui::Frame {
                fill: panel_color,
                inner_margin: egui::Margin::symmetric(14.0, 8.0),
                ..Default::default()
            })
            .show(ctx, |ui| {
                // ── Seek bar (custom, full width strip) ─────────────
                // Hand-painted instead of egui::Slider: egui 0.29 only
                // supports TRAILING fill (colors the part after the
                // handle) while a media player should fill the PLAYED
                // portion.  Click or drag anywhere on the bar to seek.
                let dur = self.duration.max(1.0);
                let (bar_rect, seek_response) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width().max(1.0), 18.0),
                    egui::Sense::click_and_drag(),
                );

                let accent = ui.visuals().selection.bg_fill;
                let base_frac = ((self.position / dur).clamp(0.0, 1.0)) as f32;
                let mut target_frac = base_frac;

                if seek_response.drag_started() {
                    self.seeking = true;
                    self.drag_start_pos = self.position; // pre-drag position
                }
                if self.seeking
                    && let Some(p) = seek_response.interact_pointer_pos()
                {
                    target_frac =
                        ((p.x - bar_rect.left()) / bar_rect.width().max(1.0)).clamp(0.0, 1.0);
                    // Live-update the time display during the drag.
                    self.position = target_frac as f64 * dur;
                }
                if seek_response.drag_stopped() {
                    self.seeking = false;
                    // Compare against the pre-drag position.
                    if (self.position - self.drag_start_pos).abs() > 0.2 {
                        self.seek_to = Some(self.position);
                    }
                }

                // Plain click (press/release without dragging) seeks
                // immediately to the clicked position.
                if seek_response.clicked()
                    && let Some(p) = seek_response.interact_pointer_pos()
                {
                    let frac =
                        ((p.x - bar_rect.left()) / bar_rect.width().max(1.0)).clamp(0.0, 1.0);
                    let t = frac as f64 * dur;
                    if (t - self.position).abs() > 0.2 {
                        self.seek_to = Some(t);
                    }
                }

                // ── Paint: rail, played fill, handle ──────────────
                let rail_h = 6.0;
                let rail = egui::Rect::from_center_size(
                    bar_rect.center(),
                    egui::vec2(bar_rect.width(), rail_h),
                );
                let rounding = egui::Rounding::same(rail_h / 2.0);
                ui.painter()
                    .rect_filled(rail, rounding, ui.visuals().widgets.inactive.bg_fill);
                let played_w = (bar_rect.width() * target_frac).max(rail_h / 2.0);
                let played = egui::Rect::from_min_max(
                    rail.min,
                    egui::pos2(rail.min.x + played_w, rail.max.y),
                );
                ui.painter().rect_filled(played, rounding, accent);
                let hovered = seek_response.hovered() || self.seeking;
                let handle_r = if hovered { 7.0 } else { 5.0 };
                let cx = rail.min.x + bar_rect.width() * target_frac;
                let handle_c = egui::pos2(cx, bar_rect.center().y);
                ui.painter().circle_filled(handle_c, handle_r, accent);
                if hovered {
                    ui.painter().circle_stroke(
                        handle_c,
                        handle_r + 2.0,
                        egui::Stroke::new(1.5_f32, egui::Color32::WHITE),
                    );
                }

                // ── Seek time bubble + thumbnail preview ────────
                // Follows the pointer above the bar with the target time and
                // (once the background decoder has caught up) a frame from
                // that part of the video.
                let show_preview = self.seeking || seek_response.hovered();
                if show_preview {
                    let pointer = seek_response
                        .hover_pos()
                        .or_else(|| ctx.pointer_latest_pos());
                    if let Some(p) = pointer {
                        // Value at the pointer: map x across the rail.
                        let rect = seek_response.rect;
                        let frac = ((p.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0);
                        let t = if self.seeking {
                            self.position
                        } else {
                            frac as f64 * dur
                        }
                        .clamp(0.0, dur);
                        let bucket = (t / THUMB_STEP).floor() as u64;

                        // Ask the app for a thumbnail if this bucket hasn't
                        // been decoded yet.  Retry stale requests after a
                        // short delay (the service coalesces anyway, so
                        // rapid mouse movement only decodes the last one).
                        if !self.file_path.is_empty() && !self.thumb_cache.contains_key(&bucket) {
                            let should_request = match &self.thumb_last_req {
                                Some((path, b, at)) => {
                                    path != &self.file_path
                                        || *b != bucket
                                        || at.elapsed() >= THUMB_RETRY
                                }
                                None => true,
                            };
                            if should_request {
                                self.thumb_last_req =
                                    Some((self.file_path.clone(), bucket, Instant::now()));
                                self.thumbnail_request = Some(t);
                            }
                        }

                        let thumb = self.thumb_cache.get(&bucket).cloned();

                        // Anchor the popup ABOVE the pointer with its bottom
                        // edge just clear of the seek bar.  If it overlaps
                        // the bar, the Area steals hover from the seek bar,
                        // the preview disappears, hover returns, and the
                        // thumbnail flashes on/off at every frame.
                        let popup_half_w = 88.0;
                        let screen = ctx.screen_rect();
                        let bubble_x =
                            p.x.max(screen.left() + popup_half_w + 4.0)
                                .min(screen.right() - popup_half_w - 4.0);
                        let bubble_pos = egui::pos2(bubble_x, rect.top() - 6.0);
                        let thumb_size = egui::vec2(160.0, 90.0);
                        egui::Area::new(egui::Id::new("seek_preview"))
                            .fixed_pos(bubble_pos)
                            .pivot(egui::Align2::CENTER_BOTTOM)
                            .order(egui::Order::Foreground)
                            .show(ctx, |ui| {
                                egui::Frame::popup(ui.style())
                                    .fill(egui::Color32::from_black_alpha(210))
                                    .rounding(egui::Rounding::same(4.0))
                                    .inner_margin(egui::Margin::symmetric(8.0, 4.0))
                                    .show(ui, |ui| {
                                        ui.label(
                                            egui::RichText::new(Self::fmt_time(t))
                                                .family(egui::FontFamily::Monospace)
                                                .size(12.0)
                                                .color(egui::Color32::WHITE),
                                        );
                                        ui.add_space(4.0);
                                        // Always allocate the same thumbnail
                                        // rect so the popup size never
                                        // changes when the image arrives.
                                        let (thumb_rect, _) = ui
                                            .allocate_exact_size(thumb_size, egui::Sense::hover());
                                        if let Some(tex) = &thumb {
                                            ui.put(
                                                thumb_rect,
                                                egui::Image::new(tex)
                                                    .fit_to_exact_size(thumb_size)
                                                    .rounding(egui::Rounding::same(3.0)),
                                            );
                                        } else {
                                            ui.painter().rect_filled(
                                                thumb_rect,
                                                egui::Rounding::same(3.0),
                                                egui::Color32::from_black_alpha(60),
                                            );
                                        }
                                    });
                            });
                    }
                }

                ui.add_space(3.0);

                // ── Transport row ────────────────────────────────
                ui.horizontal_wrapped(|ui| {
                    // Left transport cluster
                    let prev = Self::icon_button(ui, "|<", 12.0, "上一个视频 ([)");
                    if prev.clicked() {
                        self.prev_clicked = true;
                    }
                    let pp_icon = if self.playing { "⏸" } else { "▶" };
                    let pp = Self::icon_button(
                        ui,
                        pp_icon,
                        16.0,
                        if self.playing {
                            "暂停 (空格)"
                        } else {
                            "播放 (空格)"
                        },
                    );
                    if pp.clicked() {
                        self.playing = !self.playing;
                    }
                    let next = Self::icon_button(ui, ">|", 12.0, "下一个视频 (])");
                    if next.clicked() {
                        self.next_clicked = true;
                    }
                    if Self::icon_button(ui, ">|·", 12.0, "下一帧 (.)").clicked() {
                        self.step_clicked = true;
                    }

                    // Resume from the saved position — shown only when a
                    // position was remembered for this file.  Opening a
                    // video always starts at 0; resuming is explicit.
                    if self.resume_available {
                        let label = format!("续播 {}", Self::fmt_time(self.resume_position));
                        let resume = ui
                            .add_sized(
                                [100.0, 26.0],
                                egui::Button::new(egui::RichText::new(label).size(12.0))
                                    .rounding(3.0),
                            )
                            .on_hover_text("从上次的位置继续播放");
                        if resume.clicked() {
                            self.resume_clicked = true;
                        }
                    }

                    // Right cluster (time · volume · fullscreen)
                    // Night mode limiter toggle
                    let night_label = "夜";
                    let night_color = if self.night_mode {
                        Some(egui::Color32::from_rgb(80, 200, 120))
                    } else {
                        None
                    };
                    let mut night_btn =
                        egui::Button::new(egui::RichText::new(night_label).size(14.0))
                            .rounding(3.0);
                    if let Some(c) = night_color {
                        night_btn = night_btn.fill(c);
                    }
                    let night = ui
                        .add_sized([30.0, 24.0], night_btn)
                        .on_hover_text("夜间模式 (N)");
                    if night.clicked() {
                        self.night_mode = !self.night_mode;
                        self.night_mode_changed = true;
                    }

                    // Fullscreen
                    let fs_hint = if self.is_fullscreen {
                        "退出全屏 (F)"
                    } else {
                        "全屏 (F)"
                    };
                    let fs = Self::icon_button(ui, "⛶", 14.0, fs_hint);
                    if fs.clicked() {
                        self.fullscreen_clicked = true;
                    }

                    // Volume slider
                    ui.spacing_mut().slider_width = 72.0;
                    let vol = ui
                        .add(
                            egui::Slider::new(&mut self.volume, 0.0..=1.0)
                                .show_value(false)
                                .text(""),
                        )
                        .on_hover_text(format!("音量 {}%", (self.volume * 100.0).round() as i32));
                    if vol.drag_started() || vol.changed() {
                        if self.volume > 0.0 {
                            self.muted = false;
                            self.last_volume = self.volume;
                        } else {
                            self.muted = true;
                        }
                        self.volume_changed = true;
                    }

                    // Volume icon = mute toggle
                    let vol_icon = if self.muted || self.volume <= 0.001 {
                        "静音"
                    } else {
                        "音量"
                    };
                    let vicon = ui
                        .add_sized(
                            [40.0, 24.0],
                            egui::Button::new(egui::RichText::new(vol_icon).size(14.0))
                                .frame(false),
                        )
                        .on_hover_text("切换静音 (M)");
                    if vicon.clicked() {
                        self.mute_clicked = true;
                    }

                    // Playlist mode label
                    if ui
                        .button(&self.playlist_mode_label)
                        .on_hover_text("切换播放模式 (L)")
                        .clicked()
                    {
                        self.playlist_mode_clicked = true;
                    }

                    // Time display
                    ui.label(
                        egui::RichText::new(format!(
                            "{} / {}",
                            Self::fmt_time(self.position),
                            Self::fmt_time(self.duration),
                        ))
                        .family(egui::FontFamily::Monospace)
                        .size(12.0)
                        .color(if is_dark {
                            egui::Color32::LIGHT_GRAY
                        } else {
                            egui::Color32::DARK_GRAY
                        }),
                    );
                });
            });

        if self.settings_visible {
            let mut open = self.settings_visible;
            let old_theme = self.theme;
            egui::Window::new("播放设置")
                .open(&mut open)
                .resizable(false)
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .max_height((ctx.screen_rect().height() - 80.0).max(80.0))
                        .show(ui, |ui| {
                            ui.label("播放");
                            if ui
                                .add(
                                    egui::Slider::new(&mut self.volume, 0.0..=1.0)
                                        .text("音量")
                                        .custom_formatter(|value, _| {
                                            format!("{:.0}%", value * 100.0)
                                        }),
                                )
                                .changed()
                            {
                                self.muted = self.volume <= 0.001;
                                if !self.muted {
                                    self.last_volume = self.volume;
                                }
                                self.volume_changed = true;
                            }
                            egui::ComboBox::from_id_salt("settings_speed")
                                .selected_text(format!("{}×", self.speed))
                                .show_ui(ui, |ui| {
                                    for speed in PLAYBACK_SPEEDS {
                                        if ui
                                            .selectable_value(
                                                &mut self.speed,
                                                speed,
                                                format!("{speed}×"),
                                            )
                                            .changed()
                                        {
                                            self.speed_changed = true;
                                        }
                                    }
                                });
                            if ui.checkbox(&mut self.night_mode, "夜间模式").changed() {
                                self.night_mode_changed = true;
                            }
                            ui.collapsing("均衡器", |ui| {
                                for (gain, label) in self
                                    .equalizer
                                    .iter_mut()
                                    .zip(["60 Hz", "250 Hz", "1 kHz", "4 kHz", "12 kHz"])
                                {
                                    if ui
                                        .add(
                                            egui::Slider::new(
                                                gain,
                                                -EQUALIZER_GAIN_LIMIT..=EQUALIZER_GAIN_LIMIT,
                                            )
                                            .suffix(" dB")
                                            .text(label),
                                        )
                                        .changed()
                                    {
                                        self.equalizer_changed = true;
                                    }
                                }
                                ui.label("超过输出采样率一半的频段不生效。");
                                if ui.button("重置均衡器").clicked() {
                                    self.equalizer = [0.0; 5];
                                    self.equalizer_changed = true;
                                }
                            });
                            ui.separator();
                            ui.horizontal(|ui| {
                                ui.label("界面主题");
                                ui.selectable_value(&mut self.theme, Theme::Dark, "深色");
                                ui.selectable_value(&mut self.theme, Theme::Light, "浅色");
                            });
                            ui.separator();
                            ui.label("字幕");
                            ui.checkbox(&mut self.subtitles_enabled, "显示字幕");
                            if Self::subtitle_encoding_control(
                                ui,
                                "settings_subtitle_encoding",
                                &mut self.subtitle_encoding,
                            ) {
                                self.subtitle_encoding_changed = true;
                            }
                            ui.add(
                                egui::Slider::new(&mut self.subtitle_delay, -30.0..=30.0)
                                    .suffix(" 秒")
                                    .text("延迟"),
                            );
                            ui.add(
                                egui::Slider::new(&mut self.subtitle_size, 12.0..=48.0)
                                    .suffix(" px")
                                    .text("字号"),
                            );
                            ui.horizontal(|ui| {
                                ui.label("颜色");
                                ui.selectable_value(
                                    &mut self.subtitle_color,
                                    SubtitleColor::White,
                                    "白色",
                                );
                                ui.selectable_value(
                                    &mut self.subtitle_color,
                                    SubtitleColor::Yellow,
                                    "黄色",
                                );
                            });
                            ui.add(
                                egui::Slider::new(&mut self.subtitle_background, 0.0..=1.0)
                                    .text("背景不透明度"),
                            );
                            ui.add(
                                egui::Slider::new(&mut self.subtitle_offset, 0.0..=200.0)
                                    .suffix(" px")
                                    .text("向上偏移"),
                            );
                        });
                });
            self.settings_visible = open;
            if self.theme != old_theme {
                apply_style(ctx, self.theme);
            }
        }

        if self.playlist_visible {
            egui::SidePanel::right("playlist")
                .resizable(true)
                .default_width(260.0)
                .min_width(180.0)
                .frame(egui::Frame {
                    fill: panel_color,
                    inner_margin: egui::Margin::same(12.0),
                    ..Default::default()
                })
                .show(ctx, |ui| {
                    ui.heading("播放列表");
                    ui.label(egui::RichText::new(format!("{} 个项目", self.playlist.len())).weak());
                    ui.horizontal(|ui| {
                        if ui.button("添加文件").clicked() {
                            self.playlist_action = Some(PlaylistAction::Add);
                        }
                        if ui
                            .button("清空")
                            .on_hover_text("清空列表，不停止当前播放")
                            .clicked()
                        {
                            self.playlist_action = Some(PlaylistAction::Clear);
                        }
                    });
                    ui.separator();
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        for (index, path) in self.playlist.iter().enumerate() {
                            let name = std::path::Path::new(path)
                                .file_name()
                                .map(|name| name.to_string_lossy())
                                .unwrap_or_else(|| path.as_str().into());
                            ui.horizontal(|ui| {
                                let width = (ui.available_width() - 34.0).max(40.0);
                                let title =
                                    egui::RichText::new(name).color(ui.visuals().text_color());
                                if ui
                                    .add_sized(
                                        [width, 26.0],
                                        egui::Button::new(title)
                                            .selected(Some(index) == self.playlist_index)
                                            .truncate(),
                                    )
                                    .on_hover_text(path)
                                    .clicked()
                                {
                                    self.playlist_selected = Some(index);
                                }
                                ui.menu_button("...", |ui| {
                                    if ui
                                        .add_enabled(index > 0, egui::Button::new("上移"))
                                        .clicked()
                                    {
                                        self.playlist_action = Some(PlaylistAction::MoveUp(index));
                                        ui.close_menu();
                                    }
                                    if ui
                                        .add_enabled(
                                            index + 1 < self.playlist.len(),
                                            egui::Button::new("下移"),
                                        )
                                        .clicked()
                                    {
                                        self.playlist_action =
                                            Some(PlaylistAction::MoveDown(index));
                                        ui.close_menu();
                                    }
                                    if ui.button("移除").clicked() {
                                        self.playlist_action = Some(PlaylistAction::Remove(index));
                                        ui.close_menu();
                                    }
                                });
                            });
                        }
                    });
                });
        }

        if let Some(message) = &self.notice_message {
            egui::Area::new(egui::Id::new("operation_notice"))
                .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 60.0))
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.label(message);
                    });
                });
        }

        if let Some(message) = &self.error_message {
            egui::Area::new(egui::Id::new("playback_error"))
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style())
                        .inner_margin(egui::Margin::same(18.0))
                        .show(ui, |ui| {
                            ui.heading("操作失败");
                            ui.label(message);
                            if self.error_dismissible && ui.button("关闭").clicked() {
                                self.error_dismiss_clicked = true;
                            }
                        });
                });
        } else if self.file_name.is_empty() && !self.buffering && !self.audio_only {
            egui::Area::new(egui::Id::new("empty_player"))
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .show(ctx, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.heading(
                            egui::RichText::new("OMNIVIEW")
                                .size(30.0)
                                .strong()
                                .color(egui::Color32::WHITE),
                        );
                        ui.label(
                            egui::RichText::new("打开媒体，开始播放").color(egui::Color32::WHITE),
                        );
                        ui.add_space(12.0);
                        if ui.button("打开文件").clicked() {
                            self.open_file_clicked = true;
                        }
                        ui.label(
                            egui::RichText::new("或将文件拖入窗口")
                                .color(egui::Color32::LIGHT_GRAY),
                        );
                    });
                });
        }

        self.draw_subtitle();

        // ── Buffering hint: centered over the video ────────────
        // Drawn on a dark rounded panel so it stays readable over any
        // video content.
        if self.buffering {
            egui::Area::new(egui::Id::new("buffering_hint"))
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, -40.0))
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style())
                        .fill(egui::Color32::from_black_alpha(180))
                        .rounding(egui::Rounding::same(8.0))
                        .inner_margin(egui::Margin::symmetric(20.0, 12.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.add_space(10.0);
                                ui.label(egui::RichText::new("缓冲中…").size(16.0).strong());
                            });
                        });
                });
        }

        self.handle_video_double_click();
        ctx.end_pass()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_remain_visible_at_narrow_window_widths() {
        for width in [320.0, 640.0, 1280.0] {
            let ctx = Context::default();
            let mut ui = PlayerUI::new(&ctx);
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 900.0));
            let mut output = None;
            for _ in 0..2 {
                ctx.begin_pass(egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                });
                output = Some(ui.update());
            }
            let output = output.unwrap();
            for label in ["最近播放", "设置", "字幕", "画面", "打开", "文件夹", "顺序"]
            {
                let shape = output
                    .shapes
                    .iter()
                    .find_map(|clipped| match &clipped.shape {
                        egui::Shape::Text(text) if text.galley.job.text == label => {
                            Some((text, clipped.clip_rect))
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("missing {label} at width {width}"));
                let rect = egui::Rect::from_min_size(shape.0.pos, shape.0.galley.size());
                assert!(
                    screen.contains_rect(rect) && shape.1.contains_rect(rect),
                    "{label} is clipped at width {width}: {rect:?}, clip {:?}",
                    shape.1
                );
            }
        }
    }

    #[test]
    fn settings_window_exposes_playback_and_subtitle_controls() {
        let ctx = Context::default();
        let mut ui = PlayerUI::new(&ctx);
        ui.settings_visible = true;
        ctx.begin_pass(egui::RawInput::default());
        ui.update();
        ctx.begin_pass(egui::RawInput::default());
        let output = ui.update();
        for label in [
            "播放设置",
            "夜间模式",
            "均衡器",
            "显示字幕",
            "外挂字幕编码（切换后重新加载）",
        ] {
            assert!(
                output.shapes.iter().any(|shape| matches!(
                    &shape.shape,
                    egui::Shape::Text(text) if text.galley.job.text == label
                )),
                "missing {label}"
            );
        }
    }

    #[test]
    fn subtitle_encoding_can_be_selected_in_settings() {
        let ctx = Context::default();
        let mut ui = PlayerUI::new(&ctx);
        ui.settings_visible = true;
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 900.0));
        let render = |ui: &mut PlayerUI, events| {
            ctx.begin_pass(egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            });
            ui.update()
        };
        let click_label = |ui: &mut PlayerUI, label: &str| {
            let output = render(ui, Vec::new());
            let pos = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.job.text == label => {
                        Some(text.pos + text.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {label}"));
            for pressed in [true, false] {
                render(
                    ui,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
        };
        render(&mut ui, Vec::new());
        click_label(&mut ui, SubtitleEncoding::Auto.label());
        click_label(&mut ui, SubtitleEncoding::Gb18030.label());
        assert_eq!(ui.subtitle_encoding, SubtitleEncoding::Gb18030);
        assert!(ui.subtitle_encoding_changed);
    }

    #[test]
    fn equalizer_reset_updates_settings() {
        let ctx = Context::default();
        let mut ui = PlayerUI::new(&ctx);
        ui.settings_visible = true;
        ui.equalizer = [3.0; 5];
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 900.0));
        let render = |ui: &mut PlayerUI, events| {
            ctx.begin_pass(egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            });
            ui.update()
        };
        let click_label = |ui: &mut PlayerUI, label: &str| {
            let output = render(ui, Vec::new());
            let pos = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.job.text == label => {
                        Some(text.pos + text.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {label}"));
            for pressed in [true, false] {
                render(
                    ui,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
        };
        render(&mut ui, Vec::new());
        click_label(&mut ui, "均衡器");
        for _ in 0..20 {
            render(&mut ui, Vec::new());
        }
        click_label(&mut ui, "重置均衡器");
        assert_eq!(ui.equalizer, [0.0; 5]);
        assert!(ui.equalizer_changed);
    }

    #[test]
    fn settings_button_works_at_narrow_width() {
        let ctx = Context::default();
        let mut ui = PlayerUI::new(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 900.0));
        let input = |events| egui::RawInput {
            screen_rect: Some(screen),
            events,
            ..Default::default()
        };
        ctx.begin_pass(input(Vec::new()));
        ui.update();
        ctx.begin_pass(input(Vec::new()));
        let output = ui.update();
        let pos = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.job.text == "设置" => {
                    Some(text.pos + text.galley.size() * 0.5)
                }
                _ => None,
            })
            .expect("settings button");
        for pressed in [true, false] {
            ctx.begin_pass(input(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]));
            ui.update();
        }
        assert!(ui.settings_visible);
    }

    #[test]
    fn rotation_control_only_changes_normal_video() {
        let ctx = Context::default();
        let mut ui = PlayerUI::new(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 900.0));
        let render = |ui: &mut PlayerUI, events| {
            ctx.begin_pass(egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            });
            ui.update()
        };
        let click_label = |ui: &mut PlayerUI, label: &str| {
            let output = render(ui, Vec::new());
            let pos = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.job.text == label => {
                        Some(text.pos + text.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {label}"));
            for pressed in [true, false] {
                render(
                    ui,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
        };
        render(&mut ui, Vec::new());
        click_label(&mut ui, "画面");
        click_label(&mut ui, "顺时针 90°");
        assert_eq!(ui.rotation, Rotation::Clockwise90);

        ui.is_360 = true;
        click_label(&mut ui, "逆时针 90°");
        assert_eq!(ui.rotation, Rotation::Clockwise90);
    }

    #[test]
    fn double_click_targets_video_without_triggering_controls() {
        fn double_click(ui: &mut PlayerUI, pos: egui::Pos2) {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 900.0));
            let ctx = ui.ctx.clone();
            ctx.begin_pass(egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            });
            ui.update();
            for (time, pressed) in [(0.1, true), (0.12, false), (0.2, true), (0.22, false)] {
                ctx.begin_pass(egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(time),
                    events: vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                });
                ui.update();
            }
        }

        let mut normal = PlayerUI::new(&Context::default());
        double_click(&mut normal, egui::pos2(30.0, 300.0));
        assert!(normal.fullscreen_clicked);
        assert!(!normal.reset_camera_clicked);

        let mut panoramic = PlayerUI::new(&Context::default());
        panoramic.is_360 = true;
        panoramic.ui_visible = false;
        double_click(&mut panoramic, egui::pos2(30.0, 300.0));
        assert!(panoramic.reset_camera_clicked);
        assert!(!panoramic.fullscreen_clicked);

        let mut controls = PlayerUI::new(&Context::default());
        double_click(&mut controls, egui::pos2(5.0, 5.0));
        assert!(!controls.fullscreen_clicked);
        assert!(!controls.reset_camera_clicked);
    }

    #[test]
    fn selecting_light_theme_updates_visuals() {
        let ctx = Context::default();
        let mut ui = PlayerUI::new(&ctx);
        ui.settings_visible = true;
        for _ in 0..2 {
            ctx.begin_pass(egui::RawInput::default());
            ui.update();
        }
        ctx.begin_pass(egui::RawInput::default());
        let output = ui.update();
        let pos = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.job.text == "浅色" => {
                    Some(text.pos + text.galley.size() * 0.5)
                }
                _ => None,
            })
            .expect("light theme option");
        for pressed in [true, false] {
            ctx.begin_pass(egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            });
            ui.update();
        }
        assert_eq!(ui.theme, Theme::Light);
        assert!(!ctx.style().visuals.dark_mode);
    }

    #[test]
    fn subtitles_remain_visible_when_controls_are_hidden() {
        let ctx = Context::default();
        let mut ui = PlayerUI::new(&ctx);
        ui.ui_visible = false;
        ui.subtitle_text = Some("Subtitle".to_string());
        ctx.begin_pass(egui::RawInput::default());
        let output = ui.update();
        assert!(!output.shapes.is_empty());

        ui.subtitle_text = None;
        ctx.begin_pass(egui::RawInput::default());
        assert!(ui.update().shapes.is_empty());
    }

    #[test]
    fn audio_identity_and_output_warning_survive_hidden_controls() {
        let ctx = Context::default();
        let mut ui = PlayerUI::new(&ctx);
        ui.ui_visible = false;
        ui.audio_only = true;
        ui.file_name = "song.wav".into();
        ui.warning_message = Some("音频不可用".into());
        ctx.begin_pass(egui::RawInput::default());
        ui.update();
        ctx.begin_pass(egui::RawInput::default());
        let output = ui.update();
        for label in ["song.wav", "音频不可用"] {
            assert!(output.shapes.iter().any(|shape| matches!(
                &shape.shape,
                egui::Shape::Text(text) if text.galley.job.text == label
            )));
        }
    }

    #[test]
    fn subtitle_style_changes_color_and_vertical_position() {
        let ctx = Context::default();
        let mut ui = PlayerUI::new(&ctx);
        ui.ui_visible = false;
        ui.subtitle_text = Some("Subtitle".into());
        let draw = |ui: &mut PlayerUI| {
            for _ in 0..2 {
                ctx.begin_pass(egui::RawInput::default());
                ui.update();
            }
            ctx.begin_pass(egui::RawInput::default());
            ui.update()
                .shapes
                .into_iter()
                .find_map(|shape| match shape.shape {
                    egui::Shape::Text(text) if text.galley.job.text == "Subtitle" => {
                        Some((text.pos, text.galley.job.sections[0].format.color))
                    }
                    _ => None,
                })
                .expect("subtitle")
        };
        let (original, color) = draw(&mut ui);
        assert_eq!(color, egui::Color32::WHITE);
        ui.subtitle_color = SubtitleColor::Yellow;
        ui.subtitle_offset = 50.0;
        let (shifted, color) = draw(&mut ui);
        assert_eq!(color, egui::Color32::YELLOW);
        assert!((original.y - shifted.y - 50.0).abs() < 1.0);
    }

    #[test]
    fn mute_restores_last_adjusted_volume() {
        let ctx = Context::default();
        let mut ui = PlayerUI::new(&ctx);
        ui.set_volume(0.35);
        ui.toggle_mute();
        assert_eq!(ui.volume, 0.0);
        ui.toggle_mute();
        assert_eq!(ui.volume, 0.35);
        ui.set_volume(0.0);
        ui.toggle_mute();
        assert_eq!(ui.volume, 0.35);
        ui.set_volume(0.0);
        ui.set_last_audible_volume(0.6);
        ui.toggle_mute();
        assert_eq!(ui.volume, 0.6);
    }
}
