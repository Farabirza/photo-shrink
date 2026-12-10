//! Writes synthetic test photos (with EXIF orientation on one) into a folder.
use image::{ImageEncoder, RgbImage, RgbaImage};
fn main() {
    let dir = std::path::PathBuf::from(std::env::args().nth(1).unwrap());
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    let photo = |w: u32, h: u32| RgbImage::from_fn(w, h, |x, y| {
        let n = ((x.wrapping_mul(7919) ^ y.wrapping_mul(104729)) % 23) as u8;
        image::Rgb([((x * 255 / w) as u8).saturating_add(n), ((y * 255 / h) as u8).saturating_add(n), (((x + y) % 256) as u8) / 2 + n])
    });
    // High-quality JPEG (like a camera's), 4000x3000
    let img = photo(4000, 3000);
    let mut buf = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 98).write_image(img.as_raw(), 4000, 3000, image::ExtendedColorType::Rgb8).unwrap();
    std::fs::write(dir.join("camera.jpg"), &buf).unwrap();
    // Same, with EXIF orientation=6 (rotate 90 CW) via img-parts
    let exif = vec![b'I', b'I', 42, 0, 8, 0, 0, 0, 1, 0, 0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0];
    let mut j = img_parts::jpeg::Jpeg::from_bytes(buf.clone().into()).unwrap();
    use img_parts::ImageEXIF;
    j.set_exif(Some(exif.into()));
    let mut out = Vec::new(); j.encoder().write_to(&mut out).unwrap();
    std::fs::write(dir.join("sub").join("rotated.JPG"), out).unwrap();
    // Already-small JPEG (should be kept)
    let small = photo(400, 300); let mut b2 = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut b2, 40).write_image(small.as_raw(), 400, 300, image::ExtendedColorType::Rgb8).unwrap();
    std::fs::write(dir.join("tiny.jpg"), b2).unwrap();
    // PNG with alpha, and a PNG with the same stem as a jpg (name clash)
    RgbaImage::from_fn(1200, 800, |x, y| image::Rgba([x as u8, y as u8, 128, if x < 600 { 255 } else { 90 }])).save(dir.join("logo.png")).unwrap();
    photo(1600, 1200).save(dir.join("camera.png")).unwrap();
    photo(800, 600).save(dir.join("sub").join("scan.bmp")).unwrap();
    std::fs::write(dir.join("broken.jpg"), b"not really a jpeg").unwrap();
    std::fs::write(dir.join("notes.txt"), b"ignore me").unwrap();
}
