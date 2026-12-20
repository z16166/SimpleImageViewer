use core::{num::NonZeroU64, ops::Range};
use std::borrow::Cow;

use ahash::HashMap;
use bytemuck::Zeroable as _;
use epaint::{PaintCallbackInfo, Primitive, Vertex, emath::NumExt as _};

use wgpu::util::DeviceExt as _;

// --- SimpleImageViewer patch (egui-wgpu `renderer.rs`) ---
//
// Symptom: panic in `Renderer::update_buffers` — "Failed to create staging buffer for
// index/vertex data" even when the GPU buffer capacity exceeds the required size.
//
// Cause: Detached navigation uses egui multi-viewport; all viewports share one
// `egui_wgpu::Renderer`. Two `update_buffers` calls in the same frame can exhaust the
// queue staging ring so `queue.write_buffer_with()` returns `None` (not OOM). Reproduced on
// Linux Detached mode (also seen over X11 forwarding / software wgpu backends).
//
// Fix: `queue_write_with_fallback` — try staging copy, `queue.submit([])` + retry, then
// `queue.write_buffer`. Replaces upstream panic on `write_buffer_with == None` in the index
// and vertex upload blocks below. Pair with the eframe `run.rs` RepaintNow patch.
//
// Upgrade: after bumping egui-wgpu, diff `update_buffers()` index/vertex upload; re-apply
// this helper and call sites if upstream still panics. Related upstream: egui #7840, #7434.
//
/// Upload into a GPU buffer via staging memory when possible; flush/retry and fall back to
/// [`Queue::write_buffer`] when staging is unavailable (shared renderer across viewports,
/// software backends, X11 forwarding, etc.).
fn queue_write_with_fallback(
    queue: &wgpu::Queue,
    buffer: &wgpu::Buffer,
    size: NonZeroU64,
    label: &'static str,
    mut write: impl FnMut(&mut [u8]),
) {
    let mut data = vec![0u8; size.get() as usize];
    write(&mut data);

    if try_queue_copy_from_slice(queue, buffer, size, &data) {
        return;
    }
    queue.submit([]);
    if try_queue_copy_from_slice(queue, buffer, size, &data) {
        return;
    }
    log::warn!(
        "write_buffer_with failed for {label} ({} bytes); falling back to write_buffer",
        size.get()
    );
    queue.write_buffer(buffer, 0, &data);
}

fn try_queue_copy_from_slice(
    queue: &wgpu::Queue,
    buffer: &wgpu::Buffer,
    size: NonZeroU64,
    data: &[u8],
) -> bool {
    let Some(mut staging) = queue.write_buffer_with(buffer, 0, size) else {
        return false;
    };
    staging.slice(..).copy_from_slice(data);
    true
}

pub fn egui_framebuffer_shader_entry_point(
    output_color_format: wgpu::TextureFormat,
    rgb10a2_pq_framebuffer: bool,
) -> &'static str {
    if output_color_format == wgpu::TextureFormat::Rgb10a2Unorm && rgb10a2_pq_framebuffer {
        "fs_main_pq_framebuffer"
    } else if output_color_format == wgpu::TextureFormat::Rgb10a2Unorm {
        "fs_main_gamma22_hdr_framebuffer"
    } else if egui_framebuffer_expects_linear_writes(output_color_format) {
        "fs_main_linear_framebuffer"
    } else {
        "fs_main_gamma_framebuffer"
    }
}

/// Diffuse white (nits) for PQ UI output; matches SimpleImageViewer tone-map defaults.
const EGUI_PQ_SDR_WHITE_NITS: f32 = 203.0;

pub fn egui_framebuffer_expects_pq_writes(
    output_color_format: wgpu::TextureFormat,
    rgb10a2_pq_framebuffer: bool,
) -> bool {
    output_color_format == wgpu::TextureFormat::Rgb10a2Unorm && rgb10a2_pq_framebuffer
}

pub fn egui_framebuffer_expects_gamma22_hdr_writes(
    output_color_format: wgpu::TextureFormat,
    rgb10a2_pq_framebuffer: bool,
) -> bool {
    output_color_format == wgpu::TextureFormat::Rgb10a2Unorm && !rgb10a2_pq_framebuffer
}

fn gamma22_electrical_from_srgb_gamma(channel: f32, display_scale: f32) -> f32 {
    let linear = srgb_gamma_channel_to_linear(channel);
    let mapped = linear / (1.0 + linear.max(0.0));
    let peak = (mapped * display_scale).clamp(0.0, 1.0);
    peak.powf(1.0 / 2.2)
}

/// Returns `true` when the supplied swap-chain/framebuffer format expects
/// colors to be written in linear color space (i.e. the `egui` fragment
/// shader variant that converts gamma sRGB inputs to linear will be bound).
///
/// This is the case for:
/// * any sRGB-aware format (e.g. `Bgra8UnormSrgb`) — the hardware gamma
///   encoder applies `linear → sRGB` on store, so shaders and clear values
///   must be linear.
/// * floating-point formats used for Windows scRGB HDR swap chains
///   (`Rgba16Float`, `Rgba32Float`) — DWM interprets stored values directly
///   as scRGB linear, so shaders and clear values must be linear.
///
/// For plain `Bgra8Unorm` / `Rgba8Unorm` etc., the framebuffer is treated
/// as gamma-encoded by the display compositor, so gamma-encoded values are
/// written as-is.
pub fn egui_framebuffer_expects_linear_writes(output_color_format: wgpu::TextureFormat) -> bool {
    output_color_format.is_srgb()
        || matches!(
            output_color_format,
            wgpu::TextureFormat::Rgba16Float | wgpu::TextureFormat::Rgba32Float
        )
}

