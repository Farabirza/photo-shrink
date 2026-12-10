#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod dupes_ui;

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, RichText, Stroke, Vec2};
use photo_shrink_core::{
    Control, Estimate, Event, InputFormat, Outcome, OutputFormat, OutputMode, Settings, Stage,
};

const ACCENT: Color32 = Color32::from_rgb(94, 160, 255);
const GOOD: Color32 = Color32::from_rgb(92, 200, 140);
const WARN: Color32 = Color32::from_rgb(240, 180, 80);
const BAD: Color32 = Color32::from_rgb(240, 100, 100);
const MUTED: Color32 = Color32::from_rgb(150, 155, 165);

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Photo Shrink")
            .with_inner_size([1100.0, 720.0])
            .with_min_inner_size([860.0, 560.0])
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png"))
                    .expect("bundled icon is a valid PNG"),
            ),
        ..Default::default()
    };
    eframe::run_native("Photo Shrink", options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Shrink,
    Dupes,
}

struct App {
    mode: Mode,
    dupes: dupes_ui::Dupes,
    source: Option<PathBuf>,
    recursive: bool,
    inputs: [bool; 5],
    output: OutputFormat,
    quality: u8,
    max_w: String,
    max_h: String,
    replace: bool,
    custom_out: Option<PathBuf>,
    keep_meta: bool,
    threads: usize,
    max_threads: usize,

    run: Option<RunState>,
    confirm_replace: bool,
    error: Option<String>,
    estimate: Option<Estimate>,
}

struct Worker {
    name: String,
    stage: Stage,
}

