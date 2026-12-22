use crate::camera::{CapturedFrame, FramePayload, PixelFormat};
use anyhow::{Context, Result};
use egui::{ClippedPrimitive, ImageData, TextureId, TexturesDelta};
use std::collections::HashMap;
use std::ffi::c_void;
use windows::core::{Interface, PCSTR};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    ID3DBlob, D3D11_SRV_DIMENSION_TEXTURE2D, D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11BlendState, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext,
    ID3D11InputLayout, ID3D11Multithread, ID3D11PixelShader, ID3D11RasterizerState,
    ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_INDEX_BUFFER,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_VERTEX_BUFFER,
    D3D11_BLEND_DESC, D3D11_BLEND_INV_DEST_ALPHA, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE,
    D3D11_BLEND_OP_ADD, D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL,
    D3D11_COMPARISON_ALWAYS, D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_CULL_NONE,
    D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_INPUT_ELEMENT_DESC,
    D3D11_INPUT_PER_VERTEX_DATA, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_MAP_WRITE_DISCARD, D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC,
    D3D11_SAMPLER_DESC, D3D11_SDK_VERSION, D3D11_SHADER_RESOURCE_VIEW_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_SUBRESOURCE_DATA,
    D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_DYNAMIC, D3D11_USAGE_STAGING, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R16_UNORM,
    DXGI_FORMAT_R32G32B32A32_FLOAT, DXGI_FORMAT_R32G32_FLOAT, DXGI_FORMAT_R32_UINT,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, DXGI_MWA_NO_ALT_ENTER,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Media::MediaFoundation::{IMFDXGIDeviceManager, MFCreateDXGIDeviceManager};

pub const CAMERA_PREVIEW_TEXTURE_ID: TextureId = TextureId::User(1);

const IR_SHADER_SRC: &str = include_str!("shaders/ir_process.hlsl");
const EGUI_SHADER_SRC: &str = include_str!("shaders/egui.hlsl");

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IrShaderParams {
    pub pixel_format: u32,
    pub color_mode: u32,
    pub flags: u32,
    pub tex_width: f32,

    pub tex_height: f32,
    pub range_min: f32,
    pub range_max: f32,
    pub brightness: f32,

    pub contrast: f32,
    pub gamma: f32,
    pub sharpen: f32,
    pub _pad0: f32,
}

impl Default for IrShaderParams {
    fn default() -> Self {
        Self {
            pixel_format: 0,
            color_mode: 0,
            flags: 1, // mirror_h on by default
            tex_width: 640.0,
            tex_height: 480.0,
            range_min: 0.0,
            range_max: 1.0,
            brightness: 0.0,
            contrast: 1.0,
            gamma: 1.0,
            sharpen: 0.0,
            _pad0: 0.0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EguiGlobals {
    screen_size_points: [f32; 2],
    _pad: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EguiVertex {
    pos: [f32; 2],
    uv: [f32; 2],
    color: [u8; 4],
}

fn compile_shader(source: &str, entry: &str, target: &str) -> Result<ID3DBlob> {
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        let mut err_blob: Option<ID3DBlob> = None;
        let entry_c = std::ffi::CString::new(entry)?;
        let target_c = std::ffi::CString::new(target)?;
        let res = D3DCompile(
            source.as_ptr() as *const c_void,
            source.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(entry_c.as_ptr() as *const u8),
            PCSTR(target_c.as_ptr() as *const u8),
            0,
            0,
            &mut blob,
            Some(&mut err_blob),
        );
        if let Err(e) = res {
            let msg = err_blob
                .map(|b| {
                    let s = std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize());
                    String::from_utf8_lossy(s).to_string()
                })
                .unwrap_or_default();
            anyhow::bail!("HLSL compile failed ({entry}/{target}): {e} {msg}");
        }
        blob.context("D3DCompile returned null blob")
    }
}

struct ManagedEguiTex {
    tex: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    rgba: Vec<u8>,
    width: u32,
    height: u32,
}

pub struct D3D11Engine {
    pub device: ID3D11Device,
    pub ctx: ID3D11DeviceContext,
    pub dxgi_manager: Option<IMFDXGIDeviceManager>,
    pub adapter_name: String,

    swap_chain: Option<IDXGISwapChain1>,
    backbuffer_rtv: Option<ID3D11RenderTargetView>,
    pub swap_width: u32,
    pub swap_height: u32,

    // Shared states
    linear_sampler: ID3D11SamplerState,
    rasterizer_no_scissor: ID3D11RasterizerState,
    rasterizer_scissor: ID3D11RasterizerState,
    egui_blend: ID3D11BlendState,

    // IR GPU pipeline
    ir_vs: ID3D11VertexShader,
    ir_ps: ID3D11PixelShader,
    ir_cb: ID3D11Buffer,

    // Uploaded or copied input source textures
    src_tex0: Option<ID3D11Texture2D>,
    src_srv0: Option<ID3D11ShaderResourceView>,
    src_tex1: Option<ID3D11Texture2D>,
    src_srv1: Option<ID3D11ShaderResourceView>,
    src_gpu_copy_tex: Option<ID3D11Texture2D>,
    src_width: u32,
    src_height: u32,
    src_format: Option<PixelFormat>,
    src_is_gpu_copy: bool,

    // Processed GPU output texture (BGRA8, RenderTarget + ShaderResource)
    pub processed_tex: Option<ID3D11Texture2D>,
    processed_rtv: Option<ID3D11RenderTargetView>,
    processed_srv: Option<ID3D11ShaderResourceView>,
    staging_readback: Option<ID3D11Texture2D>,
    pub processed_width: u32,
    pub processed_height: u32,

    // Tiny 16x16 float32 GPU luminance probe for zero-copy anti-flicker & auto-exposure
    luma_tex: ID3D11Texture2D,
    luma_rtv: ID3D11RenderTargetView,
    luma_staging: ID3D11Texture2D,
    probe_gpu_copy_tex: Option<ID3D11Texture2D>,
    probe_gpu_w: u32,
    probe_gpu_h: u32,
    probe_gpu_fmt: DXGI_FORMAT,

    // Egui D3D11 painter
    egui_vs: ID3D11VertexShader,
    egui_ps: ID3D11PixelShader,
    egui_layout: ID3D11InputLayout,
    egui_cb: ID3D11Buffer,
    egui_vb: Option<ID3D11Buffer>,
    egui_vb_cap: usize,
    egui_ib: Option<ID3D11Buffer>,
    egui_ib_cap: usize,
    egui_textures: HashMap<TextureId, ManagedEguiTex>,
}

impl D3D11Engine {
    pub fn new(hwnd: Option<HWND>, width: u32, height: u32) -> Result<Self> {
        unsafe {
            let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device: Option<ID3D11Device> = None;
            let mut ctx: Option<ID3D11DeviceContext> = None;

            let flags_video = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
            let create_res = D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                flags_video,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            );
            if create_res.is_err() {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut ctx),
                )
                .context("D3D11CreateDevice failed")?;
            }

            let device = device.context("null ID3D11Device")?;
            let ctx = ctx.context("null ID3D11DeviceContext")?;

            // Enable multithread protection for Media Foundation IMFDXGIDeviceManager sharing
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }

