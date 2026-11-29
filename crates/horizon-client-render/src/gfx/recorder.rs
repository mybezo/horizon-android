//! Video recording (Horizon, Android): the frame as drawn before the touch
//! controls (`HudBatch::record_at`), scaled to the recording's size and turned
//! into NV12 on the GPU (BT.709, limited range), read back a few frames later
//! without waiting for the GPU, and handed to the encoder as planes.
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
    mpsc::SyncSender,
};
use std::time::{Duration, Instant};

/// One recorded frame: the NV12 planes, tightly packed, and when it was drawn.
pub struct RecordedFrame {
    pub width: u32,
    pub height: u32,
    /// `width * height` luma bytes.
    pub y: Vec<u8>,
    /// `width * height / 2` bytes: Cb, Cr interleaved, at half size.
    pub uv: Vec<u8>,
    /// Microseconds since the recording started.
    pub time_us: i64,
}

/// The recording's size for a frame of `frame`: `height` rows (never more
/// than the frame has), the frame's aspect, both even and the width a
/// multiple of 16 for the encoders' macroblocks.
pub fn recording_size(frame: [u32; 2], height: u32) -> [u32; 2] {
    let [fw, fh] = [frame[0].max(1), frame[1].max(1)];
    let h = (height.min(fh) & !15).max(16);
    let w = ((u64::from(h) * u64::from(fw) / u64::from(fh)) as u32 + 8) & !15;
    [w.max(16), h]
}

const SLOTS: usize = 4;
const FREE: u8 = 0;
const COPIED: u8 = 1;
const MAPPING: u8 = 2;
const MAPPED: u8 = 3;
const FAILED: u8 = 4;

fn padded(bytes: u32) -> u32 {
    bytes.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT
}

struct Slot {
    buffer: wgpu::Buffer,
    state: Arc<AtomicU8>,
    time_us: i64,
}

struct Planes {
    size: [u32; 2],
    y: wgpu::Texture,
    uv: wgpu::Texture,
    slots: Vec<Slot>,
}

pub(super) struct Recorder {
    sink: SyncSender<RecordedFrame>,
    height: u32,
    interval: Duration,
    started: Instant,
    last: Option<Instant>,
    sampler: wgpu::Sampler,
    layout: wgpu::BindGroupLayout,
    luma: wgpu::RenderPipeline,
    chroma: wgpu::RenderPipeline,
    planes: Option<Planes>,
    /// A copy of a frame that cannot be sampled (a swapchain image).
    grab: Option<wgpu::Texture>,
    /// The frame the recording's own HUD is drawn on (`fork`).
    fork: Option<wgpu::Texture>,
    pub(super) dropped: u64,
}

