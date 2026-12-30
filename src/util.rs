use crate::audio_video::pipewire::DmaBufFrame;
use crate::paths::{PATH_HOME, PATH_PARTY};

use bytes::Bytes;
use eframe::egui::Color32;
use rfd::FileDialog;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

pub fn open_dir(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("{} does not exist", path.display()));
    }
    let mut child = Command::new("xdg-open")
        .arg(path)
        .spawn()
        .map_err(|e| format!("couldn't run xdg-open: {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

pub fn dir_dialog() -> Result<PathBuf, Box<dyn Error>> {
    let dir = FileDialog::new()
        .set_title("Select Folder")
        .set_directory(&*PATH_HOME)
        .pick_folder()
        .ok_or_else(|| "No folder selected")?;
    Ok(dir)
}

pub fn file_dialog_relative(base_dir: &PathBuf) -> Result<PathBuf, Box<dyn Error>> {
    let file = FileDialog::new()
        .set_title("Select File")
        .set_directory(base_dir)
        .pick_file()
        .ok_or_else(|| "No file selected")?;

    if file.starts_with(base_dir) {
        let relative_path = file.strip_prefix(base_dir)?;
        Ok(relative_path.to_path_buf())
    } else {
        Err("Selected file is not within the base directory".into())
    }
}

pub fn copy_dir_recursive(src: &PathBuf, dest: &PathBuf) -> anyhow::Result<()> {
    println!(
        "[partydeck] util::copy_dir_recursive - src: {}, dest: {}",
        src.display(),
        dest.display()
    );

    let walk_path = walk_dir(src)?;

    for entry in walk_path {
        let rel_path = entry.strip_prefix(src)?;
        let new_path = dest.join(rel_path);

        if entry.is_symlink() {
            let symlink_src = std::fs::read_link(entry)?;
            std::os::unix::fs::symlink(symlink_src, new_path)?;
        } else if entry.is_dir() {
            std::fs::create_dir_all(&new_path)?;
        } else {
            if let Some(parent) = new_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if new_path.exists() {
                std::fs::remove_file(&new_path)?;
            }

            std::fs::copy(entry, new_path)?;
        }
    }

    Ok(())
}

pub fn walk_dir(path: &PathBuf) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();

    for entry in fs::read_dir(path)?.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.is_dir() && !path.is_symlink() {
            paths.push(path.clone());
            paths.extend(walk_dir(&path)?);
        } else {
            paths.push(path);
        }
    }

    Ok(paths)
}

pub fn zip_dir(src_dir: &PathBuf, dest: &PathBuf) -> Result<(), Box<dyn Error>> {
    let file = File::create(dest)?;
    let mut zip = ZipWriter::new(file);
    let options = SimpleFileOptions::default();

    for entry in walk_dir(src_dir)? {
        let name = entry.strip_prefix(src_dir)?;
        if entry.is_symlink() {
            let target = fs::read_link(&entry)?;
            zip.add_symlink_from_path(name, target, options)?;
        } else if entry.is_dir() {
            zip.add_directory_from_path(name, options)?;
        } else {
            zip.start_file_from_path(name, options)?;
            io::copy(&mut fs::File::open(&entry)?, &mut zip)?;
        }
    }

    zip.finish()?;
    Ok(())
}

pub fn get_installed_steamapps() -> Vec<steamlocate::App> {
    let mut games = Vec::new();

    if let Ok(steam_dir) = steamlocate::SteamDir::locate()
        && let Ok(libraries) = steam_dir.libraries()
    {
        for library in libraries {
            let library = match library {
                Ok(lib) => lib,
                Err(_) => continue,
            };

            for app in library.apps() {
                if let Ok(app) = app {
                    games.push(app);
                }
            }
        }
    }

    games.sort_by(|a, b| {
        a.install_dir
            .to_lowercase()
            .cmp(&b.install_dir.to_lowercase())
    });

    return games;
}

fn is_mount_point(dir: &PathBuf) -> Result<bool, Box<dyn std::error::Error>> {
    if let Ok(status) = Command::new("mountpoint").arg(dir).status()
        && status.success()
    {
        Ok(true)
    } else {
        Ok(false)
    }
}

