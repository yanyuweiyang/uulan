//! D3D11 presentation: the decoder's NV12/AYUV surface is converted and scaled to the
//! flip-model swap chain by the GPU's fixed-function video processor in one Blt, with an
//! optional Contrast-Adaptive Sharpening (CAS) pass for non-integer scaling and a GPU
//! zoom/pan + live minimap overlay.

use super::decoder::Decoded;
use anyhow::{anyhow, Context, Result};
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use windows::core::{s, Interface, PCSTR};
use windows::Win32::Foundation::{CloseHandle, BOOL, HANDLE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::WaitForSingleObjectEx;

/// Local zoom & pan transform over the remote video picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
}

impl Default for Viewport {
    fn default() -> Self {
        Self { zoom: 1.0, pan_x: 0.5, pan_y: 0.5 }
    }
}

impl Viewport {
    pub fn clamp(&mut self) {
        if !self.zoom.is_finite() {
            self.zoom = 1.0;
        }
        self.zoom = self.zoom.clamp(1.0, 4.0);
        if self.zoom <= 1.001 {
            self.zoom = 1.0;
            self.pan_x = 0.5;
            self.pan_y = 0.5;
            return;
        }
        let half = 0.5 / self.zoom;
        if !self.pan_x.is_finite() {
            self.pan_x = 0.5;
        }
        if !self.pan_y.is_finite() {
            self.pan_y = 0.5;
        }
        self.pan_x = self.pan_x.clamp(half, 1.0 - half);
        self.pan_y = self.pan_y.clamp(half, 1.0 - half);
    }

