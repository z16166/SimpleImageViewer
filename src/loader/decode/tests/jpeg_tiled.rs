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

fn write_temp_jpeg(width: u32, height: u32) -> PathBuf {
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
    let path = std::env::temp_dir().join(format!(
        "siv_jpeg_tiled_{width}x{height}_{}.jpg",
        std::process::id()
    ));
    std::fs::write(&path, jpeg).expect("write temp JPEG");
    path
}

fn write_temp_bytes(name: &str, bytes: &[u8]) -> PathBuf {
    let path = std::env::temp_dir().join(format!("siv_{name}_{}.jpg", std::process::id()));
    std::fs::write(&path, bytes).expect("write temp JPEG bytes");
    path
}

/// 16x12 progressive JPEG generated for routing tests. SOF2 is present.
const PROGRESSIVE_16X12_JPEG: &[u8] = &[
    255, 216, 255, 224, 0, 16, 74, 70, 73, 70, 0, 1, 1, 0, 0, 1, 0, 1, 0, 0, 255, 219, 0, 67, 0, 3,
    2, 2, 3, 2, 2, 3, 3, 3, 3, 4, 3, 3, 4, 5, 8, 5, 5, 4, 4, 5, 10, 7, 7, 6, 8, 12, 10, 12, 12, 11,
    10, 11, 11, 13, 14, 18, 16, 13, 14, 17, 14, 11, 11, 16, 22, 16, 17, 19, 20, 21, 21, 21, 12, 15,
    23, 24, 22, 20, 24, 18, 20, 21, 20, 255, 219, 0, 67, 1, 3, 4, 4, 5, 4, 5, 9, 5, 5, 9, 20, 13,
    11, 13, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20,
    20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20,
    20, 20, 20, 20, 20, 20, 255, 194, 0, 17, 8, 0, 12, 0, 16, 3, 1, 34, 0, 2, 17, 1, 3, 17, 1, 255,
    196, 0, 21, 0, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 6, 7, 255, 196, 0, 21, 1, 1, 1,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 5, 255, 218, 0, 12, 3, 1, 0, 2, 16, 3, 16, 0, 0,
    1, 153, 179, 122, 206, 41, 63, 255, 196, 0, 23, 16, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 4, 0, 3, 5, 255, 218, 0, 8, 1, 1, 0, 1, 5, 2, 47, 14, 39, 14, 41, 51, 136, 76, 239, 255,
    196, 0, 24, 17, 0, 2, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 5, 6, 33, 255, 218, 0, 8,
    1, 3, 1, 1, 63, 1, 173, 207, 183, 15, 255, 196, 0, 23, 17, 0, 3, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 3, 4, 5, 255, 218, 0, 8, 1, 2, 1, 1, 63, 1, 179, 101, 135, 255, 196, 0, 22, 16,
    1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 49, 50, 255, 218, 0, 8, 1, 1, 0, 6, 63, 2,
    203, 40, 143, 255, 196, 0, 23, 16, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 33, 49,
    193, 255, 218, 0, 8, 1, 1, 0, 1, 63, 33, 200, 195, 132, 172, 47, 255, 218, 0, 12, 3, 1, 0, 2,
    0, 3, 0, 0, 0, 16, 7, 255, 196, 0, 21, 17, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 81,
    255, 218, 0, 8, 1, 3, 1, 1, 63, 16, 190, 255, 196, 0, 22, 17, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 33, 49, 255, 218, 0, 8, 1, 2, 1, 1, 63, 16, 118, 159, 255, 196, 0, 21, 16, 1,
    1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 32, 241, 255, 218, 0, 8, 1, 1, 0, 1, 63, 16, 156,
    25, 181, 255, 0, 255, 217,
];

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
    let path = write_temp_jpeg(32, 24);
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
    let path = write_temp_jpeg(40, 28);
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
fn progressive_jpeg_above_tiled_threshold_still_full_decodes_under_static_cap() {
    let _lock = lock_tiled_threshold_for_test();
    let _threshold = TiledThresholdOverride::set(1);
    let path = write_temp_bytes("progressive_16x12", PROGRESSIVE_16X12_JPEG);
    let image = load_jpeg(&path).unwrap_or_else(|err| panic!("load progressive JPEG: {err}"));
    let _ = std::fs::remove_file(&path);
    match image {
        ImageData::Static(img) => {
            assert_eq!((img.width, img.height), (16, 12));
        }
        ImageData::Tiled(src) => {
            assert_eq!((src.width(), src.height()), (16, 12));
            assert!(
                src.full_pixels().is_some(),
                "progressive JPEG under the static cap must stay on the full-decode path"
            );
        }
        other => panic!(
            "expected full-decoded progressive JPEG, got discriminant {:?}",
            std::mem::discriminant(&other)
        ),
    }
}

