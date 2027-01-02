use tiny_skia::{
    BlendMode, Color as SkColor, FillRule, FilterQuality, GradientStop, LinearGradient, Paint,
    Pixmap, PixmapPaint, Point, PremultipliedColorU8, SpreadMode, Stroke, Transform,
};

use crate::dsl::Color;
use crate::layout::RectF;

use super::color::{
    dither_u8, ign_dither, linear_to_srgb_255_fast, srgb_to_linear_lut, to_sk_color,
};
use super::shapes::rounded_rect_path;

/// Reusable scratch buffers for O(N) separable blur — eliminates ~28 transient `Vec<f32>`
/// allocations per RGBA blur down to 2 buffers reused across passes and channels.
pub(crate) struct BlurScratch {
    buf_a: Vec<f32>,
    buf_b: Vec<f32>,
    col_sum: Vec<f64>,
}

impl BlurScratch {
    pub(crate) fn new(w: usize, h: usize) -> Self {
        let n = w.saturating_mul(h);
        Self {
            buf_a: vec![0.0f32; n],
            buf_b: vec![0.0f32; n],
            col_sum: vec![0.0f64; w],
        }
    }

    fn ensure(&mut self, w: usize, h: usize) {
        let n = w.saturating_mul(h);
        if self.buf_a.len() < n {
            self.buf_a.resize(n, 0.0);
        }
        if self.buf_b.len() < n {
            self.buf_b.resize(n, 0.0);
        }
        if self.col_sum.len() < w {
            self.col_sum.resize(w, 0.0);
        }
    }
}

#[inline]
fn box_mean_h(src: &[f32], dst: &mut [f32], w: usize, h: usize, r: usize) {
    let inv_k = 1.0 / (2 * r + 1) as f64;
    for y in 0..h {
        let row_s = &src[y * w..(y + 1) * w];
        let row_d = &mut dst[y * w..(y + 1) * w];
        let mut sum = row_s[0] as f64 * (r as f64 + 1.0);
        for x in 1..=r {
            sum += row_s[x.min(w - 1)] as f64;
        }
        row_d[0] = (sum * inv_k) as f32;
        for (x, slot) in row_d.iter_mut().enumerate().skip(1) {
            let add_x = (x + r).min(w - 1);
            let sub_x = x.saturating_sub(r + 1);
            sum += row_s[add_x] as f64 - row_s[sub_x] as f64;
            *slot = (sum * inv_k) as f32;
        }
    }
}

/// Cache-friendly row-major vertical box mean using a row-width running accumulator slice.
/// Walks memory sequentially across rows instead of striding columns.
#[inline]
fn box_mean_v_row_major(
    src: &[f32],
    dst: &mut [f32],
    col_sum: &mut [f64],
    w: usize,
    h: usize,
    r: usize,
) {
    let inv_k = 1.0 / (2 * r + 1) as f64;
    let first_row = &src[..w];
    let r_plus_1 = r as f64 + 1.0;
    for x in 0..w {
        col_sum[x] = first_row[x] as f64 * r_plus_1;
    }
    for y in 1..=r {
        let row = &src[y.min(h - 1) * w..(y.min(h - 1) + 1) * w];
        for x in 0..w {
            col_sum[x] += row[x] as f64;
        }
    }
    for x in 0..w {
        dst[x] = (col_sum[x] * inv_k) as f32;
    }
    for y in 1..h {
        let add_y = (y + r).min(h - 1);
        let sub_y = y.saturating_sub(r + 1);
        let add_row = &src[add_y * w..(add_y + 1) * w];
        let sub_row = &src[sub_y * w..(sub_y + 1) * w];
        let dst_row = &mut dst[y * w..(y + 1) * w];
        for x in 0..w {
            let s = col_sum[x] + add_row[x] as f64 - sub_row[x] as f64;
            col_sum[x] = s;
            dst_row[x] = (s * inv_k) as f32;
        }
    }
}

