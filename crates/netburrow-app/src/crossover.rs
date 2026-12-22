//! CrossOver 试用包：复用原有 egui 界面和 winit 输入，不创建 WGL 上下文。
mod painter;

use super::{NetBurrowApp, egui};
use egui::{ViewportCommand, ViewportEvent, ViewportId};
use egui_winit::{
    ActionRequested, State,
    winit::{
        application::ApplicationHandler,
        event::WindowEvent,
        event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
        raw_window_handle::{HasWindowHandle, RawWindowHandle},
        window::{Window, WindowId},
    },
};
use std::time::{Duration, Instant};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, GetDC, ReleaseDC, SRCCOPY, StretchDIBits,
};

pub(super) fn run(
    viewport: egui::ViewportBuilder,
    create: impl FnOnce(egui::Context) -> NetBurrowApp,
) -> Result<(), String> {
    let events = EventLoop::new().map_err(|e| e.to_string())?;
    let context = egui::Context::default();
    let proxy = events.create_proxy();
    let ui_thread = std::thread::current().id();
    context.set_request_repaint_callback(move |_| {
        // 当前帧自己安排下次绘制时间。只为托盘等其他线程的请求唤醒消息循环。
        if std::thread::current().id() != ui_thread {
            let _ = proxy.send_event(());
        }
    });
    let mut host = Host {
        viewport,
        context,
        create: Some(create),
        ui: None,
        error: None,
    };
    let result = events.run_app(&mut host);
    if let Some(ui) = &mut host.ui {
        ui.app.shutdown_ui();
    }
    result.map_err(|e| e.to_string())?;
    host.error.map_or(Ok(()), Err)
}

struct Host<F> {
    viewport: egui::ViewportBuilder,
    context: egui::Context,
    create: Option<F>,
    ui: Option<WindowUi>,
    error: Option<String>,
}

struct WindowUi {
    window: Window,
    input: State,
    app: NetBurrowApp,
    painter: painter::Painter,
    next_frame: Instant,
}

impl<F: FnOnce(egui::Context) -> NetBurrowApp> ApplicationHandler for Host<F> {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        let Some(create) = self.create.take() else { return };
        let window = match egui_winit::create_window(&self.context, events, &self.viewport) {
            Ok(window) => window,
            Err(error) => {
                self.error = Some(error.to_string());
                events.exit();
                return;
            }
        };
        let input = State::new(
            self.context.clone(), ViewportId::ROOT, &window,
            Some(window.scale_factor() as f32), window.theme(), None,
        );
        self.ui = Some(WindowUi {
            window,
            input,
            app: create(self.context.clone()),
            painter: painter::Painter::default(),
            next_frame: Instant::now(),
        });
    }

    fn user_event(&mut self, _: &ActiveEventLoop, _: ()) {
        if let Some(ui) = &mut self.ui {
            ui.next_frame = Instant::now();
        }
    }

    fn window_event(&mut self, events: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(ui) = &mut self.ui else { return };
        if id != ui.window.id() { return; }
        let response = ui.input.on_window_event(&ui.window, &event);
        match event {
            WindowEvent::Destroyed => events.exit(),
            WindowEvent::CloseRequested => {
                ui.viewport().events.push(ViewportEvent::Close);
                ui.next_frame = Instant::now();
            }
            WindowEvent::RedrawRequested => self.frame(events),
            _ if response.repaint => ui.window.request_redraw(),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, events: &ActiveEventLoop) {
        // 最小化时可能收不到 WM_PAINT，仍须处理断开、恢复窗口及退出。
        if self.ui.as_ref().is_some_and(|ui| ui.next_frame <= Instant::now()) {
            self.frame(events);
        }
        if let Some(ui) = &self.ui {
            events.set_control_flow(ControlFlow::WaitUntil(ui.next_frame));
        }
    }
}

impl<F> Host<F> {
    fn frame(&mut self, events: &ActiveEventLoop) {
        let Some(ui) = &mut self.ui else { return };
        if let Err(error) = ui.frame(events, &self.context) {
            self.error = Some(error);
            events.exit();
        }
    }
}

impl WindowUi {
    fn viewport(&mut self) -> &mut egui::ViewportInfo {
        self.input.egui_input_mut().viewports.entry(ViewportId::ROOT).or_default()
    }

