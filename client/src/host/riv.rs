//! RIV (Real-time Interactive Video) Windows host encoder using `riv-gpu` (D3D11 + NVENC + CPU
//! lossless `riv-core`, with automatic Spatial video window partitioning).
//!
//! Runs on a dedicated `Worker` thread (just like native NVENC / Quick Sync) using
//! `Device::attach_shared`, so DXGI capture and RIV compute/CPU/NVENC overlap cleanly.

use super::encoder::{EncStats, Encoded, Output};
use super::worker::{Blocking, Worker};
use crate::net::now_us;
use anyhow::{anyhow, Context, Result};
use riv_gpu::d3d11::{Device as RivDevice, Frame as RivFrame, Path, Preset, Stream, StreamConfig};
use riv_hybrid::{Budget, Partition, Size, Video, VideoSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::core::Interface as _;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows_riv::core::Interface as _;
use windows_riv::Win32::Graphics::Direct3D11::{
    ID3D11Device as RivD3D11Device, ID3D11DeviceContext as RivD3D11Context,
    ID3D11Texture2D as RivD3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows_riv::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

/// Cap steady-state lossless delta size so updates stay under uulan's `BIG_FRAME_PKTS` (48 pkts,
/// ~66 KB), keeping LAN wire time < 1 ms while letting heavy motion switch to NVENC immediately.
const MAX_DELTA_BYTES: usize = 64 * 1024;
/// On idle refinement, allow larger 4-worker parallel strip deltas (~320 KB) without
/// setting `refresh > delta` (which triggers single-threaded DEFLATE-5 `ColumnSeed`, taking
/// 60-120 ms on 2K/2.8K desktops and stalling latency right when the user stops moving).
const IDLE_REFINE_DELTA_BYTES: usize = 320 * 1024;
/// Larger one-time allowance for the very first keyframe or an explicit keyframe refresh.
const FIRST_REFRESH_BYTES: usize = 768 * 1024;

struct PooledTex {
    tex: RivD3D11Texture2D,
    lease: Arc<()>,
}

/// Capture-thread staging pool: copies each captured texture into an immutable leased D3D11
/// texture in ~0.05 ms before handing it to the worker thread, so `Capture` can immediately
/// overwrite its own surface on the next refresh.
struct CapturePool {
    d3d_device: RivD3D11Device,
    d3d_ctx: RivD3D11Context,
    riv_device: RivDevice,
    pool: Vec<PooledTex>,
    last_frame: Option<RivFrame>,
    width: u32,
    height: u32,
}

unsafe impl Send for CapturePool {}

#[derive(Clone)]
struct RivJob {
    frame: RivFrame,
    refinement: bool,
}

unsafe impl Send for RivJob {}

struct WorkerState {
    stream: Stream,
    fps: u32,
    kbps: u32,
    burst_ms: u16,
    started: bool,
}

unsafe impl Send for WorkerState {}

struct RivWorkerCore {
    state: Mutex<WorkerState>,
    force_key: AtomicBool,
    next_id: Arc<AtomicU32>,
    out: Output,
    stats: Arc<EncStats>,
}

impl Blocking<RivJob> for RivWorkerCore {
    fn encode(&self, job: &RivJob, capture_us: u64) -> Result<()> {
        let t0 = now_us();
        let force_key = self.force_key.swap(false, Relaxed);
        let packet = {
            let mut st = self.state.lock().unwrap();
            if job.refinement && !force_key && !st.stream.request_refinement() {
                return Ok(());
            }
            let kbps = st.kbps;
            let fps = st.fps.clamp(1, 240) as u16;
            let mut budget = Budget::from_link(kbps, fps, st.burst_ms, 0);
            if !st.started || force_key {
                budget.delta = budget.delta.min(MAX_DELTA_BYTES);
                let first = Budget::from_link(kbps, fps, 500, 0).refresh;
                budget.refresh = first.min(FIRST_REFRESH_BYTES).max(budget.delta);
            } else if job.refinement {
                let cap = budget.refresh.min(IDLE_REFINE_DELTA_BYTES);
                budget.delta = cap;
                budget.refresh = cap;
            } else {
                budget.delta = budget.delta.min(MAX_DELTA_BYTES);
                budget.refresh = budget.delta;
            }
            let pkt = st
                .stream
                .submit_framed(&job.frame, kbps, budget, force_key)
                .context("RIV submit_framed")?;
            if pkt.is_some() {
                st.started = true;
            }
            pkt
        };

        if let Some(pkt) = packet {
            let id = self.next_id.fetch_add(1, Relaxed);
            self.stats.frames.fetch_add(1, Relaxed);
            if pkt.key {
                self.stats.keyframes.fetch_add(1, Relaxed);
            }
            self.stats.times.lock().unwrap().record(now_us().saturating_sub(t0));
            (self.out)(Encoded { data: pkt.data, key: pkt.key, ltr: false, capture_us, id });
        }
        Ok(())
    }
}

pub struct RivEncoder {
    worker: Worker<RivWorkerCore, RivJob>,
    pool: Mutex<CapturePool>,
    pub name: String,
}

unsafe fn bridge_device(dev: &ID3D11Device) -> Result<RivD3D11Device> {
    let raw = dev.as_raw();
    RivD3D11Device::from_raw_borrowed(&raw)
        .map(|d| d.clone())
        .ok_or_else(|| anyhow!("null ID3D11Device"))
}

unsafe fn bridge_texture(tex: &ID3D11Texture2D) -> Result<RivD3D11Texture2D> {
    let raw = tex.as_raw();
    RivD3D11Texture2D::from_raw_borrowed(&raw)
        .map(|t| t.clone())
        .ok_or_else(|| anyhow!("null ID3D11Texture2D"))
}

fn alloc_pool_tex(dev: &RivD3D11Device, width: u32, height: u32) -> Result<PooledTex> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    unsafe {
        dev.CreateTexture2D(&desc, None, Some(&mut tex))
            .context("RIV pool CreateTexture2D")?;
    }
    Ok(PooledTex { tex: tex.context("RIV pool texture missing")?, lease: Arc::new(()) })
}

/// Default to `Partition::Whole` for smooth 120 Hz desktop scrolling: `Partition::Auto` runs
/// full-frame GPU->CPU readback (`spatial::detect`) and lazily creates a second NVENC session
/// (+40-80 ms stall) whenever a scrolling browser/editor pane looks like a video window.
/// Set `UULAN_RIV_PARTITION=auto` to opt into heuristic Spatial video-window mode.
fn partition_from_env() -> Partition {
    match std::env::var("UULAN_RIV_PARTITION").ok().as_deref() {
        Some("auto") | Some("AUTO") => Partition::Auto,
        _ => Partition::Whole,
    }
}

fn burst_ms_from_env() -> u16 {
    std::env::var("UULAN_RIV_BURST_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u16>().ok())
        .map(|v| v.clamp(20, 500))
        .unwrap_or(60)
}

/// Mirrors `nvenc.rs::baseline_preset`: high-res / 120 Hz uses P1/P2 so NVENC never exceeds the
/// frame budget on RTX 3050 (e.g. 2880×1800@120 -> P1, 2560×1440@120 -> P2).
fn baseline_preset(w: u32, h: u32, fps: u32) -> Preset {
    if let Ok(v) = std::env::var("UULAN_RIV_PRESET") {
        match v.trim().to_ascii_lowercase().as_str() {
            "p1" | "1" => return Preset::P1,
            "p2" | "2" => return Preset::P2,
            "p3" | "3" => return Preset::P3,
            "p4" | "4" => return Preset::P4,
            "p5" | "5" => return Preset::P5,
            "p6" | "6" => return Preset::P6,
            "p7" | "7" => return Preset::P7,
            _ => {}
        }
    }
    let mp = (w as f64 * h as f64) / 1_000_000.0;
    let budget_ms = 0.75 * (1000.0 / fps.max(1) as f64);
    if mp > 4.2 && budget_ms < 7.0 {
        Preset::P1
    } else if mp > 4.2 || budget_ms < 7.0 {
        Preset::P2
    } else if mp > 2.2 || budget_ms < 10.5 {
        Preset::P3
    } else {
        Preset::P4
    }
}

fn codec_label(video: Option<Video>, preset: Preset) -> String {
    match video {
        Some(Video::Av1) => format!("RIV (CPU + NVENC AV1 {preset:?})"),
        Some(Video::Hevc) => format!("RIV (CPU + NVENC HEVC {preset:?})"),
        Some(Video::H264) => format!("RIV (CPU + NVENC H.264 {preset:?})"),
        None => "RIV (CPU Lossless)".into(),
    }
}

/// Clamps and aligns dimensions to RIV's valid even range (`2..=4096` × `2..=2304`).
pub fn clamp_riv_size((w, h): (u32, u32)) -> (u32, u32) {
    let w = (w.clamp(2, 4096) & !1).max(2);
    let h = (h.clamp(2, 2304) & !1).max(2);
    (w, h)
}

impl RivEncoder {
    pub fn new(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        fps: u32,
        kbps: u32,
        next_id: Arc<AtomicU32>,
        out: Output,
        stats: Arc<EncStats>,
    ) -> Result<Self> {
        let size = Size::new(width as usize, height as usize)
            .with_context(|| format!("invalid RIV size {width}x{height}"))?;
        let d3d_device = unsafe { bridge_device(device)? };
        let d3d_ctx = unsafe { d3d_device.GetImmediateContext().context("RIV GetImmediateContext")? };
        // `Capture` enables `ID3D11Multithread` on `device`; use `attach_shared` so the worker
        // thread serializes its compute dispatches safely alongside the capture thread.
        let stream_dev = unsafe {
            RivDevice::attach_shared(d3d_device.clone(), size)
                .or_else(|_| RivDevice::attach(d3d_device.clone(), size))?
        };
        let pool_dev = unsafe {
            RivDevice::attach_shared(d3d_device.clone(), size)
                .or_else(|_| RivDevice::attach(d3d_device.clone(), size))?
        };
        let session_id = NEXT_SESSION_ID.fetch_add(1, Relaxed);
        let fps_clamped = fps.clamp(1, 240);
        let kbps_clamped = kbps.clamp(64, 500_000);
        let preset = baseline_preset(width, height, fps_clamped);
        let burst_ms = burst_ms_from_env();
        let mut cfg = StreamConfig::new(
            session_id,
            fps_clamped as u16,
            kbps_clamped,
            VideoSet::HEVC | VideoSet::H264,
        );
        cfg.path = Path::Interactive;
        cfg.preset = preset;
        cfg.require_video = false;

        let mut stream = Stream::open_auto(stream_dev, cfg).context("RIV Stream::open_auto")?;
        let part = partition_from_env();
        let _ = stream.set_partition(part);
        let name = codec_label(stream.session().video(), preset);
        super::log(format!(
            "RIV encoder opened: {name} {}x{}@{} {} kbps burst={}ms partition={part:?}",
            width, height, fps_clamped, kbps_clamped, burst_ms
        ));
        let core = RivWorkerCore {
            state: Mutex::new(WorkerState {
                stream,
                fps: fps_clamped,
                kbps: kbps_clamped,
                burst_ms,
                started: false,
            }),
            force_key: AtomicBool::new(true),
            next_id,
            out,
            stats,
        };
        let worker = Worker::new(core, "host-riv")?;
        Ok(Self {
            worker,
            pool: Mutex::new(CapturePool {
                d3d_device,
                d3d_ctx,
                riv_device: pool_dev,
                pool: Vec::with_capacity(4),
                last_frame: None,
                width,
                height,
            }),
            name,
        })
    }

    pub fn wait_ready(&self, d: Duration) -> bool {
        self.worker.wait_ready(d)
    }

    pub fn request_keyframe(&self) {
        self.worker.enc.force_key.store(true, Relaxed);
    }

    pub fn set_rate(&self, fps: u32, kbps: u32) {
        let mut st = self.worker.enc.state.lock().unwrap();
        st.fps = fps.clamp(1, 240);
        st.kbps = kbps.clamp(64, 500_000);
    }

    /// Re-submits the last immutable lease for one idle lossless refinement (matching airhand).
    pub fn submit_refinement(&self, capture_us: u64) -> Result<()> {
        let last = self.pool.lock().unwrap().last_frame.clone();
        if let Some(frame) = last {
            self.worker.submit(&RivJob { frame, refinement: true }, capture_us)?;
        }
        Ok(())
    }

    pub fn submit(&self, tex: &ID3D11Texture2D, capture_us: u64) -> Result<()> {
        let src = unsafe { bridge_texture(tex)? };
        let frame = {
            let mut p = self.pool.lock().unwrap();
            let slot_idx = match p.pool.iter().position(|t| Arc::strong_count(&t.lease) == 1) {
                Some(i) => i,
                None => {
                    let t = alloc_pool_tex(&p.d3d_device, p.width, p.height)?;
                    p.pool.push(t);
                    p.pool.len() - 1
                }
            };
            let (dst_tex, lease) = {
                let t = &p.pool[slot_idx];
                (t.tex.clone(), t.lease.clone())
            };
            unsafe {
                p.d3d_ctx.CopyResource(&dst_tex, &src);
            }
            let frame = unsafe {
                p.riv_device
                    .import_leased(dst_tex, lease)
                    .context("RIV import_leased")?
            };
            p.last_frame = Some(frame.clone());
            frame
        };
        self.worker.submit(&RivJob { frame, refinement: false }, capture_us)
    }
}
