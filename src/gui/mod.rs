//! Cross-platform native GPU window & render loop hosting Dear ImGui with full Docking support
//! (`winit` + `wgpu` [Metal / DX12 / Vulkan] + `imgui-wgpu`).

pub mod dashboard;
pub mod fonts;

#[cfg(not(target_os = "windows"))]
use std::io::Write;
use std::path::PathBuf;
#[cfg(not(target_os = "windows"))]
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Instant;

use imgui::{ClipboardBackend, ConfigFlags, Context};
use imgui_wgpu::{Renderer, RendererConfig};
use imgui_winit_support::{HiDpiMode, WinitPlatform};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{Event, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};

use crate::engine::ModemEngine;
use crate::gui::dashboard::{apply_el_amber_theme, render_dashboard, DashboardState};
use crate::gui::fonts::configure_fonts;

/// Cross-platform system clipboard backend for Dear ImGui:
/// - macOS: `/usr/bin/pbcopy` & `/usr/bin/pbpaste`
/// - Linux: `wl-copy`/`wl-paste` (Wayland) -> `xclip` -> `xsel` (X11)
/// - Windows: Native Win32 `CF_UNICODETEXT` clipboard API (zero console flash)
struct SystemClipboard;

#[cfg(target_os = "macos")]
impl ClipboardBackend for SystemClipboard {
    fn get(&mut self) -> Option<String> {
        let out = Command::new("/usr/bin/pbpaste").output().ok()?;
        if out.status.success() {
            String::from_utf8(out.stdout).ok()
        } else {
            None
        }
    }

    fn set(&mut self, value: &str) {
        if let Ok(mut child) = Command::new("/usr/bin/pbcopy")
            .stdin(Stdio::piped())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(value.as_bytes());
            }
            let _ = child.wait();
        }
    }
}

#[cfg(target_os = "linux")]
impl ClipboardBackend for SystemClipboard {
    fn get(&mut self) -> Option<String> {
        let candidates: &[(&str, &[&str])] = &[
            ("wl-paste", &["--no-newline"]),
            ("xclip", &["-o", "-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--output"]),
        ];
        for &(cmd, args) in candidates {
            if let Ok(out) = Command::new(cmd).args(args).output() {
                if out.status.success() {
                    if let Ok(s) = String::from_utf8(out.stdout) {
                        return Some(s);
                    }
                }
            }
        }
        None
    }