const SHADER: &str = r#"
@group(0) @binding(0) var frame: texture_2d<f32>;
@group(0) @binding(1) var smp: sampler;
struct Out { @builtin(position) p: vec4<f32>, @location(0) uv: vec2<f32> };
@vertex fn vs(@builtin(vertex_index) i: u32) -> Out {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var o: Out;
    o.p = vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
    o.uv = vec2<f32>(p.x, 1.0 - p.y);
    return o;
}
// BT.709, limited range, from the frame's gamma-encoded RGB.
@fragment fn luma(i: Out) -> @location(0) vec4<f32> {
    let c = clamp(textureSample(frame, smp, i.uv).rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    let y = dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
    return vec4<f32>((16.0 + 219.0 * y) / 255.0, 0.0, 0.0, 1.0);
}
@fragment fn chroma(i: Out) -> @location(0) vec4<f32> {
    let c = clamp(textureSample(frame, smp, i.uv).rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    let cb = dot(c, vec3<f32>(-0.114572, -0.385428, 0.5));
    let cr = dot(c, vec3<f32>(0.5, -0.454153, -0.045847));
    return vec4<f32>((128.0 + 224.0 * cb) / 255.0, (128.0 + 224.0 * cr) / 255.0, 0.0, 1.0);
}
"#;

impl Recorder {
    pub(super) fn new(
        device: &wgpu::Device,
        sink: SyncSender<RecordedFrame>,
        height: u32,
        fps: u32,
    ) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Horizon recorder"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Horizon recorder"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Horizon recorder"),
            bind_group_layouts: &[Some(&layout)],
            ..Default::default()
        });
        let pipeline = |entry: &str, format| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Horizon recorder"),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Horizon recorder"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            sink,
            height,
            interval: Duration::from_secs_f64(1.0 / f64::from(fps.clamp(1, 120))),
            started: Instant::now(),
            last: None,
            sampler,
            luma: pipeline("luma", wgpu::TextureFormat::R8Unorm),
            chroma: pipeline("chroma", wgpu::TextureFormat::Rg8Unorm),
            layout,
            planes: None,
            grab: None,
            fork: None,
            dropped: 0,
        }
    }

    /// Whether this frame is one to record (the recording's frame rate).
    pub(super) fn due(&self, now: Instant) -> bool {
        // A little early is still this frame's turn: a 60 Hz game recorded at
        // 30 keeps every second frame instead of drifting to every third.
        self.last
            .is_none_or(|last| now.duration_since(last) + Duration::from_millis(4) >= self.interval)
    }

    fn planes(&mut self, device: &wgpu::Device, size: [u32; 2]) -> &mut Planes {
        if self.planes.as_ref().is_none_or(|p| p.size != size) {
            let texture = |label, format, [w, h]: [u32; 2]| {
                device.create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d {
                        width: w,
                        height: h,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                })
            };
            let [w, h] = size;
            let bytes =
                u64::from(padded(w)) * u64::from(h) + u64::from(padded(w)) * u64::from(h / 2);
            let slots = (0..SLOTS)
                .map(|_| Slot {
                    buffer: device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("Horizon recorder readback"),
                        size: bytes,
                        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                        mapped_at_creation: false,
                    }),
                    state: Arc::new(AtomicU8::new(FREE)),
                    time_us: 0,
                })
                .collect();
            self.planes = Some(Planes {
                size,
                y: texture("Horizon recorder Y", wgpu::TextureFormat::R8Unorm, size),
                uv: texture(
                    "Horizon recorder UV",
                    wgpu::TextureFormat::Rg8Unorm,
                    [w / 2, h / 2],
                ),
                slots,
            });
        }
        self.planes.as_mut().expect("recorder planes")
    }

    /// A copy of `frame` as drawn so far, for a recording whose HUD differs
    /// from the window's (`HudBatch::record_only`); None when the frame can't
    /// be copied (the recording then takes the window's frame).
    pub(super) fn fork(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        frame: &wgpu::Texture,
    ) -> Option<wgpu::Texture> {
        if !frame.usage().contains(wgpu::TextureUsages::COPY_SRC) {
            return None;
        }
        if self
            .fork
            .as_ref()
            .is_none_or(|f| f.size() != frame.size() || f.format() != frame.format())
        {
            self.fork = Some(device.create_texture(&wgpu::TextureDescriptor {
                label: Some("Horizon recorder HUD frame"),
                size: frame.size(),
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: frame.format(),
                usage: wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[frame.format().remove_srgb_suffix()],
            }));
        }
        let fork = self.fork.clone()?;
        encoder.copy_texture_to_texture(frame.as_image_copy(), fork.as_image_copy(), frame.size());
        Some(fork)
    }

    /// Records `frame` as drawn so far into this frame's commands, when a
    /// readback slot is free (otherwise the frame is dropped: the encoder or
    /// the GPU is behind).
    pub(super) fn capture(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        frame: &wgpu::Texture,
        now: Instant,
    ) {
        self.last = Some(now);
        let time_us = now.duration_since(self.started).as_micros() as i64;
        let size = recording_size([frame.width(), frame.height()], self.height);
        let format = frame.format().remove_srgb_suffix();
        let sampled = frame.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING);
        if !sampled && !frame.usage().contains(wgpu::TextureUsages::COPY_SRC) {
            self.dropped += 1;
            return;
        }
        let free = self
            .planes(device, size)
            .slots
            .iter()
            .position(|s| s.state.load(Ordering::Acquire) == FREE);
        let Some(slot) = free else {
            self.dropped += 1;
            return;
        };
        let source = if sampled {
            frame.clone()
        } else {
            if self
                .grab
                .as_ref()
                .is_none_or(|g| g.size() != frame.size() || g.format() != frame.format())
            {
                self.grab = Some(device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("Horizon recorder frame"),
                    size: frame.size(),
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: frame.format(),
                    usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[format],
                }));
            }
            let grab = self.grab.clone().expect("recorder frame copy");
            encoder.copy_texture_to_texture(
                frame.as_image_copy(),
                grab.as_image_copy(),
                frame.size(),
            );
            grab
        };
        let view = source.create_view(&wgpu::TextureViewDescriptor {
            format: Some(format),
            ..Default::default()
        });
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Horizon recorder"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });
        let planes = self.planes.as_mut().expect("recorder planes");
        for (texture, pipeline) in [(&planes.y, &self.luma), (&planes.uv, &self.chroma)] {
            let target = texture.create_view(&Default::default());
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Horizon recorder"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.draw(0..3, 0..1);
        }
        let [w, h] = size;
        let slot = &mut planes.slots[slot];
        let luma_bytes = u64::from(padded(w)) * u64::from(h);
        for (texture, offset, rows) in [(&planes.y, 0, h), (&planes.uv, luma_bytes, h / 2)] {
            encoder.copy_texture_to_buffer(
                texture.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &slot.buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset,
                        bytes_per_row: Some(padded(w)),
                        rows_per_image: Some(rows),
                    },
                },
                texture.size(),
            );
        }
        slot.time_us = time_us;
        slot.state.store(COPIED, Ordering::Release);
    }

    /// After the frame's commands were submitted: map the slots they filled.
    pub(super) fn submitted(&mut self) {
        let Some(planes) = &self.planes else {
            return;
        };
        for slot in &planes.slots {
            if slot.state.load(Ordering::Acquire) != COPIED {
                continue;
            }
            slot.state.store(MAPPING, Ordering::Release);
            let state = slot.state.clone();
            slot.buffer
                .slice(..)
                .map_async(wgpu::MapMode::Read, move |result| {
                    state.store(
                        if result.is_ok() { MAPPED } else { FAILED },
                        Ordering::Release,
                    );
                });
        }
    }

    /// Hands the frames the GPU has finished to the encoder, oldest first.
    pub(super) fn collect(&mut self, device: &wgpu::Device) {
        let Some(planes) = &mut self.planes else {
            return;
        };
        if planes
            .slots
            .iter()
            .any(|s| s.state.load(Ordering::Acquire) == MAPPING)
        {
            let _ = device.poll(wgpu::PollType::Poll);
        }
        let [w, h] = planes.size;
        let mut ready: Vec<usize> = (0..planes.slots.len())
            .filter(|&i| {
                matches!(
                    planes.slots[i].state.load(Ordering::Acquire),
                    MAPPED | FAILED
                )
            })
            .collect();
        ready.sort_by_key(|&i| planes.slots[i].time_us);
        for i in ready {
            let slot = &planes.slots[i];
            if slot.state.load(Ordering::Acquire) == MAPPED {
                let frame = {
                    let data = slot
                        .buffer
                        .slice(..)
                        .get_mapped_range()
                        .expect("mapped recorder readback");
                    unpack(&data, [w, h], slot.time_us)
                };
                slot.buffer.unmap();
                if self.sink.try_send(frame).is_err() {
                    self.dropped += 1;
                }
            } else {
                self.dropped += 1;
            }
            slot.state.store(FREE, Ordering::Release);
        }
    }
}

