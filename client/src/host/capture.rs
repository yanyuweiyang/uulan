//! Screen capture with DXGI Desktop Duplication, plus GPU colour conversion and scaling to NV12
//! (BT.709 limited range) for the hardware encoder. Nothing leaves the GPU.
//!
//! Without a GPU video processor (no graphics driver: the Microsoft Basic Render Driver, VMs) or
//! with UULAN_SOFTWARE_ENCODE=1, the picture is read back and converted on the CPU instead
//! (`convert_cpu`) for the software encoder.
//!
//! An HDR monitor's desktop comes as FP16 scRGB and is turned into SDR first (hdr.rs).
//!
//! The D3D11 device is created on the adapter that drives the monitor: on hybrid laptops
//! duplicating an output of the other GPU fails with DXGI_ERROR_UNSUPPORTED.

use super::cursor::Shape;
use super::displays::{self, CompositeLayout, Display};
use crate::net::now_us;
use anyhow::{anyhow, Context, Result};
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::rc::Rc;
use std::time::{Duration, Instant};
use windows::core::{s, Interface, PCSTR};
use windows::Win32::Foundation::{E_ACCESSDENIED, RECT};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HDC, HGDIOBJ,
    SRCCOPY,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorInfo, CURSORINFO};

/// NV12 surfaces handed to the encoder in turn (an async encoder may still read the previous ones).
const RING: usize = 6;

struct Shared<T>(T);
unsafe impl<T> Send for Shared<T> {}

/// A D3D11 device and whether it was created with video support.
struct CachedDevice {
    luid: i64,
    video: bool,
    pair: Shared<(ID3D11Device, ID3D11DeviceContext)>,
}

/// The D3D11 device of the last adapter captured from, kept between sessions: creating one
/// costs 100-200 ms (and the first encoder on a fresh device takes twice as long to open), which
/// made every display switch slow. Sessions use it one at a time (see session::PipelineGate).
static DEVICE: std::sync::Mutex<Option<CachedDevice>> = std::sync::Mutex::new(None);

unsafe fn create_device(adapter: &IDXGIAdapter1, video: bool) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut ctx = None;
    let mut flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    if video {
        flags |= D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    }
    // Without video support it only has to duplicate and copy: older feature levels will do.
    let levels: &[D3D_FEATURE_LEVEL] = if video {
        &[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]
    } else {
        &[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_10_0]
    };
    D3D11CreateDevice(
        adapter,
        D3D_DRIVER_TYPE_UNKNOWN,
        None,
        flags,
        Some(levels),
        D3D11_SDK_VERSION,
        Some(&mut device),
        None,
        Some(&mut ctx),
    )
    .context("D3D11CreateDevice on the display's adapter")?;
    let device: ID3D11Device = device.ok_or_else(|| anyhow!("no D3D11 device"))?;
    let ctx = ctx.ok_or_else(|| anyhow!("no D3D11 context"))?;
    // The encoder uses the device from Media Foundation's own threads.
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        let _ = mt.SetMultithreadProtected(true);
    }
    Ok((device, ctx))
}

/// The cached device for `luid` if it is still alive, else a new one: with video support when
/// `want_video` and the adapter has it, else without (the CPU converts). (device, context,
/// reused, has video support).
unsafe fn device_for(
    adapter: &IDXGIAdapter1,
    luid: i64,
    want_video: bool,
) -> Result<(ID3D11Device, ID3D11DeviceContext, bool, bool)> {
    let mut cache = DEVICE.lock().unwrap();
    if let Some(c) = cache.as_ref() {
        let (d, x) = &c.pair.0;
        // A removed device (driver update or reset, TDR) cannot be used again.
        if c.luid == luid && (c.video || !want_video) && d.GetDeviceRemovedReason().is_ok() {
            x.ClearState();
            return Ok((d.clone(), x.clone(), true, c.video));
        }
    }
    *cache = None;
    let (device, ctx, video) = match want_video.then(|| create_device(adapter, true)) {
        Some(Ok((d, c))) => (d, c, true),
        Some(Err(e)) => {
            // No graphics driver (Microsoft Basic Render Driver, VMs): DXGI_ERROR_UNSUPPORTED.
            super::log(format!("no D3D11 video support ({e:#}): capturing without it, the CPU converts"));
            let (d, c) = create_device(adapter, false)?;
            (d, c, false)
        }
        None => {
            let (d, c) = create_device(adapter, false)?;
            (d, c, false)
        }
    };
    *cache = Some(CachedDevice { luid, video, pair: Shared((device.clone(), ctx.clone())) });
    Ok((device, ctx, false, video))
}

/// Where the pointer is drawn into the picture: its cursor handle, top-left corner in `src`,
/// scan-out rotation (so switching between GDI snapshot and DXGI scan-out invalidates it) and
/// the width of its lines.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct PointerAt {
    cursor: usize,
    x: i32,
    y: i32,
    turns: u8,
    stroke: u32,
}

struct DrawnPointer {
    at: PointerAt,
    rect: D3D11_BOX,
    /// The desktop pixels under it, put back before it is drawn anywhere else.
    clean: Vec<u8>,
}

/// The mouse pointer drawn into the picture (the viewer asked for the cursor in the video).
#[derive(Default)]
struct Pointer {
    /// Rendered upright pointer images by cursor handle (None: the cursor couldn't be rendered).
    shapes: HashMap<usize, Option<Rc<Shape>>>,
    /// Pre-rotated pointer images keyed by (cursor handle, scanout_turns) for rotated monitors.
    rotated: HashMap<(usize, u8), Rc<Shape>>,
    drawn: Option<DrawnPointer>,
    /// How wide the images draw the one-pixel lines of the text pointer: the picture is made
    /// smaller with the pointer in it, which would leave little of them (0: not set yet).
    stroke: u32,
    /// 128×128 readback texture for the pixels under the pointer (render() caps shapes at 128).
    staging: Option<(ID3D11Texture2D, DXGI_FORMAT)>,
    /// Rate-limit transient draw failures without permanently disabling cursor_in_video.
    err_logged: bool,
}

struct Vp {
    _en: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    in_size: (u32, u32),
    out_size: (u32, u32),
    format: DXGI_FORMAT,
    rotated: bool,
    input: ID3D11VideoProcessorInputView,
    outs: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next: usize,
}

/// Desktop Duplication refused: the lock screen, the sign-in screen or a UAC prompt is up, and
/// only a SYSTEM process (the system service) may capture that desktop.
#[derive(Debug)]
pub struct SecureDesktop;

impl std::fmt::Display for SecureDesktop {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("the lock screen / UAC prompt is up: only the system service can capture it")
    }
}

impl std::error::Error for SecureDesktop {}

struct CompositeOutput {
    display: Display,
    gdi_name: String,
    output: IDXGIOutput1,
    dup: Option<IDXGIOutputDuplication>,
    rotation: DXGI_MODE_ROTATION,
    same_adapter: bool,
    sec_device: Option<(ID3D11Device, ID3D11DeviceContext)>,
    sec_tex: Option<(ID3D11Texture2D, u32, u32, DXGI_FORMAT)>,
    sec_staging: Option<(ID3D11Texture2D, u32, u32, DXGI_FORMAT)>,
    tonemap: Option<super::hdr::Tonemap>,
    upright: Option<(ID3D11Texture2D, u32, u32)>,
    rot_vp: Option<(
        ID3D11VideoProcessorEnumerator,
        ID3D11VideoProcessor,
        ID3D11VideoProcessorInputView,
        ID3D11VideoProcessorOutputView,
        (u32, u32),
        (u32, u32),
        DXGI_MODE_ROTATION,
    )>,
    retry_at: Option<Instant>,
    lost_logged: bool,
    secure_desktop: bool,
    rot_vp_failed: bool,
    cpu_buf: Vec<u8>,
}

struct CompositeState {
    layout: CompositeLayout,
    outputs: Vec<CompositeOutput>,
    rotator: Option<GpuRotator>,
    rotator_failed: bool,
}

const ROTATE_SHADER: &str = r#"
Texture2D<float4> src : register(t0);
cbuffer Params : register(b0) {
    uint turns;
    uint sw;
    uint sh;
    uint dx;
    uint dy;
    uint3 pad;
};

float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}

float4 ps(float4 pos : SV_Position) : SV_Target {
    int x = int(pos.x) - int(dx);
    int y = int(pos.y) - int(dy);
    int sx = x;
    int sy = y;
    if (turns == 1) {
        sx = y;
        sy = int(sh) - 1 - x;
    } else if (turns == 2) {
        sx = int(sw) - 1 - x;
        sy = int(sh) - 1 - y;
    } else if (turns == 3) {
        sx = int(sw) - 1 - y;
        sy = x;
    }
    sx = clamp(sx, 0, int(sw) - 1);
    sy = clamp(sy, 0, int(sh) - 1);
    return src.Load(int3(sx, sy, 0));
}
"#;

unsafe fn compile_rotate_shader(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    let mut code = None;
    let mut errors = None;
    let r = D3DCompile(
        ROTATE_SHADER.as_ptr() as *const _,
        ROTATE_SHADER.len(),
        PCSTR::null(),
        None,
        None,
        entry,
        target,
        0,
        0,
        &mut code,
        Some(&mut errors),
    );
    if let Err(e) = r {
        let msg = errors
            .map(|b: ID3DBlob| {
                String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()))
                    .into_owned()
            })
            .unwrap_or_default();
        return Err(anyhow!("compiling the rotate shader: {e} {msg}"));
    }
    let b = code.ok_or_else(|| anyhow!("no rotate shader code"))?;
    Ok(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec())
}

/// GPU 3D pixel-shader converter: BGRA -> NV12 (BT.709 studio range) off the GPU Video Engine.
struct Nv12Converter {
    vs: ID3D11VertexShader,
    ps_y: ID3D11PixelShader,
    ps_uv: ID3D11PixelShader,
    params: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    srvs: HashMap<usize, ID3D11ShaderResourceView>,
    ring: Vec<(ID3D11Texture2D, ID3D11RenderTargetView, ID3D11RenderTargetView)>,
    out_size: (u32, u32),
    next: usize,
}

#[repr(C)]
struct Nv12Params {
    /// x = turns (0..=3), y = 1/out_w, z = 1/out_h, w = 0
    info: [f32; 4],
}

const NV12_SHADER: &str = r#"
Texture2D<float4> src : register(t0);
SamplerState smp : register(s0);

cbuffer Params : register(b0) {
    float4 info; // x = quarter-turns clockwise to upright, y = 1/out_w, z = 1/out_h, w = 0
};