    pub fn is_zoomed(&self) -> bool {
        self.zoom > 1.001
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn visible_uv_rect(&self) -> (f32, f32, f32, f32) {
        let mut v = *self;
        v.clamp();
        let half = 0.5 / v.zoom;
        (v.pan_x - half, v.pan_y - half, v.pan_x + half, v.pan_y + half)
    }

    /// Zooms by `factor` keeping the normalized screen point `(focus_u, focus_v)` stationary.
    pub fn zoom_at(&mut self, factor: f32, focus_u: f32, focus_v: f32) {
        let (u0, v0, u1, v1) = self.visible_uv_rect();
        let fx = focus_u.clamp(0.0, 1.0);
        let fy = focus_v.clamp(0.0, 1.0);
        let anchor_u = u0 + fx * (u1 - u0);
        let anchor_v = v0 + fy * (v1 - v0);
        self.zoom = (self.zoom * factor).clamp(1.0, 4.0);
        if self.zoom <= 1.001 {
            self.reset();
            return;
        }
        self.pan_x = anchor_u - (fx - 0.5) / self.zoom;
        self.pan_y = anchor_v - (fy - 0.5) / self.zoom;
        self.clamp();
    }

    /// Pans by a screen-pixel drag delta inside `dst`.
    pub fn pan_by_pixels(&mut self, dx: i32, dy: i32, dst: RECT) {
        if !self.is_zoomed() {
            return;
        }
        let dw = (dst.right - dst.left).max(1) as f32;
        let dh = (dst.bottom - dst.top).max(1) as f32;
        self.pan_x -= (dx as f32 / dw) / self.zoom;
        self.pan_y -= (dy as f32 / dh) / self.zoom;
        self.clamp();
    }

    /// Maps client pixel `(x, y)` to normalized remote coordinates `(0..=65535)`.
    pub fn client_to_norm(&self, client: (u32, u32), video: (u32, u32), x: i32, y: i32) -> (u16, u16) {
        let r = self.video_rect(client, video);
        let w = (r.right - r.left - 1).max(1) as f32;
        let h = (r.bottom - r.top - 1).max(1) as f32;
        let fx = ((x - r.left) as f32 / w).clamp(0.0, 1.0);
        let fy = ((y - r.top) as f32 / h).clamp(0.0, 1.0);
        let (u0, v0, u1, v1) = self.visible_uv_rect();
        let u = (u0 + fx * (u1 - u0)).clamp(0.0, 1.0);
        let v = (v0 + fy * (v1 - v0)).clamp(0.0, 1.0);
        ((u * 65535.0).round() as u16, (v * 65535.0).round() as u16)
    }

    /// Destination rect in client pixels for the video area.
    pub fn video_rect(&self, client: (u32, u32), video: (u32, u32)) -> RECT {
        if self.is_zoomed() {
            fit(client, video)
        } else {
            fit_exact(client, video)
        }
    }

    /// Bottom-right live minimap rectangle when zoomed in.
    pub fn minimap_rect(&self, client: (u32, u32), video: (u32, u32)) -> Option<RECT> {
        if !self.is_zoomed() || client.0 < 360 || client.1 < 240 || video.0 == 0 || video.1 == 0 {
            return None;
        }
        let max_w = (client.0 / 4).clamp(120, 180) as u64;
        let max_h = (client.1 / 3).max(60) as u64;
        let vw = video.0 as u64;
        let vh = video.1 as u64;
        let mut w = max_w;
        let mut h = (w * vh / vw).max(1);
        if h > max_h {
            h = max_h;
            w = (h * vw / vh).max(1);
        }
        let margin = 16i32;
        let left = client.0 as i32 - margin - w as i32;
        let top = client.1 as i32 - margin - h as i32;
        if left < 8 || top < 8 {
            return None;
        }
        Some(RECT { left, top, right: left + w as i32, bottom: top + h as i32 })
    }

    /// Updates pan center from a pointer position `(x, y)` inside `mm`.
    pub fn pan_from_minimap(&mut self, mm: RECT, x: i32, y: i32) {
        if !self.is_zoomed() {
            return;
        }
        let w = (mm.right - mm.left).max(1) as f32;
        let h = (mm.bottom - mm.top).max(1) as f32;
        self.pan_x = ((x - mm.left) as f32 / w).clamp(0.0, 1.0);
        self.pan_y = ((y - mm.top) as f32 / h).clamp(0.0, 1.0);
        self.clamp();
    }
}

/// True when the destination rect is an exact integer multiple (1x, 2x, 3x...) of `video / zoom`.
pub fn is_exact_integer_scale(video: (u32, u32), dst: RECT, zoom: f32) -> bool {
    let dw = (dst.right - dst.left).max(0) as f32;
    let dh = (dst.bottom - dst.top).max(0) as f32;
    if video.0 == 0 || video.1 == 0 || dw <= 0.0 || dh <= 0.0 {
        return false;
    }
    let vis_w = video.0 as f32 / zoom.max(1.0);
    let vis_h = video.1 as f32 / zoom.max(1.0);
    let sx = dw / vis_w;
    let sy = dh / vis_h;
    let kx = sx.round();
    let ky = sy.round();
    kx >= 1.0 && (kx - ky).abs() < 0.01 && (sx - kx).abs() < 0.01 && (sy - ky).abs() < 0.01
}

pub struct Renderer {
    pub device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    swapchain: IDXGISwapChain1,
    tearing: bool,
    waitable_flag: bool,
    waitable: HANDLE,
    /// Wait for vblank when presenting (switchable during the session).
    pub vsync: bool,
    /// Enable Contrast-Adaptive Sharpening on non-integer scaling.
    pub sharpen: bool,
    /// Active zoom/pan transform.
    pub viewport: Viewport,
    size: (u32, u32),
    vp: Option<Vp>,
    back_rtv: Option<ID3D11RenderTargetView>,
    stage: Option<StageSurface>,
    bgra_srvs: HashMap<usize, ID3D11ShaderResourceView>,
    nv12_srvs: HashMap<usize, (ID3D11ShaderResourceView, ID3D11ShaderResourceView)>,
    ayuv_srvs: HashMap<usize, ID3D11ShaderResourceView>,
    yuv_copy: Option<(ID3D11Texture2D, (u32, u32, DXGI_FORMAT))>,
    yuv_shader_disabled: bool,
    postfx: Option<PostFx>,
    postfx_failed: bool,
}

// SAFETY: The D3D11 device is configured with `ID3D11Multithread::SetMultithreadProtected(true)`
// and `Renderer` is uniquely owned by one thread at a time (created on the HWND owner thread so
// `CreateSwapChainForHwnd` runs same-thread, then transferred exclusively to `render_thread`).
unsafe impl Send for Renderer {}

struct Vp {
    en: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    out: ID3D11VideoProcessorOutputView,
    out_size: (u32, u32),
    inputs: HashMap<(usize, u32), ID3D11VideoProcessorInputView>,
    in_size: (u32, u32),
    in_format: DXGI_FORMAT,
}

struct StageSurface {
    _tex: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    vp_out: ID3D11VideoProcessorOutputView,
    size: (u32, u32),
}

struct PostFx {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    ps_nv12: ID3D11PixelShader,
    ps_ayuv: ID3D11PixelShader,
    params: ID3D11Buffer,
    samp_linear: ID3D11SamplerState,
    samp_point: ID3D11SamplerState,
}

#[repr(C)]
struct FxParams {
    uv_rect: [f32; 4],
    tex_info: [f32; 4],
    color: [f32; 4],
    /// x = Texture2DArray slice, y = max U inside visible video, z = max V inside visible video, w = reserved
    yuv_info: [f32; 4],
}

const POSTFX_SHADER: &str = r#"
Texture2D<float4>       tex0     : register(t0);
Texture2DArray<float>   tex_y    : register(t1);
Texture2DArray<float2>  tex_uv   : register(t2);
Texture2DArray<float4>  tex_ayuv : register(t3);
SamplerState samp_lin : register(s0);
SamplerState samp_pt  : register(s1);

cbuffer Params : register(b0) {
    float4 uv_rect;
    float4 tex_info; // x=1/w, y=1/h, z=sharpen_weight (e.g. 0.14), w=mode (0=cas_lin, 1=linear, 2=point, 3=solid, 4=bicubic+cas)
    float4 color;
    float4 yuv_info; // x=slice, y=max_u, z=max_v, w=0
};

struct VsOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VsOut vs(uint id : SV_VertexID) {
    VsOut o;
    float2 p = float2((id << 1) & 2, id & 2);
    o.pos = float4(p * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    o.uv = uv_rect.xy + p * uv_rect.zw;
    return o;
}

float luma(float3 rgb) {
    return dot(rgb, float3(0.299, 0.587, 0.114));
}

float3 yuv709_to_rgb(float y, float2 uv) {
    float yy = (y * 255.0 - 16.0) / 219.0;
    float2 c = (uv * 255.0 - 128.0) / 224.0;
    return saturate(float3(
        yy + 1.5748 * c.y,
        yy - 0.187324 * c.x - 0.468124 * c.y,
        yy + 1.8556 * c.x
    ));
}

float2 clamp_yuv(float2 uv, float2 inv_size) {
    float2 lo = inv_size * 0.5;
    float2 hi = max(lo, yuv_info.yz);
    return clamp(uv, lo, hi);
}

float3 sample_nv12(SamplerState smp, float2 uv, float2 inv_size) {
    float2 uvc = clamp_yuv(uv, inv_size);
    float2 uv_lo = inv_size;
    float2 uv_hi = max(uv_lo, yuv_info.yz);
    float y = tex_y.SampleLevel(smp, float3(uvc, yuv_info.x), 0).r;
    float2 c = tex_uv.SampleLevel(smp, float3(clamp(uv, uv_lo, uv_hi), yuv_info.x), 0).rg;
    return yuv709_to_rgb(y, c);
}

float3 sample_ayuv(SamplerState smp, float2 uv, float2 inv_size) {
    float2 uvc = clamp_yuv(uv, inv_size);
    // AYUV bytes are [V, U, Y, A]; viewed as B8G8R8A8_UNORM gives .r=Y, .g=U, .b=V.
    float4 s = tex_ayuv.SampleLevel(smp, float3(uvc, yuv_info.x), 0);
    return yuv709_to_rgb(s.r, s.gb);
}

float3 cas_finish(float3 c, float3 n, float3 s, float3 w, float3 e, float sharpen_w) {
    float lc = luma(c);
    float mn = min(lc, min(min(luma(n), luma(s)), min(luma(w), luma(e))));
    float mx = max(lc, max(max(luma(n), luma(s)), max(luma(w), luma(e))));
    float amp = saturate(min(mn, 1.0 - mx) / max(mx, 1e-4));
    float weight = -sqrt(amp) * clamp(sharpen_w, 0.0, 0.18);
    return saturate((c + weight * (n + s + w + e)) / (1.0 + 4.0 * weight));
}

float3 sample_bicubic(float2 uv, float2 inv_size) {
    float2 tex_size = 1.0 / max(inv_size, 1e-6);
    float2 pos = uv * tex_size;
    float2 center = floor(pos - 0.5) + 0.5;
    float2 f = pos - center;
    float2 f2 = f * f;
    float2 f3 = f2 * f;

    float2 w0 = f2 - 0.5 * (f3 + f);
    float2 w1 = 1.5 * f3 - 2.5 * f2 + 1.0;
    float2 w3 = 0.5 * (f3 - f2);
    float2 w2 = 1.0 - w0 - w1 - w3;

    float2 w12 = w1 + w2;
    float2 tc12 = (center + w2 / max(w12, 1e-5)) * inv_size;
    float2 tc0 = (center - 1.0) * inv_size;
    float2 tc3 = (center + 2.0) * inv_size;

    float wy0 = w12.x * w0.y;
    float wx0 = w0.x * w12.y;
    float wcc = w12.x * w12.y;
    float wx3 = w3.x * w12.y;
    float wy3 = w12.x * w3.y;

    float3 r =
        tex0.SampleLevel(samp_lin, float2(tc12.x, tc0.y), 0).rgb * wy0 +
        tex0.SampleLevel(samp_lin, float2(tc0.x, tc12.y), 0).rgb * wx0 +
        tex0.SampleLevel(samp_lin, float2(tc12.x, tc12.y), 0).rgb * wcc +
        tex0.SampleLevel(samp_lin, float2(tc3.x, tc12.y), 0).rgb * wx3 +
        tex0.SampleLevel(samp_lin, float2(tc12.x, tc3.y), 0).rgb * wy3;
    return saturate(r / max(wy0 + wx0 + wcc + wx3 + wy3, 1e-5));
}

float3 sample_bicubic_nv12(float2 uv, float2 inv_size) {
    float2 tex_size = 1.0 / max(inv_size, 1e-6);
    float2 pos = uv * tex_size;
    float2 center = floor(pos - 0.5) + 0.5;
    float2 f = pos - center;
    float2 f2 = f * f;
    float2 f3 = f2 * f;

    float2 w0 = f2 - 0.5 * (f3 + f);
    float2 w1 = 1.5 * f3 - 2.5 * f2 + 1.0;
    float2 w3 = 0.5 * (f3 - f2);
    float2 w2 = 1.0 - w0 - w1 - w3;

    float2 w12 = w1 + w2;
    float2 tc12 = (center + w2 / max(w12, 1e-5)) * inv_size;
    float2 tc0 = (center - 1.0) * inv_size;
    float2 tc3 = (center + 2.0) * inv_size;

    float wy0 = w12.x * w0.y;
    float wx0 = w0.x * w12.y;
    float wcc = w12.x * w12.y;
    float wx3 = w3.x * w12.y;
    float wy3 = w12.x * w3.y;

    float3 r =
        sample_nv12(samp_lin, float2(tc12.x, tc0.y), inv_size) * wy0 +
        sample_nv12(samp_lin, float2(tc0.x, tc12.y), inv_size) * wx0 +
        sample_nv12(samp_lin, float2(tc12.x, tc12.y), inv_size) * wcc +
        sample_nv12(samp_lin, float2(tc3.x, tc12.y), inv_size) * wx3 +
        sample_nv12(samp_lin, float2(tc12.x, tc3.y), inv_size) * wy3;
    return saturate(r / max(wy0 + wx0 + wcc + wx3 + wy3, 1e-5));
}

float3 sample_bicubic_ayuv(float2 uv, float2 inv_size) {
    float2 tex_size = 1.0 / max(inv_size, 1e-6);
    float2 pos = uv * tex_size;
    float2 center = floor(pos - 0.5) + 0.5;
    float2 f = pos - center;
    float2 f2 = f * f;
    float2 f3 = f2 * f;

    float2 w0 = f2 - 0.5 * (f3 + f);
    float2 w1 = 1.5 * f3 - 2.5 * f2 + 1.0;
    float2 w3 = 0.5 * (f3 - f2);
    float2 w2 = 1.0 - w0 - w1 - w3;

    float2 w12 = w1 + w2;
    float2 tc12 = (center + w2 / max(w12, 1e-5)) * inv_size;
    float2 tc0 = (center - 1.0) * inv_size;
    float2 tc3 = (center + 2.0) * inv_size;

    float wy0 = w12.x * w0.y;
    float wx0 = w0.x * w12.y;
    float wcc = w12.x * w12.y;
    float wx3 = w3.x * w12.y;
    float wy3 = w12.x * w3.y;

    float3 r =
        sample_ayuv(samp_lin, float2(tc12.x, tc0.y), inv_size) * wy0 +
        sample_ayuv(samp_lin, float2(tc0.x, tc12.y), inv_size) * wx0 +
        sample_ayuv(samp_lin, float2(tc12.x, tc12.y), inv_size) * wcc +
        sample_ayuv(samp_lin, float2(tc3.x, tc12.y), inv_size) * wx3 +
        sample_ayuv(samp_lin, float2(tc12.x, tc3.y), inv_size) * wy3;
    return saturate(r / max(wy0 + wx0 + wcc + wx3 + wy3, 1e-5));
}

float4 ps(VsOut i) : SV_Target {
    if (tex_info.w > 2.5 && tex_info.w < 3.5) {
        return color;
    }
    if (tex_info.w > 3.5) {
        float3 c = sample_bicubic(i.uv, tex_info.xy);
        if (tex_info.z <= 0.001) {
            return float4(c, 1.0);
        }
        float3 n = tex0.SampleLevel(samp_lin, i.uv + float2(0.0, -tex_info.y), 0).rgb;
        float3 s = tex0.SampleLevel(samp_lin, i.uv + float2(0.0,  tex_info.y), 0).rgb;
        float3 w = tex0.SampleLevel(samp_lin, i.uv + float2(-tex_info.x, 0.0), 0).rgb;
        float3 e = tex0.SampleLevel(samp_lin, i.uv + float2( tex_info.x, 0.0), 0).rgb;
        return float4(cas_finish(c, n, s, w, e, tex_info.z), 1.0);
    }
    if (tex_info.w > 1.5) {
        return float4(tex0.SampleLevel(samp_pt, i.uv, 0).rgb, 1.0);
    }
    if (tex_info.w > 0.5) {
        return float4(tex0.SampleLevel(samp_lin, i.uv, 0).rgb, 1.0);
    }
    float3 c = tex0.SampleLevel(samp_lin, i.uv, 0).rgb;
    float3 n = tex0.SampleLevel(samp_lin, i.uv + float2(0.0, -tex_info.y), 0).rgb;
    float3 s = tex0.SampleLevel(samp_lin, i.uv + float2(0.0,  tex_info.y), 0).rgb;
    float3 w = tex0.SampleLevel(samp_lin, i.uv + float2(-tex_info.x, 0.0), 0).rgb;
    float3 e = tex0.SampleLevel(samp_lin, i.uv + float2( tex_info.x, 0.0), 0).rgb;
    return float4(cas_finish(c, n, s, w, e, tex_info.z), 1.0);
}

float4 ps_nv12(VsOut i) : SV_Target {
    if (tex_info.w > 2.5 && tex_info.w < 3.5) {
        return color;
    }
    if (tex_info.w > 3.5) {
        float3 c = sample_bicubic_nv12(i.uv, tex_info.xy);
        if (tex_info.z <= 0.001) {
            return float4(c, 1.0);
        }
        float3 n = sample_nv12(samp_lin, i.uv + float2(0.0, -tex_info.y), tex_info.xy);
        float3 s = sample_nv12(samp_lin, i.uv + float2(0.0,  tex_info.y), tex_info.xy);
        float3 w = sample_nv12(samp_lin, i.uv + float2(-tex_info.x, 0.0), tex_info.xy);
        float3 e = sample_nv12(samp_lin, i.uv + float2( tex_info.x, 0.0), tex_info.xy);
        return float4(cas_finish(c, n, s, w, e, tex_info.z), 1.0);
    }
    if (tex_info.w > 1.5) {
        return float4(sample_nv12(samp_pt, i.uv, tex_info.xy), 1.0);
    }
    if (tex_info.w > 0.5) {
        return float4(sample_nv12(samp_lin, i.uv, tex_info.xy), 1.0);
    }
    float3 c = sample_nv12(samp_lin, i.uv, tex_info.xy);
    float3 n = sample_nv12(samp_lin, i.uv + float2(0.0, -tex_info.y), tex_info.xy);
    float3 s = sample_nv12(samp_lin, i.uv + float2(0.0,  tex_info.y), tex_info.xy);
    float3 w = sample_nv12(samp_lin, i.uv + float2(-tex_info.x, 0.0), tex_info.xy);
    float3 e = sample_nv12(samp_lin, i.uv + float2( tex_info.x, 0.0), tex_info.xy);
    return float4(cas_finish(c, n, s, w, e, tex_info.z), 1.0);
}

float4 ps_ayuv(VsOut i) : SV_Target {
    if (tex_info.w > 2.5 && tex_info.w < 3.5) {
        return color;
    }
    if (tex_info.w > 3.5) {
        float3 c = sample_bicubic_ayuv(i.uv, tex_info.xy);
        if (tex_info.z <= 0.001) {
            return float4(c, 1.0);
        }
        float3 n = sample_ayuv(samp_lin, i.uv + float2(0.0, -tex_info.y), tex_info.xy);
        float3 s = sample_ayuv(samp_lin, i.uv + float2(0.0,  tex_info.y), tex_info.xy);
        float3 w = sample_ayuv(samp_lin, i.uv + float2(-tex_info.x, 0.0), tex_info.xy);
        float3 e = sample_ayuv(samp_lin, i.uv + float2( tex_info.x, 0.0), tex_info.xy);
        return float4(cas_finish(c, n, s, w, e, tex_info.z), 1.0);
    }
    if (tex_info.w > 1.5) {
        return float4(sample_ayuv(samp_pt, i.uv, tex_info.xy), 1.0);
    }
    if (tex_info.w > 0.5) {
        return float4(sample_ayuv(samp_lin, i.uv, tex_info.xy), 1.0);
    }
    float3 c = sample_ayuv(samp_lin, i.uv, tex_info.xy);
    float3 n = sample_ayuv(samp_lin, i.uv + float2(0.0, -tex_info.y), tex_info.xy);
    float3 s = sample_ayuv(samp_lin, i.uv + float2(0.0,  tex_info.y), tex_info.xy);
    float3 w = sample_ayuv(samp_lin, i.uv + float2(-tex_info.x, 0.0), tex_info.xy);
    float3 e = sample_ayuv(samp_lin, i.uv + float2( tex_info.x, 0.0), tex_info.xy);
    return float4(cas_finish(c, n, s, w, e, tex_info.z), 1.0);
}
"#;

unsafe fn compile_fx(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    let mut code = None;
    let mut errors = None;
    let r = D3DCompile(
        POSTFX_SHADER.as_ptr() as *const _,
        POSTFX_SHADER.len(),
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
        return Err(anyhow!("compiling PostFx shader: {e} {msg}"));
    }
    let b = code.ok_or_else(|| anyhow!("no shader code"))?;
    Ok(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec())
}

impl PostFx {
    unsafe fn new(device: &ID3D11Device) -> Result<Self> {
        let vs_code = compile_fx(s!("vs"), s!("vs_4_0"))?;
        let ps_code = compile_fx(s!("ps"), s!("ps_4_0"))?;
        let ps_nv12_code = compile_fx(s!("ps_nv12"), s!("ps_4_0"))?;
        let ps_ayuv_code = compile_fx(s!("ps_ayuv"), s!("ps_4_0"))?;
        let mut vs = None;
        device.CreateVertexShader(&vs_code, None, Some(&mut vs)).context("PostFx vs")?;
        let mut ps = None;
        device.CreatePixelShader(&ps_code, None, Some(&mut ps)).context("PostFx ps")?;
        let mut ps_nv12 = None;
        device.CreatePixelShader(&ps_nv12_code, None, Some(&mut ps_nv12)).context("PostFx ps_nv12")?;
        let mut ps_ayuv = None;
        device.CreatePixelShader(&ps_ayuv_code, None, Some(&mut ps_ayuv)).context("PostFx ps_ayuv")?;
        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<FxParams>() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let mut params = None;
        device.CreateBuffer(&cb_desc, None, Some(&mut params)).context("PostFx cbuffer")?;
        let mk_samp = |filter: D3D11_FILTER| -> Result<ID3D11SamplerState> {
            let sd = D3D11_SAMPLER_DESC {
                Filter: filter,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut s = None;
            device.CreateSamplerState(&sd, Some(&mut s)).context("PostFx sampler")?;
            Ok(s.unwrap())
        };
        let samp_linear = mk_samp(D3D11_FILTER_MIN_MAG_MIP_LINEAR)?;
        let samp_point = mk_samp(D3D11_FILTER_MIN_MAG_MIP_POINT)?;
        Ok(Self {
            vs: vs.unwrap(),
            ps: ps.unwrap(),
            ps_nv12: ps_nv12.unwrap(),
            ps_ayuv: ps_ayuv.unwrap(),
            params: params.unwrap(),
            samp_linear,
            samp_point,
        })
    }
}

/// Largest rect with the video's aspect ratio centred in the client area.
pub fn fit(client: (u32, u32), video: (u32, u32)) -> RECT {
    let (cw, ch) = (client.0.max(1) as u64, client.1.max(1) as u64);
    let (vw, vh) = (video.0.max(1) as u64, video.1.max(1) as u64);
    let (w, h) = if cw * vh > ch * vw { (ch * vw / vh, ch) } else { (cw, cw * vh / vw) };
    let x = (cw - w) / 2;
    let y = (ch - h) / 2;
    RECT { left: x as i32, top: y as i32, right: (x + w) as i32, bottom: (y + h) as i32 }
}

/// Like `fit`, but when the stream already has (almost) the size it would be scaled to, draw it
/// pixel for pixel: the host sizes the stream to the window, and a 0.2 % rescale blurs everything.
pub fn fit_exact(client: (u32, u32), video: (u32, u32)) -> RECT {
    let r = fit(client, video);
    let (fw, fh) = ((r.right - r.left) as i64, (r.bottom - r.top) as i64);
    let (vw, vh) = (video.0 as i64, video.1 as i64);
    if vw <= client.0 as i64 && vh <= client.1 as i64 && (fw - vw).abs() <= 8 && (fh - vh).abs() <= 8 {
        let x = (client.0 as i64 - vw) / 2;
        let y = (client.1 as i64 - vh) / 2;
        return RECT { left: x as i32, top: y as i32, right: (x + vw) as i32, bottom: (y + vh) as i32 };
    }
    r
}

impl Renderer {
    fn swapchain_flags(tearing: bool, waitable: bool) -> DXGI_SWAP_CHAIN_FLAG {
        let mut f = 0u32;
        if tearing {
            f |= DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32;
        }
        if waitable {
            f |= DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32;
        }
        DXGI_SWAP_CHAIN_FLAG(f as i32)
    }