    fn set(&mut self, value: &str) {
        let candidates: &[(&str, &[&str])] = &[
            ("wl-copy", &[]),
            ("xclip", &["-i", "-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ];
        for &(cmd, args) in candidates {
            if let Ok(mut child) = Command::new(cmd).args(args).stdin(Stdio::piped()).spawn() {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(value.as_bytes());
                }
                if child.wait().map(|s| s.success()).unwrap_or(false) {
                    return;
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
impl ClipboardBackend for SystemClipboard {
    fn get(&mut self) -> Option<String> {
        use std::ffi::c_void;
        const CF_UNICODETEXT: u32 = 13;

        #[link(name = "user32")]
        extern "system" {
            fn OpenClipboard(hwnd: *mut c_void) -> i32;
            fn CloseClipboard() -> i32;
            fn GetClipboardData(format: u32) -> *mut c_void;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GlobalLock(hmem: *mut c_void) -> *mut c_void;
            fn GlobalUnlock(hmem: *mut c_void) -> i32;
        }

        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return None;
            }
            let h = GetClipboardData(CF_UNICODETEXT);
            let res = if !h.is_null() {
                let ptr = GlobalLock(h) as *const u16;
                if !ptr.is_null() {
                    let mut len = 0usize;
                    while *ptr.add(len) != 0 {
                        len += 1;
                    }
                    let slice = std::slice::from_raw_parts(ptr, len);
                    let s = String::from_utf16_lossy(slice);
                    GlobalUnlock(h);
                    Some(s)
                } else {
                    None
                }
            } else {
                None
            };
            CloseClipboard();
            res
        }
    }

    fn set(&mut self, value: &str) {
        use std::ffi::c_void;
        const CF_UNICODETEXT: u32 = 13;
        const GMEM_MOVEABLE: u32 = 0x0002;

        #[link(name = "user32")]
        extern "system" {
            fn OpenClipboard(hwnd: *mut c_void) -> i32;
            fn EmptyClipboard() -> i32;
            fn CloseClipboard() -> i32;
            fn SetClipboardData(format: u32, hmem: *mut c_void) -> *mut c_void;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
            fn GlobalLock(hmem: *mut c_void) -> *mut c_void;
            fn GlobalUnlock(hmem: *mut c_void) -> i32;
            fn GlobalFree(hmem: *mut c_void) -> *mut c_void;
        }

        let wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
        let byte_len = wide.len() * std::mem::size_of::<u16>();
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return;
            }
            EmptyClipboard();
            let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
            if !hmem.is_null() {
                let dst = GlobalLock(hmem) as *mut u16;
                if !dst.is_null() {
                    std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
                    GlobalUnlock(hmem);
                    if SetClipboardData(CF_UNICODETEXT, hmem).is_null() {
                        GlobalFree(hmem);
                    }
                } else {
                    GlobalFree(hmem);
                }
            }
            CloseClipboard();
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
impl ClipboardBackend for SystemClipboard {
    fn get(&mut self) -> Option<String> {
        None
    }
    fn set(&mut self, _value: &str) {}
}

struct GpuImGuiState {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface_config: wgpu::SurfaceConfiguration,
    imgui: Context,
    platform: WinitPlatform,
    renderer: Renderer,
    last_frame: Instant,
}

struct ModemGuiApp {
    engine: ModemEngine,
    dashboard: DashboardState,
    gpu: Option<GpuImGuiState>,
}

impl ModemGuiApp {
    fn new(engine: ModemEngine) -> Self {
        let mut dashboard = DashboardState::default();
        dashboard.at = crate::at::AtProcessor::new(
            &engine.config.dial_number,
            engine.config.monitor_enabled,
            engine.config.monitor_volume,
        );
        if engine.config.preset.is_wideband() {
            dashboard.fft_voiceband_zoom = false;
        }
        Self {
            engine,
            dashboard,
            gpu: None,
        }
    }

    fn init_gpu(&mut self, event_loop: &ActiveEventLoop) {
        let attrs = Window::default_attributes()
            .with_title("modem-tun — IP-over-Audio Modem")
            .with_inner_size(LogicalSize::new(1420.0, 900.0))
            .with_min_inner_size(LogicalSize::new(980.0, 660.0));

        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .expect("Failed to create native window"),
        );

        let instance = wgpu::Instance::default();

        let surface = instance
            .create_surface(window.clone())
            .expect("Failed to create Metal wgpu surface");

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .expect("Failed to find compatible GPU adapter");

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("modem-tun-device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            ..Default::default()
        }))
        .expect("Failed to create wgpu device");

        let size = window.inner_size();
        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| f.is_srgb())
            .unwrap_or(caps.formats[0]);

        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::AutoVsync,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&device, &surface_config);

        let mut imgui = Context::create();
        // Persist user-customized docking layouts in a local ini file.
        let ini_path = PathBuf::from("modem_tun_layout.ini");
        if ini_path.exists() {
            // Respect previously saved docking layout instead of overwriting on startup.
            self.dashboard.layout_initialized = true;
        }
        imgui.set_ini_filename(Some(ini_path));

        // Enable Dear ImGui docking and OS-native clipboard / keyboard shortcuts.
        {
            let io = imgui.io_mut();
            io.config_flags |= ConfigFlags::DOCKING_ENABLE;
            io.config_docking_with_shift = false;
            io.config_docking_always_tab_bar = false;
            io.config_mac_os_behaviors = cfg!(target_os = "macos");
        }
        imgui.set_clipboard_backend(SystemClipboard);

        apply_el_amber_theme(imgui.style_mut());

        let mut platform = WinitPlatform::new(&mut imgui);
        platform.attach_window(imgui.io_mut(), &window, HiDpiMode::Default);

        let hidpi = window.scale_factor() as f32;
        let font_summary = configure_fonts(
            &mut imgui,
            self.engine.config.fallback_font.as_deref(),
            self.engine.config.system_font_fallback,
            hidpi,
        );
        let gpu_tag = if cfg!(target_os = "macos") {
            "Metal"
        } else if cfg!(target_os = "windows") {
            "DX12/Vulkan"
        } else {
            "Vulkan/GL"
        };
        self.engine.telemetry.push_log(format!(
            "GUI ready ({}, Docking) | Fonts: {}",
            gpu_tag, font_summary
        ));

        let renderer_config = RendererConfig {
            texture_format: format,
            ..Default::default()
        };
        let renderer = Renderer::new(&mut imgui, &device, &queue, renderer_config);

        if self.engine.config.auto_connect {
            if let Err(e) = self.engine.connect() {
                self.engine
                    .telemetry
                    .push_log(format!("Auto-connect failed: {}", e));
                self.dashboard.last_error_banner = Some(e);
            }
        }

        self.gpu = Some(GpuImGuiState {
            window,
            surface,
            device,
            queue,
            surface_config,
            imgui,
            platform,
            renderer,
            last_frame: Instant::now(),
        });
    }

    fn render_frame(&mut self) {
        let Some(gpu) = self.gpu.as_mut() else {
            return;
        };

        let now = Instant::now();
        gpu.imgui.io_mut().update_delta_time(now - gpu.last_frame);
        gpu.last_frame = now;

        let frame = match gpu.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f)
            | wgpu::CurrentSurfaceTexture::Suboptimal(f) => f,
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                gpu.surface.configure(&gpu.device, &gpu.surface_config);
                return;
            }
            wgpu::CurrentSurfaceTexture::Timeout
            | wgpu::CurrentSurfaceTexture::Occluded
            | wgpu::CurrentSurfaceTexture::Validation => return,
        };

        gpu.platform
            .prepare_frame(gpu.imgui.io_mut(), &gpu.window)
            .expect("Failed to prepare ImGui frame");

        let ui = gpu.imgui.frame();
        render_dashboard(ui, &mut self.engine, &mut self.dashboard);

        gpu.platform.prepare_render(ui, &gpu.window);
        let draw_data = gpu.imgui.render();

        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("modem-tun-encoder"),
            });

        {
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("modem-tun-imgui-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.020,
                            g: 0.013,
                            b: 0.003,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            gpu.renderer
                .render(draw_data, &gpu.queue, &gpu.device, &mut rpass)
                .expect("ImGui wgpu render failed");
        }

        gpu.queue.submit(Some(encoder.finish()));
        frame.present();
    }
}

