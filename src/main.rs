// Release builds on Windows start without a console window; debug builds keep it for output.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::Duration;
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageReader};
use image::codecs::{jpeg::JpegEncoder, png::PngEncoder, tiff::{TiffDecoder, TiffEncoder}};
use notify::Watcher;
use serde::{Serialize, Deserialize};

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
enum OutputFormat {
    TiffUncompressed,
    Jpeg,
    Png,
}

/// Saved as JSON in the user config dir; fields missing from an older file take their defaults.
#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
struct AppConfig {
    source_dir: String,
    dest_dir: String,
    format: OutputFormat,
    filename_pattern: String,
    split: scan_split::SplitParams,
    jpeg_quality: u8,
    /// Photos whose confidence (fill ratio) is below this are flagged for manual review.
    review_threshold: f32,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            source_dir: String::new(),
            dest_dir: String::new(),
            format: OutputFormat::TiffUncompressed,
            filename_pattern: "{name}-part-{index}-{timestamp}".to_string(),
            split: scan_split::SplitParams::default(),
            jpeg_quality: 95,
            review_threshold: 0.9,
        }
    }
}

#[derive(PartialEq)]
enum Tab {
    Folders,
    Parameters,
}

fn config_path() -> PathBuf {
    if let Some(mut dir) = dirs::config_dir() {
        dir.push("scan-split");
        let _ = std::fs::create_dir_all(&dir);
        dir.push("config.json");
        dir
    } else {
        PathBuf::from("scan_split_config.json")
    }
}

/// Returns the settings, plus a warning when the file exists but cannot be used.
fn load_config(path: &Path) -> (AppConfig, Option<String>) {
    let error = match std::fs::read_to_string(path) {
        Ok(data) => match serde_json::from_str(&data) {
            Ok(config) => return (config, None),
            Err(e) => e.to_string(),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (AppConfig::default(), None),
        Err(e) => e.to_string(),
    };
    // The next save overwrites the file, so keep the user's version first.
    let backup = path.with_extension("json.bak");
    let kept = match std::fs::copy(path, &backup) {
        Ok(_) => format!("your file was copied to {}", backup.display()),
        Err(e) => format!("it could NOT be backed up: {e}"),
    };
    (AppConfig::default(), Some(format!("Settings file is invalid ({error}). Defaults loaded; {kept}")))
}

fn save_config(config: &AppConfig) -> std::io::Result<()> {
    let data = serde_json::to_string_pretty(config).map_err(std::io::Error::other)?;
    std::fs::write(config_path(), data)
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([600.0, 500.0])
            .with_min_inner_size([500.0, 400.0])
            .with_title("Scan Splitter"),
        ..Default::default()
    };

    eframe::run_native(
        "Scan Splitter",
        options,
        Box::new(|cc| {
            // Force dark so an OS light theme cannot swap the palette out.
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            cc.egui_ctx.set_visuals_of(egui::Theme::Dark, monokai_visuals());
            cc.egui_ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(egui::SystemTheme::Dark)); // title bar
            Ok(Box::new(ScanApp::new()))
        }),
    )
}

/// Monokai palette.
mod monokai {
    use egui::Color32;
    pub const BG: Color32 = Color32::from_rgb(0x27, 0x28, 0x22);
    pub const BG_DARK: Color32 = Color32::from_rgb(0x1e, 0x1f, 0x1c);
    pub const LINE: Color32 = Color32::from_rgb(0x3e, 0x3d, 0x32);
    pub const SELECTION: Color32 = Color32::from_rgb(0x49, 0x48, 0x3e);
    pub const COMMENT: Color32 = Color32::from_rgb(0x75, 0x71, 0x5e);
    /// Lighter than COMMENT, which is only ~3:1 on BG; text needs 4.5:1.
    pub const MUTED: Color32 = Color32::from_rgb(0xa5, 0x9f, 0x85);
    pub const FG: Color32 = Color32::from_rgb(0xf8, 0xf8, 0xf2);
    pub const YELLOW: Color32 = Color32::from_rgb(0xe6, 0xdb, 0x74);
    pub const ORANGE: Color32 = Color32::from_rgb(0xfd, 0x97, 0x1f);
    pub const PINK: Color32 = Color32::from_rgb(0xf9, 0x26, 0x72);
    pub const BLUE: Color32 = Color32::from_rgb(0x66, 0xd9, 0xef);
    pub const GREEN: Color32 = Color32::from_rgb(0xa6, 0xe2, 0x2e);
}