struct VsOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VsOut vs(uint id : SV_VertexID) {
    VsOut o;
    float2 p = float2((id << 1) & 2, id & 2);
    o.pos = float4(p * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    o.uv = p;
    return o;
}

float2 map_rot(float2 uv, int turns) {
    if (turns == 1) return float2(uv.y, 1.0 - uv.x);
    if (turns == 2) return float2(1.0 - uv.x, 1.0 - uv.y);
    if (turns == 3) return float2(1.0 - uv.y, uv.x);
    return uv;
}

float ps_y(VsOut i) : SV_Target {
    int turns = int(info.x + 0.5);
    float3 rgb = src.SampleLevel(smp, map_rot(i.uv, turns), 0).rgb;
    float y = (16.0 + 219.0 * dot(rgb, float3(0.2126, 0.7152, 0.0722))) / 255.0;
    return saturate(y);
}

float2 ps_uv(VsOut i) : SV_Target {
    int turns = int(info.x + 0.5);
    float3 rgb = src.SampleLevel(smp, map_rot(i.uv, turns), 0).rgb;
    float cb = (128.0 + 224.0 * dot(rgb, float3(-0.114572, -0.385428, 0.500000))) / 255.0;
    float cr = (128.0 + 224.0 * dot(rgb, float3( 0.500000, -0.454153, -0.045847))) / 255.0;
    return saturate(float2(cb, cr));
}
"#;

unsafe fn compile_nv12_shader(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    let mut code = None;
    let mut errors = None;
    let r = D3DCompile(
        NV12_SHADER.as_ptr() as *const _,
        NV12_SHADER.len(),
        PCSTR::null(),
        None,
        None,
        entry,
        target,
        0,
        0,
        &mut code,
        Some(&mut errors),
    );
    if let Err(e) = r {
        let msg = errors
            .map(|b: ID3DBlob| {
                String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()))
                    .into_owned()
            })
            .unwrap_or_default();
        return Err(anyhow!("compiling NV12 shader: {e} {msg}"));
    }
    let b = code.ok_or_else(|| anyhow!("no NV12 shader code"))?;
    Ok(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec())
}

impl Nv12Converter {
    unsafe fn new(device: &ID3D11Device) -> Result<Self> {
        let support = device.CheckFormatSupport(DXGI_FORMAT_NV12).unwrap_or(0);
        if support & D3D11_FORMAT_SUPPORT_RENDER_TARGET.0 as u32 == 0 {
            return Err(anyhow!("device does not support NV12 render targets"));
        }
        let vs_code = compile_nv12_shader(s!("vs"), s!("vs_4_0"))?;
        let py_code = compile_nv12_shader(s!("ps_y"), s!("ps_4_0"))?;
        let puv_code = compile_nv12_shader(s!("ps_uv"), s!("ps_4_0"))?;
        let mut vs = None;
        device.CreateVertexShader(&vs_code, None, Some(&mut vs)).context("NV12 vs")?;
        let mut ps_y = None;
        device.CreatePixelShader(&py_code, None, Some(&mut ps_y)).context("NV12 ps_y")?;
        let mut ps_uv = None;
        device.CreatePixelShader(&puv_code, None, Some(&mut ps_uv)).context("NV12 ps_uv")?;
        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<Nv12Params>() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let mut params = None;
        device.CreateBuffer(&cb_desc, None, Some(&mut params)).context("NV12 cbuffer")?;
        let sd = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut sampler = None;
        device.CreateSamplerState(&sd, Some(&mut sampler)).context("NV12 sampler")?;
        Ok(Self {
            vs: vs.unwrap(),
            ps_y: ps_y.unwrap(),
            ps_uv: ps_uv.unwrap(),
            params: params.unwrap(),
            sampler: sampler.unwrap(),
            srvs: HashMap::new(),
            ring: Vec::new(),
            out_size: (0, 0),
            next: 0,
        })
    }

    unsafe fn ensure_ring(&mut self, device: &ID3D11Device, out_size: (u32, u32)) -> Result<()> {
        if self.out_size == out_size && !self.ring.is_empty() {
            return Ok(());
        }
        self.ring.clear();
        self.out_size = out_size;
        self.next = 0;
        let mut ring = Vec::with_capacity(RING);
        for _ in 0..RING {
            let mut td = D3D11_TEXTURE2D_DESC {
                Width: out_size.0,
                Height: out_size.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            if device.CreateTexture2D(&td, None, Some(&mut tex)).is_err() {
                td.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
                device.CreateTexture2D(&td, None, Some(&mut tex)).context("NV12 shader output tex")?;
            }
            let tex = tex.unwrap();
            let mk_rtv = |fmt: DXGI_FORMAT| -> Result<ID3D11RenderTargetView> {
                let rd = D3D11_RENDER_TARGET_VIEW_DESC {
                    Format: fmt,
                    ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
                    },
                };
                let mut rtv = None;
                device.CreateRenderTargetView(&tex, Some(&rd), Some(&mut rtv)).context("NV12 plane RTV")?;
                Ok(rtv.unwrap())
            };
            let rtv_y = mk_rtv(DXGI_FORMAT_R8_UNORM)?;
            let rtv_uv = mk_rtv(DXGI_FORMAT_R8G8_UNORM)?;
            ring.push((tex, rtv_y, rtv_uv));
        }
        self.ring = ring;
        Ok(())
    }

    unsafe fn convert(
        &mut self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        out_size: (u32, u32),
        turns: u8,
    ) -> Result<ID3D11Texture2D> {
        let mut sdesc = D3D11_TEXTURE2D_DESC::default();
        src.GetDesc(&mut sdesc);
        if sdesc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 == 0 {
            return Err(anyhow!("capture source lacks SHADER_RESOURCE"));
        }
        self.ensure_ring(device, out_size)?;
        let key = src.as_raw() as usize;
        if !self.srvs.contains_key(&key) {
            if self.srvs.len() > 16 {
                self.srvs.clear();
            }
            let mut srv = None;
            device.CreateShaderResourceView(src, None, Some(&mut srv)).context("NV12 src SRV")?;
            self.srvs.insert(key, srv.unwrap());
        }
        let srv = self.srvs[&key].clone();
        let (tex, rtv_y, rtv_uv) = self.ring[self.next].clone();
        self.next = (self.next + 1) % self.ring.len();

        let params = Nv12Params {
            info: [turns as f32, 1.0 / out_size.0.max(1) as f32, 1.0 / out_size.1.max(1) as f32, 0.0],
        };
        ctx.UpdateSubresource(&self.params, 0, None, &params as *const _ as *const _, 0, 0);
        ctx.IASetInputLayout(None);
        ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        ctx.VSSetShader(&self.vs, None);
        ctx.PSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
        ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
        ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
        ctx.RSSetState(None);
        ctx.OMSetBlendState(None, None, 0xffff_ffff);
        ctx.OMSetDepthStencilState(None, 0);

        // Pass 1: full-res Y plane (R8_UNORM).
        ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: out_size.0 as f32,
            Height: out_size.1 as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }]));
        ctx.OMSetRenderTargets(Some(&[Some(rtv_y)]), None);
        ctx.PSSetShader(&self.ps_y, None);
        ctx.Draw(3, 0);

        // Pass 2: half-res UV plane (R8G8_UNORM).
        ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: (out_size.0 / 2).max(1) as f32,
            Height: (out_size.1 / 2).max(1) as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }]));
        ctx.OMSetRenderTargets(Some(&[Some(rtv_uv)]), None);
        ctx.PSSetShader(&self.ps_uv, None);
        ctx.Draw(3, 0);

        // Unbind RTV/SRV before handing texture to the encoder.
        ctx.OMSetRenderTargets(None, None);
        ctx.PSSetShaderResources(0, Some(&[None]));
        ctx.Flush();
        Ok(tex)
    }
}

/// GPU pixel-shader rotator that blits a rotated desktop surface directly into the composite canvas.
struct GpuRotator {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    params: ID3D11Buffer,
    srvs: HashMap<usize, ID3D11ShaderResourceView>,
    rtv: Option<(usize, ID3D11RenderTargetView)>,
}

impl GpuRotator {
    unsafe fn new(device: &ID3D11Device) -> Result<Self> {
        let vs_code = compile_rotate_shader(s!("vs"), s!("vs_4_0"))?;
        let ps_code = compile_rotate_shader(s!("ps"), s!("ps_4_0"))?;
        let mut vs = None;
        device.CreateVertexShader(&vs_code, None, Some(&mut vs)).context("rotate vertex shader")?;
        let mut ps = None;
        device.CreatePixelShader(&ps_code, None, Some(&mut ps)).context("rotate pixel shader")?;
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: 32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let mut params = None;
        device.CreateBuffer(&desc, None, Some(&mut params)).context("rotate constant buffer")?;
        Ok(Self {
            vs: vs.unwrap(),
            ps: ps.unwrap(),
            params: params.unwrap(),
            srvs: HashMap::new(),
            rtv: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn run(
        &mut self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        sw: u32,
        sh: u32,
        turns: u8,
        canvas: &ID3D11Texture2D,
        dx: u32,
        dy: u32,
        cw: u32,
        ch: u32,
    ) -> Result<()> {
        if cw == 0 || ch == 0 || sw == 0 || sh == 0 {
            return Ok(());
        }
        let src_key = src.as_raw() as usize;
        if !self.srvs.contains_key(&src_key) {
            if self.srvs.len() >= 16 {
                self.srvs.clear();
            }
            let mut srv = None;
            device.CreateShaderResourceView(src, None, Some(&mut srv)).context("rotate shader resource view")?;
            self.srvs.insert(src_key, srv.unwrap());
        }
        let srv = self.srvs.get(&src_key).unwrap().clone();

        let canvas_key = canvas.as_raw() as usize;
        if self.rtv.as_ref().map(|r| r.0) != Some(canvas_key) {
            let mut rtv = None;
            device.CreateRenderTargetView(canvas, None, Some(&mut rtv)).context("rotate render target view")?;
            self.rtv = Some((canvas_key, rtv.unwrap()));
        }
        let rtv = self.rtv.as_ref().unwrap().1.clone();

        let cb: [u32; 8] = [(turns % 4) as u32, sw, sh, dx, dy, 0, 0, 0];
        ctx.UpdateSubresource(&self.params, 0, None, cb.as_ptr() as *const _, 0, 0);
        ctx.IASetInputLayout(None);
        ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        ctx.VSSetShader(&self.vs, None);
        ctx.PSSetShader(&self.ps, None);
        ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
        ctx.PSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
        ctx.RSSetState(None);
        ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
            TopLeftX: dx as f32,
            TopLeftY: dy as f32,
            Width: cw as f32,
            Height: ch as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }]));
        ctx.OMSetBlendState(None, None, 0xffff_ffff);
        ctx.OMSetDepthStencilState(None, 0);
        ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);
        ctx.Draw(3, 0);
        ctx.OMSetRenderTargets(None, None);
        ctx.PSSetShaderResources(0, Some(&[None]));
        Ok(())
    }
}

