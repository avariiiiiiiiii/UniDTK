//! GPU Liquid Glass compositor: draws every glass surface of the shell through one unified
//! pipeline pair (optical glass + separable pre-blur) on top of the crisp wallpaper mip pyramid.
//!
//! The compositor is a pure consumer of shared contracts: every optical property (refraction,
//! dispersion, bevel, specular, vibrancy, rim, depth) comes from the active `Theme` tokens
//! (r[theme.tokens-only], r[theme.contrast]), the backdrop is the host-provided wallpaper pyramid
//! (r[shell.backdrop]), and the glass surfaces themselves are ordinary `surface::Morph` sites
//! marked with [`MARK_GLASS_WALLPAPER`] / [`MARK_GLASS_LIVE`] (r[shell.one-morph]). The embedded
//! shader archives are registered lazily and idempotently (r[install.embed-or-bundle]), and all
//! per-frame work is bounded so the main thread never blocks (r[kernel.no-blocking-main-thread]).
//!
//! The workspace denies `unsafe_code`, so [`GlassUniforms`] is serialized to its exact
//! `[u8; 144]` little-endian image with pure safe `f32::to_le_bytes()` — no transmutes, no
//! pointer casts. The same code path drives Windows DX12 (DXBC SM 5.1) and
//! Android/Linux Vulkan (SPIR-V 1.3): one bind group layout, `immediate_size: 0`, so the
//! constant buffer never shifts to `space1` on DX12.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use rune::wgpu;

use crate::glass_shaders::{
    register_once, BLUR_PS_ENTRY, BLUR_PS_SENTINEL, BLUR_VS_ENTRY, BLUR_VS_SENTINEL, GLASS_PS_ENTRY,
    GLASS_PS_SENTINEL, GLASS_VS_ENTRY, GLASS_VS_SENTINEL,
};
use crate::wallpaper::GlassWallpaper;
use crate::Host;

/// Site mark of a glass surface that samples only the wallpaper pyramid (no live backdrop).
pub const MARK_GLASS_WALLPAPER: u32 = 0x4C47_0001;
/// Site mark of a glass surface that also reads the live backdrop behind it.
pub const MARK_GLASS_LIVE: u32 = 0x4C47_0002;

/// Maximum number of uniform slots in the shared dynamic UBO per frame.
pub const MAX_SLOTS: u32 = 256;
/// Byte stride between two slots; must stay a multiple of the device's
/// `min_uniform_buffer_offset_alignment` (256 on both DX12 and Vulkan).
pub const SLOT_STRIDE: u64 = 256;
/// Exact byte size of one [`GlassUniforms`] block.
pub const UNIFORM_BYTES: u64 = 144;

/// Per-slot glass parameters as packed into a site's `effect_data` by the shell.
///
/// `tint` stores linear `r, g, b`; [`pack_effect_data`] quantizes each channel to 8-bit sRGB
/// so the whole struct survives a round trip through four `f32` lanes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlassSlotParams {
    pub tint: rune::Color,
    pub tint_opacity: f32,
    pub blur_pt: f32,
    pub is_light: bool,
    pub layer_depth: u8,
    pub refraction_scale: f32,
}

/// Linear `0.0..=1.0` -> 8-bit sRGB, NaN-safe (NaN maps to 0).
fn linear_to_srgb_u8(value: f32) -> u8 {
    let c = if value.is_nan() { 0.0 } else { value.clamp(0.0, 1.0) };
    let srgb = if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (srgb * 255.0).round().clamp(0.0, 255.0) as u8
}

/// 8-bit sRGB -> linear `0.0..=1.0` (the exact inverse curve of [`linear_to_srgb_u8`]).
fn srgb_u8_to_linear(value: u8) -> f32 {
    let c = f32::from(value) / 255.0;
    if c <= 0.040_45 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// `value.clamp(lo, hi)` that also maps NaN to `lo`, so packed data is never NaN.
fn clamp_finite(value: f32, lo: f32, hi: f32) -> f32 {
    if value.is_nan() {
        lo
    } else {
        value.clamp(lo, hi)
    }
}

/// Packs the slot parameters into the four `f32` lanes of a site's effect data.
///
/// Lane 2 bit-packs `layer_depth` (bits 25..28), `is_light` (bit 24) and the sRGB-quantized
/// tint (bits 0..23). Bits 29..31 are always zero, so the IEEE-754 exponent can never be
/// `0xFF`: the lane is mathematically guaranteed to never be NaN or Inf.
pub fn pack_effect_data(params: GlassSlotParams) -> [f32; 4] {
    let r = u32::from(linear_to_srgb_u8(params.tint.r));
    let g = u32::from(linear_to_srgb_u8(params.tint.g));
    let b = u32::from(linear_to_srgb_u8(params.tint.b));
    let packed = (u32::from(params.layer_depth.min(15)) << 25)
        | (u32::from(params.is_light) << 24)
        | (r << 16)
        | (g << 8)
        | b;
    debug_assert_eq!(packed >> 29, 0, "bits 29..31 stay zero so the lane is never NaN/Inf");
    [
        clamp_finite(params.tint_opacity, 0.0, 1.0),
        clamp_finite(params.blur_pt, 0.0, 48.0),
        f32::from_bits(packed),
        clamp_finite(params.refraction_scale, 0.0, 2.0),
    ]
}

/// Inverse of [`pack_effect_data`]; tint channels come back within 1/255 sRGB quantization.
///
/// Accepts arbitrary lane bits (including NaN payloads) without panicking: the bit fields
/// are extracted with masks, never with float arithmetic.
pub fn unpack_effect_data(data: [f32; 4]) -> GlassSlotParams {
    let bits = data[2].to_bits();
    GlassSlotParams {
        tint: rune::Color {
            r: srgb_u8_to_linear(((bits >> 16) & 0xFF) as u8),
            g: srgb_u8_to_linear(((bits >> 8) & 0xFF) as u8),
            b: srgb_u8_to_linear((bits & 0xFF) as u8),
            a: 1.0,
        },
        tint_opacity: data[0],
        blur_pt: data[1],
        is_light: (bits >> 24) & 1 != 0,
        layer_depth: ((bits >> 25) & 0xF) as u8,
        refraction_scale: data[3],
    }
}

/// Whether the glass fragment shader must encode linear -> sRGB itself.
///
/// `*Srgb` targets (`Bgra8UnormSrgb`, `Rgba8UnormSrgb`) perform hardware linear -> sRGB
/// encoding on write and `Rgba16Float` stays HDR linear, so manual sRGB encoding runs ONLY
/// on plain non-sRGB 8-bit `*Unorm` targets (never double-encoding an `*Srgb` target).
fn format_needs_manual_srgb(format: wgpu::TextureFormat, _srgb_blend: bool) -> bool {
    matches!(format, wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm)
}

/// The exact 144-byte uniform block shared by the glass and blur stages.
///
/// Field order is the ABI with `shaders/liquid_glass.hlsl`; [`uniforms_to_bytes`] serializes
/// it little-endian with no padding, and one block always fits the 256-byte slot stride.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct GlassUniforms {
    /// `[x, y, w, h]` of the site in target pixels, origin-subtracted for in-layer sites.
    rect_px: [f32; 4],
    /// `[target_w, target_h, origin_x, origin_y]`.
    viewport_and_org: [f32; 4],
    /// `[backdrop_w, backdrop_h, wallpaper_avg_luma, layer_depth]`.
    backdrop_and_luma: [f32; 4],
    /// Corner radii in device pixels.
    radii_px: [f32; 4],
    /// Linear tint `r, g, b` + `tint_opacity`.
    tint_rgba: [f32; 4],
    /// Glass pass: `[refraction, dispersion, bevel_px, specular]`.
    /// Blur pass: `[texel_step_x, texel_step_y, 0, 0]`.
    optics_a: [f32; 4],
    /// Glass pass: `[blur_px, vibrancy, opacity, has_live]`.
    /// Blur pass: `[radius, 0, 0, 0]`.
    optics_b: [f32; 4],
    /// `[site_scale, rim, depth, packed_flags]` (`is_light | manual_srgb<<1 | preblurred<<2`).
    flags: [f32; 4],
    /// Blur pass: source UV window `[u0, v0, u1, v1]`; zero for the glass pass.
    blur_params: [f32; 4],
}

