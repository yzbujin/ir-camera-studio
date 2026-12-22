use crate::camera::{
    enumerate_cameras, enumerate_formats, pick_best_format_index, CameraDeviceInfo,
    CameraFormatInfo, CameraSession, FramePayload, PixelFormat, SharedFrameSlot,
};
use crate::d3d11::{D3D11Engine, IrShaderParams, CAMERA_PREVIEW_TEXTURE_ID};
use crate::flicker::{AntiFlickerFilter, FlickerMode};
use crate::recorder::VideoRecorder;
use crate::snapshot::{
    get_output_dir, make_photo_path, make_video_path, open_folder_in_explorer, save_bgra8_png,
    save_raw16_png,
};
use anyhow::{Context, Result};
use crossbeam_channel::{unbounded, Receiver, Sender};
use egui::{
    Align, Color32, FontData, FontDefinitions, FontFamily, Frame, Layout, Margin, RichText,
    Rounding, Sense, Stroke, Vec2,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowId};

const COLOR_MODES: &[(u32, &str)] = &[
    (0, "原色红外"),
    (1, "细节增强"),
    (2, "夜视绿"),
    (3, "热成像"),
    (4, "火焰"),
    (5, "反色"),
];

struct Toast {
    message: String,
    is_error: bool,
    expires_at: Instant,
}

struct ImageSettings {
    color_mode: u32,
    flicker_mode: FlickerMode,
    auto_levels: bool,
    mirror_h: bool,
    flip_v: bool,
    brightness: f32,
    contrast: f32,
    gamma: f32,
    sharpen: f32,
    save_raw16_too: bool,
}

impl Default for ImageSettings {
    fn default() -> Self {
        Self {
            color_mode: 0,
            flicker_mode: FlickerMode::SmartAuto,
            auto_levels: true,
            mirror_h: true,
            flip_v: false,
            brightness: 0.0,
            contrast: 1.0,
            gamma: 1.0,
            sharpen: 0.0,
            save_raw16_too: false,
        }
    }
}

struct RunningState {
    window: Arc<Window>,
    engine: D3D11Engine,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,

    cameras: Vec<CameraDeviceInfo>,
    selected_camera: usize,
    formats: Vec<CameraFormatInfo>,
    selected_format: usize,

    frame_slot: Arc<SharedFrameSlot>,
    session: Option<CameraSession>,
    last_frame_seq: u64,
    last_pixel_format: PixelFormat,
    last_raw16: Option<(u32, u32, Vec<u8>)>,

    // Anti-flicker filter & post-filter displayed FPS
    flicker_filter: AntiFlickerFilter,
    display_fps: f32,
    display_fps_frames: u32,
    display_fps_timer: Instant,

    // Smoothed dynamic range for 10/12/16-bit IR auto-exposure
    smoothed_min: f32,
    smoothed_max: f32,

    settings: ImageSettings,
    paused: bool,
    show_settings_panel: bool,
    output_dir: PathBuf,
    recorder: Option<VideoRecorder>,
    last_encoder_label: String,

    shutter_flash_until: Option<Instant>,
    toast: Option<Toast>,
    bg_tx: Sender<(String, bool)>,
    bg_rx: Receiver<(String, bool)>,
}

impl RunningState {
    fn new(window: Arc<Window>) -> Result<Self> {
        let hwnd = match window.window_handle()?.as_raw() {
            RawWindowHandle::Win32(h) => HWND(h.hwnd.get() as *mut std::ffi::c_void),
            _ => anyhow::bail!("Unsupported non-Win32 window handle"),
        };

        // Enable Windows 11 dark titlebar
        unsafe {
            let dark: i32 = 1;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark as *const i32 as *const _,
                std::mem::size_of::<i32>() as u32,
            );
        }

        let size = window.inner_size();
        let engine = D3D11Engine::new(Some(hwnd), size.width.max(1), size.height.max(1))?;

