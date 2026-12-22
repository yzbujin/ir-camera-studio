use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::Instant;
use windows::core::{HSTRING, Interface};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFAttributes, IMFDXGIDeviceManager, IMFSinkWriter, MFCreateAttributes,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateSinkWriterFromURL, MFMediaType_Video, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoFormat_RGB32, MFVideoInterlace_Progressive, MF_LOW_LATENCY, MF_MT_AVG_BITRATE,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SINK_WRITER_D3D_MANAGER, eAVEncH264VProfile_Main,
};

const NV12_RING_SIZE: usize = 4;

struct GpuNv12Converter {
    video_ctx: ID3D11VideoContext,
    processor: ID3D11VideoProcessor,
    input_tex: ID3D11Texture2D,
    input_view: ID3D11VideoProcessorInputView,
    nv12_ring: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    ring_idx: usize,
    width: u32,
    height: u32,
}

impl GpuNv12Converter {
    fn new(device: &ID3D11Device, ctx: &ID3D11DeviceContext, width: u32, height: u32) -> Result<Self> {
        unsafe {
            let video_device: ID3D11VideoDevice = device
                .cast()
                .context("ID3D11Device does not expose ID3D11VideoDevice")?;
            let video_ctx: ID3D11VideoContext = ctx
                .cast()
                .context("ID3D11DeviceContext does not expose ID3D11VideoContext")?;

            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputWidth: width,
                InputHeight: height,
                OutputWidth: width,
                OutputHeight: height,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
                ..Default::default()
            };

            let enumerator: ID3D11VideoProcessorEnumerator =
                video_device.CreateVideoProcessorEnumerator(&content_desc)?;
            let processor = video_device.CreateVideoProcessor(&enumerator, 0)?;

            let in_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let mut input_tex: Option<ID3D11Texture2D> = None;
            device.CreateTexture2D(&in_desc, None, Some(&mut input_tex))?;
            let input_tex = input_tex.context("CreateTexture2D input_tex failed")?;

            let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut input_view: Option<ID3D11VideoProcessorInputView> = None;
            video_device.CreateVideoProcessorInputView(
                &input_tex,
                &enumerator,
                &in_view_desc,
                Some(&mut input_view),
            )?;
            let input_view = input_view.context("CreateVideoProcessorInputView failed")?;

            let nv12_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };

            let mut nv12_ring = Vec::with_capacity(NV12_RING_SIZE);
            for _ in 0..NV12_RING_SIZE {
                let mut nv12_tex: Option<ID3D11Texture2D> = None;
                device.CreateTexture2D(&nv12_desc, None, Some(&mut nv12_tex))?;
                let nv12_tex = nv12_tex.context("CreateTexture2D nv12_tex failed")?;

                let mut output_view: Option<ID3D11VideoProcessorOutputView> = None;
                video_device.CreateVideoProcessorOutputView(
                    &nv12_tex,
                    &enumerator,
                    &out_view_desc,
                    Some(&mut output_view),
                )?;
                let output_view = output_view.context("CreateVideoProcessorOutputView failed")?;
                nv12_ring.push((nv12_tex, output_view));
            }

            Ok(Self {
                video_ctx,
                processor,
                input_tex,
                input_view,
                nv12_ring,
                ring_idx: 0,
                width,
                height,
            })
        }
    }

    fn convert(&mut self, ctx: &ID3D11DeviceContext, src_bgra: &ID3D11Texture2D) -> Result<ID3D11Texture2D> {
        let idx = self.ring_idx;
        self.ring_idx = (self.ring_idx + 1) % self.nv12_ring.len();
        let (ref nv12_tex, ref output_view) = self.nv12_ring[idx];

        unsafe {
            let src_box = windows::Win32::Graphics::Direct3D11::D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: self.width,
                bottom: self.height,
                back: 1,
            };
            ctx.CopySubresourceRegion(&self.input_tex, 0, 0, 0, 0, src_bgra, 0, Some(&src_box));
            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(self.input_view.clone())),
                ..Default::default()
            }];
            let res = self
                .video_ctx
                .VideoProcessorBlt(&self.processor, output_view, 0, &streams);
            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
            res.context("VideoProcessorBlt BGRA->NV12 failed")?;
            Ok(nv12_tex.clone())
        }
    }
}