fn monokai_visuals() -> egui::Visuals {
    use monokai::*;
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = BG;
    v.extreme_bg_color = BG_DARK; // text fields, scroll areas
    v.faint_bg_color = LINE;
    v.code_bg_color = BG_DARK;
    v.hyperlink_color = BLUE;
    v.warn_fg_color = ORANGE;
    v.error_fg_color = PINK;
    v.selection.bg_fill = SELECTION;
    v.selection.stroke = egui::Stroke::new(1.0_f32, YELLOW);
    v.window_stroke = egui::Stroke::new(1.0_f32, LINE);

    let w = &mut v.widgets;
    w.noninteractive.bg_fill = BG;
    w.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, LINE); // separators
    w.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, FG); // labels
    for (state, fill, text) in [(&mut w.inactive, LINE, FG), (&mut w.hovered, SELECTION, YELLOW), (&mut w.active, COMMENT, YELLOW), (&mut w.open, SELECTION, FG)] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
        state.fg_stroke = egui::Stroke::new(1.0_f32, text);
    }
    w.hovered.bg_stroke = egui::Stroke::new(1.0_f32, ORANGE);
    w.active.bg_stroke = egui::Stroke::new(1.0_f32, YELLOW);
    v
}

#[derive(Clone)]
enum LogMessage {
    Info(String),
    Success(String),
    Error(String),
}

struct ScanApp {
    config: AppConfig,
    is_running: std::sync::Arc<AtomicBool>,
    status_text: String,
    logs: Vec<LogMessage>,
    log_receiver: mpsc::Receiver<LogMessage>,
    log_sender: Sender<LogMessage>,
    worker_handle: Option<std::thread::JoinHandle<()>>,
    tab: Tab,
}

impl ScanApp {
    fn new() -> Self {
        let (log_sender, log_receiver) = mpsc::channel();
        let (config, warning) = load_config(&config_path());
        Self {
            config,
            is_running: std::sync::Arc::new(AtomicBool::new(false)),
            status_text: "Stopped".to_string(),
            logs: warning.into_iter().map(LogMessage::Error).collect(),
            log_receiver,
            log_sender,
            worker_handle: None,
            tab: Tab::Folders,
        }
    }

    fn push_log(&mut self, msg: LogMessage) {
        if self.logs.len() > 200 {
            self.logs.remove(0);
        }
        self.logs.push(msg);
    }

    fn save_settings(&mut self) {
        if let Err(e) = save_config(&self.config) {
            self.push_log(LogMessage::Error(format!("Could not save settings (changes will be lost on restart): {e}")));
        }
    }

    fn start_monitoring(&mut self) {
        self.save_settings();

        if self.config.source_dir.trim().is_empty() || self.config.dest_dir.trim().is_empty() {
            self.status_text = "Error: Source and Destination directories must be set.".to_string();
            return;
        }

        let src = PathBuf::from(&self.config.source_dir);
        let dst = PathBuf::from(&self.config.dest_dir);

        if !src.exists() || !dst.exists() {
            self.status_text = "Error: Source or Destination path does not exist.".to_string();
            return;
        }
        // Outputs written into the watched folder would be picked up and split again, forever.
        if src.canonicalize().ok() == dst.canonicalize().ok() {
            self.status_text = "Error: Destination must be a different folder from Source.".to_string();
            return;
        }

        self.is_running.store(true, Ordering::SeqCst);
        self.status_text = "Running - Monitoring for scans...".to_string();
        self.push_log(LogMessage::Info(format!("Started monitoring: {}", src.display())));

        let is_running = std::sync::Arc::clone(&self.is_running);
        let tx = self.log_sender.clone();
        let src_path = src.clone();
        let config = self.config.clone(); // snapshot: edits made while running apply at the next Start

        let handle = std::thread::spawn(move || watch_folder(&src_path, &config, &is_running, &tx));

        self.worker_handle = Some(handle);
    }

    fn stop_monitoring(&mut self) {
        // No join here: the worker may be mid-split for seconds and the window would freeze.
        // update() clears the handle once the worker has exited.
        self.is_running.store(false, Ordering::SeqCst);
        self.status_text = "Stopping (finishing the current scan)...".to_string();
    }
}