#[test]
fn progressive_jpeg_over_static_cap_returns_clear_error() {
    let coding = libjpeg_turbo::JpegCodingInfo {
        width: 20_000,
        height: 20_000,
        progressive: true,
        lossless: false,
    };
    assert!(crate::loader::jpeg_tiled::jpeg_needs_disk_tiles(
        coding.width,
        coding.height,
        1
    ));
    assert!(!crate::loader::jpeg_tiled::jpeg_should_open_disk_tiles(
        &coding, 1
    ));
    assert!(crate::loader::jpeg_tiled::jpeg_coding_exceeds_static_decode_cap(&coding));
}

#[test]
fn truncated_baseline_jpeg_above_tiled_threshold_fails_on_open() {
    let _lock = lock_tiled_threshold_for_test();
    let _threshold = TiledThresholdOverride::set(1);
    let path = write_temp_jpeg(32, 24);
    let mut bytes = std::fs::read(&path).expect("read temp JPEG");
    bytes.truncate(bytes.len() / 3);
    std::fs::write(&path, bytes).expect("truncate JPEG");
    let err = match load_jpeg(&path) {
        Err(err) => err,
        Ok(_) => panic!("expected truncated tiled JPEG to fail on open"),
    };
    let _ = std::fs::remove_file(&path);
    assert!(!err.is_empty(), "truncated JPEG must return a decode error");
}

