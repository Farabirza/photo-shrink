//! Duplicate finder: groups images that are byte-identical or look the same
//! (re-saved, re-compressed, resized or converted copies), picks the copy to
//! keep, and removes the rest to the Recycle Bin or a holding folder.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::Hasher;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use image::{DynamicImage, ImageDecoder, ImageReader};
use rayon::prelude::*;

use crate::{Control, InputFormat};

/// Folder (inside the scanned folder) that "Move to folder" puts duplicates in.
/// Both scanners skip it.
pub const DUPES_DIR: &str = "Duplicates (photo-shrink)";
const THUMB: u32 = 160;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strictness {
    /// Only byte-for-byte identical files.
    Exact,
    /// Same picture, re-saved or resized.
    Strict,
    /// Also tolerates heavier compression or small edits.
    Normal,
    /// Catches more, but may group pictures that are only similar.
    Loose,
}

impl Strictness {
    pub const ALL: [Strictness; 4] = [Self::Exact, Self::Strict, Self::Normal, Self::Loose];
    pub fn label(self) -> &'static str {
        match self {
            Self::Exact => "Exact",
            Self::Strict => "Strict",
            Self::Normal => "Normal",
            Self::Loose => "Loose",
        }
    }
    /// Max differing fingerprint bits (out of 256), and max clearly changed
    /// pixels in the 64×64 check (a changed date on a poster is ~15).
    fn max_distance(self) -> Option<(u32, usize)> {
        match self {
            Self::Exact => None,
            Self::Strict => Some((8, 3)),
            Self::Normal => Some((16, 6)),
            Self::Loose => Some((28, 10)),
        }
    }
}

#[derive(Clone, Debug)]
pub struct DupeSettings {
    pub source: PathBuf,
    pub recursive: bool,
    pub inputs: HashSet<InputFormat>,
    pub strictness: Strictness,
    pub threads: usize,
}

