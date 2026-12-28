//! Offscreen render targets (`rune-render`), runtime-to-offscreen submission, and PNG writing.

pub use rune_render_core::{OFFSCREEN_FORMAT, OFFSCREEN_FORMAT_LINEAR, Offscreen};

/// Minimum staging buffer size for readback (`> 4 MiB` so dedicated heaps release immediately on drop).
pub const MIN_DEDICATED_READBACK_BYTES: u64 = 4 * 1024 * 1024 + 256;

/// Cap offscreen PNG readback at 16 MP (4096×4096) so an oversized surface cannot allocate an unbounded staging buffer.
pub const MAX_READBACK_PIXELS: u64 = 16_777_216;

/// Returns `(padded_bytes_per_row, staging_buffer_bytes)` for a readback of `width × height`.
pub fn readback_staging_layout(width: u32, height: u32) -> Result<(u32, u64), String> {
    if width == 0 || height == 0 {
        return Err("offscreen capture requires non-zero dimensions".into());
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_READBACK_PIXELS {
        return Err(format!(
            "offscreen capture dimensions {width}x{height} ({pixels} px) exceed maximum {MAX_READBACK_PIXELS} pixels"
        ));
    }
    let row_bytes = width.checked_mul(4).ok_or_else(|| "capture width overflow".to_string())?;
    let align = rune_gpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let padded_row = row_bytes
        .checked_add(align - 1)
        .map(|n| (n / align) * align)
        .ok_or_else(|| "capture row alignment overflow".to_string())?;
    let image_bytes = u64::from(padded_row)
        .checked_mul(u64::from(height))
        .ok_or_else(|| "capture buffer size overflow".to_string())?;
    Ok((padded_row, image_bytes.max(MIN_DEDICATED_READBACK_BYTES)))
}

/// Converts premultiplied RGBA8/BGRA8 readback bytes into straight-alpha RGBA8 in place.
pub fn unpremultiply_to_straight_rgba(pixels: &mut [u8], bgra: bool) {
    for p in pixels.chunks_exact_mut(4) {
        if bgra { p.swap(0, 2); }
        let a = p[3];
        if a == 0 {
            p[0] = 0;
            p[1] = 0;
            p[2] = 0;
        } else if a < 255 {
            let a32 = u32::from(a);
            for c in &mut p[..3] {
                *c = ((u32::from(*c) * 255 + a32 / 2) / a32).min(255) as u8;
            }
        }
    }
}

impl super::Renderer {
    /// Renders `rt` into a one-shot offscreen texture matching `self.format()` and submits an
    /// asynchronous copy into a staging readback buffer so GPU wait + unpremultiply run off the UI thread.
    #[cfg(not(target_arch = "wasm32"))]
    #[doc(hidden)] pub fn capture_runtime_core_async(
        &mut self,
        device: &rune_gpu::Device,
        queue: &rune_gpu::Queue,
        rt: &mut crate::runtime::RuntimeCore,
        width: u32,
        height: u32,
    ) -> Result<crate::window::handle::PendingCapture, String> {
        let (padded_row, staging_bytes) = readback_staging_layout(width, height)?;
        let format = self.format();
        let bgra = match format {
            rune_gpu::TextureFormat::Bgra8UnormSrgb | rune_gpu::TextureFormat::Bgra8Unorm => true,
            rune_gpu::TextureFormat::Rgba8UnormSrgb | rune_gpu::TextureFormat::Rgba8Unorm => false,
            other => return Err(format!("unsupported capture surface format: {other:?}")),
        };
        let size = (width, height);
        self.upload_images(device, queue, &mut rt.images);
        #[cfg(feature = "native-surface")]
        super::runtime_hooks::prepare_gpu_surfaces(self, device, queue, rt, size);
        self.set_fade_stops(rt.fade_stops());
        self.set_element_shaders(rt.element_shaders());
        self.set_layer_masks(rt.layer_masks());
        self.set_layer_motion_blurs(rt.layer_motion_blurs());
        self.set_layer_scroll_fade_blurs(rt.layer_scroll_fade_blurs());
        self.set_layer_drop_shadows(rt.layer_drop_shadows());
        self.set_backdrop_filters(rt.backdrop_filters());
        self.set_presence_blur_cohort(rt.presence_blur_cohort());
        self.set_effect_backdrops(rt.effect_backdrops());
        self.set_spatial_nodes(rt.spatial_nodes());
        self.core.prepare_offscreen_instances(
            device,
            queue,
            &mut rt.text.atlas,
            &rt.instances,
            size,
        );
        let texture = device.create_texture(&rune_gpu::TextureDescriptor {
            label: Some("unidtk-desktop offscreen capture"),
            size: rune_gpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: rune_gpu::TextureDimension::D2,
            format,
            usage: rune_gpu::TextureUsages::RENDER_ATTACHMENT | rune_gpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        let buffer = device.create_buffer(&rune_gpu::BufferDescriptor {
            label: Some("unidtk-desktop capture readback"),
            size: staging_bytes,
            usage: rune_gpu::BufferUsages::COPY_DST | rune_gpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        self.draw(&mut encoder, &view, rt.clear_color_for([width as f32, height as f32]));
        encoder.copy_texture_to_buffer(
            rune_gpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: rune_gpu::Origin3d::ZERO,
                aspect: rune_gpu::TextureAspect::All,
            },
            rune_gpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: rune_gpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_row),
                    rows_per_image: Some(height),
                },
            },
            rune_gpu::Extent3d { width, height, depth_or_array_layers: 1 },
        );
        let submission = self.submit(queue, encoder);
        self.sync_confirmed_tiled_residency(&mut rt.text.atlas);
        let (map_tx, map_rx) = std::sync::mpsc::sync_channel(1);
        buffer.slice(..).map_async(rune_gpu::MapMode::Read, move |res| {
            let _ = map_tx.send(res.map_err(|e| format!("GPU readback map failed: {e:?}")));
        });
        Ok(crate::window::handle::PendingCapture {
            device: device.clone(),
            buffer,
            submission,
            width,
            height,
            padded_row,
            bgra,
            map_rx,
        })
    }
    /// Publishes newly confirmed tiled `El::cache` residency into `atlas` immediately after
    /// submitting a frame that encoded dirty tiles, without advertising unsubmitted tiles during
    /// `prepare`.
    #[inline]
    #[doc(hidden)] pub fn sync_confirmed_tiled_residency(&mut self, atlas: &mut crate::text::Atlas) {
        if self.core.has_pending_tile_renders() {
            self.core.sync_resident_caches(&mut atlas.resident_caches);
            self.core.sync_resident_cache_tiles(&mut atlas.resident_cache_tiles);
        }
    }

    #[inline(always)]
    pub fn render_runtime_to_offscreen<S: 'static>(
        &mut self,
        device: &rune_gpu::Device,
        queue: &rune_gpu::Queue,
        target: &Offscreen,
        rt: &mut crate::Runtime<S>,
    ) {
        let _ = self.render_runtime_core_to_offscreen(device, queue, target, rt.core_mut(), &mut |_| {});
    }

    #[inline(always)]
    pub fn render_runtime_to_offscreen_with<S: 'static>(
        &mut self,
        device: &rune_gpu::Device,
        queue: &rune_gpu::Queue,
        target: &Offscreen,
        rt: &mut crate::Runtime<S>,
        before_submit: impl FnOnce(&mut rune_gpu::CommandEncoder),
    ) -> rune_gpu::SubmissionIndex {
        let mut before_submit = Some(before_submit);
        self.render_runtime_core_to_offscreen(device, queue, target, rt.core_mut(), &mut |enc| {
            if let Some(f) = before_submit.take() {
                f(enc);
            }
        })
    }

    #[inline(never)]
    fn render_runtime_core_to_offscreen(
        &mut self,
        device: &rune_gpu::Device,
        queue: &rune_gpu::Queue,
        target: &Offscreen,
        rt: &mut crate::runtime::RuntimeCore,
        before_submit: &mut dyn FnMut(&mut rune_gpu::CommandEncoder),
    ) -> rune_gpu::SubmissionIndex {
        let size = (target.width, target.height);
        self.upload_images(device, queue, &mut rt.images);
        #[cfg(feature = "native-surface")]
        super::runtime_hooks::prepare_gpu_surfaces(self, device, queue, rt, size);
        self.set_fade_stops(rt.fade_stops());
        self.set_element_shaders(rt.element_shaders());
        self.set_layer_masks(rt.layer_masks());
        self.set_layer_motion_blurs(rt.layer_motion_blurs());
        self.set_layer_scroll_fade_blurs(rt.layer_scroll_fade_blurs());
        self.set_layer_drop_shadows(rt.layer_drop_shadows());
        self.set_backdrop_filters(rt.backdrop_filters());
        self.set_presence_blur_cohort(rt.presence_blur_cohort());
        self.set_effect_backdrops(rt.effect_backdrops());
        self.set_spatial_nodes(rt.spatial_nodes());
        self.core.prepare_offscreen_instances(
            device,
            queue,
            &mut rt.text.atlas,
            &rt.instances,
            size,
        );
        let mut encoder = device.create_command_encoder(&Default::default());
        self.draw(&mut encoder, &target.view, rt.clear_color_for([size.0 as f32, size.1 as f32]));
        target.copy(&mut encoder);
        let captures = rt.take_frame_captures();
        let capture_batch = if !captures.is_empty() {
            let can_copy = target
                .texture()
                .usage()
                .contains(rune_gpu::TextureUsages::COPY_SRC);
            crate::frame::capture::encode_gpu_captures(
                device,
                &mut encoder,
                target.texture(),
                can_copy,
                self.format(),
                self.srgb_blend(),
                size,
                rt.env.scale,
                captures,
                &mut |id, res| rt.answer_frame_capture(id, res),
            )
        } else {
            None
        };
        before_submit(&mut encoder);
        let submission = self.submit(queue, encoder);
        self.sync_confirmed_tiled_residency(&mut rt.text.atlas);
        if let Some(batch) = capture_batch {
            for (id, res) in batch.finish_blocking(device) {
                rt.answer_frame_capture(id, res);
            }
        }
        for id in rt.take_after_presented() {
            rt.answer_after_presented(id, crate::PresentedOutcome::Presented(None));
        }
        submission
    }
}

