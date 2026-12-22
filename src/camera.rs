use anyhow::{Context, Result};
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;
use windows::core::{GUID, HSTRING, Interface, PWSTR};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMF2DBuffer, IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaSource,
    IMFSample, IMFSourceReader, MFCreateAttributes, MFCreateDeviceSource,
    MFCreateMediaType, MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources, MFShutdown,
    MFStartup, MFVideoFormat_ARGB32, MFVideoFormat_D16, MFVideoFormat_L16, MFVideoFormat_L8,
    MFVideoFormat_MJPG, MFVideoFormat_NV12, MFVideoFormat_RGB32, MFVideoFormat_YUY2,
    MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_CATEGORY,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_LOW_LATENCY,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SOURCE_READER_D3D_MANAGER,
    MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION, MFMediaType_Video, MFSTARTUP_FULL,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED,
};

/// KSCATEGORY_SENSOR_CAMERA = {24E552D7-6523-47F7-A647-D3465BF1F5CA} (Windows Hello IR / Depth)
pub const KSCATEGORY_SENSOR_CAMERA: GUID =
    GUID::from_u128(0x24E552D7_6523_47F7_A647_D3465BF1F5CA);

/// KSCATEGORY_VIDEO_CAMERA = {E5323777-F976-4F5B-9B55-B94699C46E44} (Standard RGB Webcams)
pub const KSCATEGORY_VIDEO_CAMERA: GUID =
    GUID::from_u128(0xE5323777_F976_4F5B_9B55_B94699C46E44);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    L8,    // 0 in HLSL
    L16,   // 1 in HLSL (L16 / D16)
    Nv12,  // 2 in HLSL
    Yuy2,  // 3 in HLSL
    Bgra8, // 4 in HLSL (RGB32 / ARGB32)
}

impl PixelFormat {
    pub fn shader_id(self) -> u32 {
        match self {
            PixelFormat::L8 => 0,
            PixelFormat::L16 => 1,
            PixelFormat::Nv12 => 2,
            PixelFormat::Yuy2 => 3,
            PixelFormat::Bgra8 => 4,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            PixelFormat::L8 => "L8 (8位红外灰度)",
            PixelFormat::L16 => "L16 (16位红外灰度)",
            PixelFormat::Nv12 => "NV12",
            PixelFormat::Yuy2 => "YUY2",
            PixelFormat::Bgra8 => "BGRA8",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CameraDeviceInfo {
    pub name: String,
    pub symbolic_link: String,
    pub category: GUID,
    pub is_sensor_ir: bool,
}

impl CameraDeviceInfo {
    pub fn display_label(&self) -> String {
        if self.is_sensor_ir {
            if self.name.eq_ignore_ascii_case("AvStream Media Device") {
                "[红外] Windows Hello 红外摄像头".into()
            } else {
                format!("[红外] {}", self.name)
            }
        } else {
            format!("[彩色] {}", self.name)
        }
    }
}

#[derive(Debug, Clone)]
pub struct CameraFormatInfo {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub subtype_name: String,
    pub pixel_format: Option<PixelFormat>,
    pub native_index: u32,
}

impl CameraFormatInfo {
    pub fn fps(&self) -> f32 {
        if self.fps_den == 0 {
            30.0
        } else {
            self.fps_num as f32 / self.fps_den as f32
        }
    }

    pub fn display_label(&self) -> String {
        format!(
            "{}×{} @ {:.0}fps ({})",
            self.width,
            self.height,
            self.fps(),
            self.subtype_name
        )
    }
}

/// Wrapper for COM objects sent from MTA capture thread to D3D11 render thread.
/// Safe because both threads use COINIT_MULTITHREADED and ID3D11Multithread protection is enabled.
pub struct SendGpuTexture {
    pub _sample: IMFSample,
    pub texture: ID3D11Texture2D,
    pub subresource: u32,
}
unsafe impl Send for SendGpuTexture {}

pub enum FramePayload {
    GpuZeroCopy(SendGpuTexture),
    CpuBuffer {
        data: Vec<u8>,
        stride: usize,
        /// Optional raw 16-bit copy for L16/D16 snapshot saving
        is_16bit: bool,
    },
}

pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub payload: FramePayload,
    pub estimated_min: Option<f32>,
    pub estimated_max: Option<f32>,
    pub mean_luma: Option<f32>,
    pub frame_seq: u64,
}

#[derive(Debug, Clone, Default)]
pub struct CaptureStats {
    pub fps: f32,
    pub frame_count: u64,
    pub zero_copy_gpu: bool,
    pub active_format: String,
    pub width: u32,
    pub height: u32,
    pub error: Option<String>,
}

pub struct SharedFrameSlot {
    pub queue: Mutex<VecDeque<CapturedFrame>>,
    pub stats: Mutex<CaptureStats>,
}

impl SharedFrameSlot {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(VecDeque::with_capacity(4)),
            stats: Mutex::new(CaptureStats::default()),
        })
    }

    pub fn drain_pending(&self) -> Vec<CapturedFrame> {
        self.queue
            .lock()
            .map(|mut q| q.drain(..).collect())
            .unwrap_or_default()
    }

    pub fn get_stats(&self) -> CaptureStats {
        self.stats
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }
}

