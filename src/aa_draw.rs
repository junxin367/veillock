//! 零第三方依赖 32-bit DIB 像素级抗锯齿（SDF）渲染画布，用于替代 Win32 原生硬边
//! `Ellipse` / `RoundRect` / `CreateRoundRectRgn`，彻底消除圆形、圆角、开关与对勾锯齿。

use std::mem::size_of;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{COLORREF, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, HBITMAP, HDC, HGDIOBJ, SRCCOPY, SelectObject,
};

/// 拆解 Win32 `COLORREF` (`0x00BBGGRR`) 为 `(r, g, b)`。
#[inline]
pub fn colorref_to_rgb(c: COLORREF) -> (u8, u8, u8) {
    (
        (c & 0xFF) as u8,
        ((c >> 8) & 0xFF) as u8,
        ((c >> 16) & 0xFF) as u8,
    )
}

#[inline]
fn pack_bgra(r: u8, g: u8, b: u8) -> u32 {
    (b as u32) | ((g as u32) << 8) | ((r as u32) << 16) | 0xFF00_0000
}

#[inline]
fn unpack_rgb(px: u32) -> (u8, u8, u8) {
    (
        ((px >> 16) & 0xFF) as u8,
        ((px >> 8) & 0xFF) as u8,
        (px & 0xFF) as u8,
    )
}

#[inline]
fn blend_rgb(dst: (u8, u8, u8), src: (u8, u8, u8), alpha: f32) -> (u8, u8, u8) {
    if alpha <= 0.0 {
        return dst;
    }
    if alpha >= 1.0 {
        return src;
    }
    let inv = 1.0 - alpha;
    (
        (dst.0 as f32 * inv + src.0 as f32 * alpha + 0.5).clamp(0.0, 255.0) as u8,
        (dst.1 as f32 * inv + src.1 as f32 * alpha + 0.5).clamp(0.0, 255.0) as u8,
        (dst.2 as f32 * inv + src.2 as f32 * alpha + 0.5).clamp(0.0, 255.0) as u8,
    )
}

#[inline]
fn lerp_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    (
        (a.0 as f32 + (b.0 as f32 - a.0 as f32) * t + 0.5).clamp(0.0, 255.0) as u8,
        (a.1 as f32 + (b.1 as f32 - a.1 as f32) * t + 0.5).clamp(0.0, 255.0) as u8,
        (a.2 as f32 + (b.2 as f32 - a.2 as f32) * t + 0.5).clamp(0.0, 255.0) as u8,
    )
}

/// 圆角矩形的有符号距离场（SDF），内部为负，外部为正。
#[inline]
fn sd_rounded_box(px: f32, py: f32, half_w: f32, half_h: f32, radius: f32) -> f32 {
    let r = radius.clamp(0.0, half_w.min(half_h));
    let qx = px.abs() - (half_w - r);
    let qy = py.abs() - (half_h - r);
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    outside + inside - r
}

/// 线段 `(ax, ay) -> (bx, by)` 的欧几里得距离。
#[inline]
fn dist_to_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    if denom <= 1e-6 {
        return pax.hypot(pay);
    }
    let h = ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0);
    (pax - bax * h).hypot(pay - bay * h)
}

/// 顶部向下 32-bit BGRA 内存抗锯齿画布：既可直接通过 `hdc()` 使用 Win32 GDI 绘制文字与图标，
/// 也可直接对像素缓冲执行 SDF 抗锯齿几何绘制，最终一次性 `BitBlt` 到窗口 DC。
pub struct AaSurface {
    hdc: HDC,
    bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    bits: *mut u32,
    width: i32,
    height: i32,
}