pub fn write_png(
    path: &std::path::Path,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> std::io::Result<()> {
    #[cfg(all(not(all(target_arch = "wasm32", target_os = "unknown")), feature = "png"))]
    {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let opts = rune_codecs::png::EncodeOptions {
            srgb: Some(rune_codecs::png::SrgbIntent::Perceptual),
            ..rune_codecs::png::EncodeOptions::default()
        };
        let bytes = rune_codecs::png::encode_rgba8_with_options(width, height, rgba, &opts)
            .map_err(std::io::Error::other)?;
        std::fs::write(path, bytes)
    }
    #[cfg(all(not(target_arch = "wasm32"), not(feature = "png")))]
    {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let bytes = rune_transfer::drag_out::encode_png_stored(width, height, rgba).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid PNG dimensions or RGBA buffer",
            )
        })?;
        std::fs::write(path, bytes)
    }
    #[cfg(all(target_arch = "wasm32", any(target_os = "unknown", not(feature = "png"))))]
    {
        let _ = (path, width, height, rgba);
        #[cfg(target_os = "unknown")]
        let message = "write_png is unsupported on browser wasm32";
        #[cfg(not(target_os = "unknown"))]
        let message = "write_png is unsupported on wasm32 without the `png` feature";
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            message,
        ))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl super::Renderer {
    /// Synchronously captures the isolated element subtree named `key` from `rt` on the GPU into
    /// straight-alpha sRGB [`Pixels`](crate::Pixels) at `rt`'s physical scale.
    ///
    /// Supports all GPU-only features (layer blur, arbitrary rotation, linear blending). Call
    /// [`Runtime::frame`](crate::Runtime::frame) before capturing. For live windowed apps, prefer
    /// [`Tx::capture_subtree`](crate::Tx::capture_subtree) which reads back asynchronously without
    /// blocking the UI thread.
    #[inline(always)]
    pub fn capture_subtree_pixels<S: 'static>(
        &mut self,
        device: &rune_gpu::Device,
        queue: &rune_gpu::Queue,
        rt: &mut crate::Runtime<S>,
        key: &str,
    ) -> Result<crate::Pixels, String> {
        self.capture_subtree_core_pixels(device, queue, rt.core_mut(), key)
    }

    #[inline(never)]
    fn capture_subtree_core_pixels(
        &mut self,
        device: &rune_gpu::Device,
        queue: &rune_gpu::Queue,
        core: &mut crate::runtime::RuntimeCore,
        key: &str,
    ) -> Result<crate::Pixels, String> {
        crate::el::used::mark_subtree_capture();
        let capture = core.prepare_subtree_capture_bounded(key, self.max_texture_dim())?;
        self.capture_prepared_subtree_pixels(
            device,
            queue,
            &mut core.images,
            &mut core.text.atlas,
            &capture,
        )
    }
}
