use std::path::{Path, PathBuf};
use std::time::Duration;
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageReader};
use image::codecs::{jpeg::JpegEncoder, png::PngEncoder, tiff::{TiffDecoder, TiffEncoder}};
use notify::Watcher;
use serde::{Serialize, Deserialize};

fn default_output_format() -> OutputFormat {
    OutputFormat::TiffUncompressed
}

fn default_filename_pattern() -> String {
    "{name}-part-{index}-{timestamp}".to_string()
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
enum OutputFormat {
    TiffUncompressed,
    Jpeg,
    Png,
}

#[derive(Serialize, Deserialize, Clone)]
struct AppConfig {
    #[serde(default)]
    source_dir: String,
    #[serde(default)]
    dest_dir: String,
    #[serde(default = "default_output_format")]
    format: OutputFormat,
    #[serde(default = "default_filename_pattern")]
    filename_pattern: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            source_dir: String::new(),
            dest_dir: String::new(),
            format: OutputFormat::TiffUncompressed,
            filename_pattern: "{name}-part-{index}-{timestamp}".to_string(),
        }
    }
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

fn load_config() -> AppConfig {
    let path = config_path();
    if let Ok(data) = std::fs::read_to_string(path) {
        serde_json::from_str(&data).unwrap_or_default()
    } else {
        AppConfig::default()
    }
}

fn save_config(config: &AppConfig) {
    let path = config_path();
    if let Ok(data) = serde_json::to_string_pretty(config) {
        let _ = std::fs::write(path, data);
    }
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
            let mut style = (*cc.egui_ctx.style()).clone();
            style.visuals.dark_mode = true;
            cc.egui_ctx.set_style(style);
            Ok(Box::new(ScanApp::new()))
        }),
    )
}

#[derive(Clone)]
enum LogMessage {
    Info(String),
    Success(String),
    Error(String),
}

struct ScanApp {
    config: AppConfig,
    is_running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    status_text: String,
    logs: Vec<LogMessage>,
    log_receiver: crossbeam_channel::Receiver<LogMessage>,
    log_sender: crossbeam_channel::Sender<LogMessage>,
    worker_handle: Option<std::thread::JoinHandle<()>>,
}

impl ScanApp {
    fn new() -> Self {
        let (log_sender, log_receiver) = crossbeam_channel::unbounded();
        let config = load_config();
        Self {
            config,
            is_running: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            status_text: "Stopped".to_string(),
            logs: Vec::new(),
            log_receiver,
            log_sender,
            worker_handle: None,
        }
    }

    fn push_log(&mut self, msg: LogMessage) {
        if self.logs.len() > 200 {
            self.logs.remove(0);
        }
        self.logs.push(msg);
    }

    fn start_monitoring(&mut self) {
        save_config(&self.config);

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

        self.is_running.store(true, std::sync::atomic::Ordering::SeqCst);
        self.status_text = "Running - Monitoring for scans...".to_string();
        self.push_log(LogMessage::Info(format!("Started monitoring: {}", src.display())));

        let is_running = std::sync::Arc::clone(&self.is_running);
        let tx = self.log_sender.clone();
        let src_path = src.clone();
        let dst_path = dst.clone();
        let format = self.config.format.clone();
        let pattern = self.config.filename_pattern.clone();

        let handle = std::thread::spawn(move || {
            let (watcher_tx, watcher_rx) = crossbeam_channel::unbounded();

            let mut watcher: notify::RecommendedWatcher = match notify::RecommendedWatcher::new(
                move |res: Result<notify::Event, notify::Error>| {
                    if let Ok(event) = res {
                        let _ = watcher_tx.send(event);
                    }
                },
                notify::Config::default(),
            ) {
                Ok(w) => w,
                Err(e) => {
                    let _ = tx.send(LogMessage::Error(format!("Failed to create watcher: {}", e)));
                    return;
                }
            };

            if let Err(e) = watcher.watch(&src_path, notify::RecursiveMode::NonRecursive) {
                let _ = tx.send(LogMessage::Error(format!("Failed to watch source dir: {}", e)));
                return;
            }

            if let Ok(entries) = std::fs::read_dir(&src_path) {
                for entry in entries.flatten() {
                    if !is_running.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    let path = entry.path();
                    if is_valid_image(&path) {
                        process_scan_file(&path, &dst_path, &format, &pattern, &tx);
                    }
                }
            }

            while is_running.load(std::sync::atomic::Ordering::SeqCst) {
                crossbeam_channel::select! {
                    recv(watcher_rx) -> event_res => {
                        if let Ok(event) = event_res {
                            use notify::event::{EventKind, ModifyKind, RenameMode};
                            // Scanner software may write a temp file and rename it when done.
                            let is_new_file = matches!(
                                event.kind,
                                EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(RenameMode::To | RenameMode::Both))
                            );
                            // A rename event lists [from, to]; the final name is the last path.
                            if let Some(path) = event.paths.last().filter(|_| is_new_file) {
                                if is_valid_image(path) && wait_until_written(path, Duration::from_millis(500), &is_running) {
                                    process_scan_file(path, &dst_path, &format, &pattern, &tx);
                                }
                            }
                        }
                    }
                    default(Duration::from_millis(200)) => {}
                }
            }
            let _ = tx.send(LogMessage::Info("Monitoring stopped.".to_string()));
        });