            let dxgi_device: IDXGIDevice = device.cast()?;
            let adapter = dxgi_device.GetAdapter()?;
            let adapter_desc = adapter.GetDesc()?;
            let desc_end = adapter_desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(adapter_desc.Description.len());
            let adapter_name = String::from_utf16_lossy(&adapter_desc.Description[..desc_end]);

            // Create IMFDXGIDeviceManager bound to this ID3D11Device
            let dxgi_manager = {
                let mut reset_token = 0u32;
                let mut mgr: Option<IMFDXGIDeviceManager> = None;
                if MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr).is_ok() {
                    if let Some(m) = mgr {
                        if m.ResetDevice(&device, reset_token).is_ok() {
                            Some(m)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            };

            let swap_width = width.max(1);
            let swap_height = height.max(1);
            let (swap_chain, backbuffer_rtv) = if let Some(hwnd) = hwnd {
                let factory: IDXGIFactory2 = adapter.GetParent()?;
                let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: swap_width,
                    Height: swap_height,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    Stereo: false.into(),
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    ..Default::default()
                };
                let sc = factory
                    .CreateSwapChainForHwnd(&device, hwnd, &sc_desc, None, None)
                    .context("CreateSwapChainForHwnd failed")?;
                let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
                let rtv = create_backbuffer_rtv(&device, &sc)?;
                (Some(sc), Some(rtv))
            } else {
                (None, None)
            };

            // Linear sampler
            let samp_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                ComparisonFunc: D3D11_COMPARISON_ALWAYS,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut linear_sampler = None;
            device.CreateSamplerState(&samp_desc, Some(&mut linear_sampler))?;
            let linear_sampler = linear_sampler.context("CreateSamplerState failed")?;

            // Rasterizer states
            let mut rs_desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                DepthClipEnable: true.into(),
                ScissorEnable: false.into(),
                ..Default::default()
            };
            let mut rasterizer_no_scissor = None;
            device.CreateRasterizerState(&rs_desc, Some(&mut rasterizer_no_scissor))?;
            let rasterizer_no_scissor = rasterizer_no_scissor.context("CreateRasterizerState failed")?;

            rs_desc.ScissorEnable = true.into();
            let mut rasterizer_scissor = None;
            device.CreateRasterizerState(&rs_desc, Some(&mut rasterizer_scissor))?;
            let rasterizer_scissor = rasterizer_scissor.context("CreateRasterizerState scissor failed")?;

            // Premultiplied alpha blend state for egui
            let mut blend_desc = D3D11_BLEND_DESC::default();
            blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_INV_DEST_ALPHA,
                DestBlendAlpha: D3D11_BLEND_ONE,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut egui_blend = None;
            device.CreateBlendState(&blend_desc, Some(&mut egui_blend))?;
            let egui_blend = egui_blend.context("CreateBlendState failed")?;

            // Compile IR HLSL shaders
            let ir_vs_blob = compile_shader(IR_SHADER_SRC, "vs_main", "vs_5_0")?;
            let ir_ps_blob = compile_shader(IR_SHADER_SRC, "ps_main", "ps_5_0")?;
            let mut ir_vs = None;
            device.CreateVertexShader(
                std::slice::from_raw_parts(
                    ir_vs_blob.GetBufferPointer() as *const u8,
                    ir_vs_blob.GetBufferSize(),
                ),
                None,
                Some(&mut ir_vs),
            )?;
            let ir_vs = ir_vs.context("CreateVertexShader IR failed")?;

            let mut ir_ps = None;
            device.CreatePixelShader(
                std::slice::from_raw_parts(
                    ir_ps_blob.GetBufferPointer() as *const u8,
                    ir_ps_blob.GetBufferSize(),
                ),
                None,
                Some(&mut ir_ps),
            )?;
            let ir_ps = ir_ps.context("CreatePixelShader IR failed")?;

