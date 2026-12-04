//! Split a flatbed scan containing several tilted photos into upright, cropped photos.
//!
//! Pipeline: downscaled luma -> background-difference mask -> morphological open ->
//! top-level outer contours -> min-area rectangle (rotating calipers) -> projective warp of
//! the full-resolution scan with bilinear sampling.

use image::{DynamicImage, GrayImage, ImageBuffer, Luma, Pixel, Rgb, imageops};
use imageproc::contours::{BorderType, find_contours};
use imageproc::definitions::{Clamp, Image};
use imageproc::distance_transform::Norm;
use imageproc::geometric_transformations::{Interpolation, Projection, warp_into};
use imageproc::geometry::{contour_area, min_area_rect};
use imageproc::morphology::open;
use imageproc::point::Point;

/// Tuning knobs for [`split_photos`]. Defaults are tuned on 600 dpi scans of prints on a white lid.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SplitParams {
    /// Detection runs on a copy whose longest side is at most this many pixels (speed; the warp
    /// uses full resolution). Raise it if prints lying very close together get merged.
    pub detect_max_side: u32,
    /// Luma distance from the scanner background that counts as "photo". Lower it if very light
    /// photo edges are cut off; raise it if lid texture or shadows are detected as photos.
    pub bg_delta: u8,
    /// Regions whose rectangle covers less than this percentage of the scan are dust/noise.
    pub min_area_pct: f32,
    /// Detection pixels trimmed off each edge so no background fringe survives (corners are known
    /// to about one detection pixel, plus the blur of the paper edge). 4 = ~0.6 mm at 600 dpi.
    pub edge_trim: f32,
    /// Radius of the morphological open that removes dust and cuts thin bridges between prints.
    pub dust_radius: u8,
}

impl Default for SplitParams {
    fn default() -> Self {
        Self { detect_max_side: 2000, bg_delta: 10, min_area_pct: 1.0, edge_trim: 4.0, dust_radius: 2 }
    }
}

pub struct Photo {
    pub image: DynamicImage,
    /// Tilt that was removed, in degrees (positive = photo was rotated clockwise on the bed).
    pub angle_deg: f32,
    /// Contour area / rectangle area. ~1.0 for a clean print; low values mean an irregular
    /// shape, typically touching or overlapping photos that should be checked by hand.
    pub fill_ratio: f32,
}

/// Detects every photo on the scan and returns them deskewed, in reading order (top to bottom, then left to right).
pub fn split_photos(scan: &DynamicImage, params: &SplitParams) -> Vec<Photo> {
    let (w, h) = (scan.width(), scan.height());
    // Floor and cap guard against hand-edited config values (division by ~0, very slow morphology).
    let scale = (w.max(h) as f32 / params.detect_max_side.max(100) as f32).max(1.0);
    let (dw, dh) = ((w as f32 / scale).round() as u32, (h as f32 / scale).round() as u32);
    // Too small to hold a photo; also keeps the frame arithmetic in foreground_mask from underflowing.
    if dw < 16 || dh < 16 {
        return Vec::new();
    }
    let luma = imageops::resize(&scan.to_luma8(), dw, dh, imageops::FilterType::Triangle);
    let mask = foreground_mask(&luma, params.bg_delta, params.dust_radius.min(20));
    let min_area = params.min_area_pct / 100.0 * (luma.width() * luma.height()) as f32;

    let mut found: Vec<([(f32, f32); 4], f32, f32)> = find_contours::<i32>(&mask)
        .into_iter()
        // Only top-level outer borders: holes and blobs nested inside a photo are not photos.
        .filter(|c| c.parent.is_none() && c.border_type == BorderType::Outer && c.points.len() >= 4)
        .filter_map(|c| {
            let corners = upright_corners(min_area_rect(&c.points));
            let (top, side) = (dist(corners[0], corners[1]), dist(corners[1], corners[2]));
            if top * side < min_area {
                return None;
            }
            let fill = (contour_area(&c.points).abs() as f32 / (top * side)).min(1.0);
            let angle = (corners[1].1 - corners[0].1).atan2(corners[1].0 - corners[0].0).to_degrees();
            // Contour points are pixel centres of the detection image; map them to full-res coordinates.
            Some((corners.map(|(x, y)| ((x + 0.5) * scale, (y + 0.5) * scale)), angle, fill))
        })
        .collect();
    sort_reading_order(&mut found);

    // shortcut: layouts other than 8/16-bit RGB (gray, alpha, 16-bit gray) are flattened to 8-bit RGB; add arms if such scans appear.
    let converted;
    let src = match scan {
        DynamicImage::ImageRgb8(_) | DynamicImage::ImageRgb16(_) => scan,
        other => {
            converted = DynamicImage::ImageRgb8(other.to_rgb8()); // once, not per photo
            &converted
        }
    };
    found
        .into_iter()
        .filter_map(|(corners, angle_deg, fill_ratio)| {
            let image = rectify(src, corners, params.edge_trim.max(0.0) * scale)?;
            Some(Photo { image, angle_deg, fill_ratio })
        })
        .collect()
}

