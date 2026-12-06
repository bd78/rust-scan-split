//! Split a flatbed scan containing several tilted photos into upright, cropped photos.
//!
//! Pipeline: downscaled luma -> background-difference mask -> morphological open ->
//! top-level outer contours -> min-area rectangle (rough) -> each side re-measured to subpixel
//! precision on the full-resolution luma and fitted with a robust f64 line -> projective warp of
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
    /// Detection pixels trimmed off each edge so the soft, light rim of the paper edge does not
    /// survive (the edges themselves are fitted to subpixel precision). 4 = ~0.6 mm at 600 dpi.
    pub edge_trim: f32,
    /// Radius of the morphological open that removes dust and cuts thin bridges between prints.
    pub dust_radius: u8,
}

impl Default for SplitParams {
    fn default() -> Self {
        Self { detect_max_side: 2000, bg_delta: 10, min_area_pct: 1.0, edge_trim: 4.0, dust_radius: 2 }
    }
}

/// Four corners in full-resolution pixels: top-left, top-right, bottom-right, bottom-left.
type Corners = [(f32, f32); 4];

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
    let full = scan.to_luma8();
    let luma = imageops::resize(&full, dw, dh, imageops::FilterType::Triangle);
    // Background level = median of the outer frame, which is almost always bare scanner lid.
    let mut frame: Vec<u8> = luma
        .enumerate_pixels()
        .filter(|(x, y, _)| *x < 4 || *y < 4 || *x >= dw - 4 || *y >= dh - 4)
        .map(|(_, _, p)| p[0])
        .collect();
    frame.sort_unstable();
    let (bg, delta) = (frame[frame.len() / 2] as f64, params.bg_delta as f64);
    // > 0 means "photo": darker than a light lid or lighter than a dark lid by more than bg_delta.
    let photo_score = move |v: f64| if bg >= 128.0 { bg - delta - v } else { v - bg - delta };
    let mask = foreground_mask(&luma, photo_score, params.dust_radius.min(20));
    let min_area = params.min_area_pct / 100.0 * (luma.width() * luma.height()) as f32;
    let scale = scale as f64;

    let mut found: Vec<(Corners, f32, f32)> = find_contours::<i32>(&mask)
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
            // A detection pixel's centre is at (x + 0.5) * scale - 0.5 in full-res pixel-centre coordinates.
            let rough = corners.map(|(x, y)| ((x as f64 + 0.5) * scale - 0.5, (y as f64 + 0.5) * scale - 0.5));
            let c = refine_corners(&full, rough, photo_score, 3.0 * scale).unwrap_or(rough);
            let angle = (c[1].1 - c[0].1).atan2(c[1].0 - c[0].0).to_degrees() as f32;
            Some((c.map(|(x, y)| (x as f32, y as f32)), angle, fill))
        })
        .collect();
    sort_reading_order(&mut found);
    drop(full); // can be a third of the scan's size; not needed for the warp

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
            let image = rectify(src, corners, params.edge_trim.max(0.0) * scale as f32)?;
            Some(Photo { image, angle_deg, fill_ratio })
        })
        .collect()
}

