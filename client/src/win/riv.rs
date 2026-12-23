//! Windows viewer decoder for RIV Hybrid streams (`riv-hybrid` `SurfaceReceiver` + existing
//! hardware MFT/D3D11VA video decoder + D3D11 Spatial compositor).
//!
//! Includes two receiver-side optimizations ported from `riv-gpu`'s `ScreenTexture` & `pixels`:
//! - SSSE3 SIMD `pack16` (16-pixel parallel RGB24 -> BGRA8 conversion)
//! - GPU double-buffered `CopySubresourceRegion` motion blit on `screen.motion` (scroll/drag)
//! - `feed()` / `present_surface()` split so multi-frame render batches upload & composite once.

use super::decoder::{Backend, Decoded, Decoder, Keep};
use anyhow::{anyhow, bail, Context, Result};
use riv_hybrid::{Region, ScreenId, Session, Size, SurfaceReceiver, Video, HEADER};
use std::collections::HashMap;
use std::io;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};

struct SpatialVp {
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    out_view: ID3D11VideoProcessorOutputView,
    out_tex_raw: usize,
    inputs: HashMap<(usize, u32), ID3D11VideoProcessorInputView>,
    in_size: (u32, u32),
    out_size: (u32, u32),
}

struct VideoDec {
    dec: Decoder,
    size: (u32, u32),
    hevc: bool,
}

struct ScreenCache {
    front: ID3D11Texture2D,
    back: Option<ID3D11Texture2D>,
    dims: (u32, u32),
}

pub struct RivDecoder {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    fps: u32,
    session: Option<Session>,
    receiver: Option<SurfaceReceiver<Arc<Decoded>>>,
    /// Small LRU cache (up to 2 decoders: e.g. full-screen + active Spatial crop) so switching
    /// between full-screen video and a cropped window never destroys & recreates D3D11VA.
    video_decs: Vec<VideoDec>,
    screen: Option<ScreenCache>,
    screen_id: Option<ScreenId>,
    comp_tex: Option<(ID3D11Texture2D, (u32, u32))>,
    vp: Option<SpatialVp>,
    pixels: Vec<[u8; 4]>,
    tiles: Vec<u8>,
    overlays: Vec<Region>,
    pub name: String,
    pub stream_changed: bool,
}

/// Converts tightly packed RGB24 (`src.len() == dst.len() * 3`) into BGRA8 using SSSE3 when available.
fn pack_rgb_to_bgra(src: &[u8], dst: &mut [[u8; 4]]) {
    debug_assert_eq!(src.len(), dst.len() * 3);
    let mut n = 0usize;
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("ssse3") {
        let blocks = dst.len() / 16;
        if blocks > 0 {
            unsafe {
                pack16_ssse3(src.as_ptr(), dst.as_mut_ptr(), blocks);
            }
            n = blocks * 16;
        }
    }
    let tail_src = &src[n * 3..];
    for (p, q) in tail_src.chunks_exact(3).zip(&mut dst[n..]) {
        *q = [p[2], p[1], p[0], 255];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn pack16_ssse3(mut src: *const u8, mut dst: *mut [u8; 4], blocks: usize) {
    use std::arch::x86_64::*;
    let mask = _mm_setr_epi8(2, 1, 0, -1, 5, 4, 3, -1, 8, 7, 6, -1, 11, 10, 9, -1);
    let alpha = _mm_set1_epi32(-16777216); // 0xFF00_0000
    for _ in 0..blocks {
        let p = src.cast::<__m128i>();
        let q = dst.cast::<__m128i>();
        let a = _mm_loadu_si128(p);
        let b = _mm_loadu_si128(p.add(1));
        let c = _mm_loadu_si128(p.add(2));
        let v0 = a;
        let v1 = _mm_alignr_epi8::<12>(b, a);
        let v2 = _mm_alignr_epi8::<8>(c, b);
        let v3 = _mm_srli_si128::<4>(c);
        _mm_storeu_si128(q, _mm_or_si128(_mm_shuffle_epi8(v0, mask), alpha));
        _mm_storeu_si128(q.add(1), _mm_or_si128(_mm_shuffle_epi8(v1, mask), alpha));
        _mm_storeu_si128(q.add(2), _mm_or_si128(_mm_shuffle_epi8(v2, mask), alpha));
        _mm_storeu_si128(q.add(3), _mm_or_si128(_mm_shuffle_epi8(v3, mask), alpha));
        src = src.add(48);
        dst = dst.add(16);
    }
}

fn create_bgra_tex(device: &ID3D11Device, dims: (u32, u32)) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: dims.0,
        Height: dims.1,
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
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut tex))
            .context("RIV BGRA CreateTexture2D")?;
    }
    tex.context("RIV BGRA texture missing")
}

