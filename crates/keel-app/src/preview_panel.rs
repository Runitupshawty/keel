//! Preview panel (right side, F3): follows the active pane's cursor,
//! renders on `worker::spawn_previewer` and keeps the last 64 previews. Audio files play
//! here (the video player's sound path), stopped when the selection moves or the panel
//! closes.

use crate::i18n::tr;
use crate::video_player::{clock_text, Cmd, Transport, VideoPlayer};
use crate::view_details::{date_text, size_text};
use crate::worker::PreviewJob;
use crossbeam_channel::Sender;
use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, RichText, TextureHandle};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
use egui_extras::{Column, TableBuilder};
use keel_preview::{DocBlock, Preview, Rgba};
use keel_vfs::{Entry, Kind, Router, VPath};
use std::collections::HashMap;
use std::sync::Arc;

pub const CACHE: usize = 64;
/// The cache also stays under this many bytes of decoded previews.
pub const CACHE_BYTES: usize = 256 * 1024 * 1024;
/// PDF pages render at the panel width rounded up to this step, so widening the panel
/// re-renders them sharp while small drags reuse the cached page.
pub const WIDTH_STEP: u32 = 256;
/// Table previews show at most this many columns.
pub const MAX_TABLE_COLS: usize = 64;
/// Shown (and toasted) for password-protected archive entries.
pub const LOCKED: &str = "Password-protected archive entries cannot be opened";
/// base16-ocean.dark background: the text previewer's span colours are made for it.
const CODE_BG: Color32 = Color32::from_rgb(0x2b, 0x30, 0x3b);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PreviewKey {
    pub path: VPath,
    pub mtime: u64,
    pub size: u64,
    pub page: u32,
    /// Render width bucket (PDF pages in the panel); 0 when the width does not matter.
    pub width: u32,
}

impl PreviewKey {
    pub fn of(entry: &Entry, page: u32, width: u32) -> Self {
        Self {
            path: entry.path.clone(),
            mtime: entry
                .modified
                .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs()),
            size: entry.size,
            page,
            width,
        }
    }
}

/// The render width bucket for `entry` at a panel `width_px` wide (see `WIDTH_STEP`).
pub fn width_bucket(entry: &Entry, width_px: u32) -> u32 {
    if entry.ext.eq_ignore_ascii_case("pdf") {
        width_px.max(1).div_ceil(WIDTH_STEP) * WIDTH_STEP
    } else {
        0
    }
}

/// Rough decoded size of a preview, for the cache budget.
fn weight(p: &Preview) -> usize {
    let rgba = |r: &Rgba| r.data.len();
    match p {
        Preview::Image(r) | Preview::Pdf { image: r, .. } | Preview::Video { thumb: r, .. } => {
            rgba(r)
        }
        Preview::Audio { cover, wave, .. } => cover.iter().chain(wave).map(rgba).sum(),
        Preview::Font { sample, .. } => rgba(sample),
        Preview::Text { lines, .. } => lines
            .iter()
            .flat_map(|l| l.iter().map(|(_, s)| s.len() + 8))
            .sum(),
        Preview::Markdown(s) => s.len(),
        Preview::Table { headers, rows, .. } => rows
            .iter()
            .chain([headers])
            .flat_map(|r| r.iter().map(|c| c.len() + 24))
            .sum(),
        Preview::Doc { blocks } => blocks
            .iter()
            .map(|b| match b {
                DocBlock::Image(r) => rgba(r),
                DocBlock::Heading(_, s) | DocBlock::Para(s) => s.len(),
                DocBlock::Table(t) => t.iter().flatten().map(String::len).sum(),
            })
            .sum(),
        Preview::Hex { head, .. } => head.len(),
        _ => 0,
    }
}