#[derive(Clone, Debug)]
pub struct Thumb {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct DupeFile {
    pub path: PathBuf,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    pub modified: Option<SystemTime>,
    pub thumb: Option<Thumb>,
}

#[derive(Clone, Debug)]
pub struct DupeGroup {
    /// The suggested copy to keep is first.
    pub files: Vec<DupeFile>,
    /// Every file in the group has identical bytes.
    pub identical: bool,
}

#[derive(Clone, Debug)]
pub enum DupeEvent {
    Scanned { files: usize, bytes: u64 },
    /// One file fingerprinted.
    Progress { bytes: u64, path: PathBuf },
    /// Fingerprinting finished; building previews for `files` duplicates.
    Previews { files: usize },
    PreviewDone,
    Finished { groups: Vec<DupeGroup>, failed: Vec<(PathBuf, String)>, cancelled: bool },
    Fatal(String),
}

struct Item {
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
    content: u64,
    width: u32,
    height: u32,
    fingerprint: Option<[u64; 4]>,
    /// 64×64 grey copy, used to confirm a fingerprint match (catches small edits like changed text).
    detail: Vec<u8>,
}

const DETAIL: u32 = 64;

/// Scan the folder and report groups of duplicates. Blocks; call from a background thread.
pub fn find_duplicates(s: DupeSettings, control: Arc<Control>, tx: Sender<DupeEvent>) {
    let files = match collect(&s.source, s.recursive, &s.inputs) {
        Ok(f) => f,
        Err(e) => {
            let _ = tx.send(DupeEvent::Fatal(e));
            return;
        }
    };
    let pool = match rayon::ThreadPoolBuilder::new().num_threads(s.threads.max(1)).build() {
        Ok(p) => p,
        Err(e) => {
            let _ = tx.send(DupeEvent::Fatal(format!("couldn't start workers: {e}")));
            return;
        }
    };
    let cancelled = || control.cancel.load(Ordering::Relaxed);
    let exact_only = s.strictness.max_distance().is_none();

    // Exact mode only needs to read files that share a size with another file.
    let candidates: Vec<(PathBuf, u64, Option<SystemTime>)> = if exact_only {
        let mut by_size: HashMap<u64, usize> = HashMap::new();
        for f in &files {
            *by_size.entry(f.1).or_default() += 1;
        }
        files.into_iter().filter(|f| by_size[&f.1] > 1).collect()
    } else {
        files
    };
    let _ = tx.send(DupeEvent::Scanned { files: candidates.len(), bytes: candidates.iter().map(|f| f.1).sum() });

    let failed = Mutex::new(Vec::new());
    let items: Vec<Item> = pool.install(|| {
        candidates
            .par_iter()
            .with_max_len(1)
            .map_init(
                || tx.clone(),
                |tx, (path, size, modified)| {
                    if cancelled() {
                        return None;
                    }
                    let r = fingerprint(path, !exact_only);
                    let _ = tx.send(DupeEvent::Progress { bytes: *size, path: path.clone() });
                    match r {
                        Ok(f) => Some(Item {
                            path: path.clone(),
                            size: *size,
                            modified: *modified,
                            content: f.content,
                            width: f.width,
                            height: f.height,
                            fingerprint: f.fingerprint,
                            detail: f.detail,
                        }),
                        Err(e) => {
                            failed.lock().unwrap().push((path.clone(), e));
                            None
                        }
                    }
                },
            )
            .flatten()
            .collect()
    });
    let mut failed = failed.into_inner().unwrap();
    if cancelled() {
        let _ = tx.send(DupeEvent::Finished { groups: Vec::new(), failed, cancelled: true });
        return;
    }

    let clusters = pool.install(|| cluster(&items, s.strictness.max_distance()));

    // Previews (and dimensions, in exact mode) for group members only.
    let members: Vec<usize> = clusters.iter().flatten().copied().collect();
    let _ = tx.send(DupeEvent::Previews { files: members.len() });
    let thumbs: HashMap<usize, (u32, u32, Option<Thumb>)> = pool.install(|| {
        members
            .par_iter()
            .with_max_len(1)
            .map_init(
                || tx.clone(),
                |tx, &i| {
                    let r = if cancelled() { None } else { preview(&items[i].path).ok() };
                    let _ = tx.send(DupeEvent::PreviewDone);
                    let (w, h, t) = match r {
                        Some((w, h, t)) => (w, h, Some(t)),
                        None => (items[i].width, items[i].height, None),
                    };
                    (i, (w, h, t))
                },
            )
            .collect()
    });
    if cancelled() {
        let _ = tx.send(DupeEvent::Finished { groups: Vec::new(), failed, cancelled: true });
        return;
    }

    let mut groups: Vec<DupeGroup> = clusters
        .into_iter()
        .map(|c| {
            let identical = c.iter().all(|&i| items[i].content == items[c[0]].content && items[i].size == items[c[0]].size);
            let mut files: Vec<DupeFile> = c
                .iter()
                .map(|&i| {
                    let it = &items[i];
                    let (w, h, t) = thumbs.get(&i).cloned().unwrap_or((it.width, it.height, None));
                    DupeFile { path: it.path.clone(), size: it.size, width: w, height: h, modified: it.modified, thumb: t }
                })
                .collect();
            sort_keeper_first(&mut files);
            DupeGroup { files, identical }
        })
        .collect();
    // Biggest savings first.
    groups.sort_by_key(|g| std::cmp::Reverse(g.files.iter().skip(1).map(|f| f.size).sum::<u64>()));
    failed.sort();
    let _ = tx.send(DupeEvent::Finished { groups, failed, cancelled: false });
}

/// Best copy first: most pixels, then biggest file, then oldest, then shortest path.
fn sort_keeper_first(files: &mut [DupeFile]) {
    files.sort_by(|a, b| {
        let pa = a.width as u64 * a.height as u64;
        let pb = b.width as u64 * b.height as u64;
        pb.cmp(&pa)
            .then(b.size.cmp(&a.size))
            .then(a.modified.cmp(&b.modified))
            .then(a.path.as_os_str().len().cmp(&b.path.as_os_str().len()))
            .then(a.path.cmp(&b.path))
    });
}

fn collect(source: &Path, recursive: bool, inputs: &HashSet<InputFormat>) -> Result<Vec<(PathBuf, u64, Option<SystemTime>)>, String> {
    if !source.is_dir() {
        return Err("The source folder doesn't exist.".into());
    }
    let exts: HashSet<&str> = inputs.iter().flat_map(|f| f.extensions().iter().copied()).collect();
    let mut walker = walkdir::WalkDir::new(source).follow_links(false).sort_by_file_name();
    if !recursive {
        walker = walker.max_depth(1);
    }
    let skip = source.join(DUPES_DIR);
    let mut out = Vec::new();
    for entry in walker.into_iter().filter_entry(|e| e.path() != skip).filter_map(Result::ok) {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else { continue };
        if !exts.contains(ext.to_lowercase().as_str()) {
            continue;
        }
        let meta = entry.metadata().ok();
        out.push((
            path.to_path_buf(),
            meta.as_ref().map(|m| m.len()).unwrap_or(0),
            meta.and_then(|m| m.modified().ok()),
        ));
    }
    Ok(out)
}

fn decode(bytes: &[u8]) -> Result<DynamicImage, String> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().map_err(|e| format!("can't read file: {e}"))?;
    reader.no_limits();
    let mut decoder = reader.into_decoder().map_err(|e| format!("unsupported or corrupt image: {e}"))?;
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).map_err(|e| format!("corrupt image: {e}"))?;
    img.apply_orientation(orientation);
    Ok(img)
}

