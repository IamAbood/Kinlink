//! wgpu renderer: I420 video (YUV->RGB in a shader, letterboxed) plus the egui UI on top.
use crate::codec::Frame;
use egui_wgpu::wgpu;
use std::sync::Arc;
use winit::window::Window;

const SHADER: &str = r#"
@group(0) @binding(0) var ty: texture_2d<f32>;
@group(0) @binding(1) var tu: texture_2d<f32>;
@group(0) @binding(2) var tv: texture_2d<f32>;
@group(0) @binding(3) var smp: sampler;
// Part of the picture to show: xy = top-left, zw = size (0..1). Whole picture = (0, 0, 1, 1).
@group(0) @binding(4) var<uniform> view: vec4<f32>;
struct VO { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> };
@vertex fn vs(@builtin(vertex_index) i: u32) -> VO {
    var p = array<vec2<f32>, 3>(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0));
    var o: VO;
    o.pos = vec4(p[i], 0.0, 1.0);
    o.uv = vec2((p[i].x + 1.0) * 0.5, 1.0 - (p[i].y + 1.0) * 0.5);
    return o;
}
@fragment fn fs(v: VO) -> @location(0) vec4<f32> {
    let uv = view.xy + v.uv * view.zw;
    // BT.601 limited range (matches both encoders)
    let y = 1.164 * (textureSample(ty, smp, uv).r - 0.0627);
    let u = textureSample(tu, smp, uv).r - 0.5;
    let w = textureSample(tv, smp, uv).r - 0.5;
    return vec4(y + 1.596 * w, y - 0.392 * u - 0.813 * w, y + 2.017 * u, 1.0);
}
// Pictures that come straight from the GPU decoder are RGB already.
@fragment fn fs_rgb(v: VO) -> @location(0) vec4<f32> {
    return vec4(textureSample(ty, smp, view.xy + v.uv * view.zw).rgb, 1.0);
}
"#;

struct VideoTex {
    w: u32,
    h: u32,
    planes: Vec<wgpu::Texture>,
    bind: wgpu::BindGroup,
    rgb: bool,
}

/// What drawing video needs, apart from the picture.
struct VideoPipe {
    yuv: wgpu::RenderPipeline,
    rgb: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    view_buf: wgpu::Buffer,
}

pub struct Gfx {
    pub window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipe: VideoPipe,
    video: Option<VideoTex>,
    /// GPU pictures opened so far (the decoder reuses a handful), and the one on screen.
    #[cfg(windows)]
    opened: Vec<(u64, VideoTex)>,
    #[cfg(windows)]
    showing: Option<u64>,
    /// The last two shown: the graphics card may still be drawing them, so the decoder must not reuse them.
    #[cfg(windows)]
    in_use: std::collections::VecDeque<Arc<crate::mf::GpuTex>>,
    pub egui: egui_wgpu::Renderer,
    /// Zoom (1 = whole picture) and the point (0..1) to keep centered when zoomed in.
    pub zoom: f32,
    pub focus: (f32, f32),
}

/// Backends to try, in order. Windows: DirectX 12 first (most dependable), then Vulkan.
/// If the last start hung or crashed while setting up graphics (a bad driver), a marker file is
/// left behind and this start begins with the next backend. PCLONE_GPU=dx12|vulkan forces one.
#[cfg(windows)]
const BACKENDS: [(&str, wgpu::Backends); 2] = [("DirectX 12", wgpu::Backends::DX12), ("Vulkan", wgpu::Backends::VULKAN)];
#[cfg(not(windows))]
const BACKENDS: [(&str, wgpu::Backends); 1] = [("default", wgpu::Backends::all())];