/// Binary mask of "not scanner background", cleaned with morphology.
fn foreground_mask(luma: &GrayImage, bg_delta: u8, dust_radius: u8) -> GrayImage {
    let (w, h) = luma.dimensions();
    // Background level = median of the outer frame, which is almost always bare scanner lid.
    let mut frame: Vec<u8> = luma
        .enumerate_pixels()
        .filter(|(x, y, _)| *x < 4 || *y < 4 || *x >= w - 4 || *y >= h - 4)
        .map(|(_, _, p)| p[0])
        .collect();
    frame.sort_unstable();
    let bg = frame[frame.len() / 2];

    let mask = GrayImage::from_fn(w, h, |x, y| {
        let v = luma.get_pixel(x, y)[0];
        // Dark photos on a light lid and light photos on a dark lid both work.
        let fg = if bg >= 128 { v < bg.saturating_sub(bg_delta) } else { v > bg.saturating_add(bg_delta) };
        let at_frame = x < 2 || y < 2 || x >= w - 2 || y >= h - 2; // scan-bed edge shadows
        Luma([if fg && !at_frame { 255 } else { 0 }])
    });
    // Open drops dust and cuts thin bridges between prints laid close together. No close: dents
    // from light patches on a photo's edge do not matter, the min-area rect is built on the convex hull.
    open(&mask, Norm::LInf, dust_radius)
}

/// Orders the min-area-rect corners as [top-left, top-right, bottom-right, bottom-left] of the
/// upright photo, i.e. the rotation that levels the edges with the smallest turn.
fn upright_corners(rect: [Point<i32>; 4]) -> [(f32, f32); 4] {
    let mut p = rect.map(|q| (q.x as f32, q.y as f32));
    let (cx, cy) = (p.iter().map(|q| q.0).sum::<f32>() / 4.0, p.iter().map(|q| q.1).sum::<f32>() / 4.0);
    // Ascending atan2 in y-down coordinates = clockwise on screen, so the top edge points +x.
    p.sort_by(|a, b| (a.1 - cy).atan2(a.0 - cx).total_cmp(&(b.1 - cy).atan2(b.0 - cx)));
    let len = |i: usize| dist(p[i], p[(i + 1) % 4]);
    let cos_x = |i: usize| (p[(i + 1) % 4].0 - p[i].0) / len(i).max(f32::EPSILON);
    let mut top = (0..4).max_by(|&a, &b| cos_x(a).total_cmp(&cos_x(b))).unwrap();
    // Within ~5 deg of 45 deg the neighbouring edge is an equally good "top"; prefer the longer
    // one (landscape) so the result does not flip on a 1 deg detection difference.
    let alt = [(top + 3) % 4, (top + 1) % 4].into_iter().max_by(|&a, &b| cos_x(a).total_cmp(&cos_x(b))).unwrap();
    if cos_x(top) - cos_x(alt) < 0.12 && len(alt) > len(top) {
        top = alt;
    }
    [p[top], p[(top + 1) % 4], p[(top + 2) % 4], p[(top + 3) % 4]]
}

