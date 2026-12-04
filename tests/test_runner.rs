use image::{DynamicImage, ImageReader, imageops::FilterType};
use std::path::Path;

/// Pearson correlation of the two images' luma after shrinking both to the same small size.
/// Insensitive to brightness/contrast, which differ because the expected crops come from another scan pass.
fn thumb_correlation(a: &DynamicImage, b: &DynamicImage) -> f64 {
    let luma = |i: &DynamicImage| -> Vec<f64> {
        i.resize_exact(96, 64, FilterType::Triangle).to_luma8().pixels().map(|p| p[0] as f64).collect()
    };
    let (a, b) = (luma(a), luma(b));
    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
    let (ma, mb) = (mean(&a), mean(&b));
    let cov: f64 = a.iter().zip(&b).map(|(x, y)| (x - ma) * (y - mb)).sum();
    let var = |v: &[f64], m: f64| v.iter().map(|x| (x - m).powi(2)).sum::<f64>();
    cov / (var(&a, ma) * var(&b, mb)).sqrt()
}

/// Real scan regression: tests/source holds a 600 dpi scan with two tilted 6x4 prints,
/// tests/expected the scanner software's own crops of a separate pass of the same prints (top photo first). The data is git-ignored, so skip when absent.
#[test]
fn real_scan_matches_expected_crops() {
    let source = Path::new("tests/source/img20261203_18370504.tif");
    let expected = ["tests/expected/img20261203_18322761.tif", "tests/expected/img20261203_18322763.tif"];
    if !source.exists() || expected.iter().any(|p| !Path::new(p).exists()) {
        eprintln!("test scans not present, skipping");
        return;
    }

    let scan = ImageReader::open(source).unwrap().decode().unwrap();
    let photos = scan_split::split_photos(&scan, &scan_split::SplitParams::default());
    assert_eq!(photos.len(), 2, "expected exactly two photos");

    let out_dir = Path::new("tests/destination");
    std::fs::create_dir_all(out_dir).unwrap();
    for (i, (photo, exp_path)) in photos.iter().zip(expected).enumerate() {
        let exp = ImageReader::open(exp_path).unwrap().decode().unwrap();
        let (w, h) = (photo.image.width(), photo.image.height());
        let corr = thumb_correlation(&photo.image, &exp);
        println!(
            "photo {}: {w}x{h} (expected {}x{}), angle {:.2}, fill {:.3}, correlation {corr:.3}",
            i + 1, exp.width(), exp.height(), photo.angle_deg, photo.fill_ratio
        );
        photo.image.save(out_dir.join(format!("photo_{:02}.tiff", i + 1))).unwrap();

        // The scanner software trims ~1 mm more per side, so allow 3% in size; same orientation and content.
        assert!((w as f64 / exp.width() as f64 - 1.0).abs() < 0.03, "width {w} vs {}", exp.width());
        assert!((h as f64 / exp.height() as f64 - 1.0).abs() < 0.03, "height {h} vs {}", exp.height());
        assert!(corr > 0.9, "content differs from expected crop (correlation {corr:.3})");
        assert!(photo.fill_ratio > 0.95, "clean print should have high confidence");
    }
}