/// Splits what is already in the folder, then every new or renamed-in file until Stop.
fn watch_folder(src: &Path, config: &AppConfig, is_running: &AtomicBool, tx: &Sender<LogMessage>) {
    let (watcher_tx, watcher_rx) = mpsc::channel();
    let watcher = notify::RecommendedWatcher::new(
        move |res: Result<notify::Event, notify::Error>| {
            let _ = watcher_tx.send(res);
        },
        notify::Config::default(),
    );
    let mut watcher = match watcher {
        Ok(w) => w,
        Err(e) => {
            let _ = tx.send(LogMessage::Error(format!("Failed to create watcher: {}", e)));
            return;
        }
    };
    if let Err(e) = watcher.watch(src, notify::RecursiveMode::NonRecursive) {
        let _ = tx.send(LogMessage::Error(format!("Failed to watch source dir: {}", e)));
        return;
    }

    if let Ok(entries) = std::fs::read_dir(src) {
        for entry in entries.flatten() {
            if !is_running.load(Ordering::SeqCst) {
                break;
            }
            handle_scan(&entry.path(), config, is_running, tx);
        }
    }

    while is_running.load(Ordering::SeqCst) {
        match watcher_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(Ok(event)) => {
                if let Some(path) = new_scan_path(&event) {
                    handle_scan(path, config, is_running, tx);
                }
            }
            Ok(Err(e)) => {
                let _ = tx.send(LogMessage::Error(format!("Folder watching problem, scans may be missed (Stop and Start again): {e}")));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = tx.send(LogMessage::Info("Monitoring stopped.".to_string()));
}

/// The scan a file event is about, if the event is a new file: created, or renamed into the folder.
/// Scanner software may write a temp file and rename it when done.
fn new_scan_path(event: &notify::Event) -> Option<&Path> {
    use notify::event::{EventKind, ModifyKind, RenameMode};
    let is_new_file = matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(RenameMode::To | RenameMode::Both))
    );
    // A rename event lists [from, to]; the final name is the last path.
    event.paths.last().map(|p| p.as_path()).filter(|_| is_new_file)
}

fn handle_scan(path: &Path, config: &AppConfig, is_running: &AtomicBool, tx: &Sender<LogMessage>) {
    if !is_valid_image(path) {
        return;
    }
    // A scan already done needs no wait; anything else may still be being written.
    let done = scan_key(path).is_some_and(|key| already_split(Path::new(&config.dest_dir), &key));
    if done || wait_until_written(path, Duration::from_millis(500), is_running) {
        // A bug in one scan must not end the watcher. The panic text still goes to the console.
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| process_scan_file(path, config, tx))).is_err() {
            let _ = tx.send(LogMessage::Error(format!("Unexpected error while processing {}: skipped, watching continues", path.display())));
        }
    }
}

/// The create event fires as soon as the scanner opens the file; a 100 MB TIFF takes seconds to
/// write. Waits, as long as it grows, until the size is the same on two checks.
/// Returns false when the file should not be processed: it disappeared, stayed empty for
/// 60 checks, or Stop was pressed.
fn wait_until_written(path: &Path, interval: Duration, is_running: &AtomicBool) -> bool {
    let (mut last, mut empty_checks) = (None, 0);
    while is_running.load(Ordering::SeqCst) {
        std::thread::sleep(interval);
        let Ok(meta) = std::fs::metadata(path) else { return false };
        if meta.len() == 0 {
            empty_checks += 1;
            if empty_checks >= 60 {
                return false;
            }
        } else if last == Some(meta.len()) {
            return true;
        }
        last = Some(meta.len());
    }
    false
}

/// Scans already split into a destination, one `scan_key` per line, so Start does not redo them.
const DONE_LOG: &str = ".scan-split-done";

/// Name, size and modification time: a new scan reusing an old name is a different scan.
fn scan_key(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(format!("{}|{}|{}", path.file_name()?.to_str()?, meta.len(), modified.as_nanos()))
}

fn already_split(dest_dir: &Path, key: &str) -> bool {
    std::fs::read_to_string(dest_dir.join(DONE_LOG)).is_ok_and(|log| log.lines().any(|l| l == key))
}