pub struct PreviewPanel {
    pub open: bool,
    /// Task 59: Preview or Inspector.
    pub tab: crate::inspector::PanelTab,
    pub inspector: crate::inspector::Inspector,
    pub key: Option<PreviewKey>,
    pub current: Option<Preview>,
    pub page: u32,
    pub tex: Option<TextureHandle>,
    pub md_cache: CommonMarkCache,
    /// Panel width in physical pixels (last frame): the render size of new requests.
    pub width_px: u32,
    /// Larger files show "too large" without being read (Settings, max preview size).
    pub max_bytes: u64,
    entry: Option<Entry>,
    /// The images of a Doc preview, or an audio file's waveform.
    doc_tex: Vec<TextureHandle>,
    /// Plays the shown audio file (after Play or a click on its waveform).
    player: Option<VideoPlayer>,
    /// Downloads a remote audio file to play it.
    pub router: Option<Arc<Router>>,
    /// Preview, last use, weight.
    cache: HashMap<PreviewKey, (Preview, u64, usize)>,
    cache_bytes: usize,
    clock: u64,
    jobs: Sender<PreviewJob>,
}

impl PreviewPanel {
    /// Drops what is shown and cached (after a crash); the next frame asks again.
    pub fn reset(&mut self) {
        self.key = None;
        self.current = None;
        self.page = 0;
        self.tex = None;
        self.entry = None;
        self.doc_tex.clear();
        self.player = None;
        self.cache.clear();
        self.cache_bytes = 0;
    }

    /// F3 / Ctrl+I: shows the panel on `tab`, or hides it when it already shows `tab`.
    pub fn toggle(&mut self, tab: crate::inspector::PanelTab) {
        self.open = !(self.open && self.tab == tab);
        self.tab = tab;
    }

    /// Stops the sound (the panel closed).
    pub fn stop_sound(&mut self) {
        self.player = None;
    }

    pub fn new(jobs: Sender<PreviewJob>) -> Self {
        Self {
            open: false,
            tab: Default::default(),
            inspector: Default::default(),
            key: None,
            current: None,
            page: 0,
            tex: None,
            md_cache: CommonMarkCache::default(),
            width_px: 480,
            max_bytes: keel_preview::MAX_PREVIEW_BYTES,
            entry: None,
            doc_tex: Vec::new(),
            player: None,
            router: None,
            cache: HashMap::new(),
            cache_bytes: 0,
            clock: 0,
            jobs,
        }
    }

    /// Shows `entry` (the active pane's cursor): from the cache, or asks the worker.
    /// True when it just refused a password-protected entry (once per selection).
    pub fn follow(&mut self, ctx: &egui::Context, entry: Option<&Entry>) -> bool {
        let Some(e) = entry else {
            self.entry = None;
            self.key = None;
            self.set(ctx, None);
            return false;
        };
        if self.entry.as_ref().map(|x| &x.path) != Some(&e.path) {
            self.page = 0;
        }
        let width = width_bucket(e, self.width_px);
        let key = PreviewKey::of(e, self.page, width);
        if self.key.as_ref() == Some(&key) {
            return false;
        }
        self.key = Some(key.clone());
        self.entry = Some(e.clone());
        self.player = None;
        self.set(ctx, None);
        if e.kind == Kind::Dir {
            return false;
        }
        if e.encrypted {
            self.set(ctx, Some(Preview::Error(LOCKED.into())));
            return true;
        }
        // `max_bytes` is at most 64 MB, so archive entries over the 1 GiB materialise
        // limit never reach `local_copy` either. PDFs and videos outside archives read
        // only a page or a frame, so their size does not matter.
        let streams = keel_preview::streams(&e.ext) && e.path.split_archive().is_none();
        if e.size > self.max_bytes && !streams {
            self.set(ctx, Some(Preview::TooLarge(e.size)));
            return false;
        }
        self.clock += 1;
        let cached = self.cache.get_mut(&key).map(|(p, used, _)| {
            *used = self.clock;
            p.clone()
        });
        match cached {
            Some(p) => self.set(ctx, Some(p)),
            None => {
                let px = if width > 0 {
                    width
                } else {
                    self.width_px.max(64)
                };
                let _ = self.jobs.send((key, e.clone(), px));
            }
        }
        false
    }

    /// A cached preview (hover previews), without touching what the panel shows.
    pub fn cached(&self, key: &PreviewKey) -> Option<&Preview> {
        self.cache.get(key).map(|(p, ..)| p)
    }