/// Converts a single sRGB-gamma channel value in `[0, 1]` to its linear
/// counterpart using the canonical sRGB EOTF. Values outside `[0, 1]` are
/// passed through unchanged so scRGB HDR over-brights (e.g. from a user
/// supplying `clear_color = [2.0, 2.0, 2.0, 1.0]` for an in-game flash) are
/// preserved.
///
/// Matches `linear_from_gamma_rgb()` in `egui.wgsl` so the color of a raw
/// `LoadOp::Clear` on a linear/float framebuffer matches colors that went
/// through the egui fragment shader.
#[inline]
pub fn srgb_gamma_channel_to_linear(x: f32) -> f32 {
    if !x.is_finite() {
        return x;
    }
    if x < 0.0 || x > 1.0 {
        return x;
    }
    if x <= 0.040_449_937 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

fn display_linear_nits_to_pq(nits: f32) -> f32 {
    const M1: f32 = 2610.0 / 16384.0;
    const M2: f32 = 2523.0 / 32.0;
    const C1: f32 = 3424.0 / 4096.0;
    const C2: f32 = 2413.0 / 128.0;
    const C3: f32 = 2392.0 / 128.0;
    const PQ_REFERENCE_LUMINANCE_NITS: f32 = 10000.0;

    if !nits.is_finite() {
        return nits;
    }
    let normalized = nits.max(0.0) / PQ_REFERENCE_LUMINANCE_NITS;
    let lm1 = normalized.powf(M1);
    let num = C1 + C2 * lm1;
    let den = 1.0 + C3 * lm1;
    (num / den).powf(M2)
}

/// Boost applied to a linearized clear. Only float scRGB targets use it;
/// `*UnormSrgb` already treats 1.0 as SDR white.
#[inline]
pub(crate) fn scrgb_clear_rgb_scale(
    output_color_format: wgpu::TextureFormat,
    live_scale: f32,
) -> f32 {
    if crate::scrgb_float_framebuffer(output_color_format) {
        crate::sanitized_scrgb_output_scale(live_scale)
    } else {
        1.0
    }
}

/// Transforms the `clear_color` that `eframe` supplies (sRGB gamma RGB +
/// straight alpha) into the color space expected by the current swap-chain
/// format, matching the conversion the egui fragment shader performs for
/// regular UI geometry. Without this, a `LoadOp::Clear` on an `Rgba16Float`
/// (scRGB) swap chain would write gamma-encoded values as if they were
/// linear, making the panel background ~8× too bright on Windows HDR
/// displays.
pub fn clear_color_for_framebuffer_format(
    clear_color: [f32; 4],
    output_color_format: wgpu::TextureFormat,
    rgb10a2_pq_framebuffer: bool,
    gamma22_display_scale: f32,
) -> [f32; 4] {
    if egui_framebuffer_expects_pq_writes(output_color_format, rgb10a2_pq_framebuffer) {
        let linear = [
            srgb_gamma_channel_to_linear(clear_color[0]),
            srgb_gamma_channel_to_linear(clear_color[1]),
            srgb_gamma_channel_to_linear(clear_color[2]),
        ];
        return [
            display_linear_nits_to_pq(linear[0] * EGUI_PQ_SDR_WHITE_NITS),
            display_linear_nits_to_pq(linear[1] * EGUI_PQ_SDR_WHITE_NITS),
            display_linear_nits_to_pq(linear[2] * EGUI_PQ_SDR_WHITE_NITS),
            clear_color[3],
        ];
    }
    if egui_framebuffer_expects_gamma22_hdr_writes(output_color_format, rgb10a2_pq_framebuffer) {
        let scale = gamma22_display_scale.max(0.0);
        return [
            gamma22_electrical_from_srgb_gamma(clear_color[0], scale),
            gamma22_electrical_from_srgb_gamma(clear_color[1], scale),
            gamma22_electrical_from_srgb_gamma(clear_color[2], scale),
            clear_color[3],
        ];
    }
    if egui_framebuffer_expects_linear_writes(output_color_format) {
        // Float scRGB only. `*UnormSrgb` already encodes 1.0 as SDR white in 8 bits;
        // boosting those clears would blow out the SDR swap chain.
        let scale = scrgb_clear_rgb_scale(output_color_format, crate::scrgb_output_scale());
        [
            srgb_gamma_channel_to_linear(clear_color[0]) * scale,
            srgb_gamma_channel_to_linear(clear_color[1]) * scale,
            srgb_gamma_channel_to_linear(clear_color[2]) * scale,
            clear_color[3],
        ]
    } else {
        clear_color
    }
}

// Only implements Send + Sync on wasm32 in order to allow storing wgpu resources on the type map.
#[cfg(not(all(
    target_arch = "wasm32",
    not(feature = "fragile-send-sync-non-atomic-wasm"),
)))]
/// You can use this for storage when implementing [`CallbackTrait`].
pub type CallbackResources = type_map::concurrent::TypeMap;
#[cfg(all(
    target_arch = "wasm32",
    not(feature = "fragile-send-sync-non-atomic-wasm"),
))]
/// You can use this for storage when implementing [`CallbackTrait`].
pub type CallbackResources = type_map::TypeMap;

/// You can use this to do custom [`wgpu`] rendering in an egui app.
///
/// Implement [`CallbackTrait`] and call [`Callback::new_paint_callback`].
///
/// This can be turned into a [`epaint::PaintCallback`] and [`epaint::Shape`].
pub struct Callback(Box<dyn CallbackTrait>);

impl Callback {
    /// Creates a new [`epaint::PaintCallback`] from a callback trait instance.
    pub fn new_paint_callback(
        rect: epaint::emath::Rect,
        callback: impl CallbackTrait + 'static,
    ) -> epaint::PaintCallback {
        epaint::PaintCallback {
            rect,
            callback: std::sync::Arc::new(Self(Box::new(callback))),
        }
    }
}

/// A callback trait that can be used to compose an [`epaint::PaintCallback`] via [`Callback`]
/// for custom WGPU rendering.
///
/// Callbacks in [`Renderer`] are done in three steps:
/// * [`CallbackTrait::prepare`]: called for all registered callbacks before the main egui render pass.
/// * [`CallbackTrait::finish_prepare`]: called for all registered callbacks after all callbacks finished calling prepare.
/// * [`CallbackTrait::paint`]: called for all registered callbacks during the main egui render pass.
///
/// Each callback has access to an instance of [`CallbackResources`] that is stored in the [`Renderer`].
/// This can be used to store wgpu resources that need to be accessed during the [`CallbackTrait::paint`] step.
///
/// The callbacks implementing [`CallbackTrait`] itself must always be Send + Sync, but resources stored in
/// [`Renderer::callback_resources`] are not required to implement Send + Sync when building for wasm.
/// (this is because wgpu stores references to the JS heap in most of its resources which can not be shared with other threads).
///
///
/// # Command submission
///
/// ## Command Encoder
///
/// The passed-in [`wgpu::CommandEncoder`] is egui's and can be used directly to register
/// wgpu commands for simple use cases.
/// This allows reusing the same [`wgpu::CommandEncoder`] for all callbacks and egui
/// rendering itself.
///
/// ## Command Buffers
///
/// For more complicated use cases, one can also return a list of arbitrary
/// [`wgpu::CommandBuffer`]s and have complete control over how they get created and fed.
/// In particular, this gives an opportunity to parallelize command registration and
/// prevents a faulty callback from poisoning the main wgpu pipeline.
///
/// When using eframe, the main egui command buffer, as well as all user-defined
/// command buffers returned by this function, are guaranteed to all be submitted
/// at once in a single call.
///
/// Command Buffers returned by [`CallbackTrait::finish_prepare`] will always be issued *after*
/// those returned by [`CallbackTrait::prepare`].
/// Order within command buffers returned by [`CallbackTrait::prepare`] is dependent
/// on the order the respective [`epaint::Shape::Callback`]s were submitted in.
///
/// # Example
///
/// See the [`custom3d_wgpu`](https://github.com/emilk/egui/blob/main/crates/egui_demo_app/src/apps/custom3d_wgpu.rs) demo source for a detailed usage example.
pub trait CallbackTrait: Send + Sync {
    fn prepare(
        &self,
        _device: &wgpu::Device,
        _queue: &wgpu::Queue,
        _screen_descriptor: &ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        _callback_resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        Vec::new()
    }

    /// Called after all [`CallbackTrait::prepare`] calls are done.
    fn finish_prepare(
        &self,
        _device: &wgpu::Device,
        _queue: &wgpu::Queue,
        _egui_encoder: &mut wgpu::CommandEncoder,
        _callback_resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        Vec::new()
    }

    /// Called after all [`CallbackTrait::finish_prepare`] calls are done.
    ///
    /// It is given access to the [`wgpu::RenderPass`] so that it can issue draw commands
    /// into the same [`wgpu::RenderPass`] that is used for all other egui elements.
    fn paint(
        &self,
        info: PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &CallbackResources,
    );
}

/// Information about the screen used for rendering.
#[derive(Clone, Copy)]
pub struct ScreenDescriptor {
    /// Size of the window in physical pixels.
    pub size_in_pixels: [u32; 2],

    /// High-DPI scale factor (pixels per point).
    pub pixels_per_point: f32,
}

impl ScreenDescriptor {
    /// size in "logical" points
    fn screen_size_in_points(&self) -> [f32; 2] {
        [
            self.size_in_pixels[0] as f32 / self.pixels_per_point,
            self.size_in_pixels[1] as f32 / self.pixels_per_point,
        ]
    }
}

/// Uniform buffer used when rendering.
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct UniformBuffer {
    screen_size_in_points: [f32; 2],
    dithering: u32,
    predictable_texture_filtering: u32,
    gamma22_display_scale: f32,
    /// Matches `scrgb_output_scale` in `egui.wgsl`. 1.0 = 80-nit scRGB reference.
    scrgb_output_scale: f32,
    /// Matches `_ubo_align_pad` in `egui.wgsl`; 32-byte UBO for ANGLE/D3D11 alignment rules.
    _ubo_align_pad: [u32; 2],
}

const _: () = assert!(std::mem::size_of::<UniformBuffer>() == 32);

struct SlicedBuffer {
    buffer: wgpu::Buffer,
    slices: Vec<Range<usize>>,
    capacity: wgpu::BufferAddress,
}