enum RecorderMode {
    /// True GPU-to-GPU pipeline: D3D11VideoProcessor (BGRA->NV12) -> DXGI Surface -> HW H.264 MFT
    GpuZeroCopyNv12(GpuNv12Converter),
    /// Fallback pipeline: CPU BGRA staging read -> RGB32 SinkWriter (still uses HW H.264 MFT when available)
    Rgb32Fallback,
}

pub struct VideoRecorder {
    writer: IMFSinkWriter,
    stream_index: u32,
    mode: RecorderMode,
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub mode_label: &'static str,
    start_time: Instant,
    last_pts_100ns: i64,
    frame_duration_100ns: i64,
    pub frame_count: u64,
}

fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

fn create_sink_writer(
    path: &Path,
    width: u32,
    height: u32,
    fps_num: u32,
    fps_den: u32,
    dxgi_manager: Option<&IMFDXGIDeviceManager>,
    input_nv12: bool,
    enable_hw: bool,
) -> Result<(IMFSinkWriter, u32)> {
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 4)?;
        let attrs = attrs.context("MFCreateAttributes failed")?;
        let _ = attrs.SetUINT32(
            &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
            if enable_hw { 1 } else { 0 },
        );
        let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        if let Some(mgr) = dxgi_manager {
            let _ = attrs.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, mgr);
        }

        let url = HSTRING::from(path.as_os_str());
        let writer = MFCreateSinkWriterFromURL(&url, None, Some(&attrs))
            .context("MFCreateSinkWriterFromURL failed")?;

        // Configure H.264 output stream
        let out_mt = MFCreateMediaType()?;
        out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        out_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        let fps = (fps_num as f32 / fps_den.max(1) as f32).clamp(10.0, 120.0);
        let bitrate = ((width as f64 * height as f64 * fps as f64 * 0.25) as u32)
            .clamp(2_500_000, 18_000_000);
        out_mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        out_mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        out_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))?;
        out_mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps_num.max(1), fps_den.max(1)))?;
        out_mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
        let _ = out_mt.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32);

        let stream_index = writer
            .AddStream(&out_mt)
            .context("IMFSinkWriter::AddStream H264 failed")?;

        // Configure input stream
        let in_mt = MFCreateMediaType()?;
        in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        if input_nv12 {
            in_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        } else {
            in_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            // Positive stride = top-down image
            in_mt.SetUINT32(&MF_MT_DEFAULT_STRIDE, width * 4)?;
        }
        in_mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        in_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))?;
        in_mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps_num.max(1), fps_den.max(1)))?;
        in_mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;

        writer
            .SetInputMediaType(stream_index, &in_mt, None)
            .context("IMFSinkWriter::SetInputMediaType failed")?;
        writer
            .BeginWriting()
            .context("IMFSinkWriter::BeginWriting failed")?;

        Ok((writer, stream_index))
    }
}

impl VideoRecorder {
    pub fn start(
        path: PathBuf,
        raw_width: u32,
        raw_height: u32,
        fps: f32,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        dxgi_manager: Option<&IMFDXGIDeviceManager>,
    ) -> Result<Self> {
        let width = (raw_width & !1).max(16);
        let height = (raw_height & !1).max(16);
        let fps_num = (fps.round() as u32).clamp(5, 60);
        let fps_den = 1u32;
        let frame_duration_100ns = 10_000_000i64 / (fps_num as i64);

        // Attempt 1: Full GPU-to-GPU Zero-Copy NV12 + Hardware H.264 MFT (NVENC / Intel QSV)
        if let Some(mgr) = dxgi_manager {
            if let Ok(conv) = GpuNv12Converter::new(device, ctx, width, height) {
                if let Ok((writer, stream_index)) =
                    create_sink_writer(&path, width, height, fps_num, fps_den, Some(mgr), true, true)
                {
                    return Ok(Self {
                        writer,
                        stream_index,
                        mode: RecorderMode::GpuZeroCopyNv12(conv),
                        path,
                        width,
                        height,
                        mode_label: "GPU 零拷贝 NV12 + 硬件 H.264",
                        start_time: Instant::now(),
                        last_pts_100ns: -1,
                        frame_duration_100ns,
                        frame_count: 0,
                    });
                }
            }
        }

        // Attempt 2: RGB32 input with Hardware H.264 MFT enabled
        if let Ok((writer, stream_index)) =
            create_sink_writer(&path, width, height, fps_num, fps_den, None, false, true)
        {
            return Ok(Self {
                writer,
                stream_index,
                mode: RecorderMode::Rgb32Fallback,
                path,
                width,
                height,
                mode_label: "硬件 H.264 编码",
                start_time: Instant::now(),
                last_pts_100ns: -1,
                frame_duration_100ns,
                frame_count: 0,
            });
        }

        // Attempt 3: Software H.264 fallback (guaranteed compatibility)
        let (writer, stream_index) =
            create_sink_writer(&path, width, height, fps_num, fps_den, None, false, false)
                .context("All H.264 recorder initialization paths failed")?;

        Ok(Self {
            writer,
            stream_index,
            mode: RecorderMode::Rgb32Fallback,
            path,
            width,
            height,
            mode_label: "软件 H.264 编码",
            start_time: Instant::now(),
            last_pts_100ns: -1,
            frame_duration_100ns,
            frame_count: 0,
        })
    }

