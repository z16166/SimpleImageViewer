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

//! GPU texture cache for decoded image previews (`egui` handles).

use eframe::egui;
use std::collections::HashMap;

use crate::loader::{PreviewStage, TexturePreviewBufferTag};

fn permute_usize_hashmap<T>(map: &mut HashMap<usize, T>, old_to_new: &[usize]) {
    let taken = std::mem::take(map);
    for (old_idx, value) in taken {
        if old_idx < old_to_new.len() {
            map.insert(old_to_new[old_idx], value);
        }
    }
}

struct CachedTexture {
    handle: egui::TextureHandle,
    /// Original image dimensions (may differ from texture size for tiled previews).
    original_res: (u32, u32),
    /// True when the index uses the tiled pyramid pipeline (PSB/EXR/large raster).
    needs_tile_manager: bool,
    buffer_tag: TexturePreviewBufferTag,
    stage: PreviewStage,
}

pub struct TextureCacheInsert {
    pub orig_w: u32,
    pub orig_h: u32,
    pub needs_tile_manager: bool,
    pub buffer_tag: TexturePreviewBufferTag,
    pub stage: PreviewStage,
    pub current_index: usize,
    pub total_count: usize,
}

pub struct TextureCache {
    entries: HashMap<usize, CachedTexture>,
    /// Cached keys for bounded eviction scans (len <= max_size + 1).
    cached_indices: Vec<usize>,
    /// `cached_indices` position per key for O(1) relocate/remove.
    cached_index_slot: HashMap<usize, usize>,
    /// `(current_index, total_count)` for which `evict_furthest_idx` was computed.
    evict_anchor: (usize, usize),
    /// Index with greatest circular distance from `evict_anchor`.
    evict_furthest_idx: Option<usize>,
    evict_furthest_dist: usize,
    max_size: usize,
    /// Cached texture names to avoid repeated `format!` allocation on the hot path.
    preview_names: HashMap<usize, String>,
}

fn circular_distance(current_index: usize, total_count: usize, idx: usize) -> usize {
    if total_count == 0 {
        (idx as isize - current_index as isize).unsigned_abs()
    } else {
        let forward = (idx + total_count - current_index) % total_count;
        let backward = (current_index + total_count - idx) % total_count;
        forward.min(backward)
    }
}

impl TextureCache {
    pub fn new(max_size: usize) -> Self {
        Self {
            entries: HashMap::new(),
            cached_indices: Vec::new(),
            cached_index_slot: HashMap::new(),
            evict_anchor: (0, 0),
            evict_furthest_idx: None,
            evict_furthest_dist: 0,
            max_size,
            preview_names: HashMap::new(),
        }
    }

    pub fn insert(
        &mut self,
        index: usize,
        handle: egui::TextureHandle,
        params: TextureCacheInsert,
    ) -> Option<usize> {
        let is_new_key = !self.entries.contains_key(&index);
        self.entries.insert(
            index,
            CachedTexture {
                handle,
                original_res: (params.orig_w, params.orig_h),
                needs_tile_manager: params.needs_tile_manager,
                buffer_tag: params.buffer_tag,
                stage: params.stage,
            },
        );
        if is_new_key {
            let pos = self.cached_indices.len();
            self.cached_indices.push(index);
            self.cached_index_slot.insert(index, pos);
        }
        self.refresh_evict_candidate(params.current_index, params.total_count, index);
        self.evict(params.current_index, params.total_count)
    }