pub fn fuse_overlayfs_unmount_gamedirs() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = PATH_PARTY.join("tmp");

    let Ok(entries) = std::fs::read_dir(&tmp) else {
        return Err("Failed to read directory".into());
    };

    for entry_result in entries {
        if let Ok(entry) = entry_result
            && entry.path().is_dir()
            && entry.file_name().to_string_lossy().starts_with("game-")
            && is_mount_point(&entry.path())?
        {
            let status = Command::new("umount")
                .arg("-l")
                .arg("-v")
                .arg(entry.path())
                .status()?;
            if !status.success() {
                return Err(format!("Unmounting {} failed", entry.path().to_string_lossy()).into());
            }
        }
    }

    Ok(())
}

pub fn trash_dir(dir: &Path) -> Result<PathBuf, String> {
    let tmp = PATH_PARTY.join("tmp");
    fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let trash = tmp.join(".trash");
    fs::rename(dir, &trash).map_err(|e| e.to_string())?;
    Ok(trash)
}

pub fn remove_trash(trash: &Path) -> Result<(), String> {
    match fs::remove_dir_all(trash) {
        Err(e) if trash.exists() => Err(e.to_string()),
        _ => Ok(()),
    }
}

pub fn clear_tmp() -> Result<(), Box<dyn Error>> {
    let tmp = PATH_PARTY.join("tmp");

    if !tmp.exists() {
        return Ok(());
    }

    fuse_overlayfs_unmount_gamedirs()?;

    std::fs::remove_dir_all(&tmp)?;

    Ok(())
}

#[cfg(feature = "update")]
pub fn check_for_partydeck_update() -> Option<String> {
    let response = reqwest::blocking::Client::new()
        .get("https://api.github.com/repos/partydeck/partydeck/releases/latest")
        .header("User-Agent", "partydeck")
        .send()
        .ok()?;
    let release = response.json::<serde_json::Value>().ok()?;
    let tag_name = release["tag_name"].as_str()?;
    let latest_version = tag_name.strip_prefix('v').unwrap_or(tag_name);
    (latest_version != env!("CARGO_PKG_VERSION")).then(|| tag_name.to_string())
}

pub trait SanitizePath {
    fn sanitize_path(&self) -> String;
}

impl SanitizePath for String {
    /// This should not be fully trusted, it mostly works, but could have problems in diffrent char sets.
    fn sanitize_path(&self) -> String {
        if self.is_empty() {
            return String::new();
        }

        let mut sanitized = self.clone();

        // Remove potentially dangerous characters
        // Allow single quotes in paths since they are quoted when launching
        // commands. Double quotes would break the quoting though, so we still
        // strip those along with other potentially dangerous characters.
        let chars_to_sanitize = [';', '&', '|', '$', '`', '(', ')', '<', '>', '"', '\\', '/'];

        if chars_to_sanitize.iter().any(|&c| sanitized.contains(c)) {
            sanitized = sanitized
                .replace(";", "")
                .replace("&", "")
                .replace("|", "")
                .replace("$", "")
                .replace("`", "")
                .replace("(", "")
                .replace(")", "")
                .replace("<", "")
                .replace(">", "")
                .replace("\"", "")
                .replace("\\", "/") // Convert Windows backslashes to forward slashes
                .replace("//", "/"); // Remove any doubled slashes
        }

        // Prevent path traversal attacks
        while sanitized.contains("../") || sanitized.contains("./") {
            sanitized = sanitized.replace("../", "").replace("./", "");
        }

        // Remove leading slash to allow joining with other paths
        if sanitized.starts_with('/') {
            sanitized = sanitized[1..].to_string();
        }

        sanitized
    }
}

pub trait OsFmt {
    fn os_fmt(&self, win: bool) -> String;
}

impl OsFmt for String {
    fn os_fmt(&self, win: bool) -> String {
        if !win {
            return self.clone();
        } else {
            let path_fmt = self.replace("/", "\\");
            format!("Z:{}", path_fmt)
        }
    }
}

impl OsFmt for PathBuf {
    fn os_fmt(&self, win: bool) -> String {
        if !win {
            return self.to_string_lossy().to_string();
        } else {
            let path_fmt = self.to_string_lossy().replace("/", "\\");
            format!("Z:{}", path_fmt)
        }
    }
}