            let ir_cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<IrShaderParams>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut ir_cb = None;
            device.CreateBuffer(&ir_cb_desc, None, Some(&mut ir_cb))?;
            let ir_cb = ir_cb.context("CreateBuffer ir_cb failed")?;

            // Compile egui HLSL shaders
            let egui_vs_blob = compile_shader(EGUI_SHADER_SRC, "vs_main", "vs_5_0")?;
            let egui_ps_blob = compile_shader(EGUI_SHADER_SRC, "ps_main", "ps_5_0")?;
            let egui_vs_bytes = std::slice::from_raw_parts(
                egui_vs_blob.GetBufferPointer() as *const u8,
                egui_vs_blob.GetBufferSize(),
            );
            let mut egui_vs = None;
            device.CreateVertexShader(egui_vs_bytes, None, Some(&mut egui_vs))?;
            let egui_vs = egui_vs.context("CreateVertexShader egui failed")?;

            let mut egui_ps = None;
            device.CreatePixelShader(
                std::slice::from_raw_parts(
                    egui_ps_blob.GetBufferPointer() as *const u8,
                    egui_ps_blob.GetBufferSize(),
                ),
                None,
                Some(&mut egui_ps),
            )?;
            let egui_ps = egui_ps.context("CreatePixelShader egui failed")?;