/// Plans a global GPU scroll/translation overlap and returns the non-matching overlay rectangles
/// plus their total pixel count.
fn plan_motion_overlays(
    size: Size,
    dx: i32,
    dy: i32,
    previous: &[u8],
    current: &[u8],
    tiles: &mut Vec<u8>,
    overlays: &mut Vec<Region>,
) -> Option<(Region, usize)> {
    let (w, h) = (size.width(), size.height());
    let cols = w.div_ceil(32);
    let rows = h.div_ceil(16);
    let left_col = ((-dx).max(0) as usize).div_ceil(32);
    let right_col = if dx > 0 {
        w.saturating_sub(dx as usize) / 32
    } else {
        cols
    };
    let top = (-dy).max(0) as usize;
    let bottom = h.saturating_sub(dy.max(0) as usize);
    if left_col >= right_col || top >= bottom {
        return None;
    }
    let overlap = Region {
        left: left_col * 32,
        right: (right_col * 32).min(w),
        top,
        bottom,
    };
    if overlap.right <= overlap.left || overlap.bottom <= overlap.top {
        return None;
    }

    tiles.clear();
    tiles.resize(cols * rows, 0);
    let overlap_bytes = (overlap.right - overlap.left) * 3;
    for (band, flags) in tiles.chunks_exact_mut(cols).enumerate() {
        let band_top = band * 16;
        let band_bottom = (band_top + 16).min(h);
        if band_top < overlap.top || band_bottom > overlap.bottom {
            flags.fill(1);
            continue;
        }
        flags[..left_col].fill(1);
        flags[right_col..].fill(1);
        for y in band_top..band_bottom {
            let p = (y * w + overlap.left) * 3;
            let sy = (y as i32 + dy) as usize;
            let sx = (overlap.left as i32 + dx) as usize;
            let q = (sy * w + sx) * 3;
            let cur_row = &current[p..p + overlap_bytes];
            let prev_row = &previous[q..q + overlap_bytes];
            if cur_row != prev_row {
                for ((a, b), flag) in cur_row
                    .chunks(96)
                    .zip(prev_row.chunks(96))
                    .zip(&mut flags[left_col..right_col])
                {
                    if *flag == 0 && a != b {
                        *flag = 1;
                    }
                }
            }
        }
    }

    overlays.clear();
    for band in 0..rows {
        let band_top = band * 16;
        let band_bottom = (band_top + 16).min(h);
        let flags = &tiles[band * cols..(band + 1) * cols];
        let mut c = 0;
        while c < cols {
            if flags[c] == 0 {
                c += 1;
                continue;
            }
            let start = c;
            while c < cols && flags[c] != 0 {
                c += 1;
            }
            let rect = Region {
                left: start * 32,
                right: (c * 32).min(w),
                top: band_top,
                bottom: band_bottom,
            };
            if let Some(prev) = overlays.last_mut() {
                if prev.bottom == rect.top && prev.left == rect.left && prev.right == rect.right {
                    prev.bottom = rect.bottom;
                    continue;
                }
            }
            overlays.push(rect);
        }
    }
    let px = overlays
        .iter()
        .map(|r| (r.right - r.left) * (r.bottom - r.top))
        .sum();
    Some((overlap, px))
}

impl RivDecoder {
    pub fn new(device: &ID3D11Device, fps: u32) -> Result<Self> {
        let ctx = unsafe { device.GetImmediateContext().context("RIV viewer GetImmediateContext")? };
        Ok(Self {
            device: device.clone(),
            ctx,
            fps: fps.max(1),
            session: None,
            receiver: None,
            video_decs: Vec::with_capacity(2),
            screen: None,
            screen_id: None,
            comp_tex: None,
            vp: None,
            pixels: Vec::new(),
            tiles: Vec::new(),
            overlays: Vec::new(),
            name: "RIV (waiting keyframe)".into(),
            stream_changed: false,
        })
    }

