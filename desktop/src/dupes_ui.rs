//! "Find duplicates" mode: scan, review groups side by side, remove the extras.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use eframe::egui::{self, Color32, CornerRadius, RichText, Sense, Stroke, TextureHandle, Vec2};
use photo_shrink_core::dupes::{self, DupeEvent, DupeFile, DupeSettings, RemoveEvent, RemoveMethod, Strictness, Thumb};
use photo_shrink_core::{Control, InputFormat};

use crate::{big_button, bytes, card, duration, hint, section, segmented, short, stat, ui_text, ACCENT, BAD, GOOD, MUTED, WARN};

const PAGE: usize = 25;
const TILE: Vec2 = Vec2::new(168.0, 126.0);

pub struct Dupes {
    pub inputs: [bool; 5],
    pub strictness: Strictness,
    pub recycle: bool,
    scan: Option<Scan>,
    groups: Vec<Group>,
    failed: Vec<(PathBuf, String)>,
    scanned_files: usize,
    shown: usize,
    removing: Option<Removing>,
    remove_failed: Vec<(PathBuf, String)>,
    pub confirm: bool,
    notice: Option<(String, Color32)>,
    error: Option<String>,
}

struct Scan {
    rx: Receiver<DupeEvent>,
    control: Arc<Control>,
    started: Instant,
    total_files: usize,
    total_bytes: u64,
    done_files: usize,
    done_bytes: u64,
    current: String,
    previews: Option<(usize, usize)>,
    finished: Option<bool>,
    fatal: Option<String>,
}

struct Group {
    files: Vec<Entry>,
    identical: bool,
}

struct Entry {
    file: DupeFile,
    thumb: Option<Thumb>,
    tex: Option<TextureHandle>,
    remove: bool,
}

struct Removing {
    rx: Receiver<RemoveEvent>,
    total: usize,
    done: usize,
}

impl Default for Dupes {
    fn default() -> Self {
        Self {
            inputs: [true; 5],
            strictness: Strictness::Strict,
            recycle: true,
            scan: None,
            groups: Vec::new(),
            failed: Vec::new(),
            scanned_files: 0,
            shown: PAGE,
            removing: None,
            remove_failed: Vec::new(),
            confirm: false,
            notice: None,
            error: None,
        }
    }
}

impl Dupes {
    pub fn busy(&self) -> bool {
        self.scan.as_ref().is_some_and(|s| s.finished.is_none()) || self.removing.is_some()
    }

    /// Forget results (e.g. when another folder is chosen).
    pub fn clear(&mut self) {
        if !self.busy() {
            *self = Self { inputs: self.inputs, strictness: self.strictness, recycle: self.recycle, ..Self::default() };
        }
    }

    fn marked(&self) -> (usize, u64) {
        self.groups
            .iter()
            .flat_map(|g| &g.files)
            .filter(|e| e.remove)
            .fold((0, 0), |(n, b), e| (n + 1, b + e.file.size))
    }

    pub fn start_scan(&mut self, source: Option<&PathBuf>, recursive: bool, threads: usize) {
        let Some(source) = source.cloned() else {
            self.error = Some("Choose a folder first.".into());
            return;
        };
        let inputs: HashSet<_> = InputFormat::ALL.iter().zip(self.inputs).filter(|(_, on)| *on).map(|(f, _)| *f).collect();
        if inputs.is_empty() {
            self.error = Some("Tick at least one format to check.".into());
            return;
        }
        self.clear();
        let settings = DupeSettings { source, recursive, inputs, strictness: self.strictness, threads };
        let (tx, rx) = mpsc::channel();
        let control = Arc::new(Control::default());
        let c = control.clone();
        std::thread::spawn(move || dupes::find_duplicates(settings, c, tx));
        self.scan = Some(Scan {
            rx,
            control,
            started: Instant::now(),
            total_files: 0,
            total_bytes: 0,
            done_files: 0,
            done_bytes: 0,
            current: String::new(),
            previews: None,
            finished: None,
            fatal: None,
        });
    }