/// Serializes the uniform block to its exact 144-byte little-endian image (safe code only).
fn uniforms_to_bytes(u: &GlassUniforms) -> [u8; UNIFORM_BYTES as usize] {
    let groups = [
        &u.rect_px,
        &u.viewport_and_org,
        &u.backdrop_and_luma,
        &u.radii_px,
        &u.tint_rgba,
        &u.optics_a,
        &u.optics_b,
        &u.flags,
        &u.blur_params,
    ];
    let mut out = [0u8; UNIFORM_BYTES as usize];
    let mut offset = 0usize;
    for group in groups {
        for value in group {
            out[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            offset += 4;
        }
    }
    out
}

/// Device-keyed GPU resources of the compositor. Dropped wholesale on device loss, on
/// `release_gpu`, and on the inactive (non-glass) path so VRAM returns to zero immediately.
struct GpuState {
    bgl: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    /// Dynamic uniform buffer: `MAX_SLOTS` slots of `SLOT_STRIDE` bytes.
    ubo: wgpu::Buffer,
    sampler: wgpu::Sampler,
    /// 1x1 opaque dark fallback, bound whenever no wallpaper is ready yet and as the
    /// dummy `t_tex1` of wallpaper-only draws.
    dummy_view: wgpu::TextureView,
    glass_vs: wgpu::ShaderModule,
    glass_ps: wgpu::ShaderModule,
    blur_vs: wgpu::ShaderModule,
    blur_ps: wgpu::ShaderModule,
    /// Glass pipelines keyed by `(target format, srgb_blend)`.
    glass_pipelines: HashMap<(wgpu::TextureFormat, bool), wgpu::RenderPipeline>,
    /// Blur pipelines keyed by target format.
    blur_pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    wallpaper_view: Option<wgpu::TextureView>,
    wallpaper_gen: Option<u64>,
    wallpaper_avg_luma: f32,
    /// Cached `[ubo, wallpaper, dummy, sampler]` bind group.
    wallpaper_bg: Option<wgpu::BindGroup>,
    blur_a_view: Option<wgpu::TextureView>,
    blur_b_view: Option<wgpu::TextureView>,
    scratch_size: (u32, u32),
    scratch_format: Option<wgpu::TextureFormat>,
    /// Cached `[ubo, blur_a, dummy, sampler]` bind group (vertical blur pass).
    blur_ab_bg: Option<wgpu::BindGroup>,
    /// Cached `[ubo, blur_b, dummy, sampler]` bind group (horizontal blur pass).
    blur_ba_bg: Option<wgpu::BindGroup>,
    /// Cached `[ubo, wallpaper, blur_b, sampler]` bind group (preblurred glass draw).
    wallpaper_blur_bg: Option<wgpu::BindGroup>,
}

impl GpuState {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> GpuState {
        // ONE shared bind group layout at group 0 for every glass and blur pipeline.
        // `immediate_size` stays 0 below so DX12 SM 5.1 never shifts the CBV to space1,
        // keeping the DXBC and SPIR-V ABIs identical.
        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("liquid-glass-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(UNIFORM_BYTES),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("liquid-glass"),
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });
        let ubo = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("liquid-glass-ubo"),
            size: u64::from(MAX_SLOTS) * SLOT_STRIDE,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("liquid-glass-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        // 1x1 opaque dark fallback (`[16, 20, 32, 255]`), bound until the wallpaper
        // worker delivers its first pyramid and as the dummy `t_tex1` of wallpaper-only draws.
        let dummy_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("liquid-glass-dummy"),
            size: wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &dummy_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &[16, 20, 32, 255],
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4), rows_per_image: Some(1) },
            wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
        );
        let dummy_view = dummy_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let module = |label: &str, sentinel: &str| {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(sentinel)),
            })
        };
        GpuState {
            bgl,
            pipeline_layout,
            ubo,
            sampler,
            dummy_view,
            glass_vs: module("liquid-glass-vs", GLASS_VS_SENTINEL),
            glass_ps: module("liquid-glass-ps", GLASS_PS_SENTINEL),
            blur_vs: module("liquid-glass-blur-vs", BLUR_VS_SENTINEL),
            blur_ps: module("liquid-glass-blur-ps", BLUR_PS_SENTINEL),
            glass_pipelines: HashMap::new(),
            blur_pipelines: HashMap::new(),
            wallpaper_view: None,
            wallpaper_gen: None,
            wallpaper_avg_luma: 0.0,
            wallpaper_bg: None,
            blur_a_view: None,
            blur_b_view: None,
            scratch_size: (0, 0),
            scratch_format: None,
            blur_ab_bg: None,
            blur_ba_bg: None,
            wallpaper_blur_bg: None,
        }
    }

    /// Builds a bind group `[ubo(0..144), tex0, tex1, sampler]` on the shared layout.
    fn bind_group(
        &self,
        device: &wgpu::Device,
        tex0: &wgpu::TextureView,
        tex1: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("liquid-glass-bg"),
            layout: &self.bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &self.ubo,
                        offset: 0,
                        size: wgpu::BufferSize::new(UNIFORM_BYTES),
                    }),
                },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(tex0) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(tex1) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&self.sampler) },
            ],
        })
    }

    fn create_glass_pipeline(
        &self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        cache: Option<&wgpu::PipelineCache>,
    ) -> wgpu::RenderPipeline {
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("liquid-glass-pass"),
            layout: Some(&self.pipeline_layout),
            vertex: wgpu::VertexState {
                module: &self.glass_vs,
                entry_point: Some(GLASS_VS_ENTRY),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &self.glass_ps,
                entry_point: Some(GLASS_PS_ENTRY),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache,
        })
    }

    fn create_blur_pipeline(
        &self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        cache: Option<&wgpu::PipelineCache>,
    ) -> wgpu::RenderPipeline {
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("liquid-glass-blur-pass"),
            layout: Some(&self.pipeline_layout),
            vertex: wgpu::VertexState {
                module: &self.blur_vs,
                entry_point: Some(BLUR_VS_ENTRY),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &self.blur_ps,
                entry_point: Some(BLUR_PS_ENTRY),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache,
        })
    }

    /// Ensures the glass pipeline for `(format, srgb_blend)` exists; returns `true` when
    /// a new pipeline was compiled (the caller then notes it on the frame).
    fn ensure_glass_pipeline(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        srgb_blend: bool,
        cache: Option<&wgpu::PipelineCache>,
    ) -> bool {
        let key = (format, srgb_blend);
        if self.glass_pipelines.contains_key(&key) {
            return false;
        }
        let pipeline = self.create_glass_pipeline(device, format, cache);
        self.glass_pipelines.insert(key, pipeline);
        true
    }

    /// Ensures the blur pipeline for `format` exists; returns `true` when newly compiled.
    fn ensure_blur_pipeline(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        cache: Option<&wgpu::PipelineCache>,
    ) -> bool {
        if self.blur_pipelines.contains_key(&format) {
            return false;
        }
        let pipeline = self.create_blur_pipeline(device, format, cache);
        self.blur_pipelines.insert(format, pipeline);
        true
    }

    /// Uploads a new wallpaper mip pyramid and invalidates the bind groups that reference
    /// the old view. Runs only when the host stamps a new `generation`, so the per-frame
    /// cost is zero while the wallpaper is unchanged (r[shell.backdrop]).
    fn upload_wallpaper(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, gw: &GlassWallpaper) {
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("liquid-glass-wallpaper"),
            size: wgpu::Extent3d {
                width: gw.width.max(1),
                height: gw.height.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: gw.mips.len().max(1) as u32,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        for (level, (width, height, rgba)) in gw.mips.iter().enumerate() {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &tex,
                    mip_level: level as u32,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 4),
                    rows_per_image: Some(*height),
                },
                wgpu::Extent3d { width: *width, height: *height, depth_or_array_layers: 1 },
            );
        }
        self.wallpaper_view = Some(tex.create_view(&wgpu::TextureViewDescriptor::default()));
        self.wallpaper_gen = Some(gw.generation);
        self.wallpaper_avg_luma = gw.avg_luma;
        self.wallpaper_bg = None;
        self.wallpaper_blur_bg = None;
    }

    /// Ensures the half-res separable-blur scratch textures exist for `width` x `height`
    /// at `format`, recreating them (and invalidating their bind groups) when stale.
    fn ensure_scratch(&mut self, device: &wgpu::Device, width: u32, height: u32, format: wgpu::TextureFormat) {
        let stale = self.scratch_format != Some(format)
            || self.scratch_size != (width, height)
            || self.blur_a_view.is_none()
            || self.blur_b_view.is_none();
        if !stale {
            return;
        }
        let make = |label: &str| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
        };
        let a = make("liquid-glass-blur-a");
        let b = make("liquid-glass-blur-b");
        self.blur_a_view = Some(a.create_view(&wgpu::TextureViewDescriptor::default()));
        self.blur_b_view = Some(b.create_view(&wgpu::TextureViewDescriptor::default()));
        self.scratch_size = (width, height);
        self.scratch_format = Some(format);
        self.blur_ab_bg = None;
        self.blur_ba_bg = None;
        self.wallpaper_blur_bg = None;
    }

    fn ensure_wallpaper_bg(&mut self, device: &wgpu::Device) {
        if self.wallpaper_bg.is_some() {
            return;
        }
        let tex0 = self.wallpaper_view.as_ref().unwrap_or(&self.dummy_view);
        let bg = self.bind_group(device, tex0, &self.dummy_view);
        self.wallpaper_bg = Some(bg);
    }

    fn ensure_blur_ab_bg(&mut self, device: &wgpu::Device) {
        if self.blur_ab_bg.is_some() {
            return;
        }
        let Some(tex0) = self.blur_a_view.as_ref() else {
            return;
        };
        let bg = self.bind_group(device, tex0, &self.dummy_view);
        self.blur_ab_bg = Some(bg);
    }

    fn ensure_blur_ba_bg(&mut self, device: &wgpu::Device) {
        if self.blur_ba_bg.is_some() {
            return;
        }
        let Some(tex0) = self.blur_b_view.as_ref() else {
            return;
        };
        let bg = self.bind_group(device, tex0, &self.dummy_view);
        self.blur_ba_bg = Some(bg);
    }

    fn ensure_wallpaper_blur_bg(&mut self, device: &wgpu::Device) {
        if self.wallpaper_blur_bg.is_some() {
            return;
        }
        let tex0 = self.wallpaper_view.as_ref().unwrap_or(&self.dummy_view);
        let Some(tex1) = self.blur_b_view.as_ref() else {
            return;
        };
        let bg = self.bind_group(device, tex0, tex1);
        self.wallpaper_blur_bg = Some(bg);
    }

    /// Drops the quarter-res scratch textures and their bind groups; returns `true` if any
    /// GPU texture was dropped.
    fn drop_scratch(&mut self) -> bool {
        let had = self.blur_a_view.is_some() || self.blur_b_view.is_some();
        self.blur_a_view = None;
        self.blur_b_view = None;
        self.blur_ab_bg = None;
        self.blur_ba_bg = None;
        self.wallpaper_blur_bg = None;
        self.scratch_size = (0, 0);
        self.scratch_format = None;
        had
    }

    /// Drops the wallpaper pyramid and its bind groups; returns `true` if a texture was dropped.
    fn drop_wallpaper(&mut self) -> bool {
        let had = self.wallpaper_view.is_some();
        self.wallpaper_view = None;
        self.wallpaper_gen = None;
        self.wallpaper_avg_luma = 0.0;
        self.wallpaper_bg = None;
        self.wallpaper_blur_bg = None;
        had
    }
}