        let egui_ctx = egui::Context::default();
        configure_chinese_fonts_and_style(&egui_ctx);

        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            None,
        );

        let (bg_tx, bg_rx) = unbounded();
        let output_dir = get_output_dir();

        let mut app = Self {
            window,
            engine,
            egui_ctx,
            egui_state,
            cameras: Vec::new(),
            selected_camera: 0,
            formats: Vec::new(),
            selected_format: 0,
            frame_slot: SharedFrameSlot::new(),
            session: None,
            last_frame_seq: 0,
            last_pixel_format: PixelFormat::L8,
            last_raw16: None,
            flicker_filter: AntiFlickerFilter::new(),
            display_fps: 0.0,
            display_fps_frames: 0,
            display_fps_timer: Instant::now(),
            smoothed_min: 0.0,
            smoothed_max: 1.0,
            settings: ImageSettings::default(),
            paused: false,
            show_settings_panel: false,
            output_dir,
            recorder: None,
            last_encoder_label: "待命 (GPU 硬件 H.264)".into(),
            shutter_flash_until: None,
            toast: None,
            bg_tx,
            bg_rx,
        };

        app.refresh_cameras_and_start();
        Ok(app)
    }

    fn show_toast(&mut self, msg: impl Into<String>, is_error: bool) {
        self.toast = Some(Toast {
            message: msg.into(),
            is_error,
            expires_at: Instant::now() + Duration::from_secs(if is_error { 5 } else { 3 }),
        });
    }

    fn refresh_cameras_and_start(&mut self) {
        self.stop_recording_if_active();
        if let Some(mut s) = self.session.take() {
            s.stop();
        }
        self.cameras = enumerate_cameras();
        self.selected_camera = 0;
        self.formats.clear();
        self.selected_format = 0;

        if self.cameras.is_empty() {
            self.show_toast("未检测到摄像头，请检查 Windows 隐私设置中的相机权限。", true);
            return;
        }

        self.load_formats_for_selected_camera();
        self.start_selected_camera();
    }

    fn load_formats_for_selected_camera(&mut self) {
        self.formats.clear();
        self.selected_format = 0;
        let Some(dev) = self.cameras.get(self.selected_camera) else {
            return;
        };
        match enumerate_formats(dev) {
            Ok(fmts) => {
                self.selected_format = pick_best_format_index(&fmts, dev.is_sensor_ir);
                self.formats = fmts;
            }
            Err(e) => {
                self.show_toast(format!("读取摄像头格式失败: {e:#}"), true);
            }
        }
    }

    fn start_selected_camera(&mut self) {
        self.stop_recording_if_active();
        if let Some(mut s) = self.session.take() {
            s.stop();
        }
        let Some(dev) = self.cameras.get(self.selected_camera).cloned() else {
            return;
        };
        let fmt = self.formats.get(self.selected_format).cloned();
        self.frame_slot = SharedFrameSlot::new();
        self.last_frame_seq = 0;
        self.flicker_filter.reset();
        self.display_fps = 0.0;
        self.display_fps_frames = 0;
        self.display_fps_timer = Instant::now();
        self.smoothed_min = 0.0;
        self.smoothed_max = 1.0;
        self.last_raw16 = None;
        self.paused = false;

        let mgr = self.engine.dxgi_manager.clone();
        self.session = Some(CameraSession::start(dev.clone(), fmt, mgr, self.frame_slot.clone()));
        self.show_toast(format!("已连接 {}", dev.display_label()), false);
    }

    fn build_shader_params(&self) -> IrShaderParams {
        let is_color_cam = self
            .cameras
            .get(self.selected_camera)
            .map(|c| !c.is_sensor_ir)
            .unwrap_or(false);
        let mut flags = 0u32;
        if self.settings.mirror_h {
            flags |= 1;
        }
        if self.settings.flip_v {
            flags |= 2;
        }
        if is_color_cam {
            flags |= 4;
        }

        let (rmin, rmax) = if self.settings.auto_levels && !is_color_cam {
            (self.smoothed_min, self.smoothed_max)
        } else {
            (0.0, 1.0)
        };

        IrShaderParams {
            pixel_format: self.last_pixel_format.shader_id(),
            color_mode: self.settings.color_mode,
            flags,
            tex_width: self.engine.processed_width.max(1) as f32,
            tex_height: self.engine.processed_height.max(1) as f32,
            range_min: rmin,
            range_max: rmax,
            brightness: self.settings.brightness,
            contrast: self.settings.contrast,
            gamma: self.settings.gamma,
            sharpen: self.settings.sharpen,
            _pad0: 0.0,
        }
    }

    fn take_photo(&mut self) {
        if !self.engine.has_processed_frame() {
            self.show_toast("尚未收到摄像头画面，无法拍照。", true);
            return;
        }
        match self.engine.readback_processed_bgra() {
            Ok((w, h, bgra)) => {
                self.shutter_flash_until = Some(Instant::now() + Duration::from_millis(120));
                let path = make_photo_path(&self.output_dir, "");
                let raw16_job = if self.settings.save_raw16_too {
                    self.last_raw16
                        .clone()
                        .map(|(rw, rh, data)| (make_photo_path(&self.output_dir, "_raw16"), rw, rh, data))
                } else {
                    None
                };
                let tx = self.bg_tx.clone();
                std::thread::spawn(move || {
                    match save_bgra8_png(&path, w, h, &bgra) {
                        Ok(()) => {
                            let fname = path
                                .file_name()
                                .map(|s| s.to_string_lossy().to_string())
                                .unwrap_or_default();
                            if let Some((rpath, rw, rh, rdata)) = raw16_job {
                                let _ = save_raw16_png(&rpath, rw, rh, &rdata);
                                let _ = tx.send((format!("照片已保存 (+原始16位图): {fname}"), false));
                            } else {
                                let _ = tx.send((format!("照片已保存: {fname}"), false));
                            }
                        }
                        Err(e) => {
                            let _ = tx.send((format!("拍照保存失败: {e:#}"), true));
                        }
                    }
                });
            }
            Err(e) => {
                self.show_toast(format!("读取GPU画面失败: {e:#}"), true);
            }
        }
    }

    fn toggle_recording(&mut self) {
        if self.recorder.is_some() {
            self.stop_recording_if_active();
        } else {
            if !self.engine.has_processed_frame() {
                self.show_toast("尚未收到摄像头画面，无法录像。", true);
                return;
            }
            let stats = self.frame_slot.get_stats();
            let fps = if self.display_fps >= 5.0 {
                self.display_fps
            } else if stats.fps >= 10.0 {
                stats.fps
            } else {
                self.formats
                    .get(self.selected_format)
                    .map(|f| f.fps())
                    .unwrap_or(30.0)
            };
            let path = make_video_path(&self.output_dir);
            match VideoRecorder::start(
                path,
                self.engine.processed_width,
                self.engine.processed_height,
                fps,
                &self.engine.device,
                &self.engine.ctx,
                self.engine.dxgi_manager.as_ref(),
            ) {
                Ok(rec) => {
                    self.last_encoder_label = rec.mode_label.to_string();
                    self.show_toast(format!("开始录像 ({})", rec.mode_label), false);
                    self.recorder = Some(rec);
                }
                Err(e) => {
                    self.show_toast(format!("启动录像失败: {e:#}"), true);
                }
            }
        }
    }

    fn stop_recording_if_active(&mut self) {
        if let Some(rec) = self.recorder.take() {
            match rec.finish() {
                Ok((path, frames, dur)) => {
                    let fname = path
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default();
                    self.show_toast(
                        format!("录像已保存 ({dur:.1}秒, {frames} 帧): {fname}"),
                        false,
                    );
                }
                Err(e) => {
                    self.show_toast(format!("保存录像失败: {e:#}"), true);
                }
            }
        }
    }

    fn update_and_render(&mut self) {
        // Drain background save messages
        while let Ok((msg, is_err)) = self.bg_rx.try_recv() {
            self.show_toast(msg, is_err);
        }

        // Expire old toast
        if let Some(ref t) = self.toast {
            if Instant::now() >= t.expires_at {
                self.toast = None;
            }
        }

        // Pull pending camera frames if not paused, running anti-flicker on each in order
        let is_ir_cam = self
            .cameras
            .get(self.selected_camera)
            .map(|c| c.is_sensor_ir)
            .unwrap_or(true);
        let mut accepted_frame: Option<(crate::camera::CapturedFrame, f32, f32)> = None;
        if !self.paused {
            let pending = self.frame_slot.drain_pending();
            for frame in pending {
                let (mean_luma, lo, hi) = self
                    .engine
                    .probe_frame_luma(&frame)
                    .unwrap_or((0.5, 0.0, 1.0));
                if self.flicker_filter.should_keep(
                    self.settings.flicker_mode,
                    is_ir_cam,
                    frame.frame_seq,
                    mean_luma,
                ) {
                    accepted_frame = Some((frame, lo, hi));
                }
            }
        }

        let mut got_new_frame = false;
        if let Some((frame, lo, hi)) = accepted_frame {
            self.last_frame_seq = frame.frame_seq;
            self.last_pixel_format = frame.format;
            self.display_fps_frames += 1;
            let disp_elapsed = self.display_fps_timer.elapsed().as_secs_f32();
            if disp_elapsed >= 0.5 {
                self.display_fps = self.display_fps_frames as f32 / disp_elapsed;
                self.display_fps_frames = 0;
                self.display_fps_timer = Instant::now();
            }

            // Smooth auto-range update (works for BOTH GPU zero-copy & CPU frames!)
            if self.flicker_filter.kept_count <= 2 {
                self.smoothed_min = lo;
                self.smoothed_max = hi;
            } else {
                let alpha = 0.12;
                self.smoothed_min = self.smoothed_min * (1.0 - alpha) + lo * alpha;
                self.smoothed_max = self.smoothed_max * (1.0 - alpha) + hi * alpha;
            }

            // Retain raw 16-bit frame ONLY if user opted in
            if self.settings.save_raw16_too {
                if let FramePayload::CpuBuffer {
                    ref data,
                    stride,
                    is_16bit: true,
                } = frame.payload
                {
                    let w = frame.width as usize;
                    let h = frame.height as usize;
                    let row_bytes = w * 2;
                    let mut packed = Vec::with_capacity(row_bytes * h);
                    for y in 0..h {
                        let off = y * stride;
                        if off + row_bytes <= data.len() {
                            packed.extend_from_slice(&data[off..off + row_bytes]);
                        }
                    }
                    self.last_raw16 = Some((frame.width, frame.height, packed));
                }
            } else {
                self.last_raw16 = None;
            }

            if let Err(e) = self.engine.upload_frame(&frame) {
                self.show_toast(format!("上传画面到GPU失败: {e:#}"), true);
            } else {
                got_new_frame = true;
            }
        }

        // Always run HLSL IR shader so live slider/preset edits respond at 60fps even when paused!
        if self.engine.has_processed_frame() {
            let params = self.build_shader_params();
            let _ = self.engine.run_ir_shader(&params);

            // Feed newly arrived frame into hardware H.264 video recorder
            if got_new_frame {
                if let Some(ref mut rec) = self.recorder {
                    let rec_res = if rec.needs_cpu_bgra() {
                        self.engine
                            .readback_processed_bgra()
                            .and_then(|(w, h, bgra)| rec.write_cpu_bgra(&bgra, w, h))
                    } else if let Some(ref ptex) = self.engine.processed_tex {
                        rec.write_gpu_frame(&self.engine.ctx, ptex)
                    } else {
                        Ok(())
                    };
                    if let Err(e) = rec_res {
                        self.show_toast(format!("录像写入中断: {e:#}"), true);
                        self.stop_recording_if_active();
                    }
                }
            }
        }

        // Build egui UI
        let raw_input = self.egui_state.take_egui_input(&self.window);
        let mut action_refresh = false;
        let mut action_switch_camera: Option<usize> = None;
        let mut action_switch_format: Option<usize> = None;
        let mut action_photo = false;
        let mut action_toggle_rec = false;
        let mut action_open_dir = false;

        let stats = self.frame_slot.get_stats();
        let adapter_short = shorten_gpu_name(&self.engine.adapter_name);
        let is_recording = self.recorder.is_some();
        let rec_elapsed = self.recorder.as_ref().map(|r| r.elapsed_secs()).unwrap_or(0.0);
        let rec_frames = self.recorder.as_ref().map(|r| r.frame_count).unwrap_or(0);
        let rec_mode_label = self
            .recorder
            .as_ref()
            .map(|r| r.mode_label.to_string())
            .unwrap_or_else(|| self.last_encoder_label.clone());
        let has_frame = self.engine.has_processed_frame();
        let frame_w = self.engine.processed_width;
        let frame_h = self.engine.processed_height;
        let shutter_active = self
            .shutter_flash_until
            .map(|t| Instant::now() < t)
            .unwrap_or(false);

        let full_output = self.egui_ctx.run(raw_input, |ctx| {
            // === TOP TOOLBAR ===
            egui::TopBottomPanel::top("top_bar")
                .frame(
                    Frame::none()
                        .fill(Color32::from_rgb(20, 22, 28))
                        .inner_margin(Margin::symmetric(14.0, 9.0))
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(38, 42, 54))),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;

                        ui.label(
                            RichText::new("红外相机 Studio")
                                .strong()
                                .size(15.5)
                                .color(Color32::from_rgb(235, 240, 250)),
                        );

                        ui.separator();

                        // Camera selector
                        let cur_cam_text = self
                            .cameras
                            .get(self.selected_camera)
                            .map(|c| c.display_label())
                            .unwrap_or_else(|| "未发现摄像头".into());
                        egui::ComboBox::from_id_salt("camera_select")
                            .width(195.0)
                            .selected_text(cur_cam_text)
                            .show_ui(ui, |ui| {
                                for (i, cam) in self.cameras.iter().enumerate() {
                                    if ui
                                        .selectable_label(i == self.selected_camera, cam.display_label())
                                        .clicked()
                                        && i != self.selected_camera
                                    {
                                        action_switch_camera = Some(i);
                                    }
                                }
                            });

                        // Format selector
                        let cur_fmt_text = self
                            .formats
                            .get(self.selected_format)
                            .map(|f| f.display_label())
                            .unwrap_or_else(|| "默认格式".into());
                        egui::ComboBox::from_id_salt("format_select")
                            .width(195.0)
                            .selected_text(cur_fmt_text)
                            .show_ui(ui, |ui| {
                                for (i, fmt) in self.formats.iter().enumerate() {
                                    if ui
                                        .selectable_label(i == self.selected_format, fmt.display_label())
                                        .clicked()
                                        && i != self.selected_format
                                    {
                                        action_switch_format = Some(i);
                                    }
                                }
                            });

                        if ui.button("刷新设备").clicked() {
                            action_refresh = true;
                        }

                        // Right-aligned live hardware telemetry pills
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let gpu_badge = if stats.zero_copy_gpu {
                                format!("GPU 零拷贝 · {adapter_short}")
                            } else {
                                format!("GPU 加速 · {adapter_short}")
                            };
                            pill(
                                ui,
                                &gpu_badge,
                                Color32::from_rgb(24, 52, 42),
                                Color32::from_rgb(104, 232, 174),
                            );

                            if stats.width > 0 {
                                let shown_fps = if self.display_fps > 0.1 {
                                    self.display_fps
                                } else {
                                    stats.fps
                                };
                                let fps_text = if self.flicker_filter.skipped_count > 0 {
                                    format!(
                                        "{:.1} FPS (已去闪烁) · {}×{} {}",
                                        shown_fps, stats.width, stats.height, stats.active_format
                                    )
                                } else {
                                    format!(
                                        "{:.1} FPS · {}×{} {}",
                                        shown_fps, stats.width, stats.height, stats.active_format
                                    )
                                };
                                pill(
                                    ui,
                                    &fps_text,
                                    Color32::from_rgb(30, 35, 48),
                                    Color32::from_rgb(185, 200, 225),
                                );
                            }
                        });
                    });
                });

            // === BOTTOM ACTION DOCK ===
            egui::TopBottomPanel::bottom("bottom_dock")
                .frame(
                    Frame::none()
                        .fill(Color32::from_rgb(20, 22, 28))
                        .inner_margin(Margin::symmetric(14.0, 10.0))
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(38, 42, 54))),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 7.0;

                        // Quick GPU shader mode presets
                        for &(mode_id, label) in COLOR_MODES {
                            let active = self.settings.color_mode == mode_id;
                            let btn = egui::Button::new(
                                RichText::new(label)
                                    .size(13.0)
                                    .color(if active {
                                        Color32::WHITE
                                    } else {
                                        Color32::from_rgb(185, 192, 208)
                                    }),
                            )
                            .fill(if active {
                                Color32::from_rgb(52, 108, 220)
                            } else {
                                Color32::from_rgb(34, 38, 48)
                            })
                            .rounding(Rounding::same(6.0));
                            if ui.add(btn).clicked() {
                                self.settings.color_mode = mode_id;
                            }
                        }

                        ui.separator();

                        // Quick 1-click anti-flicker cycle button (enabled by default!)
                        let af_on = self.settings.flicker_mode != FlickerMode::Off;
                        let af_btn = egui::Button::new(
                            RichText::new(self.settings.flicker_mode.short_label())
                                .size(12.5)
                                .color(if af_on {
                                    Color32::from_rgb(175, 255, 210)
                                } else {
                                    Color32::from_rgb(180, 185, 200)
                                }),
                        )
                        .fill(if af_on {
                            Color32::from_rgb(26, 62, 48)
                        } else {
                            Color32::from_rgb(38, 40, 48)
                        })
                        .rounding(Rounding::same(6.0));
                        if ui
                            .add(af_btn)
                            .on_hover_text("红外补光灯交替闪烁过滤（点击切换模式：智能 -> 偶数帧 -> 奇数帧 -> 关闭）")
                            .clicked()
                        {
                            self.settings.flicker_mode = match self.settings.flicker_mode {
                                FlickerMode::SmartAuto => FlickerMode::EveryOtherEven,
                                FlickerMode::EveryOtherEven => FlickerMode::EveryOtherOdd,
                                FlickerMode::EveryOtherOdd => FlickerMode::Off,
                                FlickerMode::Off => FlickerMode::SmartAuto,
                            };
                            self.flicker_filter.reset();
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            // Settings drawer toggle
                            let set_btn = egui::Button::new(
                                RichText::new(if self.show_settings_panel {
                                    "收起调节"
                                } else {
                                    "画质调节"
                                })
                                .size(13.5),
                            )
                            .fill(if self.show_settings_panel {
                                Color32::from_rgb(56, 66, 92)
                            } else {
                                Color32::from_rgb(36, 40, 52)
                            })
                            .min_size(Vec2::new(78.0, 34.0))
                            .rounding(Rounding::same(7.0));
                            if ui.add(set_btn).clicked() {
                                self.show_settings_panel = !self.show_settings_panel;
                            }

                            // Open save folder button
                            let dir_btn = egui::Button::new(RichText::new("打开目录").size(13.5))
                                .fill(Color32::from_rgb(36, 40, 52))
                                .min_size(Vec2::new(78.0, 34.0))
                                .rounding(Rounding::same(7.0));
                            if ui
                                .add(dir_btn)
                                .on_hover_text(format!("保存路径: {}", self.output_dir.display()))
                                .clicked()
                            {
                                action_open_dir = true;
                            }

                            // Freeze/Resume button
                            let pause_btn = egui::Button::new(
                                RichText::new(if self.paused { "继续" } else { "暂停" }).size(13.5),
                            )
                            .fill(if self.paused {
                                Color32::from_rgb(180, 120, 30)
                            } else {
                                Color32::from_rgb(36, 40, 52)
                            })
                            .min_size(Vec2::new(60.0, 34.0))
                            .rounding(Rounding::same(7.0));
                            if ui.add(pause_btn).clicked() {
                                self.paused = !self.paused;
                            }

                            // Record video button (Primary red/dark)
                            let rec_text = if is_recording {
                                format!("停止录像 {}", format_duration(rec_elapsed))
                            } else {
                                "开始录像 (R)".into()
                            };
                            let rec_btn = egui::Button::new(
                                RichText::new(rec_text)
                                    .strong()
                                    .size(14.0)
                                    .color(Color32::WHITE),
                            )
                            .fill(if is_recording {
                                Color32::from_rgb(215, 48, 56)
                            } else {
                                Color32::from_rgb(168, 42, 52)
                            })
                            .min_size(Vec2::new(124.0, 34.0))
                            .rounding(Rounding::same(7.0));
                            if ui.add(rec_btn).clicked() {
                                action_toggle_rec = true;
                            }

                            // Photo button (Primary blue)
                            let photo_btn = egui::Button::new(
                                RichText::new("拍照 (空格)")
                                    .strong()
                                    .size(14.0)
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(38, 118, 235))
                            .min_size(Vec2::new(108.0, 34.0))
                            .rounding(Rounding::same(7.0));
                            if ui.add(photo_btn).clicked() {
                                action_photo = true;
                            }
                        });
                    });
                });

            // === COLLAPSIBLE RIGHT SETTINGS DRAWER ===
            if self.show_settings_panel {
                egui::SidePanel::right("settings_drawer")
                    .resizable(false)
                    .exact_width(275.0)
                    .frame(
                        Frame::none()
                            .fill(Color32::from_rgb(23, 26, 33))
                            .inner_margin(Margin::same(14.0))
                            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(38, 42, 54))),
                    )
                    .show(ctx, |ui| {
                        ui.label(
                            RichText::new("GPU 实时画质调节")
                                .strong()
                                .size(15.0)
                                .color(Color32::WHITE),
                        );
                        ui.add_space(8.0);

                        ui.label(
                            RichText::new("红外去闪烁 (抗补光灯频闪)")
                                .strong()
                                .size(13.0)
                                .color(Color32::from_rgb(140, 235, 185)),
                        );
                        ui.add_space(3.0);
                        let cur_af_label = FlickerMode::ALL
                            .iter()
                            .find(|(m, _)| *m == self.settings.flicker_mode)
                            .map(|(_, s)| *s)
                            .unwrap_or("智能去闪烁 (推荐)");
                        egui::ComboBox::from_id_salt("flicker_mode_combo")
                            .width(235.0)
                            .selected_text(cur_af_label)
                            .show_ui(ui, |ui| {
                                for &(mode, label) in FlickerMode::ALL {
                                    if ui
                                        .selectable_label(self.settings.flicker_mode == mode, label)
                                        .clicked()
                                        && self.settings.flicker_mode != mode
                                    {
                                        self.settings.flicker_mode = mode;
                                        self.flicker_filter.reset();
                                    }
                                }
                            });
                        ui.add_space(8.0);

                        ui.checkbox(
                            &mut self.settings.auto_levels,
                            "自动动态范围增强 (推荐)",
                        )
                        .on_hover_text("自动拉伸10/12/16位红外传感器亮度范围，防止画面过暗");

                        ui.add_space(6.0);
                        ui.add(
                            egui::Slider::new(&mut self.settings.brightness, -0.4..=0.4)
                                .text("亮度"),
                        );
                        ui.add(
                            egui::Slider::new(&mut self.settings.contrast, 0.4..=2.5)
                                .text("对比度"),
                        );
                        ui.add(
                            egui::Slider::new(&mut self.settings.gamma, 0.4..=2.5)
                                .text("伽马"),
                        );
                        ui.add(
                            egui::Slider::new(&mut self.settings.sharpen, 0.0..=1.8)
                                .text("锐化"),
                        );

                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut self.settings.mirror_h, "水平镜像");
                            ui.checkbox(&mut self.settings.flip_v, "垂直翻转");
                        });

                        ui.add_space(4.0);
                        ui.checkbox(
                            &mut self.settings.save_raw16_too,
                            "拍照同时保存原始16位图",
                        )
                        .on_hover_text("当红外传感器输出 L16/D16 时额外保存未压缩动态范围的16位灰度 PNG");

                        ui.add_space(8.0);
                        if ui.button("一键恢复默认画质").clicked() {
                            self.settings = ImageSettings::default();
                        }

                        ui.add_space(14.0);
                        ui.separator();
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("硬件加速状态")
                                .strong()
                                .size(13.5)
                                .color(Color32::from_rgb(165, 200, 255)),
                        );
                        ui.add_space(4.0);

                        Frame::none()
                            .fill(Color32::from_rgb(16, 18, 24))
                            .rounding(Rounding::same(6.0))
                            .inner_margin(Margin::same(10.0))
                            .show(ui, |ui| {
                                ui.style_mut().spacing.item_spacing.y = 4.0;
                                ui.label(
                                    RichText::new(format!("显卡: {}", self.engine.adapter_name))
                                        .size(12.0)
                                        .color(Color32::from_rgb(200, 210, 225)),
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "采集通道: {}",
                                        if stats.zero_copy_gpu {
                                            "DXGI GPU 零拷贝"
                                        } else {
                                            "动态纹理直传 + HLSL GPU"
                                        }
                                    ))
                                    .size(12.0)
                                    .color(Color32::from_rgb(110, 230, 175)),
                                );
                                ui.label(
                                    RichText::new(format!("传感器格式: {}", self.last_pixel_format.label()))
                                        .size(12.0)
                                        .color(Color32::from_rgb(190, 200, 215)),
                                );
                                ui.label(
                                    RichText::new(format!("录像编码: {rec_mode_label}"))
                                        .size(12.0)
                                        .color(Color32::from_rgb(190, 200, 215)),
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "帧统计: 保留 {} / 滤除闪烁 {} 帧",
                                        self.flicker_filter.kept_count,
                                        self.flicker_filter.skipped_count
                                    ))
                                    .size(12.0)
                                    .color(Color32::from_rgb(160, 170, 190)),
                                );
                            });

                        ui.add_space(10.0);
                        ui.label(
                            RichText::new("快捷键: 空格=拍照  R=录像  P=暂停  M=镜像")
                                .size(11.5)
                                .color(Color32::from_rgb(130, 140, 160)),
                        );
                    });
            }

            // === CENTER CAMERA PREVIEW ===
            egui::CentralPanel::default()
                .frame(
                    Frame::none()
                        .fill(Color32::from_rgb(11, 13, 17))
                        .inner_margin(Margin::same(10.0)),
                )
                .show(ctx, |ui| {
                    let avail = ui.available_size();

                    if let Some(ref err) = stats.error {
                        ui.centered_and_justified(|ui| {
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new("无法打开摄像头")
                                        .size(20.0)
                                        .strong()
                                        .color(Color32::from_rgb(245, 110, 110)),
                                );
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(err)
                                        .size(13.0)
                                        .color(Color32::from_rgb(200, 205, 215)),
                                );
                                ui.add_space(10.0);
                                ui.label(
                                    RichText::new("提示：请确认未锁屏/未被 Windows Hello 占用，且系统设置中已允许桌面应用访问相机。")
                                        .size(12.5)
                                        .color(Color32::from_rgb(145, 155, 175)),
                                );
                            });
                        });
                    } else if has_frame && frame_w > 0 && frame_h > 0 {
                        let aspect = frame_w as f32 / frame_h as f32;
                        let draw_size = if avail.x / avail.y.max(1.0) > aspect {
                            Vec2::new(avail.y * aspect, avail.y)
                        } else {
                            Vec2::new(avail.x, avail.x / aspect)
                        };

                        let (rect, _resp) = ui.allocate_exact_size(avail, Sense::hover());
                        let img_rect = egui::Rect::from_center_size(rect.center(), draw_size);

                        ui.painter().image(
                            CAMERA_PREVIEW_TEXTURE_ID,
                            img_rect,
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            Color32::WHITE,
                        );

                        // Subtle frame border (red when recording)
                        let border_color = if is_recording {
                            Color32::from_rgb(235, 58, 65)
                        } else {
                            Color32::from_rgb(42, 48, 62)
                        };
                        ui.painter().rect_stroke(
                            img_rect,
                            Rounding::same(4.0),
                            Stroke::new(if is_recording { 2.5_f32 } else { 1.0_f32 }, border_color),
                        );

                        // Camera shutter flash effect
                        if shutter_active {
                            ui.painter().rect_filled(
                                img_rect,
                                Rounding::same(4.0),
                                Color32::from_rgba_unmultiplied(255, 255, 255, 120),
                            );
                        }

                        // REC overlay pill in top-left of preview
                        if is_recording {
                            let blink = ((rec_elapsed * 2.0) as u32) % 2 == 0;
                            let rec_pos = img_rect.left_top() + Vec2::new(14.0, 14.0);
                            egui::Area::new(egui::Id::new("rec_overlay"))
                                .fixed_pos(rec_pos)
                                .interactable(false)
                                .show(ctx, |ui| {
                                    Frame::none()
                                        .fill(Color32::from_rgba_unmultiplied(20, 10, 12, 210))
                                        .rounding(Rounding::same(14.0))
                                        .inner_margin(Margin::symmetric(10.0, 5.0))
                                        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(220, 55, 65)))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                let dot_col = if blink {
                                                    Color32::from_rgb(255, 65, 70)
                                                } else {
                                                    Color32::from_rgb(130, 30, 35)
                                                };
                                                let (r, _) =
                                                    ui.allocate_exact_size(Vec2::splat(9.0), Sense::hover());
                                                ui.painter().circle_filled(r.center(), 4.5, dot_col);
                                                ui.label(
                                                    RichText::new(format!(
                                                        "REC {} · {} 帧",
                                                        format_duration(rec_elapsed),
                                                        rec_frames
                                                    ))
                                                    .strong()
                                                    .size(12.5)
                                                    .color(Color32::WHITE),
                                                );
                                            });
                                        });
                                });
                        }

                        if self.paused {
                            let p_pos = img_rect.right_top() + Vec2::new(-100.0, 14.0);
                            egui::Area::new(egui::Id::new("pause_overlay"))
                                .fixed_pos(p_pos)
                                .interactable(false)
                                .show(ctx, |ui| {
                                    pill(
                                        ui,
                                        "画面已暂停",
                                        Color32::from_rgba_unmultiplied(165, 105, 20, 220),
                                        Color32::WHITE,
                                    );
                                });
                        }
                    } else {
                        ui.centered_and_justified(|ui| {
                            ui.label(
                                RichText::new("正在初始化 Windows Hello 红外摄像头...")
                                    .size(16.0)
                                    .color(Color32::from_rgb(160, 175, 200)),
                            );
                        });
                    }
                });

            // === FLOATING TOAST ===
            if let Some(ref toast) = self.toast {
                egui::Area::new(egui::Id::new("toast_area"))
                    .anchor(egui::Align2::CENTER_TOP, Vec2::new(0.0, 56.0))
                    .interactable(false)
                    .show(ctx, |ui| {
                        let (bg, border, fg) = if toast.is_error {
                            (
                                Color32::from_rgba_unmultiplied(85, 22, 26, 238),
                                Color32::from_rgb(235, 85, 90),
                                Color32::from_rgb(255, 220, 220),
                            )
                        } else {
                            (
                                Color32::from_rgba_unmultiplied(20, 48, 38, 238),
                                Color32::from_rgb(72, 200, 140),
                                Color32::from_rgb(225, 255, 240),
                            )
                        };
                        Frame::none()
                            .fill(bg)
                            .rounding(Rounding::same(8.0))
                            .inner_margin(Margin::symmetric(14.0, 8.0))
                            .stroke(Stroke::new(1.0_f32, border))
                            .show(ui, |ui| {
                                ui.label(RichText::new(&toast.message).size(13.5).color(fg));
                            });
                    });
            }
        });

        self.egui_state
            .handle_platform_output(&self.window, full_output.platform_output);

        let primitives = self
            .egui_ctx
            .tessellate(full_output.shapes, full_output.pixels_per_point);

        if let Err(e) = self.engine.update_egui_textures(&full_output.textures_delta) {
            eprintln!("update_egui_textures error: {e:#}");
        }
        if let Err(e) = self
            .engine
            .render_egui_and_present(&primitives, full_output.pixels_per_point)
        {
            eprintln!("render_egui_and_present error: {e:#}");
        }

        // Handle deferred UI actions
        if action_refresh {
            self.refresh_cameras_and_start();
        }
        if let Some(idx) = action_switch_camera {
            self.selected_camera = idx;
            self.load_formats_for_selected_camera();
            self.start_selected_camera();
        }
        if let Some(idx) = action_switch_format {
            self.selected_format = idx;
            self.start_selected_camera();
        }
        if action_photo {
            self.take_photo();
        }
        if action_toggle_rec {
            self.toggle_recording();
        }
        if action_open_dir {
            open_folder_in_explorer(&self.output_dir);
        }
    }
}