struct RunState {
    rx: Receiver<Event>,
    control: Arc<Control>,
    dry: bool,
    started: Instant,
    paused_since: Option<Instant>,
    paused_total: Duration,
    total_files: usize,
    total_bytes: u64,
    done_files: usize,
    done_bytes: u64,
    old_sum: u64,
    new_sum: u64,
    converted: usize,
    kept: usize,
    skipped: usize,
    failed: Vec<(PathBuf, String)>,
    workers: BTreeMap<usize, Worker>,
    recent: VecDeque<(String, String, Color32)>,
    finished: Option<bool>,
    fatal: Option<String>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        setup_style(&cc.egui_ctx);
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        // `photo-shrink <folder> [--dupes] [--start]`: preselect a folder (and mode),
        // optionally start right away with the safe defaults (new folder,
        // nothing overwritten; duplicate scans never remove without confirming).
        let source = std::env::args_os().nth(1).map(PathBuf::from).filter(|p| p.is_dir());
        let autostart = source.is_some() && std::env::args().any(|a| a == "--start");
        let mut app = Self {
            mode: Mode::Shrink,
            dupes: Default::default(),
            source,
            recursive: true,
            inputs: [true, true, false, false, false],
            output: OutputFormat::Jpeg,
            quality: 85,
            max_w: String::new(),
            max_h: String::new(),
            replace: false,
            custom_out: None,
            keep_meta: true,
            threads: cores.min(6),
            max_threads: cores,
            run: None,
            confirm_replace: false,
            error: None,
            estimate: None,
        };
        if std::env::args().any(|a| a == "--dupes") {
            app.mode = Mode::Dupes;
        }
        if autostart {
            match app.mode {
                Mode::Shrink => app.start(false),
                Mode::Dupes => app.dupes.start_scan(app.source.as_ref(), app.recursive, app.threads),
            }
        }
        app
    }

    fn running(&self) -> bool {
        self.run.as_ref().is_some_and(|r| r.finished.is_none()) || self.dupes.busy()
    }

    fn set_source(&mut self, p: PathBuf) {
        self.source = Some(p);
        self.custom_out = None;
        self.estimate = None;
        self.dupes.clear();
    }

    fn out_dir(&self) -> Option<PathBuf> {
        if let Some(p) = &self.custom_out {
            return Some(p.clone());
        }
        let src = self.source.as_ref()?;
        Some(match (src.parent(), src.file_name()) {
            (Some(parent), Some(name)) => parent.join(format!("{} (shrunk)", name.to_string_lossy())),
            _ => src.join("shrunk"), // drive root: put it inside; the scanner skips it
        })
    }

    fn settings(&self) -> Result<Settings, String> {
        let source = self.source.clone().ok_or("Choose a folder first.")?;
        let inputs: std::collections::HashSet<_> =
            InputFormat::ALL.iter().zip(self.inputs).filter(|(_, on)| *on).map(|(f, _)| *f).collect();
        if inputs.is_empty() {
            return Err("Tick at least one format to convert.".into());
        }
        let parse = |s: &str, what: &str| -> Result<Option<u32>, String> {
            let s = s.trim();
            if s.is_empty() {
                return Ok(None);
            }
            match s.parse::<u32>() {
                Ok(0) | Err(_) => Err(format!("Max {what} must be a whole number above 0, or empty.")),
                Ok(n) => Ok(Some(n)),
            }
        };
        Ok(Settings {
            source,
            recursive: self.recursive,
            inputs,
            output: self.output,
            quality: self.quality,
            max_width: parse(&self.max_w, "width")?,
            max_height: parse(&self.max_h, "height")?,
            mode: if self.replace { OutputMode::Replace } else { OutputMode::NewFolder(self.out_dir().unwrap()) },
            keep_metadata: self.keep_meta,
            threads: self.threads,
        })
    }

    fn start(&mut self, dry: bool) {
        let settings = match self.settings() {
            Ok(s) => s,
            Err(e) => {
                self.error = Some(e);
                return;
            }
        };
        self.error = None;
        if !dry {
            self.estimate = None;
        }
        let (tx, rx) = mpsc::channel();
        let control = Arc::new(Control::default());
        let c = control.clone();
        std::thread::spawn(move || {
            if dry {
                photo_shrink_core::dry_run(settings, c, tx)
            } else {
                photo_shrink_core::run(settings, c, tx)
            }
        });
        self.run = Some(RunState {
            rx,
            control,
            dry,
            started: Instant::now(),
            paused_since: None,
            paused_total: Duration::ZERO,
            total_files: 0,
            total_bytes: 0,
            done_files: 0,
            done_bytes: 0,
            old_sum: 0,
            new_sum: 0,
            converted: 0,
            kept: 0,
            skipped: 0,
            failed: Vec::new(),
            workers: BTreeMap::new(),
            recent: VecDeque::new(),
            finished: None,
            fatal: None,
        });
    }

    fn pump_events(&mut self) {
        let Some(run) = self.run.as_mut() else { return };
        while let Ok(ev) = run.rx.try_recv() {
            match ev {
                Event::Scanned { files, bytes } => {
                    run.total_files = files;
                    run.total_bytes = bytes;
                }
                Event::Started { worker, path } => {
                    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    run.workers.insert(worker, Worker { name, stage: Stage::Reading });
                }
                Event::Stage { worker, stage } => {
                    if let Some(w) = run.workers.get_mut(&worker) {
                        w.stage = stage;
                    }
                }
                Event::Finished { worker, result } => {
                    run.workers.remove(&worker);
                    run.done_files += 1;
                    run.done_bytes += result.old_size;
                    let name = result.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    let (detail, color) = match &result.outcome {
                        Outcome::Converted => {
                            run.converted += 1;
                            run.old_sum += result.old_size;
                            run.new_sum += result.new_size;
                            let pct = 100.0 * (1.0 - result.new_size as f64 / result.old_size.max(1) as f64);
                            (format!("{} → {}  −{pct:.0}%", bytes(result.old_size), bytes(result.new_size)), GOOD)
                        }
                        Outcome::KeptOriginal => {
                            run.kept += 1;
                            ("not smaller, kept original".into(), MUTED)
                        }
                        Outcome::AlreadyDone => {
                            run.skipped += 1;
                            ("already done".into(), MUTED)
                        }
                        Outcome::Failed(e) => {
                            run.failed.push((result.path.clone(), e.clone()));
                            (e.clone(), BAD)
                        }
                    };
                    run.recent.push_front((name, detail, color));
                    run.recent.truncate(7);
                }
                Event::Estimate(e) => self.estimate = Some(e),
                Event::Done { cancelled } => {
                    run.finished = Some(cancelled);
                    run.workers.clear();
                }
                Event::Fatal(e) => {
                    run.fatal = Some(e);
                    run.finished = Some(true);
                }
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.pump_events();
        self.dupes.pump();
        if !self.running() {
            let dropped = ui.ctx().input(|i| i.raw.dropped_files.iter().find_map(|f| Some(f.path().to_path_buf()).filter(|p| p.is_dir())));
            if let Some(p) = dropped {
                self.set_source(p);
            }
        }
        if self.running() {
            ui.ctx().request_repaint_after(Duration::from_millis(60));
        }

        egui::Panel::left("settings")
            .exact_size(360.0)
            .resizable(false)
            .frame(egui::Frame::new().fill(Color32::from_rgb(24, 26, 31)).inner_margin(20.0))
            .show(ui, |ui| self.settings_ui(ui));

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(Color32::from_rgb(18, 19, 23)).inner_margin(24.0))
            .show(ui, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| match self.mode {
                    Mode::Shrink => self.progress_ui(ui),
                    Mode::Dupes => self.dupes.main_ui(ui, self.source.as_ref(), self.recursive, self.threads),
                });
            });

        if self.confirm_replace {
            self.confirm_ui(ui.ctx());
        }
        if self.dupes.confirm {
            self.dupes.confirm_ui(ui.ctx(), self.source.as_ref());
        }
    }
}