/// The shell's Liquid Glass compositor (r[shell.one-morph], r[shell.backdrop]).
///
/// Inactive themes cost nothing: [`render`](rune::Compositor::render) falls through to
/// `f.draw_ui()` and drops every GPU resource, so VRAM returns to zero immediately.
pub struct GlassCompositor {
    gpu: Option<GpuState>,
    device_key: Option<rune::compose::DeviceKey>,
    last_drew_glass: bool,
    next_slot: u32,
    /// Sites whose live backdrop was pre-blurred this frame, keyed by `site.index`.
    preblurred: HashSet<u32>,
}

impl GlassCompositor {
    pub fn new() -> Self {
        Self {
            gpu: None,
            device_key: None,
            last_drew_glass: false,
            next_slot: 0,
            preblurred: HashSet::new(),
        }
    }
}

impl Default for GlassCompositor {
    fn default() -> Self {
        Self::new()
    }
}

impl rune::Compositor<Host> for GlassCompositor {
    fn render(&mut self, f: &mut rune::Frame<'_, Host>) {
        let theme = f.rt.state.theme();
        if !theme.uses_glass_shader() {
            // Zero-cost inactive path: no glass this frame, so drop every GPU resource
            // and let VRAM return to zero immediately (r[theme.tokens-only]).
            self.last_drew_glass = false;
            self.gpu = None;
            self.device_key = None;
            f.draw_ui();
            return;
        }

        let key = f.device_key();
        if self.device_key != Some(key) {
            // Device lost or replaced: rebuild all GPU state on the new device.
            self.gpu = None;
            self.device_key = Some(key);
        }
        if self.gpu.is_none() {
            // Lazy, idempotent registration of the embedded shader archives
            // (r[install.embed-or-bundle]) before the first module is created.
            register_once();
            self.gpu = Some(GpuState::new(f.device, f.queue));
        }
        let gpu = self.gpu.as_mut().expect("gpu initialized above");

        // Wallpaper mip-chain upload, only when the host stamps a new generation.
        if let Some(wallpaper) = f.rt.state.glass_wallpaper() {
            if gpu.wallpaper_gen != Some(wallpaper.generation) {
                gpu.upload_wallpaper(f.device, f.queue, wallpaper);
            }
        }

        self.next_slot = 0;
        self.preblurred.clear();
        f.prepare_ui();
        let clear = f.rt.clear_color();

        let device = f.device;
        let queue = f.queue;
        let pipeline_cache = f.pipeline_cache();
        let theme = &theme;
        let gpu = &mut *gpu;
        let next_slot = &mut self.next_slot;
        let preblurred = &mut self.preblurred;
        let mut drew_glass = false;
        let mut compiled_new = false;

        f.ui.draw_with_backdrop(f.encoder, f.target, clear, &mut |phase, site| {
            if site.mark != MARK_GLASS_WALLPAPER && site.mark != MARK_GLASS_LIVE {
                return;
            }
            drew_glass = true;
            match phase {
                rune::render::EffectPhase::Backdrop(encoder) => {
                    // The pre-blur exists only for live glass outside a layer, where the
                    // backdrop view covers the whole target.
                    if site.mark != MARK_GLASS_LIVE || site.in_layer {
                        return;
                    }
                    let Some(backdrop_view) = site.backdrop else {
                        return;
                    };
                    let params = unpack_effect_data(site.data);
                    let blur_px = params.blur_pt * site.scale;
                    if blur_px <= 1.5 || site.size[0] < 2 || site.size[1] < 2 {
                        return;
                    }
                    let iters: u32 = if blur_px > 26.0 {
                        3
                    } else if blur_px > 10.0 {
                        2
                    } else {
                        1
                    };
                    let needed_slots = 1 + iters * 2;
                    if *next_slot + needed_slots > MAX_SLOTS {
                        return;
                    }
                    let q_w = (site.size[0] / 4).max(1);
                    let q_h = (site.size[1] / 4).max(1);
                    gpu.ensure_scratch(device, q_w, q_h, site.format);

                    // Quarter-res scissor: expanded by the full multi-pass blur reach plus lens
                    // bevel + margin so consecutive H/V passes never pull transparent texels from
                    // outside the prior pass's scissor.
                    let bleed = blur_px * 3.0 + theme.glass_bevel * site.scale + 8.0;
                    let rect = site.instance.rect;
                    let x0 = ((rect[0] - bleed) * 0.25).floor().max(0.0) as u32;
                    let y0 = ((rect[1] - bleed) * 0.25).floor().max(0.0) as u32;
                    let x1 = ((rect[0] + rect[2] + bleed) * 0.25).ceil().min(q_w as f32) as u32;
                    let y1 = ((rect[1] + rect[3] + bleed) * 0.25).ceil().min(q_h as f32) as u32;
                    if x1 <= x0 || y1 <= y0 {
                        return;
                    }
                    if gpu.ensure_blur_pipeline(device, site.format, pipeline_cache.as_ref()) {
                        compiled_new = true;
                    }
                    gpu.ensure_blur_ab_bg(device);
                    gpu.ensure_blur_ba_bg(device);

                    // Pass 0: 4-tap bilinear box downsample (full-res backdrop -> quarter-res blur_b).
                    let slot_ds = *next_slot;
                    *next_slot += 1;
                    let uniforms_ds = GlassUniforms {
                        viewport_and_org: [q_w as f32, q_h as f32, 0.0, 0.0],
                        backdrop_and_luma: [site.size[0] as f32, site.size[1] as f32, 0.0, 0.0],
                        optics_a: [
                            1.0 / (site.size[0].max(1) as f32),
                            1.0 / (site.size[1].max(1) as f32),
                            0.0,
                            0.0,
                        ],
                        optics_b: [1.0, 0.0, 0.0, 0.0], // mode 0: 4-tap box downsample
                        blur_params: [0.0, 0.0, 1.0, 1.0],
                        ..Default::default()
                    };
                    queue.write_buffer(
                        &gpu.ubo,
                        u64::from(slot_ds) * SLOT_STRIDE,
                        &uniforms_to_bytes(&uniforms_ds),
                    );
                    let bg_ds = gpu.bind_group(device, backdrop_view, &gpu.dummy_view);
                    {
                        let pipeline = &gpu.blur_pipelines[&site.format];
                        let view = gpu.blur_b_view.as_ref().expect("scratch ensured above");
                        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("glass-blur-downsample"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view,
                                depth_slice: None,
                                resolve_target: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: None,
                            timestamp_writes: None,
                            occlusion_query_set: None,
                            multiview_mask: None,
                        });
                        pass.set_pipeline(pipeline);
                        pass.set_viewport(0.0, 0.0, q_w as f32, q_h as f32, 0.0, 1.0);
                        pass.set_scissor_rect(x0, y0, x1 - x0, y1 - y0);
                        pass.set_bind_group(0, &bg_ds, &[slot_ds * SLOT_STRIDE as u32]);
                        pass.draw(0..3, 0..1);
                    }

                    // Passes 1..iters: dense separable 9-tap Gaussian (step <= 1.45 texels so
                    // taps never skip pixels and sharp UI behind glass never ghosts). Final output
                    // always lands in `blur_b`.
                    let step = (blur_px / (8.5 * (iters as f32).sqrt())).clamp(0.75, 1.45);
                    for _ in 0..iters {
                        let slot_h = *next_slot;
                        *next_slot += 1;
                        let uniforms_h = GlassUniforms {
                            viewport_and_org: [q_w as f32, q_h as f32, 0.0, 0.0],
                            backdrop_and_luma: [q_w as f32, q_h as f32, 0.0, 0.0],
                            optics_a: [1.0 / (q_w.max(1) as f32), 0.0, 0.0, 0.0],
                            optics_b: [step, 1.0, 0.0, 0.0], // mode 1: dense Gaussian
                            blur_params: [0.0, 0.0, 1.0, 1.0],
                            ..Default::default()
                        };
                        queue.write_buffer(
                            &gpu.ubo,
                            u64::from(slot_h) * SLOT_STRIDE,
                            &uniforms_to_bytes(&uniforms_h),
                        );
                        {
                            let pipeline = &gpu.blur_pipelines[&site.format];
                            let bg_h = gpu.blur_ba_bg.as_ref().expect("ensured above");
                            let view = gpu.blur_a_view.as_ref().expect("scratch ensured above");
                            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                                label: Some("glass-blur-h"),
                                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                    view,
                                    depth_slice: None,
                                    resolve_target: None,
                                    ops: wgpu::Operations {
                                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                        store: wgpu::StoreOp::Store,
                                    },
                                })],
                                depth_stencil_attachment: None,
                                timestamp_writes: None,
                                occlusion_query_set: None,
                                multiview_mask: None,
                            });
                            pass.set_pipeline(pipeline);
                            pass.set_viewport(0.0, 0.0, q_w as f32, q_h as f32, 0.0, 1.0);
                            pass.set_scissor_rect(x0, y0, x1 - x0, y1 - y0);
                            pass.set_bind_group(0, bg_h, &[slot_h * SLOT_STRIDE as u32]);
                            pass.draw(0..3, 0..1);
                        }

