use anyhow::{Context, Result};
use chrono::Local;
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{FOLDERID_Pictures, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

/// Returns `%USERPROFILE%\Pictures\IRCamera` (creating it if needed), falling back to exe dir.
pub fn get_output_dir() -> PathBuf {
    let base = unsafe {
        SHGetKnownFolderPath(&FOLDERID_Pictures, KF_FLAG_DEFAULT, None)
            .ok()
            .and_then(|pwstr| {
                let s = pwstr.to_string().ok();
                CoTaskMemFree(Some(pwstr.0 as *const _));
                s.map(PathBuf::from)
            })
    }
    .or_else(|| std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("Pictures")))
    .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let dir = base.join("IRCamera");
    let _ = fs::create_dir_all(&dir);
    dir
}

pub fn make_photo_path(dir: &Path, suffix: &str) -> PathBuf {
    let ts = Local::now().format("%Y%m%d_%H%M%S_%3f");
    dir.join(format!("IR_{ts}{suffix}.png"))
}

pub fn make_video_path(dir: &Path) -> PathBuf {
    let ts = Local::now().format("%Y%m%d_%H%M%S");
    dir.join(format!("IR_{ts}.mp4"))
}

/// Saves a BGRA8 buffer (e.g., read back from the D3D11 processed render target) as an RGB/RGBA PNG.
pub fn save_bgra8_png(path: &Path, width: u32, height: u32, bgra: &[u8]) -> Result<()> {
    let expected = (width as usize) * (height as usize) * 4;
    anyhow::ensure!(
        bgra.len() >= expected,
        "BGRA buffer too small: {} < {}",
        bgra.len(),
        expected
    );

    let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
    for px in bgra[..expected].chunks_exact(4) {
        rgb.push(px[2]); // R
        rgb.push(px[1]); // G
        rgb.push(px[0]); // B
    }

    let file = File::create(path).with_context(|| format!("Failed to create {}", path.display()))?;
    let w = BufWriter::new(file);
    let mut encoder = png::Encoder::new(w, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&rgb)?;
    Ok(())
}

/// Saves a raw 16-bit little-endian grayscale buffer (L16 / D16) as a 16-bit grayscale PNG.
pub fn save_raw16_png(path: &Path, width: u32, height: u32, raw_le: &[u8]) -> Result<()> {
    let expected = (width as usize) * (height as usize) * 2;
    anyhow::ensure!(
        raw_le.len() >= expected,
        "Raw16 buffer too small: {} < {}",
        raw_le.len(),
        expected
    );

    // PNG 16-bit samples are big-endian
    let mut be = Vec::with_capacity(expected);
    for px in raw_le[..expected].chunks_exact(2) {
        be.push(px[1]);
        be.push(px[0]);
    }

    let file = File::create(path).with_context(|| format!("Failed to create {}", path.display()))?;
    let w = BufWriter::new(file);
    let mut encoder = png::Encoder::new(w, width, height);
    encoder.set_color(png::ColorType::Grayscale);
    encoder.set_depth(png::BitDepth::Sixteen);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&be)?;
    Ok(())
}

pub fn open_folder_in_explorer(dir: &Path) {
    let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
}