    fn frame(&mut self, events: &ActiveEventLoop, context: &egui::Context) -> Result<(), String> {
        let info = self.input.egui_input_mut().viewports.entry(ViewportId::ROOT).or_default();
        egui_winit::update_viewport_info(info, context, &self.window, false);
        let closing = info.close_requested();
        let size = self.window.inner_size();
        let visible = info.minimized != Some(true) && size.width > 0 && size.height > 0;
        let input = self.input.take_egui_input(&self.window);
        let mut output = context.run_ui(input, |ui| {
            self.app.tick(ui.ctx());
            if visible {
                self.app.draw_ui(ui);
            }
        });
        self.input.handle_platform_output_with_event_loop(&self.window, events, output.platform_output);
        let viewport = output.viewport_output.remove(&ViewportId::ROOT).unwrap();
        if closing && !viewport.commands.contains(&ViewportCommand::CancelClose) {
            events.exit();
            return Ok(());
        }
        let mut actions = Vec::new();
        let info = self.input.egui_input_mut().viewports.entry(ViewportId::ROOT).or_default();
        egui_winit::process_viewport_commands(context, info, viewport.commands, &self.window, &mut actions);
        // Close 命令也要先交回应用，允许“关闭时最小化”和 LAN 回收逻辑取消本次关闭。
        let delay = if info.close_requested() {
            Duration::ZERO
        } else {
            viewport.repaint_delay.clamp(Duration::from_millis(16), Duration::from_millis(400))
        };
        self.next_frame = Instant::now() + delay;

        // 大屏最大化时限制软件缓冲区，不改变窗口的输入坐标和布局。
        let scale = (4096.0 / size.width.max(size.height).max(1) as f32).min(1.0);
        let buffer = if visible {
            [size.width, size.height].map(|n| ((n as f32 * scale).round() as usize).max(1))
        } else {
            [1, 1]
        };
        let ppp = output.pixels_per_point * scale;
        let meshes = context.tessellate(output.shapes, ppp);
        let pixels = self.painter.paint(buffer, ppp, &meshes, output.textures_delta);
        if visible {
            present(&self.window, [size.width, size.height], buffer, pixels)?;
        }
        for action in actions {
            let event = match action {
                ActionRequested::Cut => egui::Event::Cut,
                ActionRequested::Copy => egui::Event::Copy,
                ActionRequested::Paste => {
                    let Some(text) = self.input.clipboard_text() else { continue };
                    egui::Event::Paste(text)
                }
                ActionRequested::Screenshot(user_data) => {
                    let colors = pixels.iter().map(|p| {
                        let [_, r, g, b] = p.to_be_bytes();
                        egui::Color32::from_rgb(r, g, b)
                    }).collect();
                    egui::Event::Screenshot {
                        viewport_id: ViewportId::ROOT, user_data,
                        image: egui::ColorImage::new(buffer, colors).into(),
                    }
                }
            };
            self.input.egui_input_mut().events.push(event);
            self.next_frame = Instant::now();
        }
        Ok(())
    }
}

fn present(window: &Window, size: [u32; 2], [w, h]: [usize; 2], pixels: &[u32]) -> Result<(), String> {
    let RawWindowHandle::Win32(handle) = window.window_handle().map_err(|e| e.to_string())?.as_raw() else {
        return Err("Expected a Win32 window".into());
    };
    let hwnd = handle.hwnd.get() as *mut std::ffi::c_void;
    let bitmap = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32), // 负高度表示从左上角开始逐行读取。
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    assert_eq!(pixels.len(), w * h);
    window.pre_present_notify();
    // 32 位行天然满足 DIB 对齐，GDI 同步读取缓冲区；不跨帧保存设备上下文。
    unsafe {
        let dc = GetDC(hwnd);
        if dc.is_null() { return Err(std::io::Error::last_os_error().to_string()); }
        let lines = StretchDIBits(
            dc, 0, 0, size[0] as i32, size[1] as i32, 0, 0, w as i32, h as i32,
            pixels.as_ptr().cast(), &bitmap, DIB_RGB_COLORS, SRCCOPY,
        );
        ReleaseDC(hwnd, dc);
        if lines == -1 { return Err("GDI StretchDIBits failed".into()); }
    }
    Ok(())
}