fn pill(ui: &mut egui::Ui, text: &str, bg: Color32, fg: Color32) {
    Frame::none()
        .fill(bg)
        .rounding(Rounding::same(12.0))
        .inner_margin(Margin::symmetric(9.0, 3.0))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(12.0).color(fg));
        });
}

fn format_duration(secs: f32) -> String {
    let total = secs as u32;
    format!("{:02}:{:02}", total / 60, total % 60)
}

fn shorten_gpu_name(name: &str) -> String {
    name.replace("NVIDIA GeForce ", "")
        .replace(" Laptop GPU", "")
        .replace("Intel(R) ", "Intel ")
        .replace("AMD Radeon(TM) ", "Radeon ")
}

fn configure_chinese_fonts_and_style(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let font_candidates = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
    ];
    for path in font_candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("cn_ui".into(), Arc::new(FontData::from_owned(bytes)));
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, "cn_ui".into());
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .push("cn_ui".into());
            break;
        }
    }
    ctx.set_fonts(fonts);

    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = Color32::from_rgb(20, 22, 28);
    visuals.panel_fill = Color32::from_rgb(20, 22, 28);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(36, 40, 52);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(48, 54, 70);
    visuals.widgets.active.bg_fill = Color32::from_rgb(56, 114, 230);
    ctx.set_visuals(visuals);
}

