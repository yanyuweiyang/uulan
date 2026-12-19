//! Windows.Graphics.Capture (WGC) fallback for single-display GPU capture when DXGI
//! Desktop Duplication is unavailable (hybrid laptops, virtual/remote sessions, driver quirks).

use anyhow::{Context, Result};
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Graphics::Capture::{Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{RECT, RPC_E_CHANGED_MODE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{MonitorFromRect, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

pub struct WgcCapture {
    d3d_device: IDirect3DDevice,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: (u32, u32),
}

impl WgcCapture {
    pub fn new(device: &ID3D11Device, rect: RECT, size: (u32, u32)) -> Result<Self> {
        unsafe {
            if let Err(e) = RoInitialize(RO_INIT_MULTITHREADED) {
                if e.code() != RPC_E_CHANGED_MODE {
                    return Err(anyhow::Error::from(e).context("RoInitialize"));
                }
            }
            let dxgi: IDXGIDevice = device.cast().context("WGC IDXGIDevice")?;
            let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi).context("CreateDirect3D11DeviceFromDXGIDevice")?;
            let d3d_device: IDirect3DDevice = inspectable.cast().context("WGC IDirect3DDevice")?;
            let monitor = MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST);
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .context("IGraphicsCaptureItemInterop")?;
            let item: GraphicsCaptureItem = interop.CreateForMonitor(monitor).context("WGC CreateForMonitor")?;

            let item_sz = item.Size().unwrap_or(SizeInt32 {
                Width: size.0.max(1) as i32,
                Height: size.1.max(1) as i32,
            });
            let init_w = item_sz.Width.max(1) as u32;
            let init_h = item_sz.Height.max(1) as u32;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &d3d_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                SizeInt32 { Width: init_w as i32, Height: init_h as i32 },
            )
            .context("WGC CreateFreeThreaded")?;
            let session = pool.CreateCaptureSession(&item).context("WGC CreateCaptureSession")?;
            // Keep cursor separate (just like DXGI Desktop Duplication) so Capture::update_pointer
            // handles both cursor_in_video=false and cursor_in_video=true uniformly.
            let _ = session.SetIsCursorCaptureEnabled(false);
            let _ = session.SetIsBorderRequired(false);
            session.StartCapture().context("WGC StartCapture")?;

            Ok(Self { d3d_device, pool, session, size: (init_w, init_h) })
        }
    }

    /// Drains queued frames and returns the newest frame guard alongside its GPU BGRA texture,
    /// keeping the `Direct3D11CaptureFrame` alive until the caller finishes copying it.
    pub fn acquire(&mut self, timeout_ms: u32) -> Result<Option<(Direct3D11CaptureFrame, ID3D11Texture2D, (u32, u32))>> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        let mut newest = None;
        loop {
            while let Ok(frame) = self.pool.TryGetNextFrame() {
                newest = Some(frame);
            }
            if newest.is_some() {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            std::thread::sleep((deadline - now).min(Duration::from_millis(1)));
        }
        let frame = newest.unwrap();
        let content_sz = frame.ContentSize().unwrap_or(SizeInt32 {
            Width: self.size.0 as i32,
            Height: self.size.1 as i32,
        });
        let cw = content_sz.Width.max(1) as u32;
        let ch = content_sz.Height.max(1) as u32;
        if (cw, ch) != self.size {
            let _ = self.pool.Recreate(
                &self.d3d_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                SizeInt32 { Width: cw as i32, Height: ch as i32 },
            );
            self.size = (cw, ch);
        }
        let surface = frame.Surface().context("WGC frame Surface")?;
        let access: IDirect3DDxgiInterfaceAccess = surface.cast().context("WGC IDirect3DDxgiInterfaceAccess")?;
        let tex: ID3D11Texture2D = unsafe { access.GetInterface() }.context("WGC GetInterface<ID3D11Texture2D>")?;
        Ok(Some((frame, tex, (cw, ch))))
    }
}

impl Drop for WgcCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