impl App {
    fn settings_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("◧").size(22.0).color(ACCENT));
            ui.label(RichText::new("Photo Shrink").size(20.0).strong());
        });
        ui.add_space(10.0);

        let enabled = !self.running();
        ui.add_enabled_ui(enabled, |ui| {
            segmented(ui, &mut self.mode, &[(Mode::Shrink, "Shrink photos"), (Mode::Dupes, "Find duplicates")]);
            egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
                section(ui, "Source folder");
                ui.horizontal(|ui| {
                    let text = self.source.as_ref().map(|p| p.display().to_string()).unwrap_or("No folder selected".into());
                    let w = ui.available_width() - 80.0;
                    path_label(ui, w, 30.0, RichText::new(text).monospace().size(12.5));
                    if ui.add_sized([72.0, 30.0], egui::Button::new("Browse")).clicked() {
                        if let Some(p) = rfd::FileDialog::new().pick_folder() {
                            self.set_source(p);
                        }
                    }
                });
                ui.checkbox(&mut self.recursive, "Include subfolders");

                if self.mode == Mode::Dupes {
                    self.dupes.settings_ui(ui);
                    self.threads_ui(ui);
                    return;
                }

                section(ui, "Convert these formats");
                ui.horizontal_wrapped(|ui| {
                    for (i, f) in InputFormat::ALL.iter().enumerate() {
                        ui.checkbox(&mut self.inputs[i], f.label());
                    }
                });

                section(ui, "Output format");
                segmented(ui, &mut self.output, &OutputFormat::ALL.map(|f| (f, f.label())));
                if self.output == OutputFormat::Png {
                    hint(ui, "PNG is lossless, so photos usually get bigger, not smaller.", WARN);
                } else if self.output == OutputFormat::Avif {
                    hint(ui, "Smallest files, but slow (about 20–30 seconds per large photo). EXIF can't be kept in AVIF.", WARN);
                }

                if self.output.uses_quality() {
                    section(ui, "Quality");
                    ui.spacing_mut().slider_width = ui.available_width() - 60.0;
                    ui.add(egui::Slider::new(&mut self.quality, 40..=95));
                    hint(ui, "80–85 looks identical to the original for most photos.", MUTED);
                }

                section(ui, "Maximum size (px)");
                ui.horizontal(|ui| {
                    ui.add_sized([110.0, 28.0], egui::TextEdit::singleline(&mut self.max_w).hint_text("Width"));
                    ui.label("×");
                    ui.add_sized([110.0, 28.0], egui::TextEdit::singleline(&mut self.max_h).hint_text("Height"));
                });
                hint(ui, "Leave empty for no limit. Keeps proportions, never enlarges.", MUTED);

                section(ui, "Metadata (EXIF, GPS, camera)");
                segmented(ui, &mut self.keep_meta, &[(true, "Keep"), (false, "Wipe")]);

                section(ui, "Save to");
                segmented(ui, &mut self.replace, &[(false, "New folder"), (true, "Replace originals")]);
                if self.replace {
                    hint(ui, "Originals are overwritten after each new file is verified. There's no undo.", WARN);
                } else if let Some(out) = self.out_dir() {
                    ui.horizontal(|ui| {
                        let w = ui.available_width() - 80.0;
                        path_label(ui, w, 24.0, RichText::new(out.display().to_string()).monospace().size(12.0).color(MUTED));
                        if ui.add_sized([72.0, 24.0], egui::Button::new("Change")).clicked() {
                            if let Some(p) = rfd::FileDialog::new().pick_folder() {
                                self.custom_out = Some(p);
                            }
                        }
                    });
                }

                self.threads_ui(ui);
            });
        });
    }

    fn threads_ui(&mut self, ui: &mut egui::Ui) {
        section(ui, "Files at once");
        ui.spacing_mut().slider_width = ui.available_width() - 60.0;
        ui.add(egui::Slider::new(&mut self.threads, 1..=self.max_threads));
        hint(ui, "Lower this if the drive is slow or the PC gets sluggish.", MUTED);
    }

    fn progress_ui(&mut self, ui: &mut egui::Ui) {
        let running = self.running();
        let paused = self.run.as_ref().is_some_and(|r| r.control.pause.load(Ordering::Relaxed));

        // Action bar
        ui.horizontal(|ui| {
            if running {
                let label = if paused { "Resume" } else { "Pause" };
                if ui.add(big_button(label, false)).clicked() {
                    let run = self.run.as_mut().unwrap();
                    let now_paused = !paused;
                    run.control.pause.store(now_paused, Ordering::Relaxed);
                    if now_paused {
                        run.paused_since = Some(Instant::now());
                    } else if let Some(t) = run.paused_since.take() {
                        run.paused_total += t.elapsed();
                    }
                }
                if ui.add(big_button("Cancel", false)).clicked() {
                    let c = &self.run.as_ref().unwrap().control;
                    c.cancel.store(true, Ordering::Relaxed);
                    c.pause.store(false, Ordering::Relaxed);
                }
            } else {
                if ui.add(big_button("Start", true)).clicked() {
                    if self.replace && self.settings().is_ok() {
                        self.confirm_replace = true;
                    } else {
                        self.start(false);
                    }
                }
                if ui.add(big_button("Dry run", false)).on_hover_text("Test a sample of files without writing anything, and estimate the savings").clicked() {
                    self.start(true);
                }
            }
        });
        if let Some(e) = &self.error {
            ui.add_space(6.0);
            ui.label(RichText::new(e).color(BAD));
        }
        ui.add_space(20.0);

        if let Some(est) = &self.estimate {
            card(ui, |ui| {
                ui.label(RichText::new("Dry run estimate").color(MUTED));
                ui.label(
                    RichText::new(format!("≈ {} saved", bytes(est.projected_saving())))
                        .size(24.0)
                        .color(GOOD)
                        .strong(),
                );
                let pct = if est.sample_old > 0 { 100.0 * (1.0 - est.sample_new as f64 / est.sample_old as f64) } else { 0.0 };
                ui.label(format!(
                    "{} files, {} in total. A sample of {} shrank by {pct:.0}%.",
                    est.files,
                    bytes(est.bytes),
                    est.sampled
                ));
            });
            ui.add_space(16.0);
        }

        let Some(run) = &self.run else {
            ui.add_space(60.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("Choose a folder (or drop one here), pick your settings, then press Start.").size(15.0).color(MUTED));
                ui.label(RichText::new("Try a dry run first to see how much space you'll save.").color(MUTED));
            });
            return;
        };

        if let Some(f) = &run.fatal {
            ui.label(RichText::new(f).color(BAD));
            return;
        }

        // Overall progress
        let frac = if run.total_bytes > 0 { run.done_bytes as f32 / run.total_bytes as f32 } else if run.finished.is_some() { 1.0 } else { 0.0 };
        let shown = ui.ctx().animate_value_with_time(egui::Id::unique("overall"), frac, 0.3);
        let title = match (run.finished, run.dry, paused) {
            (Some(true), _, _) => "Cancelled",
            (Some(false), true, _) => "Dry run complete",
            (Some(false), false, _) => "Done",
            (None, _, true) => "Paused",
            (None, true, _) => "Testing a sample…",
            (None, false, _) => "Converting…",
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(title).size(16.0).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(format!("{:.0}%", frac * 100.0)).size(28.0).strong());
            });
        });
        ui.add(egui::ProgressBar::new(shown).desired_height(10.0).fill(ACCENT).corner_radius(CornerRadius::same(5)));
        ui.add_space(6.0);

        let elapsed = run.started.elapsed()
            - run.paused_total
            - run.paused_since.map(|t| t.elapsed()).unwrap_or_default();
        let eta = if run.finished.is_none() && run.done_bytes > 0 && frac < 1.0 {
            let secs = elapsed.as_secs_f64() / run.done_bytes as f64 * (run.total_bytes - run.done_bytes) as f64;
            format!("{} left", duration(secs))
        } else {
            format!("{} elapsed", duration(elapsed.as_secs_f64()))
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("{} / {} files", run.done_files, run.total_files)).color(MUTED));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(eta).color(MUTED));
            });
        });
        ui.add_space(14.0);

        // Stat tiles
        let saved = run.old_sum.saturating_sub(run.new_sum);
        ui.columns(4, |c| {
            stat(&mut c[0], if run.dry { "Sample saved" } else { "Space saved" }, &bytes(saved), GOOD);
            stat(&mut c[1], "Converted", &run.converted.to_string(), ui_text());
            stat(&mut c[2], "Kept / skipped", &format!("{} / {}", run.kept, run.skipped), ui_text());
            stat(&mut c[3], "Errors", &run.failed.len().to_string(), if run.failed.is_empty() { ui_text() } else { BAD });
        });
        ui.add_space(18.0);

        // Per-file progress
        if !run.workers.is_empty() {
            ui.label(RichText::new("Now processing").color(MUTED));
            ui.add_space(4.0);
            for (id, w) in &run.workers {
                let f = ui.ctx().animate_value_with_time(egui::Id::unique(("worker", *id)), w.stage.fraction(), 0.25);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&w.name).monospace().size(12.5));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(w.stage.label()).size(12.0).color(MUTED));
                    });
                });
                ui.add(egui::ProgressBar::new(f).desired_height(5.0).fill(ACCENT.gamma_multiply(0.8)).corner_radius(CornerRadius::same(3)));
                ui.add_space(6.0);
            }
            ui.add_space(10.0);
        }

        if !run.recent.is_empty() {
            ui.label(RichText::new("Recent").color(MUTED));
            ui.add_space(4.0);
            for (name, detail, color) in &run.recent {
                ui.horizontal(|ui| {
                    ui.add(egui::Label::new(RichText::new(name).monospace().size(12.0)).truncate());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(RichText::new(detail).size(12.0).color(*color)).truncate());
                    });
                });
            }
        }

        if run.finished.is_some() && !run.failed.is_empty() {
            ui.add_space(12.0);
            egui::CollapsingHeader::new(RichText::new(match run.failed.len() { 1 => "1 file had a problem".to_string(), n => format!("{n} files had problems") }).color(BAD)).show(ui, |ui| {
                egui::ScrollArea::vertical().max_height(160.0).show(ui, |ui| {
                    for (p, e) in &run.failed {
                        ui.label(RichText::new(format!("{}  —  {e}", short(p))).size(12.0));
                    }
                });
            });
        }
    }

    fn confirm_ui(&mut self, ctx: &egui::Context) {
        let mut open = true;
        let mut go = false;
        egui::Window::new("Replace the originals?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_max_width(380.0);
                ui.label("Each original photo will be overwritten once its smaller version has been verified. Removable drives usually have no Recycle Bin, so this can't be undone.");
                ui.add_space(6.0);
                ui.label(RichText::new("Make sure you have a backup, or run a dry run first.").color(WARN));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.add(big_button("Replace originals", true)).clicked() {
                        go = true;
                    }
                    if ui.add(big_button("Go back", false)).clicked() {
                        self.confirm_replace = false;
                    }
                });
            });
        if !open {
            self.confirm_replace = false;
        }
        if go {
            self.confirm_replace = false;
            self.start(false);
        }
    }
}