impl ApplicationHandler for ModemGuiApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gpu.is_none() {
            self.init_gpu(event_loop);
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if let Some(gpu) = self.gpu.as_mut() {
            let synthetic: Event<()> = Event::WindowEvent {
                window_id,
                event: event.clone(),
            };
            gpu.platform
                .handle_event(gpu.imgui.io_mut(), &gpu.window, &synthetic);

            match event {
                WindowEvent::CloseRequested => {
                    self.engine.hang_up();
                    event_loop.exit();
                }
                WindowEvent::Resized(new_size) => {
                    if new_size.width > 0 && new_size.height > 0 {
                        gpu.surface_config.width = new_size.width;
                        gpu.surface_config.height = new_size.height;
                        gpu.surface.configure(&gpu.device, &gpu.surface_config);
                    }
                }
                WindowEvent::RedrawRequested => {
                    self.render_frame();
                }
                _ => {}
            }
        }
    }

    fn about_to_wait(&mut self, _event_loop: &ActiveEventLoop) {
        if let Some(gpu) = self.gpu.as_ref() {
            gpu.window.request_redraw();
        }
    }
}

/// Launch the Dear ImGui Metal window loop on the main thread.
pub fn run_gui(engine: ModemEngine) -> Result<(), String> {
    let event_loop = EventLoop::new().map_err(|e| format!("Failed to create event loop: {}", e))?;
    event_loop.set_control_flow(ControlFlow::Poll);
    let mut app = ModemGuiApp::new(engine);
    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("Event loop exited with error: {}", e))
}

#[cfg(test)]
mod ui_snapshot_tests {
    use super::*;
    use crate::config::{AppConfig, CliArgs, DuplexMode, ModemPreset};
    use clap::Parser;
    use crate::dsp::SAMPLE_RATE;
    use crate::gui::dashboard::LayoutPreset;
    use crate::telemetry::{ConstellationPoint, LinkState};
    use std::path::Path;

    fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
        let mut raw = Vec::with_capacity((width as usize * 4 + 1) * height as usize);
        for y in 0..height as usize {
            raw.push(0u8); // Filter type 0 (None)
            let row_start = y * width as usize * 4;
            raw.extend_from_slice(&rgba[row_start..row_start + width as usize * 4]);
        }