#[test]
fn wide_baseline_jpeg_loads_disk_tiles_without_threshold_override() {
    let _lock = lock_tiled_threshold_for_test();
    let path = write_temp_jpeg(8200, 32);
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

/// 16x16 lossless JPEG (SOF3) from jpegsuite, CC0.
const LOSSLESS_16X16_JPEG: &[u8] = &[
    255, 216, 255, 224, 0, 16, 74, 70, 73, 70, 0, 1, 2, 0, 0, 1, 0, 1, 0, 0, 255, 195, 0, 11, 8, 0,
    16, 0, 16, 1, 1, 17, 0, 255, 196, 0, 22, 0, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    8, 7, 255, 218, 0, 8, 1, 1, 0, 1, 0, 0, 223, 192, 0, 1, 0, 11, 252, 1, 0, 47, 241, 0, 47, 240,
    32, 11, 252, 4, 1, 127, 132, 1, 127, 128, 32, 11, 252, 64, 23, 249, 0, 95, 232, 2, 255, 0, 32,
    11, 252, 128, 47, 241, 0, 95, 232, 2, 255, 0, 16, 5, 254, 128, 47, 240, 1, 0, 95, 232, 2, 255,
    0, 0, 16, 5, 254, 128, 47, 244, 1, 127, 130, 0, 191, 208, 5, 254, 64, 23, 250, 0, 191, 196, 1,
    127, 160, 11, 252, 64, 23, 249, 0, 11, 252, 128, 47, 240, 128, 47, 240, 16, 5, 254, 4, 0, 191,
    196, 0, 191, 192, 16, 0, 191, 192, 0, 1, 255, 217,
];

fn jpeg_with_sof_dimensions(bytes: &[u8], width: u16, height: u16) -> Vec<u8> {
    let mut out = bytes.to_vec();
    let mut i = 0;
    while i + 8 < out.len() {
        if out[i] == 0xFF
            && matches!(
                out[i + 1],
                0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB
            )
        {
            out[i + 5] = (height >> 8) as u8;
            out[i + 6] = height as u8;
            out[i + 7] = (width >> 8) as u8;
            out[i + 8] = width as u8;
            return out;
        }
        i += 1;
    }
    panic!("JPEG SOF marker not found");
}

#[test]
fn progressive_jpeg_over_static_cap_load_returns_clear_error() {
    let bytes = jpeg_with_sof_dimensions(PROGRESSIVE_16X12_JPEG, 20_000, 20_000);
    let path = write_temp_bytes("progressive_over_cap", &bytes);
    let err = match load_jpeg(&path) {
        Err(err) => err,
        Ok(_) => panic!("expected oversized progressive JPEG to fail"),
    };
    let _ = std::fs::remove_file(&path);
    assert!(
        err.contains("progressive JPEG is too large"),
        "unexpected error: {err}"
    );
}

#[test]
fn lossless_jpeg_above_tiled_threshold_stays_off_disk_tile_path() {
    let _lock = lock_tiled_threshold_for_test();
    let _threshold = TiledThresholdOverride::set(1);
    let coding = libjpeg_turbo::decode_jpeg_coding_info(LOSSLESS_16X16_JPEG)
        .expect("read lossless JPEG coding info");
    assert!(coding.lossless, "fixture must be lossless JPEG");
    assert!(!crate::loader::jpeg_tiled::jpeg_should_open_disk_tiles(
        &coding, 1
    ));
    let path = write_temp_bytes("lossless_16x16", LOSSLESS_16X16_JPEG);
    let loaded = load_jpeg(&path);
    let _ = std::fs::remove_file(&path);
    match loaded {
        Ok(ImageData::Static(img)) => {
            assert_eq!((img.width, img.height), (16, 16));
        }
        Ok(ImageData::Tiled(src)) => {
            assert_eq!((src.width(), src.height()), (16, 16));
            assert!(
                src.full_pixels().is_some(),
                "lossless JPEG under the static cap must stay on the full-decode path"
            );
        }
        Ok(other) => panic!(
            "expected full-decoded lossless JPEG, got discriminant {:?}",
            std::mem::discriminant(&other)
        ),
        Err(err) => {
            // The current TurboJPEG decode path reports this for lossless JPEG.
            // The regression this test guards is routing: under the static cap the
            // loader must stay on full decode and must not open disk tiles.
            assert!(
                !err.contains("tiled crop decode is unavailable"),
                "lossless JPEG under the static cap must not enter the disk-tile path: {err}"
            );
        }
    }
}

#[test]
fn lossless_jpeg_over_static_cap_load_returns_clear_error() {
    let bytes = jpeg_with_sof_dimensions(LOSSLESS_16X16_JPEG, 20_000, 20_000);
    let path = write_temp_bytes("lossless_over_cap", &bytes);
    let err = match load_jpeg(&path) {
        Err(err) => err,
        Ok(_) => panic!("expected oversized lossless JPEG to fail"),
    };
    let _ = std::fs::remove_file(&path);
    assert!(
        err.contains("lossless JPEG is too large"),
        "unexpected error: {err}"
    );
}

#[test]
fn disk_tiled_jpeg_extract_tile_checked_returns_pixels() {
    let _lock = lock_tiled_threshold_for_test();
    let _threshold = TiledThresholdOverride::set(1);
    let path = write_temp_jpeg(32, 24);
    let image = load_jpeg(&path).unwrap_or_else(|err| panic!("load tiled JPEG: {err}"));
    let _ = std::fs::remove_file(&path);
    let ImageData::Tiled(src) = image else {
        panic!("expected disk Tiled JPEG");
    };
    let tile = src
        .extract_tile_checked(3, 2, 8, 6)
        .unwrap_or_else(|err| panic!("checked tile decode: {err}"));
    assert_eq!(tile.len(), 8 * 6 * 4);
    assert!(tile.iter().any(|&b| b != 0));
}