pub struct Texture {
    /// The texture may be None if the `TextureId` is just a handle to a user-provided bind-group.
    pub texture: Option<wgpu::Texture>,

    /// Bindgroup for the texture + sampler.
    pub bind_group: wgpu::BindGroup,

    /// Options describing the sampler used in the bind group. This may be None if the `TextureId`
    /// is just a handle to a user-provided bind-group.
    pub options: Option<epaint::textures::TextureOptions>,
}

/// Ways to configure [`Renderer`] during creation.
#[derive(Clone, Copy, Debug)]
pub struct RendererOptions {
    /// Set the level of the multisampling anti-aliasing (MSAA).
    ///
    /// Must be a power-of-two. Higher = more smooth 3D.
    ///
    /// A value of `0` or `1` turns it off (default).
    ///
    /// `egui` already performs anti-aliasing via "feathering"
    /// (controlled by [`egui::epaint::TessellationOptions`]),
    /// but if you are embedding 3D in egui you may want to turn on multisampling.
    pub msaa_samples: u32,

    /// What format to use for the depth and stencil buffers,
    /// e.g. [`wgpu::TextureFormat::Depth32FloatStencil8`].
    ///
    /// egui doesn't need depth/stencil, so the default value is `None` (no depth or stancil buffers).
    pub depth_stencil_format: Option<wgpu::TextureFormat>,

    /// Controls whether to apply dithering to minimize banding artifacts.
    ///
    /// Dithering assumes an sRGB output and thus will apply noise to any input value that lies between
    /// two 8bit values after applying the sRGB OETF function, i.e. if it's not a whole 8bit value in "gamma space".
    /// This means that only inputs from texture interpolation and vertex colors should be affected in practice.
    ///
    /// Defaults to true.
    pub dithering: bool,

    /// Perform texture filtering in software?
    ///
    /// This is useful when you want predictable rendering across
    /// different hardware, e.g. for kittest snapshots.
    ///
    /// Default is `false`.
    ///
    /// See also <https://github.com/emilk/egui/issues/5295>.
    pub predictable_texture_filtering: bool,
}

impl RendererOptions {
    /// Set options that produce the most predicatable output.
    ///
    /// Useful for image snapshot tests.
    pub const PREDICTABLE: Self = Self {
        msaa_samples: 1,
        depth_stencil_format: None,
        dithering: false,
        predictable_texture_filtering: true,
    };
}

impl Default for RendererOptions {
    fn default() -> Self {
        Self {
            msaa_samples: 0,
            depth_stencil_format: None,
            dithering: true,
            predictable_texture_filtering: false,
        }
    }
}

/// Renderer for a egui based GUI.
pub struct Renderer {
    pipeline: wgpu::RenderPipeline,

    /// Draws [`Primitive::Clear`]: overwrites the pixels inside the scissor rect with transparent
    /// black, without blending.
    clear_pipeline: wgpu::RenderPipeline,

    /// The format the current `pipeline` is compiled against. We need this so
    /// [`Renderer::recreate_pipeline_for_target_format`] can short-circuit on
    /// no-op requests.
    output_color_format: wgpu::TextureFormat,
    /// When true and `output_color_format` is `Rgb10a2Unorm`, UI is PQ-encoded
    /// for HDR10 compositors; KWin KMS HDR offload expects gamma 2.2 instead.
    rgb10a2_pq_framebuffer: bool,
    gamma22_display_scale: f32,

    index_buffer: SlicedBuffer,
    vertex_buffer: SlicedBuffer,

    uniform_buffer: wgpu::Buffer,
    previous_uniform_buffer_content: UniformBuffer,
    uniform_bind_group: wgpu::BindGroup,
    /// Persisted so the egui pipeline can be rebuilt for a new target format
    /// at runtime (HDR ↔ SDR monitor switch) without dropping the rest of
    /// the renderer state (textures, samplers, callback resources).
    uniform_bind_group_layout: wgpu::BindGroupLayout,
    texture_bind_group_layout: wgpu::BindGroupLayout,

    /// Uniform buffers each holding a single `u32` of texture flags
    /// (see [`texture_flags`]), indexed by that flag value.
    /// Read by the shader when `predictable_texture_filtering` is on.
    texture_flag_buffers: [wgpu::Buffer; NUM_TEXTURE_FLAGS],

    /// Map of egui texture IDs to textures and their associated bindgroups (texture view +
    /// sampler). The texture may be None if the `TextureId` is just a handle to a user-provided
    /// sampler.
    textures: HashMap<epaint::TextureId, Texture>,
    next_user_texture_id: u64,
    samplers: HashMap<epaint::textures::TextureOptions, wgpu::Sampler>,

    options: RendererOptions,

    /// Storage for resources shared with all invocations of [`CallbackTrait`]'s methods.
    ///
    /// See also [`CallbackTrait`].
    pub callback_resources: CallbackResources,
}