fn setup_style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.style_mut_of(egui::Theme::Dark, |s| {
        s.spacing.item_spacing = Vec2::new(8.0, 8.0);
        s.spacing.button_padding = Vec2::new(12.0, 6.0);
        s.spacing.interact_size.y = 26.0;
        let v = &mut s.visuals;
        v.panel_fill = Color32::from_rgb(18, 19, 23);
        v.window_fill = Color32::from_rgb(30, 32, 38);
        v.extreme_bg_color = Color32::from_rgb(14, 15, 18);
        v.selection.bg_fill = ACCENT.gamma_multiply(0.45);
        v.selection.stroke = Stroke::new(1.0, ACCENT);
        v.hyperlink_color = ACCENT;
        let r = CornerRadius::same(7);
        for w in [&mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.noninteractive, &mut v.widgets.open] {
            w.corner_radius = r;
        }
        v.widgets.inactive.weak_bg_fill = Color32::from_rgb(38, 41, 48);
        v.widgets.inactive.bg_fill = Color32::from_rgb(38, 41, 48);
        v.widgets.hovered.weak_bg_fill = Color32::from_rgb(50, 54, 63);
        v.widgets.hovered.bg_fill = Color32::from_rgb(50, 54, 63);
        v.window_corner_radius = CornerRadius::same(12);
    });
}