struct Print {
    content: u64,
    width: u32,
    height: u32,
    fingerprint: Option<[u64; 4]>,
    detail: Vec<u8>,
}

/// Content hash of the bytes, plus (unless exact-only) dimensions and a visual fingerprint.
fn fingerprint(path: &Path, visual: bool) -> Result<Print, String> {
    let bytes = if visual {
        fs::read(path).map_err(|e| format!("can't read file: {e}"))?
    } else {
        // Exact mode: hash in chunks, no need to hold the file.
        let mut f = fs::File::open(path).map_err(|e| format!("can't read file: {e}"))?;
        let mut h = std::hash::DefaultHasher::new();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = f.read(&mut buf).map_err(|e| format!("can't read file: {e}"))?;
            if n == 0 {
                break;
            }
            h.write(&buf[..n]);
        }
        return Ok(Print { content: h.finish(), width: 0, height: 0, fingerprint: None, detail: Vec::new() });
    };
    let mut h = std::hash::DefaultHasher::new();
    h.write(&bytes);
    let content = h.finish();
    let img = decode(&bytes)?;
    Ok(Print {
        content,
        width: img.width(),
        height: img.height(),
        fingerprint: Some(dhash(&img)),
        detail: img.thumbnail_exact(DETAIL, DETAIL).to_luma8().into_raw(),
    })
}

/// How many of the 64×64 grey pixels differ noticeably. Re-saving or resizing
/// moves pixels by a few levels; changed text or objects move them a lot.
fn changed_pixels(a: &[u8], b: &[u8]) -> usize {
    if a.len() != b.len() {
        return usize::MAX;
    }
    a.iter().zip(b).filter(|(x, y)| x.abs_diff(**y) > 40).count()
}

/// 256-bit difference hash: shrink to 17×16 grey, compare each pixel with its right neighbour.
fn dhash(img: &DynamicImage) -> [u64; 4] {
    let small = img.thumbnail_exact(17, 16).to_luma8();
    let mut out = [0u64; 4];
    let mut bit = 0;
    for y in 0..16 {
        for x in 0..16 {
            if small.get_pixel(x, y)[0] > small.get_pixel(x + 1, y)[0] {
                out[bit / 64] |= 1 << (bit % 64);
            }
            bit += 1;
        }
    }
    out
}

fn distance(a: &[u64; 4], b: &[u64; 4]) -> u32 {
    (0..4).map(|i| (a[i] ^ b[i]).count_ones()).sum()
}

fn similar_shape(a: &Item, b: &Item) -> bool {
    let ra = a.width as f64 / a.height.max(1) as f64;
    let rb = b.width as f64 / b.height.max(1) as f64;
    (ra - rb).abs() / ra.max(rb) < 0.03
}

/// Group item indices: identical bytes always match; otherwise fingerprints
/// within `max` bits and the same shape.
fn cluster(items: &[Item], max: Option<(u32, usize)>) -> Vec<Vec<usize>> {
    let n = items.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(p: &mut [usize], mut x: usize) -> usize {
        while p[x] != x {
            p[x] = p[p[x]];
            x = p[x];
        }
        x
    }
    let union = |p: &mut Vec<usize>, a: usize, b: usize| {
        let (ra, rb) = (find(p, a), find(p, b));
        if ra != rb {
            p[ra.max(rb)] = ra.min(rb);
        }
    };

    let mut by_content: HashMap<(u64, u64), usize> = HashMap::new();
    for (i, it) in items.iter().enumerate() {
        if let Some(&j) = by_content.get(&(it.content, it.size)) {
            union(&mut parent, i, j);
        } else {
            by_content.insert((it.content, it.size), i);
        }
    }

    if let Some((max_bits, max_changed)) = max {
        let pairs: Vec<(usize, usize)> = (0..n)
            .into_par_iter()
            .flat_map_iter(|i| {
                let a = &items[i];
                ((i + 1)..n).filter_map(move |j| {
                    let b = &items[j];
                    let (Some(fa), Some(fb)) = (&a.fingerprint, &b.fingerprint) else { return None };
                    (distance(fa, fb) <= max_bits && similar_shape(a, b) && changed_pixels(&a.detail, &b.detail) <= max_changed)
                        .then_some((i, j))
                })
            })
            .collect();
        for (a, b) in pairs {
            union(&mut parent, a, b);
        }
    }

    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..n {
        let r = find(&mut parent, i);
        groups.entry(r).or_default().push(i);
    }
    groups.into_values().filter(|g| g.len() > 1).collect()
}