/// RAII guard for Media Foundation global init/shutdown.
pub struct MediaFoundationGuard;

impl MediaFoundationGuard {
    pub fn init() -> Result<Self> {
        unsafe {
            // Use STA on the UI main thread so winit/OleInitialize works cleanly alongside Media Foundation;
            // the background capture thread initializes its own MTA apartment.
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup failed")?;
        }
        Ok(Self)
    }
}

impl Drop for MediaFoundationGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

fn guid_to_pixel_format(g: GUID) -> (Option<PixelFormat>, String) {
    if g == MFVideoFormat_L8 {
        (Some(PixelFormat::L8), "L8".into())
    } else if g == MFVideoFormat_L16 {
        (Some(PixelFormat::L16), "L16".into())
    } else if g == MFVideoFormat_D16 {
        (Some(PixelFormat::L16), "D16".into())
    } else if g == MFVideoFormat_NV12 {
        (Some(PixelFormat::Nv12), "NV12".into())
    } else if g == MFVideoFormat_YUY2 {
        (Some(PixelFormat::Yuy2), "YUY2".into())
    } else if g == MFVideoFormat_RGB32 {
        (Some(PixelFormat::Bgra8), "RGB32".into())
    } else if g == MFVideoFormat_ARGB32 {
        (Some(PixelFormat::Bgra8), "ARGB32".into())
    } else if g == MFVideoFormat_MJPG {
        (None, "MJPG".into())
    } else {
        // Decode FourCC if printable ASCII
        let b = g.data1.to_le_bytes();
        if b.iter().all(|c| c.is_ascii_graphic()) {
            let fcc = String::from_utf8_lossy(&b).to_string();
            // Handle common IR FourCCs like Y800 / GREY / Y16
            match fcc.as_str() {
                "Y800" | "GREY" | "Y8  " => (Some(PixelFormat::L8), fcc),
                "Y16 " => (Some(PixelFormat::L16), fcc),
                _ => (None, fcc),
            }
        } else {
            (None, format!("{:08X}", g.data1))
        }
    }
}

fn get_allocated_string(attr: &IMFAttributes, key: &GUID) -> Option<String> {
    unsafe {
        let mut ptr = PWSTR::null();
        let mut len = 0u32;
        if attr.GetAllocatedString(key, &mut ptr, &mut len).is_ok() && !ptr.is_null() {
            let s = ptr.to_string().ok();
            CoTaskMemFree(Some(ptr.0 as *const _));
            s
        } else {
            None
        }
    }
}