    /// Asks the worker for `e`'s preview at `px` (hover previews; the answer lands in the
    /// cache). False when `follow` would not read it either: too large for its kind.
    pub fn request(&self, key: &PreviewKey, e: &Entry, px: u32) -> bool {
        let streams = keel_preview::streams(&e.ext) && e.path.split_archive().is_none();
        if e.size > self.max_bytes && !streams {
            return false;
        }
        let _ = self.jobs.send((key.clone(), e.clone(), px.max(64)));
        true
    }

    /// A worker answer: cached, and shown if it is still the one wanted.
    pub fn insert(&mut self, ctx: &egui::Context, key: PreviewKey, preview: Preview) {
        if self.key.as_ref() == Some(&key) {
            self.set(ctx, Some(preview.clone()));
        }
        self.clock += 1;
        let w = weight(&preview);
        if let Some((_, _, old)) = self.cache.insert(key, (preview, self.clock, w)) {
            self.cache_bytes -= old;
        }
        self.cache_bytes += w;
        // Evict least recently used past 64 entries or 256 MB; the newest always stays.
        while self.cache.len() > 1 && (self.cache.len() > CACHE || self.cache_bytes > CACHE_BYTES) {
            // ponytail: O(n) scan over at most 64 entries.
            let Some(oldest) = self
                .cache
                .iter()
                .min_by_key(|(_, (_, used, _))| *used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some((_, _, w)) = self.cache.remove(&oldest) {
                self.cache_bytes -= w;
            }
        }
    }

    fn set(&mut self, ctx: &egui::Context, preview: Option<Preview>) {
        let name = self
            .key
            .as_ref()
            .map(|k| k.path.display())
            .unwrap_or_default();
        let load = |n: usize, r: &Rgba| texture(ctx, &format!("preview:{name}:{n}"), r);
        self.tex = match &preview {
            Some(
                Preview::Image(r) | Preview::Pdf { image: r, .. } | Preview::Video { thumb: r, .. },
            ) => load(0, r),
            Some(Preview::Audio { cover: Some(r), .. } | Preview::Font { sample: r, .. }) => {
                load(0, r)
            }
            _ => None,
        };
        self.doc_tex = match &preview {
            Some(Preview::Audio { wave: Some(r), .. }) => load(1, r).into_iter().collect(),
            Some(Preview::Doc { blocks }) => blocks
                .iter()
                .filter_map(|b| match b {
                    DocBlock::Image(r) => Some(r),
                    _ => None,
                })
                .enumerate()
                .filter_map(|(i, r)| load(i + 1, r))
                .collect(),
            _ => Vec::new(),
        };
        self.current = preview;
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, muted: Color32) {
        let Some(entry) = self.entry.clone() else {
            centered(ui, tr("preview_panel.select"), muted);
            return;
        };
        ui.add(egui::Label::new(RichText::new(entry.path.name()).strong()).truncate());
        let mut meta: Vec<String> = [size_text(&entry), date_text(&entry)]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        if let Some(Preview::Text {
            language,
            lines,
            truncated,
        }) = &self.current
        {
            let key = if *truncated {
                "preview_panel.first_lines"
            } else {
                "preview_panel.lines"
            };
            let n = tr(key).replace("{n}", &lines.len().to_string());
            meta.push(format!("{language} · {n}"));
        }
        ui.weak(meta.join("  ·  "));
        ui.separator();
        if entry.kind == Kind::Dir {
            centered(ui, tr("preview_panel.folder"), muted);
            return;
        }
        let Some(current) = &self.current else {
            ui.centered_and_justified(crate::anim::spinner);
            return;
        };
        match current {
            Preview::Text { lines, .. } => {
                // Selection highlight from a light theme under the dark code colours is
                // unreadable; code previews are not selectable.
                ui.style_mut().interaction.selectable_labels = false;
                text(ui, lines)
            }
            Preview::Markdown(md) => {
                // Keyed by path + mtime + size: parsed once, only visible blocks laid out.
                CommonMarkViewer::new().show_scrollable(
                    ("md", &self.key),
                    ui,
                    &mut self.md_cache,
                    md,
                );
            }
            Preview::Image(_) => {
                if let Some(t) = &self.tex {
                    egui::ScrollArea::vertical().show(ui, |ui| fit(ui, t));
                }
            }
            Preview::Pdf { pages, page, .. } => {
                let (pages, page) = (*pages, *page);
                ui.horizontal(|ui| {
                    if ui.add_enabled(page > 0, egui::Button::new("⏴")).clicked() {
                        self.page = page - 1;
                    }
                    ui.label(format!("page {} / {pages}", page + 1));
                    if ui
                        .add_enabled(page + 1 < pages, egui::Button::new("⏵"))
                        .clicked()
                    {
                        self.page = page + 1;
                    }
                });
                if let Some(t) = &self.tex {
                    egui::ScrollArea::vertical().show(ui, |ui| fit(ui, t));
                }
            }
            Preview::Video {
                duration_s, meta, ..
            } => {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    if let Some(t) = &self.tex {
                        fit(ui, t);
                    }
                    let s = duration_s.max(0.0) as u64;
                    ui.label(format!("{}:{:02}", s / 60, s % 60));
                    ui.weak(meta);
                });
            }
            Preview::Audio {
                duration_s,
                tags,
                meta,
                ..
            } => {
                let path = entry.path.clone();
                let router = self.router.clone();
                egui::ScrollArea::vertical().show(ui, |ui| {
                    if let Some(t) = &self.tex {
                        fit(ui, t);
                    }
                    for (label, value) in tags {
                        ui.horizontal_wrapped(|ui| {
                            ui.weak(label);
                            ui.label(value);
                        });
                    }
                    ui.weak(meta);
                    ui.add_space(6.0);
                    let resolve = || crate::video_player::resolve(router, path);
                    let wave = self.doc_tex.first();
                    audio_controls(ui, &mut self.player, resolve, wave, *duration_s);
                });
            }
            Preview::Font { name, info, .. } => {
                ui.strong(name);
                ui.weak(info);
                if let Some(t) = &self.tex {
                    egui::ScrollArea::vertical().show(ui, |ui| fit(ui, t));
                }
            }
            Preview::Table {
                headers,
                rows,
                truncated,
            } => table(ui, headers, rows, *truncated),
            Preview::Doc { blocks } => {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| doc(ui, blocks, &self.doc_tex));
            }
            Preview::Hex { head, size } => hex(ui, head, *size),
            Preview::TooLarge(n) => centered(
                ui,
                &tr("preview_panel.too_large")
                    .replace("{size}", &humansize::format_size(*n, humansize::DECIMAL)),
                muted,
            ),
            Preview::Unsupported => centered(ui, tr("preview_panel.unsupported"), muted),
            Preview::Missing(why) => centered(ui, why, muted),
            Preview::Error(e) => {
                centered(ui, &tr("preview_panel.failed").replace("{error}", e), muted)
            }
        }
    }
}

