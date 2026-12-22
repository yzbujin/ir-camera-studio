#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod camera;
mod d3d11;
mod flicker;
mod recorder;
mod snapshot;

use anyhow::{Context, Result};
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--self-test") {
        // Attach to parent console if built with windows_subsystem = "windows"
        #[cfg(not(debug_assertions))]
        unsafe {
            use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
        if let Err(e) = run_self_test() {
            eprintln!("[SELF-TEST FAILED] {e:#}");
            std::process::exit(1);
        }
        return;
    }

    let _mf = match camera::MediaFoundationGuard::init() {
        Ok(g) => g,
        Err(e) => {
            show_error_dialog(&format!("初始化 Media Foundation 失败：\n{e:#}"));
            return;
        }
    };

    if let Err(e) = app::run_gui() {
        show_error_dialog(&format!("程序运行出错：\n{e:#}"));
    }
}

fn show_error_dialog(msg: &str) {
    use windows::core::HSTRING;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    unsafe {
        let title = HSTRING::from("红外相机 Studio");
        let text = HSTRING::from(msg);
        let _ = MessageBoxW(None, &text, &title, MB_OK | MB_ICONERROR);
    }
}

/// End-to-end hardware verification against the real Windows Hello IR camera:
/// 1. Media Foundation + D3D11 + IMFDXGIDeviceManager + HLSL shader init
/// 2. Camera & format enumeration (KSCATEGORY_SENSOR_CAMERA + VIDEO_CAMERA)
/// 3. Live IR capture -> GPU HLSL processing -> PNG snapshot
/// 4. 2-second Hardware H.264 MP4 recording -> Finalize & verify file size
fn run_self_test() -> Result<()> {
    println!("=== IR Camera Rust Hardware Self-Test ===");
    let _mf = camera::MediaFoundationGuard::init()?;
    let mut engine = d3d11::D3D11Engine::new(None, 640, 480)?;
    println!("[OK] D3D11 GPU Adapter: {}", engine.adapter_name);
    println!(
        "[OK] IMFDXGIDeviceManager: {}",
        if engine.dxgi_manager.is_some() {
            "Ready"
        } else {
            "Unavailable"
        }
    );

    let cameras = camera::enumerate_cameras();
    println!("[OK] Found {} camera(s):", cameras.len());
    for (i, c) in cameras.iter().enumerate() {
        println!("  [{i}] {} | link={}", c.display_label(), c.symbolic_link);
    }
    anyhow::ensure!(!cameras.is_empty(), "No cameras found");

    let cam = cameras[0].clone();
    let formats = camera::enumerate_formats(&cam)?;
    println!("[OK] Camera '{}' formats ({}):", cam.name, formats.len());
    for (i, f) in formats.iter().take(12).enumerate() {
        println!("  [{i}] {}", f.display_label());
    }
    let best_idx = camera::pick_best_format_index(&formats, cam.is_sensor_ir);
    let chosen = formats.get(best_idx).cloned();
    if let Some(ref f) = chosen {
        println!("[OK] Selected format: {}", f.display_label());
    }

    let slot = camera::SharedFrameSlot::new();
    let mut session =
        camera::CameraSession::start(cam.clone(), chosen.clone(), engine.dxgi_manager.clone(), slot.clone());

    let out_dir = std::env::temp_dir().join("ir_camera_rs_selftest");
    std::fs::create_dir_all(&out_dir)?;
    let photo_path = out_dir.join("test_ir_snapshot.png");
    let video_path = out_dir.join("test_ir_recording.mp4");
    let _ = std::fs::remove_file(&photo_path);
    let _ = std::fs::remove_file(&video_path);

    let deadline = Instant::now() + Duration::from_secs(6);
    let mut recorder: Option<recorder::VideoRecorder> = None;
    let mut saved_photo = false;
    let mut processed_frames = 0u32;
    let mut rec_start: Option<Instant> = None;
    let mut flicker_filter = flicker::AntiFlickerFilter::new();
    let mut luma_log: Vec<String> = Vec::new();

    while Instant::now() < deadline {
        let pending = slot.drain_pending();
        if !pending.is_empty() {
            for frame in pending {
                let (mean_luma, lo, hi) = engine.probe_frame_luma(&frame)?;
                let keep = flicker_filter.should_keep(
                    flicker::FlickerMode::SmartAuto,
                    cam.is_sensor_ir,
                    frame.frame_seq,
                    mean_luma,
                );
                if luma_log.len() < 16 {
                    luma_log.push(format!(
                        "#{}({:.3}:{})",
                        frame.frame_seq,
                        mean_luma,
                        if keep { "K" } else { "S" }
                    ));
                }
                if !keep {
                    continue;
                }
                engine.upload_frame(&frame)?;
                let params = d3d11::IrShaderParams {
                    pixel_format: frame.format.shader_id(),
                    color_mode: 0,
                    flags: 1,
                    tex_width: frame.width as f32,
                    tex_height: frame.height as f32,
                    range_min: lo,
                    range_max: hi,
                    brightness: 0.0,
                    contrast: 1.0,
                    gamma: 1.0,
                    sharpen: 0.0,
                    _pad0: 0.0,
                };
                engine.run_ir_shader(&params)?;
                processed_frames += 1;

                if !saved_photo && processed_frames >= 3 {
                    let (w, h, bgra) = engine.readback_processed_bgra()?;
                    snapshot::save_bgra8_png(&photo_path, w, h, &bgra)?;
                    let sz = std::fs::metadata(&photo_path)?.len();
                    println!(
                        "[OK] Saved GPU-processed PNG: {} ({w}x{h}, {sz} bytes)",
                        photo_path.display()
                    );
                    saved_photo = true;

                    let fps = chosen.as_ref().map(|f| f.fps()).unwrap_or(30.0);
                    let rec = recorder::VideoRecorder::start(
                        video_path.clone(),
                        w,
                        h,
                        fps,
                        &engine.device,
                        &engine.ctx,
                        engine.dxgi_manager.as_ref(),
                    )?;
                    println!("[OK] Started VideoRecorder: mode='{}'", rec.mode_label);
                    recorder = Some(rec);
                    rec_start = Some(Instant::now());
                }

                if let Some(ref mut rec) = recorder {
                    if rec.needs_cpu_bgra() {
                        let (w, h, bgra) = engine.readback_processed_bgra()?;
                        rec.write_cpu_bgra(&bgra, w, h)?;
                    } else if let Some(ref ptex) = engine.processed_tex {
                        rec.write_gpu_frame(&engine.ctx, ptex)?;
                    }
                }
            }

            if let Some(rs) = rec_start {
                if rs.elapsed() >= Duration::from_secs(2) && processed_frames >= 12 {
                    break;
                }
            }
        } else {
            let st = slot.get_stats();
            if let Some(err) = st.error {
                anyhow::bail!("Capture thread error: {err}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    session.stop();

    println!("[OK] Flicker trace (first 16 frames): {}", luma_log.join(" "));
    println!(
        "[OK] Anti-flicker stats: detected={}, kept={}, skipped={}",
        flicker_filter.flicker_detected, flicker_filter.kept_count, flicker_filter.skipped_count
    );

    let st = slot.get_stats();
    println!(
        "[OK] Capture stats: frames={}, fps={:.1}, zero_copy_gpu={}, format={} ({}x{})",
        st.frame_count, st.fps, st.zero_copy_gpu, st.active_format, st.width, st.height
    );
    anyhow::ensure!(saved_photo, "Never captured enough frames to save snapshot");

    let rec = recorder.context("Recorder never started")?;
    let (vpath, vframes, vdur) = rec.finish()?;
    let vsz = std::fs::metadata(&vpath)?.len();
    println!(
        "[OK] Finalized MP4: {} ({vframes} frames, {vdur:.2}s, {vsz} bytes)",
        vpath.display()
    );
    anyhow::ensure!(vframes >= 10 && vsz > 4096, "Recorded MP4 appears invalid/too small");
    println!("=== ALL SELF-TESTS PASSED ===");
    Ok(())
}