pub struct Capture {
    pub device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    /// The GPU video processor; None without one (see `software`).
    video: Option<(ID3D11VideoDevice, ID3D11VideoContext)>,
    /// No GPU video processor, or UULAN_SOFTWARE_ENCODE: convert with `convert_cpu` for the
    /// software encoder.
    pub software: bool,
    output: Option<IDXGIOutput1>,
    dup: Option<IDXGIOutputDuplication>,
    wgc: Option<super::wgc::WgcCapture>,
    dxgi_failures: u32,
    monitor_rect: RECT,
    composite: Option<CompositeState>,
    composite_ready: bool,
    retry_at: Option<Instant>,
    rotation: DXGI_MODE_ROTATION,
    /// Our copy of the newest desktop image (the duplication surface must be released quickly).
    src: Option<(ID3D11Texture2D, u32, u32)>,
    src_format: DXGI_FORMAT,
    /// Desktop coordinates of the monitor's top-left corner (where `src` starts).
    origin: (i32, i32),
    /// Draw the mouse pointer into the picture (the viewer asked for F_CURSOR_IN_VIDEO).
    pub cursor_in_video: bool,
    pointer: Pointer,
    /// CPU path: full-size readback texture and the NV12 picture made from it.
    staging: Option<(ID3D11Texture2D, u32, u32, DXGI_FORMAT)>,
    nv12: Vec<u8>,
    /// True when `src` came from GDI snapshot (already rotated to desktop orientation).
    src_rotated: bool,
    vp: Option<Vp>,
    nv12_conv: Option<Nv12Converter>,
    nv12_conv_failed: bool,
    pub vendor: u32,
    pub adapter: String,
    /// Desktop size of the monitor (rotated, physical pixels).
    pub native: (u32, u32),
    qpc_freq: i64,
    /// Last `now_us()` when `AcquireNextFrame(0)` returned `WAIT_TIMEOUT`, proving no desktop
    /// update existed yet at that instant (bounds stale DWM `LastPresentTime` on idle 1-fps ticks).
    last_timeout_us: u64,
    lost_logged: bool,
    /// Capture is lost to the lock screen / a UAC prompt (SecureDesktop), not just paused.
    pub secure_desktop: bool,
    /// For the log: how setup went ("device reused, duplication 40 ms").
    pub setup: String,
    /// `\\.\DISPLAYN` of the monitor (for its HDR settings).
    gdi_name: String,
    /// FP16 -> SDR for an HDR monitor, made when its first FP16 frame comes.
    tonemap: Option<super::hdr::Tonemap>,
    /// Times the desktop changed so far, also the changes we were too slow to take one by one.
    pub updates: u64,
}

impl Capture {
    pub fn new(d: &Display) -> Result<Capture> {
        Self::open(d, false)
    }

    pub(super) fn open(d: &Display, force_wgc: bool) -> Result<Capture> {
        Self::open_inner(d, force_wgc, false)
    }

    /// Opens capture on a dedicated D3D11 device rather than sharing the cached global `DEVICE`,
    /// so concurrent popout sessions do not contend on one immediate context.
    pub(super) fn open_isolated(d: &Display, force_wgc: bool) -> Result<Capture> {
        Self::open_inner(d, force_wgc, true)
    }

    fn open_inner(d: &Display, force_wgc: bool, isolated: bool) -> Result<Capture> {
        unsafe {
            let t0 = Instant::now();
            let (adapter, output) = displays::open(d)
                .ok_or_else(|| super::reason::err(format!("对方电脑的显示器「{}」断开或关掉了，换一块显示器再连", d.name)))?;
            let desc = adapter.GetDesc1()?;
            let name = String::from_utf16_lossy(&desc.Description).trim_end_matches('\0').to_string();
            let luid = ((desc.AdapterLuid.HighPart as i64) << 32) | desc.AdapterLuid.LowPart as i64;
            let want_video = !super::encoder::software_forced();
            let (device, ctx, reused, has_video) = if isolated {
                let (d, c, video) = match want_video.then(|| create_device(&adapter, true)) {
                    Some(Ok((d, c))) => (d, c, true),
                    Some(Err(e)) => {
                        super::log(format!("isolated capture: no D3D11 video support ({e:#}), CPU converts"));
                        let (d, c) = create_device(&adapter, false)?;
                        (d, c, false)
                    }
                    None => {
                        let (d, c) = create_device(&adapter, false)?;
                        (d, c, false)
                    }
                };
                (d, c, false, video)
            } else {
                device_for(&adapter, luid, want_video).map_err(|e| super::reason::no_gpu(&name, &e))?
            };
            let t1 = Instant::now();
            let video = match (want_video && has_video).then(|| (device.cast::<ID3D11VideoDevice>(), ctx.cast::<ID3D11VideoContext>())) {
                Some((Ok(vdev), Ok(vctx))) => Some((vdev, vctx)),
                Some((Err(e), _) | (_, Err(e))) => {
                    super::log(format!("no D3D11 video device ({e}): the CPU converts"));
                    None
                }
                None => None,
            };
            let mut freq = 0i64;
            let _ = QueryPerformanceFrequency(&mut freq);
            let od = output.GetDesc()?;
            let r = od.DesktopCoordinates;
            let mut c = Capture {
                device,
                ctx,
                software: video.is_none(),
                video,
                output: Some(output),
                dup: None,
                wgc: None,
                dxgi_failures: 0,
                monitor_rect: r,
                composite: None,
                composite_ready: false,
                retry_at: None,
                rotation: DXGI_MODE_ROTATION_IDENTITY,
                src: None,
                src_format: DXGI_FORMAT_B8G8R8A8_UNORM,
                origin: (r.left, r.top),
                cursor_in_video: false,
                pointer: Pointer::default(),
                staging: None,
                nv12: Vec::new(),
                src_rotated: false,
                vp: None,
                nv12_conv: None,
                nv12_conv_failed: false,
                vendor: desc.VendorId,
                adapter: name,
                native: ((r.right - r.left) as u32, (r.bottom - r.top) as u32),
                qpc_freq: freq.max(1),
                last_timeout_us: 0,
                lost_logged: false,
                secure_desktop: false,
                setup: String::new(),
                gdi_name: String::from_utf16_lossy(&od.DeviceName).trim_end_matches('\0').to_string(),
                tonemap: None,
                updates: 0,
            };
            super::desktop::follow();
            let mut mode = "duplication";
            if force_wgc {
                c.wgc = Some(super::wgc::WgcCapture::new(&c.device, r, c.native)?);
                mode = "WGC";
            } else if let Err(e) = c.duplicate() {
                if e.is::<SecureDesktop>() {
                    return Err(e);
                }
                match super::wgc::WgcCapture::new(&c.device, r, c.native) {
                    Ok(wgc) => {
                        super::log(format!("capture: DXGI unavailable ({e:#}), fell back to WGC GPU capture"));
                        c.wgc = Some(wgc);
                        mode = "WGC";
                    }
                    Err(we) => {
                        return Err(e.context(format!("Desktop Duplication (and WGC fallback failed: {we:#})")));
                    }
                }
            }
            c.setup = format!(
                "device {} {} ms, {mode} {} ms{}",
                if reused { "reused" } else { "created" },
                (t1 - t0).as_millis(),
                t1.elapsed().as_millis(),
                if c.software { ", CPU conversion" } else { "" }
            );
            Ok(c)
        }
    }