/// Play / Pause, the time, and the waveform (or a bar) to click to seek. The first Play or
/// click starts a player.
fn audio_controls(
    ui: &mut egui::Ui,
    player: &mut Option<VideoPlayer>,
    resolve: impl FnOnce() -> crate::video_player::Resolve,
    wave: Option<&TextureHandle>,
    duration: f64,
) {
    let pos = match player {
        Some(p) => {
            p.frame([1.0, 1.0]);
            p.position()
        }
        None => 0.0,
    };
    let dur = player
        .as_ref()
        .and_then(VideoPlayer::duration)
        .unwrap_or(duration);
    let playing = player.as_ref().is_some_and(|p| p.transport.playing);
    let mut cmd = None;
    ui.horizontal(|ui| {
        let (label, tip) = if playing {
            (
                tr("preview_panel.pause").to_owned(),
                tr("preview_panel.pause"),
            )
        } else {
            (
                format!("▶ {}", tr("preview_panel.play")),
                tr("preview_panel.play"),
            )
        };
        if ui.button(label).on_hover_text(tip).clicked() {
            cmd = Some(Cmd::Toggle);
        }
        ui.label(format!("{} / {}", clock_text(pos), clock_text(dur)));
    });
    let ppp = ui.ctx().pixels_per_point();
    let h = wave.map_or(10.0, |t| (t.size_vec2().y / ppp).clamp(24.0, 96.0));
    let (rect, resp) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), h), egui::Sense::click());
    let resp = resp.on_hover_text(tr("preview_panel.seek_tip"));
    let painter = ui.painter_at(rect);
    let visuals = ui.visuals();
    match wave {
        Some(t) => {
            let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            painter.image(t.id(), rect, uv, Color32::WHITE);
        }
        None => {
            painter.rect_filled(rect, 3.0, visuals.extreme_bg_color);
        }
    }
    if dur > 0.0 {
        let x = rect.left() + rect.width() * (pos / dur).clamp(0.0, 1.0) as f32;
        let played = egui::Rect::from_min_max(rect.min, egui::pos2(x, rect.bottom()));
        painter.rect_filled(played, 0.0, visuals.selection.bg_fill.gamma_multiply(0.35));
        painter.vline(x, rect.y_range(), visuals.selection.stroke);
        if resp.clicked() {
            if let Some(at) = resp.interact_pointer_pos() {
                let t = f64::from((at.x - rect.left()) / rect.width().max(1.0)) * dur;
                cmd = Some(Cmd::Seek(t));
            }
        }
    }
    if let Some(p) = player.as_ref() {
        if let Some(text) = p.download_text() {
            ui.weak(text);
        }
        if let Some(e) = &p.error {
            ui.weak(tr("preview_panel.playback_failed").replace("{error}", e));
        }
    }
    let Some(cmd) = cmd else {
        return;
    };
    match player {
        Some(p) => {
            p.command(cmd);
            if matches!(cmd, Cmd::Seek(_)) && !p.transport.playing {
                p.command(Cmd::Toggle);
            }
        }
        None => {
            let at = match cmd {
                Cmd::Seek(t) => t,
                _ => 0.0,
            };
            let mut p = VideoPlayer::new(
                ui.ctx().clone(),
                resolve(),
                &Transport::default(),
                at,
                [1.0, 1.0],
            );
            p.command(Cmd::Toggle);
            *player = Some(p);
        }
    }
}