impl Renderer {
    /// Creates a renderer for a egui UI.
    ///
    /// `output_color_format` should preferably be [`wgpu::TextureFormat::Rgba8Unorm`] or
    /// [`wgpu::TextureFormat::Bgra8Unorm`], i.e. in gamma-space.
    pub fn new(
        device: &wgpu::Device,
        output_color_format: wgpu::TextureFormat,
        options: RendererOptions,
    ) -> Self {
        profiling::function_scope!();

        let uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("egui_uniform_buffer"),
            contents: bytemuck::cast_slice(&[UniformBuffer {
                screen_size_in_points: [0.0, 0.0],
                dithering: u32::from(options.dithering),
                predictable_texture_filtering: u32::from(options.predictable_texture_filtering),
                gamma22_display_scale: 1.0,
                scrgb_output_scale: 1.0,
                _ubo_align_pad: [0, 0],
            }]),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let uniform_bind_group_layout = {
            profiling::scope!("create_bind_group_layout");
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("egui_uniform_bind_group_layout"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        has_dynamic_offset: false,
                        min_binding_size: NonZeroU64::new(
                            core::mem::size_of::<UniformBuffer>() as _
                        ),
                        ty: wgpu::BufferBindingType::Uniform,
                    },
                    count: None,
                }],
            })
        };

        let uniform_bind_group = {
            profiling::scope!("create_bind_group");
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("egui_uniform_bind_group"),
                layout: &uniform_bind_group_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &uniform_buffer,
                        offset: 0,
                        size: None,
                    }),
                }],
            })
        };

        let texture_bind_group_layout = {
            profiling::scope!("create_bind_group_layout");
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("egui_texture_bind_group_layout"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            multisampled: false,
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            has_dynamic_offset: false,
                            min_binding_size: NonZeroU64::new(
                                (core::mem::size_of::<u32>() * 4) as _,
                            ),
                            ty: wgpu::BufferBindingType::Uniform,
                        },
                        count: None,
                    },
                ],
            })
        };

        let texture_flag_buffers = core::array::from_fn::<_, NUM_TEXTURE_FLAGS, _>(|flag| {
            let flag = flag as u32;
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some(&format!("egui_texture_flags_{flag}")),
                contents: bytemuck::bytes_of(&[flag, 0, 0, 0]),
                usage: wgpu::BufferUsages::UNIFORM,
            })
        });

        let pipeline = create_egui_pipeline(
            device,
            output_color_format,
            false,
            &options,
            &uniform_bind_group_layout,
            &texture_bind_group_layout,
        );

        let clear_pipeline = create_clear_pipeline(device, output_color_format, &options);

        const VERTEX_BUFFER_START_CAPACITY: wgpu::BufferAddress =
            (core::mem::size_of::<Vertex>() * 1024) as _;
        const INDEX_BUFFER_START_CAPACITY: wgpu::BufferAddress =
            (core::mem::size_of::<u32>() * 1024 * 3) as _;

        Self {
            pipeline,
            clear_pipeline,
            output_color_format,
            rgb10a2_pq_framebuffer: false,
            gamma22_display_scale: 1.0,
            vertex_buffer: SlicedBuffer {
                buffer: create_vertex_buffer(device, VERTEX_BUFFER_START_CAPACITY),
                slices: Vec::with_capacity(64),
                capacity: VERTEX_BUFFER_START_CAPACITY,
            },
            index_buffer: SlicedBuffer {
                buffer: create_index_buffer(device, INDEX_BUFFER_START_CAPACITY),
                slices: Vec::with_capacity(64),
                capacity: INDEX_BUFFER_START_CAPACITY,
            },
            uniform_buffer,
            // Buffers on wgpu are zero initialized, so this is indeed its current state!
            previous_uniform_buffer_content: UniformBuffer::zeroed(),
            uniform_bind_group,
            uniform_bind_group_layout,
            texture_bind_group_layout,
            texture_flag_buffers,
            textures: HashMap::default(),
            next_user_texture_id: 0,
            samplers: HashMap::default(),
            options,
            callback_resources: CallbackResources::default(),
        }
    }

    /// Hot-swap the egui render pipeline to a new surface target format.
    ///
    /// This is a downstream patch on top of upstream egui-wgpu that lets the
    /// painter rebuild *only* the pipeline (and the cached output color
    /// format) when the application asks for a different surface format at
    /// runtime — typically because the window moved between an HDR and an
    /// SDR monitor and the swap chain needs to switch between
    /// `Rgba16Float` and `Bgra8Unorm`.
    ///
    /// All non-pipeline state (textures, samplers, vertex/index buffers,
    /// uniform buffer, callback resources) is preserved, so already-uploaded
    /// egui textures (fonts, UI atlases) survive the swap and the next frame
    /// only needs to push delta updates as usual.
    ///
    /// No-op when `output_color_format` already matches the current pipeline.
    pub fn recreate_pipeline_for_target_format(
        &mut self,
        device: &wgpu::Device,
        output_color_format: wgpu::TextureFormat,
        rgb10a2_pq_framebuffer: Option<bool>,
    ) {
        let pq = rgb10a2_pq_framebuffer.unwrap_or(self.rgb10a2_pq_framebuffer);
        if self.output_color_format == output_color_format && self.rgb10a2_pq_framebuffer == pq {
            return;
        }
        let format_changed = self.output_color_format != output_color_format;
        self.pipeline = create_egui_pipeline(
            device,
            output_color_format,
            pq,
            &self.options,
            &self.uniform_bind_group_layout,
            &self.texture_bind_group_layout,
        );
        if format_changed {
            // `clear_pipeline` is compiled against the surface format too.
            self.clear_pipeline = create_clear_pipeline(device, output_color_format, &self.options);
        }
        self.output_color_format = output_color_format;
        self.rgb10a2_pq_framebuffer = pq;
    }

    /// Whether PQ-encoded UI writes are active for `Rgb10a2Unorm`.
    pub fn rgb10a2_pq_framebuffer(&self) -> bool {
        self.rgb10a2_pq_framebuffer
    }

    pub fn gamma22_display_scale(&self) -> f32 {
        self.gamma22_display_scale
    }

    pub fn set_gamma22_display_scale(&mut self, scale: f32) {
        self.gamma22_display_scale = scale.clamp(0.0, f32::MAX);
    }

    /// The surface target format the current pipeline is compiled against.
    pub fn output_color_format(&self) -> wgpu::TextureFormat {
        self.output_color_format
    }

    /// Executes the egui renderer onto an existing wgpu renderpass.
    ///
    /// Note that the lifetime of `render_pass` is `'static` which requires a call to [`wgpu::RenderPass::forget_lifetime`].
    /// This allows users to pass resources that live outside of the callback resources to the render pass.
    /// The render pass internally keeps all referenced resources alive as long as necessary.
    /// The only consequence of `forget_lifetime` is that any operation on the parent encoder will cause a runtime error
    /// instead of a compile time error.
    ///
    /// # Panic
    /// Always ensure that [`Renderer::update_buffers`] has been called otherwise calling [`Renderer::render`] will panic!
    pub fn render(
        &self,
        render_pass: &mut wgpu::RenderPass<'static>,
        paint_jobs: &[epaint::ClippedPrimitive],
        screen_descriptor: &ScreenDescriptor,
    ) {
        profiling::function_scope!();

        let pixels_per_point = screen_descriptor.pixels_per_point;
        let size_in_pixels = screen_descriptor.size_in_pixels;

        // Whether or not we need to reset the render pass because a paint callback has just
        // run.
        let mut needs_reset = true;

        let mut index_buffer_slices = self.index_buffer.slices.iter();
        let mut vertex_buffer_slices = self.vertex_buffer.slices.iter();

        for epaint::ClippedPrimitive {
            clip_rect,
            primitive,
        } in paint_jobs
        {
            if needs_reset {
                render_pass.set_viewport(
                    0.0,
                    0.0,
                    size_in_pixels[0] as f32,
                    size_in_pixels[1] as f32,
                    0.0,
                    1.0,
                );
                render_pass.set_pipeline(&self.pipeline);
                render_pass.set_bind_group(0, &self.uniform_bind_group, &[]);
                needs_reset = false;
            }

            {
                let rect = ScissorRect::new(clip_rect, pixels_per_point, size_in_pixels);

                if rect.width == 0 || rect.height == 0 {
                    // Skip rendering zero-sized clip areas.
                    if let Primitive::Mesh(_) = primitive {
                        // If this is a mesh, we need to advance the index and vertex buffer iterators:
                        index_buffer_slices
                            .next()
                            .expect("You must call .update_buffers() before .render()");
                        vertex_buffer_slices
                            .next()
                            .expect("You must call .update_buffers() before .render()");
                    }
                    continue;
                }

                render_pass.set_scissor_rect(rect.x, rect.y, rect.width, rect.height);
            }

            match primitive {
                Primitive::Mesh(mesh) => {
                    let index_buffer_slice = index_buffer_slices
                        .next()
                        .expect("You must call .update_buffers() before .render()");
                    let vertex_buffer_slice = vertex_buffer_slices
                        .next()
                        .expect("You must call .update_buffers() before .render()");

                    if let Some(Texture { bind_group, .. }) = self.textures.get(&mesh.texture_id) {
                        render_pass.set_bind_group(1, bind_group, &[]);
                        render_pass.set_index_buffer(
                            self.index_buffer.buffer.slice(
                                index_buffer_slice.start as u64..index_buffer_slice.end as u64,
                            ),
                            wgpu::IndexFormat::Uint32,
                        );
                        render_pass.set_vertex_buffer(
                            0,
                            self.vertex_buffer.buffer.slice(
                                vertex_buffer_slice.start as u64..vertex_buffer_slice.end as u64,
                            ),
                        );
                        render_pass.draw_indexed(0..mesh.indices.len() as u32, 0, 0..1);
                    } else {
                        log::warn!("Missing texture: {:?}", mesh.texture_id);
                    }
                }
                Primitive::Callback(callback) => {
                    let Some(cbfn) = callback.callback.downcast_ref::<Callback>() else {
                        // We already warned in the `prepare` callback
                        continue;
                    };

                    let info = PaintCallbackInfo {
                        viewport: callback.rect,
                        clip_rect: *clip_rect,
                        pixels_per_point,
                        screen_size_px: size_in_pixels,
                    };

                    let viewport_px = info.viewport_in_pixels();
                    if viewport_px.width_px > 0 && viewport_px.height_px > 0 {
                        profiling::scope!("callback");

                        needs_reset = true;

                        // We're setting a default viewport for the render pass as a
                        // courtesy for the user, so that they don't have to think about
                        // it in the simple case where they just want to fill the whole
                        // paint area.
                        //
                        // The user still has the possibility of setting their own custom
                        // viewport during the paint callback, effectively overriding this
                        // one.
                        render_pass.set_viewport(
                            viewport_px.left_px as f32,
                            viewport_px.top_px as f32,
                            viewport_px.width_px as f32,
                            viewport_px.height_px as f32,
                            0.0,
                            1.0,
                        );

                        cbfn.0.paint(info, render_pass, &self.callback_resources);
                    }
                }
                Primitive::Clear(rect) => {
                    let rect = ScissorRect::new(
                        &clip_rect.intersect(*rect),
                        pixels_per_point,
                        size_in_pixels,
                    );
                    if rect.width > 0 && rect.height > 0 {
                        render_pass.set_scissor_rect(rect.x, rect.y, rect.width, rect.height);
                        render_pass.set_pipeline(&self.clear_pipeline);
                        render_pass.draw(0..3, 0..1);
                        needs_reset = true;
                    }
                }
            }
        }

        render_pass.set_scissor_rect(0, 0, size_in_pixels[0], size_in_pixels[1]);
    }

    /// Should be called before [`Self::render`].
    pub fn update_texture(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        id: epaint::TextureId,
        image_delta: &epaint::ImageDelta,
    ) {
        profiling::function_scope!();

        let width = image_delta.image.width() as u32;
        let height = image_delta.image.height() as u32;

        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };

        let data_bytes: &[u8] = match &image_delta.image {
            epaint::ImageData::Color(image) => bytemuck::cast_slice(image.pixels()),
        };

        let queue_write_data_to_texture = |texture, origin| {
            profiling::scope!("write_texture");
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin,
                    aspect: wgpu::TextureAspect::All,
                },
                data_bytes,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(4 * width),
                    rows_per_image: Some(height),
                },
                size,
            );
        };

        // Use same label for all resources associated with this texture id (no point in retyping the type)
        let label_str = format!("egui_texid_{id:?}");
        let label = Some(label_str.as_str());

        let (texture, origin, bind_group) = if let Some(pos) = image_delta.pos {
            // update the existing texture
            let Texture {
                texture,
                bind_group,
                options,
            } = self
                .textures
                .remove(&id)
                .expect("Tried to update a texture that has not been allocated yet.");
            let texture = texture.expect("Tried to update user texture.");
            let options = options.expect("Tried to update user texture.");
            let origin = wgpu::Origin3d {
                x: pos[0] as u32,
                y: pos[1] as u32,
                z: 0,
            };

            (
                texture,
                origin,
                // If the TextureOptions are the same as the previous ones, we can reuse the bind group. Otherwise we
                // have to recreate it.
                if image_delta.options == options {
                    Some(bind_group)
                } else {
                    None
                },
            )
        } else {
            // allocate a new texture
            let texture = {
                profiling::scope!("create_texture");
                device.create_texture(&wgpu::TextureDescriptor {
                    label,
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[wgpu::TextureFormat::Rgba8Unorm],
                })
            };
            let origin = wgpu::Origin3d::ZERO;
            (texture, origin, None)
        };

        let bind_group = bind_group.unwrap_or_else(|| {
            let nearest =
                image_delta.options.magnification == epaint::textures::TextureFilter::Nearest;
            let wrap_mode = wrap_mode_flag(image_delta.options.wrap_mode);
            let sampler = self
                .samplers
                .entry(image_delta.options)
                .or_insert_with(|| create_sampler(image_delta.options, device));
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label,
                layout: &self.texture_bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(
                            &texture.create_view(&wgpu::TextureViewDescriptor::default()),
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: self.texture_flag_buffers[texture_flags(nearest, wrap_mode)]
                            .as_entire_binding(),
                    },
                ],
            })
        });

        queue_write_data_to_texture(&texture, origin);

        // A full update must (re)create the texture at exactly the delta's size,
        // or glyph UVs (normalized by the CPU atlas size) will sample the wrong rows.
        debug_assert!(
            image_delta.pos.is_some() || [texture.width(), texture.height()] == [width, height],
            "egui texture {id:?}: GPU texture is {}x{} but full delta is {width}x{height}",
            texture.width(),
            texture.height(),
        );

        self.textures.insert(
            id,
            Texture {
                texture: Some(texture),
                bind_group,
                options: Some(image_delta.options),
            },
        );
    }

    pub fn free_texture(&mut self, id: &epaint::TextureId) {
        if let Some(texture) = self.textures.remove(id).and_then(|t| t.texture) {
            texture.destroy();
        }
    }

    /// Get the WGPU texture and bind group associated to a texture that has been allocated by egui.
    ///
    /// This could be used by custom paint hooks to render images that have been added through
    /// [`epaint::Context::load_texture`](https://docs.rs/egui/latest/egui/struct.Context.html#method.load_texture).
    pub fn texture(&self, id: &epaint::TextureId) -> Option<&Texture> {
        self.textures.get(id)
    }

    /// Registers a [`wgpu::Texture`] with a [`epaint::TextureId`].
    ///
    /// This enables the application to reference the texture inside an image ui element.
    /// This effectively enables off-screen rendering inside the egui UI. Texture must have
    /// the texture format [`wgpu::TextureFormat::Rgba8Unorm`].
    pub fn register_native_texture(
        &mut self,
        device: &wgpu::Device,
        texture: &wgpu::TextureView,
        texture_filter: wgpu::FilterMode,
    ) -> epaint::TextureId {
        self.register_native_texture_with_sampler_options(
            device,
            texture,
            wgpu::SamplerDescriptor {
                label: Some(format!("egui_user_image_{}", self.next_user_texture_id).as_str()),
                mag_filter: texture_filter,
                min_filter: texture_filter,
                ..Default::default()
            },
        )
    }

    /// Registers a [`wgpu::Texture`] with an existing [`epaint::TextureId`].
    ///
    /// This enables applications to reuse [`epaint::TextureId`]s.
    pub fn update_egui_texture_from_wgpu_texture(
        &mut self,
        device: &wgpu::Device,
        texture: &wgpu::TextureView,
        texture_filter: wgpu::FilterMode,
        id: epaint::TextureId,
    ) {
        self.update_egui_texture_from_wgpu_texture_with_sampler_options(
            device,
            texture,
            wgpu::SamplerDescriptor {
                label: Some(format!("egui_user_image_{}", self.next_user_texture_id).as_str()),
                mag_filter: texture_filter,
                min_filter: texture_filter,
                ..Default::default()
            },
            id,
        );
    }

    /// Registers a [`wgpu::Texture`] with a [`epaint::TextureId`] while also accepting custom
    /// [`wgpu::SamplerDescriptor`] options.
    ///
    /// This allows applications to specify individual minification/magnification filters as well as
    /// custom mipmap and tiling options.
    ///
    /// The texture must have the format [`wgpu::TextureFormat::Rgba8Unorm`].
    /// Any compare function supplied in the [`wgpu::SamplerDescriptor`] will be ignored.
    #[expect(clippy::needless_pass_by_value)] // false positive
    pub fn register_native_texture_with_sampler_options(
        &mut self,
        device: &wgpu::Device,
        texture: &wgpu::TextureView,
        sampler_descriptor: wgpu::SamplerDescriptor<'_>,
    ) -> epaint::TextureId {
        profiling::function_scope!();

        let nearest = sampler_descriptor.mag_filter == wgpu::FilterMode::Nearest;
        let wrap_mode = address_mode_wrap_flag(sampler_descriptor.address_mode_u);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            compare: None,
            ..sampler_descriptor
        });

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(format!("egui_user_image_{}", self.next_user_texture_id).as_str()),
            layout: &self.texture_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(texture),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.texture_flag_buffers[texture_flags(nearest, wrap_mode)]
                        .as_entire_binding(),
                },
            ],
        });

        let id = epaint::TextureId::User(self.next_user_texture_id);
        self.textures.insert(
            id,
            Texture {
                texture: None,
                bind_group,
                options: None,
            },
        );
        self.next_user_texture_id += 1;

        id
    }

    /// Registers a [`wgpu::Texture`] with an existing [`epaint::TextureId`] while also accepting custom
    /// [`wgpu::SamplerDescriptor`] options.
    ///
    /// This allows applications to reuse [`epaint::TextureId`]s created with custom sampler options.
    #[expect(clippy::needless_pass_by_value)] // false positive
    pub fn update_egui_texture_from_wgpu_texture_with_sampler_options(
        &mut self,
        device: &wgpu::Device,
        texture: &wgpu::TextureView,
        sampler_descriptor: wgpu::SamplerDescriptor<'_>,
        id: epaint::TextureId,
    ) {
        profiling::function_scope!();

        let Texture {
            bind_group: user_texture_binding,
            ..
        } = self
            .textures
            .get_mut(&id)
            .expect("Tried to update a texture that has not been allocated yet.");

        let nearest = sampler_descriptor.mag_filter == wgpu::FilterMode::Nearest;
        let wrap_mode = address_mode_wrap_flag(sampler_descriptor.address_mode_u);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            compare: None,
            ..sampler_descriptor
        });

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(format!("egui_user_image_{}", self.next_user_texture_id).as_str()),
            layout: &self.texture_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(texture),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.texture_flag_buffers[texture_flags(nearest, wrap_mode)]
                        .as_entire_binding(),
                },
            ],
        });

        *user_texture_binding = bind_group;
    }

    /// Uploads the uniform, vertex and index data used by the renderer.
    /// Should be called before [`Self::render`].
    ///
    /// Returns all user-defined command buffers gathered from [`CallbackTrait::prepare`] & [`CallbackTrait::finish_prepare`] callbacks.
    pub fn update_buffers(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        paint_jobs: &[epaint::ClippedPrimitive],
        screen_descriptor: &ScreenDescriptor,
    ) -> Vec<wgpu::CommandBuffer> {
        profiling::function_scope!();

        let screen_size_in_points = screen_descriptor.screen_size_in_points();

        let uniform_buffer_content = UniformBuffer {
            screen_size_in_points,
            dithering: u32::from(self.options.dithering),
            predictable_texture_filtering: u32::from(self.options.predictable_texture_filtering),
            gamma22_display_scale: self.gamma22_display_scale,
            scrgb_output_scale: if crate::scrgb_float_framebuffer(self.output_color_format) {
                crate::scrgb_output_scale()
            } else {
                1.0
            },
            _ubo_align_pad: [0, 0],
        };
        if uniform_buffer_content != self.previous_uniform_buffer_content {
            profiling::scope!("update uniforms");
            queue.write_buffer(
                &self.uniform_buffer,
                0,
                bytemuck::cast_slice(&[uniform_buffer_content]),
            );
            self.previous_uniform_buffer_content = uniform_buffer_content;
        }

        // Determine how many vertices & indices need to be rendered, and gather prepare callbacks
        let mut callbacks = Vec::new();
        let (vertex_count, index_count) = {
            profiling::scope!("count_vertices_indices");
            paint_jobs.iter().fold((0, 0), |acc, clipped_primitive| {
                match &clipped_primitive.primitive {
                    Primitive::Mesh(mesh) => {
                        (acc.0 + mesh.vertices.len(), acc.1 + mesh.indices.len())
                    }
                    Primitive::Callback(callback) => {
                        if let Some(c) = callback.callback.downcast_ref::<Callback>() {
                            callbacks.push(c.0.as_ref());
                        } else {
                            log::warn!("Unknown paint callback: expected `egui_wgpu::Callback`");
                        }
                        acc
                    }
                    Primitive::Clear(_) => acc,
                }
            })
        };

        if index_count > 0 {
            profiling::scope!("indices", index_count.to_string().as_str());

            self.index_buffer.slices.clear();

            let required_index_buffer_size = (core::mem::size_of::<u32>() * index_count) as u64;
            if self.index_buffer.capacity < required_index_buffer_size {
                // Resize index buffer if needed.
                self.index_buffer.capacity =
                    (self.index_buffer.capacity * 2).at_least(required_index_buffer_size);
                self.index_buffer.buffer = create_index_buffer(device, self.index_buffer.capacity);
            }

            let index_size = NonZeroU64::new(required_index_buffer_size)
                .expect("index_count > 0 implies non-zero byte size");
            let mut index_slices: Vec<Range<usize>> = Vec::new();
            // SimpleImageViewer patch: use queue_write_with_fallback (see block comment above).
            queue_write_with_fallback(
                queue,
                &self.index_buffer.buffer,
                index_size,
                "index data",
                |data| {
                    let mut index_offset = 0usize;
                    for epaint::ClippedPrimitive { primitive, .. } in paint_jobs {
                        let Primitive::Mesh(mesh) = primitive else {
                            continue;
                        };
                        let bytes = bytemuck::cast_slice(&mesh.indices);
                        data[index_offset..index_offset + bytes.len()].copy_from_slice(bytes);
                        index_slices.push(index_offset..index_offset + bytes.len());
                        index_offset += bytes.len();
                    }
                },
            );
            self.index_buffer.slices = index_slices;
        }
        if vertex_count > 0 {
            profiling::scope!("vertices", vertex_count.to_string().as_str());

            self.vertex_buffer.slices.clear();

            let required_vertex_buffer_size =
                (core::mem::size_of::<Vertex>() * vertex_count) as u64;
            if self.vertex_buffer.capacity < required_vertex_buffer_size {
                // Resize vertex buffer if needed.
                self.vertex_buffer.capacity =
                    (self.vertex_buffer.capacity * 2).at_least(required_vertex_buffer_size);
                self.vertex_buffer.buffer =
                    create_vertex_buffer(device, self.vertex_buffer.capacity);
            }

            let vertex_size = NonZeroU64::new(required_vertex_buffer_size)
                .expect("vertex_count > 0 implies non-zero byte size");
            let mut vertex_slices: Vec<Range<usize>> = Vec::new();
            // SimpleImageViewer patch: use queue_write_with_fallback (see block comment above).
            queue_write_with_fallback(
                queue,
                &self.vertex_buffer.buffer,
                vertex_size,
                "vertex data",
                |data| {
                    let mut vertex_offset = 0usize;
                    for epaint::ClippedPrimitive { primitive, .. } in paint_jobs {
                        let Primitive::Mesh(mesh) = primitive else {
                            continue;
                        };
                        let bytes = bytemuck::cast_slice(&mesh.vertices);
                        data[vertex_offset..vertex_offset + bytes.len()].copy_from_slice(bytes);
                        vertex_slices.push(vertex_offset..vertex_offset + bytes.len());
                        vertex_offset += bytes.len();
                    }
                },
            );
            self.vertex_buffer.slices = vertex_slices;
        }

        let mut user_cmd_bufs = Vec::new();
        {
            profiling::scope!("prepare callbacks");
            for callback in &callbacks {
                user_cmd_bufs.extend(callback.prepare(
                    device,
                    queue,
                    screen_descriptor,
                    encoder,
                    &mut self.callback_resources,
                ));
            }
        }
        {
            profiling::scope!("finish prepare callbacks");
            for callback in &callbacks {
                user_cmd_bufs.extend(callback.finish_prepare(
                    device,
                    queue,
                    encoder,
                    &mut self.callback_resources,
                ));
            }
        }

        user_cmd_bufs
    }
}