    /// Captures all physical monitors in `layout` into a single upright BGRA composite canvas.
    pub fn new_composite(layout: &CompositeLayout) -> Result<Capture> {
        unsafe {
            let t0 = Instant::now();
            let primary_mon = layout.monitors.iter().find(|m| m.main).unwrap_or(&layout.monitors[0]);
            let (adapter, _) = displays::open(primary_mon)
                .ok_or_else(|| super::reason::err(format!("对方电脑的显示器「{}」断开或关掉了", primary_mon.name)))?;
            let desc = adapter.GetDesc1()?;
            let name = String::from_utf16_lossy(&desc.Description).trim_end_matches('\0').to_string();
            let primary_luid = ((desc.AdapterLuid.HighPart as i64) << 32) | desc.AdapterLuid.LowPart as i64;
            let want_video = !super::encoder::software_forced();
            let (device, ctx, reused, has_video) =
                device_for(&adapter, primary_luid, want_video).map_err(|e| super::reason::no_gpu(&name, &e))?;
            let t1 = Instant::now();
            let video = match (want_video && has_video).then(|| (device.cast::<ID3D11VideoDevice>(), ctx.cast::<ID3D11VideoContext>())) {
                Some((Ok(vdev), Ok(vctx))) => Some((vdev, vctx)),
                Some((Err(e), _) | (_, Err(e))) => {
                    super::log(format!("no D3D11 video device ({e}): the CPU converts"));
                    None
                }
                None => None,
            };
            let mut freq = 0i64;
            let _ = QueryPerformanceFrequency(&mut freq);

            let vw = layout.width();
            let vh = layout.height();
            let canvas_desc = D3D11_TEXTURE2D_DESC {
                Width: vw,
                Height: vh,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut canvas = None;
            device.CreateTexture2D(&canvas_desc, None, Some(&mut canvas)).context("composite canvas texture")?;
            let canvas = canvas.unwrap();
            let mut rtv = None;
            if device.CreateRenderTargetView(&canvas, None, Some(&mut rtv)).is_ok() {
                if let Some(rtv) = rtv {
                    ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
                }
            }

            super::desktop::follow();
            let mut outputs = Vec::with_capacity(layout.monitors.len());
            let mut cross_gpu = 0usize;
            for mon in &layout.monitors {
                let (ad, output) = displays::open(mon)
                    .ok_or_else(|| super::reason::err(format!("对方电脑的显示器「{}」断开或关掉了", mon.name)))?;
                let ad_desc = ad.GetDesc1()?;
                let luid = ((ad_desc.AdapterLuid.HighPart as i64) << 32) | ad_desc.AdapterLuid.LowPart as i64;
                let same_adapter = luid == primary_luid;
                let sec_device = if same_adapter {
                    None
                } else {
                    cross_gpu += 1;
                    Some(create_device(&ad, false).context("secondary GPU D3D11CreateDevice")?)
                };
                let od = output.GetDesc()?;
                let gdi_name = String::from_utf16_lossy(&od.DeviceName).trim_end_matches('\0').to_string();
                let mut co = CompositeOutput {
                    display: mon.clone(),
                    gdi_name,
                    output,
                    dup: None,
                    rotation: DXGI_MODE_ROTATION_IDENTITY,
                    same_adapter,
                    sec_device,
                    sec_tex: None,
                    sec_staging: None,
                    tonemap: None,
                    upright: None,
                    rot_vp: None,
                    retry_at: None,
                    lost_logged: false,
                    secure_desktop: false,
                    rot_vp_failed: false,
                    cpu_buf: Vec::new(),
                };
                if let Err(e) = Self::duplicate_output(&device, &co.output, co.sec_device.as_ref().map(|x| &x.0), &mut co.dup, &mut co.rotation) {
                    return Err(if e.is::<SecureDesktop>() { e } else { e.context("Desktop Duplication (composite)") });
                }
                outputs.push(co);
            }

            let setup = format!(
                "composite {} screens ({}x{}), device {} {} ms, init {} ms{}{}",
                outputs.len(),
                vw,
                vh,
                if reused { "reused" } else { "created" },
                (t1 - t0).as_millis(),
                t1.elapsed().as_millis(),
                if cross_gpu > 0 { ", cross-GPU staging" } else { "" },
                if video.is_none() { ", CPU conversion" } else { "" }
            );
            Ok(Capture {
                device,
                ctx,
                software: video.is_none(),
                video,
                output: None,
                dup: None,
                wgc: None,
                dxgi_failures: 0,
                monitor_rect: layout.virtual_rect,
                composite: Some(CompositeState {
                    layout: layout.clone(),
                    outputs,
                    rotator: None,
                    rotator_failed: false,
                }),
                composite_ready: false,
                retry_at: None,
                rotation: DXGI_MODE_ROTATION_IDENTITY,
                src: Some((canvas, vw, vh)),
                src_format: DXGI_FORMAT_B8G8R8A8_UNORM,
                origin: (layout.virtual_rect.left, layout.virtual_rect.top),
                cursor_in_video: false,
                pointer: Pointer::default(),
                staging: None,
                nv12: Vec::new(),
                src_rotated: true,
                vp: None,
                nv12_conv: None,
                nv12_conv_failed: false,
                vendor: desc.VendorId,
                adapter: name,
                native: (vw, vh),
                qpc_freq: freq.max(1),
                last_timeout_us: 0,
                lost_logged: false,
                secure_desktop: false,
                setup,
                gdi_name: String::new(),
                tonemap: None,
                updates: 0,
            })
        }
    }

    unsafe fn duplicate_output(
        primary: &ID3D11Device,
        output: &IDXGIOutput1,
        sec: Option<&ID3D11Device>,
        dup_slot: &mut Option<IDXGIOutputDuplication>,
        rot_slot: &mut DXGI_MODE_ROTATION,
    ) -> Result<()> {
        *dup_slot = None;
        let dev = sec.unwrap_or(primary);
        let formats: &[DXGI_FORMAT] = if super::hdr::active(output) {
            &[DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM]
        } else {
            &[DXGI_FORMAT_B8G8R8A8_UNORM]
        };
        let dup = match output.cast::<IDXGIOutput5>() {
            Ok(o5) => o5.DuplicateOutput1(dev, 0, formats).or_else(|_| output.DuplicateOutput(dev)),
            Err(_) => output.DuplicateOutput(dev),
        }
        .map_err(|e| {
            if e.code() == E_ACCESSDENIED && !super::system_mode() {
                anyhow::Error::new(SecureDesktop)
            } else {
                super::reason::duplication(e)
            }
        })?;
        *rot_slot = dup.GetDesc().Rotation;
        *dup_slot = Some(dup);
        Ok(())
    }

    unsafe fn duplicate(&mut self) -> Result<()> {
        let Some(output) = self.output.clone() else {
            return Ok(());
        };
        Self::duplicate_output(&self.device, &output, None, &mut self.dup, &mut self.rotation)?;
        if let Ok(od) = output.GetDesc() {
            let r = od.DesktopCoordinates;
            self.native = ((r.right - r.left) as u32, (r.bottom - r.top) as u32);
            self.origin = (r.left, r.top);
        }
        Ok(())
    }

    /// Waits up to `timeout_ms` for a new desktop image. Some(capture time) when one was copied.
    pub fn acquire(&mut self, timeout_ms: u32) -> Result<Option<u64>> {
        if self.composite.is_some() {
            return self.acquire_composite(timeout_ms);
        }
        if self.wgc.is_some() {
            let got = self.wgc.as_mut().unwrap().acquire(timeout_ms)?;
            return match got {
                Some((_frame, tex, size)) => unsafe { self.copy_wgc(&tex, size) },
                None => Ok(None),
            };
        }
        unsafe {
            if self.dup.is_none() {
                // Lost (mode change, UAC / lock screen, exclusive fullscreen): retry every 250 ms.
                if self.retry_at.is_some_and(|t| Instant::now() < t) {
                    std::thread::sleep(Duration::from_millis(timeout_ms.min(20) as u64));
                    return Ok(None);
                }
                // The system host: the lock screen / UAC prompt is on another desktop.
                super::desktop::follow();
                if let Err(e) = self.duplicate() {
                    self.secure_desktop = e.is::<SecureDesktop>();
                    if !self.secure_desktop {
                        self.dxgi_failures = self.dxgi_failures.saturating_add(1);
                        if self.dxgi_failures >= 3 {
                            if let Ok(wgc) = super::wgc::WgcCapture::new(&self.device, self.monitor_rect, self.native) {
                                super::log(format!("capture: DXGI failed {} times ({e:#}), switched to WGC GPU capture", self.dxgi_failures));
                                self.wgc = Some(wgc);
                                self.lost_logged = false;
                                return Ok(None);
                            }
                        }
                    }
                    if !self.lost_logged {
                        super::log(format!("capture unavailable, retrying: {e}"));
                        self.lost_logged = true;
                    }
                    self.retry_at = Some(Instant::now() + Duration::from_millis(250));
                    return Ok(None);
                }
                super::log("capture resumed");
                self.dxgi_failures = 0;
                self.lost_logged = false;
                self.secure_desktop = false;
            }
            let dup = self.dup.clone().unwrap();
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            // Poll instead of blocking: AcquireNextFrame holds the device lock while it waits,
            // which stalls the encoder (it shares this device) until a new frame shows up.
            let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
            let ar = loop {
                match dup.AcquireNextFrame(0, &mut info, &mut res) {
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                        self.last_timeout_us = now_us();
                        let now = Instant::now();
                        if now >= deadline {
                            break Err(e);
                        }
                        std::thread::sleep((deadline - now).min(Duration::from_millis(1)));
                    }
                    r => break r,
                }
            };
            if let Err(e) = ar {
                if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    return Ok(None);
                }
                super::log(format!("capture lost: {e}"));
                self.dup = None;
                self.lost_logged = true;
                return Ok(None);
            }
            let r = self.copy_frame(&info, res);
            let _ = dup.ReleaseFrame();
            r
        }
    }

    fn acquire_composite(&mut self, timeout_ms: u32) -> Result<Option<u64>> {
        unsafe {
            let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
            let Some(canvas) = self.src.as_ref().map(|s| s.0.clone()) else {
                return Ok(None);
            };
            let mut comp = self.composite.take().unwrap();
            let got = loop {
                match self.poll_composite_once(&mut comp, &canvas) {
                    Ok(Some(ts)) => break Ok(Some(ts)),
                    Ok(None) => {
                        let now = Instant::now();
                        if now >= deadline {
                            break Ok(None);
                        }
                        std::thread::sleep((deadline - now).min(Duration::from_millis(1)));
                    }
                    Err(e) => break Err(e),
                }
            };
            self.secure_desktop = comp.outputs.iter().any(|o| o.secure_desktop);
            self.composite = Some(comp);
            got
        }
    }

    unsafe fn poll_composite_once(&mut self, comp: &mut CompositeState, canvas: &ID3D11Texture2D) -> Result<Option<u64>> {
        let mut newest: Option<u64> = None;
        let vrect = comp.layout.virtual_rect;
        for co in &mut comp.outputs {
            if co.dup.is_none() {
                if co.retry_at.is_some_and(|t| Instant::now() < t) {
                    continue;
                }
                super::desktop::follow();
                if let Err(e) = Self::duplicate_output(
                    &self.device,
                    &co.output,
                    co.sec_device.as_ref().map(|x| &x.0),
                    &mut co.dup,
                    &mut co.rotation,
                ) {
                    co.secure_desktop = e.is::<SecureDesktop>();
                    if !co.lost_logged {
                        super::log(format!("composite capture {} unavailable: {e}", co.display.name));
                        co.lost_logged = true;
                    }
                    co.retry_at = Some(Instant::now() + Duration::from_millis(250));
                    continue;
                }
                co.lost_logged = false;
                co.secure_desktop = false;
            }
            let dup = co.dup.clone().unwrap();
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            match dup.AcquireNextFrame(0, &mut info, &mut res) {
                Ok(()) => {
                    let copy_res = if info.LastPresentTime != 0 {
                        self.blit_composite_output(
                            vrect,
                            &mut comp.rotator,
                            &mut comp.rotator_failed,
                            co,
                            canvas,
                            &info,
                            res,
                        )
                    } else {
                        Ok(None)
                    };
                    let _ = dup.ReleaseFrame();
                    if let Some(ts) = copy_res? {
                        newest = Some(newest.map_or(ts, |prev| prev.max(ts)));
                    }
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
                Err(e) => {
                    super::log(format!("composite capture {} lost: {e}", co.display.name));
                    co.dup = None;
                    co.lost_logged = true;
                }
            }
        }
        if newest.is_some() {
            self.pointer.drawn = None;
            self.composite_ready = true;
        }
        Ok(newest)
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn blit_composite_output(
        &mut self,
        vrect: RECT,
        rotator: &mut Option<GpuRotator>,
        rotator_failed: &mut bool,
        co: &mut CompositeOutput,
        canvas: &ID3D11Texture2D,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        res: Option<IDXGIResource>,
    ) -> Result<Option<u64>> {
        self.updates += info.AccumulatedFrames.max(1) as u64;
        let tex: ID3D11Texture2D = res.ok_or_else(|| anyhow!("no desktop surface"))?.cast()?;
        let mut d = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut d);
        let fp16 = d.Format == DXGI_FORMAT_R16G16B16A16_FLOAT;
        let dx = (co.display.rect.left - vrect.left).max(0) as u32;
        let dy = (co.display.rect.top - vrect.top).max(0) as u32;
        let mw = co.display.width();
        let mh = co.display.height();
        let turns = match co.rotation {
            DXGI_MODE_ROTATION_ROTATE90 => 1u8,
            DXGI_MODE_ROTATION_ROTATE180 => 2u8,
            DXGI_MODE_ROTATION_ROTATE270 => 3u8,
            _ => 0u8,
        };

        if co.same_adapter && !fp16 && turns == 0 && d.Width == mw && d.Height == mh {
            self.ctx.CopySubresourceRegion(canvas, 0, dx, dy, 0, &tex, 0, None);
        } else if co.same_adapter {
            let src_bgra = if fp16 {
                let format = DXGI_FORMAT_B8G8R8A8_UNORM;
                if co.sec_tex.as_ref().map(|s| (s.1, s.2, s.3)) != Some((d.Width, d.Height, format)) {
                    if let (Some(r), Some(old)) = (rotator.as_mut(), co.sec_tex.as_ref()) {
                        r.srvs.remove(&(old.0.as_raw() as usize));
                    }
                    let td = D3D11_TEXTURE2D_DESC {
                        Width: d.Width,
                        Height: d.Height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: format,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                        CPUAccessFlags: 0,
                        MiscFlags: 0,
                    };
                    let mut t = None;
                    self.device.CreateTexture2D(&td, None, Some(&mut t)).context("composite hdr tex")?;
                    co.sec_tex = Some((t.unwrap(), d.Width, d.Height, format));
                    co.rot_vp = None;
                }
                let out_tex = co.sec_tex.as_ref().unwrap().0.clone();
                if co.tonemap.is_none() {
                    co.tonemap = Some(super::hdr::Tonemap::new(&self.device, &co.gdi_name)?);
                }
                co.tonemap.as_mut().unwrap().run(&self.device, &self.ctx, &tex, &out_tex, (d.Width, d.Height))?;
                out_tex
            } else {
                tex
            };
            if turns == 0 {
                let src_box = D3D11_BOX { left: 0, top: 0, front: 0, right: d.Width.min(mw), bottom: d.Height.min(mh), back: 1 };
                self.ctx.CopySubresourceRegion(canvas, 0, dx, dy, 0, &src_bgra, 0, Some(&src_box));
            } else {
                let mut rotated_ok = false;
                if !*rotator_failed {
                    let srv_tex = if fp16 {
                        src_bgra.clone()
                    } else {
                        let format = DXGI_FORMAT_B8G8R8A8_UNORM;
                        if co.sec_tex.as_ref().map(|s| (s.1, s.2, s.3)) != Some((d.Width, d.Height, format)) {
                            if let (Some(r), Some(old)) = (rotator.as_mut(), co.sec_tex.as_ref()) {
                                r.srvs.remove(&(old.0.as_raw() as usize));
                            }
                            let td = D3D11_TEXTURE2D_DESC {
                                Width: d.Width,
                                Height: d.Height,
                                MipLevels: 1,
                                ArraySize: 1,
                                Format: format,
                                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                                Usage: D3D11_USAGE_DEFAULT,
                                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                                CPUAccessFlags: 0,
                                MiscFlags: 0,
                            };
                            let mut t = None;
                            self.device.CreateTexture2D(&td, None, Some(&mut t)).context("composite shader rot src")?;
                            co.sec_tex = Some((t.unwrap(), d.Width, d.Height, format));
                            co.rot_vp = None;
                        }
                        let st = co.sec_tex.as_ref().unwrap().0.clone();
                        self.ctx.CopyResource(&st, &src_bgra);
                        st
                    };
                    let (cw, ch) = if turns % 2 == 1 {
                        (d.Height.min(mw), d.Width.min(mh))
                    } else {
                        (d.Width.min(mw), d.Height.min(mh))
                    };
                    let rot_res = (|| -> Result<()> {
                        if rotator.is_none() {
                            *rotator = Some(GpuRotator::new(&self.device)?);
                        }
                        rotator
                            .as_mut()
                            .unwrap()
                            .run(&self.device, &self.ctx, &srv_tex, d.Width, d.Height, turns, canvas, dx, dy, cw, ch)
                    })();
                    match rot_res {
                        Ok(()) => rotated_ok = true,
                        Err(e) => {
                            super::log(format!(
                                "composite capture {}: GPU shader rotation unavailable ({e:#}), falling back",
                                co.display.name
                            ));
                            *rotator_failed = true;
                            *rotator = None;
                        }
                    }
                }
                if !rotated_ok {
                    if !co.rot_vp_failed && self.video.is_some() {
                        if let Err(e) = Self::try_rotate_gpu(&self.device, &self.ctx, self.video.as_ref().unwrap(), co, &src_bgra, fp16, d.Width, d.Height, mw, mh, canvas, dx, dy) {
                            super::log(format!(
                                "composite capture {}: GPU rotation unavailable ({e:#}), falling back to staging rotation",
                                co.display.name
                            ));
                            co.rot_vp_failed = true;
                            co.rot_vp = None;
                            Self::upload_via_staging(&self.device, &self.ctx, &src_bgra, d.Width, d.Height, turns, canvas, dx, dy, mw, mh, &mut co.sec_staging, &mut co.cpu_buf)?;
                        }
                    } else {
                        Self::upload_via_staging(&self.device, &self.ctx, &src_bgra, d.Width, d.Height, turns, canvas, dx, dy, mw, mh, &mut co.sec_staging, &mut co.cpu_buf)?;
                    }
                }
            }
        } else if let Some((sdev, sctx)) = co.sec_device.clone() {
            let src_bgra = if fp16 {
                let format = DXGI_FORMAT_B8G8R8A8_UNORM;
                if co.sec_tex.as_ref().map(|s| (s.1, s.2, s.3)) != Some((d.Width, d.Height, format)) {
                    let td = D3D11_TEXTURE2D_DESC {
                        Width: d.Width,
                        Height: d.Height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: format,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                        CPUAccessFlags: 0,
                        MiscFlags: 0,
                    };
                    let mut t = None;
                    sdev.CreateTexture2D(&td, None, Some(&mut t)).context("cross-gpu hdr tex")?;
                    co.sec_tex = Some((t.unwrap(), d.Width, d.Height, format));
                }
                let out_tex = co.sec_tex.as_ref().unwrap().0.clone();
                if co.tonemap.is_none() {
                    co.tonemap = Some(super::hdr::Tonemap::new(&sdev, &co.gdi_name)?);
                }
                co.tonemap.as_mut().unwrap().run(&sdev, &sctx, &tex, &out_tex, (d.Width, d.Height))?;
                out_tex
            } else {
                tex
            };
            Self::upload_via_staging_ctx(&sdev, &sctx, &self.ctx, &src_bgra, d.Width, d.Height, turns, canvas, dx, dy, mw, mh, &mut co.sec_staging, &mut co.cpu_buf)?;
        }

        let mut now = 0i64;
        let _ = QueryPerformanceCounter(&mut now);
        let age_us = ((now - info.LastPresentTime).max(0) as i128 * 1_000_000 / self.qpc_freq as i128) as u64;
        let now_local = now_us();
        let last_timeout = std::mem::take(&mut self.last_timeout_us);
        // If AcquireNextFrame(0) timed out moments ago, no frame existed yet then; clamp stale
        // idle DWM LastPresentTime values so 1-fps idle updates don't inflate reported latency.
        let max_age = if last_timeout != 0 {
            now_local.saturating_sub(last_timeout).min(100_000)
        } else {
            100_000
        };
        Ok(Some(now_local.saturating_sub(age_us.min(max_age))))
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn try_rotate_gpu(
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        (vdev, vctx): &(ID3D11VideoDevice, ID3D11VideoContext),
        co: &mut CompositeOutput,
        src_bgra: &ID3D11Texture2D,
        fp16: bool,
        sw: u32,
        sh: u32,
        mw: u32,
        mh: u32,
        canvas: &ID3D11Texture2D,
        dx: u32,
        dy: u32,
    ) -> Result<()> {
        let need_rebuild = co.rot_vp.as_ref().map(|r| (r.4, r.5, r.6)) != Some(((sw, sh), (mw, mh), co.rotation))
            || co.upright.as_ref().map(|u| (u.1, u.2)) != Some((mw, mh));
        if need_rebuild {
            co.rot_vp = None;
            let ud = D3D11_TEXTURE2D_DESC {
                Width: mw,
                Height: mh,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut ut = None;
            device.CreateTexture2D(&ud, None, Some(&mut ut)).context("composite upright tex")?;
            co.upright = Some((ut.unwrap(), mw, mh));
        }
        let stable = if fp16 {
            src_bgra.clone()
        } else {
            if co.sec_tex.as_ref().map(|s| (s.1, s.2, s.3)) != Some((sw, sh, DXGI_FORMAT_B8G8R8A8_UNORM)) {
                let td = D3D11_TEXTURE2D_DESC {
                    Width: sw,
                    Height: sh,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut t = None;
                device.CreateTexture2D(&td, None, Some(&mut t)).context("composite rot src")?;
                co.sec_tex = Some((t.unwrap(), sw, sh, DXGI_FORMAT_B8G8R8A8_UNORM));
                co.rot_vp = None;
            }
            let stex = co.sec_tex.as_ref().unwrap().0.clone();
            ctx.CopyResource(&stex, src_bgra);
            stex
        };
        if co.rot_vp.is_none() {
            let cd = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                InputWidth: sw,
                InputHeight: sh,
                OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                OutputWidth: mw,
                OutputHeight: mh,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
            };
            let en = vdev.CreateVideoProcessorEnumerator(&cd).context("rot VP enumerator")?;
            let fmt_sup = en.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM).context("rot VP format")?;
            let need = (D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 | D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0) as u32;
            anyhow::ensure!(fmt_sup & need == need, "BGRA VideoProcessor rotation unsupported (flags=0x{fmt_sup:x})");
            let vp = vdev.CreateVideoProcessor(&en, 0).context("rot CreateVideoProcessor")?;
            let ivd = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
            };
            let mut iv = None;
            vdev.CreateVideoProcessorInputView(&stable, &en, &ivd, Some(&mut iv)).context("rot VP input view")?;
            let ovd = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let mut ov = None;
            vdev.CreateVideoProcessorOutputView(&co.upright.as_ref().unwrap().0, &en, &ovd, Some(&mut ov)).context("rot VP output view")?;
            vctx.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            let srect = RECT { left: 0, top: 0, right: sw as i32, bottom: sh as i32 };
            let drect = RECT { left: 0, top: 0, right: mw as i32, bottom: mh as i32 };
            vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&srect));
            vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&drect));
            vctx.VideoProcessorSetOutputTargetRect(&vp, false, None);
            let rot = match co.rotation {
                DXGI_MODE_ROTATION_ROTATE90 => D3D11_VIDEO_PROCESSOR_ROTATION_90,
                DXGI_MODE_ROTATION_ROTATE180 => D3D11_VIDEO_PROCESSOR_ROTATION_180,
                DXGI_MODE_ROTATION_ROTATE270 => D3D11_VIDEO_PROCESSOR_ROTATION_270,
                _ => D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY,
            };
            vctx.VideoProcessorSetStreamRotation(&vp, 0, true, rot);
            co.rot_vp = Some((en, vp, iv.unwrap(), ov.unwrap(), (sw, sh), (mw, mh), co.rotation));
        }
        let (_, vp, iv, ov, _, _, _) = co.rot_vp.as_ref().unwrap();
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: ManuallyDrop::new(Some(iv.clone())),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        };
        let r = vctx.VideoProcessorBlt(vp, ov, 0, std::slice::from_ref(&stream));
        ManuallyDrop::drop(&mut stream.pInputSurface);
        r.context("composite rotate blt")?;
        ctx.CopySubresourceRegion(canvas, 0, dx, dy, 0, &co.upright.as_ref().unwrap().0, 0, None);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn upload_via_staging(
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        sw: u32,
        sh: u32,
        turns: u8,
        canvas: &ID3D11Texture2D,
        dx: u32,
        dy: u32,
        mw: u32,
        mh: u32,
        staging_slot: &mut Option<(ID3D11Texture2D, u32, u32, DXGI_FORMAT)>,
        cpu_buf: &mut Vec<u8>,
    ) -> Result<()> {
        Self::upload_via_staging_ctx(dev, ctx, ctx, src, sw, sh, turns, canvas, dx, dy, mw, mh, staging_slot, cpu_buf)
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn upload_via_staging_ctx(
        src_dev: &ID3D11Device,
        src_ctx: &ID3D11DeviceContext,
        dst_ctx: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        sw: u32,
        sh: u32,
        turns: u8,
        canvas: &ID3D11Texture2D,
        dx: u32,
        dy: u32,
        mw: u32,
        mh: u32,
        staging_slot: &mut Option<(ID3D11Texture2D, u32, u32, DXGI_FORMAT)>,
        cpu_buf: &mut Vec<u8>,
    ) -> Result<()> {
        let fmt = DXGI_FORMAT_B8G8R8A8_UNORM;
        if staging_slot.as_ref().map(|s| (s.1, s.2, s.3)) != Some((sw, sh, fmt)) {
            let td = D3D11_TEXTURE2D_DESC {
                Width: sw,
                Height: sh,
                MipLevels: 1,
                ArraySize: 1,
                Format: fmt,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut t = None;
            src_dev.CreateTexture2D(&td, None, Some(&mut t)).context("composite staging")?;
            *staging_slot = Some((t.unwrap(), sw, sh, fmt));
        }
        let st = staging_slot.as_ref().unwrap().0.clone();
        src_ctx.CopyResource(&st, src);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        src_ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).context("map composite staging")?;
        let pitch = m.RowPitch as usize;
        let pixels = std::slice::from_raw_parts(m.pData as *const u8, pitch * (sh as usize - 1) + sw as usize * 4);
        if turns == 0 {
            let cw = sw.min(mw);
            let ch = sh.min(mh);
            let dst_box = D3D11_BOX { left: dx, top: dy, front: 0, right: dx + cw, bottom: dy + ch, back: 1 };
            dst_ctx.UpdateSubresource(canvas, 0, Some(&dst_box), pixels.as_ptr() as *const _, m.RowPitch, 0);
        } else {
            let (uw, uh) = crate::pixels::rotate_bgra_into(pixels, pitch, (sw, sh), turns, cpu_buf);
            let cw = uw.min(mw);
            let ch = uh.min(mh);
            let dst_box = D3D11_BOX { left: dx, top: dy, front: 0, right: dx + cw, bottom: dy + ch, back: 1 };
            dst_ctx.UpdateSubresource(canvas, 0, Some(&dst_box), cpu_buf.as_ptr() as *const _, uw * 4, 0);
        }
        src_ctx.Unmap(&st, 0);
        Ok(())
    }

    unsafe fn copy_frame(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO, res: Option<IDXGIResource>) -> Result<Option<u64>> {
        // Pointer-only updates carry no new image.
        if info.LastPresentTime == 0 {
            return Ok(None);
        }
        self.updates += info.AccumulatedFrames.max(1) as u64;
        let tex: ID3D11Texture2D = res.ok_or_else(|| anyhow!("no desktop surface"))?.cast()?;
        let mut d = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut d);
        // An HDR monitor's FP16 image is kept as the SDR BGRA one made from it.
        let fp16 = d.Format == DXGI_FORMAT_R16G16B16A16_FLOAT;
        let format = if fp16 { DXGI_FORMAT_B8G8R8A8_UNORM } else { d.Format };
        if self.src.as_ref().map(|s| (s.1, s.2)) != Some((d.Width, d.Height)) || self.src_format != format {
            self.vp = None;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: d.Width,
                Height: d.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut t = None;
            self.device.CreateTexture2D(&desc, None, Some(&mut t)).context("capture copy texture")?;
            self.src = Some((t.unwrap(), d.Width, d.Height));
            self.src_format = format;
        }
        let src = self.src.as_ref().unwrap().0.clone();
        if fp16 {
            if self.tonemap.is_none() {
                self.tonemap = Some(super::hdr::Tonemap::new(&self.device, &self.gdi_name)?);
                super::log(format!("{} is in HDR mode: its FP16 desktop is turned into SDR", self.gdi_name));
            }
            self.tonemap.as_mut().unwrap().run(&self.device, &self.ctx, &tex, &src, (d.Width, d.Height))?;
        } else {
            self.ctx.CopyResource(&src, &tex);
        }
        self.src_rotated = false;
        self.pointer.drawn = None; // a fresh picture: the pointer isn't in it
        let mut now = 0i64;
        let _ = QueryPerformanceCounter(&mut now);
        let age_us = ((now - info.LastPresentTime).max(0) as i128 * 1_000_000 / self.qpc_freq as i128) as u64;
        let now_local = now_us();
        let last_timeout = std::mem::take(&mut self.last_timeout_us);
        // If AcquireNextFrame(0) timed out moments ago, no frame existed yet then; clamp stale
        // idle DWM LastPresentTime values so 1-fps idle updates don't inflate reported latency.
        let max_age = if last_timeout != 0 {
            now_local.saturating_sub(last_timeout).min(100_000)
        } else {
            100_000
        };
        Ok(Some(now_local.saturating_sub(age_us.min(max_age))))
    }

    unsafe fn copy_wgc(&mut self, tex: &ID3D11Texture2D, size: (u32, u32)) -> Result<Option<u64>> {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut d);
        let cw = size.0.min(d.Width).max(1);
        let ch = size.1.min(d.Height).max(1);
        let format = DXGI_FORMAT_B8G8R8A8_UNORM;
        if self.src.as_ref().map(|s| (s.1, s.2)) != Some((cw, ch)) || self.src_format != format {
            self.vp = None;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: cw,
                Height: ch,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut t = None;
            self.device.CreateTexture2D(&desc, None, Some(&mut t)).context("wgc copy texture")?;
            self.src = Some((t.unwrap(), cw, ch));
            self.src_format = format;
        }
        let src = self.src.as_ref().unwrap().0.clone();
        if d.Width == cw && d.Height == ch {
            self.ctx.CopyResource(&src, tex);
        } else {
            let bx = D3D11_BOX { left: 0, top: 0, front: 0, right: cw, bottom: ch, back: 1 };
            self.ctx.CopySubresourceRegion(&src, 0, 0, 0, 0, tex, 0, Some(&bx));
        }
        self.native = (cw, ch);
        self.src_rotated = true;
        self.pointer.drawn = None;
        self.updates += 1;
        Ok(Some(now_us()))
    }

    pub fn has_image(&self) -> bool {
        self.src.is_some() && (self.composite.is_none() || self.composite_ready)
    }

    /// Quarter turns clockwise needed to make `src` upright (0 when already upright or GDI snapshot).
    fn scanout_turns(&self) -> u8 {
        if self.src_rotated {
            return 0;
        }
        match self.rotation {
            DXGI_MODE_ROTATION_ROTATE90 => 1,
            DXGI_MODE_ROTATION_ROTATE180 => 2,
            DXGI_MODE_ROTATION_ROTATE270 => 3,
            _ => 0,
        }
    }

    /// The pointer as it should be drawn now, already oriented into `src`'s coordinates; None when
    /// it is hidden, on another monitor, or `src` is a non-BGRA picture.
    unsafe fn pointer_now(&mut self) -> Option<(PointerAt, Rc<Shape>)> {
        let (sw, sh) = self.src.as_ref().map(|s| (s.1 as i32, s.2 as i32))?;
        let bgra = self.src_format == DXGI_FORMAT_B8G8R8A8_UNORM || self.src_format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB;
        if !bgra {
            return None;
        }
        let mut ci = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
        GetCursorInfo(&mut ci).ok()?;
        let cursor = super::mouse::visible(&ci)?;
        let key = cursor.0 as usize;
        let stroke = self.pointer.stroke;
        if self.pointer.shapes.len() > 64 {
            self.pointer.shapes.clear();
            self.pointer.rotated.clear();
        }
        let base = self
            .pointer
            .shapes
            .entry(key)
            .or_insert_with(|| super::mouse::render(cursor, 1.0, stroke).map(Rc::new))
            .clone()?;
        let ux = ci.ptScreenPos.x - self.origin.0 - base.hot.0 as i32;
        let uy = ci.ptScreenPos.y - self.origin.1 - base.hot.1 as i32;
        let turns = self.scanout_turns();
        let (x, y, rw, rh) = match turns {
            1 => (uy, sh - ux - base.w as i32, base.h as i32, base.w as i32),
            2 => (sw - ux - base.w as i32, sh - uy - base.h as i32, base.w as i32, base.h as i32),
            3 => (sw - uy - base.h as i32, ux, base.h as i32, base.w as i32),
            _ => (ux, uy, base.w as i32, base.h as i32),
        };
        if x >= sw || y >= sh || x + rw <= 0 || y + rh <= 0 {
            return None;
        }
        let shape = if turns == 0 {
            base
        } else {
            self.pointer
                .rotated
                .entry((key, turns))
                .or_insert_with(|| {
                    let (bgra, w, h) = crate::pixels::rotate_bgra(&base.bgra, base.w as usize * 4, (base.w, base.h), 4 - turns);
                    Rc::new(Shape { w, h, hot: (0, 0), bgra })
                })
                .clone()
        };
        Some((PointerAt { cursor: key, x, y, turns, stroke }, shape))
    }

    /// The pointer moved or changed since it was last drawn into the picture: time for a new
    /// frame even though the desktop image didn't change (Desktop Duplication pointer updates).
    pub fn pointer_moved(&mut self) -> bool {
        if !self.cursor_in_video || self.src.is_none() {
            return false;
        }
        let now = unsafe { self.pointer_now() }.map(|p| p.0);
        now != self.pointer.drawn.as_ref().map(|d| d.at)
    }

    /// Puts the pointer into `src` where it is now (and the desktop back where it was), for a
    /// picture of `w`×`h`.
    fn update_pointer(&mut self, w: u32, h: u32) {
        if !self.cursor_in_video {
            return;
        }
        let desktop = self.src.as_ref().map_or(0, |s| s.1.max(s.2));
        let stroke = crate::pixels::stroke_for(desktop, w.max(h));
        if stroke != self.pointer.stroke {
            self.pointer.stroke = stroke;
            self.pointer.shapes.clear();
            self.pointer.rotated.clear();
        }
        match unsafe { self.draw_pointer() } {
            Ok(()) => self.pointer.err_logged = false,
            Err(e) => {
                // Transient GPU/readback failure: keep cursor_in_video enabled so the next frame retries.
                if !self.pointer.err_logged {
                    super::log(format!("cursor in video: drawing the pointer failed (will retry): {e:#}"));
                    self.pointer.err_logged = true;
                }
            }
        }
    }

    unsafe fn draw_pointer(&mut self) -> Result<()> {
        let want = self.pointer_now();
        if want.as_ref().map(|w| w.0) == self.pointer.drawn.as_ref().map(|d| d.at) {
            return Ok(());
        }
        let Some((src, sw, sh)) = self.src.clone() else { return Ok(()) };
        if let Some(d) = self.pointer.drawn.take() {
            let pitch = (d.rect.right - d.rect.left) * 4;
            self.ctx.UpdateSubresource(&src, 0, Some(&d.rect), d.clean.as_ptr() as *const _, pitch, 0);
        }
        let Some((at, shape)) = want else { return Ok(()) };
        let (x0, y0) = (at.x.max(0) as u32, at.y.max(0) as u32);
        let x1 = ((at.x + shape.w as i32).max(0) as u32).min(sw);
        let y1 = ((at.y + shape.h as i32).max(0) as u32).min(sh);
        if x1 <= x0 || y1 <= y0 {
            return Ok(());
        }
        let (rw, rh) = (x1 - x0, y1 - y0);
        if self.pointer.staging.as_ref().map(|s| s.1) != Some(self.src_format) {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: 128,
                Height: 128,
                MipLevels: 1,
                ArraySize: 1,
                Format: self.src_format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut t = None;
            self.device.CreateTexture2D(&desc, None, Some(&mut t)).context("pointer readback texture")?;
            self.pointer.staging = Some((t.unwrap(), self.src_format));
        }
        let staging = self.pointer.staging.as_ref().unwrap().0.clone();
        let rect = D3D11_BOX { left: x0, top: y0, front: 0, right: x1, bottom: y1, back: 1 };
        self.ctx.CopySubresourceRegion(&staging, 0, 0, 0, 0, &src, 0, Some(&rect));
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        self.ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m)).context("map pointer readback")?;
        let row = (rw * 4) as usize;
        let mut clean = vec![0u8; row * rh as usize];
        for y in 0..rh as usize {
            let line = std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), row);
            clean[y * row..(y + 1) * row].copy_from_slice(line);
        }
        self.ctx.Unmap(&staging, 0);
        let mut patch = clean.clone();
        let offset = ((x0 as i32 - at.x) as u32, (y0 as i32 - at.y) as u32);
        crate::pixels::blend_pointer(&mut patch, (rw, rh), &shape.bgra, shape.w, offset);
        self.ctx.UpdateSubresource(&src, 0, Some(&rect), patch.as_ptr() as *const _, rw * 4, 0);
        self.pointer.drawn = Some(DrawnPointer { at, rect, clean });
        Ok(())
    }

    /// The newest desktop image as NV12 of `w`×`h` in memory, converted on the CPU (no GPU video
    /// processor, see `software`). Valid until the next call.
    pub fn convert_cpu(&mut self, w: u32, h: u32) -> Result<&[u8]> {
        unsafe {
            let (src, sw, sh) = self.src.clone().ok_or_else(|| anyhow!("no desktop image yet"))?;
            self.update_pointer(w, h);
            if self.src_format != DXGI_FORMAT_B8G8R8A8_UNORM && self.src_format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB {
                return Err(anyhow!("desktop image format {:?} is not BGRA", self.src_format));
            }
            if self.staging.as_ref().map(|s| (s.1, s.2, s.3)) != Some((sw, sh, self.src_format)) {
                self.staging = None;
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: sw,
                    Height: sh,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: self.src_format,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut t = None;
                self.device.CreateTexture2D(&desc, None, Some(&mut t)).context("readback texture")?;
                self.staging = Some((t.unwrap(), sw, sh, self.src_format));
            }
            let staging = self.staging.as_ref().unwrap().0.clone();
            self.ctx.CopyResource(&staging, &src);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m)).context("map readback texture")?;
            let pitch = m.RowPitch as usize;
            let pixels = std::slice::from_raw_parts(m.pData as *const u8, pitch * (sh as usize - 1) + sw as usize * 4);
            // Desktop Duplication hands out the unrotated scan-out image of a rotated monitor.
            let turns = self.scanout_turns();
            if turns == 0 {
                crate::pixels::bgra_to_nv12(pixels, pitch, (sw, sh), (w, h), &mut self.nv12);
            } else {
                let (upright, uw, uh) = crate::pixels::rotate_bgra(pixels, pitch, (sw, sh), turns);
                crate::pixels::bgra_to_nv12(&upright, uw as usize * 4, (uw, uh), (w, h), &mut self.nv12);
            }
            self.ctx.Unmap(&staging, 0);
            Ok(&self.nv12)
        }
    }

    /// Cold-start GDI screen snapshot when Desktop Duplication has no initial dirty frame yet.
    pub fn snapshot(&mut self) -> Result<Option<u64>> {
        unsafe {
            let r = if let Some(comp) = &self.composite {
                comp.layout.virtual_rect
            } else if let Some(output) = &self.output {
                output.GetDesc()?.DesktopCoordinates
            } else {
                return Ok(None);
            };
            let w = (r.right - r.left).max(0) as u32;
            let h = (r.bottom - r.top).max(0) as u32;
            if w == 0 || h == 0 {
                return Ok(None);
            }
            struct DcGuard(HDC);
            impl Drop for DcGuard {
                fn drop(&mut self) {
                    unsafe {
                        let _ = ReleaseDC(None, self.0);
                    }
                }
            }
            struct MemDcGuard(HDC);
            impl Drop for MemDcGuard {
                fn drop(&mut self) {
                    unsafe {
                        let _ = DeleteDC(self.0);
                    }
                }
            }
            struct BmpGuard(HDC, HGDIOBJ, HGDIOBJ);
            impl Drop for BmpGuard {
                fn drop(&mut self) {
                    unsafe {
                        let _ = SelectObject(self.0, self.1);
                        let _ = DeleteObject(self.2);
                    }
                }
            }

            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                anyhow::bail!("GetDC(None) failed");
            }
            let _screen_guard = DcGuard(screen_dc);
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_invalid() {
                anyhow::bail!("CreateCompatibleDC failed");
            }
            let _mem_guard = MemDcGuard(mem_dc);

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32), // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let hbmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .context("CreateDIBSection")?;
            let old = SelectObject(mem_dc, hbmp);
            let _bmp_guard = BmpGuard(mem_dc, old, hbmp.into());
            BitBlt(mem_dc, 0, 0, w as i32, h as i32, screen_dc, r.left, r.top, SRCCOPY | CAPTUREBLT)
                .context("BitBlt")?;
            if bits.is_null() {
                anyhow::bail!("CreateDIBSection returned null bits");
            }

            if self.src.as_ref().map(|s| (s.1, s.2)) != Some((w, h)) {
                self.vp = None;
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut t = None;
                self.device.CreateTexture2D(&desc, None, Some(&mut t)).context("snapshot texture")?;
                self.src = Some((t.unwrap(), w, h));
                self.src_format = DXGI_FORMAT_B8G8R8A8_UNORM;
            }
            self.ctx
                .UpdateSubresource(&self.src.as_ref().unwrap().0, 0, None, bits, w * 4, 0);
            self.src_rotated = true;
            if self.composite.is_some() {
                self.composite_ready = true;
            }
            self.pointer.drawn = None;
            Ok(Some(now_us()))
        }
    }

    /// Converts (or directly returns) the newest desktop image as `B8G8R8A8_UNORM` of `w`×`h` for RIV.
    pub fn convert_bgra(&mut self, w: u32, h: u32) -> Result<ID3D11Texture2D> {
        unsafe {
            let (sw, sh) = self.src.as_ref().map(|s| (s.1, s.2)).ok_or_else(|| anyhow!("no desktop image yet"))?;
            self.update_pointer(w, h);
            let bgra = self.src_format == DXGI_FORMAT_B8G8R8A8_UNORM
                || self.src_format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB;
            if bgra && !self.src_rotated && sw == w && sh == h {
                return Ok(self.src.as_ref().unwrap().0.clone());
            }
            let vctx = self.video.as_ref().map(|v| v.1.clone()).ok_or_else(|| anyhow!("no GPU video processor"))?;
            let format = DXGI_FORMAT_B8G8R8A8_UNORM;
            let rotated = self.src_rotated;
            if self.vp.as_ref().map(|v| (v.in_size, v.out_size, v.format, v.rotated))
                != Some(((sw, sh), (w, h), format, rotated))
            {
                self.vp = None;
                self.vp = Some(self.make_vp((sw, sh), (w, h), format, rotated)?);
            }
            let vp = self.vp.as_mut().unwrap();
            let (tex, view) = vp.outs[vp.next].clone();
            vp.next = (vp.next + 1) % vp.outs.len();
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: ManuallyDrop::new(Some(vp.input.clone())),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            };
            let r = vctx.VideoProcessorBlt(&vp.vp, &view, 0, std::slice::from_ref(&stream));
            ManuallyDrop::drop(&mut stream.pInputSurface);
            r.context("VideoProcessorBlt (BGRA)")?;
            Ok(tex)
        }
    }

    /// Converts the newest desktop image to NV12 or AYUV (`chroma_444`) of `w`×`h` for the encoder.
    pub fn convert(&mut self, w: u32, h: u32, chroma_444: bool) -> Result<ID3D11Texture2D> {
        unsafe {
            let (sw, sh) = self.src.as_ref().map(|s| (s.1, s.2)).ok_or_else(|| anyhow!("no desktop image yet"))?;
            self.update_pointer(w, h);
            // Prefer the 3D pixel-shader converter for NV12 to keep the GPU Video Engine free for NVENC/QSV.
            if !chroma_444 && !self.nv12_conv_failed {
                if self.nv12_conv.is_none() {
                    match Nv12Converter::new(&self.device) {
                        Ok(c) => self.nv12_conv = Some(c),
                        Err(e) => {
                            super::log(format!("capture: NV12 3D shader unavailable ({e:#}), using VideoProcessor"));
                            self.nv12_conv_failed = true;
                        }
                    }
                }
                if let Some(conv) = self.nv12_conv.as_mut() {
                    let src_tex = self.src.as_ref().unwrap().0.clone();
                    let turns = if self.src_rotated {
                        0
                    } else {
                        match self.rotation {
                            DXGI_MODE_ROTATION_ROTATE90 => 1,
                            DXGI_MODE_ROTATION_ROTATE180 => 2,
                            DXGI_MODE_ROTATION_ROTATE270 => 3,
                            _ => 0,
                        }
                    };
                    match conv.convert(&self.device, &self.ctx, &src_tex, (w, h), turns) {
                        Ok(tex) => return Ok(tex),
                        Err(e) => {
                            super::log(format!("capture: NV12 3D shader convert failed ({e:#}), falling back to VideoProcessor"));
                            self.nv12_conv = None;
                            self.nv12_conv_failed = true;
                        }
                    }
                }
            }
            let vctx = self.video.as_ref().map(|v| v.1.clone()).ok_or_else(|| anyhow!("no GPU video processor"))?;
            let format = if chroma_444 { DXGI_FORMAT_AYUV } else { DXGI_FORMAT_NV12 };
            let rotated = self.src_rotated;
            if self.vp.as_ref().map(|v| (v.in_size, v.out_size, v.format, v.rotated))
                != Some(((sw, sh), (w, h), format, rotated))
            {
                self.vp = None;
                self.vp = Some(self.make_vp((sw, sh), (w, h), format, rotated)?);
            }
            let vp = self.vp.as_mut().unwrap();
            let (tex, view) = vp.outs[vp.next].clone();
            vp.next = (vp.next + 1) % vp.outs.len();
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: ManuallyDrop::new(Some(vp.input.clone())),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            };
            let r = vctx.VideoProcessorBlt(&vp.vp, &view, 0, std::slice::from_ref(&stream));
            ManuallyDrop::drop(&mut stream.pInputSurface);
            r.context("VideoProcessorBlt")?;
            // The encoder reads this surface from its own context: submit our copy + conversion
            // now, or they sit in the immediate context until something else flushes it.
            self.ctx.Flush();
            Ok(tex)
        }
    }

    /// Whether the video processor can write `format` (AYUV for 4:4:4) at `out` from the desktop
    /// image. Some GPUs encode 4:4:4 but can't convert to it.
    pub fn can_output(&self, format: DXGI_FORMAT, out: (u32, u32)) -> bool {
        let Some((vdev, _)) = &self.video else { return false };
        unsafe {
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                InputWidth: self.native.0,
                InputHeight: self.native.1,
                OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                OutputWidth: out.0,
                OutputHeight: out.1,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let Ok(en) = vdev.CreateVideoProcessorEnumerator(&desc) else { return false };
            en.CheckVideoProcessorFormat(format)
                .is_ok_and(|f| f & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 != 0)
        }
    }

    unsafe fn make_vp(&self, in_size: (u32, u32), out_size: (u32, u32), format: DXGI_FORMAT, rotated: bool) -> Result<Vp> {
        let (vdev, vctx) = self.video.as_ref().ok_or_else(|| anyhow!("no GPU video processor"))?;
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            InputWidth: in_size.0,
            InputHeight: in_size.1,
            OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            OutputWidth: out_size.0,
            OutputHeight: out_size.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let en = vdev.CreateVideoProcessorEnumerator(&desc).context("CreateVideoProcessorEnumerator")?;
        let vp = vdev.CreateVideoProcessor(&en, 0).context("CreateVideoProcessor")?;

        let ivd = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
        };
        let mut input = None;
        vdev
            .CreateVideoProcessorInputView(&self.src.as_ref().unwrap().0, &en, &ivd, Some(&mut input))
            .context("CreateVideoProcessorInputView")?;

        let mut outs = Vec::with_capacity(RING);
        let ovd = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
        };
        let is_bgra = format == DXGI_FORMAT_B8G8R8A8_UNORM;
        for _ in 0..RING {
            let mut td = D3D11_TEXTURE2D_DESC {
                Width: out_size.0,
                Height: out_size.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: if is_bgra {
                    (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32
                } else {
                    (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32
                },
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut t = None;
            if self.device.CreateTexture2D(&td, None, Some(&mut t)).is_err() {
                td.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
                self.device.CreateTexture2D(&td, None, Some(&mut t)).context("output YUV texture")?;
            }
            let t = t.unwrap();
            let mut view = None;
            vdev
                .CreateVideoProcessorOutputView(&t, &en, &ovd, Some(&mut view))
                .context("CreateVideoProcessorOutputView")?;
            outs.push((t, view.unwrap()));
        }

        let v = vctx;
        v.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        v.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
        if let Ok(v1) = v.cast::<ID3D11VideoContext1>() {
            v1.VideoProcessorSetStreamColorSpace1(&vp, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            let out_cs = if is_bgra {
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
            } else {
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
            };
            v1.VideoProcessorSetOutputColorSpace1(&vp, out_cs);
        } else {
            // Input: full-range RGB. Output: full-range RGB for BGRA, else BT.709 limited YCbCr.
            let stream = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
            let output = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: if is_bgra { 0 } else { (1 << 2) | (1 << 4) } };
            v.VideoProcessorSetStreamColorSpace(&vp, 0, &stream);
            v.VideoProcessorSetOutputColorSpace(&vp, &output);
        }
        let src = RECT { left: 0, top: 0, right: in_size.0 as i32, bottom: in_size.1 as i32 };
        let dst = RECT { left: 0, top: 0, right: out_size.0 as i32, bottom: out_size.1 as i32 };
        v.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src));
        v.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst));
        v.VideoProcessorSetOutputTargetRect(&vp, false, None);
        // Desktop Duplication hands out the unrotated scan-out image of a rotated monitor,
        // whereas GDI BitBlt already returns the rotated desktop image.
        if !rotated {
            let rot = match self.rotation {
                DXGI_MODE_ROTATION_ROTATE90 => Some(D3D11_VIDEO_PROCESSOR_ROTATION_90),
                DXGI_MODE_ROTATION_ROTATE180 => Some(D3D11_VIDEO_PROCESSOR_ROTATION_180),
                DXGI_MODE_ROTATION_ROTATE270 => Some(D3D11_VIDEO_PROCESSOR_ROTATION_270),
                _ => None,
            };
            if let Some(r) = rot {
                v.VideoProcessorSetStreamRotation(&vp, 0, true, r);
            }
        }
        Ok(Vp { _en: en, vp, in_size, out_size, format, rotated, input: input.unwrap(), outs, next: 0 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore]
    fn live_gpu_rotator_matches_cpu() {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().expect("CreateDXGIFactory1");
            let adapter = factory.EnumAdapters1(0).expect("EnumAdapters1(0)");
            let (device, ctx, _, _) = device_for(&adapter, 0, false).expect("device_for");
            let mut rot = GpuRotator::new(&device).expect("GpuRotator::new");

            let (sw, sh) = (17u32, 11u32);
            let mut src_bytes = vec![0u8; (sw * sh * 4) as usize];
            for y in 0..sh {
                for x in 0..sw {
                    let i = ((y * sw + x) * 4) as usize;
                    src_bytes[i] = ((x * 13 + y * 7) & 0xFF) as u8;
                    src_bytes[i + 1] = ((x * 5 + y * 19) & 0xFF) as u8;
                    src_bytes[i + 2] = ((x * 23 + y * 3) & 0xFF) as u8;
                    src_bytes[i + 3] = 255;
                }
            }
            let src_desc = D3D11_TEXTURE2D_DESC {
                Width: sw,
                Height: sh,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let init = D3D11_SUBRESOURCE_DATA {
                pSysMem: src_bytes.as_ptr() as *const _,
                SysMemPitch: sw * 4,
                SysMemSlicePitch: 0,
            };
            let mut src_tex = None;
            device.CreateTexture2D(&src_desc, Some(&init), Some(&mut src_tex)).expect("src tex");
            let src_tex = src_tex.unwrap();

            let (cw_all, ch_all) = (40u32, 32u32);
            let dst_desc = D3D11_TEXTURE2D_DESC {
                Width: cw_all,
                Height: ch_all,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut dst_tex = None;
            device.CreateTexture2D(&dst_desc, None, Some(&mut dst_tex)).expect("dst tex");
            let dst_tex = dst_tex.unwrap();

            let stg_desc = D3D11_TEXTURE2D_DESC {
                Width: cw_all,
                Height: ch_all,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut stg_tex = None;
            device.CreateTexture2D(&stg_desc, None, Some(&mut stg_tex)).expect("stg tex");
            let stg_tex = stg_tex.unwrap();

            for turns in [1u8, 2, 3] {
                let (dx, dy) = (7u32, 5u32);
                let (expected, ew, eh) = crate::pixels::rotate_bgra(&src_bytes, (sw * 4) as usize, (sw, sh), turns);
                rot.run(&device, &ctx, &src_tex, sw, sh, turns, &dst_tex, dx, dy, ew, eh).expect("rot.run");
                ctx.CopyResource(&stg_tex, &dst_tex);
                let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&stg_tex, 0, D3D11_MAP_READ, 0, Some(&mut m)).expect("Map");
                let mut mismatches = 0usize;
                for y in 0..eh {
                    let row = std::slice::from_raw_parts(
                        (m.pData as *const u8).add(((dy + y) * m.RowPitch) as usize + (dx * 4) as usize),
                        (ew * 4) as usize,
                    );
                    let exp_row = &expected[(y * ew * 4) as usize..((y + 1) * ew * 4) as usize];
                    if row != exp_row {
                        mismatches += 1;
                    }
                }
                ctx.Unmap(&stg_tex, 0);
                assert_eq!(mismatches, 0, "pixel mismatch for turns={turns}");
                eprintln!("turns={turns}: GpuRotator matched CPU rotate_bgra ({ew}x{eh} @ offset ({dx},{dy}))");
            }
        }
    }

    #[test]
    #[ignore]
    fn live_composite_probe() {
        let all = displays::all();
        eprintln!("displays ({}): {:#?}", all.len(), all);
        let layout = CompositeLayout::compute(&all).expect("need >=2 displays for composite probe");
        eprintln!("layout: rect={:?} ({}x{})", layout.virtual_rect, layout.width(), layout.height());
        let mut cap = Capture::new_composite(&layout).expect("Capture::new_composite failed");
        eprintln!("new_composite ok: {} native={:?}", cap.setup, cap.native);
        let t0 = Instant::now();
        let snap = cap.snapshot().expect("snapshot failed");
        eprintln!("snapshot={snap:?} ({:.2} ms)", t0.elapsed().as_secs_f64() * 1000.0);
        for i in 0..8 {
            let ta = Instant::now();
            let acq = cap.acquire(250).expect("acquire failed");
            let acq_ms = ta.elapsed().as_secs_f64() * 1000.0;
            let tc = Instant::now();
            let tex = cap.convert(2560, 1350, false).expect("convert NV12 failed");
            let conv_ms = tc.elapsed().as_secs_f64() * 1000.0;
            drop(tex);
            eprintln!("frame[{i}] acquire={acq:?} ({acq_ms:.2} ms), convert_nv12={conv_ms:.2} ms");
        }
        let comp = cap.composite.as_ref().unwrap();
        let used_shader = comp.rotator.is_some() && !comp.rotator_failed;
        let fallback_staging = comp.outputs.iter().any(|o| o.rot_vp_failed || o.sec_staging.is_some());
        eprintln!("used_gpu_rotator={used_shader}, fallback_staging={fallback_staging}");
        assert!(used_shader || comp.outputs.iter().all(|o| !matches!(o.rotation, DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE180 | DXGI_MODE_ROTATION_ROTATE270)), "expected GpuRotator to be active");
        assert!(!fallback_staging, "unexpected staging fallback on same-adapter composite");
    }

    #[test]
    fn nv12_converter_shaders_compile() {
        unsafe {
            assert!(!compile_nv12_shader(s!("vs"), s!("vs_4_0")).unwrap().is_empty());
            assert!(!compile_nv12_shader(s!("ps_y"), s!("ps_4_0")).unwrap().is_empty());
            assert!(!compile_nv12_shader(s!("ps_uv"), s!("ps_4_0")).unwrap().is_empty());
        }
    }
}