/// Exact small-sigma separable Gaussian (0.1 < sigma < 1.2) so small blur radii transition
/// smoothly without the discrete jumps of Kovesi box-width quantization.
fn gaussian_small_in_place(plane: &mut [f32], scratch: &mut BlurScratch, w: usize, h: usize, sigma: f32) {
    let rad = (sigma * 3.0).ceil().clamp(1.0, 5.0) as usize;
    let mut weights = [0.0f32; 11];
    let klen = rad * 2 + 1;
    let inv_2s2 = 0.5 / (sigma * sigma);
    let mut wsum = 0.0f32;
    for (i, slot) in weights.iter_mut().enumerate().take(klen) {
        let d = i as f32 - rad as f32;
        let wt = (-d * d * inv_2s2).exp();
        *slot = wt;
        wsum += wt;
    }
    for wt in &mut weights[..klen] {
        *wt /= wsum;
    }

    let n = w * h;
    scratch.ensure(w, h);
    let tmp = &mut scratch.buf_a[..n];

    // Horizontal pass
    for y in 0..h {
        let row_s = &plane[y * w..(y + 1) * w];
        let row_t = &mut tmp[y * w..(y + 1) * w];
        for (x, dst_slot) in row_t.iter_mut().enumerate() {
            let mut acc = 0.0f32;
            for (k, &wt) in weights.iter().enumerate().take(klen) {
                let sx = (x as isize + k as isize - rad as isize).clamp(0, w as isize - 1) as usize;
                acc += row_s[sx] * wt;
            }
            *dst_slot = acc;
        }
    }

    // Row-major vertical pass
    for y in 0..h {
        let dst_row = &mut plane[y * w..(y + 1) * w];
        dst_row.fill(0.0);
        for (k, &wt) in weights.iter().enumerate().take(klen) {
            let sy = (y as isize + k as isize - rad as isize).clamp(0, h as isize - 1) as usize;
            let src_row = &tmp[sy * w..(sy + 1) * w];
            for (dst_v, &src_v) in dst_row.iter_mut().zip(src_row.iter()) {
                *dst_v += src_v * wt;
            }
        }
    }
}

/// In-place Gaussian blur of a single `f32` plane using reusable scratch buffers.
pub(crate) fn gaussian_blur_plane_in_place(
    plane: &mut [f32],
    scratch: &mut BlurScratch,
    w: usize,
    h: usize,
    sigma: f32,
) {
    if w == 0 || h == 0 || sigma <= 0.1 {
        return;
    }
    if sigma < 1.2 {
        gaussian_small_in_place(plane, scratch, w, h, sigma);
        return;
    }
    let w_ideal = (4.0 * sigma * sigma + 1.0).sqrt();
    let mut wl = w_ideal.floor() as usize;
    if wl % 2 == 0 {
        wl = wl.saturating_sub(1);
    }
    wl = wl.max(1);
    let wu = wl + 2;
    let wl_f = wl as f32;
    let m_ideal =
        (12.0 * sigma * sigma - 3.0 * wl_f * wl_f - 12.0 * wl_f - 9.0) / (-4.0 * wl_f - 4.0);
    let m = m_ideal.round().clamp(0.0, 3.0) as usize;

    let n = w * h;
    scratch.ensure(w, h);
    let tmp = &mut scratch.buf_a[..n];
    let col_sum = &mut scratch.col_sum[..w];

    for pass in 0..3 {
        let r = ((if pass < m { wl } else { wu }) - 1) / 2;
        if r > 0 {
            box_mean_h(plane, tmp, w, h, r);
            box_mean_v_row_major(tmp, plane, col_sum, w, h, r);
        }
    }
}

