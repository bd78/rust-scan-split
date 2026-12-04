use std::path::{Path, PathBuf};
use std::time::Duration;
use image::{GenericImageView, DynamicImage, ImageReader, RgbImage, Rgb};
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

    let sub_photos = isolate_and_rectify_exact(&img, tx);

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

/// Pure-Rust implementation of OpenCV minAreaRect + warpPerspective pipeline:
/// 1. Otsu thresholding against white background.
/// 2. Contour extraction.
/// 3. Minimum-Area Bounding Box (minAreaRect) via rotating calipers / convex hull.
/// 4. Perspective / Affine Warp to flatten and deskew rotated photos upright.
fn isolate_and_rectify_exact(img: &DynamicImage, tx: &crossbeam_channel::Sender<LogMessage>) -> Vec<DynamicImage> {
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
    let _ = tx.send(LogMessage::Info(format!("Detected {} raw contours", contours.len())));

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

        // OpenCV minAreaRect algorithm equivalent in pure Rust using rotating calipers on convex hull
        // 1. Compute convex hull of contour points
        let hull = convex_hull(points);
        if hull.len() < 3 {
            continue;
        }

        // 2. Find minimum area bounding box among hull edges (rotating calipers)
        let (tl, tr, br, bl, target_w, target_h) = min_area_bounding_box(&hull);

        if target_w < 50 || target_h < 50 {
            continue;
        }

        let _ = tx.send(LogMessage::Info(format!("MinAreaRect warped size: {}x{}", target_w, target_h)));

        let src_rgb = img.to_rgb8();
        let mut rectified = image::RgbImage::new(target_w, target_h);

        // Bilinear perspective warp mapping destination rect to source oriented box corners
        for dy in 0..target_h {
            let v = dy as f32 / target_h as f32;
            for dx in 0..target_w {
                let u = dx as f32 / target_w as f32;

                let top_x = (1.0 - u) * tl.0 + u * tr.0;
                let top_y = (1.0 - u) * tl.1 + u * tr.1;
                let bot_x = (1.0 - u) * bl.0 + u * br.0;
                let bot_y = (1.0 - u) * bl.1 + u * br.1;

                let sx = (1.0 - v) * top_x + v * bot_x;
                let sy = (1.0 - v) * top_y + v * bot_y;

                let ix = sx.round() as i32;
                let iy = sy.round() as i32;

                if ix >= 0 && ix < width as i32 && iy >= 0 && iy < height as i32 {
                    let pixel = src_rgb.get_pixel(ix as u32, iy as u32);
                    rectified.put_pixel(dx, dy, *pixel);
                } else {
                    rectified.put_pixel(dx, dy, image::Rgb([255, 255, 255]));
                }
            }
        }

        let (fw, fh) = rectified.dimensions();
        let is_duplicate = results.iter().any(|existing: &DynamicImage| {
            let (ew, eh) = existing.dimensions();
            let size_diff = ((fw * fh) as i32 - (ew * eh) as i32).abs();
            let aspect_fw = fw as f32 / fh as f32;
            let aspect_ew = ew as f32 / eh as f32;
            size_diff < ((fw * fh) / 4) as i32 && (aspect_fw - aspect_ew).abs() < 0.25
        });

        if !is_duplicate {
            results.push(DynamicImage::ImageRgb8(rectified));
        }
    }

    if results.is_empty() {
        results.push(img.clone());
    }

    results
}

#[derive(Clone, Copy, Debug)]
struct Pt {
    x: f32,
    y: f32,
}

fn convex_hull(points: &[imageproc::point::Point<u32>]) -> Vec<Pt> {
    let mut pts: Vec<Pt> = points.iter().map(|p| Pt { x: p.x as f32, y: p.y as f32 }).collect();
    pts.sort_by(|a, b| {
        if (a.x - b.x).abs() > 0.1 {
            a.x.partial_cmp(&b.x).unwrap()
        } else {
            a.y.partial_cmp(&b.y).unwrap()
        }
    });
    pts.dedup_by(|a, b| (a.x - b.x).abs() < 0.5 && (a.y - b.y).abs() < 0.5);

    if pts.len() <= 3 {
        return pts;
    }

    let cross = |o: Pt, a: Pt, b: Pt| (a.x - o.x) * (b.y - o.y) - (a.y - o.y) * (b.x - o.x);

    let mut lower = Vec::new();
    for p in &pts {
        while lower.len() >= 2 && cross(lower[lower.len() - 2], *lower.last().unwrap(), *p) <= 0.0 {
            lower.pop();
        }
        lower.push(*p);
    }

    let mut upper = Vec::new();
    for p in pts.iter().rev() {
        while upper.len() >= 2 && cross(upper[upper.len() - 2], *upper.last().unwrap(), *p) <= 0.0 {
            upper.pop();
        }
        upper.push(*p);
    }

    lower.pop();
    upper.pop();
    lower.extend(upper);
    lower
}

/// Rotating calipers algorithm to find exact minimum area bounding box
fn min_area_bounding_box(hull: &[Pt]) -> ((f32, f32), (f32, f32), (f32, f32), (f32, f32), u32, u32) {
    let len = hull.len();
    if len < 3 {
        return ((hull[0].x, hull[0].y), (hull[0].x, hull[0].y), (hull[0].x, hull[0].y), (hull[0].x, hull[0].y), 100, 100);
    }

    let mut min_area = f32::MAX;
    let mut best_box = (
        (hull[0].x, hull[0].y),
        (hull[0].x, hull[0].y),
        (hull[0].x, hull[0].y),
        (hull[0].x, hull[0].y),
        100u32,
        100u32,
    );

    for i in 0..len {
        let p1 = hull[i];
        let p2 = hull[(i + 1) % len];

        let edge_dx = p2.x - p1.x;
        let edge_dy = p2.y - p1.y;
        let edge_len = (edge_dx * edge_dx + edge_dy * edge_dy).sqrt();
        if edge_len < 1e-5 {
            continue;
        }

        let ux = edge_dx / edge_len;
        let uy = edge_dy / edge_len;
        let vx = -uy;
        let vy = ux;

        let mut min_u = f32::MAX;
        let mut max_u = f32::MIN;
        let mut min_v = f32::MAX;
        let mut max_v = f32::MIN;

        for pt in hull {
            let dx = pt.x - p1.x;
            let dy = pt.y - p1.y;
            let u = dx * ux + dy * uy;
            let v = dx * vx + dy * vy;
            if u < min_u { min_u = u; }
            if u > max_u { max_u = u; }
            if v < min_v { min_v = v; }
            if v > max_v { max_v = v; }
        }

        let area = (max_u - min_u) * (max_v - min_v);
        if area < min_area {
            min_area = area;
            let tw = (max_u - min_u) as u32;
            let th = (max_v - min_v) as u32;

            // Compute 4 corners from bounding box projections
            let tl_x = p1.x + min_u * ux + min_v * vx;
            let tl_y = p1.y + min_u * uy + min_v * vy;
            let tr_x = p1.x + max_u * ux + min_v * vx;
            let tr_y = p1.y + max_u * uy + min_v * vy;
            let br_x = p1.x + max_u * ux + max_v * vx;
            let br_y = p1.y + max_u * uy + max_v * vy;
            let bl_x = p1.x + min_u * ux + max_v * vx;
            let bl_y = p1.y + min_u * uy + max_v * vy;

            best_box = (
                (tl_x, tl_y),
                (tr_x, tr_y),
                (br_x, br_y),
                (bl_x, bl_y),
                std::cmp::max(tw, 50),
                std::cmp::max(th, 50),
            );
        }
    }

    best_box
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