fn enum_category(category: GUID, is_sensor_ir: bool) -> Vec<CameraDeviceInfo> {
    let mut out = Vec::new();
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        if MFCreateAttributes(&mut attrs, 2).is_err() {
            return out;
        }
        let Some(attrs) = attrs else { return out };
        if attrs
            .SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
            .is_err()
        {
            return out;
        }
        if attrs
            .SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_CATEGORY,
                &category,
            )
            .is_err()
        {
            return out;
        }

        let mut devices_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        if MFEnumDeviceSources(&attrs, &mut devices_ptr, &mut count).is_err()
            || devices_ptr.is_null()
        {
            return out;
        }

        let slice = std::slice::from_raw_parts(devices_ptr, count as usize);
        for dev_opt in slice {
            if let Some(dev) = dev_opt {
                if let Ok(dev_attrs) = dev.cast::<IMFAttributes>() {
                    let name = get_allocated_string(&dev_attrs, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                        .unwrap_or_else(|| "Unknown Camera".into());
                    let symbolic_link = get_allocated_string(
                        &dev_attrs,
                        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                    )
                    .unwrap_or_default();

                    if !symbolic_link.is_empty() {
                        let lower = name.to_lowercase();
                        let looks_ir = is_sensor_ir
                            || lower.contains("ir ")
                            || lower.contains(" ir")
                            || lower.starts_with("ir")
                            || lower.contains("infrared");
                        out.push(CameraDeviceInfo {
                            name,
                            symbolic_link,
                            category,
                            is_sensor_ir: looks_ir,
                        });
                    }
                }
            }
        }

        // Release each IMFActivate COM ref before freeing the array
        for dev_opt in std::slice::from_raw_parts_mut(devices_ptr, count as usize) {
            let _ = dev_opt.take();
        }
        CoTaskMemFree(Some(devices_ptr as *const _));
    }
    out
}

/// Enumerates Windows Hello IR (KSCATEGORY_SENSOR_CAMERA) and standard RGB cameras,
/// deduplicating by symbolic link and sorting IR cameras first.
pub fn enumerate_cameras() -> Vec<CameraDeviceInfo> {
    let mut seen = HashSet::new();
    let mut all = Vec::new();

    // Query SENSOR_CAMERA first so Windows Hello IR devices appear at the top!
    for dev in enum_category(KSCATEGORY_SENSOR_CAMERA, true) {
        let key = dev.symbolic_link.to_lowercase();
        if seen.insert(key) {
            all.push(dev);
        }
    }
    for dev in enum_category(KSCATEGORY_VIDEO_CAMERA, false) {
        let key = dev.symbolic_link.to_lowercase();
        if seen.insert(key) {
            all.push(dev);
        }
    }

    // Ensure IR cameras sort first
    all.sort_by_key(|d| (!d.is_sensor_ir, d.name.clone()));
    all
}

fn create_media_source(dev: &CameraDeviceInfo) -> Result<IMFMediaSource> {
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 3).context("MFCreateAttributes failed")?;
        let attrs = attrs.context("null IMFAttributes")?;
        attrs.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?;
        attrs.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_CATEGORY,
            &dev.category,
        )?;
        let link = HSTRING::from(&dev.symbolic_link);
        attrs.SetString(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, &link)?;

        let source = MFCreateDeviceSource(&attrs).context("MFCreateDeviceSource failed")?;
        Ok(source)
    }
}