    pub fn flush(&mut self) {
        self.receiver = None;
        self.screen_id = None;
        for v in &mut self.video_decs {
            v.dec.flush();
        }
    }

    /// Feeds one ordered RIV packet into `SurfaceReceiver` (and decodes its video AU if any),
    /// deferring GPU desktop upload and Spatial composition until `present_surface()`.
    pub fn feed(&mut self, data: &[u8], key: bool, frame_id: u32) -> Result<()> {
        let record = if key {
            if data.len() < HEADER {
                bail!("RIV keyframe too short ({} bytes)", data.len());
            }
            let sess = Session::parse(&data[..HEADER])
                .map_err(|e| anyhow!("invalid RIV session header: {e}"))?;
            if self.session != Some(sess) || self.receiver.is_none() {
                self.session = Some(sess);
                self.receiver = Some(SurfaceReceiver::new(sess));
                self.screen_id = None;
                self.update_name(sess, None);
            }
            &data[HEADER..]
        } else {
            if self.receiver.is_none() {
                bail!("RIV delta arrived before keyframe");
            }
            data
        };

        let sess = self.session.ok_or_else(|| anyhow!("RIV session not initialized"))?;
        let mut decode_err: Option<anyhow::Error> = None;
        let device = self.device.clone();
        let fps = self.fps;
        let video_decs = &mut self.video_decs;
        let receiver = self.receiver.as_mut().unwrap();

        let apply_res = receiver.apply_sized(record, |au, reset, size| {
            let video = sess.video().ok_or_else(|| io::Error::other("unexpected video in lossless RIV session"))?;
            let hevc = match video {
                Video::Hevc => true,
                Video::H264 => false,
                Video::Av1 => return Err(io::Error::other("AV1 hardware decode is not wired in Windows viewer")),
            };
            let dims = (size.width() as u32, size.height() as u32);
            let idx = if let Some(pos) = video_decs.iter().position(|v| v.size == dims && v.hevc == hevc) {
                // Move matched decoder to the back (most recently used).
                let last = video_decs.len() - 1;
                if pos != last {
                    let v = video_decs.remove(pos);
                    video_decs.push(v);
                }
                if reset {
                    video_decs[last].dec.flush();
                }
                last
            } else {
                let backend = if hevc && super::d3d11va::hevc_supported() {
                    Backend::D3d11va
                } else {
                    Backend::Auto
                };
                match Decoder::open(&device, hevc, dims.0, dims.1, fps, backend) {
                    Ok(dec) => {
                        if video_decs.len() >= 2 {
                            video_decs.remove(0);
                        }
                        video_decs.push(VideoDec { dec, size: dims, hevc });
                        video_decs.len() - 1
                    }
                    Err(e) => {
                        decode_err = Some(e);
                        return Err(io::Error::other("failed to open RIV video decoder"));
                    }
                }
            };
            let vd = &mut video_decs[idx];
            match vd.dec.decode(au, frame_id) {
                Ok(Some(pic)) => Ok((size, Arc::new(pic))),
                Ok(None) => {
                    decode_err = Some(anyhow!("RIV video decoder buffered without emitting a picture"));
                    Err(io::Error::other("video decoder produced no picture"))
                }
                Err(e) => {
                    decode_err = Some(e);
                    Err(io::Error::other("video decode error"))
                }
            }
        });

        if let Err(e) = apply_res {
            if let Some(inner) = decode_err {
                return Err(inner.context(format!("RIV apply failed: {e}")));
            }
            return Err(anyhow!("RIV apply failed: {e}"));
        }

        let hw_name = self.video_decs.last().map(|v| v.dec.name);
        self.update_name(sess, hw_name);
        Ok(())
    }

