//! Single-image pipeline: decode → orient → resize → encode → (re)attach metadata → verify.

use std::io::Cursor;

use fast_image_resize::{FilterType, ResizeAlg, ResizeOptions, Resizer};
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageReader};
use img_parts::{Bytes, ImageEXIF, ImageICC};

use crate::{OutputFormat, Stage};

pub struct Encoded {
    pub bytes: Vec<u8>,
}

pub struct Options {
    pub format: OutputFormat,
    pub quality: u8,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub keep_metadata: bool,
}

/// Convert one image held in memory. `stage` is called as the pipeline advances.
pub fn convert(input: &[u8], opts: &Options, stage: &mut dyn FnMut(Stage)) -> Result<Encoded, String> {
    stage(Stage::Decoding);
    let mut reader = ImageReader::new(Cursor::new(input))
        .with_guessed_format()
        .map_err(|e| format!("can't read file: {e}"))?;
    reader.no_limits();
    let mut decoder = reader.into_decoder().map_err(|e| format!("unsupported or corrupt image: {e}"))?;
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut exif = decoder.exif_metadata().ok().flatten();
    let icc = decoder.icc_profile().ok().flatten();
    let mut img = DynamicImage::from_decoder(decoder).map_err(|e| format!("corrupt image: {e}"))?;

    // Always bake the orientation into the pixels, so the photo looks right
    // even when metadata is wiped or the viewer ignores EXIF.
    img.apply_orientation(orientation);
    if let Some(e) = exif.as_mut() {
        strip_exif_prefix(e);
        reset_exif_orientation(e);
    }

    // Normalize to 8-bit RGB(A): every output encoder here works on that.
    let has_alpha = img.color().has_alpha() && opts.format != OutputFormat::Jpeg;
    img = if has_alpha {
        DynamicImage::ImageRgba8(img.into_rgba8())
    } else if img.color().has_alpha() {
        DynamicImage::ImageRgb8(flatten_on_white(&img))
    } else {
        DynamicImage::ImageRgb8(img.into_rgb8())
    };

    if let Some((w, h)) = fit_within(img.width(), img.height(), opts.max_width, opts.max_height) {
        stage(Stage::Resizing);
        let mut dst = DynamicImage::new(w, h, img.color());
        Resizer::new()
            .resize(&img, &mut dst, &ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3)))
            .map_err(|e| format!("resize failed: {e}"))?;
        img = dst;
    }

    stage(Stage::Encoding);
    let (w, h) = (img.width(), img.height());
    let mut bytes = match opts.format {
        OutputFormat::Jpeg => encode_jpeg(img.as_bytes(), w, h, opts.quality)?,
        OutputFormat::WebP => encode_webp(img.as_bytes(), w, h, has_alpha, opts.quality)?,
        OutputFormat::Avif => encode_avif(&img, opts.quality)?,
        OutputFormat::Png => encode_png(&img)?,
    };

    if opts.keep_metadata {
        bytes = attach_metadata(bytes, opts.format, exif, icc)?;
    } else if icc.is_some() {
        // Colour profiles aren't personal data; keep them so colours don't shift.
        bytes = attach_metadata(bytes, opts.format, None, icc)?;
    }

    stage(Stage::Verifying);
    verify(&bytes, opts.format, w, h)?;
    Ok(Encoded { bytes })
}

/// New size that fits inside the limits, keeping the aspect ratio. `None` = no resize needed.
pub fn fit_within(w: u32, h: u32, max_w: Option<u32>, max_h: Option<u32>) -> Option<(u32, u32)> {
    let sx = max_w.filter(|&m| m > 0).map_or(1.0, |m| m as f64 / w as f64);
    let sy = max_h.filter(|&m| m > 0).map_or(1.0, |m| m as f64 / h as f64);
    let s = sx.min(sy);
    if s >= 1.0 {
        return None; // never upscale
    }
    let nw = ((w as f64 * s).round() as u32).max(1);
    let nh = ((h as f64 * s).round() as u32).max(1);
    Some((nw, nh))
}

fn flatten_on_white(img: &DynamicImage) -> image::RgbImage {
    let rgba = img.to_rgba8();
    let mut out = image::RgbImage::new(rgba.width(), rgba.height());
    for (o, p) in out.pixels_mut().zip(rgba.pixels()) {
        let a = p[3] as u32;
        for c in 0..3 {
            o[c] = ((p[c] as u32 * a + 255 * (255 - a)) / 255) as u8;
        }
    }
    out
}

fn encode_jpeg(rgb: &[u8], w: u32, h: u32, quality: u8) -> Result<Vec<u8>, String> {
    // mozjpeg reports C-level errors by panicking; turn that into an Err.
    std::panic::catch_unwind(|| -> std::io::Result<Vec<u8>> {
        let mut c = mozjpeg::Compress::new(mozjpeg::ColorSpace::JCS_RGB);
        c.set_size(w as usize, h as usize);
        c.set_quality(quality as f32);
        c.set_optimize_scans(true);
        let mut c = c.start_compress(Vec::new())?;
        c.write_scanlines(rgb)?;
        c.finish()
    })
    .map_err(|_| "JPEG encoder crashed".to_string())?
    .map_err(|e| format!("JPEG encoding failed: {e}"))
}

fn encode_webp(px: &[u8], w: u32, h: u32, alpha: bool, quality: u8) -> Result<Vec<u8>, String> {
    if w > 16383 || h > 16383 {
        return Err("too large for WebP (max 16383 px); set a max size".into());
    }
    let enc = if alpha { webp::Encoder::from_rgba(px, w, h) } else { webp::Encoder::from_rgb(px, w, h) };
    Ok(enc.encode(quality as f32).to_vec())
}

