//! HDR export read-back as P010: the accumulator encoded (PQ or HLG) and converted to limited-range
//! 10-bit Y'CbCr 4:2:0 on the GPU (`hdr_p010.wgsl`), so an HDR export reads back 3 bytes per pixel of
//! finished picture instead of 16 bytes of floats for the CPU to encode and convert.

use crate::{GpuCompositor, wait_submission_mapped};

/// What the conversion needs to know about the output signal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct P010Params {
    /// Luma coefficients of the matrix (BT.2020 for Rec. 2100).
    pub kr: f32,
    pub kb: f32,
    /// HLG (true) or PQ (false) transfer.
    pub hlg: bool,
}

/// A picture in P010: 16-bit little-endian samples with the 10-bit code in the top bits, a
/// `w * h` luma plane followed by a `ceil(w/2) * ceil(h/2)` plane of interleaved Cb, Cr.
#[derive(Clone, Debug, PartialEq)]
pub struct P010Picture {
    pub w: u32,
    pub h: u32,
    pub y: Vec<u16>,
    pub uv: Vec<u16>,
}

impl P010Picture {
    /// The planes as one little-endian byte buffer: luma, then the interleaved chroma.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity((self.y.len() + self.uv.len()) * 2);
        for s in self.y.iter().chain(&self.uv) {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }
}

/// Pipelines and targets of the conversion, created on first use.
pub(crate) struct P010Stage {
    bgl: wgpu::BindGroupLayout,
    luma: wgpu::RenderPipeline,
    chroma: wgpu::RenderPipeline,
    uniforms: wgpu::Buffer,
    targets: Option<Targets>,
}

struct Targets {
    size: (u32, u32),
    y: wgpu::Texture,
    y_view: wgpu::TextureView,
    c: wgpu::Texture,
    c_view: wgpu::TextureView,
    y_buf: wgpu::Buffer,
    c_buf: wgpu::Buffer,
}

fn pitch(bytes: u32) -> u32 {
    bytes.div_ceil(256) * 256
}

impl P010Stage {
    fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("filmcraft-hdr-p010"),
            source: wgpu::ShaderSource::Wgsl(include_str!("hdr_p010.wgsl").into()),
        });
        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("hdr-p010"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                    count: None,
                },
            ],
        });
        let layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: Some("hdr-p010"), bind_group_layouts: &[Some(&bgl)], immediate_size: 0 });
        let pipeline = |entry: &str, format: wgpu::TextureFormat| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(entry),
                layout: Some(&layout),
                vertex: wgpu::VertexState { module: &module, entry_point: Some("vs_full"), compilation_options: Default::default(), buffers: &[] },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState { format, blend: None, write_mask: wgpu::ColorWrites::ALL })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let luma = pipeline("fs_luma", wgpu::TextureFormat::R16Uint);
        let chroma = pipeline("fs_chroma", wgpu::TextureFormat::Rg16Uint);
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("hdr-p010-params"),
            size: 32,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        P010Stage { bgl, luma, chroma, uniforms, targets: None }
    }

    fn ensure_targets(&mut self, device: &wgpu::Device, w: u32, h: u32) {
        if self.targets.as_ref().is_none_or(|t| t.size != (w, h)) {
            let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
            let texture = |label, width, height, format| {
                device.create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                })
            };
            let buffer = |label, size: u64| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                })
            };
            let y = texture("p010-luma", w, h, wgpu::TextureFormat::R16Uint);
            let c = texture("p010-chroma", cw, ch, wgpu::TextureFormat::Rg16Uint);
            self.targets = Some(Targets {
                size: (w, h),
                y_view: y.create_view(&Default::default()),
                c_view: c.create_view(&Default::default()),
                y,
                c,
                y_buf: buffer("p010-luma-readback", u64::from(pitch(w * 2)) * u64::from(h)),
                c_buf: buffer("p010-chroma-readback", u64::from(pitch(cw * 4)) * u64::from(ch)),
            });
        }
    }
}