    /// Uploads any pending lossless desktop regions (using GPU motion blit + SSSE3 SIMD pack) and
    /// composites the Spatial video window if active, returning the final texture to present.
    pub fn present_surface(&mut self) -> Result<Decoded> {
        let sess = self.session.ok_or_else(|| anyhow!("RIV session not initialized"))?;
        let sess_size = sess.size();
        let dims = (sess_size.width() as u32, sess_size.height() as u32);

        // Case 1: Full-screen video (zero-copy presentation of the decoded hardware surface).
        let receiver = self.receiver.as_ref().ok_or_else(|| anyhow!("RIV receiver missing"))?;
        if let (Some(v), None) = (receiver.video(), receiver.video_region()) {
            return Ok(Decoded {
                _keep: Keep::Shared(v.clone()),
                texture: v.texture.clone(),
                index: v.index,
                sample_time: None,
            });
        }

        // Ensure front desktop texture exists BEFORE querying `screen_update(self.screen_id)`,
        // so a newly created texture always receives a full upload.
        if self.screen.as_ref().map(|s| s.dims) != Some(dims) {
            self.screen = Some(ScreenCache {
                front: create_bgra_tex(&self.device, dims)?,
                back: None,
                dims,
            });
            self.screen_id = None;
        }

        // Case 2 & 3: Lossless desktop (alone or with Spatial cropped video overlay).
        let receiver = self.receiver.as_ref().unwrap();
        let region = receiver.video_region();
        let video_lease = receiver.video().cloned();
        let upd = receiver
            .screen_update(self.screen_id)
            .ok_or_else(|| anyhow!("RIV receiver has neither video nor screen"))?;
        let new_id = upd.id;
        let rgb = upd.rgb;
        let upd_size = upd.size;
        let motion = upd.motion;
        let cache = self.screen.as_mut().unwrap();

        let area: usize = upd.regions.iter().map(|r| (r.right - r.left) * (r.bottom - r.top)).sum();
        let mut upload_overlays = false;
        if let Some(((dx, dy), previous)) = motion {
            let (dx, dy) = (i32::from(dx), i32::from(dy));
            if (dx != 0 || dy != 0) && 4 * area >= upd_size.width() * upd_size.height() {
                if let Some((overlap, overlay_px)) = plan_motion_overlays(
                    upd_size,
                    dx,
                    dy,
                    previous,
                    rgb,
                    &mut self.tiles,
                    &mut self.overlays,
                ) {
                    if 2 * overlay_px < area {
                        if cache.back.is_none() {
                            cache.back = Some(create_bgra_tex(&self.device, dims)?);
                        }
                        let back = cache.back.as_ref().unwrap();
                        let global = 4 * area >= 3 * upd_size.width() * upd_size.height();
                        let src_box = D3D11_BOX {
                            left: (overlap.left as i32 + dx) as u32,
                            top: (overlap.top as i32 + dy) as u32,
                            front: 0,
                            right: (overlap.right as i32 + dx) as u32,
                            bottom: (overlap.bottom as i32 + dy) as u32,
                            back: 1,
                        };
                        unsafe {
                            if !global {
                                self.ctx.CopyResource(back, &cache.front);
                            }
                            self.ctx.CopySubresourceRegion(
                                back,
                                0,
                                overlap.left as u32,
                                overlap.top as u32,
                                0,
                                &cache.front,
                                0,
                                Some(&src_box),
                            );
                        }
                        std::mem::swap(&mut cache.front, cache.back.as_mut().unwrap());
                        upload_overlays = true;
                    }
                }
            }
        }

        let rects: &[Region] = if upload_overlays { &self.overlays } else { upd.regions };
        if !rects.is_empty() {
            Self::upload_regions(&self.ctx, &cache.front, upd_size, rgb, rects, &mut self.pixels);
        }
        let screen_tex = cache.front.clone();
        self.screen_id = Some(new_id);

        if let (Some(rect), Some(video)) = (region, video_lease) {
            let comp_tex = self.ensure_comp_tex(dims)?;
            unsafe {
                self.ctx.CopyResource(&comp_tex, &screen_tex);
            }
            self.blit_spatial(&video, rect, dims, &comp_tex)?;
            return Ok(Decoded {
                _keep: Keep::Surface,
                texture: comp_tex,
                index: 0,
                sample_time: None,
            });
        }

        Ok(Decoded {
            _keep: Keep::Surface,
            texture: screen_tex,
            index: 0,
            sample_time: None,
        })
    }