/// Set in bit 0 of the texture flags if the sampler uses nearest filtering.
///
/// Must match `TEX_FLAG_NEAREST` in `egui.wgsl`.
const TEX_FLAG_NEAREST: u32 = 1;

/// Wrap modes, stored in bits 1+ of the texture flags.
///
/// Must match the `WRAP_MODE_*` constants in `egui.wgsl`.
const WRAP_MODE_CLAMP_TO_EDGE: u32 = 0;
const WRAP_MODE_REPEAT: u32 = 1;
const WRAP_MODE_MIRRORED_REPEAT: u32 = 2;

/// Number of distinct values [`texture_flags`] can return.
const NUM_TEXTURE_FLAGS: usize = 6;

fn wrap_mode_flag(wrap_mode: epaint::textures::TextureWrapMode) -> u32 {
    match wrap_mode {
        epaint::textures::TextureWrapMode::ClampToEdge => WRAP_MODE_CLAMP_TO_EDGE,
        epaint::textures::TextureWrapMode::Repeat => WRAP_MODE_REPEAT,
        epaint::textures::TextureWrapMode::MirroredRepeat => WRAP_MODE_MIRRORED_REPEAT,
    }
}

fn address_mode_wrap_flag(address_mode: wgpu::AddressMode) -> u32 {
    match address_mode {
        wgpu::AddressMode::Repeat => WRAP_MODE_REPEAT,
        wgpu::AddressMode::MirrorRepeat => WRAP_MODE_MIRRORED_REPEAT,
        wgpu::AddressMode::ClampToEdge | wgpu::AddressMode::ClampToBorder => {
            WRAP_MODE_CLAMP_TO_EDGE
        }
    }
}