fn forget_split(dest_dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(dest_dir.join(DONE_LOG)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn mark_split(dest_dir: &Path, key: &str) -> std::io::Result<()> {
    let mut log = std::fs::OpenOptions::new().create(true).append(true).open(dest_dir.join(DONE_LOG))?;
    writeln!(log, "{key}")
}

fn is_valid_image(path: &Path) -> bool {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let ext = ext.to_lowercase();
        matches!(ext.as_str(), "jpg" | "jpeg" | "tif" | "tiff" | "png" | "bmp")
    } else {
        false
    }
}

fn process_scan_file(path: &Path, config: &AppConfig, tx: &Sender<LogMessage>) {
    let dest_dir = Path::new(&config.dest_dir);
    let filename = match path.file_name().and_then(|n| n.to_str()) {
        Some(name) => name,
        None => return,
    };

    // Taken before reading, so a file that changes meanwhile is split again next time.
    let Some(key) = scan_key(path) else { return };
    if already_split(dest_dir, &key) {
        let _ = tx.send(LogMessage::Info(format!(
            "Skipping {}: already split (delete its line from {} in the destination to redo it)",
            filename, DONE_LOG
        )));
        return;
    }
    let _ = tx.send(LogMessage::Info(format!("Processing scan: {}", filename)));

    let (img, icc) = match read_scan_retrying(path, Duration::from_secs(3)) {
        Ok(v) => v,
        Err(e) => {
            let _ = tx.send(LogMessage::Error(format!("Failed to read image {}: {}", filename, e)));
            return;
        }
    };
    // Outputs are RGB, so a gray or CMYK profile would be invalid on them.
    let icc = icc.filter(|p| is_rgb_profile(p));

    // Only a fully saved scan is marked, so a failed one is retried on the next Start.
    if !split_and_save(&img, icc.as_ref(), path, config, tx) {
        return;
    }
    if let Err(e) = mark_split(dest_dir, &key) {
        let _ = tx.send(LogMessage::Error(format!("Could not record {} as done: {}", filename, e)));
    }
}

/// Splits a decoded scan and saves every photo. True only when there were photos and all were saved.
fn split_and_save(img: &DynamicImage, icc: Option<&Vec<u8>>, path: &Path, config: &AppConfig, tx: &Sender<LogMessage>) -> bool {
    let (dest_dir, format, pattern) = (Path::new(&config.dest_dir), &config.format, &config.filename_pattern);
    let filename = path.file_name().unwrap_or_default().to_string_lossy();
    let sub_photos = scan_split::split_photos(img, &config.split);

    let base_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("scan");
    let timestamp = chrono::Local::now().format("%Y%m%d%H%M%S").to_string();

    if sub_photos.is_empty() {
        let _ = tx.send(LogMessage::Error(format!("No photos detected in {} - check it manually", filename)));
        return false;
    }
    let _ = tx.send(LogMessage::Info(format!("Detected {} photo(s)", sub_photos.len())));

    let mut all_saved = true;
    for (index, photo) in sub_photos.into_iter().enumerate() {
        let part_num = index + 1;

        let custom_name = pattern
            .replace("{name}", base_name)
            .replace("{index}", &format!("{:02}", part_num))
            .replace("{timestamp}", &timestamp);

        let ext = match format {
            OutputFormat::TiffUncompressed => "tiff",
            OutputFormat::Jpeg => "jpg",
            OutputFormat::Png => "png",
        };

        let out_path = free_path(dest_dir, &custom_name, ext);

        if let Err(e) = save_photo(&photo.image, &out_path, format, config.jpeg_quality, icc) {
            let _ = tx.send(LogMessage::Error(format!("Failed to save part {}: {}", part_num, e)));
            all_saved = false;
            continue;
        }
        let _ = tx.send(LogMessage::Success(format!(
            "Saved part {}: {} (deskewed {:.1}°, confidence {:.2})",
            part_num, out_path.file_name().unwrap().to_string_lossy(), photo.angle_deg, photo.fill_ratio
        )));
        if let Some(reason) = review_reason(photo.fill_ratio, config.review_threshold, photo.image.width(), photo.image.height()) {
            let _ = tx.send(LogMessage::Error(format!("Part {part_num} {reason}: photos may touch or overlap - review it manually")));
        }
    }
    all_saved
}

/// The image library stops at 512 MB by default; a 16-bit A4 scan at 1200 dpi needs ~860 MB.
const MAX_DECODE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Decodes the scan and its ICC profile in one open of the file.
fn read_scan(path: &Path) -> image::ImageResult<(DynamicImage, Option<Vec<u8>>)> {
    let mut reader = ImageReader::open(path)?.with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    if reader.format() == Some(image::ImageFormat::Tiff) {
        // image 0.25 loses the TIFF ICC tag once ImageReader applies its limits, so read it first.
        let mut decoder = TiffDecoder::new(reader.into_inner())?;
        let icc = decoder.icc_profile().ok().flatten();
        decoder.set_limits(limits)?;
        return Ok((DynamicImage::from_decoder(decoder)?, icc));
    }
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    let icc = decoder.icc_profile().ok().flatten();
    Ok((DynamicImage::from_decoder(decoder)?, icc))
}

/// A network folder can pause mid-write for longer than wait_until_written allows, so a failed
/// read is tried again after a wait before the scan is given up on.
fn read_scan_retrying(path: &Path, wait: Duration) -> image::ImageResult<(DynamicImage, Option<Vec<u8>>)> {
    let mut retries_left = 2;
    loop {
        match read_scan(path) {
            Err(_) if retries_left > 0 => {
                retries_left -= 1;
                std::thread::sleep(wait);
            }
            result => return result,
        }
    }
}

/// Bytes 16..20 of an ICC header name the colour space the profile describes.
fn is_rgb_profile(icc: &[u8]) -> bool {
    icc.get(16..20) == Some(b"RGB ")
}

/// `dir/name.ext`, or `name-2.ext`, `name-3.ext`... so an existing photo is never replaced.
fn free_path(dir: &Path, name: &str, ext: &str) -> PathBuf {
    let mut path = dir.join(format!("{name}.{ext}"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{name}-{n}.{ext}"));
        n += 1;
    }
    path
}

fn review_reason(fill_ratio: f32, threshold: f32, w: u32, h: u32) -> Option<String> {
    if fill_ratio < threshold {
        Some(format!("has an irregular outline (confidence {fill_ratio:.2})"))
    } else if w.max(h) > 2 * w.min(h) {
        // Two prints flush side by side make a clean but very long rectangle.
        Some(format!("is unusually long ({w}x{h})"))
    } else {
        None
    }
}

fn save_photo(img: &DynamicImage, path: &Path, format: &OutputFormat, jpeg_quality: u8, icc: Option<&Vec<u8>>) -> image::ImageResult<()> {
    let out = std::io::BufWriter::new(std::fs::File::create_new(path)?);
    let result = encode(img, out, format, jpeg_quality, icc);
    if result.is_err() {
        let _ = std::fs::remove_file(path); // do not leave a cut-off photo behind
    }
    result
}

fn encode<W: Write + Seek>(img: &DynamicImage, mut out: W, format: &OutputFormat, jpeg_quality: u8, icc: Option<&Vec<u8>>) -> image::ImageResult<()> {
    fn write(img: &DynamicImage, mut enc: impl ImageEncoder, icc: Option<&Vec<u8>>) -> image::ImageResult<()> {
        if let Some(profile) = icc {
            let _ = enc.set_icc_profile(profile.clone()); // encoders without ICC support still write the pixels
        }
        img.write_with_encoder(enc)
    }
    match format {
        OutputFormat::TiffUncompressed => write(img, TiffEncoder::new(&mut out), icc),
        OutputFormat::Png => write(img, PngEncoder::new(&mut out), icc),
        // JPEG is 8-bit only, so 16-bit scans are reduced here.
        OutputFormat::Jpeg => write(&DynamicImage::ImageRgb8(img.to_rgb8()), JpegEncoder::new_with_quality(&mut out, jpeg_quality.clamp(1, 100)), icc),
    }?;
    // Without this a full disk on the last buffered bytes goes unnoticed.
    out.flush()?;
    Ok(())
}

/// One "label, text field, Browse" row. Returns true when the folder changed.
fn folder_row(ui: &mut egui::Ui, label: &str, dir: &mut String) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(label);
        changed |= ui.add_sized([ui.available_width() - 70.0, 24.0], egui::TextEdit::singleline(dir)).changed();
        if ui.button("Browse…").clicked() && let Some(path) = rfd::FileDialog::new().pick_folder() {
            *dir = path.to_string_lossy().to_string();
            changed = true;
        }
    });
    changed
}