    fn start_remove(&mut self, source: Option<&PathBuf>) {
        let Some(source) = source.cloned() else { return };
        let paths: Vec<PathBuf> = self.groups.iter().flat_map(|g| &g.files).filter(|e| e.remove).map(|e| e.file.path.clone()).collect();
        if paths.is_empty() {
            return;
        }
        let method = if self.recycle { RemoveMethod::RecycleBin } else { RemoveMethod::MoveToFolder };
        let (tx, rx) = mpsc::channel();
        let total = paths.len();
        std::thread::spawn(move || dupes::remove_files(paths, source, method, tx));
        self.removing = Some(Removing { rx, total, done: 0 });
        self.notice = None;
        self.remove_failed.clear();
    }

    pub fn pump(&mut self) {
        if let Some(scan) = self.scan.as_mut() {
            while let Ok(ev) = scan.rx.try_recv() {
                match ev {
                    DupeEvent::Scanned { files, bytes } => {
                        scan.total_files = files;
                        scan.total_bytes = bytes;
                    }
                    DupeEvent::Progress { bytes, path } => {
                        scan.done_files += 1;
                        scan.done_bytes += bytes;
                        scan.current = short(&path);
                    }
                    DupeEvent::Previews { files } => scan.previews = Some((0, files)),
                    DupeEvent::PreviewDone => {
                        if let Some(p) = scan.previews.as_mut() {
                            p.0 += 1;
                        }
                    }
                    DupeEvent::Finished { groups, failed, cancelled } => {
                        scan.finished = Some(cancelled);
                        self.scanned_files = scan.total_files;
                        self.failed = failed;
                        self.groups = groups
                            .into_iter()
                            .map(|g| Group {
                                identical: g.identical,
                                files: g
                                    .files
                                    .into_iter()
                                    .enumerate()
                                    .map(|(i, mut f)| Entry { thumb: f.thumb.take(), file: f, tex: None, remove: i > 0 })
                                    .collect(),
                            })
                            .collect();
                    }
                    DupeEvent::Fatal(e) => {
                        scan.fatal = Some(e);
                        scan.finished = Some(true);
                    }
                }
            }
        }
        if let Some(r) = self.removing.as_mut() {
            while let Ok(ev) = r.rx.try_recv() {
                match ev {
                    RemoveEvent::Progress { done } => r.done = done,
                    RemoveEvent::Finished { removed, failed } => {
                        let freed: u64 = self.groups.iter().flat_map(|g| &g.files).filter(|e| removed.contains(&e.file.path)).map(|e| e.file.size).sum();
                        let gone: HashSet<&PathBuf> = removed.iter().collect();
                        for g in &mut self.groups {
                            g.files.retain(|e| !gone.contains(&e.file.path));
                        }
                        self.groups.retain(|g| g.files.len() > 1);
                        let where_to = if self.recycle { "to the Recycle Bin" } else { "into the Duplicates folder" };
                        let mut msg = format!("Moved {} {where_to}, freeing {}.", plural(removed.len(), "file"), bytes(freed));
                        if !failed.is_empty() {
                            msg.push_str(&format!(" {} couldn't be moved.", plural(failed.len(), "file")));
                        }
                        self.notice = Some((msg, if failed.is_empty() { GOOD } else { WARN }));
                        self.remove_failed = failed;
                        self.removing = None;
                        break;
                    }
                }
            }
        }
    }

    pub fn settings_ui(&mut self, ui: &mut egui::Ui) {
        section(ui, "Check these formats");
        ui.horizontal_wrapped(|ui| {
            for (i, f) in InputFormat::ALL.iter().enumerate() {
                ui.checkbox(&mut self.inputs[i], f.label());
            }
        });

        section(ui, "How alike must copies be?");
        segmented(ui, &mut self.strictness, &Strictness::ALL.map(|s| (s, s.label())));
        let text = match self.strictness {
            Strictness::Exact => "Only byte-for-byte identical files. Fastest.",
            Strictness::Strict => "Same picture, even if re-saved, resized, sent through chat apps or converted. Recommended.",
            Strictness::Normal => "Also tolerates heavier compression. Check the groups before removing.",
            Strictness::Loose => "Catches more, but may group photos that are only similar. Review carefully.",
        };
        hint(ui, text, if self.strictness == Strictness::Loose { WARN } else { MUTED });

        section(ui, "Remove duplicates by");
        segmented(ui, &mut self.recycle, &[(true, "Recycle Bin"), (false, "Move to folder")]);
        if self.recycle {
            hint(ui, "Restorable from the Recycle Bin. Drives without one (most USB sticks and SD cards) are skipped safely; use Move to folder there.", MUTED);
        } else {
            hint(ui, &format!("Moved into \"{}\" inside the scanned folder. Nothing is deleted; delete that folder once you've checked it.", dupes::DUPES_DIR), MUTED);
        }
    }

