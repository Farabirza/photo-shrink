//! Bulk photo conversion engine. UI-agnostic: progress is reported through a channel.

mod convert;
pub mod dupes;

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rayon::prelude::*;

pub use convert::fit_within;

/// Name of the resume log written to the source folder in Replace mode.
pub const DONE_LOG: &str = ".photo-shrink-done.log";
const TMP_SUFFIX: &str = ".photo-shrink-tmp";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InputFormat {
    Jpeg,
    Png,
    WebP,
    Bmp,
    Tiff,
}

impl InputFormat {
    pub const ALL: [InputFormat; 5] = [Self::Jpeg, Self::Png, Self::WebP, Self::Bmp, Self::Tiff];
    pub fn label(self) -> &'static str {
        match self {
            Self::Jpeg => "JPG",
            Self::Png => "PNG",
            Self::WebP => "WebP",
            Self::Bmp => "BMP",
            Self::Tiff => "TIFF",
        }
    }
    fn extensions(self) -> &'static [&'static str] {
        match self {
            Self::Jpeg => &["jpg", "jpeg", "jpe", "jfif"],
            Self::Png => &["png"],
            Self::WebP => &["webp"],
            Self::Bmp => &["bmp"],
            Self::Tiff => &["tif", "tiff"],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OutputFormat {
    Jpeg,
    WebP,
    Avif,
    Png,
}

impl OutputFormat {
    pub const ALL: [OutputFormat; 4] = [Self::Jpeg, Self::WebP, Self::Avif, Self::Png];
    pub fn label(self) -> &'static str {
        match self {
            Self::Jpeg => "JPG",
            Self::WebP => "WebP",
            Self::Avif => "AVIF",
            Self::Png => "PNG",
        }
    }
    /// Extensions that already mean this format (kept as-is to avoid renames).
    fn extensions(self) -> &'static [&'static str] {
        match self {
            Self::Jpeg => &["jpg", "jpeg", "jpe", "jfif"],
            Self::WebP => &["webp"],
            Self::Avif => &["avif"],
            Self::Png => &["png"],
        }
    }
    pub fn uses_quality(self) -> bool {
        self != Self::Png
    }
    pub fn keeps_exif(self) -> bool {
        self != Self::Avif
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputMode {
    /// Write converted files into this folder, mirroring the source's subfolders.
    NewFolder(PathBuf),
    /// Replace each original after the new file has been verified.
    Replace,
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub source: PathBuf,
    pub recursive: bool,
    pub inputs: HashSet<InputFormat>,
    pub output: OutputFormat,
    pub quality: u8,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub mode: OutputMode,
    pub keep_metadata: bool,
    pub threads: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Reading,
    Decoding,
    Resizing,
    Encoding,
    Verifying,
    Writing,
}

impl Stage {
    pub fn label(self) -> &'static str {
        match self {
            Self::Reading => "Reading",
            Self::Decoding => "Decoding",
            Self::Resizing => "Resizing",
            Self::Encoding => "Encoding",
            Self::Verifying => "Verifying",
            Self::Writing => "Writing",
        }
    }
    /// Rough share of a file's work completed once this stage starts.
    pub fn fraction(self) -> f32 {
        match self {
            Self::Reading => 0.02,
            Self::Decoding => 0.12,
            Self::Resizing => 0.35,
            Self::Encoding => 0.45,
            Self::Verifying => 0.85,
            Self::Writing => 0.93,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Outcome {
    Converted,
    /// The result wasn't smaller, so the original was kept (or copied).
    KeptOriginal,
    /// Already processed in an earlier run.
    AlreadyDone,
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct FileResult {
    pub path: PathBuf,
    pub old_size: u64,
    pub new_size: u64,
    pub outcome: Outcome,
}

#[derive(Clone, Debug)]
pub enum Event {
    Scanned { files: usize, bytes: u64 },
    Started { worker: usize, path: PathBuf },
    Stage { worker: usize, stage: Stage },
    Finished { worker: usize, result: FileResult },
    /// Dry run only: projected totals based on a sample.
    Estimate(Estimate),
    Done { cancelled: bool },
    Fatal(String),
}

#[derive(Clone, Debug)]
pub struct Estimate {
    pub files: usize,
    pub bytes: u64,
    pub sampled: usize,
    pub sample_old: u64,
    pub sample_new: u64,
}

impl Estimate {
    pub fn projected_saving(&self) -> u64 {
        if self.sample_old == 0 {
            return 0;
        }
        let ratio = self.sample_new as f64 / self.sample_old as f64;
        (self.bytes as f64 * (1.0 - ratio)).max(0.0) as u64
    }
}

#[derive(Default)]
pub struct Control {
    pub cancel: AtomicBool,
    pub pause: AtomicBool,
}

struct Job {
    src: PathBuf,
    size: u64,
    /// Where the converted file goes.
    dest: PathBuf,
    /// Where an unchanged copy goes (New folder mode) if conversion doesn't help.
    copy_dest: Option<PathBuf>,
    /// Relative paths recorded in the resume log (Replace mode): the new file,
    /// or the original when it was kept.
    rel: String,
    src_rel: String,
}

/// Process every matching image. Blocks until finished; call from a background thread.
pub fn run(settings: Settings, control: Arc<Control>, tx: Sender<Event>) {
    execute(settings, control, tx, false)
}

/// Encode a sample of files in memory (nothing is written) and project the savings.
pub fn dry_run(settings: Settings, control: Arc<Control>, tx: Sender<Event>) {
    execute(settings, control, tx, true)
}

fn execute(settings: Settings, control: Arc<Control>, tx: Sender<Event>, dry: bool) {
    let jobs = match plan(&settings) {
        Ok(j) => j,
        Err(e) => {
            let _ = tx.send(Event::Fatal(e));
            return;
        }
    };
    let total_bytes = jobs.iter().map(|j| j.size).sum();
    let total_files = jobs.len();

    let jobs: Vec<Job> = if dry {
        // Evenly spread sample across the whole folder tree.
        let n = jobs.len().min(24);
        let step = if n == 0 { 1.0 } else { jobs.len() as f64 / n as f64 };
        let mut jobs = jobs;
        let picks: HashSet<usize> = (0..n).map(|i| (i as f64 * step) as usize).collect();
        let mut i = 0;
        jobs.retain(|_| {
            i += 1;
            picks.contains(&(i - 1))
        });
        jobs
    } else {
        jobs
    };
    let _ = tx.send(Event::Scanned {
        files: jobs.len(),
        bytes: jobs.iter().map(|j| j.size).sum(),
    });

    let done_log = if !dry && settings.mode == OutputMode::Replace {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(settings.source.join(DONE_LOG))
            .ok()
            .map(Mutex::new)
    } else {
        None
    };

    let pool = match rayon::ThreadPoolBuilder::new().num_threads(settings.threads.max(1)).build() {
        Ok(p) => p,
        Err(e) => {
            let _ = tx.send(Event::Fatal(format!("couldn't start workers: {e}")));
            return;
        }
    };
    let opts = convert::Options {
        format: settings.output,
        quality: settings.quality,
        max_width: settings.max_width,
        max_height: settings.max_height,
        keep_metadata: settings.keep_metadata,
    };

    let results: Mutex<(u64, u64)> = Mutex::new((0, 0));
    pool.install(|| {
        jobs.par_iter().with_max_len(1).for_each_with(tx.clone(), |tx, job| {
            while control.pause.load(Ordering::Relaxed) && !control.cancel.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
            }
            if control.cancel.load(Ordering::Relaxed) {
                return;
            }
            let worker = rayon::current_thread_index().unwrap_or(0);
            let _ = tx.send(Event::Started { worker, path: job.src.clone() });
            let mut stage = |s| {
                let _ = tx.send(Event::Stage { worker, stage: s });
            };
            let result = process(job, &settings, &opts, dry, done_log.as_ref(), &mut stage);
            if dry {
                let mut r = results.lock().unwrap();
                r.0 += result.old_size;
                r.1 += if matches!(result.outcome, Outcome::Converted) { result.new_size } else { result.old_size };
            }
            let _ = tx.send(Event::Finished { worker, result });
        });
    });

    let cancelled = control.cancel.load(Ordering::Relaxed);
    if dry && !cancelled {
        let (sample_old, sample_new) = *results.lock().unwrap();
        let _ = tx.send(Event::Estimate(Estimate {
            files: total_files,
            bytes: total_bytes,
            sampled: jobs.len(),
            sample_old,
            sample_new,
        }));
    }
    let _ = tx.send(Event::Done { cancelled });
}

fn process(
    job: &Job,
    settings: &Settings,
    opts: &convert::Options,
    dry: bool,
    done_log: Option<&Mutex<File>>,
    stage: &mut dyn FnMut(Stage),
) -> FileResult {
    let mut res = FileResult { path: job.src.clone(), old_size: job.size, new_size: job.size, outcome: Outcome::Converted };

    // Resume: skip work finished by an earlier run.
    if !dry {
        let already = match &settings.mode {
            OutputMode::NewFolder(_) => job.dest.exists() || job.copy_dest.as_ref().is_some_and(|p| p.exists()),
            OutputMode::Replace => false, // handled at planning time via the log
        };
        if already {
            res.outcome = Outcome::AlreadyDone;
            return res;
        }
    }

    stage(Stage::Reading);
    let input = match fs::read(&job.src) {
        Ok(b) => b,
        Err(e) => return fail(res, format!("can't read file: {e}")),
    };
    res.old_size = input.len() as u64;

    let encoded = match convert::convert(&input, opts, stage) {
        Ok(e) => e,
        Err(e) => return fail(res, e),
    };
    res.new_size = encoded.bytes.len() as u64;

    if encoded.bytes.len() >= input.len() {
        res.outcome = Outcome::KeptOriginal;
        res.new_size = res.old_size;
        if !dry {
            stage(Stage::Writing);
            if let Some(copy) = &job.copy_dest {
                if let Err(e) = write_atomic(copy, &input, &job.src) {
                    return fail(res, e);
                }
            }
            log_done(done_log, &job.src_rel);
        }
        return res;
    }
    if dry {
        return res;
    }

    stage(Stage::Writing);
    if let Err(e) = write_atomic(&job.dest, &encoded.bytes, &job.src) {
        return fail(res, e);
    }
    if settings.mode == OutputMode::Replace && !same_path(&job.dest, &job.src) {
        if let Err(e) = fs::remove_file(&job.src) {
            return fail(res, format!("converted, but couldn't remove the original: {e}"));
        }
    }
    log_done(done_log, &job.rel);
    res
}

fn fail(mut res: FileResult, msg: String) -> FileResult {
    res.new_size = res.old_size;
    res.outcome = Outcome::Failed(msg);
    res
}

/// Write to a temp file next to the target, then rename over it, so a crash
/// or unplugged drive never leaves a half-written photo. Keeps the source's
/// modified date so photo apps still sort correctly.
fn write_atomic(dest: &Path, bytes: &[u8], src: &Path) -> Result<(), String> {
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("can't create folder: {e}"))?;
    }
    let mut tmp = dest.as_os_str().to_owned();
    tmp.push(TMP_SUFFIX);
    let tmp = PathBuf::from(tmp);
    let result = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        if let Ok(m) = fs::metadata(src).and_then(|m| m.modified()) {
            let _ = f.set_modified(m);
        }
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, dest)
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(format!("can't write output: {e}"));
    }
    Ok(())
}

