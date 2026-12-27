//! Dear ImGui + `wgpu` + `winit` desktop frontend for `modem-tun` (Metal / DX12 / Vulkan).

mod clipboard;
pub mod dashboard;
pub mod fonts;

#[cfg(test)]
pub(crate) static IMGUI_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
#[path = "snapshot_tests.rs"]
mod ui_snapshot_tests;

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use imgui::{ConfigFlags, Context};
use imgui_wgpu::{Renderer, RendererConfig};
use imgui_winit_support::{HiDpiMode, WinitPlatform};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{Event, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};

use crate::engine::ModemEngine;
use crate::gui::clipboard::SystemClipboard;
use crate::gui::dashboard::{apply_el_amber_theme, render_dashboard, DashboardState};
use crate::gui::fonts::configure_fonts;

/// Resolve a writable Dear ImGui docking layout `.ini` path:
/// 1. If `./modem_tun_layout.ini` already exists in CWD, honor it (dev/portable override).
/// 2. Otherwise store in the per-user config directory:
///    - Unix/macOS: `$XDG_CONFIG_HOME/modem-tun/layout.ini` or `$HOME/.config/modem-tun/layout.ini`
///    - Windows: `%APPDATA%\modem-tun\layout.ini`
/// 3. Return `None` gracefully if no writable location is available.
pub(crate) fn resolve_layout_ini_path() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok();
    let xdg = std::env::var_os("XDG_CONFIG_HOME");
    let home = std::env::var_os("HOME");
    let appdata = std::env::var_os("APPDATA");
    resolve_layout_ini_path_with(
        cwd.as_deref(),
        xdg.as_deref(),
        home.as_deref(),
        appdata.as_deref(),
        cfg!(target_os = "windows"),
    )
}

fn resolve_layout_ini_path_with(
    cwd: Option<&Path>,
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
    appdata: Option<&OsStr>,
    is_windows: bool,
) -> Option<PathBuf> {
    if let Some(dir) = cwd {
        let local = dir.join("modem_tun_layout.ini");
        if local.exists() {
            return Some(local);
        }
    }

    let base_dir = if is_windows {
        appdata.filter(|v| !v.is_empty()).map(PathBuf::from)
    } else {
        xdg_config_home
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                home.filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".config"))
            })
    }?;

    let app_dir = base_dir.join("modem-tun");
    if std::fs::create_dir_all(&app_dir).is_err() {
        return None;
    }

    let ini_path = app_dir.join("layout.ini");
    if is_path_writable(&app_dir, &ini_path) {
        Some(ini_path)
    } else {
        None
    }
}