impl ScanApp {
    fn folders_ui(&mut self, ui: &mut egui::Ui) {
        let mut changed = folder_row(ui, "Source Dir:", &mut self.config.source_dir);
        ui.add_space(4.0);
        changed |= folder_row(ui, "Dest Dir:", &mut self.config.dest_dir);
        ui.add_space(8.0);

        ui.horizontal(|ui| {
            ui.label("Format:");
            let name = |f: &OutputFormat| match f {
                OutputFormat::TiffUncompressed => "TIFF (Uncompressed)",
                OutputFormat::Jpeg => "JPEG",
                OutputFormat::Png => "PNG",
            };
            egui::ComboBox::from_label("").selected_text(name(&self.config.format)).show_ui(ui, |ui| {
                for f in [OutputFormat::TiffUncompressed, OutputFormat::Jpeg, OutputFormat::Png] {
                    let label = name(&f);
                    changed |= ui.selectable_value(&mut self.config.format, f, label).changed();
                }
            });
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("Pattern:");
            changed |= ui.add_sized([ui.available_width(), 24.0], egui::TextEdit::singleline(&mut self.config.filename_pattern)).changed();
        });
        ui.label(egui::RichText::new("Placeholders: {name}, {index}, {timestamp}").small());
        if changed {
            self.save_settings();
        }
    }