/// Index into [`Renderer::texture_flag_buffers`]: the texture flags
/// read by the shader when `predictable_texture_filtering` is on.
///
/// Bit 0: [`TEX_FLAG_NEAREST`].
/// Bits 1+: one of the `WRAP_MODE_*` constants.
fn texture_flags(nearest: bool, wrap_mode: u32) -> usize {
    let nearest = if nearest { TEX_FLAG_NEAREST } else { 0 };
    (nearest | (wrap_mode << 1)) as usize
}

fn create_sampler(
    options: epaint::textures::TextureOptions,
    device: &wgpu::Device,
) -> wgpu::Sampler {
    let mag_filter = match options.magnification {
        epaint::textures::TextureFilter::Nearest => wgpu::FilterMode::Nearest,
        epaint::textures::TextureFilter::Linear => wgpu::FilterMode::Linear,
    };
    let min_filter = match options.minification {
        epaint::textures::TextureFilter::Nearest => wgpu::FilterMode::Nearest,
        epaint::textures::TextureFilter::Linear => wgpu::FilterMode::Linear,
    };
    let address_mode = match options.wrap_mode {
        epaint::textures::TextureWrapMode::ClampToEdge => wgpu::AddressMode::ClampToEdge,
        epaint::textures::TextureWrapMode::Repeat => wgpu::AddressMode::Repeat,
        epaint::textures::TextureWrapMode::MirroredRepeat => wgpu::AddressMode::MirrorRepeat,
    };
    device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some(&format!(
            "egui sampler (mag: {mag_filter:?}, min {min_filter:?})"
        )),
        mag_filter,
        min_filter,
        address_mode_u: address_mode,
        address_mode_v: address_mode,
        ..Default::default()
    })
}

