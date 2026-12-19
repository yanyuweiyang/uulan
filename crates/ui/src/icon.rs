//! The app / tray icon, drawn in code: a blue rounded square with a white monitor.

/// RGBA pixels, `size`×`size`. `badge`: a green dot in the corner (being controlled).
pub fn rgba(size: u32, badge: bool) -> Vec<u8> {
    let s = size as f32;
    let mut px = vec![0u8; (size * size * 4) as usize];
    let blue = [0x38, 0x84, 0xff];
    let white = [0xff, 0xff, 0xff];
    let green = [0x34, 0xc7, 0x59];
    // Coverage of a rounded rectangle at (x, y) with 4x4 supersampling.
    let rrect = |x: f32, y: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32| -> f32 {
        let mut hit = 0;
        for sy in 0..4 {
            for sx in 0..4 {
                let (px, py) = (x + (sx as f32 + 0.5) / 4.0, y + (sy as f32 + 0.5) / 4.0);
                if px < x0 || px > x1 || py < y0 || py > y1 {
                    continue;
                }
                let cx = px.clamp(x0 + r, x1 - r);
                let cy = py.clamp(y0 + r, y1 - r);
                if (px - cx).powi(2) + (py - cy).powi(2) <= r * r {
                    hit += 1;
                }
            }
        }
        hit as f32 / 16.0
    };
    let circle = |x: f32, y: f32, cx: f32, cy: f32, r: f32| rrect(x, y, cx - r, cy - r, cx + r, cy + r, r);
    for y in 0..size {
        for x in 0..size {
            let (fx, fy) = (x as f32, y as f32);
            let bg = rrect(fx, fy, 0.0, 0.0, s, s, s * 0.22);
            // Screen outline, stand and base.
            let screen_outer = rrect(fx, fy, s * 0.18, s * 0.22, s * 0.82, s * 0.66, s * 0.06);
            let screen_inner = rrect(fx, fy, s * 0.24, s * 0.28, s * 0.76, s * 0.60, s * 0.02);
            let stand = rrect(fx, fy, s * 0.45, s * 0.66, s * 0.55, s * 0.76, 0.0);
            let base = rrect(fx, fy, s * 0.32, s * 0.74, s * 0.68, s * 0.80, s * 0.03);
            let fg = ((screen_outer - screen_inner).max(0.0) + stand + base).min(1.0);
            let mut c = [0f32; 3];
            for i in 0..3 {
                c[i] = blue[i] as f32 * (1.0 - fg) + white[i] as f32 * fg;
            }
            let mut a = bg;
            if badge {
                let ring = circle(fx, fy, s * 0.80, s * 0.80, s * 0.20);
                let dot = circle(fx, fy, s * 0.80, s * 0.80, s * 0.15);
                for i in 0..3 {
                    c[i] = c[i] * (1.0 - ring) + white[i] as f32 * ring;
                    c[i] = c[i] * (1.0 - dot) + green[i] as f32 * dot;
                }
                a = a.max(ring);
            }
            let o = ((y * size + x) * 4) as usize;
            px[o] = c[0].round() as u8;
            px[o + 1] = c[1].round() as u8;
            px[o + 2] = c[2].round() as u8;
            px[o + 3] = (a * 255.0).round() as u8;
        }
    }
    px
}