pub(crate) fn texture(ctx: &egui::Context, name: &str, r: &Rgba) -> Option<TextureHandle> {
    (r.w > 0 && r.h > 0 && r.data.len() == r.w as usize * r.h as usize * 4).then(|| {
        ctx.load_texture(
            name,
            egui::ColorImage::from_rgba_unmultiplied([r.w as usize, r.h as usize], &r.data),
            egui::TextureOptions::LINEAR,
        )
    })
}

fn centered(ui: &mut egui::Ui, text: &str, muted: Color32) {
    ui.centered_and_justified(|ui| ui.label(RichText::new(text).color(muted)));
}

/// The texture at its pixel size, shrunk to the panel width.
fn fit(ui: &mut egui::Ui, tex: &TextureHandle) {
    let mut size = tex.size_vec2() / ui.ctx().pixels_per_point();
    let avail = ui.available_width();
    if size.x > avail {
        size *= avail / size.x;
    }
    ui.add(egui::Image::new((tex.id(), size)));
}

fn mono_rows(ui: &mut egui::Ui, n: usize, mut row: impl FnMut(&mut egui::Ui, usize)) {
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let h = ui.fonts(|f| f.row_height(&font));
    egui::ScrollArea::both()
        .auto_shrink([false, false])
        .show_rows(ui, h, n, |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for i in range {
                row(ui, i);
            }
        });
}

fn text(ui: &mut egui::Ui, lines: &[Vec<([u8; 4], String)>]) {
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    egui::Frame::new()
        .fill(CODE_BG)
        .inner_margin(6.0)
        .show(ui, |ui| {
            mono_rows(ui, lines.len(), |ui, i| {
                let mut job = LayoutJob::default();
                for ([r, g, b, a], s) in &lines[i] {
                    let format = TextFormat {
                        font_id: font.clone(),
                        color: Color32::from_rgba_unmultiplied(*r, *g, *b, *a),
                        ..Default::default()
                    };
                    job.append(s.trim_end_matches(['\n', '\r']), 0.0, format);
                }
                if job.text.is_empty() {
                    job.append(" ", 0.0, TextFormat::simple(font.clone(), Color32::GRAY));
                }
                ui.add(egui::Label::new(job).extend());
            });
        });
}