fn create_vertex_buffer(device: &wgpu::Device, size: u64) -> wgpu::Buffer {
    profiling::function_scope!();
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("egui_vertex_buffer"),
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        size,
        mapped_at_creation: false,
    })
}

fn create_index_buffer(device: &wgpu::Device, size: u64) -> wgpu::Buffer {
    profiling::function_scope!();
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("egui_index_buffer"),
        usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
        size,
        mapped_at_creation: false,
    })
}

/// Build the egui render pipeline for a given surface target format.
///
/// Factored out of [`Renderer::new`] so [`Renderer::recreate_pipeline_for_target_format`]
/// can rebuild only the pipeline at runtime (HDR ↔ SDR swap-chain switch)
/// without reconstructing bind-group layouts, textures, or buffers.
fn create_egui_pipeline(
    device: &wgpu::Device,
    output_color_format: wgpu::TextureFormat,
    rgb10a2_pq_framebuffer: bool,
    options: &RendererOptions,
    uniform_bind_group_layout: &wgpu::BindGroupLayout,
    texture_bind_group_layout: &wgpu::BindGroupLayout,
) -> wgpu::RenderPipeline {
    profiling::function_scope!();

    let shader = wgpu::ShaderModuleDescriptor {
        label: Some("egui"),
        source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(include_str!("egui.wgsl"))),
    };
    let module = {
        profiling::scope!("create_shader_module");
        device.create_shader_module(shader)
    };

    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("egui_pipeline_layout"),
        bind_group_layouts: &[
            Some(uniform_bind_group_layout),
            Some(texture_bind_group_layout),
        ],
        immediate_size: 0,
    });

    let depth_stencil = options
        .depth_stencil_format
        .map(|format| wgpu::DepthStencilState {
            format,
            depth_write_enabled: Some(false),
            depth_compare: Some(wgpu::CompareFunction::Always),
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        });

    profiling::scope!("create_render_pipeline");
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("egui_pipeline"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            entry_point: Some("vs_main"),
            module: &module,
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: 5 * 4,
                step_mode: wgpu::VertexStepMode::Vertex,
                // 0: vec2 position
                // 1: vec2 texture coordinates
                // 2: uint color
                attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Uint32],
            })],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            unclipped_depth: false,
            conservative: false,
            cull_mode: None,
            front_face: wgpu::FrontFace::default(),
            polygon_mode: wgpu::PolygonMode::default(),
            strip_index_format: None,
        },
        depth_stencil,
        multisample: wgpu::MultisampleState {
            alpha_to_coverage_enabled: false,
            count: options.msaa_samples.max(1),
            mask: !0,
        },
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some(egui_framebuffer_shader_entry_point(
                output_color_format,
                rgb10a2_pq_framebuffer,
            )),
            targets: &[Some(wgpu::ColorTargetState {
                format: output_color_format,
                blend: Some(wgpu::BlendState {
                    color: wgpu::BlendComponent {
                        src_factor: wgpu::BlendFactor::One,
                        dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                        operation: wgpu::BlendOperation::Add,
                    },
                    alpha: wgpu::BlendComponent {
                        src_factor: wgpu::BlendFactor::OneMinusDstAlpha,
                        dst_factor: wgpu::BlendFactor::One,
                        operation: wgpu::BlendOperation::Add,
                    },
                }),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        }),
        multiview_mask: None,
        cache: None,
    })
}

/// Draws [`epaint::Primitive::Clear`]. Factored out so a runtime surface-format
/// hot-swap can rebuild this pipeline together with the main egui pipeline.
fn create_clear_pipeline(
    device: &wgpu::Device,
    output_color_format: wgpu::TextureFormat,
    options: &RendererOptions,
) -> wgpu::RenderPipeline {
    profiling::scope!("create_clear_pipeline");
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("egui_clear"),
        source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(include_str!("clear.wgsl"))),
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("egui_clear_pipeline_layout"),
        bind_group_layouts: &[],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("egui_clear_pipeline"),
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            entry_point: Some("vs_main"),
            module: &module,
            buffers: &[],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: options
            .depth_stencil_format
            .map(|format| wgpu::DepthStencilState {
                format,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::Always),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
        multisample: wgpu::MultisampleState {
            alpha_to_coverage_enabled: false,
            count: options.msaa_samples.max(1),
            mask: !0,
        },
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some("fs_main"),
            targets: &[Some(wgpu::ColorTargetState {
                format: output_color_format,
                blend: None, // Overwrite the target instead of blending with it.
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        }),
        multiview_mask: None,
        cache: None,
    })
}

/// A Rect in physical pixel space, used for setting clipping rectangles.
struct ScissorRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl ScissorRect {
    fn new(clip_rect: &epaint::Rect, pixels_per_point: f32, target_size: [u32; 2]) -> Self {
        // Transform clip rect to physical pixels:
        let clip_min_x = pixels_per_point * clip_rect.min.x;
        let clip_min_y = pixels_per_point * clip_rect.min.y;
        let clip_max_x = pixels_per_point * clip_rect.max.x;
        let clip_max_y = pixels_per_point * clip_rect.max.y;

        // Round to integer:
        let clip_min_x = clip_min_x.round() as u32;
        let clip_min_y = clip_min_y.round() as u32;
        let clip_max_x = clip_max_x.round() as u32;
        let clip_max_y = clip_max_y.round() as u32;

        // Clamp:
        let clip_min_x = clip_min_x.clamp(0, target_size[0]);
        let clip_min_y = clip_min_y.clamp(0, target_size[1]);
        let clip_max_x = clip_max_x.clamp(clip_min_x, target_size[0]);
        let clip_max_y = clip_max_y.clamp(clip_min_y, target_size[1]);

        Self {
            x: clip_min_x,
            y: clip_min_y,
            width: clip_max_x - clip_min_x,
            height: clip_max_y - clip_min_y,
        }
    }
}