        // Zlib wrapper with uncompressed DEFLATE stored blocks.
        let mut zlib = Vec::with_capacity(raw.len() + (raw.len() / 65535 + 1) * 5 + 6);
        zlib.push(0x78);
        zlib.push(0x01);
        let mut offset = 0usize;
        while offset < raw.len() {
            let chunk_len = (raw.len() - offset).min(65535);
            let is_last = offset + chunk_len >= raw.len();
            zlib.push(if is_last { 0x01 } else { 0x00 });
            let len16 = chunk_len as u16;
            zlib.extend_from_slice(&len16.to_le_bytes());
            zlib.extend_from_slice(&(!len16).to_le_bytes());
            zlib.extend_from_slice(&raw[offset..offset + chunk_len]);
            offset += chunk_len;
        }
        // Adler-32 checksum
        let mut s1: u32 = 1;
        let mut s2: u32 = 0;
        for &b in &raw {
            s1 = (s1 + b as u32) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        zlib.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());

        fn push_chunk(out: &mut Vec<u8>, ctype: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(ctype);
            out.extend_from_slice(data);
            let mut h = crc32fast::Hasher::new();
            h.update(ctype);
            h.update(data);
            out.extend_from_slice(&h.finalize().to_be_bytes());
        }

        let mut png = Vec::new();
        png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        push_chunk(&mut png, b"IHDR", &ihdr);
        push_chunk(&mut png, b"IDAT", &zlib);
        push_chunk(&mut png, b"IEND", &[]);
        png
    }

    fn render_dashboard_to_png(
        engine: &mut ModemEngine,
        state: &mut DashboardState,
        width: u32,
        height: u32,
        out_path: &Path,
    ) {
        let mut imgui = Context::create();
        imgui.set_ini_filename(None);
        {
            let io = imgui.io_mut();
            io.config_flags |= ConfigFlags::DOCKING_ENABLE;
            io.config_docking_with_shift = false;
            io.config_docking_always_tab_bar = false;
            io.display_size = [width as f32, height as f32];
            io.display_framebuffer_scale = [1.0, 1.0];
        }
        apply_el_amber_theme(imgui.style_mut());
        let _ = configure_fonts(&mut imgui, None, engine.config.system_font_fallback, 1.0);

        // Build CPU-side RGBA32 font atlas texture once.
        let (atlas_w, atlas_h, atlas_rgba) = {
            let tex = imgui.fonts().build_rgba32_texture();
            (tex.width as usize, tex.height as usize, tex.data.to_vec())
        };

        // Run 3 warm-up frames so DockBuilder commits split geometry and auto-scroll settles.
        for _ in 0..3 {
            imgui
                .io_mut()
                .update_delta_time(std::time::Duration::from_millis(16));
            let ui = imgui.frame();
            render_dashboard(ui, engine, state);
            let _ = imgui.render();
        }

        imgui
            .io_mut()
            .update_delta_time(std::time::Duration::from_millis(16));
        let ui = imgui.frame();
        render_dashboard(ui, engine, state);
        let draw_data = imgui.render();

        // Clear framebuffer with our EL dark amber-black background.
        let w = width as usize;
        let h = height as usize;
        let mut fb = vec![0u8; w * h * 4];
        for px in fb.chunks_exact_mut(4) {
            px[0] = 5;
            px[1] = 3;
            px[2] = 1;
            px[3] = 255;
        }

        // Software rasterizer for Dear ImGui's 2D textured, vertex-colored, scissor-clipped triangles.
        for draw_list in draw_data.draw_lists() {
            let vtx = draw_list.vtx_buffer();
            let idx = draw_list.idx_buffer();
            for cmd in draw_list.commands() {
                let imgui::DrawCmd::Elements { count, cmd_params } = cmd else {
                    continue;
                };
                let [cx0, cy0, cx1, cy1] = cmd_params.clip_rect;
                let clip_min_x = (cx0.floor() as isize).clamp(0, w as isize) as usize;
                let clip_min_y = (cy0.floor() as isize).clamp(0, h as isize) as usize;
                let clip_max_x = (cx1.ceil() as isize).clamp(0, w as isize) as usize;
                let clip_max_y = (cy1.ceil() as isize).clamp(0, h as isize) as usize;
                if clip_min_x >= clip_max_x || clip_min_y >= clip_max_y {
                    continue;
                }

                let idx_base = cmd_params.idx_offset;
                let vtx_base = cmd_params.vtx_offset;
                for tri in (0..count).step_by(3) {
                    let v0 = vtx[vtx_base + idx[idx_base + tri] as usize];
                    let v1 = vtx[vtx_base + idx[idx_base + tri + 1] as usize];
                    let v2 = vtx[vtx_base + idx[idx_base + tri + 2] as usize];

                    let min_x = v0.pos[0]
                        .min(v1.pos[0])
                        .min(v2.pos[0])
                        .floor()
                        .max(clip_min_x as f32) as usize;
                    let max_x = v0.pos[0]
                        .max(v1.pos[0])
                        .max(v2.pos[0])
                        .ceil()
                        .min(clip_max_x as f32) as usize;
                    let min_y = v0.pos[1]
                        .min(v1.pos[1])
                        .min(v2.pos[1])
                        .floor()
                        .max(clip_min_y as f32) as usize;
                    let max_y = v0.pos[1]
                        .max(v1.pos[1])
                        .max(v2.pos[1])
                        .ceil()
                        .min(clip_max_y as f32) as usize;
                    if min_x >= max_x || min_y >= max_y {
                        continue;
                    }

                    let edge = |ax: f32, ay: f32, bx: f32, by: f32, px: f32, py: f32| {
                        (px - ax) * (by - ay) - (py - ay) * (bx - ax)
                    };
                    let area = edge(
                        v0.pos[0], v0.pos[1], v1.pos[0], v1.pos[1], v2.pos[0], v2.pos[1],
                    );
                    if area.abs() < 1e-6 {
                        continue;
                    }
                    let inv_area = 1.0 / area;

                    for py_i in min_y..max_y {
                        let py = py_i as f32 + 0.5;
                        for px_i in min_x..max_x {
                            let px = px_i as f32 + 0.5;
                            let w0 = edge(v1.pos[0], v1.pos[1], v2.pos[0], v2.pos[1], px, py)
                                * inv_area;
                            let w1 = edge(v2.pos[0], v2.pos[1], v0.pos[0], v0.pos[1], px, py)
                                * inv_area;
                            let w2 = 1.0 - w0 - w1;
                            if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                                continue;
                            }

                            let u = (w0 * v0.uv[0] + w1 * v1.uv[0] + w2 * v2.uv[0]).clamp(0.0, 1.0);
                            let v = (w0 * v0.uv[1] + w1 * v1.uv[1] + w2 * v2.uv[1]).clamp(0.0, 1.0);
                            let tx = ((u * atlas_w as f32) as usize).min(atlas_w - 1);
                            let ty = ((v * atlas_h as f32) as usize).min(atlas_h - 1);
                            let t_off = (ty * atlas_w + tx) * 4;

                            let cr = w0 * v0.col[0] as f32
                                + w1 * v1.col[0] as f32
                                + w2 * v2.col[0] as f32;
                            let cg = w0 * v0.col[1] as f32
                                + w1 * v1.col[1] as f32
                                + w2 * v2.col[1] as f32;
                            let cb = w0 * v0.col[2] as f32
                                + w1 * v1.col[2] as f32
                                + w2 * v2.col[2] as f32;
                            let ca = w0 * v0.col[3] as f32
                                + w1 * v1.col[3] as f32
                                + w2 * v2.col[3] as f32;

                            let sr = cr * (atlas_rgba[t_off] as f32 / 255.0);
                            let sg = cg * (atlas_rgba[t_off + 1] as f32 / 255.0);
                            let sb = cb * (atlas_rgba[t_off + 2] as f32 / 255.0);
                            let sa = (ca / 255.0) * (atlas_rgba[t_off + 3] as f32 / 255.0);
                            if sa <= 0.001 {
                                continue;
                            }

                            let p_off = (py_i * w + px_i) * 4;
                            let inv_a = 1.0 - sa;
                            fb[p_off] = (sr * sa + fb[p_off] as f32 * inv_a).clamp(0.0, 255.0) as u8;
                            fb[p_off + 1] =
                                (sg * sa + fb[p_off + 1] as f32 * inv_a).clamp(0.0, 255.0) as u8;
                            fb[p_off + 2] =
                                (sb * sa + fb[p_off + 2] as f32 * inv_a).clamp(0.0, 255.0) as u8;
                            fb[p_off + 3] = 255;
                        }
                    }
                }
            }
        }

        let png = encode_png_rgba(width, height, &fb);
        std::fs::write(out_path, png).expect("Failed to write snapshot PNG");
    }

    fn build_populated_engine(preset: ModemPreset, duplex: DuplexMode) -> ModemEngine {
        let mut cfg = AppConfig::from_cli(CliArgs::parse_from(["modem-tun"]));
        cfg.preset = preset;
        cfg.duplex = duplex;
        cfg.virtual_wire = true;
        cfg.no_tun = true;
        let engine = ModemEngine::new(cfg);

        engine.audio_params.set_rx_rms(0, 0.24);
        engine.audio_params.set_rx_rms(1, 0.24);
        engine.telemetry.set_link_state(LinkState::Online);
        if preset == ModemPreset::Vx2HyperOfdm {
            engine
                .telemetry
                .set_negotiated_vx2_profile(Some(crate::config::Vx2Profile::turbo_48k_1024qam()));
        } else if preset == ModemPreset::Vx1HyperBand {
            engine
                .telemetry
                .set_negotiated_vx1_tier(Some(crate::config::Vx1Tier::T4Turbo80k));
        }
        engine
            .telemetry
            .set_active_backend("BlackHole 2ch (48kHz)");
        engine.telemetry.update_node(false, |n| {
            n.interface_name = "utun5".to_string();
            n.carrier_detect = true;
            n.measured_snr_db = Some(if preset == ModemPreset::Vx2HyperOfdm { 42.5 } else { 34.2 });
            if preset == ModemPreset::Vx2HyperOfdm {
                n.measured_fmax_hz = Some(21_656.0);
            } else if preset == ModemPreset::Vx1HyperBand {
                n.measured_fmax_hz = Some(19_500.0);
            }
            n.sync_locks = 42;
            n.tx_bps = if preset == ModemPreset::Vx2HyperOfdm { 164_200.0 } else { 4820.0 };
            n.rx_bps = if preset == ModemPreset::Vx2HyperOfdm { 168_900.0 } else { 9120.0 };
        });
        engine.telemetry.update_node(true, |n| {
            n.interface_name = "utun6".to_string();
            n.carrier_detect = true;
            n.measured_snr_db = Some(if preset == ModemPreset::Vx2HyperOfdm { 42.1 } else { 33.8 });
            if preset == ModemPreset::Vx2HyperOfdm {
                n.measured_fmax_hz = Some(21_656.0);
            } else if preset == ModemPreset::Vx1HyperBand {
                n.measured_fmax_hz = Some(19_500.0);
            }
            n.sync_locks = 41;
            n.tx_bps = if preset == ModemPreset::Vx2HyperOfdm { 168_900.0 } else { 9120.0 };
            n.rx_bps = if preset == ModemPreset::Vx2HyperOfdm { 164_200.0 } else { 4820.0 };
        });

        // Feed realistic modulated tones (or genuine V.X2 1024-QAM OFDM audio + constellation!).
        if preset == ModemPreset::Vx2HyperOfdm {
            use crate::dsp::framing::FLAG_IPV4;
            use crate::dsp::modem::{ModemDemodulator, ModemModulator};
            use crate::dsp::ofdm::{OfdmDemodulator, OfdmModulator};
            let prof = crate::config::Vx2Profile::turbo_48k_1024qam();
            let mut tx = OfdmModulator::new(prof);
            let mut rx = OfdmDemodulator::new(prof);
            let payload: Vec<u8> = (0..1500).map(|i| ((i * 53 + 11) & 0xFF) as u8).collect();
            let mut wave = vec![0.0f32; 128];
            wave.extend_from_slice(&tx.modulate_frame(FLAG_IPV4, &payload));
            wave.extend(std::iter::repeat_n(0.0f32, 1024));
            let demod_out = rx.process_samples(&wave);
            let mid = wave.len() / 2;
            let slice = &wave[mid.saturating_sub(1024)..(mid + 1024).min(wave.len())];
            engine.telemetry.push_waveform(0, slice);
            engine.telemetry.push_waveform(1, slice);
            engine
                .telemetry
                .update_node(false, |n| n.push_constellation(&demod_out.constellation_points));
            engine
                .telemetry
                .update_node(true, |n| n.push_constellation(&demod_out.constellation_points));
        } else {
            let spec_low = engine.visual_spec(false);
            let spec_high = engine.visual_spec(true);
            let f0 = spec_low.marker_freqs_hz[0];
            let f1 = spec_high.marker_freqs_hz[0];
            let mut ch0 = Vec::with_capacity(2048);
            let mut ch1 = Vec::with_capacity(2048);
            for n in 0..2048 {
                let t = n as f32 / SAMPLE_RATE as f32;
                ch0.push(0.62 * (std::f32::consts::TAU * f0 * t).sin());
                ch1.push(0.55 * (std::f32::consts::TAU * f1 * t).sin());
            }
            engine.telemetry.push_waveform(0, &ch0);
            engine.telemetry.push_waveform(1, &ch1);

            // Populate constellation around ideal targets.
            let mut pts = Vec::new();
            for (i, &(tx, ty, _)) in spec_low.constellation_targets.iter().enumerate() {
                for k in 0..8 {
                    let jitter = ((i * 7 + k * 13) % 11) as f32 * 0.008 - 0.04;
                    let jitter2 = ((i * 11 + k * 5) % 11) as f32 * 0.008 - 0.04;
                    pts.push(ConstellationPoint {
                        x: tx + jitter,
                        y: ty + jitter2,
                        symbol: (i % 4) as u8,
                        evm: (jitter.hypot(jitter2) * 1.5).min(0.3),
                    });
                }
            }
            engine
                .telemetry
                .update_node(false, |n| n.push_constellation(&pts));
            engine
                .telemetry
                .update_node(true, |n| n.push_constellation(&pts));
        }

        // Populate 40 packet rows so the Packets table scrolls past its viewport.
        for i in 0..40 {
            let dir = if i % 2 == 0 { "A -> B" } else { "B -> A" };
            let ok = i != 17;
            engine.telemetry.record_packet(
                dir,
                if ok { "TCP" } else { "CRC-ERR" },
                if ok {
                    format!("10.66.1.1:8080 -> 10.66.0.1:50535 seq={}", i * 512)
                } else {
                    "Corrupted frame".to_string()
                },
                if i % 2 == 0 { 72 } else { 576 },
                if i % 2 == 0 { 93.0 } else { 513.0 },
                ok,
            );
            engine
                .telemetry
                .update_node(i % 2 == 1, |n| n.record_tx(576));
            engine
                .telemetry
                .update_node(i % 2 == 0, |n| n.record_rx_ok(576));
        }

        for i in 0..18 {
            engine
                .telemetry
                .push_log(format!("[{:02}] Modem link active ({})", i, preset.label()));
        }
        engine
    }

    #[test]
    fn dump_ui_snapshots_when_requested() {
        let Ok(dir) = std::env::var("MODEM_TUN_DUMP_UI_DIR") else {
            return;
        };
        let dir_path = PathBuf::from(dir);
        std::fs::create_dir_all(&dir_path).unwrap();

        let cases: &[(&str, ModemPreset, DuplexMode, u32, u32, bool, bool, Option<LayoutPreset>)] = &[
            ("01_v21_default.png", ModemPreset::V21, DuplexMode::FddMono, 1420, 900, true, false, None),
            ("02_bell103_default.png", ModemPreset::Bell103, DuplexMode::FddMono, 1420, 900, true, false, None),
            ("03_v32_9600_default.png", ModemPreset::V32_9600, DuplexMode::StereoSplit, 1420, 900, true, false, None),
            ("04_v21_24k_narrow_help.png", ModemPreset::V21, DuplexMode::FddMono, 1024, 680, false, true, None),
            ("05_v29_signal_focus.png", ModemPreset::V29_9600, DuplexMode::StereoSplit, 1420, 900, true, false, Some(LayoutPreset::SignalAnalyzerFocus)),
            ("06_v21_24k_fft_zoomout.png", ModemPreset::V21, DuplexMode::FddMono, 1420, 900, false, false, None),
            ("07_vx1_80k_default.png", ModemPreset::Vx1HyperBand, DuplexMode::StereoSplit, 1420, 900, false, false, None),
            ("08_half_duplex_mono_help.png", ModemPreset::Vx1HyperBand, DuplexMode::HalfDuplexMono, 1420, 900, false, true, None),
            ("10_vx2_1024qam_ofdm.png", ModemPreset::Vx2HyperOfdm, DuplexMode::StereoSplit, 1420, 900, false, false, None),
        ];

        for &(fname, preset, duplex, w, h, fft_zoom, show_help, layout_override) in cases {
            let mut engine = build_populated_engine(preset, duplex);
            let mut state = DashboardState::default();
            state.fft_voiceband_zoom = fft_zoom;
            state.show_help = show_help;
            if let Some(lp) = layout_override {
                state.layout_initialized = true;
                state.pending_layout_reset = Some(lp);
            }
            render_dashboard_to_png(&mut engine, &mut state, w, h, &dir_path.join(fname));
        }

        // Verify localized CJK audio device names render cleanly with system font fallback.
        let mut cjk_engine = build_populated_engine(ModemPreset::V29_9600, DuplexMode::HalfDuplexMono);
        cjk_engine.config.virtual_wire = false;
        cjk_engine.config.preferred_output_device = Some("MacBook Pro 扬声器".to_string());
        cjk_engine.config.preferred_input_device = Some("MacBook Pro 麦克风".to_string());
        let mut cjk_state = DashboardState::default();
        render_dashboard_to_png(
            &mut cjk_engine,
            &mut cjk_state,
            1420,
            900,
            &dir_path.join("09_cjk_device_fallback.png"),
        );

        // Verify About window layout & credits rendering.
        let mut about_engine = build_populated_engine(ModemPreset::Vx2HyperOfdm, DuplexMode::StereoSplit);
        let mut about_state = DashboardState::default();
        about_state.fft_voiceband_zoom = false;
        about_state.show_about = true;
        render_dashboard_to_png(
            &mut about_engine,
            &mut about_state,
            1420,
            900,
            &dir_path.join("11_about_window.png"),
        );

        // Verify AT Terminal + V.42 LAPM/V.42bis EC/DC LED rack rendering.
        let mut at_engine = build_populated_engine(ModemPreset::Vx1HyperBand, DuplexMode::StereoSplit);
        at_engine.telemetry.set_v42_mode(true, true);
        at_engine.telemetry.update_node(false, |n| {
            n.record_v42_comp_stats(576, 210, true);
            n.record_v42_retransmit();
        });
        at_engine.telemetry.update_node(true, |n| {
            n.record_v42_comp_stats(576, 224, true);
        });
        let mut at_state = DashboardState::default();
        at_state.fft_voiceband_zoom = false;
        at_state.show_logs = false; // Show AT Terminal tab foregrounded for clear inspection!
        at_state.at.execute_line("AT&Q5 %C1", &mut at_engine);
        at_state.at.execute_line("AT&V", &mut at_engine);
        at_state.at.execute_line("ATI6", &mut at_engine);
        render_dashboard_to_png(
            &mut at_engine,
            &mut at_state,
            1420,
            900,
            &dir_path.join("12_at_terminal_v42_leds.png"),
        );

        // Verify Channel Diagnostics window (228-bin SNR curve + 8-subband QAM Bit-Loading + SRA).
        let mut diag_engine = build_populated_engine(ModemPreset::Vx2HyperOfdm, DuplexMode::StereoSplit);
        let mix_prof = crate::config::Vx2Profile {
            subband_bits: [10, 10, 10, 10, 8, 6, 4, 0],
            ldpc_rate: crate::config::LdpcRate::Rate5_6,
            cp_len: 32,
        };
        diag_engine.telemetry.set_negotiated_vx2_profile(Some(mix_prof));
        let snrs = [44.0, 41.2, 39.5, 36.8, 32.1, 25.4, 18.2, 8.0];
        let bins: Vec<f32> = (0..228)
            .map(|i| {
                let f = i as f32 / 227.0;
                (45.0 - 36.0 * f * f + (i as f32 * 0.25).sin() * 1.4).clamp(4.0, 50.0)
            })
            .collect();
        diag_engine.telemetry.update_node(false, |n| {
            n.rx_vx2_profile = Some(mix_prof);
            n.tx_vx2_profile = Some(mix_prof);
            n.subband_snr_db = snrs;
            n.bin_snr_db = bins;
            n.sra_switches = 3;
            n.aec_erle_db = 44.6;
            n.aec_delay_ms = 21.0;
            n.aec_ir_preview = (0..64)
                .map(|i| match i {
                    1 => 1.0,
                    3 => 0.42,
                    6 => 0.28,
                    10 => 0.19,
                    16 => 0.14,
                    22 => 0.09,
                    _ => (0.12 * (-(i as f32) / 14.0).exp()).max(0.01),
                })
                .collect();
        });
        let mut diag_state = DashboardState::default();
        diag_state.fft_voiceband_zoom = false;
        diag_state.show_fft = false; // Bring Channel Diag tab to foreground for clear inspection!
        render_dashboard_to_png(
            &mut diag_engine,
            &mut diag_state,
            1420,
            900,
            &dir_path.join("13_channel_diag_sra.png"),
        );
    }
}