fn open_gpu(window: &Arc<Window>) -> anyhow::Result<(wgpu::Surface<'static>, wgpu::Adapter, wgpu::Device, wgpu::Queue)> {
    let marker = crate::settings::data_dir().map(|d| d.join("gpu_attempt.txt"));
    let crashed: Option<usize> = marker.as_ref().and_then(|m| std::fs::read_to_string(m).ok()).and_then(|t| t.trim().parse().ok());
    let forced = std::env::var("PCLONE_GPU").ok().and_then(|v| BACKENDS.iter().position(|(n, _)| n.to_lowercase().replace(' ', "").contains(&v.to_lowercase())));
    let first = forced.unwrap_or(match crashed {
        Some(i) => {
            crate::plog!("graphics: last start got stuck on {}; trying the next one", BACKENDS[i % BACKENDS.len()].0);
            (i + 1) % BACKENDS.len()
        }
        None => 0,
    });
    let mut last_err = anyhow::anyhow!("no graphics backend");
    for k in 0..BACKENDS.len() {
        let i = (first + k) % BACKENDS.len();
        let (name, backends) = BACKENDS[i];
        if let Some(m) = &marker {
            let _ = std::fs::create_dir_all(m.parent().unwrap());
            let _ = std::fs::write(m, i.to_string());
        }
        crate::plog!("graphics: trying {name}");
        let attempt = || -> anyhow::Result<_> {
            let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
            desc.backends = backends;
            let instance = wgpu::Instance::new(desc);
            let surface = instance.create_surface(window.clone())?;
            let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                ..Default::default()
            }))?;
            let info = adapter.get_info();
            crate::plog!("graphics: {} ({:?}, driver {} {})", info.name, info.backend, info.driver, info.driver_info);
            let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                // Ask only for what this GPU has (weak/software GPUs fail the default limits).
                required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
                ..Default::default()
            }))?;
            Ok((surface, adapter, device, queue))
        };
        match attempt() {
            Ok(r) => {
                if let Some(m) = &marker {
                    let _ = std::fs::remove_file(m); // got through: no hang
                }
                crate::plog!("graphics: ready");
                return Ok(r);
            }
            Err(e) => {
                crate::plog!("graphics: {name} failed: {e:#}");
                last_err = e;
            }
        }
    }
    if let Some(m) = &marker {
        let _ = std::fs::remove_file(m);
    }
    Err(last_err)
}

impl VideoPipe {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let tex_entry = |b| wgpu::BindGroupLayoutEntry {
            binding: b,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                tex_entry(0),
                tex_entry(1),
                tex_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                    count: None,
                },
            ],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: None, source: wgpu::ShaderSource::Wgsl(SHADER.into()) });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: None, bind_group_layouts: &[Some(&layout)], ..Default::default() });
        let make = |fs| device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: None,
            layout: Some(&pl),
            vertex: wgpu::VertexState { module: &shader, entry_point: Some("vs"), buffers: &[], compilation_options: Default::default() },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some(fs),
                targets: &[Some(format.into())],
                compilation_options: Default::default(),
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let (yuv, rgb) = (make("fs"), make("fs_rgb"));
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let view_buf = device.create_buffer(&wgpu::BufferDescriptor { label: None, size: 16, usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
        Self { yuv, rgb, layout, sampler, view_buf }
    }

    fn bind(&self, device: &wgpu::Device, planes: [&wgpu::Texture; 3]) -> wgpu::BindGroup {
        let views = planes.map(|t| t.create_view(&Default::default()));
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&views[0]) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&views[1]) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&views[2]) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                wgpu::BindGroupEntry { binding: 4, resource: self.view_buf.as_entire_binding() },
            ],
        })
    }

    fn draw(&self, pass: &mut wgpu::RenderPass, v: &VideoTex) {
        pass.set_pipeline(if v.rgb { &self.rgb } else { &self.yuv });
        pass.set_bind_group(0, &v.bind, &[]);
        pass.draw(0..3, 0..1);
    }
}

/// LUID of the GPU behind this device; 0 unless it runs on DirectX 12 (needed to share pictures).
#[cfg(windows)]
fn gpu_id(device: &wgpu::Device) -> i64 {
    let Some(d) = (unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }) else { return 0 };
    let l = unsafe { d.raw_device().GetAdapterLuid() };
    ((l.HighPart as i64) << 32) | l.LowPart as i64
}

/// Opens a picture the GPU decoder made, without copying it.
#[cfg(windows)]
fn open_shared(device: &wgpu::Device, pipe: &VideoPipe, g: &crate::mf::GpuTex) -> anyhow::Result<VideoTex> {
    use wgpu::hal::api::Dx12;
    let size = wgpu::Extent3d { width: g.w as u32, height: g.h as u32, depth_or_array_layers: 1 };
    let format = wgpu::TextureFormat::Bgra8Unorm;
    let tex = unsafe {
        let mut res: Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource> = None;
        device.as_hal::<Dx12>().ok_or_else(|| anyhow::anyhow!("not DirectX 12"))?.raw_device().OpenSharedHandle(g.handle, &mut res)?;
        let res = res.ok_or_else(|| anyhow::anyhow!("no texture"))?;
        let hal = wgpu::hal::dx12::Device::texture_from_raw(res, format, wgpu::TextureDimension::D2, size, 1, 1);
        let desc = wgpu::TextureDescriptor {
            label: None,
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        };
        // Only ever read here, so it never needs a state change that the decoder wouldn't know about.
        device.create_texture_from_hal::<Dx12>(hal, &desc, wgpu::TextureUses::RESOURCE)
    };
    let bind = pipe.bind(device, [&tex, &tex, &tex]);
    Ok(VideoTex { w: size.width, h: size.height, planes: vec![tex], bind, rgb: true })
}

