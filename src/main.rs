use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use chrono::Local;
use eframe::egui;
use notify::{Config, RecommendedWatcher, RecursiveMode, Watcher, Event, EventKind};
use crossbeam_channel::{unbounded, Sender, Receiver};
use image::{GenericImageView, DynamicImage, ImageReader};

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([550.0, 420.0])
            .with_min_inner_size([450.0, 350.0])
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
    source_dir: String,
    dest_dir: String,
    is_running: Arc<AtomicBool>,
    status_text: String,
    logs: Vec<LogMessage>,
    log_receiver: Receiver<LogMessage>,
    log_sender: Sender<LogMessage>,
    worker_handle: Option<thread::JoinHandle<()>>,
}

impl ScanApp {
    fn new() -> Self {
        let (log_sender, log_receiver) = unbounded();
        Self {
            source_dir: String::new(),
            dest_dir: String::new(),
            is_running: Arc::new(AtomicBool::new(false)),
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
        if self.source_dir.trim().is_empty() || self.dest_dir.trim().is_empty() {
            self.status_text = "Error: Source and Destination directories must be set.".to_string();
            return;
        }

        let src = PathBuf::from(&self.source_dir);
        let dst = PathBuf::from(&self.dest_dir);

        if !src.exists() || !dst.exists() {
            self.status_text = "Error: Source or Destination path does not exist.".to_string();
            return;
        }

        self.is_running.store(true, Ordering::SeqCst);
        self.status_text = "Running - Monitoring for scans...".to_string();
        self.push_log(LogMessage::Info(format!("Started monitoring: {}", src.display())));

        let is_running = Arc::clone(&self.is_running);
        let tx = self.log_sender.clone();
        let src_path = src.clone();
        let dst_path = dst.clone();

        let handle = thread::spawn(move || {
            let (watcher_tx, watcher_rx) = unbounded();

            let mut watcher: RecommendedWatcher = match RecommendedWatcher::new(
                move |res: Result<Event, notify::Error>| {
                    if let Ok(event) = res {
                        let _ = watcher_tx.send(event);
                    }
                },
                Config::default(),
            ) {
                Ok(w) => w,
                Err(e) => {
                    let _ = tx.send(LogMessage::Error(format!("Failed to create watcher: {}", e)));
                    return;
                }
            };

            if let Err(e) = watcher.watch(&src_path, RecursiveMode::NonRecursive) {
                let _ = tx.send(LogMessage::Error(format!("Failed to watch source dir: {}", e)));
                return;
            }

            // Also process any existing files already in source directory on startup
            if let Ok(entries) = std::fs::read_dir(&src_path) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if is_valid_image(&path) {
                        process_scan_file(&path, &dst_path, &tx);
                    }
                }
            }

            while is_running.load(Ordering::SeqCst) {
                crossbeam_channel::select! {
                    recv(watcher_rx) -> event_res => {
                        if let Ok(event) = event_res {
                            if matches!(event.kind, EventKind::Create(_)) {
                                for path in event.paths {
                                    thread::sleep(Duration::from_millis(500));
                                    if is_valid_image(&path) {
                                        process_scan_file(&path, &dst_path, &tx);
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
        self.is_running.store(false, Ordering::SeqCst);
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

fn process_scan_file(path: &Path, dest_dir: &Path, tx: &Sender<LogMessage>) {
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

    let sub_photos = isolate_photos(&img, tx);

    let base_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("scan");
    let timestamp = Local::now().format("%Y%m%d%H%M%S").to_string();

    if sub_photos.is_empty() {
        let _ = tx.send(LogMessage::Error(format!("No photos detected in {}", filename)));
        return;
    }

    for (index, photo_img) in sub_photos.into_iter().enumerate() {
        let part_num = index + 1;
        let out_filename = format!("{}-part-{}-{}.tiff", base_name, part_num, timestamp);
        let out_path = dest_dir.join(out_filename);

        // Save as uncompressed TIFF using the tiff crate or image crate with TiffFormat
        // image 0.25 supports ImageFormat::Tiff
        if let Err(e) = photo_img.save_with_format(&out_path, image::ImageFormat::Tiff) {
            let _ = tx.send(LogMessage::Error(format!("Failed to save TIFF part {}: {}", part_num, e)));
        } else {
            let _ = tx.send(LogMessage::Success(format!("Saved uncompressed TIFF part {}: {}", part_num, out_path.file_name().unwrap().to_string_lossy())));
        }
    }
}

fn isolate_photos(img: &DynamicImage, tx: &Sender<LogMessage>) -> Vec<DynamicImage> {
    let (width, height) = img.dimensions();
    let rgb_img = img.to_rgb8();
    let mut visited = vec![vec![false; height as usize]; width as usize];
    let mut rects = Vec::new();
    let step = 10;

    let sample_bg = rgb_img.get_pixel(5, 5);
    let is_light_bg = (sample_bg[0] as i32 + sample_bg[1] as i32 + sample_bg[2] as i32) / 3 > 200;

    for y in (0..height).step_by(step) {
        for x in (0..width).step_by(step) {
            let p = rgb_img.get_pixel(x, y);
            let is_bg = if is_light_bg {
                (p[0] as i32 + p[1] as i32 + p[2] as i32) / 3 > 215
            } else {
                (p[0] as i32 + p[1] as i32 + p[2] as i32) / 3 < 40
            };

            if !is_bg && !visited[x as usize][y as usize] {
                let mut min_x = x;
                let mut max_x = x;
                let mut min_y = y;
                let mut max_y = y;

                let mut queue = vec![(x, y)];
                visited[x as usize][y as usize] = true;
                let mut count = 0;

                while let Some((cx, cy)) = queue.pop() {
                    count += 1;
                    if cx < min_x { min_x = cx; }
                    if cx > max_x { max_x = cx; }
                    if cy < min_y { min_y = cy; }
                    if cy > max_y { max_y = cy; }

                    let neighbors = [
                        (cx.saturating_sub(step as u32), cy),
                        (std::cmp::min(cx + step as u32, width - 1), cy),
                        (cx, cy.saturating_sub(step as u32)),
                        (cx, std::cmp::min(cy + step as u32, height - 1)),
                    ];

                    for &(nx, ny) in &neighbors {
                        if !visited[nx as usize][ny as usize] {
                            let np = rgb_img.get_pixel(nx, ny);
                            let n_is_bg = if is_light_bg {
                                (np[0] as i32 + np[1] as i32 + np[2] as i32) / 3 > 215
                            } else {
                                (np[0] as i32 + np[1] as i32 + np[2] as i32) / 3 < 40
                            };
                            if !n_is_bg {
                                visited[nx as usize][ny as usize] = true;
                                queue.push((nx, ny));
                            }
                        }
                    }

                    if count > 50000 {
                        break;
                    }
                }

                let box_w = max_x - min_x;
                let box_h = max_y - min_y;
                if box_w > width / 20 && box_h > height / 20 {
                    let pad = 15;
                    let p_min_x = min_x.saturating_sub(pad);
                    let p_min_y = min_y.saturating_sub(pad);
                    let p_max_x = std::cmp::min(max_x + pad, width);
                    let p_max_y = std::cmp::min(max_y + pad, height);
                    rects.push((p_min_x, p_min_y, p_max_x - p_min_x, p_max_y - p_min_y));
                }
            }
        }
    }

    let _ = tx.send(LogMessage::Info(format!("Detected {} separate photo(s) in scan", rects.len())));

    if rects.is_empty() {
        return vec![img.clone()];
    }

    let mut results = Vec::new();
    for (rx, ry, rw, rh) in rects {
        let cropped = img.crop_imm(rx, ry, rw, rh);
        results.push(cropped);
    }

    results
}

impl eframe::App for ScanApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(msg) = self.log_receiver.try_recv() {
            self.push_log(msg);
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(8.0);
            ui.heading("Flatbed Scan Splitter");
            ui.label("Isolate individual photos from full flatbed scanner plates automatically.");
            ui.add_space(12.0);

            ui.horizontal(|ui| {
                ui.label("Source Directory:");
                ui.add_sized([ui.available_width() - 40.0, 24.0], egui::TextEdit::singleline(&mut self.source_dir));
                if ui.button("📂").clicked() {
                    if let Some(path) = rfd::FileDialog::new().pick_folder() {
                        self.source_dir = path.to_string_lossy().to_string();
                    }
                }
            });

            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.label("Destination Dir:");
                ui.add_sized([ui.available_width() - 40.0, 24.0], egui::TextEdit::singleline(&mut self.dest_dir));
                if ui.button("📂").clicked() {
                    if let Some(path) = rfd::FileDialog::new().pick_folder() {
                        self.dest_dir = path.to_string_lossy().to_string();
                    }
                }
            });

            ui.add_space(14.0);

            ui.horizontal(|ui| {
                let running = self.is_running.load(Ordering::SeqCst);
                if running {
                    if ui.button("⏹ Stop Process").clicked() {
                        self.stop_monitoring();
                    }
                } else {
                    if ui.button("▶ Start Process").clicked() {
                        self.start_monitoring();
                    }
                }

                ui.add_space(16.0);
                ui.label(format!("Status: {}", self.status_text));
            });

            ui.add_space(14.0);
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