        self.worker_handle = Some(handle);
    }

    fn stop_monitoring(&mut self) {
        // No join here: the worker may be mid-split for seconds and the window would freeze.
        // update() clears the handle once the worker has exited.
        self.is_running.store(false, std::sync::atomic::Ordering::SeqCst);
        self.status_text = "Stopping (finishing the current scan)...".to_string();
    }
}

/// The create event fires as soon as the scanner opens the file; a 100 MB TIFF takes seconds to
/// write. Waits until its size stops changing between two checks (giving up after 60 checks).
/// Returns false when the file should not be processed: it disappeared, or Stop was pressed.
fn wait_until_written(path: &Path, interval: Duration, is_running: &std::sync::atomic::AtomicBool) -> bool {
    let mut last = None;
    for _ in 0..60 {
        if !is_running.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        std::thread::sleep(interval);
        let Ok(meta) = std::fs::metadata(path) else { return false };
        if last == Some(meta.len()) {
            return true;
        }
        last = Some(meta.len());
    }
    true
}

/// Scans already split into a destination, one file name per line, so Start does not redo them.
const DONE_LOG: &str = ".scan-split-done";

fn already_split(dest_dir: &Path, filename: &str) -> bool {
    std::fs::read_to_string(dest_dir.join(DONE_LOG)).is_ok_and(|log| log.lines().any(|l| l == filename))
}

fn mark_split(dest_dir: &Path, filename: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut log = std::fs::OpenOptions::new().create(true).append(true).open(dest_dir.join(DONE_LOG))?;
    writeln!(log, "{filename}")
}

fn is_valid_image(path: &Path) -> bool {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let ext = ext.to_lowercase();
        matches!(ext.as_str(), "jpg" | "jpeg" | "tif" | "tiff" | "png" | "bmp")
    } else {
        false
    }
}