    pub fn main_ui(&mut self, ui: &mut egui::Ui, source: Option<&PathBuf>, recursive: bool, threads: usize) {
        let scanning = self.scan.as_ref().is_some_and(|s| s.finished.is_none());
        let (marked, marked_bytes) = self.marked();

        ui.horizontal(|ui| {
            if scanning {
                if ui.add(big_button("Cancel", false)).clicked() {
                    self.scan.as_ref().unwrap().control.cancel.store(true, Ordering::Relaxed);
                }
            } else if self.removing.is_some() {
                ui.add_enabled(false, big_button("Removing…", true));
            } else {
                let has_results = !self.groups.is_empty();
                if ui.add(big_button(if has_results || self.scan.is_some() { "Scan again" } else { "Find duplicates" }, !has_results)).clicked() {
                    self.error = None;
                    self.start_scan(source, recursive, threads);
                }
                if has_results {
                    let label = format!("Remove {} ({})", plural(marked, "duplicate"), bytes(marked_bytes));
                    if ui.add_enabled(marked > 0, big_button(&label, true)).clicked() {
                        self.confirm = true;
                    }
                    if ui.add(big_button("Reset picks", false)).on_hover_text("Go back to the suggested copy to keep in every group").clicked() {
                        for g in &mut self.groups {
                            for (i, e) in g.files.iter_mut().enumerate() {
                                e.remove = i > 0;
                            }
                        }
                    }
                }
            }
        });
        if let Some(e) = &self.error {
            ui.add_space(6.0);
            ui.label(RichText::new(e).color(BAD));
        }
        ui.add_space(20.0);

        if let Some(r) = &self.removing {
            ui.label(RichText::new("Removing duplicates…").size(16.0).strong());
            let f = r.done as f32 / r.total.max(1) as f32;
            ui.add(egui::ProgressBar::new(f).desired_height(10.0).fill(ACCENT).corner_radius(CornerRadius::same(5)));
            ui.label(RichText::new(format!("{} / {} files", r.done, r.total)).color(MUTED));
            return;
        }
        if let Some((msg, color)) = &self.notice {
            card(ui, |ui| {
                ui.label(RichText::new(msg).color(*color));
                if !self.remove_failed.is_empty() {
                    egui::CollapsingHeader::new("Show files that weren't moved").show(ui, |ui| {
                        egui::ScrollArea::vertical().max_height(140.0).show(ui, |ui| {
                            for (p, e) in &self.remove_failed {
                                ui.label(RichText::new(format!("{}  —  {e}", short(p))).size(12.0));
                            }
                        });
                    });
                }
            });
            ui.add_space(14.0);
        }

        let Some(scan) = &self.scan else {
            ui.add_space(60.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("Choose a folder (or drop one here), then press Find duplicates.").size(15.0).color(MUTED));
                ui.label(RichText::new("Nothing is removed until you've reviewed the groups and confirmed.").color(MUTED));
            });
            return;
        };
        if let Some(f) = &scan.fatal {
            ui.label(RichText::new(f).color(BAD));
            return;
        }

        if scan.finished.is_none() {
            let (title, frac, detail) = match scan.previews {
                Some((done, total)) => ("Making previews…", done as f32 / total.max(1) as f32, format!("{done} / {total} duplicates")),
                None => {
                    let f = if scan.total_bytes > 0 { scan.done_bytes as f32 / scan.total_bytes as f32 } else { 0.0 };
                    ("Checking photos…", f, format!("{} / {} files", scan.done_files, scan.total_files))
                }
            };
            ui.horizontal(|ui| {
                ui.label(RichText::new(title).size(16.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(format!("{:.0}%", frac * 100.0)).size(28.0).strong());
                });
            });
            let shown = ui.ctx().animate_value_with_time(egui::Id::unique(("dupes-progress", scan.previews.is_some())), frac, 0.3);
            ui.add(egui::ProgressBar::new(shown).desired_height(10.0).fill(ACCENT).corner_radius(CornerRadius::same(5)));
            ui.add_space(6.0);
            let elapsed = scan.started.elapsed().as_secs_f64();
            let eta = if scan.previews.is_none() && scan.done_bytes > 0 && frac < 1.0 {
                format!("{} left", duration(elapsed / scan.done_bytes as f64 * (scan.total_bytes - scan.done_bytes) as f64))
            } else {
                format!("{} elapsed", duration(elapsed))
            };
            ui.horizontal(|ui| {
                ui.label(RichText::new(detail).color(MUTED));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(eta).color(MUTED));
                });
            });
            if scan.previews.is_none() && !scan.current.is_empty() {
                ui.label(RichText::new(&scan.current).monospace().size(12.0).color(MUTED));
            }
            return;
        }
        if scan.finished == Some(true) {
            ui.label(RichText::new("Scan cancelled.").color(MUTED));
            return;
        }

        // Results
        let extra: usize = self.groups.iter().map(|g| g.files.len() - 1).sum();
        let freeable: u64 = self.groups.iter().map(|g| g.files.iter().skip(1).map(|e| e.file.size).sum::<u64>()).sum();
        ui.columns(4, |c| {
            stat(&mut c[0], "Photos checked", &self.scanned_files.to_string(), ui_text());
            stat(&mut c[1], "Duplicate groups", &self.groups.len().to_string(), ui_text());
            stat(&mut c[2], "Extra copies", &extra.to_string(), if extra > 0 { WARN } else { ui_text() });
            stat(&mut c[3], "Can be freed", &bytes(freeable), GOOD);
        });
        ui.add_space(14.0);

        if !self.failed.is_empty() {
            egui::CollapsingHeader::new(RichText::new(format!("{} couldn't be read", plural(self.failed.len(), "file"))).color(BAD)).show(ui, |ui| {
                egui::ScrollArea::vertical().max_height(140.0).show(ui, |ui| {
                    for (p, e) in &self.failed {
                        ui.label(RichText::new(format!("{}  —  {e}", short(p))).size(12.0));
                    }
                });
            });
            ui.add_space(8.0);
        }

        if self.groups.is_empty() {
            ui.add_space(30.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("No duplicates found.").size(16.0).color(GOOD));
            });
            return;
        }

        hint(ui, "Click a photo to switch it between Keep and Remove. The suggested keeper has the most pixels, then the biggest file, then the oldest date.", MUTED);
        ui.add_space(8.0);

        let ctx = ui.ctx().clone();
        let mut warn_last = false;
        let total = self.groups.len();
        for (gi, g) in self.groups.iter_mut().take(self.shown).enumerate() {
            card(ui, |ui| {
                let kind = if g.identical { "identical files" } else { "same picture" };
                ui.label(RichText::new(format!("Group {} of {total}  ·  {} copies  ·  {kind}", gi + 1, g.files.len())).size(12.5).color(MUTED));
                ui.add_space(4.0);
                // Frames don't know their size before drawing, so wrap rows by hand.
                const GAP: f32 = 10.0;
                let per_row = (((ui.available_width() + GAP) / (TILE.x + 19.0 + GAP)) as usize).max(1);
                let kept = g.files.iter().filter(|e| !e.remove).count();
                ui.spacing_mut().item_spacing = Vec2::new(GAP, GAP);
                for (ri, row) in g.files.chunks_mut(per_row).enumerate() {
                    ui.horizontal(|ui| {
                        for (ci, e) in row.iter_mut().enumerate() {
                            if tile(ui, &ctx, (gi, ri * per_row + ci), e) {
                                if !e.remove && kept == 1 {
                                    warn_last = true;
                                } else {
                                    e.remove = !e.remove;
                                }
                            }
                        }
                    });
                }
            });
            ui.add_space(10.0);
        }
        if warn_last {
            self.notice = Some(("Each group keeps at least one copy. Mark another copy as Keep first.".into(), WARN));
        }
        if self.shown < total {
            let more = (total - self.shown).min(PAGE);
            if ui.add(big_button(&format!("Show {more} more groups"), false)).clicked() {
                self.shown += PAGE;
            }
        }
    }

    pub fn confirm_ui(&mut self, ctx: &egui::Context, source: Option<&PathBuf>) {
        let (n, b) = self.marked();
        let mut open = true;
        let mut go = false;
        egui::Window::new("Remove duplicates?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_max_width(400.0);
                if self.recycle {
                    ui.label(format!("{} ({}) will be moved to the Recycle Bin. You can restore them from there.", plural(n, "file"), bytes(b)));
                    ui.add_space(4.0);
                    ui.label(RichText::new("If this drive has no Recycle Bin, the files are skipped, not deleted.").color(MUTED));
                } else {
                    ui.label(format!(
                        "{} ({}) will be moved into \"{}\" inside the scanned folder. Nothing is deleted.",
                        plural(n, "file"),
                        bytes(b),
                        dupes::DUPES_DIR
                    ));
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.add(big_button("Remove", true)).clicked() {
                        go = true;
                    }
                    if ui.add(big_button("Go back", false)).clicked() {
                        self.confirm = false;
                    }
                });
            });
        if !open {
            self.confirm = false;
        }
        if go {
            self.confirm = false;
            self.start_remove(source);
        }
    }
}