    /// Detection and output tuning; saved to the config file like the folders.
    fn parameters_ui(&mut self, ui: &mut egui::Ui) {
        let mut changed = false;
        egui::Grid::new("parameters").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
            let p = &mut self.config.split;
            let mut row = |ui: &mut egui::Ui, label: &str, hint: &str, value: egui::DragValue| {
                ui.label(label).on_hover_text(hint);
                let response = ui.add(value).on_hover_text(hint);
                // Save once when a drag ends, not on every frame of it; typed values save at once.
                changed |= (response.changed() && !response.dragged()) || response.drag_stopped();
                ui.end_row();
            };
            row(ui, "Detection resolution (px)",
                "Longest side of the copy used to find the photos. Raise it if prints lying very close together are merged into one; lower it for speed.",
                egui::DragValue::new(&mut p.detect_max_side).range(500..=8000).speed(10));
            row(ui, "Background tolerance",
                "How far (0-255 levels) a pixel must differ from the scanner lid to count as photo. Lower it if light photo edges are cut off; raise it if lid texture or shadows are picked up.",
                egui::DragValue::new(&mut p.bg_delta).range(1..=100));
            row(ui, "Minimum photo size (% of scan)",
                "Smaller regions are treated as dust or noise and ignored.",
                egui::DragValue::new(&mut p.min_area_pct).range(0.1..=50.0).speed(0.1).suffix(" %"));
            row(ui, "Edge trim (detection px)",
                "Trimmed off every edge so no white scanner border is left. 4 is about 0.6 mm at 600 dpi; raise it if a thin white line remains.",
                egui::DragValue::new(&mut p.edge_trim).range(0.0..=30.0).speed(0.1));
            row(ui, "Dust filter radius",
                "Removes specks and cuts thin bridges between prints placed close together. 0 disables it.",
                egui::DragValue::new(&mut p.dust_radius).range(0..=10));
            row(ui, "JPEG quality",
                "Only used when the output format is JPEG.",
                egui::DragValue::new(&mut self.config.jpeg_quality).range(1..=100));
            row(ui, "Review below confidence",
                "Photos whose outline fills less of its rectangle than this (touching or overlapping prints) are flagged in the log.",
                egui::DragValue::new(&mut self.config.review_threshold).range(0.0..=1.0).speed(0.01));
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui.button("Reset to defaults").clicked() {
                let d = AppConfig::default();
                (self.config.split, self.config.jpeg_quality, self.config.review_threshold) = (d.split, d.jpeg_quality, d.review_threshold);
                changed = true;
            }
            let idle = self.worker_handle.is_none() && !self.config.dest_dir.trim().is_empty();
            if ui.add_enabled(idle, egui::Button::new("Reprocess all scans"))
                .on_hover_text("Forgets which scans were already split, so the next Start does them all again. Existing output photos are kept; new ones with the same name get -2, -3...")
                .clicked()
            {
                let msg = match forget_split(Path::new(&self.config.dest_dir)) {
                    Ok(()) => LogMessage::Info("All scans will be split again at the next Start.".to_string()),
                    Err(e) => LogMessage::Error(format!("Could not reset the list of split scans: {e}")),
                };
                self.push_log(msg);
            }
        });
        ui.label(egui::RichText::new("Hover a name for tuning tips. Changes apply at the next Start.").small());
        if changed {
            self.save_settings();
        }
    }
}