/// Perspective-warps the quadrilateral `c` (TL, TR, BR, BL) of the full-res scan into an upright rectangle.
fn rectify(scan: &DynamicImage, c: [(f32, f32); 4], inset: f32) -> Option<DynamicImage> {
    let out_w = ((dist(c[0], c[1]) + dist(c[3], c[2])) / 2.0 - 2.0 * inset).round();
    let out_h = ((dist(c[0], c[3]) + dist(c[1], c[2])) / 2.0 - 2.0 * inset).round();
    if out_w < 16.0 || out_h < 16.0 {
        return None;
    }
    // Map the rectangle corners `inset` px outside the output so its fringe is cropped away.
    let (m, r, b) = (-inset, out_w + inset, out_h + inset);
    let proj = Projection::from_control_points(c, [(m, m), (r, m), (r, b), (m, b)])?;
    let (w, h) = (out_w as u32, out_h as u32);
    Some(match scan {
        // Keep 16-bit scans 16-bit for archival fidelity.
        DynamicImage::ImageRgb16(src) => DynamicImage::ImageRgb16(warp_to(src, &proj, w, h, Rgb([u16::MAX; 3]))),
        // split_photos has already converted every other layout to 8-bit RGB.
        _ => DynamicImage::ImageRgb8(warp_to(scan.as_rgb8()?, &proj, w, h, Rgb([u8::MAX; 3]))),
    })
}

fn warp_to<P>(src: &Image<P>, proj: &Projection, w: u32, h: u32, fill: P) -> Image<P>
where
    P: Pixel + Send + Sync,
    P::Subpixel: Into<f32> + Clamp<f32> + Send + Sync,
{
    let mut out = ImageBuffer::new(w, h);
    warp_into(src, proj, Interpolation::Bilinear, fill, &mut out);
    out
}

fn dist(a: (f32, f32), b: (f32, f32)) -> f32 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