fn is_path_writable(dir: &Path, target: &Path) -> bool {
    if target.exists() {
        return std::fs::OpenOptions::new().append(true).open(target).is_ok();
    }
    let probe = dir.join(format!(".layout_probe_{}.tmp", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

struct GpuState {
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
    gpu: Option<GpuState>,
    init_error: Option<String>,
    last_input_at: Instant,
    next_redraw_at: Instant,
    needs_immediate_redraw: bool,
}

impl ModemGuiApp {
    fn new(engine: ModemEngine) -> Self {
        let mut dashboard = DashboardState::default();
        dashboard.at = crate::at::AtProcessor::new(
            &engine.config.dial_number,
            engine.config.monitor_enabled,
            engine.config.monitor_volume,
        );
        dashboard.at.s_regs.s11_dtmf_ms = engine.config.dtmf_duration_ms.clamp(40, 200) as u8;
        dashboard.at.s_regs.s7_carrier_wait_secs =
            engine.config.carrier_wait_secs.clamp(3, 90) as u8;
        dashboard.at.s_regs.s8_pause_secs = engine.config.s8_pause_secs.min(60);
        dashboard.at.s_regs.s10_carrier_loss_ds = engine.config.carrier_loss_ds;
        dashboard.show_node_b = engine.config.is_loopback;
        if engine.config.preset.is_wideband() {
            dashboard.fft_voiceband_zoom = false;
        }
        let now = Instant::now();
        Self {
            engine,
            dashboard,
            gpu: None,
            init_error: None,
            last_input_at: now,
            next_redraw_at: now,
            needs_immediate_redraw: true,
        }
    }

    fn init_gpu(&mut self, event_loop: &ActiveEventLoop) -> Result<GpuState, String> {
        let attrs = Window::default_attributes()
            .with_title("modem-tun — IP-over-Audio Modem")
            .with_inner_size(LogicalSize::new(1420.0, 900.0))
            .with_min_inner_size(LogicalSize::new(980.0, 660.0));

        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .map_err(|e| format!("Failed to create native GUI window: {}", e))?,
        );

        let instance = wgpu::Instance::default();

        let surface = instance
            .create_surface(window.clone())
            .map_err(|e| format!("Failed to create wgpu rendering surface: {}", e))?;

        let (adapter, used_fallback) = match pollster::block_on(instance.request_adapter(
            &wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
            },
        )) {
            Ok(adapter) => (adapter, false),
            Err(hw_err) => {
                let fallback = pollster::block_on(instance.request_adapter(
                    &wgpu::RequestAdapterOptions {
                        power_preference: wgpu::PowerPreference::LowPower,
                        compatible_surface: Some(&surface),
                        force_fallback_adapter: true,
                    },
                ))
                .map_err(|fb_err| {
                    format!(
                        "No compatible GPU or software renderer found (hardware: {}; fallback: {})",
                        hw_err, fb_err
                    )
                })?;
                (fallback, true)
            }
        };

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("modem-tun-device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            ..Default::default()
        }))
        .map_err(|e| format!("Failed to initialize wgpu graphics device: {}", e))?;

        let size = window.inner_size();
        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| f.is_srgb())
            .or_else(|| caps.formats.first().copied())
            .ok_or_else(|| {
                "Graphics surface reported no supported texture formats".to_string()
            })?;
        let alpha_mode = caps.alpha_modes.first().copied().ok_or_else(|| {
            "Graphics surface reported no supported alpha compositing modes".to_string()
        })?;

        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::AutoVsync,
            alpha_mode,
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&device, &surface_config);

        let mut imgui = Context::create();
        // Persist user-customized docking layouts in a writable config path.
        let ini_path = resolve_layout_ini_path();
        if ini_path.as_ref().is_some_and(|p| p.exists()) {
            // Respect previously saved docking layout instead of overwriting on startup.
            self.dashboard.layout_initialized = true;
        }
        imgui.set_ini_filename(ini_path);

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
        let gpu_tag = if used_fallback {
            "Software Fallback"
        } else if cfg!(target_os = "macos") {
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
        // Free the 6-53 MB raw TTF input copy immediately after GPU atlas upload (`imgui-wgpu`
        // clears CPU pixels via `clear_tex_data`, but retains source TTF bytes unless cleared here).
        imgui.fonts().clear_input_data();

        if self.engine.config.auto_connect {
            if let Err(e) = self.engine.connect() {
                self.engine
                    .telemetry
                    .push_log(format!("Auto-connect failed: {}", e));
                self.dashboard.last_error_banner = Some(e);
            }
        }

        Ok(GpuState {
            window,
            surface,
            device,
            queue,
            surface_config,
            imgui,
            platform,
            renderer,
            last_frame: Instant::now(),
        })
    }

    /// Drain any queued external `--at-tcp` / `--pty` AT commands and immediately wake frame pacing.
    fn poll_external_at_bridge(&mut self) -> bool {
        if self.engine.poll_at_bridge(&mut self.dashboard.at) {
            self.dashboard.at_scroll_to_bottom = true;
            self.last_input_at = Instant::now();
            self.needs_immediate_redraw = true;
            true
        } else {
            false
        }
    }

    fn render_frame(&mut self) {
        self.poll_external_at_bridge();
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

        if let Err(e) = gpu.platform.prepare_frame(gpu.imgui.io_mut(), &gpu.window) {
            self.engine
                .telemetry
                .push_log(format!("ImGui prepare_frame skipped: {}", e));
            return;
        }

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
            if let Err(e) = gpu
                .renderer
                .render(draw_data, &gpu.queue, &gpu.device, &mut rpass)
            {
                self.engine
                    .telemetry
                    .push_log(format!("ImGui wgpu render error: {}", e));
                return;
            }
        }

        gpu.queue.submit(Some(encoder.finish()));
        frame.present();
        self.needs_immediate_redraw = false;
    }

    /// Adaptive frame cadence:
    /// - 60 FPS (`16.67 ms`) when modem is active/online or user interacted within 500 ms.
    /// - 4 FPS (`250 ms`) when completely idle/disconnected (wakes in 0 ms on any input event).
    fn target_frame_interval(&self, now: Instant) -> Duration {
        let recently_active = now.saturating_duration_since(self.last_input_at)
            < Duration::from_millis(500);
        let has_toast = self
            .dashboard
            .copied_hint
            .map(|(_, until)| now < until)
            .unwrap_or(false);
        if self.engine.is_running() || recently_active || has_toast {
            Duration::from_micros(16_667) // 60 FPS cap (eliminates 120 Hz & uncapped spin)
        } else {
            Duration::from_millis(250) // 4 FPS quiescent idle
        }
    }
}