fn process_scan_file(path: &Path, dest_dir: &Path, format: &OutputFormat, pattern: &String, tx: &crossbeam_channel::Sender<LogMessage>) {
    let filename = match path.file_name().and_then(|n| n.to_str()) {
        Some(name) => name,
        None => return,
    };

    if already_split(dest_dir, filename) {
        let _ = tx.send(LogMessage::Info(format!(
            "Skipping {}: already split (delete its line from {} in the destination to redo it)",
            filename, DONE_LOG
        )));
        return;
    }
    let _ = tx.send(LogMessage::Info(format!("Processing scan: {}", filename)));

    let decoded = ImageReader::open(path)
        .and_then(|r| r.with_guessed_format())
        .map_err(image::ImageError::IoError)
        .and_then(|r| r.decode());
    let img = match decoded {
        Ok(v) => v,
        Err(e) => {
            let _ = tx.send(LogMessage::Error(format!("Failed to read image {}: {}", filename, e)));
            return;
        }
    };
    // Keep the scan's ICC profile so archival colour is preserved in every output.
    let icc = read_icc(path);

    let sub_photos = scan_split::split_photos(&img);

    let base_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("scan");
    let timestamp = chrono::Local::now().format("%Y%m%d%H%M%S").to_string();

    if sub_photos.is_empty() {
        let _ = tx.send(LogMessage::Error(format!("No photos detected in {} - check it manually", filename)));
        return;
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

        let out_filename = format!("{}.{}", custom_name, ext);
        let out_path = dest_dir.join(out_filename);

        if let Err(e) = save_photo(&photo.image, &out_path, format, icc.as_ref()) {
            let _ = tx.send(LogMessage::Error(format!("Failed to save part {}: {}", part_num, e)));
            all_saved = false;
            continue;
        }
        let _ = tx.send(LogMessage::Success(format!(
            "Saved part {}: {} (deskewed {:.1}°, confidence {:.2})",
            part_num, out_path.file_name().unwrap().to_string_lossy(), photo.angle_deg, photo.fill_ratio
        )));
        // A clean print fills its rectangle; a low ratio usually means touching or overlapping photos.
        if photo.fill_ratio < 0.9 {
            let _ = tx.send(LogMessage::Error(format!(
                "Part {} has an irregular outline (confidence {:.2}): photos may touch or overlap - review it manually",
                part_num, photo.fill_ratio
            )));
        }
    }
    // Only a fully saved scan is marked, so a failed one is retried on the next Start.
    if all_saved {
        if let Err(e) = mark_split(dest_dir, filename) {
            let _ = tx.send(LogMessage::Error(format!("Could not record {} as done: {}", filename, e)));
        }
    }
}

fn read_icc(path: &Path) -> Option<Vec<u8>> {
    let reader = ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    if reader.format() == Some(image::ImageFormat::Tiff) {
        // image 0.25's TIFF decoder loses the ICC tag once ImageReader applies its limits; a bare
        // TiffDecoder only parses the header here, the pixels are decoded (with limits) elsewhere.
        let file = std::io::BufReader::new(std::fs::File::open(path).ok()?);
        return TiffDecoder::new(file).ok()?.icc_profile().ok().flatten();
    }
    reader.into_decoder().ok()?.icc_profile().ok().flatten()
}