/// Rows top to bottom, photos left to right within a row. A photo joins the current row when its
/// centre is less than half the row's first photo height below that photo's centre.
fn sort_reading_order<T>(found: &mut [([(f32, f32); 4], T, T)]) {
    let centre = |c: &[(f32, f32); 4]| (c.iter().map(|p| p.0).sum::<f32>() / 4.0, c.iter().map(|p| p.1).sum::<f32>() / 4.0);
    found.sort_by(|a, b| centre(&a.0).1.total_cmp(&centre(&b.0).1));
    let mut row = 0;
    for i in 1..=found.len() {
        let (first, half_h) = (&found[row].0, dist(found[row].0[0], found[row].0[3]) / 2.0);
        if i == found.len() || centre(&found[i].0).1 - centre(first).1 > half_h {
            found[row..i].sort_by(|a, b| centre(&a.0).0.total_cmp(&centre(&b.0).0));
            row = i;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use imageproc::drawing::draw_polygon_mut;

    /// Draws a w x h rectangle centred at (cx, cy), rotated by `deg` clockwise.
    fn draw_rotated(img: &mut image::RgbImage, cx: f32, cy: f32, w: f32, h: f32, deg: f32, col: [u8; 3]) {
        let (s, c) = deg.to_radians().sin_cos();
        let pts: Vec<Point<i32>> = [(-w, -h), (w, -h), (w, h), (-w, h)]
            .iter()
            .map(|(dx, dy)| {
                let (dx, dy) = (dx / 2.0, dy / 2.0);
                Point::new((cx + dx * c - dy * s).round() as i32, (cy + dx * s + dy * c).round() as i32)
            })
            .collect();
        draw_polygon_mut(img, &pts, Rgb(col));
    }

    #[test]
    fn splits_two_tilted_same_size_photos_and_ignores_dust() {
        let mut scan = image::RgbImage::from_pixel(1200, 1600, Rgb([252, 252, 252]));
        draw_rotated(&mut scan, 600.0, 400.0, 600.0, 400.0, 27.0, [120, 90, 60]);
        draw_rotated(&mut scan, 600.0, 1150.0, 600.0, 400.0, -33.0, [60, 90, 120]);
        draw_rotated(&mut scan, 100.0, 1550.0, 6.0, 6.0, 0.0, [0, 0, 0]); // dust speck

        let photos = split_photos(&DynamicImage::ImageRgb8(scan), &SplitParams::default());

        assert_eq!(photos.len(), 2, "same-size prints must not be merged or deduplicated");
        for (p, want_angle) in photos.iter().zip([27.0, -33.0]) {
            let (w, h) = (p.image.width() as f32, p.image.height() as f32);
            assert!((w - (600.0 - 2.0 * SplitParams::default().edge_trim)).abs() <= 8.0, "width {w}");
            assert!((h - (400.0 - 2.0 * SplitParams::default().edge_trim)).abs() <= 8.0, "height {h}");
            assert!((p.angle_deg - want_angle).abs() < 1.0, "angle {}", p.angle_deg);
            assert!(p.fill_ratio > 0.95);
            // No scanner-white fringe left on any edge.
            let rgb = p.image.to_rgb8();
            assert!(rgb.pixels().all(|px| px[0] < 200), "background leaked into crop");
        }
        assert!(photos[0].image.to_rgb8().get_pixel(10, 10)[0] == 120, "reading order: top photo first");
    }

    #[test]
    fn side_by_side_photos_are_numbered_left_to_right() {
        let mut scan = image::RgbImage::from_pixel(1600, 800, Rgb([255, 255, 255]));
        draw_rotated(&mut scan, 400.0, 420.0, 500.0, 350.0, 8.0, [200, 0, 0]); // left, slightly lower
        draw_rotated(&mut scan, 1150.0, 380.0, 500.0, 350.0, -6.0, [0, 0, 200]);
        let photos = split_photos(&DynamicImage::ImageRgb8(scan), &SplitParams::default());
        assert_eq!(photos.len(), 2);
        assert_eq!(photos[0].image.to_rgb8().get_pixel(10, 10)[0], 200, "left photo must come first");
    }

    #[test]
    fn tiny_and_empty_scans_return_nothing() {
        for (w, h) in [(0, 0), (1, 1), (3, 2)] {
            assert!(split_photos(&DynamicImage::new_rgb8(w, h), &SplitParams::default()).is_empty());
        }
    }

    #[test]
    fn rgba_scan_is_flattened_to_rgb8() {
        let mut scan = image::RgbImage::from_pixel(800, 800, Rgb([255, 255, 255]));
        draw_rotated(&mut scan, 250.0, 400.0, 300.0, 200.0, 10.0, [90, 90, 90]);
        draw_rotated(&mut scan, 600.0, 400.0, 300.0, 200.0, -10.0, [90, 90, 90]);
        let photos = split_photos(&DynamicImage::ImageRgb8(scan).into_rgba8().into(), &SplitParams::default());
        assert_eq!(photos.len(), 2);
        assert!(photos.iter().all(|p| matches!(p.image, DynamicImage::ImageRgb8(_))));
    }

    #[test]
    fn changed_parameters_change_the_result() {
        let mut scan = image::RgbImage::from_pixel(800, 800, Rgb([255, 255, 255]));
        draw_rotated(&mut scan, 400.0, 400.0, 400.0, 300.0, 5.0, [90, 90, 90]); // ~19% of the scan
        let scan = DynamicImage::ImageRgb8(scan);
        let split = |p: SplitParams| split_photos(&scan, &p);
        let d = SplitParams::default;

        let base = split(d())[0].image.width();
        assert!(split(SplitParams { min_area_pct: 50.0, ..d() }).is_empty(), "min_area_pct ignored");
        assert!(split(SplitParams { bg_delta: 200, ..d() }).is_empty(), "bg_delta ignored");
        assert!(split(SplitParams { edge_trim: 20.0, ..d() })[0].image.width() < base, "edge_trim ignored");
    }

    #[test]
    fn near_45_degrees_resolves_to_landscape() {
        let mut scan = image::RgbImage::from_pixel(1400, 1400, Rgb([255, 255, 255]));
        draw_rotated(&mut scan, 700.0, 700.0, 700.0, 450.0, 46.0, [80, 80, 80]);
        let photos = split_photos(&DynamicImage::ImageRgb8(scan), &SplitParams::default());
        assert_eq!(photos.len(), 1);
        assert!(photos[0].image.width() > photos[0].image.height());
    }

    #[test]
    fn dark_background_and_16_bit_are_supported() {
        let mut scan = image::RgbImage::from_pixel(800, 800, Rgb([5, 5, 5]));
        draw_rotated(&mut scan, 400.0, 400.0, 500.0, 300.0, -12.0, [200, 180, 160]);
        let scan16 = DynamicImage::ImageRgb8(scan).into_rgb16();
        let photos = split_photos(&DynamicImage::ImageRgb16(scan16), &SplitParams::default());
        assert_eq!(photos.len(), 1);
        assert!(matches!(photos[0].image, DynamicImage::ImageRgb16(_)));
    }
}