fn encode_avif(img: &DynamicImage, quality: u8) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    image::codecs::avif::AvifEncoder::new_with_speed_quality(&mut out, 9, quality)
        .write_image(img.as_bytes(), img.width(), img.height(), img.color().into())
        .map_err(|e| format!("AVIF encoding failed: {e}"))?;
    Ok(out)
}

fn encode_png(img: &DynamicImage) -> Result<Vec<u8>, String> {
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Best, FilterType::Adaptive)
        .write_image(img.as_bytes(), img.width(), img.height(), img.color().into())
        .map_err(|e| format!("PNG encoding failed: {e}"))?;
    Ok(out)
}

fn attach_metadata(
    bytes: Vec<u8>,
    format: OutputFormat,
    exif: Option<Vec<u8>>,
    icc: Option<Vec<u8>>,
) -> Result<Vec<u8>, String> {
    if exif.is_none() && icc.is_none() {
        return Ok(bytes);
    }
    let err = |e: img_parts::Error| format!("couldn't write metadata: {e}");
    let mut out = Vec::with_capacity(bytes.len() + 64 * 1024);
    let input = Bytes::from(bytes);
    macro_rules! set_and_write {
        ($img:expr) => {{
            let mut img = $img;
            // JPEG APP1 segments are capped at 64 KB; drop oversized EXIF rather than fail.
            if exif.as_ref().map_or(true, |e| format != OutputFormat::Jpeg || e.len() < 65000) {
                img.set_exif(exif.map(Bytes::from));
            }
            img.set_icc_profile(icc.map(Bytes::from));
            img.encoder().write_to(&mut out).map_err(|e| format!("couldn't write metadata: {e}"))?;
        }};
    }
    match format {
        OutputFormat::Jpeg => set_and_write!(img_parts::jpeg::Jpeg::from_bytes(input).map_err(err)?),
        OutputFormat::WebP => set_and_write!(img_parts::webp::WebP::from_bytes(input).map_err(err)?),
        OutputFormat::Png => set_and_write!(img_parts::png::Png::from_bytes(input).map_err(err)?),
        OutputFormat::Avif => return Ok(input.to_vec()), // not supported for AVIF
    }
    Ok(out)
}

fn verify(bytes: &[u8], format: OutputFormat, w: u32, h: u32) -> Result<(), String> {
    let fmt = match format {
        OutputFormat::Jpeg => image::ImageFormat::Jpeg,
        OutputFormat::WebP => image::ImageFormat::WebP,
        OutputFormat::Png => image::ImageFormat::Png,
        OutputFormat::Avif => {
            // No pure-Rust AVIF decoder available; check the container header instead.
            return if bytes.len() > 12 && &bytes[4..8] == b"ftyp" {
                Ok(())
            } else {
                Err("verification failed: AVIF output is malformed".into())
            };
        }
    };
    let img = image::load_from_memory_with_format(bytes, fmt).map_err(|e| format!("verification failed: {e}"))?;
    if img.width() != w || img.height() != h {
        return Err("verification failed: output dimensions are wrong".into());
    }
    Ok(())
}

fn strip_exif_prefix(exif: &mut Vec<u8>) {
    if exif.starts_with(b"Exif\0\0") {
        exif.drain(..6);
    }
}

/// Set the EXIF Orientation tag (0x0112) in IFD0 to 1 ("normal"), since the
/// rotation has already been applied to the pixels.
fn reset_exif_orientation(t: &mut [u8]) {
    if t.len() < 8 {
        return;
    }
    let le = match &t[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return,
    };
    let rd16 = |b: &[u8], i: usize| if le { u16::from_le_bytes([b[i], b[i + 1]]) } else { u16::from_be_bytes([b[i], b[i + 1]]) };
    let rd32 = |b: &[u8], i: usize| {
        let a = [b[i], b[i + 1], b[i + 2], b[i + 3]];
        if le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) }
    };
    let ifd = rd32(t, 4) as usize;
    if ifd + 2 > t.len() {
        return;
    }
    let n = rd16(t, ifd) as usize;
    for k in 0..n {
        let e = ifd + 2 + k * 12;
        if e + 12 > t.len() {
            return;
        }
        if rd16(t, e) == 0x0112 {
            let one = if le { 1u16.to_le_bytes() } else { 1u16.to_be_bytes() };
            t[e + 8..e + 10].copy_from_slice(&one);
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_by_width_and_height() {
        assert_eq!(fit_within(6000, 4000, Some(3840), Some(3840)), Some((3840, 2560)));
        assert_eq!(fit_within(4000, 6000, Some(3840), Some(3840)), Some((2560, 3840)));
        assert_eq!(fit_within(6000, 4000, Some(1000), None), Some((1000, 667)));
        assert_eq!(fit_within(6000, 4000, None, Some(1000)), Some((1500, 1000)));
        assert_eq!(fit_within(800, 600, Some(3840), Some(3840)), None);
        assert_eq!(fit_within(800, 600, None, None), None);
    }

    #[test]
    fn resets_orientation_tag() {
        // Little-endian TIFF header, IFD0 at 8 with one entry: Orientation = 6.
        let mut t = vec![b'I', b'I', 42, 0, 8, 0, 0, 0, 1, 0, 0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0];
        reset_exif_orientation(&mut t);
        assert_eq!(&t[18..20], &[1, 0]);
    }
}