    pub fn needs_cpu_bgra(&self) -> bool {
        matches!(self.mode, RecorderMode::Rgb32Fallback)
    }

    pub fn elapsed_secs(&self) -> f32 {
        self.start_time.elapsed().as_secs_f32()
    }

    fn next_pts_100ns(&mut self) -> i64 {
        let mut pts = (self.start_time.elapsed().as_nanos() / 100) as i64;
        if self.last_pts_100ns >= 0 && pts <= self.last_pts_100ns {
            pts = self.last_pts_100ns + 10_000; // +1ms monotonic guard
        }
        self.last_pts_100ns = pts;
        pts
    }

    /// Writes a GPU-resident BGRA8 texture directly into the GPU NV12 -> Hardware H.264 encoder!
    pub fn write_gpu_frame(&mut self, ctx: &ID3D11DeviceContext, src_bgra: &ID3D11Texture2D) -> Result<()> {
        let pts = self.next_pts_100ns();
        let dur = self.frame_duration_100ns;
        let RecorderMode::GpuZeroCopyNv12(ref mut conv) = self.mode else {
            anyhow::bail!("write_gpu_frame called in non-GPU recorder mode");
        };

        let nv12_tex = conv.convert(ctx, src_bgra)?;
        unsafe {
            ctx.Flush();
            let buffer = MFCreateDXGISurfaceBuffer(
                &ID3D11Texture2D::IID,
                &nv12_tex,
                0,
                false,
            )
            .context("MFCreateDXGISurfaceBuffer failed")?;
            // Hardware H.264 MFTs require CurrentLength to match the contiguous NV12 2D size
            if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
                if let Ok(len) = buf2d.GetContiguousLength() {
                    let _ = buffer.SetCurrentLength(len);
                }
            }
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration(dur)?;
            self.writer
                .WriteSample(self.stream_index, &sample)
                .context("IMFSinkWriter::WriteSample (GPU) failed")?;
        }
        self.frame_count += 1;
        Ok(())
    }

    /// Writes a top-down BGRA8 CPU buffer (fallback mode).
    pub fn write_cpu_bgra(&mut self, bgra: &[u8], src_width: u32, src_height: u32) -> Result<()> {
        let pts = self.next_pts_100ns();
        let dur = self.frame_duration_100ns;
        let w = self.width as usize;
        let h = self.height as usize;
        let dst_stride = w * 4;
        let src_stride = (src_width as usize) * 4;
        let copy_h = h.min(src_height as usize);
        let copy_row = dst_stride.min(src_stride);
        let total_bytes = (dst_stride * h) as u32;

        unsafe {
            let buffer = MFCreateMemoryBuffer(total_bytes)?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            for y in 0..copy_h {
                let s_off = y * src_stride;
                let d_off = y * dst_stride;
                if s_off + copy_row <= bgra.len() {
                    std::ptr::copy_nonoverlapping(
                        bgra.as_ptr().add(s_off),
                        ptr.add(d_off),
                        copy_row,
                    );
                }
            }
            buffer.Unlock()?;
            buffer.SetCurrentLength(total_bytes)?;

            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration(dur)?;
            self.writer
                .WriteSample(self.stream_index, &sample)
                .context("IMFSinkWriter::WriteSample (RGB32) failed")?;
        }
        self.frame_count += 1;
        Ok(())
    }

    pub fn finish(self) -> Result<(PathBuf, u64, f32)> {
        let dur = self.elapsed_secs();
        let frames = self.frame_count;
        let path = self.path.clone();
        unsafe {
            self.writer
                .Finalize()
                .context("IMFSinkWriter::Finalize failed")?;
        }
        Ok((path, frames, dur))
    }
}