fn save_photo(img: &DynamicImage, path: &Path, format: &OutputFormat, icc: Option<&Vec<u8>>) -> image::ImageResult<()> {
    fn write(img: &DynamicImage, mut enc: impl ImageEncoder, icc: Option<&Vec<u8>>) -> image::ImageResult<()> {
        if let Some(profile) = icc {
            let _ = enc.set_icc_profile(profile.clone()); // encoders without ICC support still write the pixels
        }
        img.write_with_encoder(enc)
    }
    let out = std::io::BufWriter::new(std::fs::File::create(path)?);
    match format {
        OutputFormat::TiffUncompressed => write(img, TiffEncoder::new(out), icc),
        OutputFormat::Png => write(img, PngEncoder::new(out), icc),
        // JPEG is 8-bit only, so 16-bit scans are reduced here.
        OutputFormat::Jpeg => write(&DynamicImage::ImageRgb8(img.to_rgb8()), JpegEncoder::new_with_quality(out, 95), icc),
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
            self.is_running.store(false, std::sync::atomic::Ordering::SeqCst);
            self.status_text = "Stopped".to_string();
        }
        if self.worker_handle.is_some() {
            // Show worker logs as they arrive, not only when the mouse moves.
            ctx.request_repaint_after(Duration::from_millis(250));
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(8.0);
            ui.heading("Flatbed Scan Splitter");
            ui.label("Configure directories, output format, and naming pattern.");
            ui.add_space(10.0);

            // Source Directory Row
            ui.horizontal(|ui| {
                ui.label("Source Dir:");
                if ui.add_sized([ui.available_width() - 40.0, 24.0], egui::TextEdit::singleline(&mut self.config.source_dir)).changed() {
                    save_config(&self.config);
                }
                if ui.button("📂").clicked() {
                    if let Some(path) = rfd::FileDialog::new().pick_folder() {
                        self.config.source_dir = path.to_string_lossy().to_string();
                        save_config(&self.config);
                    }
                }
            });

            ui.add_space(4.0);

            // Destination Directory Row
            ui.horizontal(|ui| {
                ui.label("Dest Dir:");
                if ui.add_sized([ui.available_width() - 40.0, 24.0], egui::TextEdit::singleline(&mut self.config.dest_dir)).changed() {
                    save_config(&self.config);
                }
                if ui.button("📂").clicked() {
                    if let Some(path) = rfd::FileDialog::new().pick_folder() {
                        self.config.dest_dir = path.to_string_lossy().to_string();
                        save_config(&self.config);
                    }
                }
            });

            ui.add_space(8.0);

            // Output Format & Filename Pattern
            ui.horizontal(|ui| {
                ui.label("Format:");
                egui::ComboBox::from_label("")
                    .selected_text(match self.config.format {
                        OutputFormat::TiffUncompressed => "TIFF (Uncompressed)",
                        OutputFormat::Jpeg => "JPEG",
                        OutputFormat::Png => "PNG",
                    })
                    .show_ui(ui, |ui| {
                        if ui.selectable_value(&mut self.config.format, OutputFormat::TiffUncompressed, "TIFF (Uncompressed)").clicked() {
                            save_config(&self.config);
                        }
                        if ui.selectable_value(&mut self.config.format, OutputFormat::Jpeg, "JPEG").clicked() {
                            save_config(&self.config);
                        }
                        if ui.selectable_value(&mut self.config.format, OutputFormat::Png, "PNG").clicked() {
                            save_config(&self.config);
                        }
                    });
            });

            ui.add_space(4.0);

            ui.horizontal(|ui| {
                ui.label("Pattern:");
                if ui.add_sized([ui.available_width(), 24.0], egui::TextEdit::singleline(&mut self.config.filename_pattern)).changed() {
                    save_config(&self.config);
                }
            });
            ui.label(egui::RichText::new("Placeholders: {name}, {index}, {timestamp}").small());

            ui.add_space(10.0);

            // Control Button & Status
            ui.horizontal(|ui| {
                ui.label(format!("Status: {}", self.status_text));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let running = self.is_running.load(std::sync::atomic::Ordering::SeqCst);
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
                                ui.colored_label(egui::Color32::LIGHT_GRAY, m);
                            }
                            LogMessage::Success(m) => {
                                ui.colored_label(egui::Color32::GREEN, m);
                            }
                            LogMessage::Error(m) => {
                                ui.colored_label(egui::Color32::LIGHT_RED, m);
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
        use std::io::Write;
        let path = std::env::temp_dir().join(format!("scan-split-growing-{}.tif", std::process::id()));
        let mut file = std::fs::File::create(&path).unwrap();
        let writer = std::thread::spawn(move || {
            for _ in 0..10 {
                file.write_all(&[0u8; 1000]).unwrap();
                file.flush().unwrap();
                std::thread::sleep(Duration::from_millis(30));
            }
        });
        let running = std::sync::atomic::AtomicBool::new(true);
        assert!(wait_until_written(&path, Duration::from_millis(50), &running));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 10_000, "returned before the writer finished");
        writer.join().unwrap();
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn wait_gives_up_on_missing_file_or_stop() {
        let running = std::sync::atomic::AtomicBool::new(true);
        let missing = std::env::temp_dir().join("scan-split-no-such-file.tif");
        assert!(!wait_until_written(&missing, Duration::from_millis(1), &running), "renamed-away file");
        running.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(!wait_until_written(Path::new("Cargo.toml"), Duration::from_secs(60), &running), "Stop pressed");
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
            save_photo(&img, &path, &format, Some(&icc)).unwrap();

            // Round-trips through the app's own reader, so the input side is covered too.
            assert_eq!(read_icc(&path), Some(icc.clone()), "{ext} lost the ICC profile");
            let back = ImageReader::open(&path).unwrap().with_guessed_format().unwrap().decode().unwrap();
            assert_eq!((back.width(), back.height()), (8, 6), "{ext} size");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