    pub fn indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.entries.keys().copied()
    }

    pub fn get_original_res(&self, index: usize) -> Option<(u32, u32)> {
        self.entries.get(&index).map(|entry| entry.original_res)
    }

    pub fn set_original_res(&mut self, index: usize, orig_w: u32, orig_h: u32) {
        if let Some(entry) = self.entries.get_mut(&index) {
            entry.original_res = (orig_w, orig_h);
        }
    }

    pub fn remove(&mut self, index: usize) {
        self.entries.remove(&index);
        self.preview_names.remove(&index);
        self.drop_cached_index(index);
        if self.evict_furthest_idx == Some(index) {
            self.evict_furthest_idx = None;
        }
    }

    pub fn relocate(&mut self, from: usize, to: usize) {
        if from == to {
            return;
        }
        if let Some(entry) = self.entries.remove(&from) {
            self.entries.insert(to, entry);
        }
        if let Some(name) = self.preview_names.remove(&from) {
            self.preview_names.insert(to, name);
        }
        if let Some(pos) = self.cached_index_slot.remove(&from) {
            self.cached_indices[pos] = to;
            self.cached_index_slot.insert(to, pos);
        }
        self.evict_furthest_idx = None;
    }

    pub fn permute(&mut self, old_to_new: &[usize]) {
        permute_usize_hashmap(&mut self.entries, old_to_new);
        permute_usize_hashmap(&mut self.preview_names, old_to_new);
        for idx in &mut self.cached_indices {
            if *idx < old_to_new.len() {
                *idx = old_to_new[*idx];
            }
        }
        self.cached_index_slot.clear();
        for (pos, &idx) in self.cached_indices.iter().enumerate() {
            self.cached_index_slot.insert(idx, pos);
        }
        self.evict_furthest_idx = None;
    }

    pub fn get(&self, index: usize) -> Option<&egui::TextureHandle> {
        self.entries.get(&index).map(|entry| &entry.handle)
    }

    pub fn contains(&self, index: usize) -> bool {
        self.entries.contains_key(&index)
    }

    pub fn needs_tile_manager(&self, index: usize) -> bool {
        self.entries
            .get(&index)
            .is_some_and(|entry| entry.needs_tile_manager)
    }

    pub fn cached_buffer_tag(&self, index: usize) -> Option<TexturePreviewBufferTag> {
        self.entries.get(&index).map(|entry| entry.buffer_tag)
    }

    pub fn cached_preview_stage(&self, index: usize) -> Option<PreviewStage> {
        self.entries.get(&index).map(|entry| entry.stage)
    }

    pub fn satisfies_tiled_sdr_hq(&self, index: usize) -> bool {
        self.entries
            .get(&index)
            .is_some_and(|entry| entry.buffer_tag.satisfies_tiled_sdr_hq(entry.stage))
    }

    /// Longer side of the **uploaded** preview texture in pixels (not the full-image logical size).
    /// Used only to pick the larger GPU handle when promoting into an active tile manager.
    pub fn cached_preview_max_side(&self, index: usize) -> Option<u32> {
        self.entries.get(&index).map(|entry| {
            let s = entry.handle.resolution();
            s[0].max(s[1]) as u32
        })
    }

    pub fn get_or_create_preview_name(&mut self, index: usize) -> &str {
        self.preview_names
            .entry(index)
            .or_insert_with(|| format!("img_hq_preview_{index}"))
    }

    pub fn clear_all(&mut self) {
        self.entries.clear();
        self.cached_indices.clear();
        self.cached_index_slot.clear();
        self.preview_names.clear();
        self.evict_furthest_idx = None;
        self.evict_furthest_dist = 0;
    }

    fn drop_cached_index(&mut self, index: usize) {
        let Some(&pos) = self.cached_index_slot.get(&index) else {
            return;
        };
        let last_pos = self.cached_indices.len() - 1;
        if pos != last_pos {
            let swapped = self.cached_indices[last_pos];
            self.cached_indices[pos] = swapped;
            self.cached_index_slot.insert(swapped, pos);
        }
        self.cached_indices.pop();
        self.cached_index_slot.remove(&index);
    }

    fn consider_evict_candidate(&mut self, current_index: usize, total_count: usize, idx: usize) {
        let dist = circular_distance(current_index, total_count, idx);
        if self.evict_furthest_idx.is_none() || dist > self.evict_furthest_dist {
            self.evict_furthest_dist = dist;
            self.evict_furthest_idx = Some(idx);
        }
    }

    fn rebuild_evict_candidate(&mut self, current_index: usize, total_count: usize) {
        self.evict_anchor = (current_index, total_count);
        self.evict_furthest_idx = None;
        self.evict_furthest_dist = 0;
        for i in 0..self.cached_indices.len() {
            let idx = self.cached_indices[i];
            self.consider_evict_candidate(current_index, total_count, idx);
        }
    }

    fn refresh_evict_candidate(
        &mut self,
        current_index: usize,
        total_count: usize,
        inserted: usize,
    ) {
        if self.evict_anchor != (current_index, total_count) || self.evict_furthest_idx.is_none() {
            self.rebuild_evict_candidate(current_index, total_count);
        } else {
            self.consider_evict_candidate(current_index, total_count, inserted);
        }
    }

    fn evict(&mut self, current_index: usize, total_count: usize) -> Option<usize> {
        if self.entries.len() <= self.max_size {
            return None;
        }
        // Evict the texture with the greatest CIRCULAR distance from current_index.
        // In a 100-image list, index 99 is distance 1 from index 0 (wrapping around).
        let idx = self.evict_furthest_idx?;
        self.entries.remove(&idx);
        self.drop_cached_index(idx);
        self.rebuild_evict_candidate(current_index, total_count);
        Some(idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_texture_cache_relocate() {
        let ctx = egui::Context::default();
        let color_image = egui::ColorImage::from_rgba_unmultiplied([1, 1], &[0, 0, 0, 255]);
        let handle = ctx.load_texture("test_tex", color_image, egui::TextureOptions::LINEAR);

        let mut cache = TextureCache::new(5);
        cache.insert(
            3,
            handle,
            TextureCacheInsert {
                orig_w: 100,
                orig_h: 200,
                needs_tile_manager: true,
                buffer_tag: TexturePreviewBufferTag::TiledBootstrap,
                stage: PreviewStage::Initial,
                current_index: 3,
                total_count: 10,
            },
        );

        assert!(cache.contains(3));
        assert!(!cache.contains(7));
        assert_eq!(cache.get_original_res(3), Some((100, 200)));
        assert!(cache.needs_tile_manager(3));

        cache.relocate(3, 7);

        assert!(!cache.contains(3));
        assert!(cache.contains(7));
        assert_eq!(cache.get_original_res(7), Some((100, 200)));
        assert!(cache.needs_tile_manager(7));
    }

    #[test]
    fn texture_cache_evicts_furthest_circular_neighbor() {
        let ctx = egui::Context::default();
        let color_image = egui::ColorImage::from_rgba_unmultiplied([1, 1], &[0, 0, 0, 255]);
        let mut cache = TextureCache::new(2);
        let total = 10;
        let current = 0;

        for idx in [0usize, 1, 5] {
            let handle = ctx.load_texture(
                format!("tex_{idx}"),
                color_image.clone(),
                egui::TextureOptions::LINEAR,
            );
            if let Some(evicted) = cache.insert(
                idx,
                handle,
                TextureCacheInsert {
                    orig_w: 1,
                    orig_h: 1,
                    needs_tile_manager: false,
                    buffer_tag: TexturePreviewBufferTag::MainWindowSdr,
                    stage: PreviewStage::Refined,
                    current_index: current,
                    total_count: total,
                },
            ) {
                assert_eq!(
                    evicted, 5,
                    "index 5 is furthest from current 0 in a ring of 10"
                );
            }
        }

        assert!(cache.contains(0));
        assert!(cache.contains(1));
        assert!(!cache.contains(5));
    }

    #[test]
    fn texture_cache_wraparound_distance_prefers_nearby_over_wrapped() {
        let ctx = egui::Context::default();
        let color_image = egui::ColorImage::from_rgba_unmultiplied([1, 1], &[0, 0, 0, 255]);
        let mut cache = TextureCache::new(2);
        let total = 10;
        let current = 9;

        for idx in [9usize, 0, 4] {
            let handle = ctx.load_texture(
                format!("tex_{idx}"),
                color_image.clone(),
                egui::TextureOptions::LINEAR,
            );
            if let Some(evicted) = cache.insert(
                idx,
                handle,
                TextureCacheInsert {
                    orig_w: 1,
                    orig_h: 1,
                    needs_tile_manager: false,
                    buffer_tag: TexturePreviewBufferTag::MainWindowSdr,
                    stage: PreviewStage::Refined,
                    current_index: current,
                    total_count: total,
                },
            ) {
                assert_eq!(
                    evicted, 4,
                    "index 4 is distance 5 from 9; 0 and 9 are distance 1"
                );
            }
        }

        assert!(cache.contains(9));
        assert!(cache.contains(0));
        assert!(!cache.contains(4));
    }
}
