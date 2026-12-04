use std::path::{Path, PathBuf};
use std::time::Duration;
use image::{GenericImageView, DynamicImage, ImageReader};
use imageproc::contours::find_contours;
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
                            if matches!(event.kind, notify::EventKind::Create(_)) {
                                for path in event.paths {
                                    std::thread::sleep(Duration::from_millis(500));
                                    if is_valid_image(&path) {
                                        process_scan_file(&path, &dst_path, &format, &pattern, &tx);
                                    }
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
        self.is_running.store(false, std::sync::atomic::Ordering::SeqCst);
        self.status_text = "Stopping...".to_string();
        if let Some(handle) = self.worker_handle.take() {
            let _ = handle.join();
        }
        self.status_text = "Stopped".to_string();
        self.push_log(LogMessage::Info("Stopped monitoring.".to_string()));
    }
}

fn is_valid_image(path: &Path) -> bool {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let ext = ext.to_lowercase();
        ext == "jpg" || ext == "jpeg" || ext == "tiff" || ext == "tif"
    } else {
        false
    }
}

fn process_scan_file(path: &Path, dest_dir: &Path, format: &OutputFormat, pattern: &String, tx: &crossbeam_channel::Sender<LogMessage>) {
    let filename = match path.file_name().and_then(|n| n.to_str()) {
        Some(name) => name,
        None => return,
    };

    let _ = tx.send(LogMessage::Info(format!("Processing scan: {}", filename)));

    let img = match ImageReader::open(path) {
        Ok(reader) => match reader.decode() {
            Ok(image) => image,
            Err(e) => {
                let _ = tx.send(LogMessage::Error(format!("Failed to decode image {}: {}", filename, e)));
                return;
            }
        },
        Err(e) => {
            let _ = tx.send(LogMessage::Error(format!("Failed to open file {}: {}", filename, e)));
            return;
        }
    };

    let sub_photos = isolate_and_rotate_bbox(&img, tx);

    let base_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("scan");
    let timestamp = chrono::Local::now().format("%Y%m%d%H%M%S").to_string();

    if sub_photos.is_empty() {
        let _ = tx.send(LogMessage::Error(format!("No photo contours detected in {}", filename)));
        return;
    }

    for (index, photo_img) in sub_photos.into_iter().enumerate() {
        let part_num = index + 1;

        let custom_name = pattern
            .replace("{name}", base_name)
            .replace("{index}", &part_num.to_string())
            .replace("{timestamp}", &timestamp);

        let (ext, img_format) = match format {
            OutputFormat::TiffUncompressed => ("tiff", image::ImageFormat::Tiff),
            OutputFormat::Jpeg => ("jpg", image::ImageFormat::Jpeg),
            OutputFormat::Png => ("png", image::ImageFormat::Png),
        };

        let out_filename = format!("{}.{}", custom_name, ext);
        let out_path = dest_dir.join(out_filename);

        if let Err(e) = photo_img.save_with_format(&out_path, img_format) {
            let _ = tx.send(LogMessage::Error(format!("Failed to save part {}: {}", part_num, e)));
        } else {
            let _ = tx.send(LogMessage::Success(format!("Saved part {}: {}", part_num, out_path.file_name().unwrap().to_string_lossy())));
        }
    }
}