            let pos_sem = b"POSITION\0";
            let uv_sem = b"TEXCOORD\0";
            let col_sem = b"COLOR\0";
            let input_elems = [
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR(pos_sem.as_ptr()),
                    SemanticIndex: 0,
                    Format: DXGI_FORMAT_R32G32_FLOAT,
                    InputSlot: 0,
                    AlignedByteOffset: 0,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                },
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR(uv_sem.as_ptr()),
                    SemanticIndex: 0,
                    Format: DXGI_FORMAT_R32G32_FLOAT,
                    InputSlot: 0,
                    AlignedByteOffset: 8,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                },
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR(col_sem.as_ptr()),
                    SemanticIndex: 0,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    InputSlot: 0,
                    AlignedByteOffset: 16,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                },
            ];
            let mut egui_layout = None;
            device.CreateInputLayout(&input_elems, egui_vs_bytes, Some(&mut egui_layout))?;
            let egui_layout = egui_layout.context("CreateInputLayout egui failed")?;

            let egui_cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<EguiGlobals>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut egui_cb = None;
            device.CreateBuffer(&egui_cb_desc, None, Some(&mut egui_cb))?;
            let egui_cb = egui_cb.context("CreateBuffer egui_cb failed")?;

            // Create 16x16 R32G32B32A32_FLOAT GPU luminance probe targets
            let luma_desc = D3D11_TEXTURE2D_DESC {
                Width: 16,
                Height: 16,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let mut luma_tex = None;
            device.CreateTexture2D(&luma_desc, None, Some(&mut luma_tex))?;
            let luma_tex = luma_tex.context("CreateTexture2D luma_tex failed")?;
            let mut luma_rtv = None;
            device.CreateRenderTargetView(&luma_tex, None, Some(&mut luma_rtv))?;
            let luma_rtv = luma_rtv.context("CreateRenderTargetView luma_rtv failed")?;

            let luma_staging_desc = D3D11_TEXTURE2D_DESC {
                Width: 16,
                Height: 16,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            };
            let mut luma_staging = None;
            device.CreateTexture2D(&luma_staging_desc, None, Some(&mut luma_staging))?;
            let luma_staging = luma_staging.context("CreateTexture2D luma_staging failed")?;

            Ok(Self {
                device,
                ctx,
                dxgi_manager,
                adapter_name,
                swap_chain,
                backbuffer_rtv,
                swap_width,
                swap_height,
                linear_sampler,
                rasterizer_no_scissor,
                rasterizer_scissor,
                egui_blend,
                ir_vs,
                ir_ps,
                ir_cb,
                src_tex0: None,
                src_srv0: None,
                src_tex1: None,
                src_srv1: None,
                src_gpu_copy_tex: None,
                src_width: 0,
                src_height: 0,
                src_format: None,
                src_is_gpu_copy: false,
                processed_tex: None,
                processed_rtv: None,
                processed_srv: None,
                staging_readback: None,
                processed_width: 0,
                processed_height: 0,
                luma_tex,
                luma_rtv,
                luma_staging,
                probe_gpu_copy_tex: None,
                probe_gpu_w: 0,
                probe_gpu_h: 0,
                probe_gpu_fmt: DXGI_FORMAT(0),
                egui_vs,
                egui_ps,
                egui_layout,
                egui_cb,
                egui_vb: None,
                egui_vb_cap: 0,
                egui_ib: None,
                egui_ib_cap: 0,
                egui_textures: HashMap::new(),
            })
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        let w = width.max(1);
        let h = height.max(1);
        if w == self.swap_width && h == self.swap_height {
            return Ok(());
        }
        let Some(ref sc) = self.swap_chain else {
            return Ok(());
        };
        unsafe {
            self.ctx.OMSetRenderTargets(None, None);
            self.backbuffer_rtv = None;
            sc.ResizeBuffers(0, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, Default::default())
                .context("SwapChain::ResizeBuffers failed")?;
            self.backbuffer_rtv = Some(create_backbuffer_rtv(&self.device, sc)?);
            self.swap_width = w;
            self.swap_height = h;
        }
        Ok(())
    }

    fn ensure_processed_target(&mut self, width: u32, height: u32) -> Result<()> {
        if self.processed_tex.is_some()
            && self.processed_width == width
            && self.processed_height == height
        {
            return Ok(());
        }
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                ..Default::default()
            };
            let mut tex = None;
            self.device.CreateTexture2D(&desc, None, Some(&mut tex))?;
            let tex = tex.context("CreateTexture2D processed_tex failed")?;

            let mut rtv = None;
            self.device
                .CreateRenderTargetView(&tex, None, Some(&mut rtv))?;
            let rtv = rtv.context("CreateRenderTargetView processed_rtv failed")?;

            let mut srv = None;
            self.device
                .CreateShaderResourceView(&tex, None, Some(&mut srv))?;
            let srv = srv.context("CreateShaderResourceView processed_srv failed")?;

            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            };
            let mut staging = None;
            self.device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))?;

            self.processed_tex = Some(tex);
            self.processed_rtv = Some(rtv);
            self.processed_srv = Some(srv);
            self.staging_readback = staging;
            self.processed_width = width;
            self.processed_height = height;
        }
        Ok(())
    }

    fn ensure_cpu_upload_textures(&mut self, width: u32, height: u32, fmt: PixelFormat) -> Result<()> {
        if !self.src_is_gpu_copy
            && self.src_tex0.is_some()
            && self.src_width == width
            && self.src_height == height
            && self.src_format == Some(fmt)
        {
            return Ok(());
        }
        self.src_tex0 = None;
        self.src_srv0 = None;
        self.src_tex1 = None;
        self.src_srv1 = None;
        self.src_gpu_copy_tex = None;
        self.src_is_gpu_copy = false;

        unsafe {
            let make_dyn = |w: u32, h: u32, dxgi_fmt: DXGI_FORMAT| -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView)> {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w.max(1),
                    Height: h.max(1),
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: dxgi_fmt,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                };
                let mut tex = None;
                self.device.CreateTexture2D(&desc, None, Some(&mut tex))?;
                let tex = tex.context("CreateTexture2D dyn failed")?;
                let mut srv = None;
                self.device
                    .CreateShaderResourceView(&tex, None, Some(&mut srv))?;
                let srv = srv.context("CreateShaderResourceView dyn failed")?;
                Ok((tex, srv))
            };

            match fmt {
                PixelFormat::L8 => {
                    let (t, s) = make_dyn(width, height, DXGI_FORMAT_R8_UNORM)?;
                    self.src_tex0 = Some(t);
                    self.src_srv0 = Some(s);
                }
                PixelFormat::L16 => {
                    let (t, s) = make_dyn(width, height, DXGI_FORMAT_R16_UNORM)?;
                    self.src_tex0 = Some(t);
                    self.src_srv0 = Some(s);
                }
                PixelFormat::Nv12 => {
                    let (ty, sy) = make_dyn(width, height, DXGI_FORMAT_R8_UNORM)?;
                    let (tuv, suv) = make_dyn(width / 2, height / 2, DXGI_FORMAT_R8G8_UNORM)?;
                    self.src_tex0 = Some(ty);
                    self.src_srv0 = Some(sy);
                    self.src_tex1 = Some(tuv);
                    self.src_srv1 = Some(suv);
                }
                PixelFormat::Yuy2 => {
                    let (t, s) = make_dyn(width / 2, height, DXGI_FORMAT_R8G8B8A8_UNORM)?;
                    self.src_tex0 = Some(t);
                    self.src_srv0 = Some(s);
                }
                PixelFormat::Bgra8 => {
                    let (t, s) = make_dyn(width, height, DXGI_FORMAT_B8G8R8A8_UNORM)?;
                    self.src_tex0 = Some(t);
                    self.src_srv0 = Some(s);
                }
            }
        }

        self.src_width = width;
        self.src_height = height;
        self.src_format = Some(fmt);
        Ok(())
    }

    fn upload_plane(
        &self,
        tex: &ID3D11Texture2D,
        data: &[u8],
        src_stride: usize,
        row_bytes: usize,
        rows: usize,
    ) -> Result<()> {
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .Map(tex, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
            let dst_pitch = mapped.RowPitch as usize;
            let dst_base = mapped.pData as *mut u8;
            let copy_len = row_bytes.min(dst_pitch).min(src_stride);
            for y in 0..rows {
                let s_off = y * src_stride;
                if s_off + copy_len > data.len() {
                    break;
                }
                std::ptr::copy_nonoverlapping(
                    data.as_ptr().add(s_off),
                    dst_base.add(y * dst_pitch),
                    copy_len,
                );
            }
            self.ctx.Unmap(tex, 0);
        }
        Ok(())
    }

    /// Measures `(mean_luma, p01_min, p99_max)` for an incoming frame WITHOUT modifying
    /// the active displayed frame (`src_srv0` / `processed_tex`), so dark strobe frames can be
    /// cleanly rejected before display or recording.
    pub fn probe_frame_luma(&mut self, frame: &CapturedFrame) -> Result<(f32, f32, f32)> {
        if let (Some(mean), Some(lo), Some(hi)) =
            (frame.mean_luma, frame.estimated_min, frame.estimated_max)
        {
            return Ok((mean, lo, hi));
        }

        let FramePayload::GpuZeroCopy(ref gpu) = frame.payload else {
            return Ok((0.5, 0.0, 1.0));
        };

        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            gpu.texture.GetDesc(&mut desc);

            let needs_copy = (desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32) == 0
                || gpu.subresource != 0;

            let bind_tex: ID3D11Texture2D = if needs_copy {
                let recreate = self.probe_gpu_copy_tex.is_none()
                    || self.probe_gpu_w != desc.Width
                    || self.probe_gpu_h != desc.Height
                    || self.probe_gpu_fmt != desc.Format;
                if recreate {
                    let copy_desc = D3D11_TEXTURE2D_DESC {
                        Width: desc.Width,
                        Height: desc.Height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: desc.Format,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                        ..Default::default()
                    };
                    let mut ctex = None;
                    self.device.CreateTexture2D(&copy_desc, None, Some(&mut ctex))?;
                    self.probe_gpu_copy_tex = ctex;
                    self.probe_gpu_w = desc.Width;
                    self.probe_gpu_h = desc.Height;
                    self.probe_gpu_fmt = desc.Format;
                }
                let dst = self
                    .probe_gpu_copy_tex
                    .as_ref()
                    .context("null probe_gpu_copy_tex")?;
                self.ctx.CopySubresourceRegion(
                    dst,
                    0,
                    0,
                    0,
                    0,
                    &gpu.texture,
                    gpu.subresource,
                    None,
                );
                dst.clone()
            } else {
                gpu.texture.clone()
            };

            let (srv0, srv1) = if desc.Format == DXGI_FORMAT_NV12 {
                let srv_y_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R8_UNORM,
                    ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_SRV {
                            MostDetailedMip: 0,
                            MipLevels: 1,
                        },
                    },
                };
                let mut sy = None;
                self.device
                    .CreateShaderResourceView(&bind_tex, Some(&srv_y_desc), Some(&mut sy))?;
                (sy, None)
            } else {
                let mut s0 = None;
                self.device
                    .CreateShaderResourceView(&bind_tex, None, Some(&mut s0))?;
                (s0, None)
            };

            // Render raw linear luminance into 16x16 float32 target
            let params = IrShaderParams {
                pixel_format: frame.format.shader_id(),
                color_mode: 0,
                flags: 0, // grayscale luminance, no flip
                tex_width: frame.width.max(1) as f32,
                tex_height: frame.height.max(1) as f32,
                range_min: 0.0,
                range_max: 1.0,
                brightness: 0.0,
                contrast: 1.0,
                gamma: 1.0,
                sharpen: 0.0,
                _pad0: 0.0,
            };
            let mut mapped_cb = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .Map(&self.ir_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped_cb))?;
            *(mapped_cb.pData as *mut IrShaderParams) = params;
            self.ctx.Unmap(&self.ir_cb, 0);

            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: 16.0,
                Height: 16.0,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.ctx.PSSetShaderResources(0, Some(&[None, None]));
            self.ctx
                .OMSetRenderTargets(Some(&[Some(self.luma_rtv.clone())]), None);
            self.ctx.OMSetBlendState(None, None, 0xFFFF_FFFF);
            self.ctx.RSSetViewports(Some(&[vp]));
            self.ctx.RSSetState(&self.rasterizer_no_scissor);
            self.ctx.IASetInputLayout(None);
            self.ctx
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.ctx.VSSetShader(&self.ir_vs, None);
            self.ctx.PSSetShader(&self.ir_ps, None);
            self.ctx
                .PSSetConstantBuffers(0, Some(&[Some(self.ir_cb.clone())]));
            self.ctx
                .PSSetSamplers(0, Some(&[Some(self.linear_sampler.clone())]));
            self.ctx.PSSetShaderResources(0, Some(&[srv0, srv1]));
            self.ctx.Draw(3, 0);
            self.ctx.OMSetRenderTargets(None, None);
            self.ctx.PSSetShaderResources(0, Some(&[None, None]));

            self.ctx.CopyResource(&self.luma_staging, &self.luma_tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .Map(&self.luma_staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let row_pitch = mapped.RowPitch as usize;
            let base = mapped.pData as *const u8;
            let mut samples = [0.0f32; 256];
            let mut sum = 0.0f32;
            for y in 0..16usize {
                let row_ptr = base.add(y * row_pitch) as *const [f32; 4];
                for x in 0..16usize {
                    let px = *row_ptr.add(x);
                    let v = px[0].clamp(0.0, 1.0);
                    samples[y * 16 + x] = v;
                    sum += v;
                }
            }
            self.ctx.Unmap(&self.luma_staging, 0);

            let mean = sum / 256.0;
            samples.sort_by(|a, b| a.total_cmp(b));
            let lo = samples[2]; // ~1st percentile
            let hi = samples[253]; // ~99th percentile
            let (lo, hi) = if hi - lo < 0.0005 {
                (0.0, (hi * 2.0).clamp(0.01, 1.0))
            } else {
                (lo, hi)
            };
            Ok((mean, lo, hi))
        }
    }

    /// Uploads (or zero-copy binds) the latest camera frame to GPU SRVs.
    pub fn upload_frame(&mut self, frame: &CapturedFrame) -> Result<()> {
        self.ensure_processed_target(frame.width, frame.height)?;

        match &frame.payload {
            FramePayload::GpuZeroCopy(gpu) => {
                unsafe {
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    gpu.texture.GetDesc(&mut desc);

                    let needs_copy = (desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32) == 0
                        || gpu.subresource != 0;

                    let bind_tex: ID3D11Texture2D = if needs_copy {
                        let recreate = !self.src_is_gpu_copy
                            || self.src_gpu_copy_tex.is_none()
                            || self.src_width != desc.Width
                            || self.src_height != desc.Height
                            || self.src_format != Some(frame.format);
                        if recreate {
                            let copy_desc = D3D11_TEXTURE2D_DESC {
                                Width: desc.Width,
                                Height: desc.Height,
                                MipLevels: 1,
                                ArraySize: 1,
                                Format: desc.Format,
                                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                                Usage: D3D11_USAGE_DEFAULT,
                                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                                ..Default::default()
                            };
                            let mut ctex = None;
                            self.device.CreateTexture2D(&copy_desc, None, Some(&mut ctex))?;
                            self.src_gpu_copy_tex = ctex;
                            self.src_is_gpu_copy = true;
                            self.src_width = desc.Width;
                            self.src_height = desc.Height;
                            self.src_format = Some(frame.format);
                        }
                        let dst = self.src_gpu_copy_tex.as_ref().context("null gpu copy tex")?;
                        self.ctx
                            .CopySubresourceRegion(dst, 0, 0, 0, 0, &gpu.texture, gpu.subresource, None);
                        dst.clone()
                    } else {
                        self.src_width = desc.Width;
                        self.src_height = desc.Height;
                        self.src_format = Some(frame.format);
                        gpu.texture.clone()
                    };

                    if desc.Format == DXGI_FORMAT_NV12 {
                        let srv_y_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                            Format: DXGI_FORMAT_R8_UNORM,
                            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                                Texture2D: D3D11_TEX2D_SRV {
                                    MostDetailedMip: 0,
                                    MipLevels: 1,
                                },
                            },
                        };
                        let srv_uv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                            Format: DXGI_FORMAT_R8G8_UNORM,
                            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                                Texture2D: D3D11_TEX2D_SRV {
                                    MostDetailedMip: 0,
                                    MipLevels: 1,
                                },
                            },
                        };
                        let mut sy = None;
                        let mut suv = None;
                        self.device
                            .CreateShaderResourceView(&bind_tex, Some(&srv_y_desc), Some(&mut sy))?;
                        self.device.CreateShaderResourceView(
                            &bind_tex,
                            Some(&srv_uv_desc),
                            Some(&mut suv),
                        )?;
                        self.src_srv0 = sy;
                        self.src_srv1 = suv;
                    } else {
                        let mut s0 = None;
                        self.device
                            .CreateShaderResourceView(&bind_tex, None, Some(&mut s0))?;
                        self.src_srv0 = s0;
                        self.src_srv1 = None;
                    }
                }
            }
            FramePayload::CpuBuffer { data, stride, .. } => {
                self.ensure_cpu_upload_textures(frame.width, frame.height, frame.format)?;
                let w = frame.width as usize;
                let h = frame.height as usize;
                match frame.format {
                    PixelFormat::L8 => {
                        if let Some(ref t) = self.src_tex0 {
                            self.upload_plane(t, data, *stride, w, h)?;
                        }
                    }
                    PixelFormat::L16 => {
                        if let Some(ref t) = self.src_tex0 {
                            self.upload_plane(t, data, *stride, w * 2, h)?;
                        }
                    }
                    PixelFormat::Nv12 => {
                        if let Some(ref ty) = self.src_tex0 {
                            self.upload_plane(ty, data, *stride, w, h)?;
                        }
                        let uv_off = (*stride) * h;
                        if uv_off < data.len() {
                            if let Some(ref tuv) = self.src_tex1 {
                                self.upload_plane(tuv, &data[uv_off..], *stride, w, h / 2)?;
                            }
                        }
                    }
                    PixelFormat::Yuy2 => {
                        if let Some(ref t) = self.src_tex0 {
                            self.upload_plane(t, data, *stride, w * 2, h)?;
                        }
                    }
                    PixelFormat::Bgra8 => {
                        if let Some(ref t) = self.src_tex0 {
                            self.upload_plane(t, data, *stride, w * 4, h)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Runs the HLSL IR GPU post-processing shader into `self.processed_tex`.
    pub fn run_ir_shader(&mut self, params: &IrShaderParams) -> Result<()> {
        let Some(ref rtv) = self.processed_rtv else {
            return Ok(());
        };
        if self.src_srv0.is_none() {
            return Ok(());
        }

        unsafe {
            // Update constant buffer
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .Map(&self.ir_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
            *(mapped.pData as *mut IrShaderParams) = *params;
            self.ctx.Unmap(&self.ir_cb, 0);

            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: self.processed_width as f32,
                Height: self.processed_height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };

            // Unbind SRVs before binding RTV to avoid D3D11 hazard warnings
            self.ctx.PSSetShaderResources(0, Some(&[None, None]));
            self.ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.ctx.OMSetBlendState(None, None, 0xFFFF_FFFF);
            self.ctx.RSSetViewports(Some(&[vp]));
            self.ctx.RSSetState(&self.rasterizer_no_scissor);
            self.ctx.IASetInputLayout(None);
            self.ctx
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);

            self.ctx.VSSetShader(&self.ir_vs, None);
            self.ctx.PSSetShader(&self.ir_ps, None);
            self.ctx
                .PSSetConstantBuffers(0, Some(&[Some(self.ir_cb.clone())]));
            self.ctx
                .PSSetSamplers(0, Some(&[Some(self.linear_sampler.clone())]));
            self.ctx.PSSetShaderResources(
                0,
                Some(&[self.src_srv0.clone(), self.src_srv1.clone()]),
            );

            self.ctx.Draw(3, 0);

            // Unbind RTV so processed_srv can be sampled cleanly by egui
            self.ctx.OMSetRenderTargets(None, None);
            self.ctx.PSSetShaderResources(0, Some(&[None, None]));
        }
        Ok(())
    }

    /// Reads back the GPU-processed BGRA8 image for instant WYSIWYG PNG snapshot or fallback recording.
    pub fn readback_processed_bgra(&self) -> Result<(u32, u32, Vec<u8>)> {
        let tex = self.processed_tex.as_ref().context("no processed frame yet")?;
        let staging = self
            .staging_readback
            .as_ref()
            .context("no staging texture")?;
        let w = self.processed_width;
        let h = self.processed_height;
        unsafe {
            self.ctx.CopyResource(staging, tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let src_pitch = mapped.RowPitch as usize;
            let row_bytes = (w as usize) * 4;
            let mut out = vec![0u8; row_bytes * (h as usize)];
            let src_base = mapped.pData as *const u8;
            for y in 0..h as usize {
                std::ptr::copy_nonoverlapping(
                    src_base.add(y * src_pitch),
                    out.as_mut_ptr().add(y * row_bytes),
                    row_bytes,
                );
            }
            self.ctx.Unmap(staging, 0);
            Ok((w, h, out))
        }
    }

    pub fn has_processed_frame(&self) -> bool {
        self.processed_srv.is_some() && self.processed_width > 0 && self.processed_height > 0
    }

    pub fn update_egui_textures(&mut self, delta: &TexturesDelta) -> Result<()> {
        for (id, image_delta) in &delta.set {
            let (dw, dh, src_rgba): (u32, u32, Vec<u8>) = match &image_delta.image {
                ImageData::Color(img) => {
                    let mut buf = Vec::with_capacity(img.pixels.len() * 4);
                    for c in &img.pixels {
                        buf.extend_from_slice(&c.to_array());
                    }
                    (img.size[0] as u32, img.size[1] as u32, buf)
                }
                ImageData::Font(img) => {
                    let mut buf = Vec::with_capacity(img.pixels.len() * 4);
                    for c in img.srgba_pixels(None) {
                        buf.extend_from_slice(&c.to_array());
                    }
                    (img.size[0] as u32, img.size[1] as u32, buf)
                }
            };

            if let Some(pos) = image_delta.pos {
                if let Some(existing) = self.egui_textures.get_mut(id) {
                    let ox = pos[0] as u32;
                    let oy = pos[1] as u32;
                    for row in 0..dh {
                        let y = oy + row;
                        if y >= existing.height {
                            break;
                        }
                        let dst_start = ((y * existing.width + ox) * 4) as usize;
                        let src_start = (row * dw * 4) as usize;
                        let copy_w = dw.min(existing.width.saturating_sub(ox)) as usize * 4;
                        if dst_start + copy_w <= existing.rgba.len()
                            && src_start + copy_w <= src_rgba.len()
                        {
                            existing.rgba[dst_start..dst_start + copy_w]
                                .copy_from_slice(&src_rgba[src_start..src_start + copy_w]);
                        }
                    }
                    unsafe {
                        self.ctx.UpdateSubresource(
                            &existing.tex,
                            0,
                            None,
                            existing.rgba.as_ptr() as *const c_void,
                            existing.width * 4,
                            0,
                        );
                    }
                    continue;
                }
            }

            // Create brand new full texture
            unsafe {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: dw.max(1),
                    Height: dh.max(1),
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    ..Default::default()
                };
                let init = D3D11_SUBRESOURCE_DATA {
                    pSysMem: src_rgba.as_ptr() as *const c_void,
                    SysMemPitch: dw * 4,
                    SysMemSlicePitch: 0,
                };
                let mut tex = None;
                self.device
                    .CreateTexture2D(&desc, Some(&init), Some(&mut tex))?;
                let tex = tex.context("CreateTexture2D egui failed")?;
                let mut srv = None;
                self.device
                    .CreateShaderResourceView(&tex, None, Some(&mut srv))?;
                let srv = srv.context("CreateShaderResourceView egui failed")?;
                self.egui_textures.insert(
                    *id,
                    ManagedEguiTex {
                        tex,
                        srv,
                        rgba: src_rgba,
                        width: dw,
                        height: dh,
                    },
                );
            }
        }

        for id in &delta.free {
            self.egui_textures.remove(id);
        }
        Ok(())
    }

    /// Clears the swapchain backbuffer, renders all `egui` primitives (including the live GPU IR preview texture!), and presents.
    pub fn render_egui_and_present(
        &mut self,
        primitives: &[ClippedPrimitive],
        pixels_per_point: f32,
    ) -> Result<()> {
        let (Some(ref sc), Some(ref rtv)) = (&self.swap_chain, &self.backbuffer_rtv) else {
            return Ok(());
        };

        unsafe {
            let clear = [0.06f32, 0.07, 0.09, 1.0];
            self.ctx.ClearRenderTargetView(rtv, &clear);
            self.ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);

            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: self.swap_width as f32,
                Height: self.swap_height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.ctx.RSSetViewports(Some(&[vp]));
            self.ctx.RSSetState(&self.rasterizer_scissor);
            self.ctx.OMSetBlendState(&self.egui_blend, None, 0xFFFF_FFFF);
            self.ctx.IASetInputLayout(&self.egui_layout);
            self.ctx
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);

            // Update screen size constant buffer
            let globals = EguiGlobals {
                screen_size_points: [
                    self.swap_width as f32 / pixels_per_point,
                    self.swap_height as f32 / pixels_per_point,
                ],
                _pad: [0.0, 0.0],
            };
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .Map(&self.egui_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
            *(mapped.pData as *mut EguiGlobals) = globals;
            self.ctx.Unmap(&self.egui_cb, 0);

            self.ctx.VSSetShader(&self.egui_vs, None);
            self.ctx.PSSetShader(&self.egui_ps, None);
            self.ctx
                .VSSetConstantBuffers(0, Some(&[Some(self.egui_cb.clone())]));
            self.ctx
                .PSSetSamplers(0, Some(&[Some(self.linear_sampler.clone())]));

            // Flatten vertices & indices for this frame
            let mut vertices: Vec<EguiVertex> = Vec::with_capacity(4096);
            let mut indices: Vec<u32> = Vec::with_capacity(8192);
            struct DrawCmd {
                clip: RECT,
                tex_id: TextureId,
                index_start: u32,
                index_count: u32,
                vertex_base: i32,
            }
            let mut cmds: Vec<DrawCmd> = Vec::with_capacity(primitives.len());

            for prim in primitives {
                let egui::epaint::Primitive::Mesh(ref mesh) = prim.primitive else {
                    continue;
                };
                if mesh.vertices.is_empty() || mesh.indices.is_empty() {
                    continue;
                }
                let clip_min_x = (prim.clip_rect.min.x * pixels_per_point).round() as i32;
                let clip_min_y = (prim.clip_rect.min.y * pixels_per_point).round() as i32;
                let clip_max_x = (prim.clip_rect.max.x * pixels_per_point).round() as i32;
                let clip_max_y = (prim.clip_rect.max.y * pixels_per_point).round() as i32;
                let clip = RECT {
                    left: clip_min_x.clamp(0, self.swap_width as i32),
                    top: clip_min_y.clamp(0, self.swap_height as i32),
                    right: clip_max_x.clamp(0, self.swap_width as i32),
                    bottom: clip_max_y.clamp(0, self.swap_height as i32),
                };
                if clip.right <= clip.left || clip.bottom <= clip.top {
                    continue;
                }

                let vbase = vertices.len() as i32;
                let istart = indices.len() as u32;
                for v in &mesh.vertices {
                    vertices.push(EguiVertex {
                        pos: [v.pos.x, v.pos.y],
                        uv: [v.uv.x, v.uv.y],
                        color: v.color.to_array(),
                    });
                }
                indices.extend_from_slice(&mesh.indices);
                cmds.push(DrawCmd {
                    clip,
                    tex_id: mesh.texture_id,
                    index_start: istart,
                    index_count: mesh.indices.len() as u32,
                    vertex_base: vbase,
                });
            }

            if !vertices.is_empty() && !indices.is_empty() {
                // Grow vertex buffer if needed
                if vertices.len() > self.egui_vb_cap {
                    let cap = (vertices.len() * 2).max(4096);
                    let desc = D3D11_BUFFER_DESC {
                        ByteWidth: (cap * std::mem::size_of::<EguiVertex>()) as u32,
                        Usage: D3D11_USAGE_DYNAMIC,
                        BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
                        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                        ..Default::default()
                    };
                    let mut vb = None;
                    self.device.CreateBuffer(&desc, None, Some(&mut vb))?;
                    self.egui_vb = vb;
                    self.egui_vb_cap = cap;
                }
                // Grow index buffer if needed
                if indices.len() > self.egui_ib_cap {
                    let cap = (indices.len() * 2).max(8192);
                    let desc = D3D11_BUFFER_DESC {
                        ByteWidth: (cap * std::mem::size_of::<u32>()) as u32,
                        Usage: D3D11_USAGE_DYNAMIC,
                        BindFlags: D3D11_BIND_INDEX_BUFFER.0 as u32,
                        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                        ..Default::default()
                    };
                    let mut ib = None;
                    self.device.CreateBuffer(&desc, None, Some(&mut ib))?;
                    self.egui_ib = ib;
                    self.egui_ib_cap = cap;
                }

                if let (Some(ref vb), Some(ref ib)) = (&self.egui_vb, &self.egui_ib) {
                    let mut mv = D3D11_MAPPED_SUBRESOURCE::default();
                    self.ctx
                        .Map(vb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mv))?;
                    std::ptr::copy_nonoverlapping(
                        vertices.as_ptr(),
                        mv.pData as *mut EguiVertex,
                        vertices.len(),
                    );
                    self.ctx.Unmap(vb, 0);

                    let mut mi = D3D11_MAPPED_SUBRESOURCE::default();
                    self.ctx
                        .Map(ib, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mi))?;
                    std::ptr::copy_nonoverlapping(
                        indices.as_ptr(),
                        mi.pData as *mut u32,
                        indices.len(),
                    );
                    self.ctx.Unmap(ib, 0);

                    let stride = std::mem::size_of::<EguiVertex>() as u32;
                    let offset = 0u32;
                    self.ctx.IASetVertexBuffers(
                        0,
                        1,
                        Some(&Some(vb.clone())),
                        Some(&stride),
                        Some(&offset),
                    );
                    self.ctx.IASetIndexBuffer(ib, DXGI_FORMAT_R32_UINT, 0);

                    for cmd in &cmds {
                        let srv_opt = if cmd.tex_id == CAMERA_PREVIEW_TEXTURE_ID {
                            self.processed_srv.clone()
                        } else {
                            self.egui_textures.get(&cmd.tex_id).map(|t| t.srv.clone())
                        };
                        let Some(srv) = srv_opt else {
                            continue;
                        };
                        self.ctx.RSSetScissorRects(Some(&[cmd.clip]));
                        self.ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
                        self.ctx
                            .DrawIndexed(cmd.index_count, cmd.index_start, cmd.vertex_base);
                    }
                }
            }

            self.ctx.PSSetShaderResources(0, Some(&[None]));
            let _ = sc.Present(1, Default::default());
        }
        Ok(())
    }
}

fn create_backbuffer_rtv(
    device: &ID3D11Device,
    sc: &IDXGISwapChain1,
) -> Result<ID3D11RenderTargetView> {
    unsafe {
        let bb: ID3D11Texture2D = sc.GetBuffer(0)?;
        let mut rtv = None;
        device.CreateRenderTargetView(&bb, None, Some(&mut rtv))?;
        rtv.context("CreateRenderTargetView backbuffer failed")
    }
}