                        let slot_v = *next_slot;
                        *next_slot += 1;
                        let uniforms_v = GlassUniforms {
                            viewport_and_org: [q_w as f32, q_h as f32, 0.0, 0.0],
                            backdrop_and_luma: [q_w as f32, q_h as f32, 0.0, 0.0],
                            optics_a: [0.0, 1.0 / (q_h.max(1) as f32), 0.0, 0.0],
                            optics_b: [step, 1.0, 0.0, 0.0], // mode 1: dense Gaussian
                            blur_params: [0.0, 0.0, 1.0, 1.0],
                            ..Default::default()
                        };
                        queue.write_buffer(
                            &gpu.ubo,
                            u64::from(slot_v) * SLOT_STRIDE,
                            &uniforms_to_bytes(&uniforms_v),
                        );
                        {
                            let pipeline = &gpu.blur_pipelines[&site.format];
                            let bg_v = gpu.blur_ab_bg.as_ref().expect("ensured above");
                            let view = gpu.blur_b_view.as_ref().expect("scratch ensured above");
                            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                                label: Some("glass-blur-v"),
                                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                    view,
                                    depth_slice: None,
                                    resolve_target: None,
                                    ops: wgpu::Operations {
                                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                        store: wgpu::StoreOp::Store,
                                    },
                                })],
                                depth_stencil_attachment: None,
                                timestamp_writes: None,
                                occlusion_query_set: None,
                                multiview_mask: None,
                            });
                            pass.set_pipeline(pipeline);
                            pass.set_viewport(0.0, 0.0, q_w as f32, q_h as f32, 0.0, 1.0);
                            pass.set_scissor_rect(x0, y0, x1 - x0, y1 - y0);
                            pass.set_bind_group(0, bg_v, &[slot_v * SLOT_STRIDE as u32]);
                            pass.draw(0..3, 0..1);
                        }
                    }
                    preblurred.insert(site.index);
                }
                rune::render::EffectPhase::Draw(pass) => {
                    if *next_slot >= MAX_SLOTS {
                        return;
                    }
                    let slot = *next_slot;
                    *next_slot += 1;
                    let params = unpack_effect_data(site.data);
                    let has_live =
                        site.mark == MARK_GLASS_LIVE && !site.in_layer && site.backdrop.is_some();
                    let is_preblurred = has_live
                        && preblurred.contains(&site.index)
                        && gpu.blur_b_view.is_some();
                    let srgb_manual = format_needs_manual_srgb(site.format, site.srgb_blend);
                    let packed_flags = u32::from(params.is_light)
                        | (if srgb_manual { 2 } else { 0 })
                        | (if is_preblurred { 4 } else { 0 });
                    // `site.origin` is `[0, 0]` outside a layer, so subtracting it handles
                    // both window-space and layer-space rects cleanly.
                    let rect = site.instance.rect;
                    let uniforms = GlassUniforms {
                        rect_px: [
                            rect[0] - site.origin[0],
                            rect[1] - site.origin[1],
                            rect[2],
                            rect[3],
                        ],
                        viewport_and_org: [
                            site.size[0] as f32,
                            site.size[1] as f32,
                            site.origin[0],
                            site.origin[1],
                        ],
                        backdrop_and_luma: [
                            site.size[0] as f32,
                            site.size[1] as f32,
                            gpu.wallpaper_avg_luma,
                            f32::from(params.layer_depth),
                        ],
                        radii_px: site.instance.radii,
                        tint_rgba: [params.tint.r, params.tint.g, params.tint.b, params.tint_opacity],
                        optics_a: [
                            theme.glass_refraction * params.refraction_scale,
                            theme.glass_dispersion * params.refraction_scale,
                            theme.glass_bevel * site.scale,
                            theme.glass_specular,
                        ],
                        optics_b: [
                            params.blur_pt * site.scale,
                            theme.glass_vibrancy,
                            site.opacity,
                            if has_live { 1.0 } else { 0.0 },
                        ],
                        flags: [site.scale, theme.glass_rim, theme.glass_depth, packed_flags as f32],
                        blur_params: [0.0; 4],
                    };
                    queue.write_buffer(
                        &gpu.ubo,
                        u64::from(slot) * SLOT_STRIDE,
                        &uniforms_to_bytes(&uniforms),
                    );
                    if site.scissor[2] == 0 || site.scissor[3] == 0 {
                        return;
                    }

                    // Bind group selection: wallpaper-only draws use the cached wallpaper
                    // group, preblurred live draws the cached wallpaper+blur_b group, and
                    // the rare un-preblurred live draw gets a lightweight transient group
                    // (only 1-3 live panels exist at once).
                    enum Bg {
                        Wallpaper,
                        WallpaperBlurB,
                        Live,
                    }
                    let kind = if !has_live {
                        Bg::Wallpaper
                    } else if is_preblurred {
                        Bg::WallpaperBlurB
                    } else {
                        Bg::Live
                    };
                    match kind {
                        Bg::Wallpaper => gpu.ensure_wallpaper_bg(device),
                        Bg::WallpaperBlurB => gpu.ensure_wallpaper_blur_bg(device),
                        Bg::Live => {}
                    }
                    if gpu.ensure_glass_pipeline(device, site.format, site.srgb_blend, pipeline_cache.as_ref()) {
                        compiled_new = true;
                    }
                    let pipeline = &gpu.glass_pipelines[&(site.format, site.srgb_blend)];
                    let live_bg;
                    let bg: &wgpu::BindGroup = match kind {
                        Bg::Wallpaper => gpu.wallpaper_bg.as_ref().expect("ensured above"),
                        Bg::WallpaperBlurB => gpu.wallpaper_blur_bg.as_ref().expect("ensured above"),
                        Bg::Live => {
                            let tex0 = gpu.wallpaper_view.as_ref().unwrap_or(&gpu.dummy_view);
                            let tex1 = site.backdrop.expect("has_live checked the backdrop");
                            live_bg = gpu.bind_group(device, tex0, tex1);
                            &live_bg
                        }
                    };
                    pass.set_pipeline(pipeline);
                    pass.set_scissor_rect(site.scissor[0], site.scissor[1], site.scissor[2], site.scissor[3]);
                    pass.set_bind_group(0, bg, &[slot * SLOT_STRIDE as u32]);
                    pass.draw(0..6, 0..1);
                }
            }
        });

        self.last_drew_glass = drew_glass;
        if compiled_new {
            f.note_pipeline_compiled();
        }
    }

    fn draws_own(&self) -> bool {
        self.last_drew_glass
    }

    fn partial_frames(&self) -> bool {
        false
    }

    fn release_gpu(&mut self) {
        self.gpu = None;
        self.device_key = None;
    }

    fn trim_caches(&mut self, trim: rune::CacheTrim) -> bool {
        let full = matches!(
            trim,
            rune::CacheTrim::Rest { all: true } | rune::CacheTrim::MemoryWarning { .. }
        );
        if !full {
            return false;
        }
        let mut dropped = false;
        if let Some(gpu) = &mut self.gpu {
            dropped |= gpu.drop_scratch();
            if !self.last_drew_glass {
                dropped |= gpu.drop_wallpaper();
            }
        }
        dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(tint: [f32; 3], opacity: f32, blur: f32, light: bool, depth: u8, refract: f32) -> GlassSlotParams {
        GlassSlotParams {
            tint: rune::Color { r: tint[0], g: tint[1], b: tint[2], a: 1.0 },
            tint_opacity: opacity,
            blur_pt: blur,
            is_light: light,
            layer_depth: depth,
            refraction_scale: refract,
        }
    }

    #[test]
    fn uniforms_are_exactly_144_bytes_and_fit_the_slot_stride() {
        assert_eq!(std::mem::size_of::<GlassUniforms>(), UNIFORM_BYTES as usize);
        assert!(UNIFORM_BYTES <= SLOT_STRIDE, "one uniform block must fit its slot stride");
        assert_eq!(u64::from(MAX_SLOTS) * SLOT_STRIDE, 65_536);
    }

    #[test]
    fn uniforms_serialize_little_endian_in_field_order() {
        let u = GlassUniforms {
            rect_px: [1.0, 2.0, 3.0, 4.0],
            viewport_and_org: [5.0, 6.0, 7.0, 8.0],
            flags: [0.0, 0.0, 0.0, 7.0],
            ..Default::default()
        };
        let bytes = uniforms_to_bytes(&u);
        assert_eq!(bytes.len(), 144);
        assert_eq!(&bytes[0..4], &1.0f32.to_le_bytes());
        assert_eq!(&bytes[4..8], &2.0f32.to_le_bytes());
        assert_eq!(&bytes[12..16], &4.0f32.to_le_bytes());
        // `viewport_and_org` starts at float lane 4 (byte 16).
        assert_eq!(&bytes[16..20], &5.0f32.to_le_bytes());
        // `flags` starts at float lane 28 (byte 112); its last lane holds 7.0.
        assert_eq!(&bytes[112..116], &0.0f32.to_le_bytes());
        assert_eq!(&bytes[124..128], &7.0f32.to_le_bytes());
        // Everything not explicitly set stays zero.
        assert_eq!(&bytes[128..144], &[0u8; 16]);
        let zero = uniforms_to_bytes(&GlassUniforms::default());
        assert_eq!(zero, [0u8; 144]);
    }

    #[test]
    fn srgb_u8_round_trips_exactly_through_the_linear_domain() {
        for v in 0u8..=255 {
            assert_eq!(linear_to_srgb_u8(srgb_u8_to_linear(v)), v, "sRGB lane {v} must round-trip");
        }
    }

    #[test]
    fn effect_data_round_trips_within_srgb_quantization() {
        let cases = [
            params([0.0, 0.0, 0.0], 0.0, 0.0, false, 0, 0.0),
            params([1.0, 1.0, 1.0], 1.0, 48.0, true, 15, 2.0),
            params([0.2158, 0.5, 0.9], 0.75, 12.5, true, 7, 1.25),
            params([0.003, 0.5, 0.997], 0.5, 1.5, false, 3, 0.5),
        ];
        for p in cases {
            let data = pack_effect_data(p);
            let back = unpack_effect_data(data);
            assert_eq!(back.tint_opacity, p.tint_opacity);
            assert_eq!(back.blur_pt, p.blur_pt);
            assert_eq!(back.is_light, p.is_light);
            assert_eq!(back.layer_depth, p.layer_depth);
            assert_eq!(back.refraction_scale, p.refraction_scale);
            for (a, b) in [(back.tint.r, p.tint.r), (back.tint.g, p.tint.g), (back.tint.b, p.tint.b)] {
                assert!((a - b).abs() <= 0.02, "tint channel {a} vs {b} exceeds 1/255 sRGB quantization");
            }
        }
    }

    #[test]
    fn effect_data_clamps_out_of_range_fields() {
        let data = pack_effect_data(params([2.0, -1.0, 0.5], 5.0, 100.0, true, 200, 7.0));
        assert_eq!(data[0], 1.0);
        assert_eq!(data[1], 48.0);
        assert_eq!(data[3], 2.0);
        let back = unpack_effect_data(data);
        assert_eq!(back.layer_depth, 15, "layer_depth saturates at 4 bits");
        assert!(back.is_light);
        assert_eq!(back.tint.r, 1.0, "over-bright tint clamps to white");
        assert_eq!(back.tint.g, 0.0, "negative tint clamps to black");
    }

    #[test]
    fn effect_data_never_produces_nan_or_inf() {
        let extremes = [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::MAX,
            f32::MIN,
            -1.0,
            -0.0,
            0.0,
            1.0,
        ];
        let tints = [
            [0.0, 0.0, 0.0],
            [1.0, 1.0, 1.0],
            [f32::NAN, f32::INFINITY, f32::NEG_INFINITY],
            [f32::MAX, f32::MIN, -0.0],
        ];
        for opacity in extremes {
            for blur in extremes {
                for refract in extremes {
                    for tint in tints {
                        for depth in [0u8, 7, 15, 16, 255] {
                            for light in [false, true] {
                                let data = pack_effect_data(params(tint, opacity, blur, light, depth, refract));
                                for (i, v) in data.iter().enumerate() {
                                    assert!(v.is_finite(), "data[{i}] = {v:?} is not finite");
                                }
                                // Bits 29..31 are always zero, so the exponent is never 0xFF.
                                assert_eq!(data[2].to_bits() >> 29, 0);
                                let _ = unpack_effect_data(data);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn unpack_accepts_arbitrary_lane_bits_without_panicking() {
        for bits in [0u32, 1, 0x7FC0_0000, 0xFF80_0000, u32::MAX, MARK_GLASS_WALLPAPER] {
            let _ = unpack_effect_data([0.5, 1.0, f32::from_bits(bits), 2.0]);
        }
    }

    #[test]
    fn manual_srgb_is_only_for_plain_unorm_targets() {
        assert!(format_needs_manual_srgb(wgpu::TextureFormat::Bgra8Unorm, false));
        assert!(format_needs_manual_srgb(wgpu::TextureFormat::Rgba8Unorm, false));
        assert!(format_needs_manual_srgb(wgpu::TextureFormat::Bgra8Unorm, true));
        assert!(!format_needs_manual_srgb(wgpu::TextureFormat::Bgra8UnormSrgb, false));
        assert!(!format_needs_manual_srgb(wgpu::TextureFormat::Rgba8UnormSrgb, false));
        assert!(!format_needs_manual_srgb(wgpu::TextureFormat::Rgba16Float, false));
        assert!(!format_needs_manual_srgb(wgpu::TextureFormat::Bgra8UnormSrgb, true));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn dx12_glass_pipelines_and_draw_produce_visible_pixels() {
        use std::sync::{Arc, Mutex};
        register_once();
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let Ok(adapter) = instance
            .request_adapter(&wgpu::RequestAdapterOptions::default())
            .into_inner()
        else {
            // Headless CI VMs without a DX12 GPU or WARP adapter skip the live draw assertion.
            return;
        };
        let Ok((device, queue)) = adapter
            .request_device(&wgpu::DeviceDescriptor::default())
            .into_inner()
        else {
            return;
        };
        let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let err_sink = errors.clone();
        device.on_uncaptured_error(Arc::new(move |err| {
            err_sink.lock().unwrap().push(format!("{err:?}"));
        }));

        let mut gpu = GpuState::new(&device, &queue);
        let fmt = wgpu::TextureFormat::Bgra8UnormSrgb;
        gpu.ensure_glass_pipeline(&device, fmt, false, None);
        gpu.ensure_blur_pipeline(&device, fmt, None);
        gpu.ensure_scratch(&device, 32, 32, fmt);
        gpu.ensure_wallpaper_bg(&device);
        gpu.ensure_blur_ab_bg(&device);
        gpu.ensure_wallpaper_blur_bg(&device);

        // Exercise both the 2-pass separable blur pipeline and the live glass pipeline onto an
        // offscreen target and verify zero DX12 errors plus visible opaque output pixels.
        let target_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("glass-test-rt"),
            size: wgpu::Extent3d { width: 64, height: 64, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: fmt,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let target_view = target_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let blur_h_u = GlassUniforms {
            viewport_and_org: [32.0, 32.0, 0.0, 0.0],
            backdrop_and_luma: [64.0, 64.0, 0.0, 0.0],
            optics_a: [1.0 / 64.0, 1.0 / 64.0, 0.0, 0.0],
            optics_b: [1.0, 0.0, 0.0, 0.0],
            blur_params: [0.0, 0.0, 1.0, 1.0],
            ..Default::default()
        };
        let blur_v_u = GlassUniforms {
            viewport_and_org: [32.0, 32.0, 0.0, 0.0],
            backdrop_and_luma: [32.0, 32.0, 0.0, 0.0],
            optics_a: [0.0, 1.0 / 32.0, 0.0, 0.0],
            optics_b: [1.2, 1.0, 0.0, 0.0],
            blur_params: [0.0, 0.0, 1.0, 1.0],
            ..Default::default()
        };
        let glass_u = GlassUniforms {
            rect_px: [4.0, 4.0, 56.0, 56.0],
            viewport_and_org: [64.0, 64.0, 0.0, 0.0],
            backdrop_and_luma: [64.0, 64.0, 0.3, 0.0],
            radii_px: [12.0, 12.0, 12.0, 12.0],
            tint_rgba: [0.1, 0.3, 0.8, 0.5],
            optics_a: [0.68, 0.55, 16.0, 0.78],
            optics_b: [5.0, 1.28, 1.0, 1.0],
            flags: [1.0, 0.35, 0.18, 4.0],
            blur_params: [0.0; 4],
        };
        queue.write_buffer(&gpu.ubo, 0, &uniforms_to_bytes(&blur_h_u));
        queue.write_buffer(&gpu.ubo, SLOT_STRIDE, &uniforms_to_bytes(&blur_v_u));
        queue.write_buffer(&gpu.ubo, SLOT_STRIDE * 2, &uniforms_to_bytes(&glass_u));

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("glass-test-blur-h"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: gpu.blur_a_view.as_ref().unwrap(),
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&gpu.blur_pipelines[&fmt]);
            pass.set_viewport(0.0, 0.0, 32.0, 32.0, 0.0, 1.0);
            pass.set_scissor_rect(0, 0, 32, 32);
            pass.set_bind_group(0, gpu.wallpaper_bg.as_ref().unwrap(), &[0]);
            pass.draw(0..3, 0..1);
        }
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("glass-test-blur-v"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: gpu.blur_b_view.as_ref().unwrap(),
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&gpu.blur_pipelines[&fmt]);
            pass.set_viewport(0.0, 0.0, 32.0, 32.0, 0.0, 1.0);
            pass.set_scissor_rect(0, 0, 32, 32);
            pass.set_bind_group(0, gpu.blur_ab_bg.as_ref().unwrap(), &[SLOT_STRIDE as u32]);
            pass.draw(0..3, 0..1);
        }
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("glass-test-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&gpu.glass_pipelines[&(fmt, false)]);
            pass.set_scissor_rect(0, 0, 64, 64);
            pass.set_bind_group(0, gpu.wallpaper_blur_bg.as_ref().unwrap(), &[(SLOT_STRIDE * 2) as u32]);
            pass.draw(0..6, 0..1);
        }
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("glass-test-readback"),
            size: 256 * 64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(256), rows_per_image: Some(64) },
            },
            wgpu::Extent3d { width: 64, height: 64, depth_or_array_layers: 1 },
        );
        queue.submit([encoder.finish()]);
        let _ = device.poll(wgpu::PollType::Wait { submission_index: None, timeout: None });

        let errs = errors.lock().unwrap().clone();
        assert!(errs.is_empty(), "DX12 GPU errors: {errs:#?}");

        let slice = readback.slice(..);
        let mapped = Arc::new(Mutex::new(None));
        let m2 = mapped.clone();
        slice.map_async(wgpu::MapMode::Read, move |res| { *m2.lock().unwrap() = Some(res); });
        let _ = device.poll(wgpu::PollType::Wait { submission_index: None, timeout: None });
        mapped.lock().unwrap().take().unwrap().expect("map readback");
        let data = slice.get_mapped_range().expect("mapped readback range");
        let center_off = 32 * 256 + 32 * 4;
        let px = [data[center_off], data[center_off + 1], data[center_off + 2], data[center_off + 3]];
        assert!(px[3] > 200, "expected opaque glass pixel at center, got BGRA {px:?}");
    }
}