/// Robust rotated bounding box extraction & rotation (Lightcraft / Light-room style orientation deskew + axis-aligned bounding box crop)
fn isolate_and_rotate_bbox(img: &DynamicImage, tx: &crossbeam_channel::Sender<LogMessage>) -> Vec<DynamicImage> {
    let (width, height) = img.dimensions();
    let rgb_img = img.to_rgb8();
    let total_area = (width as f64) * (height as f64);

    let corner_samples = [
        rgb_img.get_pixel(5, 5),
        rgb_img.get_pixel(width.saturating_sub(5), 5),
        rgb_img.get_pixel(5, height.saturating_sub(5)),
        rgb_img.get_pixel(width.saturating_sub(5), height.saturating_sub(5)),
    ];
    let avg_bg_luma: u32 = corner_samples.iter()
        .map(|p| (p[0] as u32 * 30 + p[1] as u32 * 59 + p[2] as u32 * 11) / 100)
        .sum::<u32>() / corner_samples.len() as u32;
    let is_light_bg = avg_bg_luma > 200;

    let mut gray_img = image::GrayImage::new(width, height);
    for (x, y, p) in rgb_img.enumerate_pixels() {
        let luma = (p[0] as u32 * 30 + p[1] as u32 * 59 + p[2] as u32 * 11) / 100;
        gray_img.put_pixel(x, y, image::Luma([luma as u8]));
    }

    let mut binary_img = image::GrayImage::new(width, height);
    for (x, y, p) in gray_img.enumerate_pixels() {
        let val = p[0];
        let is_fg = if is_light_bg { val < 215 } else { val > 40 };
        binary_img.put_pixel(x, y, image::Luma([if is_fg { 255 } else { 0 }]));
    }

    let contours = find_contours::<u32>(&binary_img);
    let _ = tx.send(LogMessage::Info(format!("Detected {} contours", contours.len())));

    let mut results = Vec::new();
    let mut sorted_contours: Vec<_> = contours.into_iter().collect();
    sorted_contours.sort_by(|a, b| {
        b.points.len().cmp(&a.points.len())
    });

    for contour in sorted_contours {
        let points = &contour.points;
        if points.len() < 30 {
            continue;
        }

        let mut min_x = width;
        let mut max_x = 0;
        let mut min_y = height;
        let mut max_y = 0;

        for pt in points {
            if pt.x < min_x { min_x = pt.x; }
            if pt.x > max_x { max_x = pt.x; }
            if pt.y < min_y { min_y = pt.y; }
            if pt.y > max_y { max_y = pt.y; }
        }

        let bw = max_x - min_x;
        let bh = max_y - min_y;
        let area = (bw * bh) as f64;

        if area < total_area * 0.02 || area > total_area * 0.95 {
            continue;
        }

        // Compute exact tilt angle via PCA covariance matrix of contour points
        let n = points.len() as f64;
        let mut sum_x = 0.0;
        let mut sum_y = 0.0;
        for pt in points {
            sum_x += pt.x as f64;
            sum_y += pt.y as f64;
        }
        let cx = sum_x / n;
        let cy = sum_y / n;

        let mut cov_xx = 0.0;
        let mut cov_yy = 0.0;
        let mut cov_xy = 0.0;
        for pt in points {
            let dx = pt.x as f64 - cx;
            let dy = pt.y as f64 - cy;
            cov_xx += dx * dx;
            cov_yy += dy * dy;
            cov_xy += dx * dy;
        }
        cov_xx /= n;
        cov_yy /= n;
        cov_xy /= n;

        let angle_rad = 0.5 * (2.0 * cov_xy).atan2(cov_xx - cov_yy);
        let mut angle_deg = angle_rad.to_degrees() as f32;

        if angle_deg > 45.0 {
            angle_deg -= 90.0;
        } else if angle_deg < -45.0 {
            angle_deg += 90.0;
        }

        // Add generous padding around the photo bounding box to guarantee full coverage
        let pad = 25u32;
        let c_min_x = min_x.saturating_sub(pad);
        let c_min_y = min_y.saturating_sub(pad);
        let c_max_x = std::cmp::min(max_x + pad, width);
        let c_max_y = std::cmp::min(max_y + pad, height);
        let c_w = c_max_x - c_min_x;
        let c_h = c_max_y - c_min_y;

        if c_w < 50 || c_h < 50 {
            continue;
        }

        let cropped = img.crop_imm(c_min_x, c_min_y, c_w, c_h);

        // Rotate by the exact deskew angle around center (with white background fill for any tiny corner gaps)
        let deskewed = if angle_deg.abs() > 0.3 && angle_deg.abs() < 45.0 {
            rotate_full_coverage(&cropped, -angle_deg)
        } else {
            cropped
        };

        // Strict deduplication check
        let (fw, fh) = deskewed.dimensions();
        let is_duplicate = results.iter().any(|existing: &DynamicImage| {
            let (ew, eh) = existing.dimensions();
            let size_diff = ((fw * fh) as i32 - (ew * eh) as i32).abs();
            let aspect_fw = fw as f32 / fh as f32;
            let aspect_ew = ew as f32 / eh as f32;
            size_diff < ((fw * fh) / 4) as i32 && (aspect_fw - aspect_ew).abs() < 0.25
        });

        if !is_duplicate {
            results.push(deskewed);
        }
    }

    if results.is_empty() {
        results.push(img.clone());
    }

    results
}