    fn update_name(&mut self, sess: Session, hw_name: Option<&str>) {
        let next = match (sess.video(), hw_name) {
            (None, _) => "RIV (CPU 无损)".to_string(),
            (Some(_), Some(hw)) => format!("RIV ({hw})"),
            (Some(Video::Hevc), None) => "RIV (无损 + HEVC)".to_string(),
            (Some(Video::H264), None) => "RIV (无损 + H.264)".to_string(),
            (Some(Video::Av1), None) => "RIV (无损 + AV1)".to_string(),
        };
        if self.name != next {
            self.name = next;
            self.stream_changed = true;
        }
    }

    fn upload_regions(
        ctx: &ID3D11DeviceContext,
        tex: &ID3D11Texture2D,
        size: Size,
        rgb: &[u8],
        regions: &[Region],
        pixels: &mut Vec<[u8; 4]>,
    ) {
        let full_w = size.width();
        for r in regions {
            let w = r.right.saturating_sub(r.left);
            let h = r.bottom.saturating_sub(r.top);
            if w == 0 || h == 0 {
                continue;
            }
            let len = w * h;
            if pixels.len() < len {
                pixels.resize(len, [0; 4]);
            }
            let dst = &mut pixels[..len];
            for (y, dst_row) in (r.top..r.bottom).zip(dst.chunks_exact_mut(w)) {
                let offset = (y * full_w + r.left) * 3;
                pack_rgb_to_bgra(&rgb[offset..offset + w * 3], dst_row);
            }
            let bx = D3D11_BOX {
                left: r.left as u32,
                top: r.top as u32,
                front: 0,
                right: r.right as u32,
                bottom: r.bottom as u32,
                back: 1,
            };
            unsafe {
                ctx.UpdateSubresource(
                    tex,
                    0,
                    Some(&bx),
                    dst.as_ptr().cast(),
                    (w * 4) as u32,
                    0,
                );
            }
        }
    }

    fn ensure_comp_tex(&mut self, dims: (u32, u32)) -> Result<ID3D11Texture2D> {
        if let Some((t, s)) = self.comp_tex.as_ref() {
            if *s == dims {
                return Ok(t.clone());
            }
        }
        let tex = create_bgra_tex(&self.device, dims)?;
        self.comp_tex = Some((tex.clone(), dims));
        self.vp = None;
        Ok(tex)
    }