/// Binary mask of "not scanner background", cleaned with morphology.
fn foreground_mask(luma: &GrayImage, photo_score: impl Fn(f64) -> f64, dust_radius: u8) -> GrayImage {
    let (w, h) = luma.dimensions();
    let mask = GrayImage::from_fn(w, h, |x, y| {
        let fg = photo_score(luma.get_pixel(x, y)[0] as f64) > 0.0;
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

type Line = ((f64, f64), (f64, f64)); // point on the line, unit direction

/// Refines the rough corners (TL, TR, BR, BL, full-res px) to subpixel precision: each side is
/// re-measured on the full-resolution luma, fitted with a straight line, and adjacent lines are
/// intersected. None (keep the rough corners) if no side could be measured or a fit went astray.
fn refine_corners(luma: &GrayImage, c: [(f64, f64); 4], photo_score: impl Fn(f64) -> f64, reach: f64) -> Option<[(f64, f64); 4]> {
    let centre = (c.iter().map(|p| p.0).sum::<f64>() / 4.0, c.iter().map(|p| p.1).sum::<f64>() / 4.0);
    let side = |i: usize| (c[i], c[(i + 1) % 4]);
    let longest = (0..4).map(|i| dist64(side(i).0, side(i).1)).fold(0.0, f64::max);
    // Rough angle error of a few tenths of a degree moves the ends of a long side by ~1% of its length.
    let r = reach + 0.01 * longest;
    let fits = [0, 1, 2, 3].map(|i| {
        let (a, b) = side(i);
        let len = dist64(a, b);
        let d = ((b.0 - a.0) / len, (b.1 - a.1) / len);
        // Outward normal: perpendicular to the side, pointing away from the centre.
        let n = if d.1 * (a.0 - centre.0) - d.0 * (a.1 - centre.1) > 0.0 { (d.1, -d.0) } else { (-d.1, d.0) };
        let samples = (len / 8.0).clamp(20.0, 1000.0) as usize;
        // Middle 80% only: the corners of a print are often rounded or dog-eared.
        let pts: Vec<(f64, f64)> = (0..samples)
            .filter_map(|k| {
                let t = 0.1 + 0.8 * k as f64 / (samples - 1) as f64;
                edge_crossing(luma, (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t), n, r, &photo_score)
            })
            .collect();
        fit_line(&pts)
    });
    // A side that cannot be measured (cut by the scan edge, touching another print) keeps its rough
    // position but takes the direction of the opposite side when that one was measured: prints are rectangles.
    let lines = [0, 1, 2, 3].map(|i| {
        let (a, b) = side(i);
        fits[i]
            .or(fits[(i + 2) % 4].map(|(_, e)| (a, e)))
            .unwrap_or((a, ((b.0 - a.0) / dist64(a, b), (b.1 - a.1) / dist64(a, b))))
    });
    if fits.iter().all(Option::is_none) {
        return None;
    }
    let mut out = c;
    for (i, corner) in out.iter_mut().enumerate() {
        let p = intersect(lines[(i + 3) % 4], lines[i])?;
        if dist64(p, c[i]) > 2.0 * r {
            return None; // a fit went astray; the rough rectangle is the safer choice
        }
        *corner = p;
    }
    Some(out)
}

/// Walks the profile from `p + r*n` (outside the photo) to `p - r*n` (inside) in half-pixel steps
/// and returns the subpixel point where it first enters the photo. None if it starts on something
/// else (a neighbouring print, the scan edge) or never enters within reach (light photo content).
fn edge_crossing(luma: &GrayImage, p: (f64, f64), n: (f64, f64), r: f64, photo_score: impl Fn(f64) -> f64) -> Option<(f64, f64)> {
    const STEP: f64 = 0.5;
    let score = |s: f64| photo_score(bilinear(luma, p.0 + n.0 * s, p.1 + n.1 * s));
    let mut prev = score(r);
    if prev > 0.0 {
        return None;
    }
    let mut s = r - STEP;
    while s > -r {
        let cur = score(s);
        // Two photo samples in a row, so a single noisy pixel in the lid is not taken for the edge.
        if cur > 0.0 && score(s - STEP) > 0.0 {
            // Linear interpolation of the threshold crossing (prev > 0 only after an isolated noisy sample).
            let at = s + STEP * cur / (cur - prev.min(0.0));
            return Some((p.0 + n.0 * at, p.1 + n.1 * at));
        }
        prev = cur;
        s -= STEP;
    }
    None
}

/// Robust straight-line fit: least median of squares over pairs of candidate points (tolerates up
/// to half outliers such as light photo content at the edge or dust), then total least squares on
/// the inliers for full precision.
fn fit_line(pts: &[(f64, f64)]) -> Option<Line> {
    if pts.len() < 8 {
        return None;
    }
    let resid = |(p, d): Line, q: (f64, f64)| ((q.0 - p.0) * d.1 - (q.1 - p.1) * d.0).abs();
    let cand: Vec<(f64, f64)> = pts.iter().copied().step_by((pts.len() / 40).max(1)).collect();
    let mut res = vec![0.0; pts.len()];
    let mut best: Option<(f64, Line)> = None;
    for (i, &a) in cand.iter().enumerate() {
        for &b in &cand[i + 1..] {
            let len = dist64(a, b);
            if len < 1.0 {
                continue;
            }
            let line = (a, ((b.0 - a.0) / len, (b.1 - a.1) / len));
            res.iter_mut().zip(pts).for_each(|(r, &q)| *r = resid(line, q));
            let med = *res.select_nth_unstable_by(pts.len() / 2, f64::total_cmp).1;
            if best.is_none_or(|(m, _)| med < m) {
                best = Some((med, line));
            }
        }
    }
    let (med, line) = best?;
    // 1.4826 * median = sigma for Gaussian residuals; keep everything within 2.5 sigma (at least 1 px).
    let inliers: Vec<(f64, f64)> = pts.iter().copied().filter(|&q| resid(line, q) <= (3.7 * med).max(1.0)).collect();
    if inliers.len() < 8 {
        return None;
    }
    let k = inliers.len() as f64;
    let (mx, my) = (inliers.iter().map(|p| p.0).sum::<f64>() / k, inliers.iter().map(|p| p.1).sum::<f64>() / k);
    let (sxx, syy, sxy) = inliers.iter().fold((0.0, 0.0, 0.0), |(xx, yy, xy), p| {
        let (dx, dy) = (p.0 - mx, p.1 - my);
        (xx + dx * dx, yy + dy * dy, xy + dx * dy)
    });
    let theta = 0.5 * (2.0 * sxy).atan2(sxx - syy); // principal axis of the inlier cloud
    let (sin, cos) = theta.sin_cos();
    Some(((mx, my), (cos, sin)))
}

/// Luma at a fractional position, pixel centres at integer coordinates (as in imageproc's warp).
fn bilinear(img: &GrayImage, x: f64, y: f64) -> f64 {
    let (w, h) = ((img.width() - 1) as f64, (img.height() - 1) as f64);
    let (x, y) = (x.clamp(0.0, w), y.clamp(0.0, h));
    let (x0, y0) = (x.floor(), y.floor());
    let (x1, y1, fx, fy) = ((x0 + 1.0).min(w), (y0 + 1.0).min(h), x - x0, y - y0);
    let px = |x: f64, y: f64| img.get_pixel(x as u32, y as u32)[0] as f64;
    (px(x0, y0) * (1.0 - fx) + px(x1, y0) * fx) * (1.0 - fy) + (px(x0, y1) * (1.0 - fx) + px(x1, y1) * fx) * fy
}

fn intersect((p, d): Line, (q, e): Line) -> Option<(f64, f64)> {
    let den = d.0 * e.1 - d.1 * e.0;
    if den.abs() < 1e-6 {
        return None;
    }
    let t = ((q.0 - p.0) * e.1 - (q.1 - p.1) * e.0) / den;
    Some((p.0 + t * d.0, p.1 + t * d.1))
}

fn dist64(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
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
fn sort_reading_order<T>(found: &mut [(Corners, T, T)]) {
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
            assert!((p.angle_deg - want_angle).abs() < 0.2, "angle {}", p.angle_deg);
            assert!(p.fill_ratio > 0.95);
            // No scanner-white fringe left on any edge.
            let rgb = p.image.to_rgb8();
            assert!(rgb.pixels().all(|px| px[0] < 200), "background leaked into crop");
        }
        assert!(photos[0].image.to_rgb8().get_pixel(10, 10)[0] == 120, "reading order: top photo first");
    }

    #[test]
    fn edges_are_fitted_to_subpixel_precision() {
        // Coarse detection (scale 4) so the rough rectangle alone is off by a fraction of a degree.
        let (cx, cy, deg) = (1500.0, 1600.0, 13.7_f32);
        let mut scan = image::RgbImage::from_pixel(3000, 3200, Rgb([252, 252, 252]));
        draw_rotated(&mut scan, cx, cy, 2400.0, 1600.0, deg, [120, 90, 60]);
        // A near-white strip (like sky) along a third of the top edge must not tilt the fit.
        let (s, c) = deg.to_radians().sin_cos();
        let (lx, ly) = (-300.0, -800.0 + 10.0);
        draw_rotated(&mut scan, cx + lx * c - ly * s, cy + lx * s + ly * c, 600.0, 20.0, deg, [250, 250, 230]);

        let params = SplitParams { detect_max_side: 800, edge_trim: 0.5, ..Default::default() };
        let photos = split_photos(&DynamicImage::ImageRgb8(scan), &params);
        assert_eq!(photos.len(), 1);
        // 0.02 deg is under 3 px of drift over an 8000 px edge.
        assert!((photos[0].angle_deg - deg).abs() < 0.02, "angle {}", photos[0].angle_deg);
        let rgb = photos[0].image.to_rgb8();
        assert!(rgb.pixels().all(|px| px[2] <= 240), "background leaked into crop");
    }

    #[test]
    fn photo_against_the_scan_edge_keeps_precise_other_sides() {
        // Pushed into the corner of the glass: two sides cannot be measured, the other two still can.
        let deg = 0.4_f32;
        let mut scan = image::RgbImage::from_pixel(3000, 3200, Rgb([252, 252, 252]));
        draw_rotated(&mut scan, 1190.0, 790.0, 2400.0, 1600.0, deg, [120, 90, 60]);
        let params = SplitParams { detect_max_side: 800, ..Default::default() };
        let photos = split_photos(&DynamicImage::ImageRgb8(scan), &params);
        assert_eq!(photos.len(), 1);
        assert!((photos[0].angle_deg - deg).abs() < 0.02, "angle {}", photos[0].angle_deg);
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