impl ApplicationHandler for ModemGuiApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gpu.is_none() && self.init_error.is_none() {
            match self.init_gpu(event_loop) {
                Ok(gpu) => {
                    self.gpu = Some(gpu);
                }
                Err(msg) => {
                    self.init_error = Some(msg);
                    event_loop.exit();
                }
            }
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
                    self.last_input_at = Instant::now();
                    self.needs_immediate_redraw = true;
                }
                WindowEvent::RedrawRequested => {
                    let now = Instant::now();
                    self.render_frame();
                    self.next_redraw_at = now + self.target_frame_interval(now);
                }
                WindowEvent::CursorMoved { .. }
                | WindowEvent::MouseInput { .. }
                | WindowEvent::MouseWheel { .. }
                | WindowEvent::KeyboardInput { .. }
                | WindowEvent::ModifiersChanged(_)
                | WindowEvent::Focused(_) => {
                    self.last_input_at = Instant::now();
                    self.needs_immediate_redraw = true;
                }
                _ => {}
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.poll_external_at_bridge();
        let Some(gpu) = self.gpu.as_ref() else {
            return;
        };
        let now = Instant::now();
        let interval = self.target_frame_interval(now);
        // If we just became active from idle, clamp `next_redraw_at` so wakeup is instant.
        if self.next_redraw_at > now + interval {
            self.next_redraw_at = now + interval;
        }
        if self.needs_immediate_redraw || now >= self.next_redraw_at {
            gpu.window.request_redraw();
            // Schedule next wake in case the OS throttles or coalesces redraws.
            event_loop.set_control_flow(ControlFlow::WaitUntil(now + interval));
        } else {
            let wake_at = if self.engine.has_at_bridge() {
                self.next_redraw_at.min(now + Duration::from_millis(25))
            } else {
                self.next_redraw_at
            };
            event_loop.set_control_flow(ControlFlow::WaitUntil(wake_at));
        }
    }
}

/// Launch the Dear ImGui GPU window loop on the main thread with adaptive WaitUntil pacing.
pub fn run_gui(engine: ModemEngine) -> Result<(), String> {
    let event_loop = EventLoop::new()
        .map_err(|e| format!("Failed to create GUI event loop (no display server?): {}", e))?;
    event_loop.set_control_flow(ControlFlow::WaitUntil(
        Instant::now() + Duration::from_millis(16),
    ));
    let mut app = ModemGuiApp::new(engine);
    let run_res = event_loop.run_app(&mut app);
    if let Some(err) = app.init_error.take() {
        return Err(err);
    }
    run_res.map_err(|e| format!("Event loop exited with error: {}", e))
}

#[cfg(test)]
mod layout_ini_tests {
    use super::*;

    #[test]
    fn resolve_layout_ini_prefers_existing_local_override() {
        let base = std::env::temp_dir().join(format!("modem_tun_ini_local_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let local = base.join("modem_tun_layout.ini");
        std::fs::write(&local, "[Window][Control]\n").unwrap();

        let xdg = base.join("xdg");
        let resolved = resolve_layout_ini_path_with(
            Some(&base),
            Some(xdg.as_os_str()),
            None,
            None,
            false,
        );
        assert_eq!(resolved, Some(local));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_layout_ini_uses_xdg_home_and_appdata() {
        let base = std::env::temp_dir().join(format!("modem_tun_ini_cfg_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let xdg = base.join("xdg_cfg");
        let home = base.join("home_dir");
        let appdata = base.join("appdata_dir");

        let from_xdg = resolve_layout_ini_path_with(
            Some(&base),
            Some(xdg.as_os_str()),
            Some(home.as_os_str()),
            None,
            false,
        );
        assert_eq!(from_xdg, Some(xdg.join("modem-tun").join("layout.ini")));
        assert!(xdg.join("modem-tun").is_dir());

        let from_home = resolve_layout_ini_path_with(
            Some(&base),
            None,
            Some(home.as_os_str()),
            None,
            false,
        );
        assert_eq!(
            from_home,
            Some(home.join(".config").join("modem-tun").join("layout.ini"))
        );

        let from_win = resolve_layout_ini_path_with(
            Some(&base),
            None,
            None,
            Some(appdata.as_os_str()),
            true,
        );
        assert_eq!(
            from_win,
            Some(appdata.join("modem-tun").join("layout.ini"))
        );

        let none_when_unset = resolve_layout_ini_path_with(Some(&base), None, None, None, false);
        assert_eq!(none_when_unset, None);

        let _ = std::fs::remove_dir_all(&base);
    }
}