fn preview(path: &Path) -> Result<(u32, u32, Thumb), String> {
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let img = decode(&bytes)?;
    let t = img.thumbnail(THUMB, THUMB).to_rgba8();
    Ok((img.width(), img.height(), Thumb { width: t.width(), height: t.height(), rgba: t.into_raw() }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoveMethod {
    RecycleBin,
    /// Move into `<source>/Duplicates (photo-shrink)/`, keeping subfolders.
    MoveToFolder,
}

#[derive(Clone, Debug)]
pub enum RemoveEvent {
    Progress { done: usize },
    Finished { removed: Vec<PathBuf>, failed: Vec<(PathBuf, String)> },
}

/// Remove the given files. Blocks; call from a background thread.
pub fn remove_files(paths: Vec<PathBuf>, source: PathBuf, method: RemoveMethod, tx: Sender<RemoveEvent>) {
    let mut removed = Vec::new();
    let mut failed = Vec::new();
    match method {
        RemoveMethod::RecycleBin => {
            for (n, chunk) in paths.chunks(25).enumerate() {
                let err = trash::delete_all(chunk).err();
                for p in chunk {
                    if p.exists() {
                        let why = match &err {
                            Some(e) => format!("couldn't move to the Recycle Bin ({e}). This drive may not have one; try \"Move to folder\"."),
                            None => "Windows skipped it. This drive may not have a Recycle Bin; try \"Move to folder\".".into(),
                        };
                        failed.push((p.clone(), why));
                    } else {
                        removed.push(p.clone());
                    }
                }
                let _ = tx.send(RemoveEvent::Progress { done: ((n + 1) * 25).min(paths.len()) });
            }
        }
        RemoveMethod::MoveToFolder => {
            let root = source.join(DUPES_DIR);
            for (n, p) in paths.iter().enumerate() {
                match move_into(p, &source, &root) {
                    Ok(()) => removed.push(p.clone()),
                    Err(e) => failed.push((p.clone(), e)),
                }
                let _ = tx.send(RemoveEvent::Progress { done: n + 1 });
            }
        }
    }
    let _ = tx.send(RemoveEvent::Finished { removed, failed });
}

fn move_into(p: &Path, source: &Path, root: &Path) -> Result<(), String> {
    let rel = p.strip_prefix(source).map_err(|_| "file is outside the scanned folder".to_string())?;
    let base = root.join(rel);
    if let Some(dir) = base.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("can't create folder: {e}"))?;
    }
    let mut dest = base.clone();
    let mut n = 2;
    while dest.exists() {
        let stem = base.file_stem().unwrap_or_default().to_string_lossy();
        let ext = base.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        dest = base.with_file_name(format!("{stem}-{n}{ext}"));
        n += 1;
    }
    fs::rename(p, &dest).map_err(|e| format!("can't move file: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(fp: [u64; 4], w: u32, h: u32, content: u64) -> Item {
        Item { path: PathBuf::new(), size: 1, modified: None, content, width: w, height: h, fingerprint: Some(fp), detail: vec![0; 16] }
    }

    #[test]
    fn clusters_by_distance_shape_and_content() {
        let items = vec![
            item([0, 0, 0, 0], 100, 100, 1),
            item([0b111, 0, 0, 0], 50, 50, 2),   // 3 bits off, same shape → match
            item([0, 0, 0, 0], 200, 100, 3),     // same fingerprint, other shape → no
            item([u64::MAX, 0, 0, 0], 100, 100, 4), // far → no
            item([u64::MAX, 1, 0, 0], 10, 30, 4),   // identical bytes to #3 → match
        ];
        let mut g = cluster(&items, Some((8, 3)));
        g.iter_mut().for_each(|c| c.sort());
        g.sort();
        assert_eq!(g, vec![vec![0, 1], vec![3, 4]]);
        let mut g = cluster(&items, None);
        g.iter_mut().for_each(|c| c.sort());
        assert_eq!(g, vec![vec![3, 4]]);
    }
}