impl Gfx {
    pub fn new(window: Arc<Window>) -> anyhow::Result<Self> {
        let (surface, adapter, device, queue) = open_gpu(&window)?;
        let caps = surface.get_capabilities(&adapter);
        // Non-sRGB target: the shader already outputs display-ready values.
        let format = caps.formats.iter().copied().find(|f| !f.is_srgb()).unwrap_or(caps.formats[0]);
        let size = window.inner_size();
        let mut config = surface.get_default_config(&adapter, size.width.max(1), size.height.max(1)).ok_or_else(|| anyhow::anyhow!("surface unsupported"))?;
        config.format = format;
        config.present_mode = wgpu::PresentMode::AutoNoVsync; // lowest latency
        config.desired_maximum_frame_latency = 1;
        surface.configure(&device, &config);

        let pipe = VideoPipe::new(&device, format);
        let egui = egui_wgpu::Renderer::new(&device, format, egui_wgpu::RendererOptions::default());
        #[cfg(windows)]
        crate::mf::SCREEN_GPU.store(gpu_id(&device), std::sync::atomic::Ordering::SeqCst);
        Ok(Self {
            window,
            surface,
            device,
            queue,
            config,
            pipe,
            video: None,
            #[cfg(windows)]
            opened: Vec::new(),
            #[cfg(windows)]
            showing: None,
            #[cfg(windows)]
            in_use: Default::default(),
            egui,
            zoom: 1.0,
            focus: (0.5, 0.5),
        })
    }

    pub fn resize(&mut self, w: u32, h: u32) {
        if w > 0 && h > 0 {
            self.config.width = w;
            self.config.height = h;
            self.surface.configure(&self.device, &self.config);
        }
    }

    pub fn upload(&mut self, f: &Frame) {
        #[cfg(windows)]
        {
            self.showing = None;
            if let Some(g) = &f.gpu {
                if !self.opened.iter().any(|(id, _)| *id == g.id) {
                    match open_shared(&self.device, &self.pipe, g) {
                        Ok(v) => {
                            crate::plog!("graphics: showing decoded video directly ({}x{})", v.w, v.h);
                            // Older sizes and sessions; one session uses at most 8.
                            self.opened.retain(|(_, o)| (o.w, o.h) == (v.w, v.h));
                            if self.opened.len() >= 8 {
                                self.opened.remove(0);
                            }
                            self.opened.push((g.id, v));
                        }
                        Err(e) => {
                            crate::plog!("graphics: can't show decoded video directly, copying instead: {e:#}");
                            crate::mf::SCREEN_GPU.store(0, std::sync::atomic::Ordering::SeqCst);
                            return;
                        }
                    }
                }
                self.showing = Some(g.id);
                self.video = None;
                self.in_use.push_back(g.clone());
                if self.in_use.len() > 2 {
                    self.in_use.pop_front();
                }
                return;
            }
        }
        let (w, h) = (f.w as u32, f.h as u32);
        if self.video.as_ref().is_none_or(|v| (v.w, v.h) != (w, h)) {
            let mk = |pw, ph| {
                self.device.create_texture(&wgpu::TextureDescriptor {
                    label: None,
                    size: wgpu::Extent3d { width: pw, height: ph, depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::R8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                })
            };
            let planes = vec![mk(w, h), mk(w / 2, h / 2), mk(w / 2, h / 2)];
            let bind = self.pipe.bind(&self.device, [&planes[0], &planes[1], &planes[2]]);
            self.video = Some(VideoTex { w, h, planes, bind, rgb: false });
        }
        let v = self.video.as_ref().unwrap();
        for (tex, data, pw, ph) in [(&v.planes[0], &f.y, w, h), (&v.planes[1], &f.u, w / 2, h / 2), (&v.planes[2], &f.v, w / 2, h / 2)] {
            self.queue.write_texture(
                tex.as_image_copy(),
                data,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(pw), rows_per_image: Some(ph) },
                wgpu::Extent3d { width: pw, height: ph, depth_or_array_layers: 1 },
            );
        }
    }

    pub fn clear_video(&mut self) {
        self.video = None;
        #[cfg(windows)]
        {
            self.showing = None;
        }
    }

