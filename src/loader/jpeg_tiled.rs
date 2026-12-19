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

//! Disk-backed baseline JPEG tiles using libjpeg-turbo crop decode.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use memmap2::Mmap;
use parking_lot::Mutex;

use crate::constants::{JPEG_DISK_TILE_MAX_SIDE, JPEG_TILE_CACHE_BUDGET_BYTES, RGBA_CHANNELS};
use crate::hdr::ultra_hdr::display_to_physical_pixel;
use crate::loader::TiledImageSource;
use simple_image_viewer::simd_downsample::downsample_rgba8_box;

type TileKey = (u32, u32, u32, u32);
type TileCache = (
    HashMap<TileKey, Arc<Vec<u8>>>,
    crate::lru_order::LruOrder<TileKey>,
);

#[derive(Clone, Copy)]
struct PixelRect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

#[derive(Clone, Copy)]
struct OrientedJpeg {
    physical_width: u32,
    physical_height: u32,
    orientation: u16,
}

pub(crate) struct JpegTiledSource {
    path: PathBuf,
    mmap: Arc<Mmap>,
    physical_width: u32,
    physical_height: u32,
    display_width: u32,
    display_height: u32,
    orientation: u16,
    cache: Mutex<TileCache>,
    max_cached_tiles: usize,
}

pub(crate) fn jpeg_needs_disk_tiles(width: u32, height: u32, orientation: u16) -> bool {
    let (display_w, display_h) = oriented_dimensions(width, height, orientation);
    let Some(pixel_count) = (display_w as u64).checked_mul(display_h as u64) else {
        return true;
    };
    let tiled_limit = crate::tile_cache::get_tiled_threshold();
    pixel_count >= tiled_limit
        || display_w.max(display_h) > crate::constants::ABSOLUTE_MAX_TEXTURE_SIDE
        || pixel_count > crate::constants::MAX_STATIC_FULL_DECODE_PIXELS
}

pub(crate) fn open_jpeg_tiled_source(
    path: &Path,
    orientation: u16,
) -> Result<JpegTiledSource, String> {
    let (mmap, _) = crate::mmap_util::map_file(path)?;
    let coding = libjpeg_turbo::decode_jpeg_coding_info(&mmap)?;
    if coding.width == 0 || coding.height == 0 {
        return Err(format!(
            "JPEG dimensions {}x{} are zero",
            coding.width, coding.height
        ));
    }
    if coding.width > JPEG_DISK_TILE_MAX_SIDE || coding.height > JPEG_DISK_TILE_MAX_SIDE {
        return Err(format!(
            "JPEG dimensions {}x{} exceed maximum side {JPEG_DISK_TILE_MAX_SIDE}",
            coding.width, coding.height
        ));
    }
    if coding.progressive {
        return Err(
            "progressive JPEG is too large for full decode and tiled crop decode is unavailable"
                .to_string(),
        );
    }
    if coding.lossless {
        return Err(
            "lossless JPEG is too large for full decode and tiled crop decode is unavailable"
                .to_string(),
        );
    }

    let (display_width, display_height) =
        oriented_dimensions(coding.width, coding.height, orientation);
    let tile_bytes = crate::tile_cache::get_tile_size() as usize;
    let tile_bytes = tile_bytes
        .checked_mul(tile_bytes)
        .and_then(|pixels| pixels.checked_mul(RGBA_CHANNELS))
        .unwrap_or(JPEG_TILE_CACHE_BUDGET_BYTES);
    let max_cached_tiles = (JPEG_TILE_CACHE_BUDGET_BYTES / tile_bytes.max(1)).max(8);

    Ok(JpegTiledSource {
        path: path.to_path_buf(),
        mmap: Arc::new(mmap),
        physical_width: coding.width,
        physical_height: coding.height,
        display_width,
        display_height,
        orientation,
        cache: Mutex::new((HashMap::new(), crate::lru_order::LruOrder::default())),
        max_cached_tiles,
    })
}