/// One photo in a group. Returns true when clicked.
fn tile(ui: &mut egui::Ui, ctx: &egui::Context, id: (usize, usize), e: &mut Entry) -> bool {
    let (badge, color) = if e.remove { ("REMOVE", BAD) } else { ("KEEP", GOOD) };
    if e.tex.is_none() {
        if let Some(t) = e.thumb.take() {
            let img = egui::ColorImage::from_rgba_unmultiplied([t.width as usize, t.height as usize], &t.rgba);
            e.tex = Some(ctx.load_texture(format!("dupe-{}-{}", id.0, id.1), img, egui::TextureOptions::LINEAR));
        }
    }
    let resp = egui::Frame::new()
        .fill(Color32::from_rgb(22, 24, 29))
        .stroke(Stroke::new(1.5, color.gamma_multiply(if e.remove { 0.7 } else { 0.9 })))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(8.0)
        .show(ui, |ui| {
            ui.set_width(TILE.x);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.allocate_ui_with_layout(TILE, egui::Layout::centered_and_justified(egui::Direction::TopDown), |ui| {
                    ui.set_min_size(TILE);
                    match &e.tex {
                        Some(tex) => {
                            let s = tex.resolution_vec2();
                            let k = (TILE.x / s.x).min(TILE.y / s.y);
                            let img = egui::Image::new(egui::load::SizedTexture::new(tex.id(), s * k));
                            ui.add(if e.remove { img.tint(Color32::from_gray(120)) } else { img });
                        }
                        None => {
                            ui.label(RichText::new("no preview").color(MUTED));
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new(badge).size(11.5).strong().color(color));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Open").on_hover_text("Open in your photo viewer").clicked() {
                            let _ = std::process::Command::new("explorer").arg(&e.file.path).spawn();
                        }
                    });
                });
                ui.label(RichText::new(format!("{}×{}  ·  {}", e.file.width, e.file.height, bytes(e.file.size))).size(11.5));
                if let Some(t) = e.file.modified {
                    ui.label(RichText::new(date(t)).size(11.5).color(MUTED));
                }
                ui.add(egui::Label::new(RichText::new(short(&e.file.path)).size(11.0).monospace().color(MUTED)).truncate())
                    .on_hover_text(e.file.path.display().to_string());
            });
        })
        .response;
    resp.interact(Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 { format!("1 {word}") } else { format!("{n} {word}s") }
}

/// YYYY-MM-DD (UTC) without pulling in a date library.
fn date(t: SystemTime) -> String {
    let Ok(d) = t.duration_since(SystemTime::UNIX_EPOCH) else { return String::new() };
    let days = (d.as_secs() / 86_400) as i64;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    format!("{year:04}-{month:02}-{day:02}")
}
