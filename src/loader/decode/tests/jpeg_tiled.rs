// Simple Image Viewer - A high-performance, cross-platform image viewer
// Copyright (C) 2024-2026 Simple Image Viewer Contributors
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <https://www.gnu.org/licenses/>.

//! JPEG crop decode and disk-tiled loader routing.

use std::path::PathBuf;

use super::support::{TiledThresholdOverride, lock_tiled_threshold_for_test};
use crate::loader::ImageData;
use crate::loader::decode::jpeg::load_jpeg;

fn write_temp_jpeg(width: u32, height: u32, progressive_sof: bool) -> PathBuf {
    let mut rgb = image::RgbImage::new(width, height);
    for (x, y, pixel) in rgb.enumerate_pixels_mut() {
        *pixel = image::Rgb([
            ((x * 255) / width.max(1)) as u8,
            ((y * 255) / height.max(1)) as u8,
            96,
        ]);
    }
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
        .encode_image(&rgb)
        .expect("encode baseline test JPEG");
    if progressive_sof {
        mark_jpeg_progressive(&mut jpeg);
    }
    let path = std::env::temp_dir().join(format!(
        "siv_jpeg_tiled_{width}x{height}_{}_{}.jpg",
        progressive_sof as u8,
        std::process::id()
    ));
    std::fs::write(&path, jpeg).expect("write temp JPEG");
    path
}

fn mark_jpeg_progressive(jpeg: &mut [u8]) {
    let mut i = 0usize;
    while i + 1 < jpeg.len() {
        if jpeg[i] == 0xFF && jpeg[i + 1] == 0xC0 {
            jpeg[i + 1] = 0xC2;
            return;
        }
        i += 1;
    }
    panic!("baseline JPEG SOF0 marker not found");
}

#[test]
fn jpeg_crop_decode_matches_full_decode() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/screenshot.jpg");
    if !path.is_file() {
        eprintln!("skip; missing {}", path.display());
        return;
    }
    let bytes = std::fs::read(&path).expect("read fixture JPEG");
    let (w, h, full) = libjpeg_turbo::decode_to_rgba(&bytes).expect("full JPEG decode");
    let x = 7;
    let y = 5;
    let tw = 19;
    let th = 13;
    assert!(x + tw <= w && y + th <= h);
    let crop = libjpeg_turbo::decode_rgba_rect(&bytes, x, y, tw, th).expect("crop decode");
    assert_eq!(crop.len(), tw as usize * th as usize * 4);
    for row in 0..th as usize {
        let src = ((y as usize + row) * w as usize + x as usize) * 4;
        let dst = row * tw as usize * 4;
        assert_eq!(
            &crop[dst..dst + tw as usize * 4],
            &full[src..src + tw as usize * 4],
            "crop row {row} must match full decode"
        );
    }
}

#[test]
fn baseline_jpeg_above_tiled_threshold_loads_disk_tiles() {
    let _lock = lock_tiled_threshold_for_test();
    let _threshold = TiledThresholdOverride::set(1);
    let path = write_temp_jpeg(32, 24, false);
    let image = load_jpeg(&path).unwrap_or_else(|err| panic!("load tiled JPEG: {err}"));
    let _ = std::fs::remove_file(&path);
    match image {
        ImageData::Tiled(src) => {
            assert_eq!((src.width(), src.height()), (32, 24));
            assert!(
                src.full_pixels().is_none(),
                "disk tiled JPEG must not materialize full pixels"
            );
            let tile = src.extract_tile(3, 2, 8, 6);
            assert_eq!(tile.len(), 8 * 6 * 4);
            assert!(
                tile.iter().any(|&b| b != 0),
                "tiled JPEG crop must return visible pixels"
            );
        }
        other => panic!(
            "expected disk Tiled JPEG, got discriminant {:?}",
            std::mem::discriminant(&other)
        ),
    }
}

#[test]
fn jpeg_disk_tile_pixels_match_full_decode() {
    let _lock = lock_tiled_threshold_for_test();
    let _threshold = TiledThresholdOverride::set(1);
    let path = write_temp_jpeg(40, 28, false);
    let bytes = std::fs::read(&path).expect("read temp JPEG");
    let (w, h, full) = libjpeg_turbo::decode_to_rgba(&bytes).expect("full JPEG decode");
    let image = load_jpeg(&path).unwrap_or_else(|err| panic!("load tiled JPEG: {err}"));
    let _ = std::fs::remove_file(&path);
    let ImageData::Tiled(src) = image else {
        panic!("expected disk Tiled JPEG");
    };
    let x = 5;
    let y = 4;
    let tw = 11;
    let th = 9;
    let tile = src.extract_tile(x, y, tw, th);
    assert_eq!(tile.len(), tw as usize * th as usize * 4);
    for row in 0..th as usize {
        let src_off = ((y as usize + row) * w as usize + x as usize) * 4;
        let dst_off = row * tw as usize * 4;
        assert_eq!(
            &tile[dst_off..dst_off + tw as usize * 4],
            &full[src_off..src_off + tw as usize * 4],
            "tile row {row} must match full decode"
        );
    }
    let _ = h;
}

#[test]
fn progressive_jpeg_above_tiled_threshold_returns_clear_error() {
    let _lock = lock_tiled_threshold_for_test();
    let _threshold = TiledThresholdOverride::set(1);
    let path = write_temp_jpeg(16, 12, true);
    let err = match load_jpeg(&path) {
        Err(err) => err,
        Ok(_) => panic!("expected progressive oversized JPEG to fail"),
    };
    let _ = std::fs::remove_file(&path);
    assert!(err.contains("progressive JPEG"), "unexpected error: {err}");
}

#[test]
fn wide_baseline_jpeg_loads_disk_tiles_without_threshold_override() {
    let _lock = lock_tiled_threshold_for_test();
    let path = write_temp_jpeg(8200, 32, false);
    let image = load_jpeg(&path).unwrap_or_else(|err| panic!("load wide JPEG: {err}"));
    let bytes = std::fs::read(&path).expect("read wide JPEG");
    let _ = std::fs::remove_file(&path);
    let ImageData::Tiled(src) = image else {
        panic!("expected disk Tiled JPEG for side > 8192");
    };
    assert_eq!((src.width(), src.height()), (8200, 32));
    assert!(src.full_pixels().is_none());
    let tile = src.extract_tile(8188, 4, 12, 8);
    let crop = libjpeg_turbo::decode_rgba_rect(&bytes, 8188, 4, 12, 8).expect("crop wide JPEG");
    assert_eq!(tile.as_slice(), crop.as_slice());
}

#[test]
fn issue195_orion_dimensions_need_disk_tiles() {
    assert!(crate::loader::jpeg_tiled::jpeg_needs_disk_tiles(
        55320, 57844, 1
    ));
    assert!(crate::constants::validate_static_decode_dimensions(55320, 57844).is_err());
}