impl JpegTiledSource {
    fn decode_display_tile(&self, x: u32, y: u32, w: u32, h: u32) -> Result<Vec<u8>, String> {
        if self.orientation <= 1 {
            return libjpeg_turbo::decode_rgba_rect(&self.mmap, x, y, w, h);
        }

        let display = PixelRect { x, y, w, h };
        let oriented = OrientedJpeg {
            physical_width: self.physical_width,
            physical_height: self.physical_height,
            orientation: self.orientation,
        };
        let physical_rect = physical_bbox_for_display_rect(display, oriented)?;
        let physical = libjpeg_turbo::decode_rgba_rect(
            &self.mmap,
            physical_rect.x,
            physical_rect.y,
            physical_rect.w,
            physical_rect.h,
        )?;
        remap_physical_crop_to_display_tile(&physical, physical_rect, display, oriented)
    }

    fn cached_tile(&self, x: u32, y: u32, w: u32, h: u32) -> Arc<Vec<u8>> {
        let key = (x, y, w, h);
        {
            let mut guard = self.cache.lock();
            if let Some(hit) = guard.0.get(&key).map(Arc::clone) {
                guard.1.touch(key);
                return hit;
            }
        }

        let decoded = match self.decode_display_tile(x, y, w, h) {
            Ok(pixels) => pixels,
            Err(err) => {
                log::error!(
                    "[{}] JPEG tile decode failed at {x},{y} {w}x{h}: {err}",
                    self.path.display()
                );
                zeroed_tile(w, h)
            }
        };
        let data = Arc::new(decoded);

        let mut guard = self.cache.lock();
        while guard.1.len() >= self.max_cached_tiles {
            if let Some(oldest) = guard.1.pop_oldest() {
                guard.0.remove(&oldest);
            } else {
                break;
            }
        }
        guard.0.insert(key, Arc::clone(&data));
        guard.1.touch(key);
        data
    }
}

impl TiledImageSource for JpegTiledSource {
    fn width(&self) -> u32 {
        self.display_width
    }

    fn height(&self) -> u32 {
        self.display_height
    }

    fn extract_tile(&self, x: u32, y: u32, w: u32, h: u32) -> Arc<Vec<u8>> {
        if w == 0 || h == 0 {
            return Arc::new(Vec::new());
        }
        let Some(end_x) = x.checked_add(w) else {
            return Arc::new(zeroed_tile(w, h));
        };
        let Some(end_y) = y.checked_add(h) else {
            return Arc::new(zeroed_tile(w, h));
        };
        if end_x > self.display_width || end_y > self.display_height {
            return Arc::new(zeroed_tile(w, h));
        }
        self.cached_tile(x, y, w, h)
    }

    fn generate_preview(&self, max_w: u32, max_h: u32) -> (u32, u32, Vec<u8>) {
        let max_side = max_w.max(max_h).max(1);
        let decoded = match libjpeg_turbo::decode_to_rgba_with_max_side(&self.mmap, max_side) {
            Ok(v) => v,
            Err(err) => {
                log::error!(
                    "[{}] JPEG tiled preview decode failed: {err}",
                    self.path.display()
                );
                return (0, 0, Vec::new());
            }
        };
        let (_orig_w, _orig_h, mut out_w, mut out_h, mut pixels) = decoded;
        if self.orientation > 1 {
            let (oriented_w, oriented_h, oriented_pixels) =
                crate::libtiff_loader::apply_orientation_buffer(
                    pixels,
                    out_w,
                    out_h,
                    self.orientation,
                );
            out_w = oriented_w;
            out_h = oriented_h;
            pixels = oriented_pixels;
        }
        if out_w <= max_w && out_h <= max_h {
            return (out_w, out_h, pixels);
        }
        let scale = (max_w as f64 / out_w as f64)
            .min(max_h as f64 / out_h as f64)
            .min(1.0);
        let preview_w = ((out_w as f64 * scale) as u32).max(1);
        let preview_h = ((out_h as f64 * scale) as u32).max(1);
        let preview = downsample_rgba8_box(&pixels, out_w, out_h, preview_w, preview_h);
        (preview_w, preview_h, preview)
    }