    fn blit_spatial(
        &mut self,
        video: &Decoded,
        rect: Region,
        out_size: (u32, u32),
        comp_tex: &ID3D11Texture2D,
    ) -> Result<()> {
        let mut vtd = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            video.texture.GetDesc(&mut vtd);
        }
        let crop_w = (rect.right - rect.left) as u32;
        let crop_h = (rect.bottom - rect.top) as u32;
        // Coded hardware decoder surface can exceed the crop size (e.g. 540 coded as 544/576).
        let tex_size = (vtd.Width.max(1), vtd.Height.max(1));
        let comp_raw = comp_tex.as_raw() as usize;
        if self.vp.as_ref().map(|v| (v.in_size, v.out_size, v.out_tex_raw))
            != Some((tex_size, out_size, comp_raw))
        {
            let vdev: ID3D11VideoDevice = self.device.cast().context("RIV spatial ID3D11VideoDevice")?;
            let vctx: ID3D11VideoContext = self.ctx.cast().context("RIV spatial ID3D11VideoContext")?;
            let cdesc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                InputWidth: tex_size.0,
                InputHeight: tex_size.1,
                OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                OutputWidth: out_size.0,
                OutputHeight: out_size.1,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            unsafe {
                let enumerator = vdev
                    .CreateVideoProcessorEnumerator(&cdesc)
                    .context("RIV spatial CreateVideoProcessorEnumerator")?;
                let vp = vdev
                    .CreateVideoProcessor(&enumerator, 0)
                    .context("RIV spatial CreateVideoProcessor")?;
                let ovd = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                };
                let mut out_view = None;
                vdev.CreateVideoProcessorOutputView(comp_tex, &enumerator, &ovd, Some(&mut out_view))
                    .context("RIV spatial CreateVideoProcessorOutputView")?;
                if let Ok(vctx1) = vctx.cast::<ID3D11VideoContext1>() {
                    vctx1.VideoProcessorSetStreamColorSpace1(
                        &vp,
                        0,
                        DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                    );
                    vctx1.VideoProcessorSetOutputColorSpace1(
                        &vp,
                        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                    );
                }
                vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
                self.vp = Some(SpatialVp {
                    vdev,
                    vctx,
                    enumerator,
                    vp,
                    out_view: out_view.context("RIV spatial output view missing")?,
                    out_tex_raw: comp_raw,
                    inputs: HashMap::new(),
                    in_size: tex_size,
                    out_size,
                });
            }
        }
        let vp = self.vp.as_mut().unwrap();
        let src_rect = RECT {
            left: 0,
            top: 0,
            right: crop_w.min(tex_size.0) as i32,
            bottom: crop_h.min(tex_size.1) as i32,
        };
        let dst_rect = RECT {
            left: rect.left as i32,
            top: rect.top as i32,
            right: rect.right as i32,
            bottom: rect.bottom as i32,
        };
        let key = (video.texture.as_raw() as usize, video.index);
        if !vp.inputs.contains_key(&key) {
            if vp.inputs.len() > 64 {
                vp.inputs.clear();
            }
            let ivd = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: video.index },
                },
            };
            let mut in_view = None;
            unsafe {
                vp.vdev
                    .CreateVideoProcessorInputView(&video.texture, &vp.enumerator, &ivd, Some(&mut in_view))
                    .context("RIV spatial CreateVideoProcessorInputView")?;
            }
            vp.inputs.insert(key, in_view.unwrap());
        }
        let input = vp.inputs[&key].clone();
        unsafe {
            vp.vctx.VideoProcessorSetStreamSourceRect(&vp.vp, 0, true, Some(&src_rect));
            vp.vctx.VideoProcessorSetStreamDestRect(&vp.vp, 0, true, Some(&dst_rect));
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
            let res = vp.vctx.VideoProcessorBlt(&vp.vp, &vp.out_view, 0, std::slice::from_ref(&stream));
            ManuallyDrop::drop(&mut stream.pInputSurface);
            res.context("RIV spatial VideoProcessorBlt")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::pack_rgb_to_bgra;
    use riv_hybrid::{Budget, NoVideo, Receiver, Sender, Session, Size, HEADER};

    #[test]
    fn pack_rgb_to_bgra_matches_scalar() {
        for w in 1..130 {
            let src: Vec<u8> = (0..w * 3).map(|i| (i * 17 + 3) as u8).collect();
            let mut dst = vec![[0u8; 4]; w];
            pack_rgb_to_bgra(&src, &mut dst);
            for i in 0..w {
                assert_eq!(dst[i], [src[i * 3 + 2], src[i * 3 + 1], src[i * 3], 255]);
            }
        }
    }

    #[test]
    fn riv_framed_lossless_roundtrip_and_hold() {
        let size = Size::new(64, 64).unwrap();
        let sess = Session::new(42, size, 60, None).unwrap();
        let mut tx = Sender::new(sess);
        let mut frame = vec![0u8; size.bytes()];
        let budget = Budget::from_link(20_000, 60, 200, 0);

        // Frame 1: keyframe starts with 19-byte Session header.
        let p1 = tx.submit_framed(&frame, budget, false, &mut NoVideo).unwrap().unwrap();
        assert!(p1.key);
        let parsed = Session::parse(&p1.data[..HEADER]).unwrap();
        assert_eq!(parsed, sess);
        let mut rx = Receiver::new(parsed);
        rx.apply(&p1.data[HEADER..], &mut NoVideo).unwrap();
        assert_eq!(rx.display().unwrap(), frame.as_slice());

        // Frame 2: identical -> HOLD (None).
        let p2 = tx.submit_framed(&frame, budget, false, &mut NoVideo).unwrap();
        assert!(p2.is_none());

        // Frame 3: 1 pixel changed -> delta without Session header.
        frame[0] = 200;
        frame[1] = 100;
        frame[2] = 50;
        let p3 = tx.submit_framed(&frame, budget, false, &mut NoVideo).unwrap().unwrap();
        assert!(!p3.key);
        rx.apply(&p3.data, &mut NoVideo).unwrap();
        assert_eq!(rx.display().unwrap(), frame.as_slice());
    }
}