/// Quote an `OsStr` as a single bash word, preserving non-UTF-8 bytes.
pub fn bash_quote_os(value: &OsStr) -> String {
    let Some(s) = value.to_str() else {
        let mut quoted = String::from("$'");
        for &byte in value.as_bytes() {
            match byte {
                b'\'' => quoted.push_str(r"\'"),
                b'\\' => quoted.push_str(r"\\"),
                b'\n' => quoted.push_str(r"\n"),
                b'\r' => quoted.push_str(r"\r"),
                b'\t' => quoted.push_str(r"\t"),
                0x20..=0x7e => quoted.push(byte as char),
                _ => quoted.push_str(&format!("\\x{byte:02x}")),
            }
        }
        quoted.push('\'');
        return quoted;
    };
    shell_words::quote(s).into_owned()
}

/// Serialize a `Command` into a bash-compatible command line.
pub fn command_to_bash(cmd: &Command, wrap_current_env: bool) -> String {
    let mut words: Vec<String> = Vec::new();

    if wrap_current_env {
        words.push("env".to_string());

        if let Ok(dir) = std::env::current_dir() {
            words.push("-C".to_string());
            words.push(bash_quote_os(dir.as_os_str()));
        }

        words.push("--".to_owned());

        for (key, v) in std::env::vars_os() {
            let mut assignment = OsString::new();
            assignment.push(key);
            assignment.push("=");
            assignment.push(v);
            words.push(bash_quote_os(&assignment));
        }

    }


    let cwd = cmd.get_current_dir();

    let mut env_options: Vec<String> = Vec::new();
    let mut assignments: Vec<String> = Vec::new();

    for (key, value) in cmd.get_envs() {
        let name = key.to_string_lossy();
        // `env` parses the first `=` as the name/value separator, so names
        // containing `=` (or NUL) cannot be represented by the utility.
        if name.is_empty() || name.contains('=') || name.contains('\0') {
            continue;
        }

        match value {
            Some(v) => {
                let mut assignment = OsString::new();
                assignment.push(key);
                assignment.push("=");
                assignment.push(v);
                assignments.push(bash_quote_os(&assignment));
            }
            None => {
                env_options.push("-u".to_string());
                env_options.push(bash_quote_os(key));
            }
        }
    }

    if cwd.is_some() || !env_options.is_empty() || !assignments.is_empty() {
        words.push("env".to_string());
        if let Some(dir) = cwd {
            words.push("-C".to_string());
            words.push(bash_quote_os(dir.as_os_str()));
        }
        words.extend(env_options);
        
        words.push("--".to_string());
        words.extend(assignments);
    }

    words.push(bash_quote_os(cmd.get_program()));
    words.extend(cmd.get_args().map(|arg| bash_quote_os(arg)));

    words.join(" ")
}


pub fn next_instance_color(used: &[Color32]) -> Color32 {
    // HSV to RGB, converted from the legendary stackoverflow/a/54024653;
    // saturation and value fixed at 0.8.
    let random_color = || {
        let (h, s, v) = (fastrand::f64() * 360.0, 0.8, 0.8);
        let f = |n: f64| {
            let k = (n + h / 60.0) % 6.0;
            ((v - v * s * k.min(4.0 - k).clamp(0.0, 1.0)) * 255.0) as u8
        };
        Color32::from_rgb(f(5.0), f(3.0), f(1.0))
    };

    let distance = |c1: Color32, c2: Color32| {
        (c1.r() as f32 - c2.r() as f32).powi(2) * 0.299
            + (c1.g() as f32 - c2.g() as f32).powi(2) * 0.587
            + (c1.b() as f32 - c2.b() as f32).powi(2) * 0.114
    };
    (0..10)
        .map(|_| random_color())
        .map(|test_color| {
            let nearest = used
                .iter()
                .map(|&color| distance(color, test_color))
                .fold(f32::INFINITY, f32::min);
            (nearest, test_color)
        })
        .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
        .unwrap()
        .1
}

use std::{
    num::NonZeroUsize,
    os::fd::{BorrowedFd, RawFd},
    slice,
};

use anyhow::{Context, Result, bail};

use image::{ColorType, RgbImage, codecs::jpeg::JpegEncoder, imageops::FilterType};

use nix::sys::mman::{MapFlags, ProtFlags, mmap, munmap};

