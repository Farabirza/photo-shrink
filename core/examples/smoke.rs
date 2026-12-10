//! Smoke test: `cargo run -p photo_shrink_core --example smoke -- <folder> <replace|new> <jpg|webp|avif|png> [maxw] [dry]`
use std::sync::{mpsc, Arc};
use photo_shrink_core::*;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let src = std::path::PathBuf::from(&a[1]);
    let mode = if a[2] == "replace" { OutputMode::Replace } else { OutputMode::NewFolder(src.with_file_name(format!("{}-out", src.file_name().unwrap().to_string_lossy()))) };
    let output = match a[3].as_str() { "webp" => OutputFormat::WebP, "avif" => OutputFormat::Avif, "png" => OutputFormat::Png, _ => OutputFormat::Jpeg };
    let max = a.get(4).and_then(|s| s.parse().ok());
    let dry = a.get(5).is_some_and(|s| s == "dry");
    let s = Settings { source: src, recursive: true, inputs: InputFormat::ALL.into_iter().collect(), output, quality: 82,
        max_width: max, max_height: max, mode, keep_metadata: true, threads: 4 };
    let (tx, rx) = mpsc::channel();
    let c = Arc::new(Control::default());
    let t = std::time::Instant::now();
    std::thread::spawn(move || if dry { dry_run(s, c, tx) } else { run(s, c, tx) });
    for ev in rx {
        match ev {
            Event::Finished { result, .. } => println!("{:?} {} -> {} {:?}", result.path.file_name().unwrap(), result.old_size, result.new_size, result.outcome),
            Event::Stage { .. } | Event::Started { .. } => {}
            e => println!("{e:?}"),
        }
    }
    println!("took {:?}", t.elapsed());
}