impl AaSurface {
    pub fn new(ref_dc: HDC, width: i32, height: i32) -> Option<Self> {
        if width <= 0 || height <= 0 {
            return None;
        }
        let hdc = unsafe { CreateCompatibleDC(ref_dc) };
        if hdc.is_null() {
            return None;
        }
        let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = width;
        bmi.bmiHeader.biHeight = -height;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bits: *mut std::ffi::c_void = null_mut();
        let bitmap =
            unsafe { CreateDIBSection(ref_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
        if bitmap.is_null() || bits.is_null() {
            unsafe {
                DeleteDC(hdc);
            }
            return None;
        }
        let old_bitmap = unsafe { SelectObject(hdc, bitmap) };
        Some(Self {
            hdc,
            bitmap,
            old_bitmap,
            bits: bits.cast::<u32>(),
            width,
            height,
        })
    }

    #[inline]
    pub fn hdc(&self) -> HDC {
        self.hdc
    }

    /// 在 GDI 调用后、直接读写 DIB 像素前刷新 GDI 批处理缓冲。
    #[inline]
    pub fn flush_gdi(&self) {
        unsafe {
            let _ = GdiFlush();
        }
    }

    #[inline]
    pub fn pixels(&self) -> &[u32] {
        let len = (self.width as usize).saturating_mul(self.height as usize);
        unsafe { std::slice::from_raw_parts(self.bits, len) }
    }

    #[inline]
    fn pixels_mut(&mut self) -> &mut [u32] {
        let len = (self.width as usize).saturating_mul(self.height as usize);
        unsafe { std::slice::from_raw_parts_mut(self.bits, len) }
    }

    /// 一次性将整个抗锯齿画布拷贝到目标 DC。
    pub fn blit_to(&self, dst_hdc: HDC, dst_x: i32, dst_y: i32) {
        unsafe {
            let _ = BitBlt(
                dst_hdc,
                dst_x,
                dst_y,
                self.width,
                self.height,
                self.hdc,
                0,
                0,
                SRCCOPY,
            );
        }
    }

    /// 从另一个 DC 区域拷贝到本画布（如锁屏遮罩局部背景底图）。
    pub fn copy_from_dc(&mut self, src_dc: HDC, src_x: i32, src_y: i32) {
        unsafe {
            let _ = BitBlt(
                self.hdc,
                0,
                0,
                self.width,
                self.height,
                src_dc,
                src_x,
                src_y,
                SRCCOPY,
            );
        }
        self.flush_gdi();
    }

    /// 填充纯色矩形（带边界裁剪）。
    pub fn fill_rect(&mut self, rc: RECT, color: COLORREF) {
        self.flush_gdi();
        let x0 = rc.left.max(0);
        let y0 = rc.top.max(0);
        let x1 = rc.right.min(self.width);
        let y1 = rc.bottom.min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let (r, g, b) = colorref_to_rgb(color);
        let px = pack_bgra(r, g, b);
        let stride = self.width as usize;
        let buf = self.pixels_mut();
        for y in y0..y1 {
            let row = (y as usize) * stride;
            buf[row + x0 as usize..row + x1 as usize].fill(px);
        }
    }

    /// 绘制 1px 水平分割线。
    pub fn draw_hline(&mut self, x1: i32, x2: i32, y: i32, color: COLORREF) {
        self.fill_rect(
            RECT {
                left: x1.min(x2),
                top: y,
                right: x1.max(x2),
                bottom: y + 1,
            },
            color,
        );
    }

    /// 绘制 1px 垂直分割线。
    pub fn draw_vline(&mut self, x: i32, y1: i32, y2: i32, color: COLORREF) {
        self.fill_rect(
            RECT {
                left: x,
                top: y1.min(y2),
                right: x + 1,
                bottom: y1.max(y2),
            },
            color,
        );
    }

    /// 逐像素平滑垂直渐变矩形。
    pub fn fill_vertical_gradient(
        &mut self,
        rc: RECT,
        top_rgb: (u8, u8, u8),
        bot_rgb: (u8, u8, u8),
    ) {
        self.flush_gdi();
        let h = (rc.bottom - rc.top).max(1) as f32;
        let x0 = rc.left.max(0);
        let y0 = rc.top.max(0);
        let x1 = rc.right.min(self.width);
        let y1 = rc.bottom.min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let stride = self.width as usize;
        let buf = self.pixels_mut();
        for y in y0..y1 {
            let t = ((y - rc.top) as f32 + 0.5) / h;
            let (r, g, b) = lerp_rgb(top_rgb, bot_rgb, t);
            let px = pack_bgra(r, g, b);
            let row = (y as usize) * stride;
            buf[row + x0 as usize..row + x1 as usize].fill(px);
        }
    }

    /// SDF 抗锯齿圆形（支持可选描边；采用单步复合混合，无边缘渗色）。
    pub fn fill_circle(
        &mut self,
        cx: f32,
        cy: f32,
        radius: f32,
        fill: COLORREF,
        border: COLORREF,
        border_w: f32,
    ) {
        self.flush_gdi();
        if radius <= 0.0 {
            return;
        }
        let x0 = ((cx - radius - 1.5).floor() as i32).max(0);
        let y0 = ((cy - radius - 1.5).floor() as i32).max(0);
        let x1 = ((cx + radius + 1.5).ceil() as i32).min(self.width);
        let y1 = ((cy + radius + 1.5).ceil() as i32).min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let fill_rgb = colorref_to_rgb(fill);
        let border_rgb = colorref_to_rgb(border);
        let bw = border_w.max(0.0);
        let stride = self.width as usize;
        let buf = self.pixels_mut();

        for y in y0..y1 {
            let py = y as f32 + 0.5 - cy;
            let row = (y as usize) * stride;
            for x in x0..x1 {
                let px = x as f32 + 0.5 - cx;
                let dist = px.hypot(py) - radius;
                let outer_cov = (0.5 - dist).clamp(0.0, 1.0);
                if outer_cov <= 0.0 {
                    continue;
                }
                let src = if bw > 0.0 && border != fill {
                    let inner_cov = (0.5 - (dist + bw)).clamp(0.0, 1.0);
                    blend_rgb(border_rgb, fill_rgb, inner_cov)
                } else {
                    fill_rgb
                };
                let idx = row + x as usize;
                let out = if outer_cov >= 1.0 {
                    src
                } else {
                    blend_rgb(unpack_rgb(buf[idx]), src, outer_cov)
                };
                buf[idx] = pack_bgra(out.0, out.1, out.2);
            }
        }
    }

    /// SDF 抗锯齿实心圆角矩形（含可选抗锯齿边框；`radius` 为圆角半径，传 `h / 2.0` 即完美胶囊）。
    pub fn fill_rounded_rect(
        &mut self,
        rc: RECT,
        radius: f32,
        fill: COLORREF,
        border: COLORREF,
        border_w: f32,
    ) {
        self.flush_gdi();
        let rw = (rc.right - rc.left) as f32;
        let rh = (rc.bottom - rc.top) as f32;
        if rw <= 0.0 || rh <= 0.0 {
            return;
        }
        let cx = rc.left as f32 + rw * 0.5;
        let cy = rc.top as f32 + rh * 0.5;
        let hw = rw * 0.5;
        let hh = rh * 0.5;
        let r = radius.clamp(0.0, hw.min(hh));

        let x0 = (rc.left - 1).max(0);
        let y0 = (rc.top - 1).max(0);
        let x1 = (rc.right + 1).min(self.width);
        let y1 = (rc.bottom + 1).min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let fill_rgb = colorref_to_rgb(fill);
        let border_rgb = colorref_to_rgb(border);
        let bw = border_w.max(0.0);
        let stride = self.width as usize;
        let buf = self.pixels_mut();

        for y in y0..y1 {
            let py = y as f32 + 0.5 - cy;
            let row = (y as usize) * stride;
            for x in x0..x1 {
                let px = x as f32 + 0.5 - cx;
                let dist = sd_rounded_box(px, py, hw, hh, r);
                let outer_cov = (0.5 - dist).clamp(0.0, 1.0);
                if outer_cov <= 0.0 {
                    continue;
                }
                let src = if bw > 0.0 && border != fill {
                    let inner_cov = (0.5 - (dist + bw)).clamp(0.0, 1.0);
                    blend_rgb(border_rgb, fill_rgb, inner_cov)
                } else {
                    fill_rgb
                };
                let idx = row + x as usize;
                let out = if outer_cov >= 1.0 {
                    src
                } else {
                    blend_rgb(unpack_rgb(buf[idx]), src, outer_cov)
                };
                buf[idx] = pack_bgra(out.0, out.1, out.2);
            }
        }
    }

    /// SDF 抗锯齿圆角描边（仅绘制边框环，不覆盖内部内容）。
    pub fn stroke_rounded_rect(&mut self, rc: RECT, radius: f32, border: COLORREF, border_w: f32) {
        self.flush_gdi();
        let rw = (rc.right - rc.left) as f32;
        let rh = (rc.bottom - rc.top) as f32;
        if rw <= 0.0 || rh <= 0.0 || border_w <= 0.0 {
            return;
        }
        let cx = rc.left as f32 + rw * 0.5;
        let cy = rc.top as f32 + rh * 0.5;
        let hw = rw * 0.5;
        let hh = rh * 0.5;
        let r = radius.clamp(0.0, hw.min(hh));

        let x0 = (rc.left - 1).max(0);
        let y0 = (rc.top - 1).max(0);
        let x1 = (rc.right + 1).min(self.width);
        let y1 = (rc.bottom + 1).min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let border_rgb = colorref_to_rgb(border);
        let stride = self.width as usize;
        let buf = self.pixels_mut();

        for y in y0..y1 {
            let py = y as f32 + 0.5 - cy;
            let row = (y as usize) * stride;
            for x in x0..x1 {
                let px = x as f32 + 0.5 - cx;
                let dist = sd_rounded_box(px, py, hw, hh, r);
                let outer_cov = (0.5 - dist).clamp(0.0, 1.0);
                if outer_cov <= 0.0 {
                    continue;
                }
                let inner_cov = (0.5 - (dist + border_w)).clamp(0.0, 1.0);
                let ring_cov = (outer_cov - inner_cov).clamp(0.0, 1.0);
                if ring_cov <= 0.0 {
                    continue;
                }
                let idx = row + x as usize;
                let out = blend_rgb(unpack_rgb(buf[idx]), border_rgb, ring_cov);
                buf[idx] = pack_bgra(out.0, out.1, out.2);
            }
        }
    }

    /// SDF 抗锯齿逐像素横向渐变圆角矩形（无 2px 条纹与圆角锯齿）。
    pub fn fill_rounded_horizontal_gradient(
        &mut self,
        rc: RECT,
        radius: f32,
        left_rgb: (u8, u8, u8),
        right_rgb: (u8, u8, u8),
        border: COLORREF,
        border_w: f32,
    ) {
        self.flush_gdi();
        let rw = (rc.right - rc.left) as f32;
        let rh = (rc.bottom - rc.top) as f32;
        if rw <= 0.0 || rh <= 0.0 {
            return;
        }
        let cx = rc.left as f32 + rw * 0.5;
        let cy = rc.top as f32 + rh * 0.5;
        let hw = rw * 0.5;
        let hh = rh * 0.5;
        let r = radius.clamp(0.0, hw.min(hh));

        let x0 = (rc.left - 1).max(0);
        let y0 = (rc.top - 1).max(0);
        let x1 = (rc.right + 1).min(self.width);
        let y1 = (rc.bottom + 1).min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let border_rgb = colorref_to_rgb(border);
        let bw = border_w.max(0.0);
        let stride = self.width as usize;
        let buf = self.pixels_mut();

        for y in y0..y1 {
            let py = y as f32 + 0.5 - cy;
            let row = (y as usize) * stride;
            for x in x0..x1 {
                let px = x as f32 + 0.5 - cx;
                let dist = sd_rounded_box(px, py, hw, hh, r);
                let outer_cov = (0.5 - dist).clamp(0.0, 1.0);
                if outer_cov <= 0.0 {
                    continue;
                }
                let t = ((x - rc.left) as f32 + 0.5) / rw;
                let fill_rgb = lerp_rgb(left_rgb, right_rgb, t);
                let src = if bw > 0.0 {
                    let inner_cov = (0.5 - (dist + bw)).clamp(0.0, 1.0);
                    blend_rgb(border_rgb, fill_rgb, inner_cov)
                } else {
                    fill_rgb
                };
                let idx = row + x as usize;
                let out = if outer_cov >= 1.0 {
                    src
                } else {
                    blend_rgb(unpack_rgb(buf[idx]), src, outer_cov)
                };
                buf[idx] = pack_bgra(out.0, out.1, out.2);
            }
        }
    }

    /// 以 SDF 抗锯齿圆角遮罩将子画布合成到本画布的 `dst_rc` 区域（彻底替代 `CreateRoundRectRgn` 硬边裁剪）。
    pub fn composite_rounded_from(&mut self, src: &AaSurface, dst_rc: RECT, radius: f32) {
        self.flush_gdi();
        src.flush_gdi();
        let rw = (dst_rc.right - dst_rc.left).min(src.width);
        let rh = (dst_rc.bottom - dst_rc.top).min(src.height);
        if rw <= 0 || rh <= 0 {
            return;
        }
        let hw = rw as f32 * 0.5;
        let hh = rh as f32 * 0.5;
        let r = radius.clamp(0.0, hw.min(hh));

        let x0 = dst_rc.left.max(0);
        let y0 = dst_rc.top.max(0);
        let x1 = (dst_rc.left + rw).min(self.width);
        let y1 = (dst_rc.top + rh).min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let dst_stride = self.width as usize;
        let src_stride = src.width as usize;
        let src_pixels = src.pixels();
        let dst_pixels = self.pixels_mut();

        for y in y0..y1 {
            let sy = (y - dst_rc.top) as usize;
            let py = (y - dst_rc.top) as f32 + 0.5 - hh;
            let dst_row = (y as usize) * dst_stride;
            let src_row = sy * src_stride;
            for x in x0..x1 {
                let sx = (x - dst_rc.left) as usize;
                let px = (x - dst_rc.left) as f32 + 0.5 - hw;
                let dist = sd_rounded_box(px, py, hw, hh, r);
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                let s_px = src_pixels[src_row + sx];
                let d_idx = dst_row + x as usize;
                if cov >= 1.0 {
                    dst_pixels[d_idx] = s_px | 0xFF00_0000;
                } else {
                    let out = blend_rgb(unpack_rgb(dst_pixels[d_idx]), unpack_rgb(s_px), cov);
                    dst_pixels[d_idx] = pack_bgra(out.0, out.1, out.2);
                }
            }
        }
    }

    /// 绘制平滑矢量抗锯齿对勾（`✓`），无 ClearType 彩边与锯齿。
    pub fn draw_checkmark(&mut self, cx: f32, cy: f32, radius: f32, color: COLORREF) {
        self.flush_gdi();
        if radius <= 1.0 {
            return;
        }
        // 两条圆端折线段：左短臂 -> 谷底 -> 右长臂
        let ax = cx - radius * 0.44;
        let ay = cy + radius * 0.02;
        let bx = cx - radius * 0.10;
        let by = cy + radius * 0.36;
        let dx = cx + radius * 0.48;
        let dy = cy - radius * 0.34;
        let half_thick = (radius * 0.15).max(0.85);

        let pad = half_thick + 2.0;
        let x0 = ((cx - radius - pad).floor() as i32).max(0);
        let y0 = ((cy - radius - pad).floor() as i32).max(0);
        let x1 = ((cx + radius + pad).ceil() as i32).min(self.width);
        let y1 = ((cy + radius + pad).ceil() as i32).min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let col = colorref_to_rgb(color);
        let stride = self.width as usize;
        let buf = self.pixels_mut();

        for y in y0..y1 {
            let py = y as f32 + 0.5;
            let row = (y as usize) * stride;
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let d1 = dist_to_segment(px, py, ax, ay, bx, by);
                let d2 = dist_to_segment(px, py, bx, by, dx, dy);
                let dist = d1.min(d2) - half_thick;
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                let idx = row + x as usize;
                let out = blend_rgb(unpack_rgb(buf[idx]), col, cov);
                buf[idx] = pack_bgra(out.0, out.1, out.2);
            }
        }
    }

    /// 绘制抗锯齿 Toggle 开关（平滑胶囊轨道 + 居中圆形滑块）。
    #[allow(clippy::too_many_arguments)]
    pub fn draw_toggle(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        on: bool,
        track_bg: COLORREF,
        track_bd: COLORREF,
        knob_color: COLORREF,
    ) {
        let rc = RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        };
        let track_r = h as f32 * 0.5;
        self.fill_rounded_rect(rc, track_r, track_bg, track_bd, 1.0);

        let inset = (h as f32 * 0.14).max(2.5);
        let knob_r = (h as f32 * 0.5 - inset).max(3.0);
        let knob_cy = y as f32 + h as f32 * 0.5;
        let knob_cx = if on {
            x as f32 + w as f32 - inset - knob_r
        } else {
            x as f32 + inset + knob_r
        };
        self.fill_circle(knob_cx, knob_cy, knob_r, knob_color, knob_color, 0.0);
    }
}