impl GpuCompositor {
    /// Export rendering for an HDR output: `plan` composited, then encoded and converted to P010 on
    /// the GPU. `None` on a failed read-back or a size the textures cannot hold.
    pub fn render_export_p010_prepared(
        &mut self,
        plan: &filmcraft_render::plan::FramePlan,
        prep: Option<&crate::PreparedPlan>,
        params: P010Params,
    ) -> Option<P010Picture> {
        let t = std::time::Instant::now();
        self.render_plan(plan, prep, true, false);
        crate::export_renderer::timing::add_draw(t.elapsed());
        // one frame in 120 is measured with the GPU waited for here, to say how long the layers' drawing
        // and effects take on the GPU itself, apart from the conversion and read-back that follow
        if crate::export_renderer::timing::sample_due() {
            let submitted = t.elapsed();
            let waited = std::time::Instant::now();
            let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
            let layers = match plan {
                filmcraft_render::plan::FramePlan::Layers { layers, .. } => layers
                    .iter()
                    .map(|l| {
                        let ops = l.fx.as_ref().map_or_else(|| "no effects".to_string(), |f| format!("{:?}", f.ops));
                        format!("{}x{} {}", l.frame.width, l.frame.height, ops.chars().take(200).collect::<String>())
                    })
                    .collect::<Vec<_>>()
                    .join(" | "),
                _ => "not a layer plan".into(),
            };
            log::info!(
                "GPU export frame sample: recording and upload took {:.1} ms on the CPU, then the GPU needed {:.1} ms more to finish drawing and effects (other frames queued on the device included); layers: {layers}",
                submitted.as_secs_f64() * 1e3,
                waited.elapsed().as_secs_f64() * 1e3
            );
        }
        let read = std::time::Instant::now();
        let pic = self.read_accumulator_p010(params);
        crate::export_renderer::timing::add_read(read.elapsed());
        crate::export_renderer::timing::add_submit(t.elapsed());
        pic
    }

    /// Convert the composited accumulator to P010 and read it back.
    pub fn read_accumulator_p010(&mut self, params: P010Params) -> Option<P010Picture> {
        let (_, accum_view, (w, h)) = self.accum.as_ref()?;
        let (w, h) = (*w, *h);
        let max = self.device.limits().max_texture_dimension_2d;
        if w == 0 || h == 0 || w > max || h > max {
            return None;
        }
        let accum_view = accum_view.clone();
        let stage = self.p010.get_or_insert_with(|| P010Stage::new(&self.device));
        let uniform = {
            let mut bytes = [0u8; 32];
            let kg = 1.0 - params.kr - params.kb;
            for (i, v) in [params.kr, params.kb, kg, 0.0].into_iter().enumerate() {
                bytes[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
            }
            for (i, v) in [w, h, u32::from(params.hlg), 0].into_iter().enumerate() {
                bytes[16 + i * 4..16 + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
            }
            bytes
        };
        self.queue.write_buffer(&stage.uniforms, 0, &uniform);
        let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("hdr-p010"),
            layout: &stage.bgl,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&accum_view) },
                wgpu::BindGroupEntry { binding: 1, resource: stage.uniforms.as_entire_binding() },
            ],
        });
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        stage.ensure_targets(&self.device, w, h);
        let stage = self.p010.as_ref()?;
        let tg = stage.targets.as_ref()?;
        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("filmcraft-hdr-p010") });
        for (view, pipeline) in [(&tg.y_view, &stage.luma), (&tg.c_view, &stage.chroma)] {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("hdr-p010"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &bg, &[]);
            pass.draw(0..3, 0..1);
        }
        for (tex, buf, row, rows, width) in [(&tg.y, &tg.y_buf, pitch(w * 2), h, w), (&tg.c, &tg.c_buf, pitch(cw * 4), ch, cw)] {
            enc.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo { texture: tex, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
                wgpu::TexelCopyBufferInfo {
                    buffer: buf,
                    layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: Some(rows) },
                },
                wgpu::Extent3d { width, height: rows, depth_or_array_layers: 1 },
            );
        }
        let submission = self.queue.submit([enc.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        for buf in [&tg.y_buf, &tg.c_buf] {
            let tx = tx.clone();
            buf.slice(..).map_async(wgpu::MapMode::Read, move |r| {
                let _ = tx.send(r);
            });
        }
        // both callbacks: a short wait for either is a failed frame (the buffers are dropped below)
        let waited = wait_submission_mapped(&self.device, Some(submission), &rx).and_then(|()| rx.recv_timeout(std::time::Duration::from_secs(8)).ok()?.ok());
        let read = |buf: &wgpu::Buffer, row: u32, rows: u32, samples: u32| -> Option<Vec<u16>> {
            let data = buf.slice(..).get_mapped_range().ok()?;
            let mut out = Vec::with_capacity(samples as usize * rows as usize);
            for y in 0..rows as usize {
                let r = data.get(y * row as usize..y * row as usize + samples as usize * 2)?;
                out.extend(r.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)));
            }
            Some(out)
        };
        let result = waited.and_then(|()| {
            let y = read(&tg.y_buf, pitch(w * 2), h, w)?;
            let uv = read(&tg.c_buf, pitch(cw * 4), ch, cw * 2)?;
            Some(P010Picture { w, h, y, uv })
        });
        // a mapped buffer cannot be reused: after a failed wait the staging buffers are dropped
        // with the targets so the next frame starts clean
        if waited.is_some() {
            tg.y_buf.unmap();
            tg.c_buf.unmap();
        } else if let Some(stage) = self.p010.as_mut() {
            stage.targets = None;
        }
        result
    }
}
