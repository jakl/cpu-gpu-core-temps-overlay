#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod sensors;

use eframe::egui;
use sensors::{SensorPoller, TempSnapshot};
use std::time::{Duration, Instant};

struct TempOverlay {
    poller: SensorPoller,
    snapshot: TempSnapshot,
    show_all: bool,
    started_at: Instant,
    frame_count: u32,
    passthrough_applied: bool,
    last_size: Option<egui::Vec2>,
}

impl TempOverlay {
    fn new(show_all: bool) -> Self {
        let poller = SensorPoller::start(Duration::from_secs(1), show_all);
        let snapshot = poller.snapshot();
        Self {
            poller,
            snapshot,
            show_all,
            started_at: Instant::now(),
            frame_count: 0,
            passthrough_applied: false,
            last_size: None,
        }
    }
}

impl eframe::App for TempOverlay {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        egui::Rgba::TRANSPARENT.to_array()
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.frame_count = self.frame_count.saturating_add(1);

        // Apply click-through AFTER the first frame is presented so Windows does not
        // make the layered window permanently invisible (winit#2618 / egui#2537).
        if !self.passthrough_applied && self.frame_count >= 2 {
            #[cfg(windows)]
            {
                if apply_win32_clickthrough(frame) {
                    self.passthrough_applied = true;
                }
            }
            #[cfg(not(windows))]
            {
                ctx.send_viewport_cmd(egui::ViewportCommand::MousePassthrough(true));
                self.passthrough_applied = true;
            }
        }

        self.snapshot = self.poller.snapshot();
        // ~30 FPS for smooth 10-second RGB spectrum cycling (sensor polling stays 1 Hz in background)
        ctx.request_repaint_after(Duration::from_millis(33));

        let hue = (self.started_at.elapsed().as_secs_f32() % 10.0) / 10.0;
        let text_color = egui::Color32::from(egui::ecolor::Hsva::new(hue, 1.0, 1.0, 1.0));
        let note_color = egui::Color32::from_rgb(255, 160, 80);

        // 40% transparent black = 60% opacity (alpha = 153 / 255)
        let box_frame = egui::Frame::none()
            .fill(egui::Color32::from_black_alpha(153))
            .rounding(egui::Rounding::same(6.0))
            .inner_margin(egui::Margin::symmetric(8.0, 6.0));

        let content_size = egui::CentralPanel::default()
            .frame(egui::Frame::none())
            .show(ctx, |ui| {
                box_frame
                    .show(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(8.0, 2.0);

                            if self.snapshot.summary.is_empty()
                                && self.snapshot.cpu_cores.is_empty()
                                && self.snapshot.note.is_none()
                            {
                                ui.label(
                                    egui::RichText::new("Reading sensors...")
                                        .color(text_color)
                                        .monospace()
                                        .strong()
                                        .size(14.0),
                                );
                            }

                            // Summary row(s): CPU, GPU, etc.
                            for item in &self.snapshot.summary {
                                ui.label(
                                    egui::RichText::new(format!("{}: {:.0}°C", item.label, item.temp_c))
                                        .color(text_color)
                                        .monospace()
                                        .strong()
                                        .size(14.0),
                                );
                            }

                            // Per-core CPU temperatures (only when --all is passed)
                            if self.show_all && !self.snapshot.cpu_cores.is_empty() {
                                ui.add_space(2.0);
                                let cols = 4usize;
                                egui::Grid::new("cpu_cores_grid")
                                    .spacing([10.0, 2.0])
                                    .show(ui, |ui| {
                                        for (idx, core) in self.snapshot.cpu_cores.iter().enumerate()
                                        {
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "{:<3} {:>2.0}°C",
                                                    format!("{}:", core.label),
                                                    core.temp_c
                                                ))
                                                .color(text_color)
                                                .monospace()
                                                .strong()
                                                .size(13.0),
                                            );
                                            if (idx + 1) % cols == 0 {
                                                ui.end_row();
                                            }
                                        }
                                        if self.snapshot.cpu_cores.len() % cols != 0 {
                                            ui.end_row();
                                        }
                                    });
                            }

                            if let Some(note) = &self.snapshot.note {
                                ui.add_space(2.0);
                                ui.label(
                                    egui::RichText::new(note)
                                        .color(note_color)
                                        .monospace()
                                        .size(11.5),
                                );
                            }
                        });
                    })
                    .response
                    .rect
                    .size()
            })
            .inner;

        // Auto-fit window size tightly around the background box
        let target = egui::vec2(
            (content_size.x + 4.0).clamp(110.0, 560.0),
            (content_size.y + 4.0).clamp(40.0, 520.0),
        );
        let should_resize = self
            .last_size
            .map(|prev| (prev.x - target.x).abs() > 8.0 || (prev.y - target.y).abs() > 8.0)
            .unwrap_or(true);
        if should_resize && self.frame_count >= 2 {
            self.last_size = Some(target);
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(target));
        }
    }
}

#[cfg(windows)]
fn apply_win32_clickthrough(frame: &eframe::Frame) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::{COLORREF, HWND};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetLayeredWindowAttributes, SetWindowLongPtrW, GWL_EXSTYLE, LWA_ALPHA,
        WS_EX_LAYERED, WS_EX_TRANSPARENT,
    };

    let Ok(wh) = frame.window_handle() else {
        return false;
    };
    let RawWindowHandle::Win32(win32) = wh.as_raw() else {
        return false;
    };
    let hwnd = HWND(win32.hwnd.get() as *mut _);

    unsafe {
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let new_style =
            ex_style | (WS_EX_LAYERED.0 as isize) | (WS_EX_TRANSPARENT.0 as isize);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_style);
        // Critical: Windows keeps a WS_EX_LAYERED window completely invisible until
        // SetLayeredWindowAttributes (or UpdateLayeredWindow) is called.
        SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA).is_ok()
    }
}

#[cfg(windows)]
fn initial_overlay_position() -> egui::Pos2 {
    use std::ffi::c_void;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::HiDpi::GetDpiForSystem;
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETWORKAREA, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    };

    let mut rect = RECT::default();
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut rect as *mut RECT as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok();

    if ok {
        let dpi = unsafe { GetDpiForSystem() }.max(96) as f32;
        let scale = dpi / 96.0;
        egui::pos2(rect.left as f32 / scale + 10.0, rect.top as f32 / scale + 10.0)
    } else {
        egui::pos2(10.0, 60.0)
    }
}

#[cfg(not(windows))]
fn initial_overlay_position() -> egui::Pos2 {
    egui::pos2(10.0, 10.0)
}

fn main() -> eframe::Result<()> {
    let show_all = std::env::args().any(|arg| arg == "--all");
    let pos = initial_overlay_position();
    let initial_size = if show_all {
        [360.0, 260.0]
    } else {
        [180.0, 64.0]
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_position(pos)
            .with_inner_size(initial_size)
            .with_decorations(false)
            .with_transparent(true)
            .with_always_on_top()
            .with_taskbar(false),
        ..Default::default()
    };

    eframe::run_native(
        "TempOverlay",
        options,
        Box::new(move |_cc| Ok(Box::new(TempOverlay::new(show_all)))),
    )
}