struct AppHandler {
    state: Option<RunningState>,
}

impl ApplicationHandler for AppHandler {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.state.is_none() {
            let attrs = Window::default_attributes()
                .with_title("Windows Hello 红外相机 Studio (Rust + Direct3D 11 硬件加速)")
                .with_inner_size(LogicalSize::new(1180.0, 740.0))
                .with_min_inner_size(LogicalSize::new(820.0, 520.0));
            match event_loop.create_window(attrs) {
                Ok(win) => {
                    let window = Arc::new(win);
                    match RunningState::new(window) {
                        Ok(s) => self.state = Some(s),
                        Err(e) => {
                            eprintln!("Failed to initialize app: {e:#}");
                            event_loop.exit();
                        }
                    }
                }
                Err(e) => {
                    eprintln!("Failed to create window: {e:#}");
                    event_loop.exit();
                }
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(ref mut app) = self.state else {
            return;
        };

        let resp = app.egui_state.on_window_event(&app.window, &event);

        match event {
            WindowEvent::CloseRequested => {
                app.stop_recording_if_active();
                if let Some(mut s) = app.session.take() {
                    s.stop();
                }
                event_loop.exit();
            }
            WindowEvent::Resized(new_size) => {
                if new_size.width > 0 && new_size.height > 0 {
                    let _ = app.engine.resize(new_size.width, new_size.height);
                }
            }
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        physical_key: PhysicalKey::Code(code),
                        state: ElementState::Pressed,
                        repeat: false,
                        ..
                    },
                ..
            } if !resp.consumed => match code {
                KeyCode::Space | KeyCode::F2 => app.take_photo(),
                KeyCode::KeyR => app.toggle_recording(),
                KeyCode::KeyP => app.paused = !app.paused,
                KeyCode::KeyM => app.settings.mirror_h = !app.settings.mirror_h,
                _ => {}
            },
            WindowEvent::RedrawRequested => {
                app.update_and_render();
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(ref app) = self.state {
            app.window.request_redraw();
            // Cap steady redraw pacing to ~60Hz for low GPU/battery usage while staying instant on input
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + Duration::from_millis(16),
            ));
        }
    }
}

pub fn run_gui() -> Result<()> {
    let event_loop = EventLoop::new().context("EventLoop::new failed")?;
    event_loop.set_control_flow(ControlFlow::WaitUntil(
        Instant::now() + Duration::from_millis(16),
    ));
    let mut handler = AppHandler { state: None };
    event_loop.run_app(&mut handler)?;
    Ok(())
}