    pub fn new(hwnd: HWND, size: (u32, u32), vsync: bool, sharpen: bool) -> Result<Self> {
        unsafe {
            let mut device = None;
            let mut ctx = None;
            let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_10_0];
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
            .context("D3D11CreateDevice (video support)")?;
            let device = device.unwrap();
            let ctx = ctx.unwrap();
            super::log_crumb("d3d11_device_ok");
            // Media Foundation uses the device from its own threads.
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
            if let Ok(d) = device.cast::<IDXGIDevice1>() {
                let _ = d.SetMaximumFrameLatency(1);
            }
            let vdev: ID3D11VideoDevice = device.cast()?;
            let vctx: ID3D11VideoContext = ctx.cast()?;

            let dxgi: IDXGIDevice = device.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let mut tearing = BOOL(0);
            if let Ok(f5) = factory.cast::<IDXGIFactory5>() {
                let _ = f5.CheckFeatureSupport(
                    DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                    &mut tearing as *mut _ as *mut _,
                    std::mem::size_of::<BOOL>() as u32,
                );
            }
            let tearing = tearing.as_bool();
            let mut desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: size.0.max(1),
                Height: size.1.max(1),
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                // DXGI_SCALING_NONE lets borderless fullscreen enter DWM Independent Flip cleanly.
                Scaling: DXGI_SCALING_NONE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: Self::swapchain_flags(tearing, true).0 as u32,
                ..Default::default()
            };
            let (swapchain, waitable_flag) = match factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None) {
                Ok(sc) => (sc, true),
                Err(_) => {
                    desc.Scaling = DXGI_SCALING_STRETCH;
                    match factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None) {
                        Ok(sc) => (sc, true),
                        Err(_) => {
                            desc.Flags = Self::swapchain_flags(tearing, false).0 as u32;
                            let sc = factory
                                .CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)
                                .context("CreateSwapChainForHwnd")?;
                            (sc, false)
                        }
                    }
                }
            };
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_WINDOW_CHANGES);
            let waitable = if waitable_flag {
                if let Ok(sc2) = swapchain.cast::<IDXGISwapChain2>() {
                    let _ = sc2.SetMaximumFrameLatency(1);
                    sc2.GetFrameLatencyWaitableObject()
                } else {
                    HANDLE::default()
                }
            } else {
                HANDLE::default()
            };
            super::log_crumb(&format!(
                "swapchain_ok {}x{} tearing={} waitable={}",
                desc.Width,
                desc.Height,
                tearing,
                !waitable.is_invalid() && !waitable.0.is_null()
            ));

            Ok(Renderer {
                device,
                ctx,
                vdev,
                vctx,
                swapchain,
                tearing,
                waitable_flag,
                waitable,
                vsync,
                sharpen,
                viewport: Viewport::default(),
                size: (desc.Width, desc.Height),
                vp: None,
                back_rtv: None,
                stage: None,
                bgra_srvs: HashMap::new(),
                nv12_srvs: HashMap::new(),
                ayuv_srvs: HashMap::new(),
                yuv_copy: None,
                yuv_shader_disabled: false,
                postfx: None,
                postfx_failed: false,
            })
        }
    }

    pub fn tearing(&self) -> bool {
        self.tearing
    }

    pub fn resize(&mut self, size: (u32, u32)) -> Result<()> {
        if size.0 == 0 || size.1 == 0 || size == self.size {
            return Ok(());
        }
        // Release every reference to swapchain buffer 0 before ResizeBuffers.
        self.vp = None;
        self.back_rtv = None;
        unsafe {
            let flags = Self::swapchain_flags(self.tearing, self.waitable_flag);
            self.swapchain.ResizeBuffers(0, size.0, size.1, DXGI_FORMAT_UNKNOWN, flags).context("ResizeBuffers")?;
        }
        self.size = size;
        Ok(())
    }

    pub fn invalidate_inputs(&mut self) {
        if let Some(vp) = self.vp.as_mut() {
            vp.inputs.clear();
        }
        self.bgra_srvs.clear();
        self.nv12_srvs.clear();
        self.ayuv_srvs.clear();
        self.yuv_copy = None;
    }

    unsafe fn ensure_vp(&mut self, in_size: (u32, u32), in_format: DXGI_FORMAT, out_size: (u32, u32)) -> Result<()> {
        let out_size = (out_size.0.max(1), out_size.1.max(1));
        if self.vp.as_ref().is_some_and(|v| v.in_size == in_size && v.in_format == in_format && v.out_size == out_size) {
            return Ok(());
        }
        self.vp = None;
        self.stage = None;
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            InputWidth: in_size.0,
            InputHeight: in_size.1,
            OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            OutputWidth: out_size.0,
            OutputHeight: out_size.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let en = self.vdev.CreateVideoProcessorEnumerator(&desc).context("CreateVideoProcessorEnumerator")?;
        let vp = self.vdev.CreateVideoProcessor(&en, 0).context("CreateVideoProcessor")?;
        let back: ID3D11Texture2D = self.swapchain.GetBuffer(0)?;
        let ovd = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
        };
        let mut out = None;
        self.vdev.CreateVideoProcessorOutputView(&back, &en, &ovd, Some(&mut out)).context("CreateVideoProcessorOutputView")?;

        let v = &self.vctx;
        v.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        v.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
        if let Ok(v1) = v.cast::<ID3D11VideoContext1>() {
            // BGRA: the canvas of 4:4:4 region updates, in the screen's colours already.
            let stream = match in_format {
                DXGI_FORMAT_B8G8R8A8_UNORM => DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                _ => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            };
            v1.VideoProcessorSetStreamColorSpace1(&vp, 0, stream);
            v1.VideoProcessorSetOutputColorSpace1(&vp, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
        } else {
            // YCbCr_Matrix = BT.709 (bit 2), Nominal_Range = 16-235 (bits 4-5 = 1); BGRA ignores both
            // (RGB_Range, bit 1: 0-255).
            let stream = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (1 << 2) | (1 << 4) };
            let output = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
            v.VideoProcessorSetStreamColorSpace(&vp, 0, &stream);
            v.VideoProcessorSetOutputColorSpace(&vp, &output);
        }
        let black = D3D11_VIDEO_COLOR { Anonymous: D3D11_VIDEO_COLOR_0 { RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 } } };
        v.VideoProcessorSetOutputBackgroundColor(&vp, false, &black);
        v.VideoProcessorSetOutputTargetRect(&vp, false, None);

        self.vp = Some(Vp { en, vp, out: out.unwrap(), out_size, inputs: HashMap::new(), in_size, in_format });
        Ok(())
    }

    unsafe fn ensure_back_rtv(&mut self) -> Result<ID3D11RenderTargetView> {
        if let Some(rtv) = &self.back_rtv {
            return Ok(rtv.clone());
        }
        let back: ID3D11Texture2D = self.swapchain.GetBuffer(0)?;
        let mut rtv = None;
        self.device.CreateRenderTargetView(&back, None, Some(&mut rtv)).context("CreateRenderTargetView")?;
        let rtv = rtv.unwrap();
        self.back_rtv = Some(rtv.clone());
        Ok(rtv)
    }

    unsafe fn ensure_stage(&mut self, size: (u32, u32), en: &ID3D11VideoProcessorEnumerator) -> Result<()> {
        let size = (size.0.max(1), size.1.max(1));
        if self.stage.as_ref().is_some_and(|s| s.size == size) {
            return Ok(());
        }
        self.stage = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        self.device.CreateTexture2D(&desc, None, Some(&mut tex)).context("stage texture")?;
        let tex = tex.unwrap();
        let mut srv = None;
        self.device.CreateShaderResourceView(&tex, None, Some(&mut srv)).context("stage srv")?;
        let ovd = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
        };
        let mut vp_out = None;
        self.vdev
            .CreateVideoProcessorOutputView(&tex, en, &ovd, Some(&mut vp_out))
            .context("stage vp_out")?;
        self.stage = Some(StageSurface {
            _tex: tex,
            srv: srv.unwrap(),
            vp_out: vp_out.unwrap(),
            size,
        });
        Ok(())
    }

    unsafe fn ensure_postfx(&mut self) -> bool {
        if self.postfx.is_some() {
            return true;
        }
        if self.postfx_failed {
            return false;
        }
        match PostFx::new(&self.device) {
            Ok(fx) => {
                self.postfx = Some(fx);
                true
            }
            Err(e) => {
                super::log_crumb(&format!("postfx_disabled {e:#}"));
                self.postfx_failed = true;
                false
            }
        }
    }

    unsafe fn draw_fx_quad(
        ctx: &ID3D11DeviceContext,
        fx: &PostFx,
        rect: RECT,
        uv: (f32, f32, f32, f32),
        tex_size: (u32, u32),
        mode: f32,
        sharpen_weight: f32,
        color: [f32; 4],
    ) {
        Self::draw_fx_quad_yuv(ctx, fx, rect, uv, tex_size, mode, sharpen_weight, color, [0.0; 4]);
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_fx_quad_yuv(
        ctx: &ID3D11DeviceContext,
        fx: &PostFx,
        rect: RECT,
        uv: (f32, f32, f32, f32),
        tex_size: (u32, u32),
        mode: f32,
        sharpen_weight: f32,
        color: [f32; 4],
        yuv_info: [f32; 4],
    ) {
        let w = (rect.right - rect.left).max(1) as f32;
        let h = (rect.bottom - rect.top).max(1) as f32;
        ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
            TopLeftX: rect.left as f32,
            TopLeftY: rect.top as f32,
            Width: w,
            Height: h,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }]));
        let params = FxParams {
            uv_rect: [uv.0, uv.1, uv.2 - uv.0, uv.3 - uv.1],
            tex_info: [1.0 / tex_size.0.max(1) as f32, 1.0 / tex_size.1.max(1) as f32, sharpen_weight, mode],
            color,
            yuv_info,
        };
        ctx.UpdateSubresource(&fx.params, 0, None, &params as *const _ as *const _, 0, 0);
        ctx.Draw(3, 0);
    }

    /// Single-pass 3D pixel shader rendering for NV12/AYUV decoder outputs (bypasses Video Engine).
    #[allow(clippy::too_many_arguments)]
    unsafe fn try_draw_yuv_shader(
        &mut self,
        d: &Decoded,
        td: &D3D11_TEXTURE2D_DESC,
        video: (u32, u32),
        dst: RECT,
        int_scale: bool,
        use_bicubic: bool,
    ) -> Option<Result<()>> {
        if self.yuv_shader_disabled || !matches!(td.Format, DXGI_FORMAT_NV12 | DXGI_FORMAT_AYUV) {
            return None;
        }
        if !self.ensure_postfx() {
            return None;
        }
        let direct_srv = (td.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32) != 0;
        let (tex, slice) = if direct_srv {
            (d.texture.clone(), d.index)
        } else {
            // Decoder surface lacks SHADER_RESOURCE (some MFT drivers ignore MF_SA_D3D11_BINDFLAGS):
            // copy this single slice into a reusable SRV-capable GPU texture (still skips Video Engine).
            let support = self.device.CheckFormatSupport(td.Format).unwrap_or(0);
            if support & D3D11_FORMAT_SUPPORT_SHADER_SAMPLE.0 as u32 == 0 {
                self.yuv_shader_disabled = true;
                return None;
            }
            let key = (td.Width, td.Height, td.Format);
            if !self.yuv_copy.as_ref().is_some_and(|(_, k)| *k == key) {
                let copy_desc = D3D11_TEXTURE2D_DESC {
                    Width: td.Width,
                    Height: td.Height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: td.Format,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut t = None;
                if self.device.CreateTexture2D(&copy_desc, None, Some(&mut t)).is_err() {
                    self.yuv_shader_disabled = true;
                    return None;
                }
                self.nv12_srvs.clear();
                self.ayuv_srvs.clear();
                self.yuv_copy = Some((t.unwrap(), key));
            }
            let copy_tex = self.yuv_copy.as_ref().unwrap().0.clone();
            self.ctx.CopySubresourceRegion(&copy_tex, 0, 0, 0, 0, &d.texture, d.index, None);
            (copy_tex, 0)
        };
        let mut tex_desc = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut tex_desc);
        let tex_key = tex.as_raw() as usize;

        let is_nv12 = td.Format == DXGI_FORMAT_NV12;
        if is_nv12 && !self.nv12_srvs.contains_key(&tex_key) {
            if self.nv12_srvs.len() > 64 {
                self.nv12_srvs.clear();
            }
            let make_srv = |fmt: DXGI_FORMAT| -> Option<ID3D11ShaderResourceView> {
                let sd = D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: fmt,
                    ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2DARRAY,
                    Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2DArray: D3D11_TEX2D_ARRAY_SRV {
                            MostDetailedMip: 0,
                            MipLevels: 1,
                            FirstArraySlice: 0,
                            ArraySize: tex_desc.ArraySize.max(1),
                        },
                    },
                };
                let mut srv = None;
                self.device.CreateShaderResourceView(&tex, Some(&sd), Some(&mut srv)).ok()?;
                srv
            };
            let (Some(sy), Some(suv)) = (make_srv(DXGI_FORMAT_R8_UNORM), make_srv(DXGI_FORMAT_R8G8_UNORM)) else {
                self.yuv_shader_disabled = true;
                return None;
            };
            self.nv12_srvs.insert(tex_key, (sy, suv));
        } else if !is_nv12 && !self.ayuv_srvs.contains_key(&tex_key) {
            if self.ayuv_srvs.len() > 64 {
                self.ayuv_srvs.clear();
            }
            let sd = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2DArray: D3D11_TEX2D_ARRAY_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                        FirstArraySlice: 0,
                        ArraySize: tex_desc.ArraySize.max(1),
                    },
                },
            };
            let mut srv = None;
            if self.device.CreateShaderResourceView(&tex, Some(&sd), Some(&mut srv)).is_err() {
                self.yuv_shader_disabled = true;
                return None;
            }
            self.ayuv_srvs.insert(tex_key, srv.unwrap());
        }

        let rtv = match self.ensure_back_rtv() {
            Ok(r) => r,
            Err(e) => return Some(Err(e)),
        };
        let fx = self.postfx.as_ref().unwrap();
        let tex_sz = (tex_desc.Width.max(1), tex_desc.Height.max(1));
        let vis_w = video.0.min(tex_desc.Width).max(1) as f32;
        let vis_h = video.1.min(tex_desc.Height).max(1) as f32;
        let sx = vis_w / tex_sz.0 as f32;
        let sy = vis_h / tex_sz.1 as f32;
        let yuv_info = [
            slice as f32,
            (vis_w - 0.5) / tex_sz.0 as f32,
            (vis_h - 0.5) / tex_sz.1 as f32,
            0.0,
        ];

        let ctx = &self.ctx;
        ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
        ctx.IASetInputLayout(None);
        ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        ctx.VSSetShader(&fx.vs, None);
        if is_nv12 {
            let (sy_srv, suv_srv) = self.nv12_srvs[&tex_key].clone();
            ctx.PSSetShader(&fx.ps_nv12, None);
            ctx.PSSetShaderResources(1, Some(&[Some(sy_srv), Some(suv_srv)]));
        } else {
            let s_srv = self.ayuv_srvs[&tex_key].clone();
            ctx.PSSetShader(&fx.ps_ayuv, None);
            ctx.PSSetShaderResources(3, Some(&[Some(s_srv)]));
        }
        ctx.VSSetConstantBuffers(0, Some(&[Some(fx.params.clone())]));
        ctx.PSSetConstantBuffers(0, Some(&[Some(fx.params.clone())]));
        ctx.PSSetSamplers(0, Some(&[Some(fx.samp_linear.clone()), Some(fx.samp_point.clone())]));
        ctx.RSSetState(None);
        ctx.OMSetBlendState(None, None, 0xffff_ffff);
        ctx.OMSetDepthStencilState(None, 0);
        ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);

        let uv = self.viewport.visible_uv_rect();
        let uv_scaled = (uv.0 * sx, uv.1 * sy, uv.2 * sx, uv.3 * sy);
        let (mode, weight) = if int_scale {
            (2.0, 0.0)
        } else if use_bicubic {
            (4.0, if self.sharpen { 0.12 } else { 0.0 })
        } else if self.sharpen {
            (0.0, 0.14)
        } else {
            (1.0, 0.0)
        };
        Self::draw_fx_quad_yuv(ctx, fx, dst, uv_scaled, tex_sz, mode, weight, [0.0; 4], yuv_info);

        if let Some(mm) = self.viewport.minimap_rect(self.size, video) {
            let outer = RECT { left: mm.left - 2, top: mm.top - 2, right: mm.right + 2, bottom: mm.bottom + 2 };
            Self::draw_rect_outline(ctx, fx, outer, 2, [0.85, 0.88, 0.94, 1.0]);
            Self::draw_fx_quad_yuv(ctx, fx, mm, (0.0, 0.0, sx, sy), tex_sz, 1.0, 0.0, [0.0; 4], yuv_info);
            let mw = (mm.right - mm.left) as f32;
            let mh = (mm.bottom - mm.top) as f32;
            let box_rect = RECT {
                left: mm.left + (uv.0 * mw).round() as i32,
                top: mm.top + (uv.1 * mh).round() as i32,
                right: mm.left + (uv.2 * mw).round() as i32,
                bottom: mm.top + (uv.3 * mh).round() as i32,
            };
            Self::draw_rect_outline(ctx, fx, box_rect, 2, [0.22, 0.78, 1.0, 1.0]);
        }

        ctx.OMSetRenderTargets(None, None);
        ctx.PSSetShaderResources(1, Some(&[None, None, None]));

        let (interval, flags) = if self.vsync {
            (1, DXGI_PRESENT(0))
        } else if self.tearing {
            (0, DXGI_PRESENT_ALLOW_TEARING)
        } else {
            (0, DXGI_PRESENT(0))
        };
        Some(self.swapchain.Present(interval, flags).ok().context("Present"))
    }

    unsafe fn draw_rect_outline(
        ctx: &ID3D11DeviceContext,
        fx: &PostFx,
        r: RECT,
        t: i32,
        color: [f32; 4],
    ) {
        let rw = r.right - r.left;
        let rh = r.bottom - r.top;
        if rw <= 0 || rh <= 0 {
            return;
        }
        let t = t.max(1);
        let edges = [
            RECT { left: r.left, top: r.top, right: r.right, bottom: (r.top + t).min(r.bottom) },
            RECT { left: r.left, top: (r.bottom - t).max(r.top), right: r.right, bottom: r.bottom },
            RECT { left: r.left, top: r.top, right: (r.left + t).min(r.right), bottom: r.bottom },
            RECT { left: (r.right - t).max(r.left), top: r.top, right: r.right, bottom: r.bottom },
        ];
        for e in edges {
            if e.right > e.left && e.bottom > e.top {
                Self::draw_fx_quad(ctx, fx, e, (0.0, 0.0, 1.0, 1.0), (1, 1), 3.0, 0.0, color);
            }
        }
    }

    /// Draws a decoded picture (`video` = picture size) letterboxed into the window and presents.
    pub fn draw(&mut self, d: &Decoded, video: (u32, u32)) -> Result<()> {
        unsafe {
            if !self.waitable.is_invalid() && !self.waitable.0.is_null() {
                WaitForSingleObjectEx(self.waitable, 16, false);
            }
            let mut td = D3D11_TEXTURE2D_DESC::default();
            d.texture.GetDesc(&mut td);
            let dst = self.viewport.video_rect(self.size, video);
            let dst_w = (dst.right - dst.left).max(1) as u32;
            let dst_h = (dst.bottom - dst.top).max(1) as u32;
            let zoomed = self.viewport.is_zoomed();
            let int_scale = is_exact_integer_scale(video, dst, self.viewport.zoom);
            let use_bicubic = !int_scale && dst_w * 2 >= video.0 && dst_h * 2 >= video.1;
            let want_fx = zoomed || use_bicubic || (self.sharpen && !int_scale);
            let use_fx = want_fx && self.ensure_postfx();

            // Direct shader draw for BGRA SRV textures (e.g. RIV lossless/composite and 4:4:4 canvas):
            // avoids ID3D11VideoDevice::CreateVideoProcessorInputView on BGRA, which fails with
            // E_INVALIDARG (0x80070057) on many AMD/Intel drivers and isn't needed for RGB textures.
            let can_direct_bgra = td.Format == DXGI_FORMAT_B8G8R8A8_UNORM
                && (td.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32) != 0
                && td.ArraySize == 1
                && self.ensure_postfx();
            if can_direct_bgra {
                let key = d.texture.as_raw() as usize;
                if !self.bgra_srvs.contains_key(&key) {
                    if self.bgra_srvs.len() > 64 {
                        self.bgra_srvs.clear();
                    }
                    let mut srv = None;
                    self.device
                        .CreateShaderResourceView(&d.texture, None, Some(&mut srv))
                        .context("CreateShaderResourceView (BGRA)")?;
                    self.bgra_srvs.insert(key, srv.unwrap());
                }
                let srv = self.bgra_srvs[&key].clone();
                let rtv = self.ensure_back_rtv()?;
                let fx = self.postfx.as_ref().unwrap();
                let tex_sz = (td.Width.max(1), td.Height.max(1));
                let sx = video.0.min(td.Width) as f32 / tex_sz.0 as f32;
                let sy = video.1.min(td.Height) as f32 / tex_sz.1 as f32;

                let ctx = &self.ctx;
                ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
                ctx.IASetInputLayout(None);
                ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                ctx.VSSetShader(&fx.vs, None);
                ctx.PSSetShader(&fx.ps, None);
                ctx.VSSetConstantBuffers(0, Some(&[Some(fx.params.clone())]));
                ctx.PSSetConstantBuffers(0, Some(&[Some(fx.params.clone())]));
                ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
                ctx.PSSetSamplers(0, Some(&[Some(fx.samp_linear.clone()), Some(fx.samp_point.clone())]));
                ctx.RSSetState(None);
                ctx.OMSetBlendState(None, None, 0xffff_ffff);
                ctx.OMSetDepthStencilState(None, 0);
                ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);

                let uv = self.viewport.visible_uv_rect();
                let uv_scaled = (uv.0 * sx, uv.1 * sy, uv.2 * sx, uv.3 * sy);
                let (mode, weight) = if int_scale {
                    (2.0, 0.0)
                } else if use_bicubic {
                    (4.0, if self.sharpen { 0.12 } else { 0.0 })
                } else if self.sharpen {
                    (0.0, 0.14)
                } else {
                    (1.0, 0.0)
                };
                Self::draw_fx_quad(ctx, fx, dst, uv_scaled, tex_sz, mode, weight, [0.0; 4]);

                if let Some(mm) = self.viewport.minimap_rect(self.size, video) {
                    let outer = RECT { left: mm.left - 2, top: mm.top - 2, right: mm.right + 2, bottom: mm.bottom + 2 };
                    Self::draw_rect_outline(ctx, fx, outer, 2, [0.85, 0.88, 0.94, 1.0]);
                    Self::draw_fx_quad(ctx, fx, mm, (0.0, 0.0, sx, sy), tex_sz, 1.0, 0.0, [0.0; 4]);
                    let mw = (mm.right - mm.left) as f32;
                    let mh = (mm.bottom - mm.top) as f32;
                    let box_rect = RECT {
                        left: mm.left + (uv.0 * mw).round() as i32,
                        top: mm.top + (uv.1 * mh).round() as i32,
                        right: mm.left + (uv.2 * mw).round() as i32,
                        bottom: mm.top + (uv.3 * mh).round() as i32,
                    };
                    Self::draw_rect_outline(ctx, fx, box_rect, 2, [0.22, 0.78, 1.0, 1.0]);
                }

                ctx.OMSetRenderTargets(None, None);
                ctx.PSSetShaderResources(0, Some(&[None]));

                let (interval, flags) = if self.vsync {
                    (1, DXGI_PRESENT(0))
                } else if self.tearing {
                    (0, DXGI_PRESENT_ALLOW_TEARING)
                } else {
                    (0, DXGI_PRESENT(0))
                };
                self.swapchain.Present(interval, flags).ok().context("Present")?;
                return Ok(());
            }

            if let Some(res) = self.try_draw_yuv_shader(d, &td, video, dst, int_scale, use_bicubic) {
                return res;
            }

            let stage_size = if !use_fx {
                self.size
            } else if zoomed || use_bicubic {
                (video.0.max(1), video.1.max(1))
            } else {
                (dst_w, dst_h)
            };

            self.ensure_vp((td.Width, td.Height), td.Format, stage_size)?;
            if use_fx {
                let en = self.vp.as_ref().unwrap().en.clone();
                if let Err(e) = self.ensure_stage(stage_size, &en) {
                    super::log_crumb(&format!("stage_disabled {e:#}"));
                    self.stage = None;
                    if stage_size != self.size {
                        self.ensure_vp((td.Width, td.Height), td.Format, self.size)?;
                    }
                }
            }

            let vp = self.vp.as_mut().unwrap();
            let key = (d.texture.as_raw() as usize, d.index);
            if !vp.inputs.contains_key(&key) {
                if vp.inputs.len() > 64 {
                    vp.inputs.clear();
                }
                let ivd = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: d.index },
                    },
                };
                let mut view = None;
                self.vdev
                    .CreateVideoProcessorInputView(&d.texture, &vp.en, &ivd, Some(&mut view))
                    .context("CreateVideoProcessorInputView")?;
                vp.inputs.insert(key, view.unwrap());
            }
            let input = vp.inputs[&key].clone();

            // Coded size can exceed the picture (e.g. 1080 coded as 1088).
            let src = RECT {
                left: 0,
                top: 0,
                right: video.0.min(td.Width) as i32,
                bottom: video.1.min(td.Height) as i32,
            };

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: ManuallyDrop::new(Some(input)),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            };

            let can_fx = use_fx && self.stage.is_some();
            if can_fx {
                let stage = self.stage.as_ref().unwrap();
                let stage_rect = RECT { left: 0, top: 0, right: stage.size.0 as i32, bottom: stage.size.1 as i32 };
                self.vctx.VideoProcessorSetStreamSourceRect(&vp.vp, 0, true, Some(&src));
                self.vctx.VideoProcessorSetStreamDestRect(&vp.vp, 0, true, Some(&stage_rect));
                let r = self.vctx.VideoProcessorBlt(&vp.vp, &stage.vp_out, 0, std::slice::from_ref(&stream));
                ManuallyDrop::drop(&mut stream.pInputSurface);
                r.context("VideoProcessorBlt (stage)")?;

                let rtv = self.ensure_back_rtv()?;
                let fx = self.postfx.as_ref().unwrap();
                let srv = self.stage.as_ref().unwrap().srv.clone();
                let stage_sz = self.stage.as_ref().unwrap().size;

                let ctx = &self.ctx;
                ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
                ctx.IASetInputLayout(None);
                ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                ctx.VSSetShader(&fx.vs, None);
                ctx.PSSetShader(&fx.ps, None);
                ctx.VSSetConstantBuffers(0, Some(&[Some(fx.params.clone())]));
                ctx.PSSetConstantBuffers(0, Some(&[Some(fx.params.clone())]));
                ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
                ctx.PSSetSamplers(0, Some(&[Some(fx.samp_linear.clone()), Some(fx.samp_point.clone())]));
                ctx.RSSetState(None);
                ctx.OMSetBlendState(None, None, 0xffff_ffff);
                ctx.OMSetDepthStencilState(None, 0);
                ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);

                let uv = self.viewport.visible_uv_rect();
                let (mode, weight) = if int_scale {
                    (2.0, 0.0) // exact integer pixel scale: point sample, zero ringing
                } else if use_bicubic {
                    (4.0, if self.sharpen { 0.12 } else { 0.0 }) // 5-tap Catmull-Rom Bicubic (+ optional CAS)
                } else if self.sharpen {
                    (0.0, 0.14) // CAS sharpening on sub-0.5x downscale
                } else {
                    (1.0, 0.0) // linear sample
                };
                Self::draw_fx_quad(ctx, fx, dst, uv, stage_sz, mode, weight, [0.0; 4]);

                if let Some(mm) = self.viewport.minimap_rect(self.size, video) {
                    // Subtle border around the minimap, then full frame, then bright viewport indicator.
                    let outer = RECT { left: mm.left - 2, top: mm.top - 2, right: mm.right + 2, bottom: mm.bottom + 2 };
                    Self::draw_rect_outline(ctx, fx, outer, 2, [0.85, 0.88, 0.94, 1.0]);
                    Self::draw_fx_quad(ctx, fx, mm, (0.0, 0.0, 1.0, 1.0), stage_sz, 1.0, 0.0, [0.0; 4]);
                    let mw = (mm.right - mm.left) as f32;
                    let mh = (mm.bottom - mm.top) as f32;
                    let box_rect = RECT {
                        left: mm.left + (uv.0 * mw).round() as i32,
                        top: mm.top + (uv.1 * mh).round() as i32,
                        right: mm.left + (uv.2 * mw).round() as i32,
                        bottom: mm.top + (uv.3 * mh).round() as i32,
                    };
                    Self::draw_rect_outline(ctx, fx, box_rect, 2, [0.22, 0.78, 1.0, 1.0]);
                }

                // Unbind SRV/RTV so VideoProcessorBlt on the next frame never sees a resource hazard.
                ctx.OMSetRenderTargets(None, None);
                ctx.PSSetShaderResources(0, Some(&[None]));
            } else {
                // Fast path: 1:1 / integer scale or sharpen disabled -> single direct VideoProcessorBlt.
                self.vctx.VideoProcessorSetStreamSourceRect(&vp.vp, 0, true, Some(&src));
                self.vctx.VideoProcessorSetStreamDestRect(&vp.vp, 0, true, Some(&dst));
                let r = self.vctx.VideoProcessorBlt(&vp.vp, &vp.out, 0, std::slice::from_ref(&stream));
                ManuallyDrop::drop(&mut stream.pInputSurface);
                r.context("VideoProcessorBlt")?;
            }

            let (interval, flags) = if self.vsync {
                (1, DXGI_PRESENT(0))
            } else if self.tearing {
                (0, DXGI_PRESENT_ALLOW_TEARING)
            } else {
                (0, DXGI_PRESENT(0))
            };
            self.swapchain.Present(interval, flags).ok().context("Present")?;
        }
        Ok(())
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        if !self.waitable.is_invalid() && !self.waitable.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.waitable);
            }
            self.waitable = HANDLE::default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_clamp_and_uv_rect() {
        let mut vp = Viewport { zoom: 2.0, pan_x: 0.0, pan_y: 1.0 };
        vp.clamp();
        assert_eq!(vp.zoom, 2.0);
        assert!((vp.pan_x - 0.25).abs() < 1e-5);
        assert!((vp.pan_y - 0.75).abs() < 1e-5);
        let (u0, v0, u1, v1) = vp.visible_uv_rect();
        assert!((u0 - 0.0).abs() < 1e-5 && (u1 - 0.5).abs() < 1e-5);
        assert!((v0 - 0.5).abs() < 1e-5 && (v1 - 1.0).abs() < 1e-5);

        vp.zoom = 0.5;
        vp.clamp();
        assert_eq!(vp, Viewport::default());
    }

    #[test]
    fn viewport_client_to_norm_maps_zoomed_region() {
        let mut vp = Viewport { zoom: 2.0, pan_x: 0.75, pan_y: 0.25 };
        vp.clamp();
        // Top-left of video area maps to (0.5, 0.0) in full video when panned to top-right quadrant.
        let (nx, ny) = vp.client_to_norm((1920, 1080), (1920, 1080), 0, 0);
        assert!((nx as i32 - 32768).abs() <= 2);
        assert_eq!(ny, 0);
        // Bottom-right maps to (1.0, 0.5).
        let (nx, ny) = vp.client_to_norm((1920, 1080), (1920, 1080), 1919, 1079);
        assert_eq!(nx, 65535);
        assert!((ny as i32 - 32768).abs() <= 2);
    }

    #[test]
    fn minimap_rect_and_pan() {
        let mut vp = Viewport::default();
        assert!(vp.minimap_rect((1920, 1080), (1920, 1080)).is_none());
        vp.zoom = 2.0;
        let mm = vp.minimap_rect((1920, 1080), (1920, 1080)).unwrap();
        assert_eq!(mm.right, 1920 - 16);
        assert_eq!(mm.bottom, 1080 - 16);
        assert_eq!(mm.right - mm.left, 180);
        vp.pan_from_minimap(mm, mm.left, mm.top);
        assert!((vp.pan_x - 0.25).abs() < 1e-5);
        assert!((vp.pan_y - 0.25).abs() < 1e-5);
    }

    #[test]
    fn integer_scale_detection() {
        let dst_1x = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert!(is_exact_integer_scale((1920, 1080), dst_1x, 1.0));
        let dst_2x = RECT { left: 0, top: 0, right: 3840, bottom: 2160 };
        assert!(is_exact_integer_scale((1920, 1080), dst_2x, 1.0));
        assert!(is_exact_integer_scale((3840, 2160), dst_2x, 2.0));
        let dst_frac = RECT { left: 0, top: 0, right: 2560, bottom: 1440 };
        assert!(!is_exact_integer_scale((1920, 1080), dst_frac, 1.0));
    }

    #[test]
    fn postfx_shader_compiles_for_all_modes() {
        unsafe {
            assert!(!compile_fx(s!("vs"), s!("vs_4_0")).unwrap().is_empty());
            assert!(!compile_fx(s!("ps"), s!("ps_4_0")).unwrap().is_empty());
            assert!(!compile_fx(s!("ps_nv12"), s!("ps_4_0")).unwrap().is_empty());
            assert!(!compile_fx(s!("ps_ayuv"), s!("ps_4_0")).unwrap().is_empty());
        }
    }

    #[test]
    fn bt709_studio_yuv_rgb_roundtrip() {
        // Matches yuv709_to_rgb in POSTFX_SHADER and rgb_to_yuv709 in host capture shader.
        for (r, g, b) in [(0.0f32, 0.0, 0.0), (1.0, 1.0, 1.0), (1.0, 0.0, 0.0), (0.0, 1.0, 0.0), (0.0, 0.0, 1.0), (0.4, 0.7, 0.2)] {
            let y = (16.0 + 219.0 * (0.2126 * r + 0.7152 * g + 0.0722 * b)) / 255.0;
            let cb = (128.0 + 224.0 * (-0.114572 * r - 0.385428 * g + 0.5 * b)) / 255.0;
            let cr = (128.0 + 224.0 * (0.5 * r - 0.454153 * g - 0.045847 * b)) / 255.0;
            let yy = (y * 255.0 - 16.0) / 219.0;
            let cx = (cb * 255.0 - 128.0) / 224.0;
            let cy = (cr * 255.0 - 128.0) / 224.0;
            let rr = (yy + 1.5748 * cy).clamp(0.0, 1.0);
            let gg = (yy - 0.187324 * cx - 0.468124 * cy).clamp(0.0, 1.0);
            let bb = (yy + 1.8556 * cx).clamp(0.0, 1.0);
            assert!((rr - r).abs() < 0.005 && (gg - g).abs() < 0.005 && (bb - b).abs() < 0.005, "rgb=({r},{g},{b}) got=({rr},{gg},{bb})");
        }
    }
}