fn hex(ui: &mut egui::Ui, head: &[u8], size: u64) {
    ui.weak(format!(
        "{} bytes, first {} shown",
        size,
        head.len().min(size as usize)
    ));
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    mono_rows(ui, head.len().div_ceil(16), |ui, i| {
        let chunk = &head[i * 16..(i * 16 + 16).min(head.len())];
        let hex: String = chunk.iter().map(|b| format!("{b:02x} ")).collect();
        let ascii: String = chunk
            .iter()
            .map(|&b| {
                if b.is_ascii_graphic() || b == b' ' {
                    b as char
                } else {
                    '.'
                }
            })
            .collect();
        let line = format!("{:08x}  {hex:<48} {ascii}", i * 16);
        ui.add(egui::Label::new(RichText::new(line).font(font.clone())).extend());
    });
}

/// Columns shown (at most `MAX_TABLE_COLS`) and the note above the table, if any.
fn table_shape(headers: &[String], rows: &[Vec<String>], truncated: bool) -> (usize, String) {
    let all = headers
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    let cols = all.min(MAX_TABLE_COLS);
    let mut note = Vec::new();
    if truncated {
        note.push(tr("preview_panel.first_rows").replace("{n}", &rows.len().to_string()));
    }
    if all > cols {
        note.push(
            tr("preview_panel.first_columns")
                .replace("{cols}", &cols.to_string())
                .replace("{all}", &all.to_string()),
        );
    }
    let note = if note.is_empty() {
        String::new()
    } else {
        tr("preview_panel.showing").replace("{what}", &note.join(tr("preview_panel.and")))
    };
    (cols, note)
}

fn table(ui: &mut egui::Ui, headers: &[String], rows: &[Vec<String>], truncated: bool) {
    let (cols, note) = table_shape(headers, rows, truncated);
    if !note.is_empty() {
        ui.weak(note);
    }
    if cols == 0 {
        ui.weak(tr("preview_panel.empty_table"));
        return;
    }
    let cell = |ui: &mut egui::Ui, text: &str| {
        ui.add(egui::Label::new(text).truncate());
    };
    egui::ScrollArea::horizontal().show(ui, |ui| {
        TableBuilder::new(ui)
            .id_salt("preview-table")
            .striped(true)
            .resizable(true)
            .max_scroll_height(f32::INFINITY)
            .columns(Column::initial(110.0).at_least(40.0).clip(true), cols)
            .header(20.0, |mut h| {
                for c in 0..cols {
                    h.col(|ui| {
                        ui.strong(headers.get(c).map_or("", String::as_str));
                    });
                }
            })
            .body(|body| {
                body.rows(18.0, rows.len(), |mut row| {
                    let r = &rows[row.index()];
                    for c in 0..cols {
                        row.col(|ui| cell(ui, r.get(c).map_or("", String::as_str)));
                    }
                });
            });
    });
}

