//! Headless duplicate scan:
//! `cargo run --release --example dupes -- <folder> [exact|strict|normal|loose] [recycle|move]`
//! With a removal method, every copy except the suggested keeper is removed.

use std::collections::HashSet;
use std::sync::{mpsc, Arc};

use photo_shrink_core::dupes::{find_duplicates, remove_files, DupeEvent, DupeSettings, RemoveEvent, RemoveMethod, Strictness};
use photo_shrink_core::{Control, InputFormat};

fn main() {
    let mut args = std::env::args().skip(1);
    let source = args.next().expect("folder").into();
    let strictness = match args.next().as_deref() {
        Some("exact") => Strictness::Exact,
        Some("normal") => Strictness::Normal,
        Some("loose") => Strictness::Loose,
        _ => Strictness::Strict,
    };
    let method = match args.next().as_deref() {
        Some("recycle") => Some(RemoveMethod::RecycleBin),
        Some("move") => Some(RemoveMethod::MoveToFolder),
        _ => None,
    };
    let root: std::path::PathBuf = source;
    let settings = DupeSettings {
        source: root.clone(),
        recursive: true,
        inputs: InputFormat::ALL.into_iter().collect::<HashSet<_>>(),
        strictness,
        threads: 4,
    };
    let (tx, rx) = mpsc::channel();
    let t = std::time::Instant::now();
    std::thread::spawn(move || find_duplicates(settings, Arc::new(Control::default()), tx));
    for ev in rx {
        match ev {
            DupeEvent::Scanned { files, .. } => println!("{files} files to check"),
            DupeEvent::Finished { groups, failed, .. } => {
                for (i, g) in groups.iter().enumerate() {
                    println!("group {} ({}):", i + 1, if g.identical { "identical" } else { "look the same" });
                    for (j, f) in g.files.iter().enumerate() {
                        println!("  {} {}  {}x{}  {} B  thumb={}", if j == 0 { "KEEP  " } else { "remove" }, f.path.display(), f.width, f.height, f.size, f.thumb.is_some());
                    }
                }
                for (p, e) in failed {
                    println!("failed: {} — {e}", p.display());
                }
                println!("{:.2}s", t.elapsed().as_secs_f64());
                if let Some(method) = method {
                    let paths: Vec<_> = groups.iter().flat_map(|g| g.files.iter().skip(1).map(|f| f.path.clone())).collect();
                    let (rtx, rrx) = mpsc::channel();
                    remove_files(paths, root.clone(), method, rtx);
                    for ev in rrx {
                        if let RemoveEvent::Finished { removed, failed } = ev {
                            println!("removed {}", removed.len());
                            for (p, e) in failed {
                                println!("not removed: {} — {e}", p.display());
                            }
                        }
                    }
                }
            }
            DupeEvent::Fatal(e) => println!("fatal: {e}"),
            _ => {}
        }
    }
}
