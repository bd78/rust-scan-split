use std::path::Path;
use image::{GenericImageView, DynamicImage, ImageReader, RgbImage, Rgb};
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
                println!("Testing scan file: {}", path.display());
                let img = ImageReader::open(&path).unwrap().decode().unwrap();
                let sub_photos = isolate_and_rotate_photos(&img);
                println!("Extracted {} photo(s)", sub_photos.len());
                assert!(!sub_photos.is_empty(), "Should extract at least one photo");

                let base_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("scan");
                for (i, photo) in sub_photos.into_iter().enumerate() {
                    let out_path = dest_dir.join(format!("{}-part-{}.tiff", base_name, i + 1));
                    photo.save_with_format(&out_path, image::ImageFormat::Tiff).unwrap();
                    println!("Saved test output to: {}", out_path.display());
                    assert!(out_path.exists(), "Output photo file should exist");
                }
            }
        }
    }
}

fn isolate_and_rotate_photos(img: &DynamicImage) -> Vec<DynamicImage> {
    let (width, height) = img.dimensions();
    let rgb_img = img.to_rgb8();
    let total_area = (width as f64) * (height as f64);

    let mut gray_img = image::GrayImage::new(width, height);
    for (x, y, p) in rgb_img.enumerate_pixels() {
        let luma = (p[0] as u32 * 30 + p[1] as u32 * 59 + p[2] as u32 * 11) / 100;
        gray_img.put_pixel(x, y, image::Luma([luma as u8]));
    }

    let sample_bg = rgb_img.get_pixel(5, 5);
    let is_light_bg = (sample_bg[0] as u32 + sample_bg[1] as u32 + sample_bg[2] as u32) / 3 > 200;

    let mut binary_img = image::GrayImage::new(width, height);
    for (x, y, p) in gray_img.enumerate_pixels() {
        let val = p[0];
        let is_fg = if is_light_bg {
            val < 215
        } else {
            val > 40
        };
        binary_img.put_pixel(x, y, image::Luma([if is_fg { 255 } else { 0 }]));
    }

    let contours = find_contours::<u32>(&binary_img);
    let mut results = Vec::new();

    for contour in contours {
        let points = &contour.points;
        if points.len() < 10 {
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

        let mut sum_x = 0.0;
        let mut sum_y = 0.0;
        let n = points.len() as f64;
        for pt in points {
            sum_x += pt.x as f64;
            sum_y += pt.y as f64;
        }
        let mean_x = sum_x / n;
        let mean_y = sum_y / n;

        let mut cov_xx = 0.0;
        let mut cov_yy = 0.0;
        let mut cov_xy = 0.0;
        for pt in points {
            let dx = pt.x as f64 - mean_x;
            let dy = pt.y as f64 - mean_y;
            cov_xx += dx * dx;
            cov_yy += dy * dy;
            cov_xy += dx * dy;
        }
        cov_xx /= n;
        cov_yy /= n;
        cov_xy /= n;

        let angle_rad = 0.5 * (2.0 * cov_xy).atan2(cov_xx - cov_yy);
        let angle_deg = angle_rad.to_degrees() as f32;

        let pad = 10;
        let crop_x = min_x.saturating_sub(pad);
        let crop_y = min_y.saturating_sub(pad);
        let crop_w = std::cmp::min(bw + pad * 2, width - crop_x);
        let crop_h = std::cmp::min(bh + pad * 2, height - crop_y);

        if crop_w < 50 || crop_h < 50 {
            continue;
        }

        let cropped = img.crop_imm(crop_x, crop_y, crop_w, crop_h);

        let final_photo = if angle_deg.abs() > 0.5 && angle_deg.abs() < 45.0 {
            rotate_image(&cropped, -angle_deg)
        } else {
            cropped
        };

        results.push(final_photo);
    }

    if results.is_empty() {
        return vec![img.clone()];
    }

    results
}

fn rotate_image(img: &DynamicImage, angle_deg: f32) -> DynamicImage {
    let (w, h) = img.dimensions();
    let rad = angle_deg.to_radians();
    let cos_a = rad.cos();
    let sin_a = rad.sin();

    let new_w = ((w as f32 * cos_a.abs()) + (h as f32 * sin_a.abs())) as u32;
    let new_h = ((w as f32 * sin_a.abs()) + (h as f32 * cos_a.abs())) as u32;

    let mut out = RgbImage::new(new_w, new_h);
    let cx = w as f32 / 2.0;
    let cy = h as f32 / 2.0;
    let ncx = new_w as f32 / 2.0;
    let ncy = new_h as f32 / 2.0;

    let rgb_src = img.to_rgb8();
    let bg_color = Rgb([255, 255, 255]);

    for y in 0..new_h {
        for x in 0..new_w {
            let dx = x as f32 - ncx;
            let dy = y as f32 - ncy;

            let src_x = (cos_a * dx + sin_a * dy + cx).round() as i32;
            let src_y = (-sin_a * dx + cos_a * dy + cy).round() as i32;

            if src_x >= 0 && src_x < w as i32 && src_y >= 0 && src_y < h as i32 {
                let p = rgb_src.get_pixel(src_x as u32, src_y as u32);
                out.put_pixel(x, y, *p);
            } else {
                out.put_pixel(x, y, bg_color);
            }
        }
    }

    DynamicImage::ImageRgb8(out)
}