/// Enumerates all native video formats supported by a given camera.
pub fn enumerate_formats(dev: &CameraDeviceInfo) -> Result<Vec<CameraFormatInfo>> {
    let source = create_media_source(dev)?;
    let mut formats = Vec::new();
    let mut seen = HashSet::new();

    unsafe {
        let reader = MFCreateSourceReaderFromMediaSource(&source, None)
            .context("MFCreateSourceReaderFromMediaSource (probe) failed")?;

        let stream_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        for idx in 0..256u32 {
            let mt = match reader.GetNativeMediaType(stream_idx, idx) {
                Ok(mt) => mt,
                Err(_) => break,
            };

            let major = mt.GetGUID(&MF_MT_MAJOR_TYPE).unwrap_or_default();
            if major != MFMediaType_Video {
                continue;
            }
            let subtype = mt.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
            let frame_size = mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let width = (frame_size >> 32) as u32;
            let height = (frame_size & 0xFFFF_FFFF) as u32;
            if width == 0 || height == 0 {
                continue;
            }
            let frame_rate = mt.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or((30u64 << 32) | 1);
            let fps_num = (frame_rate >> 32) as u32;
            let fps_den = (frame_rate & 0xFFFF_FFFF) as u32;

            let (pixel_format, subtype_name) = guid_to_pixel_format(subtype);
            let dedup_key = (width, height, fps_num, fps_den, subtype_name.clone());
            if seen.insert(dedup_key) {
                formats.push(CameraFormatInfo {
                    width,
                    height,
                    fps_num,
                    fps_den,
                    subtype_name,
                    pixel_format,
                    native_index: idx,
                });
            }
        }

        drop(reader);
        let _ = source.Shutdown();
    }

    // Sort: prefer higher resolution & >=30fps & directly GPU-friendly formats
    formats.sort_by(|a, b| {
        let score = |f: &CameraFormatInfo| -> i64 {
            let direct = if f.pixel_format.is_some() { 1_000_000 } else { 0 };
            let fps_bonus = (f.fps().min(60.0) as i64) * 5_000;
            let pixels = (f.width as i64) * (f.height as i64);
            // Slight preference for native L16/L8/NV12 on IR cameras
            let fmt_bonus = match f.pixel_format {
                Some(PixelFormat::L8) | Some(PixelFormat::L16) => 200_000,
                Some(PixelFormat::Nv12) => 180_000,
                Some(PixelFormat::Yuy2) => 120_000,
                Some(PixelFormat::Bgra8) => 100_000,
                None => 0,
            };
            direct + fmt_bonus + fps_bonus + pixels
        };
        score(b).cmp(&score(a))
    });

    Ok(formats)
}

/// Picks the best default format index (for IR cameras, prefers high-fps native L8/L16/NV12).
pub fn pick_best_format_index(formats: &[CameraFormatInfo], is_ir: bool) -> usize {
    if formats.is_empty() {
        return 0;
    }
    if is_ir {
        // Prefer 640x480@30fps if available (like original app), or highest-scored native format
        if let Some(pos) = formats.iter().position(|f| {
            f.width == 640 && f.height == 480 && f.fps() >= 25.0 && f.pixel_format.is_some()
        }) {
            return pos;
        }
    }
    0
}

struct SendDxgiManager(IMFDXGIDeviceManager);
unsafe impl Send for SendDxgiManager {}

pub struct CameraSession {
    stop_flag: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl CameraSession {
    pub fn start(
        device: CameraDeviceInfo,
        format: Option<CameraFormatInfo>,
        dxgi_manager: Option<IMFDXGIDeviceManager>,
        slot: Arc<SharedFrameSlot>,
    ) -> Self {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = stop_flag.clone();
        let send_mgr = dxgi_manager.map(SendDxgiManager);

        let handle = thread::Builder::new()
            .name("ir-camera-capture".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                if let Err(err) = run_capture_loop(
                    &device,
                    format.as_ref(),
                    send_mgr.as_ref().map(|m| &m.0),
                    &stop_clone,
                    &slot,
                ) {
                    if let Ok(mut st) = slot.stats.lock() {
                        st.error = Some(format!("{err:#}"));
                    }
                }
                unsafe {
                    CoUninitialize();
                }
            })
            .expect("spawn capture thread");

        Self {
            stop_flag,
            join_handle: Some(handle),
        }
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.join_handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for CameraSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn build_reader(
    source: &IMFMediaSource,
    dxgi_manager: Option<&IMFDXGIDeviceManager>,
    need_decode: bool,
) -> Result<IMFSourceReader> {
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 5)?;
        let attrs = attrs.context("null reader attrs")?;
        let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
        let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        if let Some(mgr) = dxgi_manager {
            let _ = attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, mgr);
        }
        if need_decode {
            let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1);
            let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);
        }
        let reader = MFCreateSourceReaderFromMediaSource(source, Some(&attrs))
            .context("MFCreateSourceReaderFromMediaSource failed")?;
        Ok(reader)
    }
}