/// Rotates image around center with full coverage (no clipping or truncation)
fn rotate_full_coverage(img: &DynamicImage, angle_deg: f32) -> DynamicImage {
    let (w, h) = img.dimensions();
    let rad = angle_deg.to_radians();
    let cos_a = rad.cos().abs();
    let sin_a = rad.sin().abs();

    // Canvas size big enough to hold the entire rotated photo without clipping any edge
    let new_w = ((w as f32 * cos_a) + (h as f32 * sin_a)) as u32;
    let new_h = ((w as f32 * sin_a) + (h as f32 * cos_a)) as u32;

    let mut out = image::RgbImage::new(new_w, new_h);
    let cx = w as f32 / 2.0;
    let cy = h as f32 / 2.0;
    let ncx = new_w as f32 / 2.0;
    let ncy = new_h as f32 / 2.0;

    let rgb_src = img.to_rgb8();
    let bg_color = image::Rgb([255, 255, 255]);

    for y in 0..new_h {
        for x in 0..new_w {
            let dx = x as f32 - ncx;
            let dy = y as f32 - ncy;

            let src_x = (rad.cos() * dx + rad.sin() * dy + cx).round() as i32;
            let src_y = (-rad.sin() * dx + rad.cos() * dy + cy).round() as i32;

            if src_x >= 0 && src_x < w as i32 && src_y >= 0 && src_y < h as i32 {
                let p = rgb_src.get_pixel(src_x as u32, src_y as u32);
                out.put_pixel(x, y, *p);
            } else {
                out.put_pixel(x, y, bg_color);
            }
        }
    }

    // Now crop tightly to the non-white content bounds (ensuring 100% full coverage of the photo without outer background padding)
    let mut min_x = new_w;
    let mut max_x = 0;
    let mut min_y = new_h;
    let mut max_y = 0;

    for y in 0..new_h {
        for x in 0..new_w {
            let p = out.get_pixel(x, y);
            if p[0] < 250 || p[1] < 250 || p[2] < 250 {
                if x < min_x { min_x = x; }
                if x > max_x { max_x = x; }
                if y < min_y { min_y = y; }
                if y > max_y { max_y = y; }
            }
        }
    }

    if min_x < max_x && min_y < max_y {
        let pad = 2u32;
        let p_min_x = min_x.saturating_sub(pad);
        let p_min_y = min_y.saturating_sub(pad);
        let p_max_x = std::cmp::min(max_x + pad + 1, new_w);
        let p_max_y = std::cmp::min(max_y + pad + 1, new_h);
        let crop_w = p_max_x - p_min_x;
        let crop_h = p_max_y - p_min_y;

        let dyn_full = DynamicImage::ImageRgb8(out);
        return dyn_full.crop_imm(p_min_x, p_min_y, crop_w, crop_h);
    }

    DynamicImage::ImageRgb8(out)
}

impl eframe::App for ScanApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(msg) = self.log_receiver.try_recv() {
            self.push_log(msg);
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
                    } else {
                        if ui.button("▶ Start Process").clicked() {
                            self.start_monitoring();
                        }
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
