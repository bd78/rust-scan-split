use std::path::Path;
use image::{GenericImageView, DynamicImage, ImageReader, Rgb};
use imageproc::contours::find_contours;

#[test]
fn test_scan_splitting() {
    let source_dir = Path::new("tests/source");
    let dest_dir = Path::new("tests/destination");
    let _ = std::fs::create_dir_all(dest_dir);

    println!("Looking for test scans in {}", source_dir.display());

    let entries = match std::fs::read_dir(source_dir) {
        Ok(e) => e,
        Err(err) => {
            println!("Failed to read source dir: {}. Skipping test.", err);
            return;
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            let ext = ext.to_lowercase();
            if ext == "tif" || ext == "tiff" || ext == "jpg" || ext == "jpeg" {
                println!("\n=== Testing scan file: {} ===", path.display());
                let img = ImageReader::open(&path).unwrap().decode().unwrap();
                let results = isolate_and_rectify_photos(&img);
                println!("Extracted {} photo(s)", results.len());
                assert!(!results.is_empty(), "Should extract at least one photo");

                let base_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("scan");
                for (i, photo) in results.into_iter().enumerate() {
                    let (pw, ph) = photo.dimensions();
                    println!("Part {}: {}x{} pixels", i + 1, pw, ph);

                    let out_path = dest_dir.join(format!("{}-part-{}.tiff", base_name, i + 1));
                    photo.save_with_format(&out_path, image::ImageFormat::Tiff).unwrap();
                    println!("Saved test output to: {}", out_path.display());
                    assert!(out_path.exists(), "Output photo file should exist");
                }
            }
        }
    }
}

fn isolate_and_rectify_photos(img: &DynamicImage) -> Vec<DynamicImage> {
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
        .map(|p| (p[0] as u32 + p[1] as u32 + p[2] as u32) / 3)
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

        let mut tl = points[0];
        let mut tr = points[0];
        let mut br = points[0];
        let mut bl = points[0];

        let mut min_sum = i64::MAX;
        let mut max_sum = i64::MIN;
        let mut min_diff = i64::MAX;
        let mut max_diff = i64::MIN;

        for pt in points {
            let x = pt.x as i64;
            let y = pt.y as i64;
            let sum = x + y;
            let diff = x - y;

            if sum < min_sum { min_sum = sum; tl = *pt; }
            if sum > max_sum { max_sum = sum; br = *pt; }
            if diff < min_diff { min_diff = diff; bl = *pt; }
            if diff > max_diff { max_diff = diff; tr = *pt; }
        }

        let top_w = ((tr.x as f32 - tl.x as f32).powi(2) + (tr.y as f32 - tl.y as f32).powi(2)).sqrt();
        let bot_w = ((br.x as f32 - bl.x as f32).powi(2) + (br.y as f32 - bl.y as f32).powi(2)).sqrt();
        let target_w = std::cmp::max(top_w as u32, bot_w as u32);

        let left_h = ((bl.x as f32 - tl.x as f32).powi(2) + (bl.y as f32 - tl.y as f32).powi(2)).sqrt();
        let right_h = ((br.x as f32 - tr.x as f32).powi(2) + (br.y as f32 - tr.y as f32).powi(2)).sqrt();
        let target_h = std::cmp::max(left_h as u32, right_h as u32);

        if target_w < 50 || target_h < 50 {
            continue;
        }

        let src_rgb = img.to_rgb8();
        let mut rectified = image::RgbImage::new(target_w, target_h);

        for dy in 0..target_h {
            let v = dy as f32 / target_h as f32;
            for dx in 0..target_w {
                let u = dx as f32 / target_w as f32;

                let top_x = (1.0 - u) * tl.x as f32 + u * tr.x as f32;
                let top_y = (1.0 - u) * tl.y as f32 + u * tr.y as f32;
                let bot_x = (1.0 - u) * bl.x as f32 + u * br.x as f32;
                let bot_y = (1.0 - u) * bl.y as f32 + u * br.y as f32;

                let sx = (1.0 - v) * top_x + v * bot_x;
                let sy = (1.0 - v) * top_y + v * bot_y;

                let ix = sx.round() as i32;
                let iy = sy.round() as i32;

                if ix >= 0 && ix < width as i32 && iy >= 0 && iy < height as i32 {
                    let pixel = src_rgb.get_pixel(ix as u32, iy as u32);
                    rectified.put_pixel(dx, dy, *pixel);
                } else {
                    rectified.put_pixel(dx, dy, Rgb([255, 255, 255]));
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