fn configure_reader_format(
    reader: &IMFSourceReader,
    desired: Option<&CameraFormatInfo>,
) -> Result<(u32, u32, PixelFormat, String, usize)> {
    unsafe {
        let stream_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

        if let Some(fmt) = desired {
            // Try setting the exact native media type first
            if let Ok(native_mt) = reader.GetNativeMediaType(stream_idx, fmt.native_index) {
                if fmt.pixel_format.is_some() {
                    let _ = reader.SetCurrentMediaType(stream_idx, None, &native_mt);
                } else {
                    // Compressed format (e.g. MJPG): select native stream resolution first, then ask for NV12 or RGB32 output
                    let _ = reader.SetCurrentMediaType(stream_idx, None, &native_mt);
                    for target_subtype in [MFVideoFormat_NV12, MFVideoFormat_RGB32] {
                        if let Ok(out_mt) = MFCreateMediaType() {
                            let _ = out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
                            let _ = out_mt.SetGUID(&MF_MT_SUBTYPE, &target_subtype);
                            if reader.SetCurrentMediaType(stream_idx, None, &out_mt).is_ok() {
                                break;
                            }
                        }
                    }
                }
            }
        }

        // Inspect actual active media type
        let cur_mt = reader
            .GetCurrentMediaType(stream_idx)
            .context("GetCurrentMediaType failed")?;
        let mut subtype = cur_mt.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
        let (mut pfmt, mut name) = guid_to_pixel_format(subtype);

        // If still an unknown/compressed subtype, force NV12 or RGB32 decode
        if pfmt.is_none() {
            for target_subtype in [MFVideoFormat_NV12, MFVideoFormat_RGB32] {
                if let Ok(out_mt) = MFCreateMediaType() {
                    let _ = out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
                    let _ = out_mt.SetGUID(&MF_MT_SUBTYPE, &target_subtype);
                    if reader.SetCurrentMediaType(stream_idx, None, &out_mt).is_ok() {
                        break;
                    }
                }
            }
            let cur_mt2 = reader.GetCurrentMediaType(stream_idx)?;
            subtype = cur_mt2.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
            let res = guid_to_pixel_format(subtype);
            pfmt = res.0;
            name = res.1;
        }

        let final_mt = reader.GetCurrentMediaType(stream_idx)?;
        let size = final_mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or((640u64 << 32) | 480);
        let width = (size >> 32) as u32;
        let height = (size & 0xFFFF_FFFF) as u32;
        let default_stride = final_mt
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|s| (s as i32).unsigned_abs() as usize)
            .unwrap_or_else(|_| match pfmt.unwrap_or(PixelFormat::Bgra8) {
                PixelFormat::L8 | PixelFormat::Nv12 => width as usize,
                PixelFormat::L16 | PixelFormat::Yuy2 => (width as usize) * 2,
                PixelFormat::Bgra8 => (width as usize) * 4,
            });

        let pixel_format = pfmt.unwrap_or(PixelFormat::Bgra8);
        Ok((width, height, pixel_format, name, default_stride))
    }
}

/// Fast strided luminance percentile estimation (1%..99%) for 10/12/16-bit IR auto-exposure.
/// Samples ~1600 pixels (<0.02 ms), making 10-bit-in-16-bit Windows Hello IR feeds crystal clear!
fn estimate_luminance_range(
    data: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    format: PixelFormat,
) -> Option<(f32, f32, f32)> {
    if width < 8 || height < 8 {
        return None;
    }
    let step_x = (width / 40).max(1) as usize;
    let step_y = (height / 40).max(1) as usize;
    let mut samples: Vec<f32> = Vec::with_capacity(1800);

    match format {
        PixelFormat::L8 | PixelFormat::Nv12 => {
            for y in (0..height as usize).step_by(step_y) {
                let row = y * stride;
                if row + (width as usize) > data.len() {
                    break;
                }
                for x in (0..width as usize).step_by(step_x) {
                    samples.push(data[row + x] as f32 / 255.0);
                }
            }
        }
        PixelFormat::L16 => {
            for y in (0..height as usize).step_by(step_y) {
                let row = y * stride;
                if row + (width as usize) * 2 > data.len() {
                    break;
                }
                for x in (0..width as usize).step_by(step_x) {
                    let off = row + x * 2;
                    let v = u16::from_le_bytes([data[off], data[off + 1]]);
                    samples.push(v as f32 / 65535.0);
                }
            }
        }
        PixelFormat::Yuy2 => {
            for y in (0..height as usize).step_by(step_y) {
                let row = y * stride;
                if row + (width as usize) * 2 > data.len() {
                    break;
                }
                for x in (0..width as usize).step_by(step_x) {
                    let off = row + x * 2;
                    samples.push(data[off] as f32 / 255.0);
                }
            }
        }
        PixelFormat::Bgra8 => {
            for y in (0..height as usize).step_by(step_y) {
                let row = y * stride;
                if row + (width as usize) * 4 > data.len() {
                    break;
                }
                for x in (0..width as usize).step_by(step_x) {
                    let off = row + x * 4;
                    let b = data[off] as f32;
                    let g = data[off + 1] as f32;
                    let r = data[off + 2] as f32;
                    samples.push((0.299 * r + 0.587 * g + 0.114 * b) / 255.0);
                }
            }
        }
    }

    if samples.len() < 16 {
        return None;
    }
    let mean = samples.iter().copied().sum::<f32>() / samples.len() as f32;
    samples.sort_by(|a, b| a.total_cmp(b));
    let lo_idx = (samples.len() as f32 * 0.01) as usize;
    let hi_idx = ((samples.len() as f32 * 0.99) as usize).min(samples.len() - 1);
    let lo = samples[lo_idx];
    let hi = samples[hi_idx];
    if hi - lo < 0.0005 {
        Some((0.0, (hi * 2.0).clamp(0.01, 1.0), mean))
    } else {
        Some((lo, hi, mean))
    }
}