impl eframe::App for ScanApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(msg) = self.log_receiver.try_recv() {
            self.push_log(msg);
        }
        // Also covers a worker that exited on its own (e.g. the folder could not be watched).
        if self.worker_handle.as_ref().is_some_and(|h| h.is_finished()) {
            self.worker_handle = None;
            self.is_running.store(false, Ordering::SeqCst);
            self.status_text = "Stopped".to_string();
        }
        if self.worker_handle.is_some() {
            // Show worker logs as they arrive, not only when the mouse moves.
            ctx.request_repaint_after(Duration::from_millis(250));
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(8.0);
            ui.heading("Flatbed Scan Splitter");
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, Tab::Folders, "Folders & Output");
                ui.selectable_value(&mut self.tab, Tab::Parameters, "⚙ Parameters");
            });
            ui.separator();

            if self.tab == Tab::Parameters {
                self.parameters_ui(ui);
            } else {
                self.folders_ui(ui);
            }

            ui.add_space(10.0);

            // Control Button & Status
            ui.horizontal(|ui| {
                ui.label(format!("Status: {}", self.status_text));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let running = self.is_running.load(Ordering::SeqCst);
                    if running {
                        if ui.button("⏹ Stop Process").clicked() {
                            self.stop_monitoring();
                        }
                    } else if self.worker_handle.is_some() {
                        ui.add_enabled(false, egui::Button::new("⏳ Stopping..."));
                    } else if ui.button("▶ Start Process").clicked() {
                        self.start_monitoring();
                    }
                });
            });

            ui.add_space(10.0);
            ui.separator();
            ui.heading("Activity Log");
            ui.add_space(4.0);

            egui::ScrollArea::vertical()
                .max_height(ui.available_height() - 10.0)
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for log in &self.logs {
                        match log {
                            LogMessage::Info(m) => {
                                ui.colored_label(monokai::MUTED, m);
                            }
                            LogMessage::Success(m) => {
                                ui.colored_label(monokai::GREEN, m);
                            }
                            LogMessage::Error(m) => {
                                ui.colored_label(monokai::PINK, m);
                            }
                        }
                    }
                });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_a_file_that_is_still_being_written() {
        let path = std::env::temp_dir().join(format!("scan-split-growing-{}.tif", std::process::id()));
        let mut file = std::fs::File::create(&path).unwrap();
        let writer = std::thread::spawn(move || {
            for _ in 0..10 {
                file.write_all(&[0u8; 1000]).unwrap();
                file.flush().unwrap();
                std::thread::sleep(Duration::from_millis(30));
            }
        });
        let running = AtomicBool::new(true);
        assert!(wait_until_written(&path, Duration::from_millis(50), &running));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 10_000, "returned before the writer finished");
        writer.join().unwrap();
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn wait_gives_up_on_missing_file_or_stop() {
        let running = AtomicBool::new(true);
        let missing = std::env::temp_dir().join("scan-split-no-such-file.tif");
        assert!(!wait_until_written(&missing, Duration::from_millis(1), &running), "renamed-away file");
        running.store(false, Ordering::SeqCst);
        assert!(!wait_until_written(Path::new("Cargo.toml"), Duration::from_secs(60), &running), "Stop pressed");
    }

    #[test]
    fn old_config_file_loads_with_default_parameters() {
        let old = r#"{"source_dir": "C:\\in", "dest_dir": "C:\\out", "format": "Png", "filename_pattern": "{name}-{index}"}"#;
        let cfg: AppConfig = serde_json::from_str(old).unwrap();
        assert_eq!((cfg.source_dir.as_str(), cfg.format.clone()), ("C:\\in", OutputFormat::Png));
        assert_eq!(cfg.split, scan_split::SplitParams::default());
        assert_eq!((cfg.jpeg_quality, cfg.review_threshold), (95, 0.9));

        // Partially filled parameters keep the given values and default the rest.
        let partial: AppConfig = serde_json::from_str(r#"{"split": {"bg_delta": 25}, "jpeg_quality": 80}"#).unwrap();
        assert_eq!((partial.split.bg_delta, partial.split.detect_max_side, partial.jpeg_quality), (25, 2000, 80));
    }

    #[test]
    fn invalid_config_file_is_backed_up_not_lost() {
        let dir = std::env::temp_dir().join(format!("scan-split-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        assert!(load_config(&path).1.is_none(), "no file yet is normal");

        let bad = r#"{"source_dir": "in", "split": {"bg_delta": 300}}"#;
        std::fs::write(&path, bad).unwrap();
        let (config, warning) = load_config(&path);
        assert!(config.source_dir.is_empty() && warning.is_some());
        assert_eq!(std::fs::read_to_string(dir.join("config.json.bak")).unwrap(), bad);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Accepts every write but fails the final flush, like a disk that fills up at the end.
    struct FailingFlush(std::io::Cursor<Vec<u8>>);
    impl Write for FailingFlush {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("disk full"))
        }
    }
    impl Seek for FailingFlush {
        fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
            self.0.seek(pos)
        }
    }

    #[test]
    fn failed_final_write_is_an_error() {
        let img = DynamicImage::new_rgb8(8, 6);
        for format in [OutputFormat::TiffUncompressed, OutputFormat::Png, OutputFormat::Jpeg] {
            assert!(encode(&img, FailingFlush(Default::default()), &format, 95, None).is_err(), "{format:?}");
        }
    }

    #[test]
    fn only_rgb_profiles_are_kept() {
        let mut icc = [0u8; 20];
        icc[16..20].copy_from_slice(b"RGB ");
        assert!(is_rgb_profile(&icc));
        icc[16..20].copy_from_slice(b"GRAY");
        assert!(!is_rgb_profile(&icc) && !is_rgb_profile(b"short"));
    }

    #[test]
    fn irregular_or_very_long_photos_are_flagged() {
        assert!(review_reason(0.99, 0.9, 600, 400).is_none());
        assert!(review_reason(0.7, 0.9, 600, 400).is_some(), "irregular outline");
        assert!(review_reason(0.99, 0.9, 1200, 400).is_some(), "two prints side by side");
        assert!(review_reason(0.99, 0.9, 400, 1200).is_some(), "same, upright");
    }

    #[test]
    fn processing_a_scan_saves_marks_and_never_overwrites() {
        let root = std::env::temp_dir().join(format!("scan-split-e2e-{}", std::process::id()));
        let (src, dst) = (root.join("in"), root.join("out"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let scan = src.join("scan001.png");
        // Two prints on a white bed; `shade` makes a later scan differ from the first.
        let write_scan = |height: u32, shade: u8| {
            image::RgbImage::from_fn(600, height, |x, y| {
                let print = (100..500).contains(&x) && ((50..300).contains(&y) || (450..700).contains(&y));
                image::Rgb(if print { [shade; 3] } else { [255; 3] })
            })
            .save(&scan)
            .unwrap();
        };
        let outputs = || std::fs::read_dir(&dst).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "png")).count();
        let mut config = AppConfig { dest_dir: dst.to_string_lossy().into(), format: OutputFormat::Png, ..Default::default() };
        let (tx, _rx) = mpsc::channel();

        // A failed save must not mark the scan as done.
        write_scan(800, 90);
        config.filename_pattern = "no-such-folder/{name}-{index}".into();
        process_scan_file(&scan, &config, &tx);
        assert!(!already_split(&dst, &scan_key(&scan).unwrap()));

        // Without {index} both photos want the same name; both must survive.
        config.filename_pattern = "{name}".into();
        process_scan_file(&scan, &config, &tx);
        assert_eq!(outputs(), 2);
        process_scan_file(&scan, &config, &tx);
        assert_eq!(outputs(), 2, "done scan is skipped");

        // A new scan under the old name is split again.
        write_scan(820, 60);
        process_scan_file(&scan, &config, &tx);
        assert_eq!(outputs(), 4);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn done_log_marks_and_skips_scans() {
        let dir = std::env::temp_dir().join(format!("scan-split-done-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!already_split(&dir, "a.tif"));
        mark_split(&dir, "a.tif").unwrap();
        mark_split(&dir, "b.tif").unwrap();
        assert!(already_split(&dir, "a.tif") && already_split(&dir, "b.tif"));
        assert!(!already_split(&dir, "a.ti"), "whole names only");
        forget_split(&dir).unwrap();
        assert!(!already_split(&dir, "a.tif"), "reprocess forgets every scan");
        forget_split(&dir).unwrap(); // nothing to forget is not an error
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_photo_writes_every_format_and_keeps_icc() {
        let dir = std::env::temp_dir().join(format!("scan-split-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 16-bit input exercises the JPEG down-conversion; any bytes work as a stand-in profile.
        let img = DynamicImage::ImageRgb16(image::ImageBuffer::from_pixel(8, 6, image::Rgb([40000u16, 20000, 1000])));
        let icc = b"dummy-icc-profile".to_vec();

        for (format, ext) in [(OutputFormat::TiffUncompressed, "tiff"), (OutputFormat::Png, "png"), (OutputFormat::Jpeg, "jpg")] {
            let path = dir.join(format!("out.{ext}"));
            save_photo(&img, &path, &format, 95, Some(&icc)).unwrap();
            assert!(save_photo(&img, &path, &format, 95, None).is_err(), "{ext}: existing file replaced");

            // Round-trips through the app's own reader, so the input side is covered too.
            let (back, back_icc) = read_scan(&path).unwrap();
            assert_eq!(back_icc, Some(icc.clone()), "{ext} lost the ICC profile");
            assert_eq!((back.width(), back.height()), (8, 6), "{ext} size");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_new_files_are_taken_as_scans() {
        use notify::event::{CreateKind, DataChange, EventKind, ModifyKind, RemoveKind, RenameMode};
        let event = |kind: EventKind, paths: &[&str]| paths.iter().fold(notify::Event::new(kind), |e, p| e.add_path(PathBuf::from(p)));
        assert_eq!(new_scan_path(&event(EventKind::Create(CreateKind::File), &["a.tif"])), Some(Path::new("a.tif")));
        assert_eq!(new_scan_path(&event(EventKind::Modify(ModifyKind::Name(RenameMode::Both)), &["tmp.part", "a.tif"])), Some(Path::new("a.tif")));
        assert_eq!(new_scan_path(&event(EventKind::Modify(ModifyKind::Name(RenameMode::To)), &["a.tif"])), Some(Path::new("a.tif")));
        assert!(new_scan_path(&event(EventKind::Modify(ModifyKind::Name(RenameMode::From)), &["tmp.part"])).is_none(), "old name");
        assert!(new_scan_path(&event(EventKind::Modify(ModifyKind::Data(DataChange::Any)), &["a.tif"])).is_none(), "still being written");
        assert!(new_scan_path(&event(EventKind::Remove(RemoveKind::File), &["a.tif"])).is_none());
    }

    #[test]
    fn a_read_that_fails_once_is_retried() {
        let path = std::env::temp_dir().join(format!("scan-split-retry-{}.png", std::process::id()));
        std::fs::write(&path, b"half written").unwrap();
        let writer_path = path.clone();
        // The scan is completed while the first read has already failed.
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            image::RgbImage::from_pixel(8, 8, image::Rgb([9; 3])).save(&writer_path).unwrap();
        });
        let (img, _) = read_scan_retrying(&path, Duration::from_millis(500)).expect("second read should succeed");
        assert_eq!((img.width(), img.height()), (8, 8));
        writer.join().unwrap();

        std::fs::write(&path, b"never valid").unwrap();
        assert!(read_scan_retrying(&path, Duration::from_millis(1)).is_err(), "gives up in the end");
        std::fs::remove_file(&path).unwrap();
    }
}