fn doc(ui: &mut egui::Ui, blocks: &[DocBlock], images: &[TextureHandle]) {
    let mut img = images.iter();
    for (i, block) in blocks.iter().enumerate() {
        match block {
            DocBlock::Heading(level, s) => {
                let size = match level {
                    1 => 22.0,
                    2 => 18.0,
                    _ => 15.0,
                };
                ui.add_space(4.0);
                ui.label(RichText::new(s).strong().size(size));
            }
            DocBlock::Para(s) => {
                ui.label(s);
            }
            DocBlock::Table(rows) => {
                egui::Grid::new(("doc-table", i))
                    .striped(true)
                    .show(ui, |ui| {
                        for row in rows {
                            for cell in row {
                                ui.label(cell);
                            }
                            ui.end_row();
                        }
                    });
            }
            DocBlock::Image(_) => {
                if let Some(t) = img.next() {
                    fit(ui, t);
                }
            }
        }
        ui.add_space(4.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{AppState, Msg};
    use keel_vfs::Router;
    use std::sync::Arc;

    fn draw(state: &mut AppState) {
        let ctx = state.ctx.clone();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                state.preview.ui(ui, Color32::GRAY);
            });
        });
    }

    /// Review Focus 4: a failed preview renders as text, never panics.
    #[test]
    fn error_preview_renders_without_panic() {
        let dir = VPath::local(std::env::temp_dir());
        let mut state = AppState::new(
            egui::Context::default(),
            Arc::new(Router::new()),
            dir.clone(),
        );
        let entry = crate::tab::test_entry(&dir, "corrupt.pdf", Kind::File, 9);
        state.preview.open = true;
        let ctx = state.ctx.clone();
        state.preview.follow(&ctx, Some(&entry));
        let key = state.preview.key.clone().unwrap();
        state.apply(Msg::Preview {
            key,
            preview: Preview::Error("previewer panicked: boom".into()),
        });
        assert!(matches!(state.preview.current, Some(Preview::Error(_))));
        draw(&mut state);

        // Every other variant draws too.
        for p in [
            Preview::Text {
                lines: vec![vec![([200, 100, 50, 255], "fn main() {}".into())], vec![]],
                language: "Rust".into(),
                truncated: false,
            },
            Preview::Markdown("# Title\n\n* item".into()),
            Preview::Image(Rgba {
                w: 2,
                h: 1,
                data: vec![255; 8],
            }),
            Preview::Pdf {
                pages: 3,
                page: 1,
                image: Rgba {
                    w: 1,
                    h: 1,
                    data: vec![0; 4],
                },
            },
            Preview::Table {
                headers: vec!["a".into(), "b".into()],
                rows: vec![vec!["1".into(), "2".into(), "3".into()]],
                truncated: true,
            },
            Preview::Doc {
                blocks: vec![
                    DocBlock::Heading(1, "H".into()),
                    DocBlock::Para("p".into()),
                    DocBlock::Table(vec![vec!["x".into()]]),
                ],
            },
            Preview::Video {
                thumb: Rgba {
                    w: 0,
                    h: 0,
                    data: vec![],
                },
                duration_s: 2.0,
                meta: "h264".into(),
            },
            Preview::Audio {
                cover: Some(Rgba {
                    w: 2,
                    h: 2,
                    data: vec![200; 16],
                }),
                wave: Some(Rgba {
                    w: 4,
                    h: 1,
                    data: vec![90; 16],
                }),
                duration_s: 61.5,
                tags: vec![("Title".into(), "Tone".into())],
                meta: "flac · 44.1 kHz".into(),
            },
            Preview::Audio {
                cover: None,
                wave: None,
                duration_s: 0.0,
                tags: vec![],
                meta: String::new(),
            },
            Preview::Font {
                sample: Rgba {
                    w: 3,
                    h: 2,
                    data: vec![255; 24],
                },
                name: "Keel Test Regular".into(),
                info: "TrueType · 3 glyphs".into(),
            },
            Preview::Hex {
                head: (0..40).collect(),
                size: 40,
            },
            Preview::TooLarge(1 << 30),
            Preview::Unsupported,
        ] {
            state.preview.set(&ctx, Some(p));
            draw(&mut state);
        }
    }

    #[test]
    fn tables_cap_columns_with_a_note() {
        crate::i18n::set("en");
        let wide: Vec<String> = (0..100).map(|i| format!("c{i}")).collect();
        assert_eq!(
            table_shape(&wide, &[], false),
            (64, "Showing the first 64 of 100 columns".into())
        );
        let row = vec![vec!["x".to_owned(); 3]];
        assert_eq!(
            table_shape(&[], &row, true),
            (3, "Showing the first 1 rows".into())
        );
        assert_eq!(table_shape(&[], &[], false), (0, String::new()));
    }

    #[test]
    fn preview_panel_texts_in_spanish() {
        let wide: Vec<String> = (0..100).map(|i| format!("c{i}")).collect();
        let row = vec![vec!["x".to_owned(); 100]];
        crate::i18n::set("es");
        let note = table_shape(&wide, &row, true).1;
        let got = [tr("preview_panel.select"), tr("preview_panel.empty_table")];
        crate::i18n::set("en");
        assert_eq!(
            note,
            "Se muestran las primeras 1 filas y las primeras 64 de 100 columnas"
        );
        assert_eq!(
            got,
            ["Selecciona un archivo para previsualizarlo", "Tabla vacía"]
        );
        assert_eq!(
            table_shape(&wide, &row, true).1,
            "Showing the first 1 rows and the first 64 of 100 columns"
        );
    }

    /// Polish backlog: a PDF widened past its width bucket renders again; other files
    /// keep their cached preview whatever the width.
    #[test]
    fn widening_the_panel_rerenders_pdfs_only() {
        let dir = VPath::local(std::env::temp_dir());
        let (jobs, rx) = crossbeam_channel::unbounded();
        let mut panel = PreviewPanel::new(jobs);
        let ctx = egui::Context::default();
        for (name, rerender) in [("doc.pdf", true), ("notes.txt", false)] {
            let e = crate::tab::test_entry(&dir, name, Kind::File, 10);
            panel.width_px = 400;
            panel.follow(&ctx, Some(&e));
            let (key, _, px) = rx.try_recv().expect("first render");
            if rerender {
                assert_eq!(px, 512, "PDFs render at the bucket width");
            }
            panel.insert(&ctx, key, Preview::Unsupported);
            panel.width_px = 450; // same bucket
            panel.follow(&ctx, Some(&e));
            assert!(rx.try_recv().is_err(), "{name}: same bucket is cached");
            panel.width_px = 900;
            panel.follow(&ctx, Some(&e));
            assert_eq!(rx.try_recv().is_ok(), rerender, "{name}");
        }
    }

    /// Polish backlog: PDFs and videos are not refused by the size limit (outside archives).
    #[test]
    fn big_videos_and_pdfs_still_preview() {
        let dir = VPath::local(std::env::temp_dir());
        let (jobs, rx) = crossbeam_channel::unbounded();
        let mut panel = PreviewPanel::new(jobs);
        let ctx = egui::Context::default();
        let huge = 4 << 30;
        for name in ["movie.mp4", "scan.pdf"] {
            panel.follow(
                &ctx,
                Some(&crate::tab::test_entry(&dir, name, Kind::File, huge)),
            );
            assert!(rx.try_recv().is_ok(), "{name} is rendered");
        }
        panel.follow(
            &ctx,
            Some(&crate::tab::test_entry(&dir, "log.txt", Kind::File, huge)),
        );
        assert!(matches!(panel.current, Some(Preview::TooLarge(_))));
        let zip = VPath::join_archive(&dir.join("a.zip"), "");
        panel.follow(
            &ctx,
            Some(&crate::tab::test_entry(&zip, "m.mp4", Kind::File, huge)),
        );
        assert!(
            matches!(panel.current, Some(Preview::TooLarge(_))),
            "archive entry"
        );
    }

    #[test]
    fn cache_stays_under_its_byte_budget() {
        let dir = VPath::local(std::env::temp_dir());
        let (jobs, _rx) = crossbeam_channel::unbounded();
        let mut panel = PreviewPanel::new(jobs);
        let ctx = egui::Context::default();
        let big = |i: u64| {
            let e = crate::tab::test_entry(&dir, &format!("{i}.png"), Kind::File, i);
            let image = Rgba {
                w: 4096,
                h: 2560,
                data: vec![0; 4096 * 2560 * 4],
            };
            (PreviewKey::of(&e, 0, 0), Preview::Image(image))
        };
        for i in 0..10 {
            let (key, p) = big(i);
            panel.insert(&ctx, key, p);
        }
        assert!(panel.cache_bytes <= CACHE_BYTES);
        assert_eq!(panel.cache.len(), CACHE_BYTES / (4096 * 2560 * 4));
        assert!(panel.cache.contains_key(&big(9).0), "newest kept");
    }

    #[test]
    fn cache_keeps_the_newest_64_and_serves_hits() {
        let dir = VPath::local(std::env::temp_dir());
        let (jobs, rx) = crossbeam_channel::unbounded();
        let mut panel = PreviewPanel::new(jobs);
        let ctx = egui::Context::default();
        for i in 0..70 {
            let e = crate::tab::test_entry(&dir, &format!("{i}.txt"), Kind::File, i);
            panel.follow(&ctx, Some(&e));
            let (key, ..) = rx.try_recv().expect("cache miss asks the worker");
            panel.insert(&ctx, key, Preview::Unsupported);
        }
        assert_eq!(panel.cache.len(), CACHE);
        let e = crate::tab::test_entry(&dir, "69.txt", Kind::File, 69);
        panel.follow(&ctx, None);
        panel.follow(&ctx, Some(&e));
        assert!(rx.try_recv().is_err(), "served from the cache");
        assert!(matches!(panel.current, Some(Preview::Unsupported)));
    }
}