fn run_capture_loop(
    device: &CameraDeviceInfo,
    desired_format: Option<&CameraFormatInfo>,
    dxgi_manager: Option<&IMFDXGIDeviceManager>,
    stop_flag: &AtomicBool,
    slot: &SharedFrameSlot,
) -> Result<()> {
    let need_decode = desired_format.map(|f| f.pixel_format.is_none()).unwrap_or(false);

    // Try with DXGI Device Manager first for GPU zero-copy; fallback to without if driver rejects it
    let source = create_media_source(device)?;
    let reader = match build_reader(&source, dxgi_manager, need_decode) {
        Ok(r) => r,
        Err(_) => build_reader(&source, None, true)?,
    };

    let (mut width, mut height, mut pixel_format, mut fmt_name, mut default_stride) =
        configure_reader_format(&reader, desired_format)?;

    if let Ok(mut st) = slot.stats.lock() {
        st.width = width;
        st.height = height;
        st.active_format = fmt_name.clone();
        st.error = None;
        st.frame_count = 0;
        st.fps = 0.0;
    }

    let stream_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let mut seq: u64 = 0;
    let mut fps_timer = Instant::now();
    let mut fps_frames = 0u32;

    while !stop_flag.load(Ordering::Relaxed) {
        let mut actual_stream = 0u32;
        let mut flags = 0u32;
        let mut _timestamp = 0i64;
        let mut sample_opt: Option<IMFSample> = None;

        let hr = unsafe {
            reader.ReadSample(
                stream_idx,
                0,
                Some(&mut actual_stream),
                Some(&mut flags),
                Some(&mut _timestamp),
                Some(&mut sample_opt),
            )
        };

        if let Err(e) = hr {
            // Transient read hiccup or camera unplugged
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            unsafe {
                drop(reader);
                let _ = source.Shutdown();
            }
            return Err(e.into());
        }

        if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            break;
        }

        if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
            if let Ok((w, h, pf, nm, st)) = configure_reader_format(&reader, None) {
                width = w;
                height = h;
                pixel_format = pf;
                fmt_name = nm;
                default_stride = st;
            }
        }

        let Some(sample) = sample_opt else {
            continue;
        };

        let buffer = match unsafe { sample.ConvertToContiguousBuffer() } {
            Ok(b) => b,
            Err(_) => continue,
        };

        seq += 1;
        fps_frames += 1;
        let now = Instant::now();

        // Check if this frame is ALREADY a GPU-resident ID3D11Texture2D (True Zero-Copy!)
        let gpu_tex_opt: Option<(ID3D11Texture2D, u32)> = unsafe {
            buffer.cast::<IMFDXGIBuffer>().ok().and_then(|dxgi_buf| {
                let mut tex_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
                if dxgi_buf
                    .GetResource(&ID3D11Texture2D::IID, &mut tex_ptr)
                    .is_ok()
                    && !tex_ptr.is_null()
                {
                    let tex = ID3D11Texture2D::from_raw(tex_ptr);
                    let subres = dxgi_buf.GetSubresourceIndex().unwrap_or(0);
                    Some((tex, subres))
                } else {
                    None
                }
            })
        };

        let (payload, est_min, est_max, mean_luma, is_zero_copy) = if let Some((texture, subresource)) =
            gpu_tex_opt
        {
            (
                FramePayload::GpuZeroCopy(SendGpuTexture {
                    _sample: sample,
                    texture,
                    subresource,
                }),
                None,
                None,
                None,
                true,
            )
        } else {
            // Read via IMF2DBuffer (preferred for correct pitch) or IMFMediaBuffer::Lock
            let cpu_res: Option<(Vec<u8>, usize)> = unsafe {
                if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
                    let mut scan0: *mut u8 = std::ptr::null_mut();
                    let mut pitch: i32 = 0;
                    if buf2d.Lock2D(&mut scan0, &mut pitch).is_ok() && !scan0.is_null() {
                        let abs_pitch = pitch.unsigned_abs() as usize;
                        let rows = match pixel_format {
                            PixelFormat::Nv12 => (height as usize) * 3 / 2,
                            _ => height as usize,
                        };
                        let mut out = vec![0u8; abs_pitch * rows];
                        if pitch >= 0 {
                            std::ptr::copy_nonoverlapping(scan0, out.as_mut_ptr(), abs_pitch * rows);
                        } else {
                            // Bottom-up stride -> flip to top-down
                            for r in 0..rows {
                                let src = scan0.offset((r as isize) * (pitch as isize));
                                let dst = out.as_mut_ptr().add(r * abs_pitch);
                                std::ptr::copy_nonoverlapping(src, dst, abs_pitch);
                            }
                        }
                        let _ = buf2d.Unlock2D();
                        Some((out, abs_pitch))
                    } else {
                        None
                    }
                } else {
                    let mut ptr: *mut u8 = std::ptr::null_mut();
                    let mut cur_len = 0u32;
                    if buffer.Lock(&mut ptr, None, Some(&mut cur_len)).is_ok() && !ptr.is_null() {
                        let data = std::slice::from_raw_parts(ptr, cur_len as usize).to_vec();
                        let _ = buffer.Unlock();
                        Some((data, default_stride))
                    } else {
                        None
                    }
                }
            };

            let Some((data, stride)) = cpu_res else {
                continue;
            };

            let (emin, emax, mean) = match estimate_luminance_range(&data, width, height, stride, pixel_format) {
                Some((lo, hi, m)) => (Some(lo), Some(hi), Some(m)),
                None => (None, None, None),
            };

            (
                FramePayload::CpuBuffer {
                    data,
                    stride,
                    is_16bit: pixel_format == PixelFormat::L16,
                },
                emin,
                emax,
                mean,
                false,
            )
        };

        let frame = CapturedFrame {
            width,
            height,
            format: pixel_format,
            payload,
            estimated_min: est_min,
            estimated_max: est_max,
            mean_luma,
            frame_seq: seq,
        };

        if let Ok(mut q) = slot.queue.lock() {
            while q.len() >= 4 {
                q.pop_front();
            }
            q.push_back(frame);
        }

        let elapsed = fps_timer.elapsed().as_secs_f32();
        if elapsed >= 0.4 || seq <= 2 {
            let fps = if elapsed > 0.001 {
                fps_frames as f32 / elapsed
            } else {
                0.0
            };
            if let Ok(mut st) = slot.stats.lock() {
                if elapsed >= 0.4 {
                    st.fps = fps;
                }
                st.frame_count = seq;
                st.zero_copy_gpu = is_zero_copy;
                st.width = width;
                st.height = height;
                st.active_format = fmt_name.clone();
            }
            if elapsed >= 0.4 {
                fps_timer = now;
                fps_frames = 0;
            }
        }
    }

    unsafe {
        drop(reader);
        let _ = source.Shutdown();
    }
    Ok(())
}