// Compile-time check that `Renderer` is `Send + Sync`.
// Deliberately not a `#[test]`: tests never run on wasm, but `cargo check` does.
// On wasm this only holds with `fragile-send-sync-non-atomic-wasm` and without threads;
// look at the feature flag for an explanation.
#[cfg(any(
    not(target_arch = "wasm32"),
    all(
        feature = "fragile-send-sync-non-atomic-wasm",
        not(target_feature = "atomics")
    ),
))]
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Renderer>();
};

#[test]
fn hdr_float_target_uses_linear_framebuffer_shader_for_sdr_ui() {
    assert_eq!(
        egui_framebuffer_shader_entry_point(wgpu::TextureFormat::Rgba16Float, false),
        "fs_main_linear_framebuffer"
    );
    assert_eq!(
        egui_framebuffer_shader_entry_point(wgpu::TextureFormat::Rgba32Float, false),
        "fs_main_linear_framebuffer"
    );
    assert_eq!(
        egui_framebuffer_shader_entry_point(wgpu::TextureFormat::Rgb10a2Unorm, true),
        "fs_main_pq_framebuffer"
    );
    assert_eq!(
        egui_framebuffer_shader_entry_point(wgpu::TextureFormat::Rgb10a2Unorm, false),
        "fs_main_gamma22_hdr_framebuffer"
    );
    assert_eq!(
        egui_framebuffer_shader_entry_point(wgpu::TextureFormat::Bgra8Unorm, false),
        "fs_main_gamma_framebuffer"
    );
}

#[cfg(test)]
mod clear_color_tests {
    use super::*;

    fn approx_eq(a: f32, b: f32) -> bool {
        (a - b).abs() <= 1e-5
    }

    #[test]
    fn linear_target_receives_linearized_clear_color() {
        // Default eframe panel background: sRGB (12, 12, 12, 180).
        let gamma = [12.0 / 255.0, 12.0 / 255.0, 12.0 / 255.0, 180.0 / 255.0];
        let linear =
            clear_color_for_framebuffer_format(gamma, wgpu::TextureFormat::Rgba16Float, false, 1.0);

        // 12/255 ≈ 0.0471 sRGB-gamma; canonical sRGB EOTF ((x+0.055)/1.055)^2.4
        // ≈ 0.003676 linear. That is ~13× dimmer than the 0.0471 raw value
        // that DWM would otherwise interpret as linear on an scRGB HDR swap
        // chain — i.e. exactly the "lighter black" (浅黑) the user saw when
        // the window ended up on an HDR monitor.
        assert!(
            approx_eq(linear[0], 0.003_676_5),
            "r={} expected 0.003676",
            linear[0]
        );
        assert!(approx_eq(linear[1], 0.003_676_5));
        assert!(approx_eq(linear[2], 0.003_676_5));
        // Alpha is a coverage/compositor weight — never gamma-encoded.
        assert_eq!(linear[3], gamma[3]);
    }

    #[test]
    fn srgb_target_receives_linearized_clear_color() {
        let gamma = [0.5, 0.5, 0.5, 1.0];
        let linear = clear_color_for_framebuffer_format(
            gamma,
            wgpu::TextureFormat::Bgra8UnormSrgb,
            false,
            1.0,
        );
        // sRGB 0.5 ≈ linear 0.214
        assert!(approx_eq(linear[0], 0.214_041_13));
        assert!(approx_eq(linear[1], 0.214_041_13));
        assert!(approx_eq(linear[2], 0.214_041_13));
        assert_eq!(linear[3], 1.0);
    }

    #[test]
    fn pq_target_receives_pq_encoded_clear_color() {
        let gamma = [12.0 / 255.0, 12.0 / 255.0, 12.0 / 255.0, 180.0 / 255.0];
        let pq =
            clear_color_for_framebuffer_format(gamma, wgpu::TextureFormat::Rgb10a2Unorm, true, 1.0);
        let linear = [
            srgb_gamma_channel_to_linear(gamma[0]) * EGUI_PQ_SDR_WHITE_NITS,
            srgb_gamma_channel_to_linear(gamma[1]) * EGUI_PQ_SDR_WHITE_NITS,
            srgb_gamma_channel_to_linear(gamma[2]) * EGUI_PQ_SDR_WHITE_NITS,
        ];
        assert!(approx_eq(pq[0], display_linear_nits_to_pq(linear[0])));
        assert!(approx_eq(pq[1], display_linear_nits_to_pq(linear[1])));
        assert!(approx_eq(pq[2], display_linear_nits_to_pq(linear[2])));
        assert_eq!(pq[3], gamma[3]);
    }

    #[test]
    fn pq_oetf_normalizes_absolute_nits_by_reference_luminance() {
        let code = display_linear_nits_to_pq(203.0);
        assert!(
            (code - 0.580_688_88).abs() < 1e-4,
            "203 nit SDR white should map to ~0.5807 PQ code, got {code}"
        );
        assert!(
            code < 1.0,
            "SDR white must stay inside PQ code range, got {code}"
        );
    }

    #[test]
    fn scrgb_clear_scale_follows_the_slider_only_on_float_targets() {
        assert_eq!(
            scrgb_clear_rgb_scale(wgpu::TextureFormat::Rgba16Float, 2.5),
            2.5
        );
        assert_eq!(
            scrgb_clear_rgb_scale(wgpu::TextureFormat::Bgra8UnormSrgb, 2.5),
            1.0
        );
        assert_eq!(
            scrgb_clear_rgb_scale(wgpu::TextureFormat::Bgra8Unorm, 2.5),
            1.0
        );
        assert_eq!(
            scrgb_clear_rgb_scale(wgpu::TextureFormat::Rgba16Float, f32::NAN),
            1.0
        );
        assert_eq!(crate::sanitized_scrgb_output_scale(0.25), 1.0);
        assert_eq!(crate::sanitized_scrgb_output_scale(100.0), 8.0);
    }

    #[test]
    fn gamma_target_preserves_clear_color() {
        let gamma = [12.0 / 255.0, 12.0 / 255.0, 12.0 / 255.0, 180.0 / 255.0];
        let out =
            clear_color_for_framebuffer_format(gamma, wgpu::TextureFormat::Bgra8Unorm, false, 1.0);
        assert_eq!(out, gamma);
    }

    #[test]
    fn zero_and_one_round_trip_on_linear_target() {
        let zero = clear_color_for_framebuffer_format(
            [0.0, 0.0, 0.0, 1.0],
            wgpu::TextureFormat::Rgba16Float,
            false,
            1.0,
        );
        assert_eq!(zero, [0.0, 0.0, 0.0, 1.0]);
        let one = clear_color_for_framebuffer_format(
            [1.0, 1.0, 1.0, 1.0],
            wgpu::TextureFormat::Rgba16Float,
            false,
            1.0,
        );
        assert!(approx_eq(one[0], 1.0));
        assert!(approx_eq(one[1], 1.0));
        assert!(approx_eq(one[2], 1.0));
    }

    #[test]
    fn scrgb_over_bright_clear_color_is_preserved_on_linear_target() {
        // Over-brights (scRGB > 1.0) should flow through untouched so apps that
        // use clear_color to drive HDR highlights keep their extended range.
        let over = clear_color_for_framebuffer_format(
            [3.5, 3.5, 3.5, 1.0],
            wgpu::TextureFormat::Rgba16Float,
            false,
            1.0,
        );
        assert_eq!(over, [3.5, 3.5, 3.5, 1.0]);
    }

    #[test]
    fn gamma22_hdr_target_scales_sdr_clear_color() {
        let gamma = [1.0, 1.0, 1.0, 1.0];
        let scale = 203.0 / 450.0;
        let out = clear_color_for_framebuffer_format(
            gamma,
            wgpu::TextureFormat::Rgb10a2Unorm,
            false,
            scale,
        );
        let expected = gamma22_electrical_from_srgb_gamma(1.0, scale);
        assert!((out[0] - expected).abs() <= 1e-5);
        assert!((out[1] - expected).abs() <= 1e-5);
        assert!((out[2] - expected).abs() <= 1e-5);
    }
}