    /// The picture to draw.
    fn picture(&self) -> Option<&VideoTex> {
        #[cfg(windows)]
        if let Some(id) = self.showing {
            return self.opened.iter().find(|(i, _)| *i == id).map(|(_, v)| v);
        }
        self.video.as_ref()
    }

    /// Letterboxed video rect in physical pixels: (x, y, w, h).
    pub fn video_rect(&self) -> Option<(f32, f32, f32, f32)> {
        let v = self.picture()?;
        let (sw, sh) = (self.config.width as f32, self.config.height as f32);
        let scale = (sw / v.w as f32).min(sh / v.h as f32);
        let (w, h) = (v.w as f32 * scale, v.h as f32 * scale);
        Some(((sw - w) / 2.0, (sh - h) / 2.0, w, h))
    }

    /// The part of the picture on screen: (left, top, size), all 0..1 of the picture.
    pub fn view_window(&self) -> (f32, f32, f32) {
        let s = 1.0 / self.zoom.max(1.0);
        let x = (self.focus.0 - s / 2.0).clamp(0.0, 1.0 - s);
        let y = (self.focus.1 - s / 2.0).clamp(0.0, 1.0 - s);
        (x, y, s)
    }

    pub fn render(&mut self, show_video: bool, out: egui::FullOutput, ctx: &egui::Context) {
        let (vx, vy, vs) = self.view_window();
        let bytes: Vec<u8> = [vx, vy, vs, vs].iter().flat_map(|f| f.to_le_bytes()).collect();
        self.queue.write_buffer(&self.pipe.view_buf, 0, &bytes);
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f) | wgpu::CurrentSurfaceTexture::Suboptimal(f) => f,
            _ => {
                self.surface.configure(&self.device, &self.config);
                return;
            }
        };
        let view = frame.texture.create_view(&Default::default());
        let ppp = out.pixels_per_point;
        let jobs = ctx.tessellate(out.shapes, ppp);
        let screen = egui_wgpu::ScreenDescriptor { size_in_pixels: [self.config.width, self.config.height], pixels_per_point: ppp };
        for (id, deltas) in &out.textures_delta.set {
            for d in deltas {
                self.egui.update_texture(&self.device, &self.queue, *id, d);
            }
        }
        let mut enc = self.device.create_command_encoder(&Default::default());
        let extra = self.egui.update_buffers(&self.device, &self.queue, &mut enc, &jobs, &screen);
        {
            let mut pass = enc
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: None,
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations { load: wgpu::LoadOp::Clear(if show_video { wgpu::Color::BLACK } else { wgpu::Color { r: 0.07, g: 0.07, b: 0.08, a: 1.0 } }), store: wgpu::StoreOp::Store },
                    })],
                    ..Default::default()
                })
                .forget_lifetime();
            if show_video {
                if let (Some(v), Some((x, y, w, h))) = (self.picture(), self.video_rect()) {
                    pass.set_viewport(x, y, w, h, 0.0, 1.0);
                    self.pipe.draw(&mut pass, v);
                    pass.set_viewport(0.0, 0.0, self.config.width as f32, self.config.height as f32, 0.0, 1.0);
                }
            }
            self.egui.render(&mut pass, &jobs, &screen);
        }
        self.queue.submit(extra.into_iter().chain([enc.finish()]));
        self.window.pre_present_notify();
        self.queue.present(frame);
        for id in &out.textures_delta.free {
            self.egui.free_texture(id);
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering::SeqCst;

    /// Encode, decode on the GPU, open the picture in the renderer without a copy, draw it with the
    /// real shader and read the pixels back. Runs only where there's DirectX 12 and an encoder.
    #[test]
    fn direct_display_shows_the_right_colors() {
        let _turn = crate::mf::TEST_TURN.lock().unwrap_or_else(|e| e.into_inner());
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::DX12;
        let Ok(adapter) = pollster::block_on(wgpu::Instance::new(desc).request_adapter(&wgpu::RequestAdapterOptions { power_preference: wgpu::PowerPreference::HighPerformance, ..Default::default() })) else { return };
        let (device, queue) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
        // 1920x1080 is decoded with 8 rows of padding, which must not show.
        let (w, h) = (1920usize, 1080usize);
        let colors = [[200u8, 100, 50, 255], [20, 20, 230, 255], [30, 210, 40, 255], [255, 255, 255, 255]]; // BGRA
        let bgra: Vec<u8> = (0..w * h).flat_map(|p| colors[(p % w) * 2 / w + (p / w) * 2 / h * 2]).collect();
        let Ok(mut enc) = crate::mf::HwEncoder::new(w, h, 60, 20_000_000) else { return println!("skipping: no encoder") };
        crate::mf::SCREEN_GPU.store(gpu_id(&device), SeqCst);
        let dec = crate::mf::HwDecoder::new();
        let Ok(mut dec) = dec else { return println!("skipping: no GPU decoder") };
        let mut f = None;
        for i in 0..20 {
            let (data, _) = crate::codec::VideoEncoder::encode(&mut enc, &bgra, i == 0).unwrap();
            f = dec.decode(&data).unwrap().or(f);
        }
        crate::mf::SCREEN_GPU.store(0, SeqCst);
        let f = f.expect("a picture");
        let g = f.gpu.as_ref().expect("picture should stay on the GPU");
        assert_eq!((f.w, f.h), (w, h));
        let format = wgpu::TextureFormat::Bgra8Unorm;
        let pipe = VideoPipe::new(&device, format);
        queue.write_buffer(&pipe.view_buf, 0, &[0f32, 0.0, 1.0, 1.0].iter().flat_map(|f| f.to_le_bytes()).collect::<Vec<_>>());
        let size = wgpu::Extent3d { width: w as u32, height: h as u32, depth_or_array_layers: 1 };
        let out = device.create_texture(&wgpu::TextureDescriptor { label: None, size, mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2, format, usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC, view_formats: &[] });
        let buf = device.create_buffer(&wgpu::BufferDescriptor { label: None, size: (w * h * 4) as u64, usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false });
        let draw = |v: &VideoTex| {
            let mut enc = device.create_command_encoder(&Default::default());
            {
                let view = out.create_view(&Default::default());
                let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &view, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store } })],
                    ..Default::default()
                });
                pipe.draw(&mut pass, &v);
            }
            enc.copy_texture_to_buffer(out.as_image_copy(), wgpu::TexelCopyBufferInfo { buffer: &buf, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(w as u32 * 4), rows_per_image: None } }, size);
            queue.submit([enc.finish()]);
            buf.slice(..).map_async(wgpu::MapMode::Read, |r| r.unwrap());
            device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
            let drawn = buf.slice(..).get_mapped_range().unwrap().to_vec();
            buf.unmap();
            drawn
        };
        let drawn = draw(&open_shared(&device, &pipe, g).unwrap());
        let shot = g.read_bgra().unwrap();
        for (x, y, c) in [(w / 4, h / 4, 0), (w * 3 / 4, h / 4, 1), (w / 4, h * 3 / 4, 2), (w * 3 / 4, h * 3 / 4, 3), (w / 4, h - 1, 2), (w - 1, h - 1, 3)] {
            let at = (y * w + x) * 4;
            println!("({x},{y}): drawn {:?}, screenshot {:?}, want {:?}", &drawn[at..at + 3], &shot[at..at + 3], &colors[c][..3]);
            for i in 0..3 {
                assert!(drawn[at + i].abs_diff(colors[c][i]) <= 4 && shot[at + i].abs_diff(colors[c][i]) <= 4);
            }
        }
        // Every frame a different shade, drawn the moment the decoder hands it over: an unfinished
        // or older picture would have the wrong one.
        drop(f);
        let mut enc = crate::mf::HwEncoder::new(w, h, 60, 20_000_000).unwrap();
        let mut opened: Vec<(u64, VideoTex)> = Vec::new();
        let mut wrong = Vec::new();
        crate::mf::SCREEN_GPU.store(gpu_id(&device), SeqCst);
        for i in 0..60usize {
            let shade = (40 + (i * 67) % 180) as u8;
            let (data, _) = crate::codec::VideoEncoder::encode(&mut enc, &vec![shade; w * h * 4], i == 0).unwrap();
            let Some(f) = dec.decode(&data).unwrap() else { continue };
            let g = f.gpu.as_ref().unwrap();
            if !opened.iter().any(|(id, _)| *id == g.id) {
                opened.push((g.id, open_shared(&device, &pipe, g).unwrap()));
            }
            let drawn = draw(&opened.iter().find(|(id, _)| *id == g.id).unwrap().1);
            // Last row too: it's finished last.
            let got = [0, w * (h / 2) + w / 2, w * h - 1].map(|p| drawn[p * 4]);
            if got.iter().any(|v| v.abs_diff(shade) > 6) {
                wrong.push((i, shade, got));
            }
        }
        crate::mf::SCREEN_GPU.store(0, SeqCst);
        assert!(wrong.is_empty(), "{} wrong pictures: {wrong:?}", wrong.len());
    }
}