fn ui_text() -> Color32 {
    Color32::from_rgb(225, 228, 235)
}

fn path_label(ui: &mut egui::Ui, w: f32, h: f32, text: RichText) {
    ui.allocate_ui_with_layout(Vec2::new(w, h), egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.set_min_size(Vec2::new(w, h));
        ui.add(egui::Label::new(text).truncate());
    });
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(12.0);
    ui.label(RichText::new(title).size(12.5).color(MUTED));
}

fn hint(ui: &mut egui::Ui, text: &str, color: Color32) {
    ui.label(RichText::new(text).size(11.5).color(color));
}

fn segmented<T: PartialEq + Copy>(ui: &mut egui::Ui, value: &mut T, options: &[(T, &str)]) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (v, label) in options {
            let selected = *value == *v;
            let text = RichText::new(*label).color(if selected { Color32::WHITE } else { MUTED });
            let btn = egui::Button::new(text)
                .fill(if selected { ACCENT.gamma_multiply(0.55) } else { Color32::from_rgb(34, 37, 44) })
                .min_size(Vec2::new(0.0, 28.0));
            if ui.add(btn).clicked() {
                *value = *v;
            }
        }
    });
}

fn big_button(label: &str, primary: bool) -> egui::Button<'static> {
    let text = RichText::new(label.to_string()).size(14.0).strong();
    let b = egui::Button::new(if primary { text.color(Color32::WHITE) } else { text }).min_size(Vec2::new(110.0, 36.0));
    if primary { b.fill(ACCENT.gamma_multiply(0.85)) } else { b }
}

fn card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(Color32::from_rgb(28, 31, 37))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(16.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        });
}

fn stat(ui: &mut egui::Ui, label: &str, value: &str, color: Color32) {
    card(ui, |ui| {
        ui.label(RichText::new(label).size(12.0).color(MUTED));
        ui.label(RichText::new(value).size(20.0).strong().color(color));
    });
}

fn bytes(n: u64) -> String {
    let n = n as f64;
    if n >= 1e9 {
        format!("{:.2} GB", n / 1e9)
    } else if n >= 1e6 {
        format!("{:.1} MB", n / 1e6)
    } else {
        format!("{:.0} KB", n / 1e3)
    }
}

fn duration(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 3600 {
        format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
    } else {
        format!("{}m {:02}s", s / 60, s % 60)
    }
}

fn short(p: &Path) -> String {
    let parts: Vec<_> = p.components().rev().take(2).collect();
    parts.iter().rev().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("\\")
}
