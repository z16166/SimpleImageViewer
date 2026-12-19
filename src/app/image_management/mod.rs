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

use crate::app::MAX_CONCURRENT_DECODER_LOADS;
use crate::app::{
    AnimationPlayback, FileOpResult, ImageViewerApp, PendingAnimUpload, TransitionStyle,
};
use crate::loader::{
    DecodedImage, ImageData, LoadResult, LoaderOutput, PixelPlaneKind, PreviewPlane, PreviewResult,
    RenderShape as LoadedRenderShape, TileResult, source_key_for_path,
};
use crate::scanner::{self, ScanMessage};
use crate::tile_cache::TileManager;
use eframe::egui::{self, ColorImage, TextureOptions, Vec2};
use rand::seq::SliceRandom;
use rust_i18n::t;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod cache_eviction;
mod directory;
mod display_mode;
mod hdr_state;
mod image_install;
mod loader_results;
mod navigation;
mod prefetch_resource_index;
mod prefetch_retention;
mod preload;
mod preview;
mod result_gate;

#[cfg(test)]
fn has_startup_target(
    initial_image: Option<&PathBuf>,
    resume_last_image: bool,
    last_viewed_image: Option<&PathBuf>,
) -> bool {
    initial_image.is_some() || (resume_last_image && last_viewed_image.is_some())
}

fn preserve_current_tile_manager_for_navigation(
    app: &mut ImageViewerApp,
    current_index: usize,
    target_index: usize,
) {
    if current_index != target_index
        && let Some(tm) = app.tile_manager.take()
    {
        app.insert_prefetched_tiles_tracked(current_index, tm);
    }
}

fn should_upload_tiled_bootstrap_preview(
    cache_contains_index: bool,
    cached_tag: Option<crate::loader::TexturePreviewBufferTag>,
    cached_stage: Option<crate::loader::PreviewStage>,
) -> bool {
    should_cache_tiled_sdr_preview(
        cache_contains_index,
        true,
        cached_tag,
        cached_stage,
        crate::loader::TexturePreviewBufferTag::TiledBootstrap,
        crate::loader::PreviewStage::Initial,
    )
}

fn should_cache_tiled_sdr_preview(
    cache_contains_index: bool,
    needs_tile_manager: bool,
    cached_tag: Option<crate::loader::TexturePreviewBufferTag>,
    cached_stage: Option<crate::loader::PreviewStage>,
    incoming_tag: crate::loader::TexturePreviewBufferTag,
    incoming_stage: crate::loader::PreviewStage,
) -> bool {
    if !cache_contains_index {
        return true;
    }
    if !needs_tile_manager {
        return false;
    }
    match (cached_tag, cached_stage) {
        (Some(tag), Some(stage)) => {
            incoming_tag.quality_rank(incoming_stage) > tag.quality_rank(stage)
        }
        _ => true,
    }
}

fn tiled_sdr_texture_tag_for_stage(
    stage: crate::loader::PreviewStage,
) -> crate::loader::TexturePreviewBufferTag {
    match stage {
        crate::loader::PreviewStage::Initial => {
            crate::loader::TexturePreviewBufferTag::TiledBootstrap
        }
        crate::loader::PreviewStage::Refined => {
            crate::loader::TexturePreviewBufferTag::TiledRefinedLoader
        }
    }
}