pub fn dmabuf_bgrx_to_jpeg(frame: &DmaBufFrame) -> Result<Bytes> {
    let width = frame.width;
    let height = frame.height;

    if width == 0 || height == 0 {
        bail!("image dimensions must be non-zero");
    }

    let width_usize = width as usize;
    let height_usize = height as usize;

    let row_bytes = width_usize
        .checked_mul(4)
        .context("input row size overflow")?;

    let stride = usize::try_from(frame.stride).context("stride must be non-negative")?;

    if stride < row_bytes {
        bail!("stride is smaller than width * 4");
    }

    let input_len = stride
        .checked_mul(height_usize)
        .context("input image size overflow")?;

    let map_len = NonZeroUsize::new(input_len).context("cannot mmap an empty image")?;

    let borrowed_fd = unsafe { BorrowedFd::borrow_raw(frame.fd as RawFd) };

    let mapped = unsafe {
        mmap(
            None,
            map_len,
            ProtFlags::PROT_READ,
            MapFlags::MAP_SHARED,
            borrowed_fd,
            frame.offset as i64,
        )
    }
    .context("mmap dmabuf")?;

    // Copy and swizzle BGRX -> RGB while the dmabuf is mapped.
    let rgb_bytes = unsafe {
        let bgrx = mapped.as_ptr() as *const u8;

        let mut rgb = Vec::with_capacity(
            width_usize
                .checked_mul(height_usize)
                .and_then(|size| size.checked_mul(3))
                .context("RGB image size overflow")?,
        );

        for y in 0..height_usize {
            let row = slice::from_raw_parts(bgrx.add(y * stride), row_bytes);

            for pixel in row.chunks_exact(4) {
                rgb.push(pixel[2]); // R
                rgb.push(pixel[1]); // G
                rgb.push(pixel[0]); // B
            }
        }

        munmap(mapped, input_len).context("munmap dmabuf")?;

        rgb
    };

    let image =
        RgbImage::from_raw(width, height, rgb_bytes).context("invalid RGB image dimensions")?;

    // Do not upscale. If either dimension is larger than 512,
    // scale the image so its largest dimension becomes 512.
    let largest_dimension = width.max(height);

    let (output_width, output_height) = if largest_dimension > 512 {
        let scale = 512.0 / largest_dimension as f64;

        let output_width = ((width as f64 * scale).round() as u32).max(1);
        let output_height = ((height as f64 * scale).round() as u32).max(1);

        (output_width, output_height)
    } else {
        (width, height)
    };

    let resized = if output_width == width && output_height == height {
        image
    } else {
        image::imageops::resize(&image, output_width, output_height, FilterType::Triangle)
    };

    let mut jpeg = Vec::new();

    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, 40);

    encoder
        .encode(
            resized.as_raw(),
            resized.width(),
            resized.height(),
            ColorType::Rgb8.into(),
        )
        .context("encode JPEG")?;

    Ok(Bytes::from(jpeg))
}

pub fn string_clip_len<'a>(str: impl Into<&'a str>, len: usize) -> String {
    let str = str.into();
    let len = len.into();
    if str.len() > len {
        let out = format!("{}...", &str[..len.saturating_sub(3)]); //22
        out.clone()
    } else {
        str.to_string()
    }
}




// Helper you can use like this, because I kept running into timing issues because I am bad at debugging.
// crate::util::debug_periodic("EGUI_CB", 5.0, |count| {println!("CB: {:.1}", (count as f32)/5.0)});

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

#[allow(unused)]
static COUNTS: OnceLock<Mutex<HashMap<String, (Instant, usize)>>> = OnceLock::new();

#[allow(unused)]
pub fn debug_periodic<F>(key: &str, seconds: f64, callback: F)
where
    F: FnOnce(usize),
{
    let now = Instant::now();
    let counts = COUNTS.get_or_init(|| Mutex::new(HashMap::new()));

    let count_to_report = {
        let mut counts = counts.lock().unwrap();
        let state = counts.entry(key.to_owned()).or_insert_with(|| (now, 0));

        state.1 += 1;

        if state.0.elapsed() >= Duration::from_secs_f64(seconds) {
            state.0 = now;
            Some(std::mem::replace(&mut state.1, 0))
        } else {
            None
        }
    };

    if let Some(count) = count_to_report {
        callback(count);
    }
}