fn log_done(log: Option<&Mutex<File>>, rel: &str) {
    if let Some(log) = log {
        let mut f = log.lock().unwrap();
        let _ = writeln!(f, "{rel}");
        let _ = f.flush();
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

fn key(p: &Path) -> String {
    p.to_string_lossy().to_lowercase()
}

/// Scan the source folder and work out every file's destination.
fn plan(s: &Settings) -> Result<Vec<Job>, String> {
    if !s.source.is_dir() {
        return Err("The source folder doesn't exist.".into());
    }
    let exts: HashSet<&str> = s.inputs.iter().flat_map(|f| f.extensions().iter().copied()).collect();
    let out_root = match &s.mode {
        OutputMode::NewFolder(p) => Some(p.clone()),
        OutputMode::Replace => None,
    };
    if let Some(out) = &out_root {
        if same_path(out, &s.source) {
            return Err("The output folder must be different from the source folder.".into());
        }
    }
    let out_key = out_root.as_deref().map(key);
    // Files set aside by the duplicate finder aren't part of the collection.
    let dupes_key = key(&s.source.join(dupes::DUPES_DIR));

    let done: HashSet<String> = if s.mode == OutputMode::Replace {
        File::open(s.source.join(DONE_LOG))
            .map(|f| BufReader::new(f).lines().map_while(Result::ok).map(|l| l.to_lowercase()).collect())
            .unwrap_or_default()
    } else {
        HashSet::new()
    };

    let mut walker = walkdir::WalkDir::new(&s.source).follow_links(false).sort_by_file_name();
    if !s.recursive {
        walker = walker.max_depth(1);
    }
    let mut taken: HashSet<String> = HashSet::new();
    let mut jobs = Vec::new();
    for entry in walker.into_iter().filter_map(Result::ok) {
        let path = entry.path();
        // Never re-process our own output if it lives inside the source folder.
        if let Some(ok) = &out_key {
            if key(path).starts_with(ok.as_str()) {
                continue;
            }
        }
        if !entry.file_type().is_file() || key(path).starts_with(&dupes_key) {
            continue;
        }
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else { continue };
        let ext_l = ext.to_lowercase();
        if !exts.contains(ext_l.as_str()) {
            continue;
        }
        let Ok(rel) = path.strip_prefix(&s.source) else { continue };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if done.contains(&rel_str.to_lowercase()) {
            continue;
        }

        // Keep the original extension spelling when the format doesn't change.
        let new_ext = if s.output.extensions().contains(&ext_l.as_str()) { ext.to_string() } else { s.output.extensions()[0].to_string() };
        let base = match &out_root {
            Some(out) => out.join(rel),
            None => path.to_path_buf(),
        };
        let mut dest = base.with_extension(&new_ext);
        let mut n = 2;
        loop {
            let clash_in_run = taken.contains(&key(&dest));
            let clash_on_disk = out_root.is_none() && !same_path(&dest, path) && dest.exists();
            if !clash_in_run && !clash_on_disk {
                break;
            }
            let stem = base.file_stem().unwrap_or_default().to_string_lossy().to_string();
            dest = base.with_file_name(format!("{stem}-{n}.{new_ext}"));
            n += 1;
        }
        taken.insert(key(&dest));

        let dest_rel = match &out_root {
            Some(out) => dest.strip_prefix(out).unwrap_or(&dest).to_path_buf(),
            None => dest.strip_prefix(&s.source).unwrap_or(&dest).to_path_buf(),
        };
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        jobs.push(Job {
            src: path.to_path_buf(),
            size,
            copy_dest: out_root.as_ref().map(|out| out.join(rel)),
            rel: dest_rel.to_string_lossy().replace('\\', "/"),
            src_rel: rel_str,
            dest,
        });
    }
    Ok(jobs)
}