/// The two planes of a readback, their rows' padding removed.
fn unpack(data: &[u8], [w, h]: [u32; 2], time_us: i64) -> RecordedFrame {
    let stride = padded(w) as usize;
    let (w, h) = (w as usize, h as usize);
    let mut y = Vec::with_capacity(w * h);
    for row in data[..stride * h].chunks(stride) {
        y.extend_from_slice(&row[..w]);
    }
    let mut uv = Vec::with_capacity(w * h / 2);
    for row in data[stride * h..stride * h + stride * (h / 2)].chunks(stride) {
        uv.extend_from_slice(&row[..w]);
    }
    RecordedFrame {
        width: w as u32,
        height: h as u32,
        y,
        uv,
        time_us,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_keep_the_aspect_on_macroblocks() {
        assert_eq!(recording_size([2400, 1080], 720), [1600, 720]);
        assert_eq!(recording_size([1920, 1080], 720), [1280, 720]);
        // Never larger than the frame drawn.
        assert_eq!(recording_size([1280, 576], 720), [1280, 576]);
    }

    /// A frame of one colour comes out as its BT.709 limited-range NV12 value.
    #[test]
    fn a_flat_frame_is_its_bt709_value() {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let Ok(adapter) = pollster::block_on(instance.request_adapter(&Default::default())) else {
            return;
        };
        let (device, queue) =
            pollster::block_on(adapter.request_device(&Default::default())).unwrap();
        let frame = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 64,
                height: 32,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            // A swapchain image: copied, not sampled.
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let (tx, rx) = std::sync::mpsc::sync_channel(4);
        let mut recorder = Recorder::new(&device, tx, 32, 30);
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let view = frame.create_view(&Default::default());
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        // Pure red.
                        load: wgpu::LoadOp::Clear(wgpu::Color::RED),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
        }
        recorder.capture(&device, &mut encoder, &frame, Instant::now());
        queue.submit([encoder.finish()]);
        recorder.submitted();
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        recorder.collect(&device);
        let out = rx.try_recv().expect("a recorded frame");
        assert_eq!([out.width, out.height], [64, 32]);
        assert_eq!(out.y.len(), 64 * 32);
        assert_eq!(out.uv.len(), 64 * 16);
        // BT.709 red: Y = 16 + 219 * 0.2126 = 62.6, Cb = 128 - 224 * 0.1146 = 102.3,
        // Cr = 128 + 224 * 0.5 = 240.
        let near = |a: u8, b: f32| (f32::from(a) - b).abs() <= 1.0;
        assert!(near(out.y[100], 62.6), "Y {}", out.y[100]);
        assert!(near(out.uv[10], 102.3), "Cb {}", out.uv[10]);
        assert!(near(out.uv[11], 240.0), "Cr {}", out.uv[11]);
    }
}