fn tiled_sdr_preview_applies_to_manager(
    tm: &TileManager,
    index: usize,
    decode_profile: &crate::loader::DecodeProfile,
    preview_stage: crate::loader::PreviewStage,
    display: &crate::loader::DisplayRequirements,
) -> bool {
    if tm.image_index != index {
        return false;
    }
    if decode_profile == &tm.decode_profile {
        return true;
    }
    if preview_stage != crate::loader::PreviewStage::Refined {
        return false;
    }
    crate::loader::profile_satisfies_display(decode_profile, display)
        && crate::loader::profile_satisfies_display(&tm.decode_profile, display)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TiledSdrFromHdrCacheOutcome {
    Uploaded,
    AlreadyCached,
    Failed,
}

fn tiled_existing_preview_stage(
    texture_cache: &crate::loader::TextureCache,
    index: usize,
    has_preview_texture: bool,
) -> Option<crate::loader::PreviewStage> {
    if !has_preview_texture {
        return None;
    }
    texture_cache.cached_preview_stage(index)
}

fn refined_preview_applies_to_tile_manager(
    tm: &TileManager,
    update: &crate::loader::PreviewResult,
    display: &crate::loader::DisplayRequirements,
) -> bool {
    if tm.image_index != update.index {
        return false;
    }
    if update.decode_profile == tm.decode_profile {
        return true;
    }
    if update.preview_bundle.stage() != crate::loader::PreviewStage::Refined {
        return false;
    }
    crate::loader::profile_satisfies_display(&update.decode_profile, display)
        && crate::loader::profile_satisfies_display(&tm.decode_profile, display)
}

const BYTES_PER_MIB: usize = 1024 * 1024;
const LOW_TIER_SDR_UPLOAD_BUDGET_BYTES_PER_FRAME: usize = 16 * BYTES_PER_MIB;
const MEDIUM_TIER_SDR_UPLOAD_BUDGET_BYTES_PER_FRAME: usize = 32 * BYTES_PER_MIB;
const HIGH_TIER_SDR_UPLOAD_BUDGET_BYTES_PER_FRAME: usize = 64 * BYTES_PER_MIB;

fn sdr_upload_budget_bytes_per_frame(hardware_tier: crate::app::HardwareTier) -> usize {
    match hardware_tier {
        crate::app::HardwareTier::Low => LOW_TIER_SDR_UPLOAD_BUDGET_BYTES_PER_FRAME,
        crate::app::HardwareTier::Medium => MEDIUM_TIER_SDR_UPLOAD_BUDGET_BYTES_PER_FRAME,
        crate::app::HardwareTier::High => HIGH_TIER_SDR_UPLOAD_BUDGET_BYTES_PER_FRAME,
    }
}

fn decoded_rgba_bytes(width: u32, height: u32) -> usize {
    width as usize * height as usize * 4
}

fn should_upload_sdr_this_frame(
    is_current: bool,
    uploaded_bytes: usize,
    candidate_bytes: usize,
    max_bytes: usize,
) -> bool {
    is_current || uploaded_bytes == 0 || uploaded_bytes.saturating_add(candidate_bytes) <= max_bytes
}

fn should_defer_background_upload_during_transition(
    is_current: bool,
    is_transitioning: bool,
    transition_settled_at: Option<std::time::Instant>,
) -> bool {
    // Neighbor preloads can wait, but the navigation target (current index) must install during
    // the transition so GPU bindings are warm before the last frame — otherwise the transition
    // end flashes while deferred SDR/HDR uploads land (see fox.png 13→14 in preload logs).
    if is_current {
        return false;
    }
    if is_transitioning {
        return true;
    }
    // Keep neighbor/background uploads quiet for roughly one user-visible beat after the
    // static frame settles. The 1s window covers slow HDR fallback/preview arrivals observed
    // immediately after page-flip without making preloading feel disabled after navigation.
    const POST_TRANSITION_BACKGROUND_HOLD: std::time::Duration =
        std::time::Duration::from_millis(1000);
    transition_settled_at.is_some_and(|t| t.elapsed() < POST_TRANSITION_BACKGROUND_HOLD)
}

fn should_yield_background_result_for_pending_transition(
    is_current: bool,
    pending_transition_target: Option<usize>,
    current_index: usize,
) -> bool {
    !is_current && pending_transition_target == Some(current_index)
}

fn background_upload_quota_after_transition(
    default_quota: usize,
    transition_settled_at: Option<std::time::Instant>,
) -> usize {
    // For the first few seconds after a transition, allow only one background GPU upload per
    // frame. This drains nearby preloads steadily while avoiding the burst that originally
    // caused visible hitches on large HDR/JPEG/RAW folders.
    const POST_TRANSITION_THROTTLE: std::time::Duration = std::time::Duration::from_millis(3000);
    if transition_settled_at.is_some_and(|t| t.elapsed() < POST_TRANSITION_THROTTLE) {
        1
    } else {
        default_quota
    }
}

fn should_space_background_upload_after_transition(
    is_current: bool,
    transition_settled_at: Option<std::time::Instant>,
    last_background_upload_at: Option<std::time::Instant>,
) -> bool {
    if is_current {
        return false;
    }
    // Pair the 3s throttle window with a 250ms minimum gap between non-current uploads. That
    // spreads large texture uploads across many frames (~4/s) instead of letting a single quiet
    // frame trigger another burst right after the animation.
    const POST_TRANSITION_SPACING_WINDOW: std::time::Duration =
        std::time::Duration::from_millis(3000);
    const POST_TRANSITION_BACKGROUND_UPLOAD_SPACING: std::time::Duration =
        std::time::Duration::from_millis(250);
    transition_settled_at.is_some_and(|settled| {
        settled.elapsed() < POST_TRANSITION_SPACING_WINDOW
            && last_background_upload_at
                .is_some_and(|last| last.elapsed() < POST_TRANSITION_BACKGROUND_UPLOAD_SPACING)
    })
}

#[cfg(test)]
fn should_defer_refinement_during_transition(is_transitioning: bool) -> bool {
    // Refined SDR fallbacks and HQ preview swaps for the current image still wait until the
    // transition finishes; those mid-animation updates can flash dim SDR over HDR page-flip.
    is_transitioning
}

fn should_defer_preview_update_during_transition(is_current: bool, is_transitioning: bool) -> bool {
    // Current tiled preview upgrades improve the image already being drawn and should not be
    // held behind the same background-upload gate used for neighboring previews.
    !is_current && is_transitioning
}

fn preview_result_has_sdr_upload(update: &crate::loader::PreviewResult) -> bool {
    update.preview_bundle.sdr().is_some()
}

fn should_drop_placeholder_sdr_transition_source(
    placeholder: bool,
    has_hdr: bool,
    hdr_output_available: bool,
) -> bool {
    placeholder && has_hdr && hdr_output_available
}

/// Circular distance within which prefetch CPU/GPU caches are retained (see `prefetch_retention`).
pub(crate) const PREFETCH_WINDOW_DISTANCE: usize = crate::loader::DEFAULT_PREFETCH_WINDOW_DISTANCE;

const MIN_AVAILABLE_MEMORY_FOR_BACKGROUND_PRELOAD_MB: u64 = 1024;
const MAX_AVAILABLE_MEMORY_FOR_BACKGROUND_PRELOAD_MB: u64 = 4096;
const BACKGROUND_PRELOAD_MEMORY_RESERVE_DIVISOR: u64 = 5;

fn background_preload_memory_guard_threshold_mb(total_memory_mb: u64) -> u64 {
    let proportional_reserve =
        total_memory_mb.saturating_div(BACKGROUND_PRELOAD_MEMORY_RESERVE_DIVISOR);
    proportional_reserve.clamp(
        MIN_AVAILABLE_MEMORY_FOR_BACKGROUND_PRELOAD_MB,
        MAX_AVAILABLE_MEMORY_FOR_BACKGROUND_PRELOAD_MB,
    )
}

fn should_skip_background_preloads_for_memory(
    available_memory_mb: u64,
    total_memory_mb: u64,
) -> bool {
    available_memory_mb < background_preload_memory_guard_threshold_mb(total_memory_mb)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreloadBudgetDecision {
    Request,
    SkipCandidate,
    StopDirection,
}

const LARGE_FILE_TILED_PRELOAD_CANDIDATE_BYTES: u64 = 64 * 1024 * 1024;
const NEAR_BUDGET_PRELOAD_NUMERATOR: u64 = 3;
const NEAR_BUDGET_PRELOAD_DENOMINATOR: u64 = 2;
const PRELOAD_DECODE_SIZE_MULTIPLIER: u64 = 12;

fn estimate_preload_decode_bytes(file_size: u64) -> u64 {
    if file_size > 0 {
        // Compressed JPEG/HEIC/TIFF/PSD sources routinely expand by an order of
        // magnitude once represented as RGBA. 12x is intentionally conservative:
        // it avoids the old "one large compressed file becomes several full
        // decoded frames" memory spike while still admitting small nearby images.
        file_size.saturating_mul(PRELOAD_DECODE_SIZE_MULTIPLIER)
    } else {
        0
    }
}

fn should_request_oversized_preload_candidate(
    file_size: u64,
    candidate_bytes: u64,
    budget: u64,
) -> bool {
    // Oversized candidates are usually skipped so background preloading cannot
    // decode several full RGBA images at once. Two cases are still worth probing:
    // 1. "near budget" files (<= 1.5x) where the estimate is only slightly over;
    // 2. very large files, which often become disk-backed tiled sources and only
    //    need a lightweight bootstrap preview. Each accepted oversized candidate
    //    is charged as a full budget slot by `preload_direction`.
    let near_budget_limit = budget
        .saturating_mul(NEAR_BUDGET_PRELOAD_NUMERATOR)
        .saturating_div(NEAR_BUDGET_PRELOAD_DENOMINATOR);
    candidate_bytes > budget
        && (candidate_bytes <= near_budget_limit
            || file_size >= LARGE_FILE_TILED_PRELOAD_CANDIDATE_BYTES)
}

fn decide_preload_for_budget(
    count: usize,
    new_bytes: u64,
    candidate_bytes: u64,
    budget: u64,
) -> PreloadBudgetDecision {
    if candidate_bytes == 0 || new_bytes.saturating_add(candidate_bytes) <= budget {
        return PreloadBudgetDecision::Request;
    }
    if count == 0 || new_bytes == 0 {
        PreloadBudgetDecision::SkipCandidate
    } else {
        PreloadBudgetDecision::StopDirection
    }
}

fn cache_hdr_tiled_preview_state(
    idx: usize,
    current_index: usize,
    cache: &mut HashMap<usize, Arc<crate::hdr::types::HdrImageBuffer>>,
    current: &mut Option<crate::app::CurrentHdrImage>,
    preview: Option<Arc<crate::hdr::types::HdrImageBuffer>>,
    file_name: &str,
) {
    let Some(preview) = preview else {
        return;
    };
    let preview_max_side = preview.width.max(preview.height);
    let cached_preview_max_side = cache
        .get(&idx)
        .map(|cached| cached.width.max(cached.height));
    if cached_preview_max_side.is_some_and(|cached_max| preview_max_side <= cached_max) {
        crate::preload_debug!(
            "[PreloadDebug][HdrPreview] ignore idx={} incoming={}x{} cached_max_side={:?} current={}",
            idx,
            preview.width,
            preview.height,
            cached_preview_max_side,
            current_index,
        );
        log::debug!(
            "[App] [{}] Ignored HDR tiled preview for index {} ({}x{}), cached max side {:?}",
            file_name,
            idx,
            preview.width,
            preview.height,
            cached_preview_max_side
        );
        return;
    }

    log::info!(
        "[App] [{}] Cached HDR tiled preview for index {} ({}x{}, cached max side {:?})",
        file_name,
        idx,
        preview.width,
        preview.height,
        cached_preview_max_side
    );
    cache.insert(idx, Arc::clone(&preview));
    if idx == current_index {
        *current = Some(crate::app::CurrentHdrImage::new(idx, preview));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssetUpdateKind {
    ImageLoaded,
    PreviewUpgraded,
    TileReady,
    RefinedFullPlane,
}

fn should_request_repaint_for_asset_update(
    kind: AssetUpdateKind,
    is_current: bool,
    update_requests_repaint: bool,
) -> bool {
    match kind {
        AssetUpdateKind::ImageLoaded | AssetUpdateKind::PreviewUpgraded => is_current,
        AssetUpdateKind::TileReady => is_current && update_requests_repaint,
        AssetUpdateKind::RefinedFullPlane => is_current,
    }
}

#[cfg(test)]
fn image_file_size_pairs_with_missing_sizes_as_zero(
    image_files: Vec<PathBuf>,
    file_byte_len_by_index: Vec<u64>,
) -> Vec<(PathBuf, u64)> {
    image_files
        .into_iter()
        .zip(
            file_byte_len_by_index
                .into_iter()
                .chain(std::iter::repeat(0)),
        )
        .collect()
}

fn image_file_entries_with_missing_tail(
    image_files: Vec<PathBuf>,
    file_byte_len_by_index: Vec<u64>,
    file_modified_unix_by_index: Vec<Option<i64>>,
) -> Vec<(PathBuf, u64, Option<i64>)> {
    image_files
        .into_iter()
        .zip(
            file_byte_len_by_index
                .into_iter()
                .chain(std::iter::repeat(0)),
        )
        .zip(
            file_modified_unix_by_index
                .into_iter()
                .chain(std::iter::repeat(None)),
        )
        .map(|((path, len), modified)| (path, len, modified))
        .collect()
}

fn build_tiled_manager_with_best_preview(
    index: usize,
    decode_profile: crate::loader::DecodeProfile,
    source: Arc<dyn crate::loader::TiledImageSource>,
    cached_handle: Option<egui::TextureHandle>,
) -> TileManager {
    let mut tm = TileManager::with_source(index, decode_profile, source);
    tm.preview_texture = cached_handle;
    tm
}

fn current_hdr_tiled_preview_matches_index(
    current: Option<&crate::app::CurrentHdrImage>,
    index: usize,
) -> bool {
    current.is_some_and(|current| current.image_for_index(index).is_some())
}

fn should_reset_transition_when_source_texture_missing(has_source_texture: bool) -> bool {
    !has_source_texture
}

fn transition_preroll_duration(transition_ms: u32) -> Duration {
    if transition_ms == 0 {
        return Duration::ZERO;
    }
    // Avoid the first-frame "stationary old frame" flash by starting animation
    // slightly in-progress.
    let max_ms = (transition_ms as u64).saturating_sub(1);
    Duration::from_millis(16_u64.min(max_ms))
}

fn can_start_pending_transition(
    target: Option<usize>,
    current_index: usize,
    target_is_render_ready: bool,
) -> bool {
    target == Some(current_index) && target_is_render_ready
}

fn should_start_transition_immediately(target_has_texture: bool, has_source_texture: bool) -> bool {
    target_has_texture && has_source_texture
}

fn target_is_render_ready(
    has_sdr_texture: bool,
    has_hdr_plane: bool,
    sdr_fallback_is_placeholder: bool,
) -> bool {
    if has_hdr_plane {
        return true;
    }
    has_sdr_texture && !sdr_fallback_is_placeholder
}

fn navigation_is_forward(current_index: usize, target_index: usize, total: usize) -> bool {
    if total == 0 || current_index == target_index {
        return true;
    }
    let forward_steps = (target_index + total - current_index) % total;
    let backward_steps = (current_index + total - target_index) % total;
    forward_steps <= backward_steps
}

fn transition_direction_is_next(current_index: usize, target_index: usize, total: usize) -> bool {
    navigation_is_forward(current_index, target_index, total)
}

fn output_mode_crosses_hdr_sdr_boundary(
    previous: crate::hdr::types::HdrOutputMode,
    next: crate::hdr::types::HdrOutputMode,
) -> bool {
    crate::loader::output_mode_is_hdr(previous) != crate::loader::output_mode_is_hdr(next)
}

/// True when the active monitor has reported enough metadata to pick a stable Ultra HDR
/// decode capacity.
///
/// **macOS:** `true` once [`HdrMonitorSelection::max_hdr_capacity`] is set from
/// [`maximumPotentialExtendedDynamicRangeColorComponentValue`](https://developer.apple.com/documentation/appkit/nsscreen/maximumpotentialextendeddynamicrangecolorcomponentvalue).
/// That value is available on the first successful probe even while
/// [`maximumExtendedDynamicRangeColorComponentValue`](https://developer.apple.com/documentation/appkit/nsscreen/maximumextendeddynamicrangecolorcomponentvalue)
/// is still `1.0` (no EDR content on screen yet). Live current headroom lives in
/// [`HdrMonitorSelection::current_edr_headroom`] and does not gate decode. Full policy:
/// `src/hdr/monitor/macos.rs`.
pub(crate) fn monitor_hdr_decode_capacity_is_known(
    selection: Option<&crate::hdr::monitor::HdrMonitorSelection>,
) -> bool {
    match selection {
        None => false,
        Some(selection) if !selection.hdr_supported => true,
        Some(selection) => {
            selection
                .max_hdr_capacity
                .filter(|value| *value > 0.0)
                .is_some()
                || selection
                    .max_luminance_nits
                    .filter(|value| *value > 0.0)
                    .is_some()
                || selection
                    .max_full_frame_luminance_nits
                    .filter(|value| *value > 0.0)
                    .is_some()
        }
    }
}

/// After runtime HDR probe completes, release startup preload defer even when EDR capacity
/// never arrives (avoids indefinite background-preload suppression on broken probes).
pub(crate) const STARTUP_PRELOAD_DEFER_MAX_AFTER_PROBE: Duration = Duration::from_secs(30);

/// Startup preload defer stays active until runtime monitor probe finishes **and** HDR
/// decode capacity is not still gated at 1.0 by `SdrToneMapped` output (swap chain may
/// still be `Bgra8Unorm` for a few frames after the probe -- see user logs L31 vs L62).
///
/// **macOS EDR release order** (Apple has no custom tolerance; see `src/hdr/monitor/macos.rs`):
/// 1. Swap-chain hot-swapped to float EDR (`MacOsEdr`) -- not `SdrToneMapped`.
/// 2. Live swap-chain format matches [`desired_target_format_for_active_monitor`].
/// 3. `interim_hdr_decode_capacity > 1.0` from tone-map settings while waiting for NSScreen probe.
/// 4. [`monitor_hdr_decode_capacity_is_known`] -- potential headroom from
///    [`maximumPotentialExtendedDynamicRangeColorComponentValue`](https://developer.apple.com/documentation/appkit/nsscreen/maximumpotentialextendeddynamicrangecolorcomponentvalue).
/// 5. Fallback timeout [`STARTUP_PRELOAD_DEFER_MAX_AFTER_PROBE`] if probe never reports potential.
///
/// When native HDR swap-chain requests are disabled, `SdrToneMapped` is the intentional
/// terminal path (not a transient state before `Rgb10a2Unorm` hot-swap). WSI may still
/// report `hdr_supported = true` on Wayland while the user keeps tone-mapped SDR output.
pub(crate) fn swap_chain_matches_desired_for_startup(
    current_target_format: Option<wgpu::TextureFormat>,
    desired_target_format: Option<wgpu::TextureFormat>,
) -> bool {
    match desired_target_format {
        None => false,
        Some(desired) => current_target_format == Some(desired),
    }
}

#[allow(clippy::too_many_arguments)] // Startup gate reads probe/output/format state as one decision.
pub(crate) fn startup_preload_defer_can_release(
    runtime_probe_completed: bool,
    native_hdr_surface_requests_enabled: bool,
    selection: Option<&crate::hdr::monitor::HdrMonitorSelection>,
    output_mode: crate::hdr::types::HdrOutputMode,
    probe_completed_at: Option<std::time::Instant>,
    now: std::time::Instant,
    interim_hdr_decode_capacity: f32,
    current_target_format: Option<wgpu::TextureFormat>,
    desired_target_format: Option<wgpu::TextureFormat>,
) -> bool {
    if !runtime_probe_completed {
        return false;
    }
    if !native_hdr_surface_requests_enabled {
        return true;
    }
    let monitor_hdr_supported = selection.is_some_and(|s| s.hdr_supported);
    let past_probe_timeout = probe_completed_at.is_some_and(|completed_at| {
        now.saturating_duration_since(completed_at) >= STARTUP_PRELOAD_DEFER_MAX_AFTER_PROBE
    });
    if !monitor_hdr_supported {
        return swap_chain_matches_desired_for_startup(
            current_target_format,
            desired_target_format,
        );
    }
    if matches!(output_mode, crate::hdr::types::HdrOutputMode::SdrToneMapped) {
        return false;
    }
    if !past_probe_timeout
        && !swap_chain_matches_desired_for_startup(current_target_format, desired_target_format)
    {
        return false;
    }
    // Step 2 in startup_preload_defer_can_release (macOS): settings-based interim capacity
    // before NSScreen potential is probed. Not an Apple API — app-only bootstrap.
    if interim_hdr_decode_capacity > 1.0 + crate::loader::HDR_CAPACITY_MATCH_EPSILON {
        return true;
    }
    // Step 3: macOS potential headroom (Apple fixed ceiling) or Windows/Linux probe metadata.
    if monitor_hdr_decode_capacity_is_known(selection) {
        return true;
    }
    if past_probe_timeout {
        if !monitor_hdr_decode_capacity_is_known(selection) {
            log::warn!(
                "[HDR] HDR decode capacity still unknown {:?} after runtime probe; releasing startup preload defer",
                STARTUP_PRELOAD_DEFER_MAX_AFTER_PROBE
            );
        }
        return true;
    }
    false
}

/// True when an async animation remainder extends a bootstrap install (more frames, same first frame).
pub(crate) fn animation_remainder_extends_existing(existing: usize, incoming: usize) -> bool {
    existing >= 1 && incoming > existing
}

/// True only while GPU RAW demosaic is still in progress and the embedded bootstrap SDR preview
/// should be shown. When the HDR plane is already ready (pending cleared or demosaic baked),
/// returns false so navigation draws HDR directly without an SDR preview flash.
pub(crate) fn prefer_sdr_bootstrap_while_raw_gpu_demosaic_pending(
    index: usize,
    hdr_raw_gpu_demosaic_pending_indices: &std::collections::HashSet<usize>,
    hdr_raw_gpu_demosaic_baked_indices: &std::collections::HashSet<usize>,
    hdr_image_cache: &std::collections::HashMap<
        usize,
        std::sync::Arc<crate::hdr::types::HdrImageBuffer>,
    >,
    has_sdr_fallback: bool,
    texture_cache_contains: bool,
) -> bool {
    if hdr_raw_gpu_demosaic_baked_indices.contains(&index) {
        return false;
    }
    if !hdr_raw_gpu_demosaic_pending_indices.contains(&index) {
        return false;
    }
    if !has_sdr_fallback {
        return false;
    }
    let Some(hdr) = hdr_image_cache.get(&index) else {
        return false;
    };
    if !crate::loader::hdr_raw_gpu_demosaic_pending(hdr) {
        return false;
    }
    texture_cache_contains || crate::loader::raw_gpu_source_has_bootstrap_preview(hdr)
}

/// Hold neighbor main-image preloads and neighbor strip work while the current index's
/// main-window load is in flight (`is_loading` and no drawable asset yet).
/// Intentionally ignores low-quality placeholders: a visible bootstrap preview still
/// allows neighbor work so the list can fill while refined decode completes.
pub(crate) fn should_defer_neighbor_work_for_current_main(
    current_has_asset: bool,
    current_is_loading: bool,
) -> bool {
    !current_has_asset && current_is_loading
}

/// Defer installing a background [`LoaderOutput::Image`] until the current index is installed.
pub(crate) fn should_yield_neighbor_image_install_until_current_ready(
    is_current: bool,
    current_has_asset: bool,
    current_is_loading: bool,
) -> bool {
    !is_current
        && should_defer_neighbor_work_for_current_main(current_has_asset, current_is_loading)
}

/// Hold neighbor preloads while the current index is extracting CFA, waiting on GPU demosaic,
/// or until the HDR float plane has been presented after demosaic completes.
pub(crate) fn should_defer_background_preload_for_raw_gpu_current(
    raw_hq_requires_hdr_plane: bool,
    path_is_raw: bool,
    current_loading: bool,
    gpu_demosaic_pending: bool,
    await_hdr_present: bool,
) -> bool {
    raw_hq_requires_hdr_plane
        && path_is_raw
        && (current_loading || gpu_demosaic_pending || await_hdr_present)
}

#[cfg(test)]
fn select_transition_source<T: Clone>(
    current: Option<T>,
    current_has_placeholder_fallback: bool,
    previous: Option<T>,
) -> Option<T> {
    if !current_has_placeholder_fallback && current.is_some() {
        current
    } else {
        previous
    }
}

#[cfg(test)]
fn select_transition_source_texture(
    current_source_texture: Option<egui::TextureHandle>,
    current_has_placeholder_fallback: bool,
    previous_transition_source: Option<egui::TextureHandle>,
) -> Option<egui::TextureHandle> {
    select_transition_source(
        current_source_texture,
        current_has_placeholder_fallback,
        previous_transition_source,
    )
}

#[cfg(test)]
fn select_transition_source_hdr(
    current_hdr_image: Option<Arc<crate::hdr::types::HdrImageBuffer>>,
    current_has_placeholder_fallback: bool,
    previous_transition_hdr_image: Option<Arc<crate::hdr::types::HdrImageBuffer>>,
) -> Option<Arc<crate::hdr::types::HdrImageBuffer>> {
    // HDR float planes are always authoritative for the outgoing frame. The placeholder flag
    // only applies to the companion SDR fallback texture.
    if current_hdr_image.is_some() {
        return current_hdr_image;
    }
    select_transition_source(
        current_hdr_image,
        current_has_placeholder_fallback,
        previous_transition_hdr_image,
    )
}

fn invalidate_tile_manager_requests_for_view_change(
    tile_manager: &mut Option<TileManager>,
) -> bool {
    if let Some(tm) = tile_manager {
        tm.pending_tiles.clear();
        tm.clear_failed_tiles();
        true
    } else {
        false
    }
}

pub(super) use crate::loader::HDR_CAPACITY_MATCH_EPSILON as HDR_CAPACITY_STALE_EPSILON;

/// HQ RAW static HDR planes are scene-linear; display tone mapping uses live headroom and does
/// not require a full re-decode when macOS *current* EDR drifts while *potential* is unchanged
/// (Apple: current is dynamic — WWDC22 10114; see `src/hdr/monitor/macos.rs`).
pub(crate) fn raw_hq_static_hdr_retainable_on_capacity_refine(
    image_files: &[std::path::PathBuf],
    index: usize,
    raw_high_quality: bool,
    hdr_image_cache: &std::collections::HashMap<
        usize,
        std::sync::Arc<crate::hdr::types::HdrImageBuffer>,
    >,
) -> bool {
    raw_hq_index_requires_hdr_plane(image_files, index, raw_high_quality)
        && hdr_image_cache
            .get(&index)
            .is_some_and(|hdr| hdr.color_space == crate::hdr::types::HdrColorSpace::LinearSrgb)
}

/// True when an HDR load result used a different Ultra HDR decode capacity than the viewer now expects.
pub(crate) fn hdr_load_result_capacity_is_stale(
    load_result: &LoadResult,
    current_ultra_hdr_decode_capacity: f32,
) -> bool {
    if load_result.raw_osd.is_some() {
        return false;
    }
    load_result.ultra_hdr_capacity_sensitive
        && matches!(
            &load_result.result,
            Ok(crate::loader::ImageData::Hdr { .. }
                | crate::loader::ImageData::HdrTiled { .. }
                | crate::loader::ImageData::HdrAnimated(_))
        )
        && (load_result.target_hdr_capacity - current_ultra_hdr_decode_capacity).abs()
            > HDR_CAPACITY_STALE_EPSILON
}

pub(crate) enum ImageInstallPlan<'a> {
    StaticSdr {
        decoded: &'a DecodedImage,
    },
    StaticHdr {
        hdr: Arc<crate::hdr::types::HdrImageBuffer>,
        fallback: &'a DecodedImage,
        ultra_hdr_capacity_sensitive: bool,
    },
    Tiled {
        source: Arc<dyn crate::loader::TiledImageSource>,
        hdr_source: Option<Arc<dyn crate::hdr::tiled::HdrTiledSource>>,
        sdr_preview: Option<&'a DecodedImage>,
        hdr_preview: Option<Arc<crate::hdr::types::HdrImageBuffer>>,
        hdr_sdr_fallback: bool,
        ultra_hdr_capacity_sensitive: bool,
    },
    Animated {
        frames: &'a [crate::loader::AnimationFrame],
    },
    HdrAnimated {
        frames: &'a [crate::loader::HdrAnimationFrame],
        ultra_hdr_capacity_sensitive: bool,
    },
    Error {
        error: &'a str,
    },
}

impl<'a> ImageInstallPlan<'a> {
    fn from_load_result(load_result: &'a LoadResult) -> Self {
        let _preview_stage = load_result.preview_bundle.stage();
        let image_data = match &load_result.result {
            Ok(img) => img,
            Err(error) => {
                return Self::Error {
                    error: error.as_str(),
                };
            }
        };

        match image_data.preferred_render_shape() {
            LoadedRenderShape::Static if image_data.has_plane(PixelPlaneKind::Hdr) => {
                let Some(hdr) = image_data.static_hdr() else {
                    return Self::Error {
                        error: "Static HDR image is missing the HDR plane",
                    };
                };
                let Some(fallback) = image_data.static_sdr() else {
                    return Self::Error {
                        error: "Static HDR image is missing the SDR fallback plane",
                    };
                };
                Self::StaticHdr {
                    hdr: Arc::new(hdr.clone()),
                    fallback,
                    ultra_hdr_capacity_sensitive: load_result.ultra_hdr_capacity_sensitive,
                }
            }
            LoadedRenderShape::Static => {
                let Some(decoded) = image_data.static_sdr() else {
                    return Self::Error {
                        error: "Static SDR image is missing the SDR plane",
                    };
                };
                Self::StaticSdr { decoded }
            }
            LoadedRenderShape::Tiled => {
                let Some(source) = image_data.tiled_sdr_source() else {
                    return Self::Error {
                        error: "Tiled image is missing the SDR source",
                    };
                };
                let hdr_source = image_data.tiled_hdr_source().cloned();
                let hdr_preview = load_result
                    .preview_bundle
                    .plane(PixelPlaneKind::Hdr)
                    .and_then(|plane| {
                        let _kind = plane.kind();
                        let _dimensions = plane.dimensions();
                        match plane {
                            PreviewPlane::Hdr(preview) => Some(preview),
                            PreviewPlane::Sdr(_) => None,
                        }
                    });
                let hdr_sdr_fallback = hdr_source.is_some() || source.is_hdr_sdr_fallback();

                Self::Tiled {
                    source: Arc::clone(source),
                    hdr_source,
                    sdr_preview: load_result.preview_bundle.sdr(),
                    hdr_preview,
                    hdr_sdr_fallback,
                    ultra_hdr_capacity_sensitive: load_result.ultra_hdr_capacity_sensitive,
                }
            }
            LoadedRenderShape::Unknown => Self::Error {
                error: "image render shape unknown at install",
            },
            LoadedRenderShape::Animated => match image_data {
                ImageData::Animated(frames) => Self::Animated { frames },
                ImageData::HdrAnimated(frames) => Self::HdrAnimated {
                    frames,
                    ultra_hdr_capacity_sensitive: load_result.ultra_hdr_capacity_sensitive,
                },
                _ => unreachable!("animated render shape is only emitted by animated image data"),
            },
        }
    }

    fn estimated_sdr_upload_bytes(&self) -> usize {
        match self {
            Self::StaticHdr {
                hdr,
                fallback: decoded,
                ..
            } if crate::loader::hdr_raw_gpu_demosaic_pending(hdr)
                && crate::loader::raw_gpu_source_has_bootstrap_preview(hdr) =>
            {
                0
            }
            Self::StaticSdr { decoded }
            | Self::StaticHdr {
                fallback: decoded, ..
            } => decoded_rgba_bytes(decoded.width, decoded.height),
            Self::Tiled { sdr_preview, .. } => sdr_preview
                .map(|preview| decoded_rgba_bytes(preview.width, preview.height))
                .unwrap_or(0),
            Self::Animated { .. } | Self::HdrAnimated { .. } | Self::Error { .. } => 0,
        }
    }
}
impl ImageViewerApp {
    pub(crate) fn refresh_preload_memory_plan(&mut self) {
        // Throttle: sysinfo refresh is already interval-gated, but skip the rest of
        // the plan update when cached MB values are unchanged so root passes stay cheap.
        let prev_available = self.cached_available_memory_mb;
        let prev_total = self.cached_total_memory_mb;
        self.preload_memory.refresh_if_stale();
        let available = self.preload_memory.available_memory_mb();
        let total = self.preload_memory.total_memory_mb();
        if available == prev_available && total == prev_total && prev_total > 0 {
            return;
        }
        self.cached_available_memory_mb = available;
        self.cached_total_memory_mb = total;
        self.prefetch_window_max_distance = prefetch_retention::effective_prefetch_window_distance(
            self.cached_available_memory_mb,
            self.cached_total_memory_mb,
        );
    }

    pub(super) fn result_gate_context(&self) -> result_gate::ResultGateContext {
        result_gate::ResultGateContext {
            current_index: self.current_index,
            image_count: self.image_files.len(),
            max_distance: self.prefetch_window_max_distance,
        }
    }

    pub(super) fn display_requirements_for_index(
        &self,
        idx: usize,
    ) -> crate::loader::DisplayRequirements {
        use crate::loader::{LoadIntent, RenderShape};
        crate::loader::DisplayRequirements {
            raw_high_quality: self.settings.raw_high_quality,
            psd_hidden_layer_strategy: self.settings.psd_hidden_layer_strategy,
            raw_demosaic_mode: self.raw_demosaic_mode_for_index(idx),
            output_mode: self.hdr_capabilities.output_mode,
            ultra_hdr_decode_capacity: self.effective_ultra_hdr_decode_capacity(),
            render_shape: if self.has_loaded_asset(idx) {
                self.installed_display_mode(idx)
                    .unwrap_or(RenderShape::Unknown)
            } else {
                RenderShape::Unknown
            },
            load_intent: if idx == self.current_index {
                LoadIntent::Current
            } else {
                LoadIntent::NeighborPrefetch
            },
            device_id: Some(self.current_device_id),
        }
    }

    pub(super) fn decode_profile_for_index(&self, idx: usize) -> crate::loader::DecodeProfile {
        let req = self.display_requirements_for_index(idx);
        crate::loader::DecodeProfile {
            raw_high_quality: req.raw_high_quality,
            psd_hidden_layer_strategy: req.psd_hidden_layer_strategy,
            raw_demosaic_mode: req.raw_demosaic_mode,
            output_mode: req.output_mode,
            ultra_hdr_decode_capacity: req.ultra_hdr_decode_capacity,
            render_shape: req.render_shape,
            load_intent: req.load_intent,
            profile_epoch: self.loader.profile_epoch(),
        }
    }

    pub(super) fn sync_loader_preload_plan(&mut self) {
        self.loader.sync_preload_plan(
            self.current_index,
            self.image_files.len(),
            self.prefetch_window_max_distance,
        );
        self.loader
            .set_output_mode(self.hdr_capabilities.output_mode);
    }

    /// §3.G profile invalidation step 1: workers observe a newer epoch before cancel/spawn.
    pub(super) fn invalidate_decode_profile_epoch(&mut self) {
        self.loader.bump_profile_epoch();
    }

    /// Cancel loader in-flight entries for indices outside the effective preload window.
    ///
    /// Indices in `directory_tree_strip_cold_awaiting_main_loader` are retained: strip cold
    /// defer can request a main load for a visible row that sits in the circular prefetch
    /// hole (e.g. idx 3 with window radius 2 around current 0), and canceling that load
    /// would leave the strip on a placeholder forever.
    pub(super) fn cancel_outside_prefetch_window_loader_tasks(&mut self) {
        let count = self.image_files.len();
        if count == 0 {
            return;
        }
        // The strip cold-defer set is path-keyed; resolve the retained paths to their current
        // row indices so the loader can keep those in-flight loads alive.
        let retain_indices: std::collections::HashSet<usize> = self
            .image_files
            .iter()
            .enumerate()
            .filter_map(|(idx, path)| {
                self.directory_tree_strip_cold_awaiting_main_loader
                    .contains(path)
                    .then_some(idx)
            })
            .collect();
        self.loader.cancel_outside_prefetch_window(
            self.current_index,
            count,
            self.prefetch_window_max_distance,
            &retain_indices,
        );
    }

    pub(super) fn discard_stale_loader_outputs(&mut self) {
        let gate_ctx = self.result_gate_context();
        let files = &self.image_files;
        let current = self.current_index;
        let raw_hq = self.settings.raw_high_quality;
        let psd_heuristic = self.settings.psd_hidden_layer_strategy;
        let output_mode = self.hdr_capabilities.output_mode;
        let ultra_cap = self.effective_ultra_hdr_decode_capacity();
        let device_id = self.current_device_id;
        let gpu_failed = self.gpu_demosaic_failed_indices.clone();
        let settings_demosaic = self.settings.raw_demosaic_mode;

        self.loader
            .discard_pending_stale_outputs_profile(|output, is_loading| {
                let demosaic_for = |idx: usize| {
                    if gpu_failed.contains(&idx) {
                        crate::settings::RawDemosaicMode::Cpu
                    } else {
                        settings_demosaic
                    }
                };
                let display_for = |idx: usize| crate::loader::DisplayRequirements {
                    raw_high_quality: raw_hq,
                    psd_hidden_layer_strategy: psd_heuristic,
                    raw_demosaic_mode: demosaic_for(idx),
                    output_mode,
                    ultra_hdr_decode_capacity: ultra_cap,
                    render_shape: crate::loader::RenderShape::Unknown,
                    load_intent: if idx == current {
                        crate::loader::LoadIntent::Current
                    } else {
                        crate::loader::LoadIntent::NeighborPrefetch
                    },
                    device_id: Some(device_id),
                };
                match output {
                    LoaderOutput::Image(r) => {
                        if !files
                            .get(r.index)
                            .is_some_and(|p| source_key_for_path(p) == r.source_key)
                        {
                            return false;
                        }
                        let is_loading_idx = is_loading(r.index);
                        if !gate_ctx
                            .retention_for(r.index, is_loading_idx)
                            .should_retain()
                        {
                            return false;
                        }
                        crate::loader::profile_satisfies_display(
                            &r.decode_profile,
                            &display_for(r.index),
                        )
                    }
                    LoaderOutput::Preview(p) => {
                        if !files
                            .get(p.index)
                            .is_some_and(|path| source_key_for_path(path) == p.source_key)
                        {
                            crate::preload_debug!(
                                "[PreloadDebug][Stale] discard_preview idx={} stage={:?} reason=source_key_mismatch epoch={}",
                                p.index,
                                p.preview_bundle.stage(),
                                p.decode_profile.profile_epoch,
                            );
                            return false;
                        }
                        let is_loading_idx = is_loading(p.index);
                        let retention = gate_ctx.retention_for(p.index, is_loading_idx);
                        if !retention.should_retain() {
                            crate::preload_debug!(
                                "[PreloadDebug][Stale] discard_preview idx={} stage={:?} reason=retention_window current={} epoch={}",
                                p.index,
                                p.preview_bundle.stage(),
                                current,
                                p.decode_profile.profile_epoch,
                            );
                            return false;
                        }
                        let profile_ok = crate::loader::profile_satisfies_display(
                            &p.decode_profile,
                            &display_for(p.index),
                        );
                        if !profile_ok {
                            crate::preload_debug!(
                                "[PreloadDebug][Stale] discard_preview idx={} stage={:?} reason=profile_mismatch epoch={}",
                                p.index,
                                p.preview_bundle.stage(),
                                p.decode_profile.profile_epoch,
                            );
                        }
                        profile_ok
                    }
                    LoaderOutput::Refined { index, .. } => gate_ctx
                        .retention_for(*index, is_loading(*index))
                        .should_retain(),
                    LoaderOutput::Tile(t) => gate_ctx
                        .retention_for(t.index, is_loading(t.index))
                        .should_retain(),
                }
            });
    }

    pub(super) fn raw_hq_index_requires_hdr_plane(&self, index: usize) -> bool {
        raw_hq_index_requires_hdr_plane(&self.image_files, index, self.settings.raw_high_quality)
    }
}
fn current_image_has_loaded_asset(
    has_sdr_texture: bool,
    has_static_hdr: bool,
    has_hdr_tiled_source: bool,
    has_animation: bool,
) -> bool {
    has_sdr_texture || has_static_hdr || has_hdr_tiled_source || has_animation
}

fn hdr_fallback_asset_is_loaded(has_hdr_fallback: bool, has_hdr_plane: bool) -> bool {
    !has_hdr_fallback || has_hdr_plane
}

fn raw_hq_index_requires_hdr_plane(
    image_files: &[std::path::PathBuf],
    index: usize,
    raw_high_quality: bool,
) -> bool {
    raw_high_quality
        && image_files
            .get(index)
            .is_some_and(|p| crate::preload_debug::path_is_raw(p))
}

/// High-quality RAW navigation requires an HDR plane entry. Prefetch eviction may drop HDR while
/// leaving a bootstrap SDR texture or deferred CPU pixels; those still satisfy `has_loaded_asset`
/// but cannot run GPU demosaic or EV until the HDR cache is restored.
fn raw_hq_navigate_missing_hdr_plane(
    image_files: &[std::path::PathBuf],
    index: usize,
    raw_high_quality: bool,
    hdr_image_cache: &std::collections::HashMap<
        usize,
        std::sync::Arc<crate::hdr::types::HdrImageBuffer>,
    >,
    hdr_tiled_source_cache: &std::collections::HashMap<
        usize,
        std::sync::Arc<dyn crate::hdr::tiled::HdrTiledSource>,
    >,
) -> bool {
    if !raw_high_quality {
        return false;
    }
    if !image_files
        .get(index)
        .is_some_and(|p| crate::preload_debug::path_is_raw(p))
    {
        return false;
    }
    !hdr_image_cache.contains_key(&index) && !hdr_tiled_source_cache.contains_key(&index)
}

/// HQ RAW with an SDR bootstrap texture but no HDR cache entry yet (GPU demosaic pending).
#[cfg(any(test, feature = "preload-debug"))]
pub(crate) fn raw_hq_has_bootstrap_sdr_only(
    image_files: &[std::path::PathBuf],
    index: usize,
    raw_high_quality: bool,
    hdr_image_cache: &std::collections::HashMap<
        usize,
        std::sync::Arc<crate::hdr::types::HdrImageBuffer>,
    >,
    hdr_tiled_source_cache: &std::collections::HashMap<
        usize,
        std::sync::Arc<dyn crate::hdr::tiled::HdrTiledSource>,
    >,
    has_sdr_texture: bool,
    has_deferred_sdr: bool,
) -> bool {
    raw_hq_navigate_missing_hdr_plane(
        image_files,
        index,
        raw_high_quality,
        hdr_image_cache,
        hdr_tiled_source_cache,
    ) && (has_sdr_texture || has_deferred_sdr)
}

#[cfg(test)]
mod tiled_hq_preview_apply_tests {
    use super::{refined_preview_applies_to_tile_manager, tiled_existing_preview_stage};
    use crate::loader::{
        DecodeProfile, DisplayRequirements, LoadIntent, PreviewBundle, PreviewResult, PreviewStage,
        RenderShape,
    };
    use crate::settings::RawDemosaicMode;
    use crate::tile_cache::TileManager;
    use eframe::egui::{self, ColorImage, TextureOptions};
    use std::sync::Arc;

    fn sample_profile(epoch: u64) -> DecodeProfile {
        DecodeProfile {
            raw_high_quality: false,
            psd_hidden_layer_strategy: crate::settings::PsdHiddenLayerStrategy::Heuristic,
            raw_demosaic_mode: RawDemosaicMode::Cpu,
            output_mode: crate::hdr::types::HdrOutputMode::SdrToneMapped,
            ultra_hdr_decode_capacity: 1.0,
            render_shape: RenderShape::Tiled,
            load_intent: LoadIntent::NeighborPrefetch,
            profile_epoch: epoch,
        }
    }

    fn sample_display() -> DisplayRequirements {
        DisplayRequirements {
            raw_high_quality: false,
            psd_hidden_layer_strategy: crate::settings::PsdHiddenLayerStrategy::Heuristic,
            raw_demosaic_mode: RawDemosaicMode::Cpu,
            output_mode: crate::hdr::types::HdrOutputMode::SdrToneMapped,
            ultra_hdr_decode_capacity: 1.0,
            render_shape: RenderShape::Tiled,
            load_intent: LoadIntent::Current,
            device_id: None,
        }
    }

    #[test]
    fn refined_preview_applies_when_profile_epoch_differs_but_display_matches() {
        struct EmptySource;
        impl crate::loader::TiledImageSource for EmptySource {
            fn width(&self) -> u32 {
                1
            }
            fn height(&self) -> u32 {
                1
            }
            fn extract_tile(&self, _: u32, _: u32, w: u32, h: u32) -> Arc<Vec<u8>> {
                Arc::new(vec![0; (w * h * 4) as usize])
            }
            fn generate_preview(&self, max_w: u32, max_h: u32) -> (u32, u32, Vec<u8>) {
                (max_w, max_h, vec![0; (max_w * max_h * 4) as usize])
            }
            fn full_pixels(&self) -> Option<Arc<Vec<u8>>> {
                None
            }
        }
        let mut tm = TileManager::with_source(
            3,
            sample_profile(2),
            Arc::new(EmptySource) as Arc<dyn crate::loader::TiledImageSource>,
        );
        tm.image_index = 3;
        let update = PreviewResult {
            index: 3,
            decode_profile: sample_profile(1),
            source_key: 0,
            preview_bundle: PreviewBundle::refined(),
            error: None,
            cpu_demosaic_ms: None,
            raw_bootstrap_osd: None,
            sdr_texture_tag: None,
        };
        assert!(refined_preview_applies_to_tile_manager(
            &tm,
            &update,
            &sample_display()
        ));
    }

    #[test]
    fn bootstrap_preview_stage_is_initial_not_refined() {
        let ctx = egui::Context::default();
        let color_image = ColorImage::from_rgba_unmultiplied([512, 164], &vec![0u8; 512 * 164 * 4]);
        let handle = ctx.load_texture("boot", color_image, TextureOptions::LINEAR);
        let mut cache = crate::loader::TextureCache::new(4);
        cache.insert(
            0,
            handle,
            crate::loader::TextureCacheInsert {
                orig_w: 69_536,
                orig_h: 22_230,
                needs_tile_manager: true,
                buffer_tag: crate::loader::TexturePreviewBufferTag::TiledBootstrap,
                stage: PreviewStage::Initial,
                current_index: 0,
                total_count: 10,
            },
        );
        assert_eq!(
            tiled_existing_preview_stage(&cache, 0, true),
            Some(PreviewStage::Initial)
        );
    }

    #[test]
    fn on_demand_sdr_tag_does_not_satisfy_tiled_hq_gate() {
        use crate::loader::{PreviewStage, TexturePreviewBufferTag};
        assert!(
            !TexturePreviewBufferTag::TiledOnDemandSdr
                .satisfies_tiled_sdr_hq(PreviewStage::Refined)
        );
        assert!(
            TexturePreviewBufferTag::TiledRefinedLoader
                .satisfies_tiled_sdr_hq(PreviewStage::Refined)
        );
    }

    #[test]
    fn hq_cached_preview_stage_is_refined() {
        let ctx = egui::Context::default();
        let color_image =
            ColorImage::from_rgba_unmultiplied([1024, 328], &vec![0u8; 1024 * 328 * 4]);
        let handle = ctx.load_texture("hq", color_image, TextureOptions::LINEAR);
        let mut cache = crate::loader::TextureCache::new(4);
        cache.insert(
            0,
            handle,
            crate::loader::TextureCacheInsert {
                orig_w: 69_536,
                orig_h: 22_230,
                needs_tile_manager: true,
                buffer_tag: crate::loader::TexturePreviewBufferTag::TiledRefinedLoader,
                stage: PreviewStage::Refined,
                current_index: 0,
                total_count: 10,
            },
        );
        assert_eq!(
            tiled_existing_preview_stage(&cache, 0, true),
            Some(PreviewStage::Refined)
        );
    }
}

#[cfg(test)]
mod prefer_sdr_bootstrap_while_raw_gpu_demosaic_pending_tests {
    use super::prefer_sdr_bootstrap_while_raw_gpu_demosaic_pending;
    use crate::hdr::types::HdrImageMetadata;
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;

    fn gpu_raw_pending_hdr() -> Arc<crate::hdr::types::HdrImageBuffer> {
        let metadata = HdrImageMetadata {
            raw_gpu_source: Some(crate::hdr::types::RawGpuSource {
                raw_width: 4,
                raw_height: 4,
                width: 4,
                height: 4,
                raw_pixels: Arc::new(vec![0; 16]),
                black_level: [0.0; 4],
                cfa_scale: [1.0; 4],
                rgb_cam: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                maximum: 65535.0,
                bayer_pattern: [0, 1, 1, 2],
                scene_color_scale: [1.0, 1.0, 1.0],
                demosaic_method: crate::settings::RawDemosaicMethod::Ppg,
                bootstrap_preview: Some(crate::loader::DecodedImage::new(2, 2, vec![1; 16])),
            }),
            ..Default::default()
        };
        Arc::new(crate::hdr::types::HdrImageBuffer {
            width: 4,
            height: 4,
            format: crate::hdr::types::HdrPixelFormat::Rgba32Float,
            color_space: crate::hdr::types::HdrColorSpace::LinearSrgb,
            metadata,
            rgba_f32: Arc::new(Vec::new()),
        })
    }

    #[test]
    fn prefers_sdr_while_gpu_demosaic_still_pending() {
        let hdr = gpu_raw_pending_hdr();
        let mut pending = HashSet::from([0usize]);
        let baked = HashSet::new();
        let cache = HashMap::from([(0usize, hdr)]);
        assert!(prefer_sdr_bootstrap_while_raw_gpu_demosaic_pending(
            0, &pending, &baked, &cache, true, false,
        ));
        pending.remove(&0);
        assert!(!prefer_sdr_bootstrap_while_raw_gpu_demosaic_pending(
            0, &pending, &baked, &cache, true, false,
        ));
    }

    #[test]
    fn skips_sdr_bootstrap_when_gpu_demosaic_baked() {
        let hdr = gpu_raw_pending_hdr();
        let pending = HashSet::from([0usize]);
        let baked = HashSet::from([0usize]);
        let cache = HashMap::from([(0usize, hdr)]);
        assert!(!prefer_sdr_bootstrap_while_raw_gpu_demosaic_pending(
            0, &pending, &baked, &cache, true, false,
        ));
    }

    #[test]
    fn skips_sdr_bootstrap_when_hdr_plane_already_ready() {
        let mut hdr = gpu_raw_pending_hdr();
        Arc::make_mut(&mut hdr).rgba_f32 = Arc::new(vec![1.0; 4 * 4 * 4]);
        let pending = HashSet::from([0usize]);
        let baked = HashSet::new();
        let cache = HashMap::from([(0usize, hdr)]);
        assert!(!prefer_sdr_bootstrap_while_raw_gpu_demosaic_pending(
            0, &pending, &baked, &cache, true, true,
        ));
    }
}

#[cfg(test)]
mod animation_remainder_extends_existing_tests {
    use super::animation_remainder_extends_existing;

    #[test]
    fn accepts_bootstrap_to_full_sequence() {
        assert!(animation_remainder_extends_existing(1, 24));
    }

    #[test]
    fn rejects_equal_or_shrinking_frame_counts() {
        assert!(!animation_remainder_extends_existing(0, 10));
        assert!(!animation_remainder_extends_existing(10, 10));
        assert!(!animation_remainder_extends_existing(12, 8));
    }
}

#[cfg(test)]
mod raw_hq_navigate_missing_hdr_plane_tests {
    use super::raw_hq_navigate_missing_hdr_plane;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Arc;

    #[test]
    fn missing_hdr_plane_for_raw_hq_without_any_hdr_cache() {
        let files = vec![PathBuf::from("sample.CR2")];
        assert!(raw_hq_navigate_missing_hdr_plane(
            &files,
            0,
            true,
            &HashMap::new(),
            &HashMap::new(),
        ));
    }

    #[test]
    fn not_missing_when_static_hdr_cache_present() {
        let files = vec![PathBuf::from("sample.CR2")];
        let mut hdr_cache = HashMap::new();
        hdr_cache.insert(
            0,
            Arc::new(crate::hdr::types::HdrImageBuffer {
                width: 100,
                height: 100,
                format: crate::hdr::types::HdrPixelFormat::Rgba32Float,
                color_space: crate::hdr::types::HdrColorSpace::LinearSrgb,
                metadata: crate::hdr::types::HdrImageMetadata::from_color_space(
                    crate::hdr::types::HdrColorSpace::LinearSrgb,
                ),
                rgba_f32: Arc::new(vec![0.0; 100 * 100 * 4]),
            }),
        );
        assert!(!raw_hq_navigate_missing_hdr_plane(
            &files,
            0,
            true,
            &hdr_cache,
            &HashMap::new(),
        ));
    }

    #[test]
    fn ignores_non_raw_and_low_quality_paths() {
        let files = vec![PathBuf::from("sample.jpg")];
        assert!(!raw_hq_navigate_missing_hdr_plane(
            &files,
            0,
            true,
            &HashMap::new(),
            &HashMap::new(),
        ));
        assert!(!raw_hq_navigate_missing_hdr_plane(
            &files,
            0,
            false,
            &HashMap::new(),
            &HashMap::new(),
        ));
    }
}

pub(super) fn prefetch_circular_distance(
    current_index: usize,
    image_count: usize,
    candidate: usize,
) -> usize {
    if image_count == 0 {
        return usize::MAX;
    }
    let dist_forward = (candidate + image_count - current_index) % image_count;
    let dist_backward = (current_index + image_count - candidate) % image_count;
    dist_forward.min(dist_backward)
}

fn prefetch_window_contains(
    current_index: usize,
    image_count: usize,
    candidate: usize,
    max_distance: usize,
) -> bool {
    prefetch_circular_distance(current_index, image_count, candidate) <= max_distance
}

#[cfg(test)]
mod prefetch_circular_distance_tests {
    use super::prefetch_circular_distance;

    #[test]
    fn wraps_correctly() {
        assert_eq!(prefetch_circular_distance(0, 10, 5), 5);
        assert_eq!(prefetch_circular_distance(9, 10, 0), 1);
        assert_eq!(prefetch_circular_distance(0, 10, 9), 1);
    }
}

fn first_cached_hdr_still_for_index(
    hdr_image_cache: &HashMap<usize, Arc<crate::hdr::types::HdrImageBuffer>>,
    animation_cache: &HashMap<usize, AnimationPlayback>,
    pending_anim_frames: &HashMap<usize, PendingAnimUpload>,
    index: usize,
) -> Option<Arc<crate::hdr::types::HdrImageBuffer>> {
    if let Some(image) = hdr_image_cache.get(&index) {
        return Some(Arc::clone(image));
    }
    if let Some(anim) = animation_cache.get(&index)
        && let Some(frame) = anim.hdr_frames.as_ref().and_then(|frames| frames.first())
    {
        return Some(Arc::clone(frame));
    }
    pending_anim_frames.get(&index).and_then(|pending| {
        pending
            .hdr_frames
            .as_ref()
            .and_then(|frames| frames.first())
            .cloned()
    })
}

/// Returns the best available HDR still for `index`.
///
/// Priority:
/// 1. Static HDR from `hdr_image_cache` / `animation_cache` / `pending_anim_frames`
///    (full-resolution; already used by the Phase 1 static transition path).
/// 2. Tiled HDR downsampled preview from `hdr_tiled_preview_cache`.
/// 3. In-memory `current_hdr_tiled_preview` as a last-resort fallback when not yet cached.
///
/// Returns `None` when none of the above are available — the transition degrades gracefully
/// (no previous-image background is shown), matching existing behaviour.
fn first_cached_hdr_or_tiled_preview_for_index(
    hdr_image_cache: &HashMap<usize, Arc<crate::hdr::types::HdrImageBuffer>>,
    animation_cache: &HashMap<usize, AnimationPlayback>,
    pending_anim_frames: &HashMap<usize, PendingAnimUpload>,
    hdr_tiled_preview_cache: &HashMap<usize, Arc<crate::hdr::types::HdrImageBuffer>>,
    current_hdr_tiled_preview: Option<&crate::app::CurrentHdrImage>,
    index: usize,
) -> Option<Arc<crate::hdr::types::HdrImageBuffer>> {
    first_cached_hdr_still_for_index(hdr_image_cache, animation_cache, pending_anim_frames, index)
        .or_else(|| hdr_tiled_preview_cache.get(&index).cloned())
        .or_else(|| {
            current_hdr_tiled_preview
                .and_then(|curr| curr.image_for_index(index))
                .cloned()
        })
}

fn prefetch_animation_upload_index(
    pending_anim_frames: &HashMap<usize, PendingAnimUpload>,
    current_index: usize,
) -> Option<usize> {
    if pending_anim_frames.contains_key(&current_index) {
        Some(current_index)
    } else {
        pending_anim_frames.keys().next().copied()
    }
}

fn find_index_for_path_impl(image_files: &[PathBuf], path: &std::path::Path) -> Option<usize> {
    // Fast path: try direct path comparison first (no syscalls)
    let found = image_files.iter().position(|p| p == path);
    found.or_else(|| {
        // Fallback: canonicalize only the target, then compare
        // with case-insensitive file names to handle path variations
        // without calling canonicalize() on every file in the list.
        let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let target_name = target
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase());
        image_files.iter().position(|p| {
            if let Some(ref tn) = target_name
                && let Some(name) = p.file_name()
                && name.to_string_lossy().to_lowercase() == *tn
            {
                return p.parent() == target.parent()
                    || p.canonicalize().ok().as_ref() == Some(&target);
            }
            false
        })
    })
}

#[cfg(test)]
pub(crate) mod tests;
