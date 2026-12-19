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

struct TileCache {
    tiles: HashMap<TileKey, Arc<Vec<u8>>>,
    lru: crate::lru_order::LruOrder<TileKey>,
    cached_bytes: usize,
}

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

pub(crate) fn jpeg_should_open_disk_tiles(
    coding: &libjpeg_turbo::JpegCodingInfo,
    orientation: u16,
) -> bool {
    // Crop decode is baseline/lossy only. Progressive and lossless JPEGs stay on the
    // full-decode path unless they exceed the static buffer cap.
    jpeg_needs_disk_tiles(coding.width, coding.height, orientation)
        && !coding.progressive
        && !coding.lossless
}

pub(crate) fn jpeg_coding_exceeds_static_decode_cap(
    coding: &libjpeg_turbo::JpegCodingInfo,
) -> bool {
    let Some(pixel_count) = (coding.width as u64).checked_mul(coding.height as u64) else {
        return true;
    };
    pixel_count > crate::constants::MAX_STATIC_FULL_DECODE_PIXELS
}

pub(crate) fn open_jpeg_tiled_source(
    path: &Path,
    mmap: Arc<Mmap>,
    orientation: u16,
) -> Result<JpegTiledSource, String> {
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
    let source = JpegTiledSource {
        path: path.to_path_buf(),
        mmap,
        physical_width: coding.width,
        physical_height: coding.height,
        display_width,
        display_height,
        orientation,
        cache: Mutex::new(TileCache {
            tiles: HashMap::new(),
            lru: crate::lru_order::LruOrder::default(),
            cached_bytes: 0,
        }),
    };
    let probe_w = display_width.min(JPEG_TILE_PROBE_SIDE);
    let probe_h = display_height.min(JPEG_TILE_PROBE_SIDE);
    source.decode_display_tile(0, 0, probe_w, probe_h)?;
    Ok(source)
}

/// Side length of the open-time crop probe. Large enough to cover one iMCU, small enough
/// to keep the extra decode cheap.
const JPEG_TILE_PROBE_SIDE: u32 = 16;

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

    fn cached_tile(&self, x: u32, y: u32, w: u32, h: u32) -> Result<Arc<Vec<u8>>, String> {
        let key = (x, y, w, h);
        {
            let mut guard = self.cache.lock();
            if let Some(hit) = guard.tiles.get(&key).map(Arc::clone) {
                guard.lru.touch(key);
                return Ok(hit);
            }
        }

        let decoded = match self.decode_display_tile(x, y, w, h) {
            Ok(pixels) => pixels,
            Err(err) => {
                log::error!(
                    "[{}] JPEG tile decode failed at {x},{y} {w}x{h}: {err}",
                    self.path.display()
                );
                return Err(err);
            }
        };
        let data = Arc::new(decoded);
        let inserted_bytes = data.len();

        let mut guard = self.cache.lock();
        if let Some(existing) = guard.tiles.get(&key).map(Arc::clone) {
            guard.lru.touch(key);
            return Ok(existing);
        }
        evict_tile_cache_to_budget(&mut guard, JPEG_TILE_CACHE_BUDGET_BYTES, inserted_bytes);
        guard.cached_bytes = guard.cached_bytes.saturating_add(inserted_bytes);
        guard.tiles.insert(key, Arc::clone(&data));
        guard.lru.touch(key);
        Ok(data)
    }
}

fn evict_tile_cache_to_budget(cache: &mut TileCache, budget: usize, incoming_bytes: usize) {
    while cache.cached_bytes.saturating_add(incoming_bytes) > budget {
        let Some(oldest) = cache.lru.pop_oldest() else {
            break;
        };
        if let Some(removed) = cache.tiles.remove(&oldest) {
            cache.cached_bytes = cache.cached_bytes.saturating_sub(removed.len());
        }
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
        match self.extract_tile_checked(x, y, w, h) {
            Ok(pixels) => pixels,
            Err(_) if w == 0 || h == 0 => Arc::new(Vec::new()),
            Err(_) => Arc::new(zeroed_tile(w, h)),
        }
    }

    fn extract_tile_checked(&self, x: u32, y: u32, w: u32, h: u32) -> Result<Arc<Vec<u8>>, String> {
        if w == 0 || h == 0 {
            return Ok(Arc::new(Vec::new()));
        }
        let Some(end_x) = x.checked_add(w) else {
            return Err(format!("JPEG tile overflow: x={x} w={w}"));
        };
        let Some(end_y) = y.checked_add(h) else {
            return Err(format!("JPEG tile overflow: y={y} h={h}"));
        };
        if end_x > self.display_width || end_y > self.display_height {
            return Err(format!(
                "JPEG tile {x},{y} {w}x{h} exceeds image {}x{}",
                self.display_width, self.display_height
            ));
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

#[cfg(test)]
mod tests {
    use super::{TileCache, evict_tile_cache_to_budget};
    use std::collections::HashMap;
    use std::sync::Arc;

    #[test]
    fn tile_cache_evicts_by_actual_bytes_not_open_time_tile_size() {
        let mut cache = TileCache {
            tiles: HashMap::new(),
            lru: crate::lru_order::LruOrder::default(),
            cached_bytes: 0,
        };
        let first = Arc::new(vec![1u8; 8]);
        cache.tiles.insert((0, 0, 1, 1), Arc::clone(&first));
        cache.lru.touch((0, 0, 1, 1));
        cache.cached_bytes = 8;

        evict_tile_cache_to_budget(&mut cache, 10, 8);
        assert!(cache.tiles.is_empty());
        assert_eq!(cache.cached_bytes, 0);
    }
}