    fn full_pixels(&self) -> Option<Arc<Vec<u8>>> {
        None
    }
}

fn oriented_dimensions(width: u32, height: u32, orientation: u16) -> (u32, u32) {
    if (5..=8).contains(&orientation) {
        (height, width)
    } else {
        (width, height)
    }
}

fn physical_bbox_for_display_rect(
    display: PixelRect,
    oriented: OrientedJpeg,
) -> Result<PixelRect, String> {
    let corners = [
        (display.x, display.y),
        (display.x + display.w - 1, display.y),
        (display.x, display.y + display.h - 1),
        (display.x + display.w - 1, display.y + display.h - 1),
    ];
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0;
    let mut max_y = 0;
    for (dx, dy) in corners {
        let (px, py) = display_to_physical_pixel(
            dx,
            dy,
            oriented.physical_width,
            oriented.physical_height,
            oriented.orientation,
        );
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
    }
    let w = max_x
        .checked_sub(min_x)
        .and_then(|d| d.checked_add(1))
        .ok_or_else(|| "JPEG oriented tile bbox overflow".to_string())?;
    let h = max_y
        .checked_sub(min_y)
        .and_then(|d| d.checked_add(1))
        .ok_or_else(|| "JPEG oriented tile bbox overflow".to_string())?;
    Ok(PixelRect {
        x: min_x,
        y: min_y,
        w,
        h,
    })
}

fn remap_physical_crop_to_display_tile(
    physical: &[u8],
    physical_rect: PixelRect,
    display: PixelRect,
    oriented: OrientedJpeg,
) -> Result<Vec<u8>, String> {
    let expected = (display.w as usize)
        .checked_mul(display.h as usize)
        .and_then(|pixels| pixels.checked_mul(RGBA_CHANNELS))
        .ok_or_else(|| format!("JPEG display tile overflow: {}x{}", display.w, display.h))?;
    let physical_len = (physical_rect.w as usize)
        .checked_mul(physical_rect.h as usize)
        .and_then(|pixels| pixels.checked_mul(RGBA_CHANNELS))
        .ok_or_else(|| {
            format!(
                "JPEG physical crop overflow: {}x{}",
                physical_rect.w, physical_rect.h
            )
        })?;
    if physical.len() < physical_len {
        return Err("JPEG physical crop buffer is truncated".to_string());
    }

    let mut out = vec![0u8; expected];
    for row in 0..display.h {
        for col in 0..display.w {
            let (px, py) = display_to_physical_pixel(
                display.x + col,
                display.y + row,
                oriented.physical_width,
                oriented.physical_height,
                oriented.orientation,
            );
            let src_x = px.saturating_sub(physical_rect.x) as usize;
            let src_y = py.saturating_sub(physical_rect.y) as usize;
            let src = (src_y * physical_rect.w as usize + src_x) * RGBA_CHANNELS;
            let dst = (row as usize * display.w as usize + col as usize) * RGBA_CHANNELS;
            if src + RGBA_CHANNELS <= physical.len() && dst + RGBA_CHANNELS <= out.len() {
                out[dst..dst + RGBA_CHANNELS].copy_from_slice(&physical[src..src + RGBA_CHANNELS]);
            }
        }
    }
    Ok(out)
}

fn zeroed_tile(w: u32, h: u32) -> Vec<u8> {
    let len = (w as usize)
        .checked_mul(h as usize)
        .and_then(|pixels| pixels.checked_mul(RGBA_CHANNELS))
        .unwrap_or(0);
    vec![0u8; len]
}
