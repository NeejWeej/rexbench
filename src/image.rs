//! Kitty graphics protocol inline image display (zero external image crate bloat).
//! PNGs are transmitted natively; JPG/WebP/GIF/SVG/PDF convert via `sips` (macOS) or `magick` (Linux) if present.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::term::base64_encode;

pub fn is_image_path(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "tif" | "tiff" | "heic" | "svg"
    )
}

#[derive(Debug, Clone)]
pub struct PreparedImage {
    pub png_path: PathBuf,
    pub temp_file: bool,
    pub width: u32,
    pub height: u32,
}

impl Drop for PreparedImage {
    fn drop(&mut self) {
        if self.temp_file {
            let _ = fs::remove_file(&self.png_path);
        }
    }
}

/// Read PNG dimensions straight from the 24-byte IHDR header (reads only 24 bytes).
pub fn png_dimensions(path: &Path) -> Option<(u32, u32)> {
    use std::io::Read;
    let mut f = fs::File::open(path).ok()?;
    let mut data = [0u8; 24];
    f.read_exact(&mut data).ok()?;
    png_dimensions_from_bytes(&data)
}

/// Parse PNG dimensions from the first 24 header bytes.
pub fn png_dimensions_from_bytes(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 24 || &data[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
    let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
    Some((w, h))
}

pub fn prepare_image(path: &Path) -> Option<PreparedImage> {
    let file_bytes = fs::metadata(path).ok()?.len();
    if let Some((w, h)) = png_dimensions(path) {
        return Some(PreparedImage {
            png_path: path.to_path_buf(),
            temp_file: false,
            width: w,
            height: h,
        });
    }

    // Try converting to a temp PNG using macOS `sips` or ImageMagick `magick` / `convert`
    let tmp = std::env::temp_dir().join(format!(
        "rexbench-img-{}-{}.png",
        std::process::id(),
        file_bytes
    ));
    let converted = try_convert("sips", &["-s", "format", "png", path.to_str()?, "-o", tmp.to_str()?])
        || try_convert("magick", &[path.to_str()?, tmp.to_str()?])
        || try_convert("convert", &[path.to_str()?, tmp.to_str()?]);

    if converted {
        if let Some((w, h)) = png_dimensions(&tmp) {
            return Some(PreparedImage {
                png_path: tmp,
                temp_file: true,
                width: w,
                height: h,
            });
        }
        let _ = fs::remove_file(&tmp);
    }
    None
}

fn try_convert(bin: &str, args: &[&str]) -> bool {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Build Kitty graphics protocol escape sequence to transmit and place `img` centered in a region.
pub fn render_kitty_image(
    img: &PreparedImage,
    img_id: u32,
    area_col: usize,
    area_row: usize,
    area_cols: usize,
    area_rows: usize,
    cell_px: (f32, f32),
) -> Option<String> {
    let raw = fs::read(&img.png_path).ok()?;
    let b64 = base64_encode(&raw);
    let mut out = String::with_capacity(b64.len() + 256);

    // Clear previous placements
    out.push_str("\x1b_Ga=d,d=a,q=2\x1b\\");

    // Transmit PNG data in 4096-byte chunks
    let bytes = b64.as_bytes();
    let total_chunks = bytes.len().div_ceil(4096).max(1);
    for (idx, chunk) in bytes.chunks(4096).enumerate() {
        let more = if idx + 1 < total_chunks { 1 } else { 0 };
        let chunk_str = std::str::from_utf8(chunk).ok()?;
        if idx == 0 {
            out.push_str(&format!(
                "\x1b_Ga=t,f=100,t=d,i={img_id},q=2,m={more};{chunk_str}\x1b\\"
            ));
        } else {
            out.push_str(&format!("\x1b_Gm={more};{chunk_str}\x1b\\"));
        }
    }

    let (cw, ch) = cell_px;
    let max_w = (area_cols.saturating_sub(2) as f32 * cw).max(cw);
    let max_h = (area_rows.saturating_sub(2) as f32 * ch).max(ch);
    let scale = (max_w / img.width.max(1) as f32)
        .min(max_h / img.height.max(1) as f32)
        .min(1.0);
    let cols = ((img.width as f32 * scale / cw).round() as usize).clamp(1, area_cols.max(1));
    let rows = ((img.height as f32 * scale / ch).round() as usize).clamp(1, area_rows.max(1));
    let x = area_col + area_cols.saturating_sub(cols) / 2 + 1;
    let y = area_row + area_rows.saturating_sub(rows) / 2 + 1;

    out.push_str(&format!(
        "\x1b[{y};{x}H\x1b_Ga=p,i={img_id},p=1,c={cols},r={rows},C=1,q=2\x1b\\"
    ));
    Some(out)
}