impl Drop for AaSurface {
    fn drop(&mut self) {
        unsafe {
            if !self.hdc.is_null() {
                if !self.old_bitmap.is_null() {
                    SelectObject(self.hdc, self.old_bitmap);
                }
                DeleteDC(self.hdc);
            }
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Graphics::Gdi::{GetDC, ReleaseDC};

    #[test]
    fn circle_and_rounded_rect_produce_smooth_antialiased_edge_pixels() {
        let screen_dc = unsafe { GetDC(null_mut()) };
        let mut surface = AaSurface::new(screen_dc, 120, 120).expect("AaSurface should initialize");
        let bg = 0x00FF_FFFF; // white
        let fg = 0x0000_0000; // black
        surface.fill_rect(
            RECT {
                left: 0,
                top: 0,
                right: 120,
                bottom: 120,
            },
            bg,
        );
        surface.fill_circle(32.0, 32.0, 14.0, fg, fg, 0.0);
        surface.fill_rounded_rect(
            RECT {
                left: 56,
                top: 16,
                right: 108,
                bottom: 52,
            },
            12.0,
            fg,
            fg,
            0.0,
        );
        surface.draw_checkmark(32.0, 32.0, 10.0, bg);
        surface.draw_toggle(16, 72, 48, 26, true, 0x00F6_823B, 0x00F6_823B, bg);

        let pixels = surface.pixels();
        // 圆形边界必须存在介于纯黑与纯白之间的抗锯齿过渡像素
        let mut aa_circle_pixels = 0usize;
        for y in 16..48 {
            for x in 16..48 {
                let (r, g, b) = unpack_rgb(pixels[y * 120 + x]);
                if r > 0 && r < 255 && r == g && g == b {
                    aa_circle_pixels += 1;
                }
            }
        }
        assert!(
            aa_circle_pixels >= 20,
            "expected smooth anti-aliased transition pixels on circle/checkmark, got {aa_circle_pixels}"
        );

        // 圆角矩形边界同样应有抗锯齿过渡像素
        let mut aa_rect_pixels = 0usize;
        for y in 14..54 {
            for x in 54..110 {
                let (r, g, b) = unpack_rgb(pixels[y * 120 + x]);
                if r > 0 && r < 255 && r == g && g == b {
                    aa_rect_pixels += 1;
                }
            }
        }
        assert!(
            aa_rect_pixels >= 12,
            "expected smooth anti-aliased corner pixels on rounded rect, got {aa_rect_pixels}"
        );

        drop(surface);
        unsafe {
            ReleaseDC(null_mut(), screen_dc);
        }
    }

    #[test]
    fn composite_rounded_clips_corners_smoothly_without_panicking_out_of_bounds() {
        let screen_dc = unsafe { GetDC(null_mut()) };
        let mut dst = AaSurface::new(screen_dc, 64, 64).unwrap();
        let mut src = AaSurface::new(screen_dc, 40, 40).unwrap();
        dst.fill_rect(
            RECT {
                left: 0,
                top: 0,
                right: 64,
                bottom: 64,
            },
            0x00FF_FFFF,
        );
        src.fill_rect(
            RECT {
                left: 0,
                top: 0,
                right: 40,
                bottom: 40,
            },
            0x0010_2030,
        );

        dst.composite_rounded_from(
            &src,
            RECT {
                left: 12,
                top: 12,
                right: 52,
                bottom: 52,
            },
            10.0,
        );
        // 卡片外角 (12, 12) 应保留白色背景
        assert_eq!(unpack_rgb(dst.pixels()[12 * 64 + 12]), (255, 255, 255));
        // 卡片中心 (32, 32) 应为源色
        assert_eq!(unpack_rgb(dst.pixels()[32 * 64 + 32]), (0x30, 0x20, 0x10));

        // 越界矩形应安全裁剪不崩溃
        dst.composite_rounded_from(
            &src,
            RECT {
                left: -10,
                top: 40,
                right: 30,
                bottom: 80,
            },
            8.0,
        );

        drop(src);
        drop(dst);
        unsafe {
            ReleaseDC(null_mut(), screen_dc);
        }
    }
}