/// Linear-light, scratch-reusing separable Gaussian blur of a premultiplied `Pixmap`.
/// Eliminates sRGB dark-fringing across saturated boundaries and cuts transient allocations from 28 to 2.
pub(crate) fn blur_pixmap_fast(pm: &Pixmap, sigma: f32) -> Result<Pixmap, String> {
    let w = pm.width() as usize;
    let h = pm.height() as usize;
    let n = w * h;
    if n == 0 || sigma <= 0.1 {
        return Ok(pm.clone());
    }
    let s2l = srgb_to_linear_lut();
    let mut scratch = BlurScratch::new(w, h);
    let mut ch_r = vec![0.0f32; n];
    let mut ch_g = vec![0.0f32; n];
    let mut ch_b = vec![0.0f32; n];
    let mut ch_a = vec![0.0f32; n];

    for (i, p) in pm.pixels().iter().enumerate() {
        let a = p.alpha();
        if a == 255 {
            ch_r[i] = s2l[p.red() as usize];
            ch_g[i] = s2l[p.green() as usize];
            ch_b[i] = s2l[p.blue() as usize];
            ch_a[i] = 1.0;
        } else if a > 0 {
            let af = a as f32 / 255.0;
            let inv = 255.0 / a as f32;
            let ur = (p.red() as f32 * inv).round().clamp(0.0, 255.0) as usize;
            let ug = (p.green() as f32 * inv).round().clamp(0.0, 255.0) as usize;
            let ub = (p.blue() as f32 * inv).round().clamp(0.0, 255.0) as usize;
            ch_r[i] = s2l[ur] * af;
            ch_g[i] = s2l[ug] * af;
            ch_b[i] = s2l[ub] * af;
            ch_a[i] = af;
        }
    }

    gaussian_blur_plane_in_place(&mut ch_r, &mut scratch, w, h, sigma);
    gaussian_blur_plane_in_place(&mut ch_g, &mut scratch, w, h, sigma);
    gaussian_blur_plane_in_place(&mut ch_b, &mut scratch, w, h, sigma);
    gaussian_blur_plane_in_place(&mut ch_a, &mut scratch, w, h, sigma);

    let mut out =
        Pixmap::new(pm.width(), pm.height()).ok_or("failed allocating blurred pixmap")?;
    for (i, dst) in out.pixels_mut().iter_mut().enumerate() {
        let af = ch_a[i].clamp(0.0, 1.0);
        let a = (af * 255.0).round().clamp(0.0, 255.0) as u8;
        if a == 0 {
            *dst = PremultipliedColorU8::TRANSPARENT;
            continue;
        }
        let x = (i % w) as u32;
        let y = (i / w) as u32;
        let d = ign_dither(x, y);
        if a == 255 {
            let r = (linear_to_srgb_255_fast(ch_r[i]) + d).round().clamp(0.0, 255.0) as u8;
            let g = (linear_to_srgb_255_fast(ch_g[i]) + d).round().clamp(0.0, 255.0) as u8;
            let b = (linear_to_srgb_255_fast(ch_b[i]) + d).round().clamp(0.0, 255.0) as u8;
            *dst = PremultipliedColorU8::from_rgba(r, g, b, 255)
                .unwrap_or(PremultipliedColorU8::TRANSPARENT);
        } else {
            let inv_a = 1.0 / af.max(1e-5);
            let af_scale = a as f32 * (1.0 / 255.0);
            let r = (linear_to_srgb_255_fast(ch_r[i] * inv_a) * af_scale + d)
                .round()
                .clamp(0.0, a as f32) as u8;
            let g = (linear_to_srgb_255_fast(ch_g[i] * inv_a) * af_scale + d)
                .round()
                .clamp(0.0, a as f32) as u8;
            let b = (linear_to_srgb_255_fast(ch_b[i] * inv_a) * af_scale + d)
                .round()
                .clamp(0.0, a as f32) as u8;
            *dst = PremultipliedColorU8::from_rgba(r, g, b, a)
                .unwrap_or(PremultipliedColorU8::TRANSPARENT);
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_silhouette_glow(
    target: &mut Pixmap,
    local: &Pixmap,
    rect: RectF,
    radius: f32,
    color: Color,
    tf: Transform,
    has_transform: bool,
) -> Result<(), String> {
    let pad = (radius * 2.5).ceil().max(4.0) as u32;
    let gw = local.width() + pad * 2;
    let gh = local.height() + pad * 2;
    let gw_u = gw as usize;
    let gh_u = gh as usize;
    let mut alpha = vec![0.0f32; gw_u * gh_u];
    let ca = color.a as f32 / 255.0;
    let lw = local.width() as usize;
    let pad_u = pad as usize;
    for y in 0..local.height() as usize {
        for x in 0..lw {
            let a = local.pixels()[y * lw + x].alpha();
            if a > 0 {
                alpha[(y + pad_u) * gw_u + (x + pad_u)] = a as f32 * ca;
            }
        }
    }
    let mut scratch = BlurScratch::new(gw_u, gh_u);
    gaussian_blur_plane_in_place(&mut alpha, &mut scratch, gw_u, gh_u, radius);

    let mut glow_pm = Pixmap::new(gw, gh).ok_or("failed allocating glow surface")?;
    let rf = color.r as f32 / 255.0;
    let gf = color.g as f32 / 255.0;
    let bf = color.b as f32 / 255.0;
    for (i, (dst, &a_val)) in glow_pm.pixels_mut().iter_mut().zip(alpha.iter()).enumerate() {
        let a = dither_u8(a_val, (i % gw_u) as u32, (i / gw_u) as u32);
        if a > 0 {
            let af = a as f32;
            let r = (rf * af).round().min(af) as u8;
            let g = (gf * af).round().min(af) as u8;
            let b = (bf * af).round().min(af) as u8;
            if let Some(p) = PremultipliedColorU8::from_rgba(r, g, b, a) {
                *dst = p;
            }
        }
    }
    let mut paint = PixmapPaint { blend_mode: BlendMode::Screen, ..PixmapPaint::default() };
    if has_transform {
        paint.quality = FilterQuality::Bilinear;
        let gtf = tf.pre_translate(-(pad as f32), -(pad as f32));
        target.draw_pixmap(0, 0, glow_pm.as_ref(), &paint, gtf, None);
    } else {
        target.draw_pixmap(
            rect.x.round() as i32 - pad as i32,
            rect.y.round() as i32 - pad as i32,
            glow_pm.as_ref(),
            &paint,
            Transform::identity(),
            None,
        );
    }
    Ok(())
}

/// Physical 2-layer shadow (tight grounding contact umbra + soft diffused ambient penumbra)
/// that properly follows node transforms (`scale`, `scale_x`, `rotate`, `skew`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_shadow(
    target: &mut Pixmap,
    rect: RectF,
    radius: f32,
    dx: f32,
    dy: f32,
    blur: f32,
    color: Color,
    tf: Transform,
    has_transform: bool,
) -> Result<(), String> {
    if color.a == 0 {
        return Ok(());
    }
    if blur <= 1.2 {
        return paint_shadow_layer(target, rect, radius, dx, dy, blur, color, tf, has_transform);
    }
    // Layer 1: Soft ambient penumbra (broader diffused lift)
    let amb_alpha = (color.a as f32 * 0.65).round().clamp(1.0, 255.0) as u8;
    paint_shadow_layer(
        target,
        rect,
        radius,
        dx,
        dy,
        blur,
        Color { a: amb_alpha, ..color },
        tf,
        has_transform,
    )?;

    // Layer 2: Tight contact umbra (grounds the element physically)
    let contact_alpha = (color.a as f32 * 0.52).round().clamp(1.0, 255.0) as u8;
    let contact_blur = (blur * 0.28).clamp(0.8, 8.0);
    paint_shadow_layer(
        target,
        rect,
        radius,
        dx * 0.35,
        dy * 0.35,
        contact_blur,
        Color { a: contact_alpha, ..color },
        tf,
        has_transform,
    )
}

#[allow(clippy::too_many_arguments)]
fn paint_shadow_layer(
    target: &mut Pixmap,
    rect: RectF,
    radius: f32,
    dx: f32,
    dy: f32,
    blur: f32,
    color: Color,
    tf: Transform,
    has_transform: bool,
) -> Result<(), String> {
    let pad = (blur * 2.8).ceil().max(2.0);
    let sw = (rect.w.ceil() + pad * 2.0).max(1.0) as u32;
    let sh = (rect.h.ceil() + pad * 2.0).max(1.0) as u32;
    let sw_u = sw as usize;
    let sh_u = sh as usize;
    let mut spm = Pixmap::new(sw, sh).ok_or("failed allocating shadow surface")?;
    if let Some(path) = rounded_rect_path(pad, pad, rect.w, rect.h, radius) {
        let mut paint = Paint::default();
        paint.set_color(to_sk_color(color));
        paint.anti_alias = true;
        spm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
    if blur > 0.1 {
        let mut alpha: Vec<f32> = spm.pixels().iter().map(|p| p.alpha() as f32).collect();
        let mut scratch = BlurScratch::new(sw_u, sh_u);
        gaussian_blur_plane_in_place(&mut alpha, &mut scratch, sw_u, sh_u, blur);
        let rf = color.r as f32 / 255.0;
        let gf = color.g as f32 / 255.0;
        let bf = color.b as f32 / 255.0;
        for (i, (dst, &a_val)) in spm.pixels_mut().iter_mut().zip(alpha.iter()).enumerate() {
            let a = dither_u8(a_val, (i % sw_u) as u32, (i / sw_u) as u32);
            if a == 0 {
                *dst = PremultipliedColorU8::TRANSPARENT;
            } else {
                let af = a as f32;
                let r = (rf * af).round().min(af) as u8;
                let g = (gf * af).round().min(af) as u8;
                let b = (bf * af).round().min(af) as u8;
                *dst = PremultipliedColorU8::from_rgba(r, g, b, a)
                    .unwrap_or(PremultipliedColorU8::TRANSPARENT);
            }
        }
    }
    if has_transform {
        let paint = PixmapPaint { quality: FilterQuality::Bilinear, ..PixmapPaint::default() };
        // `tf` maps local (0..w, 0..h) -> screen; shift local by -pad, then shift screen by (dx, dy).
        let stf = tf.pre_translate(-pad, -pad).post_translate(dx, dy);
        target.draw_pixmap(0, 0, spm.as_ref(), &paint, stf, None);
    } else {
        target.draw_pixmap(
            (rect.x + dx - pad).round() as i32,
            (rect.y + dy - pad).round() as i32,
            spm.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            None,
        );
    }
    Ok(())
}

/// Tactile frosted glassmorphism: proper 3*sigma backdrop crop (no 32px clamp), linear-light blur,
/// subtle backdrop vibrancy boost (~1.22x), micro-frost texture, crisp 1px top-lit specular inner
/// highlight rim, and full support for transformed (`rotate`, `skew`, `scale`) nodes.
pub(crate) fn paint_glass(
    target: &mut Pixmap,
    rect: RectF,
    radius: f32,
    blur_radius: f32,
    tf: Transform,
    has_transform: bool,
) -> Result<(), String> {
    let tw = target.width() as i32;
    let th = target.height() as i32;
    if tw <= 0 || th <= 0 {
        return Ok(());
    }

    // Compute screen-space AABB of the node (axis-aligned or transformed).
    let (rx, ry, rw, rh) = if has_transform {
        let mut pts = [
            Point::from_xy(0.0, 0.0),
            Point::from_xy(rect.w, 0.0),
            Point::from_xy(0.0, rect.h),
            Point::from_xy(rect.w, rect.h),
        ];
        tf.map_points(&mut pts);
        let min_x = pts.iter().map(|p| p.x).fold(f32::INFINITY, f32::min).floor() as i32;
        let max_x = pts.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max).ceil() as i32;
        let min_y = pts.iter().map(|p| p.y).fold(f32::INFINITY, f32::min).floor() as i32;
        let max_y = pts.iter().map(|p| p.y).fold(f32::NEG_INFINITY, f32::max).ceil() as i32;
        (min_x, min_y, (max_x - min_x).max(1), (max_y - min_y).max(1))
    } else {
        (
            rect.x.round() as i32,
            rect.y.round() as i32,
            rect.w.ceil().max(1.0) as i32,
            rect.h.ceil().max(1.0) as i32,
        )
    };

    // Full 3*sigma Gaussian support pad (clamped only to canvas dimensions, removing the old 32px cap).
    let pad = (blur_radius * 3.0).ceil().max(0.0) as i32;
    let cx0 = (rx - pad).clamp(0, tw);
    let cy0 = (ry - pad).clamp(0, th);
    let cx1 = (rx + rw + pad).clamp(0, tw);
    let cy1 = (ry + rh + pad).clamp(0, th);
    if cx1 <= cx0 || cy1 <= cy0 {
        return Ok(());
    }

    let cw = (cx1 - cx0) as u32;
    let ch = (cy1 - cy0) as u32;
    let pixels = target.pixels();
    let mut crop = Pixmap::new(cw, ch).ok_or("failed allocating glass crop")?;
    {
        let dst_px = crop.pixels_mut();
        for y in 0..ch as usize {
            let src_row = ((cy0 as usize + y) * tw as usize) + cx0 as usize;
            let dst_row = y * cw as usize;
            dst_px[dst_row..dst_row + cw as usize]
                .copy_from_slice(&pixels[src_row..src_row + cw as usize]);
        }
    }

    let blurred = if blur_radius > 0.1 {
        blur_pixmap_fast(&crop, blur_radius)?
    } else {
        crop
    };

    let bx0 = rx.clamp(0, tw);
    let by0 = ry.clamp(0, th);
    let bx1 = (rx + rw).clamp(0, tw);
    let by1 = (ry + rh).clamp(0, th);
    if bx1 <= bx0 || by1 <= by0 {
        return Ok(());
    }
    let sw = (bx1 - bx0) as u32;
    let sh = (by1 - by0) as u32;
    let sx = (bx0 - cx0) as usize;
    let sy = (by0 - cy0) as usize;

    let mut glass_pm = Pixmap::new(sw, sh).ok_or("failed allocating glass surface")?;
    {
        let src_px = blurred.pixels();
        let dst_px = glass_pm.pixels_mut();
        let cw_u = cw as usize;
        let sw_u = sw as usize;
        // Copy blurred region + apply subtle Apple-style backdrop vibrancy (~1.22x) & micro-frost texture.
        for y in 0..sh as usize {
            let src_row = (sy + y) * cw_u + sx;
            let dst_row = y * sw_u;
            for x in 0..sw_u {
                let p = src_px[src_row + x];
                let a = p.alpha();
                if a == 0 {
                    continue;
                }
                let (r, g, b) = if a == 255 {
                    (p.red() as f32, p.green() as f32, p.blue() as f32)
                } else {
                    let inv = 255.0 / a as f32;
                    (p.red() as f32 * inv, p.green() as f32 * inv, p.blue() as f32 * inv)
                };
                // Vibrancy saturation boost (1.22x) + subtle lift
                let l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                let mut nr = l + (r - l) * 1.22;
                let mut ng = l + (g - l) * 1.22;
                let mut nb = l + (b - l) * 1.22;
                // Ultra-subtle micro-frost grain (triangular PDF, ±2.5 LSB)
                let gx = (bx0 as u32).wrapping_add(x as u32);
                let gy = (by0 as u32).wrapping_add(y as u32);
                let mut h1 = gx.wrapping_mul(374761393).wrapping_add(gy.wrapping_mul(668265263));
                h1 = (h1 ^ (h1 >> 13)).wrapping_mul(1274126177);
                let mut h2 = (gx ^ 0x9e3779b9).wrapping_mul(2246822519).wrapping_add(gy.wrapping_mul(3266489917));
                h2 = (h2 ^ (h2 >> 15)).wrapping_mul(668265263);
                let frost = ((h1 >> 24) as f32 - (h2 >> 24) as f32) * (2.5 / 255.0);
                nr = (nr + frost).clamp(0.0, 255.0);
                ng = (ng + frost).clamp(0.0, 255.0);
                nb = (nb + frost).clamp(0.0, 255.0);
                let af = a as f32 / 255.0;
                if let Some(np) = PremultipliedColorU8::from_rgba(
                    (nr * af).round().min(a as f32) as u8,
                    (ng * af).round().min(a as f32) as u8,
                    (nb * af).round().min(a as f32) as u8,
                    a,
                ) {
                    dst_px[dst_row + x] = np;
                }
            }
        }
    }

    // Clip glass surface to the (optionally transformed) rounded-rect silhouette.
    let shape_tf = if has_transform {
        tf.post_translate(-(bx0 as f32), -(by0 as f32))
    } else {
        Transform::from_translate(rect.x - bx0 as f32, rect.y - by0 as f32)
    };
    if let Some(mask_path) = rounded_rect_path(0.0, 0.0, rect.w, rect.h, radius) {
        if has_transform || radius > 0.01 {
            let mut mask = Pixmap::new(sw, sh).ok_or("failed allocating glass mask")?;
            let mut paint = Paint::default();
            paint.set_color(SkColor::WHITE);
            paint.anti_alias = true;
            mask.fill_path(&mask_path, &paint, FillRule::Winding, shape_tf, None);
            let mp = PixmapPaint { blend_mode: BlendMode::DestinationIn, ..PixmapPaint::default() };
            glass_pm.draw_pixmap(0, 0, mask.as_ref(), &mp, Transform::identity(), None);
        }
    }

    // Crisp 1px top-lit specular inner highlight bevel (#ffffff36 top -> #ffffff08 bottom).
    if rect.w >= 4.0 && rect.h >= 4.0 {
        if let Some(rim_path) = rounded_rect_path(
            0.5,
            0.5,
            (rect.w - 1.0).max(0.0),
            (rect.h - 1.0).max(0.0),
            (radius - 0.5).max(0.0),
        ) {
            let mut rim_paint = Paint { anti_alias: true, ..Paint::default() };
            let stops = vec![
                GradientStop::new(0.0, SkColor::from_rgba8(255, 255, 255, 0x36)),
                GradientStop::new(1.0, SkColor::from_rgba8(255, 255, 255, 0x08)),
            ];
            if let Some(shader) = LinearGradient::new(
                Point::from_xy(0.0, 0.0),
                Point::from_xy(0.0, rect.h),
                stops,
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                rim_paint.shader = shader;
            } else {
                rim_paint.set_color(SkColor::from_rgba8(255, 255, 255, 0x24));
            }
            let st = Stroke { width: 1.0, ..Default::default() };
            glass_pm.stroke_path(&rim_path, &rim_paint, &st, shape_tf, None);
        }
    }

    target.draw_pixmap(
        bx0,
        by0,
        glass_pm.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
    Ok(())
}

/// Bilinear, linear-light directional motion blur with precomputed tap offsets
/// (eliminates diagonal nearest-neighbor banding and sRGB darkening).
pub(crate) fn apply_motion_blur(pm: &mut Pixmap, angle_deg: f32, dist: f32) -> Result<(), String> {
    let w = pm.width() as usize;
    let h = pm.height() as usize;
    if w == 0 || h == 0 {
        return Ok(());
    }
    let s2l = srgb_to_linear_lut();
    let n = w * h;
    // Pre-convert source into contiguous premultiplied linear RGBA floats for fast bilinear sampling.
    let mut lin = vec![[0.0f32; 4]; n];
    for (dst, p) in lin.iter_mut().zip(pm.pixels().iter()) {
        let a = p.alpha();
        if a == 255 {
            *dst = [
                s2l[p.red() as usize],
                s2l[p.green() as usize],
                s2l[p.blue() as usize],
                1.0,
            ];
        } else if a > 0 {
            let af = a as f32 / 255.0;
            let inv = 255.0 / a as f32;
            let ur = (p.red() as f32 * inv).round().clamp(0.0, 255.0) as usize;
            let ug = (p.green() as f32 * inv).round().clamp(0.0, 255.0) as usize;
            let ub = (p.blue() as f32 * inv).round().clamp(0.0, 255.0) as usize;
            *dst = [s2l[ur] * af, s2l[ug] * af, s2l[ub] * af, af];
        }
    }

    let rad = angle_deg.to_radians();
    let dx = rad.cos();
    let dy = rad.sin();
    let half = (dist * 0.5).clamp(1.0, 60.0);
    let steps = (dist.round() as i32).clamp(3, 31) | 1;
    let mid = steps / 2;

    // Precompute tap offsets and normalized weights outside the pixel loop.
    let mut taps: Vec<(f32, f32, f32)> = Vec::with_capacity(steps as usize);
    let mut wsum = 0.0f32;
    for k in -mid..=mid {
        let t = k as f32 / mid.max(1) as f32;
        let wt = 1.0 - 0.45 * t.abs();
        taps.push((dx * t * half, dy * t * half, wt));
        wsum += wt;
    }
    let inv_wsum = 1.0 / wsum;
    for tap in &mut taps {
        tap.2 *= inv_wsum;
    }

    let max_x = (w - 1) as f32;
    let max_y = (h - 1) as f32;
    let dst_px = pm.pixels_mut();

    for y in 0..h {
        let yf = y as f32;
        let row_off = y * w;
        for x in 0..w {
            let xf = x as f32;
            let mut sr = 0.0f32;
            let mut sg = 0.0f32;
            let mut sb = 0.0f32;
            let mut sa = 0.0f32;
            for &(ox, oy, wt) in &taps {
                let sx = (xf + ox).clamp(0.0, max_x);
                let sy = (yf + oy).clamp(0.0, max_y);
                let x0 = sx as usize;
                let y0 = sy as usize;
                let x1 = (x0 + 1).min(w - 1);
                let y1 = (y0 + 1).min(h - 1);
                let fx = sx - x0 as f32;
                let fy = sy - y0 as f32;
                let w00 = (1.0 - fx) * (1.0 - fy);
                let w10 = fx * (1.0 - fy);
                let w01 = (1.0 - fx) * fy;
                let w11 = fx * fy;
                let p00 = lin[y0 * w + x0];
                let p10 = lin[y0 * w + x1];
                let p01 = lin[y1 * w + x0];
                let p11 = lin[y1 * w + x1];
                sr += (p00[0] * w00 + p10[0] * w10 + p01[0] * w01 + p11[0] * w11) * wt;
                sg += (p00[1] * w00 + p10[1] * w10 + p01[1] * w01 + p11[1] * w11) * wt;
                sb += (p00[2] * w00 + p10[2] * w10 + p01[2] * w01 + p11[2] * w11) * wt;
                sa += (p00[3] * w00 + p10[3] * w10 + p01[3] * w01 + p11[3] * w11) * wt;
            }
            let af = sa.clamp(0.0, 1.0);
            let a = (af * 255.0).round().clamp(0.0, 255.0) as u8;
            if a == 0 {
                dst_px[row_off + x] = PremultipliedColorU8::TRANSPARENT;
            } else if a == 255 {
                let d = ign_dither(x as u32, y as u32);
                let r = (linear_to_srgb_255_fast(sr) + d).round().clamp(0.0, 255.0) as u8;
                let g = (linear_to_srgb_255_fast(sg) + d).round().clamp(0.0, 255.0) as u8;
                let b = (linear_to_srgb_255_fast(sb) + d).round().clamp(0.0, 255.0) as u8;
                dst_px[row_off + x] = PremultipliedColorU8::from_rgba(r, g, b, 255)
                    .unwrap_or(PremultipliedColorU8::TRANSPARENT);
            } else {
                let inv_a = 1.0 / af.max(1e-5);
                let af_scale = a as f32 * (1.0 / 255.0);
                let d = ign_dither(x as u32, y as u32);
                let r = (linear_to_srgb_255_fast(sr * inv_a) * af_scale + d)
                    .round()
                    .clamp(0.0, a as f32) as u8;
                let g = (linear_to_srgb_255_fast(sg * inv_a) * af_scale + d)
                    .round()
                    .clamp(0.0, a as f32) as u8;
                let b = (linear_to_srgb_255_fast(sb * inv_a) * af_scale + d)
                    .round()
                    .clamp(0.0, a as f32) as u8;
                dst_px[row_off + x] = PremultipliedColorU8::from_rgba(r, g, b, a)
                    .unwrap_or(PremultipliedColorU8::TRANSPARENT);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_light_blur_avoids_srgb_dark_fringe_on_complementary_boundary() {
        // Left half pure red (#ff0000), right half pure green (#00ff00).
        // Naive sRGB 50/50 average gives (128, 128, 0) (muddy dark olive);
        // linear-light blur gives (~188, ~188, 0) (true physical half-energy mix).
        let mut pm = Pixmap::new(32, 8).unwrap();
        for y in 0..8 {
            for x in 0..32 {
                let c = if x < 16 {
                    PremultipliedColorU8::from_rgba(255, 0, 0, 255).unwrap()
                } else {
                    PremultipliedColorU8::from_rgba(0, 255, 0, 255).unwrap()
                };
                pm.pixels_mut()[y * 32 + x] = c;
            }
        }
        let blurred = blur_pixmap_fast(&pm, 3.0).unwrap();
        let mid = blurred.pixels()[4 * 32 + 16];
        assert!(
            mid.red() >= 155 && mid.green() >= 155,
            "expected bright linear-light mix (>=155), got ({}, {}, {})",
            mid.red(),
            mid.green(),
            mid.blue()
        );
    }

    #[test]
    fn small_sigma_gaussian_blurs_smoothly_without_quantization_jump() {
        let mut pm = Pixmap::new(16, 16).unwrap();
        pm.pixels_mut()[8 * 16 + 8] = PremultipliedColorU8::from_rgba(255, 255, 255, 255).unwrap();
        let b1 = blur_pixmap_fast(&pm, 0.5).unwrap();
        let b2 = blur_pixmap_fast(&pm, 0.9).unwrap();
        let c1 = b1.pixels()[8 * 16 + 8].alpha();
        let c2 = b2.pixels()[8 * 16 + 8].alpha();
        assert!(c1 > c2 && c2 > 10, "expected smooth monotonic falloff: {c1} -> {c2}");
    }
}
