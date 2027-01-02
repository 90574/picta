use std::path::Path;

use image::imageops::FilterType;
use tiny_skia::{
    BlendMode, Color as SkColor, FillRule, Paint, Pixmap, PixmapPaint, Point,
    PremultipliedColorU8, Transform,
};

use crate::asset::{load_rgba_cached, resolve_path};
use crate::dsl::{Color, Direction, Filter, Fit, Focus, MaskShape};

use super::blur::{apply_motion_blur, blur_pixmap_fast};
use super::cache::{fit_image, load_fitted_pixmap_cached};
use super::color::{
    dither_u8, ign_dither, linear_luma_u8, linear_to_srgb_f32, perceptual_luma_u8,
    sample_color_stops_f32, srgb_to_linear_lut,
};
use super::shapes::{apply_device_frame, arch_path, rounded_rect_path};

/// Execution context for `apply_filter` / `apply_filter_pipe`, carrying canvas dimensions and
/// the local-to-canvas transform so `fill_img(..., canvas[, focus])` aligns 1:1 with the canvas.
#[derive(Clone, Copy)]
pub(crate) struct FilterCtx<'a> {
    pub(crate) base_dir: &'a Path,
    pub(crate) canvas_w: u32,
    pub(crate) canvas_h: u32,
    pub(crate) screen_tf: Transform,
}

impl<'a> FilterCtx<'a> {
    pub(crate) fn local_only(base_dir: &'a Path, w: u32, h: u32) -> Self {
        Self {
            base_dir,
            canvas_w: w,
            canvas_h: h,
            screen_tf: Transform::identity(),
        }
    }
}

/// 1D Felzenszwalb-Huttenlocher exact squared Euclidean distance transform in O(n) time.
fn edt_1d(f: &[f32], d: &mut [f32], v: &mut [usize], z: &mut [f32]) {
    const INF: f32 = 1e9;
    let n = f.len();
    if n == 0 {
        return;
    }
    let Some(first) = f.iter().position(|&val| val < INF * 0.5) else {
        d.fill(INF);
        return;
    };
    let mut k = 0usize;
    v[0] = first;
    z[0] = f32::NEG_INFINITY;
    z[1] = f32::INFINITY;

    for q in (first + 1)..n {
        let fq = f[q];
        if fq >= INF * 0.5 {
            continue;
        }
        let qf = q as f32;
        let q2 = qf * qf;
        let mut s;
        loop {
            let vk = v[k];
            let vkf = vk as f32;
            s = ((fq + q2) - (f[vk] + vkf * vkf)) / (2.0 * (qf - vkf));
            if s <= z[k] {
                if k == 0 {
                    break;
                }
                k -= 1;
            } else {
                break;
            }
        }
        k += 1;
        v[k] = q;
        z[k] = s;
        z[k + 1] = f32::INFINITY;
    }

    let mut idx = 0usize;
    for (q, d_slot) in d.iter_mut().enumerate().take(n) {
        let qf = q as f32;
        while z[idx + 1] < qf {
            idx += 1;
        }
        let vk = v[idx];
        let dx = qf - vk as f32;
        *d_slot = dx * dx + f[vk];
    }
}

/// 2D exact squared Euclidean distance transform in O(W*H) time (in-place).
pub(crate) fn edt_2d(grid: &mut [f32], w: usize, h: usize) {
    if w == 0 || h == 0 {
        return;
    }
    let max_dim = w.max(h);
    let mut f = vec![0.0f32; max_dim];
    let mut d = vec![0.0f32; max_dim];
    let mut v = vec![0usize; max_dim];
    let mut z = vec![0.0f32; max_dim + 1];

    // Pass 1: horizontal rows
    for y in 0..h {
        let row = &mut grid[y * w..(y + 1) * w];
        f[..w].copy_from_slice(row);
        edt_1d(&f[..w], &mut d[..w], &mut v[..w], &mut z[..=w]);
        row.copy_from_slice(&d[..w]);
    }

    // Pass 2: vertical columns
    for x in 0..w {
        for y in 0..h {
            f[y] = grid[y * w + x];
        }
        edt_1d(&f[..h], &mut d[..h], &mut v[..h], &mut z[..=h]);
        for y in 0..h {
            grid[y * w + x] = d[y];
        }
    }
}

/// Precompiled point-operation step for single-pass fused color/darkroom pipelines.
enum PointOp {
    ChannelLut(Box<[f32; 256]>),
    Dim(f32),
    Tint { r: f32, g: f32, b: f32, factor: f32 },
    Opacity(f32),
    Grayscale,
    Duotone { dark: Color, light: Color },
    Saturate(f32),
    Warmth { dr: f32, dg: f32, db: f32 },
    Vibrance(f32),
    GradientMap(Box<[(f32, f32, f32); 256]>),
}

fn build_exposure_lut(ev: f32) -> [f32; 256] {
    let gain = 2.0f32.powf(ev);
    let s2l = srgb_to_linear_lut();
    let mut lut = [0.0f32; 256];
    for i in 0..256 {
        let lin = s2l[i] * gain;
        // Soft filmic highlight shoulder rolloff above 0.80 linear so bright highlights roll off
        // organically instead of hard-clipping, while shadows & midtones follow exact EV gain.
        let rolled = if lin <= 0.80 {
            lin
        } else {
            let excess = lin - 0.80;
            0.80 + 0.20 * (excess / (excess + 0.20))
        };
        lut[i] = (linear_to_srgb_f32(rolled) * 255.0).clamp(0.0, 255.0);
    }
    lut
}

fn build_levels_lut(
    in_black: f32,
    gamma: f32,
    in_white: f32,
    out_black: f32,
    out_white: f32,
) -> [f32; 256] {
    let inv_span = 1.0 / (in_white - in_black).max(0.01);
    let inv_gamma = 1.0 / gamma.max(0.1);
    let out_span = out_white - out_black;
    let mut lut = [0.0f32; 256];
    for (i, slot) in lut.iter_mut().enumerate() {
        let v = i as f32 / 255.0;
        let norm = ((v - in_black) * inv_span).clamp(0.0, 1.0).powf(inv_gamma);
        *slot = ((out_black + norm * out_span).clamp(0.0, 1.0)) * 255.0;
    }
    lut
}

fn build_contrast_lut(factor: f32) -> [f32; 256] {
    let mut lut = [0.0f32; 256];
    for (i, slot) in lut.iter_mut().enumerate() {
        let u = i as f32 / 255.0;
        let v = if factor > 1.0 {
            // Soft filmic S-curve blend at extremes so high contrast keeps subtle shadow/highlight detail.
            let lin = (u - 0.5) * factor + 0.5;
            if lin <= 0.08 {
                (lin.max(-0.2) + 0.2) * 0.4 * 0.08 / 0.112
            } else if lin >= 0.92 {
                let ex = lin - 0.92;
                0.92 + 0.08 * (ex / (ex + 0.08))
            } else {
                lin
            }
        } else {
            (u - 0.5) * factor + 0.5
        };
        *slot = v.clamp(0.0, 1.0) * 255.0;
    }
    lut
}

#[inline]
fn eval_channel_lut(lut: &[f32; 256], v: f32) -> f32 {
    let clamped = v.clamp(0.0, 255.0);
    let i0 = (clamped as usize).min(254);
    let frac = clamped - i0 as f32;
    lut[i0] + (lut[i0 + 1] - lut[i0]) * frac
}

fn compile_point_op(filter: &Filter) -> Option<PointOp> {
    match filter {
        Filter::Exposure(ev) => {
            if ev.abs() <= 1e-4 {
                Some(PointOp::Dim(0.0))
            } else {
                Some(PointOp::ChannelLut(Box::new(build_exposure_lut(*ev))))
            }
        }
        Filter::Levels { in_black, gamma, in_white, out_black, out_white } => Some(
            PointOp::ChannelLut(Box::new(build_levels_lut(
                *in_black, *gamma, *in_white, *out_black, *out_white,
            ))),
        ),
        Filter::Contrast(factor) => {
            Some(PointOp::ChannelLut(Box::new(build_contrast_lut(*factor))))
        }
        Filter::Dim(factor) => Some(PointOp::Dim(*factor)),
        Filter::Tint(c, factor) => Some(PointOp::Tint {
            r: c.r as f32,
            g: c.g as f32,
            b: c.b as f32,
            factor: *factor,
        }),
        Filter::Opacity(factor) => Some(PointOp::Opacity(*factor)),
        Filter::Grayscale => Some(PointOp::Grayscale),
        Filter::Duotone(dark, light) => Some(PointOp::Duotone { dark: *dark, light: *light }),
        Filter::Saturate(factor) => Some(PointOp::Saturate(*factor)),
        Filter::Warmth(w) => Some(PointOp::Warmth {
            dr: w * 26.0,
            dg: w * 8.0,
            db: -w * 28.0,
        }),
        Filter::Vibrance(amount) => Some(PointOp::Vibrance(*amount)),
        Filter::GradientMap(colors) => {
            let mut ramp = Box::new([(0.0f32, 0.0f32, 0.0f32); 256]);
            for (i, slot) in ramp.iter_mut().enumerate() {
                let (r, g, b, _) = sample_color_stops_f32(colors, i as f32 / 255.0);
                *slot = (r, g, b);
            }
            Some(PointOp::GradientMap(ramp))
        }
        _ => None,
    }
}

/// Fuse adjacent `ChannelLut` ops into a single composed 256-entry LUT before running the pixel loop.
fn collapse_point_ops(ops: Vec<PointOp>) -> Vec<PointOp> {
    let mut out: Vec<PointOp> = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            PointOp::Dim(f) if f.abs() <= 1e-6 => continue,
            PointOp::ChannelLut(next_lut) => {
                if let Some(PointOp::ChannelLut(prev_lut)) = out.last_mut() {
                    for slot in prev_lut.iter_mut() {
                        *slot = eval_channel_lut(&next_lut, *slot);
                    }
                } else {
                    out.push(PointOp::ChannelLut(next_lut));
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Execute a batch of consecutive point-wise color/grade filters in ONE single pass over `pm`,
/// using a zero-division fast path for opaque pixels (`a == 255`).
fn apply_fused_point_ops(pm: &mut Pixmap, raw_ops: Vec<PointOp>) {
    let ops = collapse_point_ops(raw_ops);
    if ops.is_empty() {
        return;
    }

    // Ultra-fast path: single composed 1D channel LUT (e.g. exposure, levels, contrast, or all 3 chained!)
    if let [PointOp::ChannelLut(lut)] = ops.as_slice() {
        let mut u8_lut = [0u8; 256];
        for i in 0..256 {
            u8_lut[i] = lut[i].round().clamp(0.0, 255.0) as u8;
        }
        for p in pm.pixels_mut() {
            let a = p.alpha();
            if a == 255 {
                let r = u8_lut[p.red() as usize];
                let g = u8_lut[p.green() as usize];
                let b = u8_lut[p.blue() as usize];
                if let Some(np) = PremultipliedColorU8::from_rgba(r, g, b, 255) {
                    *p = np;
                }
            } else if a > 0 {
                let inv = 255.0 / a as f32;
                let af = a as f32 / 255.0;
                let r = (eval_channel_lut(lut, p.red() as f32 * inv) * af)
                    .round()
                    .clamp(0.0, a as f32) as u8;
                let g = (eval_channel_lut(lut, p.green() as f32 * inv) * af)
                    .round()
                    .clamp(0.0, a as f32) as u8;
                let b = (eval_channel_lut(lut, p.blue() as f32 * inv) * af)
                    .round()
                    .clamp(0.0, a as f32) as u8;
                if let Some(np) = PremultipliedColorU8::from_rgba(r, g, b, a) {
                    *p = np;
                }
            }
        }
        return;
    }

    for p in pm.pixels_mut() {
        let a_u8 = p.alpha();
        if a_u8 == 0 {
            continue;
        }
        let (mut r, mut g, mut b, mut a) = if a_u8 == 255 {
            (p.red() as f32, p.green() as f32, p.blue() as f32, 255.0f32)
        } else {
            let inv = 255.0 / a_u8 as f32;
            (
                (p.red() as f32 * inv).clamp(0.0, 255.0),
                (p.green() as f32 * inv).clamp(0.0, 255.0),
                (p.blue() as f32 * inv).clamp(0.0, 255.0),
                a_u8 as f32,
            )
        };

        for op in &ops {
            match *op {
                PointOp::ChannelLut(ref lut) => {
                    r = eval_channel_lut(lut, r);
                    g = eval_channel_lut(lut, g);
                    b = eval_channel_lut(lut, b);
                }
                PointOp::Dim(factor) => {
                    let keep = 1.0 - factor;
                    r *= keep;
                    g *= keep;
                    b *= keep;
                }
                PointOp::Tint { r: tr, g: tg, b: tb, factor } => {
                    let keep = 1.0 - factor;
                    r = (r * keep + tr * factor).clamp(0.0, 255.0);
                    g = (g * keep + tg * factor).clamp(0.0, 255.0);
                    b = (b * keep + tb * factor).clamp(0.0, 255.0);
                }
                PointOp::Opacity(factor) => {
                    a = (a * factor).clamp(0.0, 255.0);
                }
                PointOp::Grayscale => {
                    let l = perceptual_luma_u8(
                        r.round().clamp(0.0, 255.0) as u8,
                        g.round().clamp(0.0, 255.0) as u8,
                        b.round().clamp(0.0, 255.0) as u8,
                    ) * 255.0;
                    r = l;
                    g = l;
                    b = l;
                }
                PointOp::Duotone { dark, light } => {
                    let t = perceptual_luma_u8(
                        r.round().clamp(0.0, 255.0) as u8,
                        g.round().clamp(0.0, 255.0) as u8,
                        b.round().clamp(0.0, 255.0) as u8,
                    );
                    r = dark.r as f32 * (1.0 - t) + light.r as f32 * t;
                    g = dark.g as f32 * (1.0 - t) + light.g as f32 * t;
                    b = dark.b as f32 * (1.0 - t) + light.b as f32 * t;
                }
                PointOp::Saturate(factor) => {
                    let l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                    r = (l + (r - l) * factor).clamp(0.0, 255.0);
                    g = (l + (g - l) * factor).clamp(0.0, 255.0);
                    b = (l + (b - l) * factor).clamp(0.0, 255.0);
                }
                PointOp::Warmth { dr, dg, db } => {
                    r = (r + dr).clamp(0.0, 255.0);
                    g = (g + dg).clamp(0.0, 255.0);
                    b = (b + db).clamp(0.0, 255.0);
                }
                PointOp::Vibrance(amount) => {
                    let rn = r * (1.0 / 255.0);
                    let gn = g * (1.0 / 255.0);
                    let bn = b * (1.0 / 255.0);
                    let max_c = rn.max(gn).max(bn);
                    let avg = (rn + gn + bn) * (1.0 / 3.0);
                    let sat = max_c - rn.min(gn).min(bn);
                    let amt = amount * (1.0 - sat);
                    r = ((rn + (rn - avg) * amt).clamp(0.0, 1.0)) * 255.0;
                    g = ((gn + (gn - avg) * amt).clamp(0.0, 1.0)) * 255.0;
                    b = ((bn + (bn - avg) * amt).clamp(0.0, 1.0)) * 255.0;
                }
                PointOp::GradientMap(ref ramp) => {
                    let t = perceptual_luma_u8(
                        r.round().clamp(0.0, 255.0) as u8,
                        g.round().clamp(0.0, 255.0) as u8,
                        b.round().clamp(0.0, 255.0) as u8,
                    );
                    let idx = (t * 255.0).round().clamp(0.0, 255.0) as usize;
                    let (mr, mg, mb) = ramp[idx];
                    r = mr;
                    g = mg;
                    b = mb;
                }
            }
        }

        let out_a = a.round().clamp(0.0, 255.0) as u8;
        if out_a == 255 {
            let nr = r.round().clamp(0.0, 255.0) as u8;
            let ng = g.round().clamp(0.0, 255.0) as u8;
            let nb = b.round().clamp(0.0, 255.0) as u8;
            if let Some(np) = PremultipliedColorU8::from_rgba(nr, ng, nb, 255) {
                *p = np;
            }
        } else if out_a == 0 {
            *p = PremultipliedColorU8::TRANSPARENT;
        } else {
            let af = out_a as f32 / 255.0;
            let nr = (r * af).round().clamp(0.0, out_a as f32) as u8;
            let ng = (g * af).round().clamp(0.0, out_a as f32) as u8;
            let nb = (b * af).round().clamp(0.0, out_a as f32) as u8;
            if let Some(np) = PremultipliedColorU8::from_rgba(nr, ng, nb, out_a) {
                *p = np;
            }
        }
    }
}

pub fn apply_adjust_filters(
    target: &mut Pixmap,
    filters: &[Filter],
    base_dir: &Path,
) -> Result<(), String> {
    let ctx = FilterCtx::local_only(base_dir, target.width(), target.height());
    let has_mask = filters.iter().any(|f| matches!(f, Filter::MaskImg { .. }));
    if !has_mask {
        return apply_filter_pipe(target, filters, ctx);
    }
    let w = target.width();
    let h = target.height();
    let mut combined = vec![1.0f32; (w * h) as usize];
    let mut grade_filters: Vec<Filter> = Vec::new();
    for f in filters {
        if let Filter::MaskImg { path, invert } = f {
            let full = resolve_path(base_dir, path);
            let raw = load_rgba_cached(&full).map_err(|e| format!("mask_img: {e}"))?;
            let fitted = fit_image(&raw, w, h, Fit::Cover, Focus::Center);
            for (dst, p) in combined.iter_mut().zip(fitted.pixels()) {
                let mut m = perceptual_luma_u8(p[0], p[1], p[2]);
                if *invert {
                    m = 1.0 - m;
                }
                *dst *= m.clamp(0.0, 1.0);
            }
        } else {
            grade_filters.push(f.clone());
        }
    }
    if !grade_filters.is_empty() {
        let mut graded = target.clone();
        apply_filter_pipe(&mut graded, &grade_filters, ctx)?;
        for ((d, g), &m) in target
            .pixels_mut()
            .iter_mut()
            .zip(graded.pixels().iter())
            .zip(combined.iter())
        {
            let m = m.clamp(0.0, 1.0);
            if m <= 1e-4 {
                continue;
            }
            if m >= 0.9999 {
                *d = *g;
                continue;
            }
            let inv = 1.0 - m;
            let a = (d.alpha() as f32 * inv + g.alpha() as f32 * m)
                .round()
                .clamp(0.0, 255.0) as u8;
            let r = (d.red() as f32 * inv + g.red() as f32 * m)
                .round()
                .clamp(0.0, a as f32) as u8;
            let gr = (d.green() as f32 * inv + g.green() as f32 * m)
                .round()
                .clamp(0.0, a as f32) as u8;
            let b = (d.blue() as f32 * inv + g.blue() as f32 * m)
                .round()
                .clamp(0.0, a as f32) as u8;
            if let Some(np) = PremultipliedColorU8::from_rgba(r, gr, b, a) {
                *d = np;
            }
        }
    }
    Ok(())
}

pub(crate) fn apply_filter_pipe(
    pm: &mut Pixmap,
    filters: &[Filter],
    ctx: FilterCtx<'_>,
) -> Result<(), String> {
    let mut pending: Vec<PointOp> = Vec::new();
    for f in filters {
        if matches!(
            f,
            Filter::Scrim(_) | Filter::Glass(_) | Filter::Shadow { .. } | Filter::Glow { .. }
        ) {
            continue;
        }
        if let Some(op) = compile_point_op(f) {
            pending.push(op);
        } else {
            if !pending.is_empty() {
                apply_fused_point_ops(pm, std::mem::take(&mut pending));
            }
            apply_filter(pm, f, ctx)?;
        }
    }
    if !pending.is_empty() {
        apply_fused_point_ops(pm, pending);
    }
    Ok(())
}

pub(crate) fn apply_filter(
    pm: &mut Pixmap,
    filter: &Filter,
    ctx: FilterCtx<'_>,
) -> Result<(), String> {
    let base_dir = ctx.base_dir;
    if let Some(op) = compile_point_op(filter) {
        apply_fused_point_ops(pm, vec![op]);
        return Ok(());
    }
    match filter {
        Filter::Blur(radius) => {
            let radius = *radius;
            if radius > 0.1 {
                *pm = blur_pixmap_fast(pm, radius)?;
            }
        }
        Filter::Round(radius) => {
            let radius = *radius;
            let w = pm.width();
            let h = pm.height();
            let mut mask = Pixmap::new(w, h).ok_or("failed allocating round mask")?;
            if let Some(path) = rounded_rect_path(0.0, 0.0, w as f32, h as f32, radius) {
                let mut paint = Paint::default();
                paint.set_color(SkColor::WHITE);
                paint.anti_alias = true;
                mask.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
                let mp =
                    PixmapPaint { blend_mode: BlendMode::DestinationIn, ..PixmapPaint::default() };
                pm.draw_pixmap(0, 0, mask.as_ref(), &mp, Transform::identity(), None);
            }
        }
        Filter::Fade { dir, span, color } => {
            let (dir, span, color) = (*dir, *span, *color);
            let w = pm.width().max(1) as f32;
            let h = pm.height().max(1) as f32;
            let pw = pm.width() as usize;
            for (idx, p) in pm.pixels_mut().iter_mut().enumerate() {
                let xi = idx % pw;
                let yi = idx / pw;
                let x = xi as f32;
                let y = yi as f32;
                let edge_dist = match dir {
                    Direction::Bottom => (h - 1.0 - y) / h,
                    Direction::Top => y / h,
                    Direction::Right => (w - 1.0 - x) / w,
                    Direction::Left => x / w,
                };
                if edge_dist >= span {
                    continue;
                }
                let raw = (1.0 - edge_dist / span).clamp(0.0, 1.0);
                let t = raw * raw * (3.0 - 2.0 * raw);
                let d = ign_dither(xi as u32, yi as u32);
                match color {
                    None => {
                        let keep = 1.0 - t;
                        let a = (p.alpha() as f32 * keep + d).round().clamp(0.0, 255.0) as u8;
                        let r = (p.red() as f32 * keep + d).round().clamp(0.0, a as f32) as u8;
                        let g = (p.green() as f32 * keep + d).round().clamp(0.0, a as f32) as u8;
                        let b = (p.blue() as f32 * keep + d).round().clamp(0.0, a as f32) as u8;
                        if let Some(np) = PremultipliedColorU8::from_rgba(r, g, b, a) {
                            *p = np;
                        }
                    }
                    Some(c) => {
                        let src_a = t * (c.a as f32 / 255.0);
                        let inv_a = 1.0 - src_a;
                        let out_r = (c.r as f32 * src_a + p.red() as f32 * inv_a + d)
                            .round()
                            .clamp(0.0, 255.0) as u8;
                        let out_g = (c.g as f32 * src_a + p.green() as f32 * inv_a + d)
                            .round()
                            .clamp(0.0, 255.0) as u8;
                        let out_b = (c.b as f32 * src_a + p.blue() as f32 * inv_a + d)
                            .round()
                            .clamp(0.0, 255.0) as u8;
                        let out_a = (src_a * 255.0 + p.alpha() as f32 * inv_a)
                            .round()
                            .clamp(0.0, 255.0) as u8;
                        if let Some(np) = PremultipliedColorU8::from_rgba(
                            out_r.min(out_a),
                            out_g.min(out_a),
                            out_b.min(out_a),
                            out_a,
                        ) {
                            *p = np;
                        }
                    }
                }
            }
        }
        Filter::Grain(strength) => {
            // Luminance-weighted photographic film grain: peaks in midtones (4*L*(1-L), floor 0.15)
            // with triangular PDF noise so deep shadows stay velvety instead of dusty digital speckle.
            let strength = *strength;
            if strength > 0.0001 {
                let pw = pm.width();
                let amp = strength * 255.0;
                for (idx, p) in pm.pixels_mut().iter_mut().enumerate() {
                    let a = p.alpha();
                    if a == 0 {
                        continue;
                    }
                    let lum = if a == 255 {
                        (0.299 * p.red() as f32 + 0.587 * p.green() as f32 + 0.114 * p.blue() as f32)
                            * (1.0 / 255.0)
                    } else {
                        ((0.299 * p.red() as f32 + 0.587 * p.green() as f32 + 0.114 * p.blue() as f32)
                            / a as f32)
                            .clamp(0.0, 1.0)
                    };
                    let tone_w = (4.0 * lum * (1.0 - lum)).clamp(0.15, 1.0);

                    let x = idx as u32 % pw;
                    let y = idx as u32 / pw;
                    let mut h1 = x.wrapping_mul(374761393).wrapping_add(y.wrapping_mul(668265263));
                    h1 = (h1 ^ (h1 >> 13)).wrapping_mul(1274126177);
                    h1 ^= h1 >> 16;
                    // Split single 32-bit hash into two 16-bit uniform halves for fast triangular PDF [-1, 1]
                    let u1 = (h1 & 0xffff) as f32;
                    let u2 = (h1 >> 16) as f32;
                    let n = (u1 - u2) * (1.0 / 65535.0) * amp * tone_w * (a as f32 * (1.0 / 255.0));

                    let r = (p.red() as f32 + n).round().clamp(0.0, a as f32) as u8;
                    let g = (p.green() as f32 + n).round().clamp(0.0, a as f32) as u8;
                    let b = (p.blue() as f32 + n).round().clamp(0.0, a as f32) as u8;
                    if let Some(np) = PremultipliedColorU8::from_rgba(r, g, b, a) {
                        *p = np;
                    }
                }
            }
        }
        Filter::Vignette(strength) => {
            let strength = *strength;
            let w = pm.width().max(1) as f32;
            let h = pm.height().max(1) as f32;
            let pw = pm.width() as usize;
            let cx = w * 0.5;
            let cy = h * 0.5;
            let inv_cx = 1.0 / cx.max(1.0);
            let inv_cy = 1.0 / cy.max(1.0);
            for (idx, p) in pm.pixels_mut().iter_mut().enumerate() {
                let a = p.alpha();
                if a == 0 {
                    continue;
                }
                let xi = idx % pw;
                let yi = idx / pw;
                let nx = (xi as f32 - cx) * inv_cx;
                let ny = (yi as f32 - cy) * inv_cy;
                let dist = (nx * nx + ny * ny).sqrt();
                if dist <= 0.55 {
                    continue;
                }
                let raw = ((dist - 0.55) / 0.85).clamp(0.0, 1.0);
                let falloff = raw * raw * (3.0 - 2.0 * raw);
                let keep = (1.0 - falloff * strength).clamp(0.0, 1.0);
                let d = ign_dither(xi as u32, yi as u32);
                let r = (p.red() as f32 * keep + d).round().clamp(0.0, a as f32) as u8;
                let g = (p.green() as f32 * keep + d).round().clamp(0.0, a as f32) as u8;
                let b = (p.blue() as f32 * keep + d).round().clamp(0.0, a as f32) as u8;
                if let Some(np) = PremultipliedColorU8::from_rgba(r, g, b, a) {
                    *p = np;
                }
            }
        }
        Filter::Mask(shape) => {
            let shape = *shape;
            let w = pm.width();
            let h = pm.height();
            let mut mask = Pixmap::new(w, h).ok_or("failed allocating shape mask")?;
            let path = match shape {
                MaskShape::Circle => {
                    let s = w.min(h) as f32;
                    let ox = (w as f32 - s) * 0.5;
                    let oy = (h as f32 - s) * 0.5;
                    rounded_rect_path(ox, oy, s, s, s * 0.5)
                }
                MaskShape::Pill => {
                    let r = w.min(h) as f32 * 0.5;
                    rounded_rect_path(0.0, 0.0, w as f32, h as f32, r)
                }
                MaskShape::Arch => arch_path(w as f32, h as f32),
            };
            if let Some(path) = path {
                let mut paint = Paint::default();
                paint.set_color(SkColor::WHITE);
                paint.anti_alias = true;
                mask.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
                let mp =
                    PixmapPaint { blend_mode: BlendMode::DestinationIn, ..PixmapPaint::default() };
                pm.draw_pixmap(0, 0, mask.as_ref(), &mp, Transform::identity(), None);
            }
        }
        Filter::Frame { kind, bg } => {
            apply_device_frame(pm, *kind, *bg)?;
        }
        Filter::MaskImg { path, invert } => {
            let full = resolve_path(base_dir, path);
            let mimg = load_rgba_cached(&full).map_err(|e| format!("mask_img: {e}"))?;
            let resized =
                image::imageops::resize(mimg.as_ref(), pm.width(), pm.height(), FilterType::Triangle);
            let has_alpha_var = resized.pixels().any(|p| p[3] < 250);
            for (dst, mp) in pm.pixels_mut().iter_mut().zip(resized.pixels()) {
                let mut m = if has_alpha_var {
                    mp[3] as f32 / 255.0
                } else {
                    perceptual_luma_u8(mp[0], mp[1], mp[2])
                };
                if *invert {
                    m = 1.0 - m;
                }
                let a = (dst.alpha() as f32 * m).round().clamp(0.0, 255.0) as u8;
                let r = (dst.red() as f32 * m).round().min(a as f32) as u8;
                let g = (dst.green() as f32 * m).round().min(a as f32) as u8;
                let b = (dst.blue() as f32 * m).round().min(a as f32) as u8;
                if let Some(np) = PremultipliedColorU8::from_rgba(r, g, b, a) {
                    *dst = np;
                }
            }
        }
        Filter::MotionBlur { angle_deg, dist } => {
            if *dist > 0.5 {
                apply_motion_blur(pm, *angle_deg, *dist)?;
            }
        }
        Filter::Chromatic { dx, dy } => {
            apply_chromatic(pm, *dx, *dy)?;
        }
        Filter::Halftone { cell, angle_deg } => {
            apply_halftone(pm, *cell, *angle_deg);
        }
        Filter::ChromaKey { color, tolerance, feather } => {
            apply_chroma_key(pm, *color, *tolerance, *feather);
        }
        Filter::RimLight { color, dir, width, strength } => {
            apply_rim_light(pm, *color, *dir, *width, *strength)?;
        }
        Filter::FillImg { path, fit, canvas_align, focus } => {
            let full = resolve_path(base_dir, path);
            if *canvas_align {
                apply_fill_img_canvas(pm, &full, *focus, ctx)?;
            } else {
                let fill_pm = load_fitted_pixmap_cached(&full, pm.width(), pm.height(), *fit, *focus)
                    .map_err(|e| format!("fill_img: {e}"))?;
                let mp =
                    PixmapPaint { blend_mode: BlendMode::SourceIn, ..PixmapPaint::default() };
                pm.draw_pixmap(0, 0, fill_pm.as_ref().as_ref(), &mp, Transform::identity(), None);
            }
        }
        Filter::Sharpen(amount) if *amount > 0.01 => {
            apply_sharpen(pm, *amount);
        }
        _ => {}
    }
    Ok(())
}

/// 1:1 canvas-aligned image clipping (`fill_img("path", canvas[, focus])`):
/// reuses the cached full-bleed `Fit::Cover` canvas pixmap (pixel-identical to a background `img`)
/// and samples the exact canvas-space sub-region into the node's alpha silhouette (`SourceIn`).
fn apply_fill_img_canvas(
    pm: &mut Pixmap,
    full_path: &Path,
    focus: Focus,
    ctx: FilterCtx<'_>,
) -> Result<(), String> {
    let cw = ctx.canvas_w.max(1);
    let ch = ctx.canvas_h.max(1);
    let canvas_pm = load_fitted_pixmap_cached(full_path, cw, ch, Fit::Cover, focus)
        .map_err(|e| format!("fill_img: {e}"))?;
    let src_px = canvas_pm.pixels();
    let lw = pm.width() as usize;
    let lh = pm.height() as usize;
    let cw_i = cw as i32;
    let ch_i = ch as i32;
    let cw_u = cw as usize;
    let tf = ctx.screen_tf;

    let is_pure_translation = (tf.sx - 1.0).abs() < 1e-4
        && (tf.sy - 1.0).abs() < 1e-4
        && tf.kx.abs() < 1e-4
        && tf.ky.abs() < 1e-4;
    let ox = tf.tx.round() as i32;
    let oy = tf.ty.round() as i32;

    let dst_px = pm.pixels_mut();
    for y in 0..lh {
        let row_off = y * lw;
        for x in 0..lw {
            let dst = dst_px[row_off + x];
            let da = dst.alpha();
            if da == 0 {
                continue;
            }
            let (sx, sy) = if is_pure_translation {
                (ox + x as i32, oy + y as i32)
            } else {
                let mut pt = [Point::from_xy(x as f32 + 0.5, y as f32 + 0.5)];
                tf.map_points(&mut pt);
                (pt[0].x.floor() as i32, pt[0].y.floor() as i32)
            };
            if sx < 0 || sy < 0 || sx >= cw_i || sy >= ch_i {
                dst_px[row_off + x] = PremultipliedColorU8::TRANSPARENT;
                continue;
            }
            let src = src_px[(sy as usize) * cw_u + (sx as usize)];
            if da == 255 {
                dst_px[row_off + x] = src;
            } else {
                let af = da as f32 * (1.0 / 255.0);
                let out_a = (src.alpha() as f32 * af).round().clamp(0.0, 255.0) as u8;
                let out_r = (src.red() as f32 * af).round().clamp(0.0, out_a as f32) as u8;
                let out_g = (src.green() as f32 * af).round().clamp(0.0, out_a as f32) as u8;
                let out_b = (src.blue() as f32 * af).round().clamp(0.0, out_a as f32) as u8;
                dst_px[row_off + x] = PremultipliedColorU8::from_rgba(out_r, out_g, out_b, out_a)
                    .unwrap_or(PremultipliedColorU8::TRANSPARENT);
            }
        }
    }
    Ok(())
}

/// Premultiplied-alpha safe chromatic aberration: unpremultiplies each shifted channel
/// independently before recompositing with the combined silhouette alpha.
fn apply_chromatic(pm: &mut Pixmap, dx: f32, dy: f32) -> Result<(), String> {
    let w = pm.width() as i32;
    let h = pm.height() as i32;
    let src = pm.pixels().to_vec();
    let ox = dx.round() as i32;
    let oy = dy.round() as i32;

    for y in 0..h {
        let row_off = (y * w) as usize;
        for x in 0..w {
            let rx = (x + ox).clamp(0, w - 1);
            let ry = (y + oy).clamp(0, h - 1);
            let bx = (x - ox).clamp(0, w - 1);
            let by = (y - oy).clamp(0, h - 1);
            let pr = src[(ry * w + rx) as usize];
            let pg = src[row_off + x as usize];
            let pb = src[(by * w + bx) as usize];

            let ar = pr.alpha();
            let ag = pg.alpha();
            let ab = pb.alpha();
            let a = ag.max(ar).max(ab);
            if a == 0 {
                pm.pixels_mut()[row_off + x as usize] = PremultipliedColorU8::TRANSPARENT;
                continue;
            }
            if ar == 255 && ag == 255 && ab == 255 {
                if let Some(np) = PremultipliedColorU8::from_rgba(pr.red(), pg.green(), pb.blue(), 255) {
                    pm.pixels_mut()[row_off + x as usize] = np;
                }
            } else {
                let ur = if ar > 0 { pr.red() as f32 * (255.0 / ar as f32) } else { 0.0 };
                let ug = if ag > 0 { pg.green() as f32 * (255.0 / ag as f32) } else { 0.0 };
                let ub = if ab > 0 { pb.blue() as f32 * (255.0 / ab as f32) } else { 0.0 };
                let r = (ur * (ar as f32 / 255.0)).round().clamp(0.0, a as f32) as u8;
                let g = (ug * (ag as f32 / 255.0)).round().clamp(0.0, a as f32) as u8;
                let b = (ub * (ab as f32 / 255.0)).round().clamp(0.0, a as f32) as u8;
                if let Some(np) = PremultipliedColorU8::from_rgba(r, g, b, a) {
                    pm.pixels_mut()[row_off + x as usize] = np;
                }
            }
        }
    }
    Ok(())
}

fn apply_halftone(pm: &mut Pixmap, cell: f32, angle_deg: f32) {
    let w = pm.width() as usize;
    let rad = angle_deg.to_radians();
    let ca = rad.cos();
    let sa = rad.sin();
    let half = cell * 0.5;

    for (idx, p) in pm.pixels_mut().iter_mut().enumerate() {
        let a = p.alpha();
        if a == 0 {
            continue;
        }
        let x = (idx % w) as f32;
        let y = (idx / w) as f32;
        let rx = x * ca + y * sa;
        let ry = -x * sa + y * ca;
        let gx = ((rx.rem_euclid(cell)) - half).abs();
        let gy = ((ry.rem_euclid(cell)) - half).abs();
        let dist = (gx * gx + gy * gy).sqrt();

        let (ur, ug, ub) = if a == 255 {
            (p.red(), p.green(), p.blue())
        } else {
            let inv = 255.0 / a as f32;
            (
                (p.red() as f32 * inv).round().clamp(0.0, 255.0) as u8,
                (p.green() as f32 * inv).round().clamp(0.0, 255.0) as u8,
                (p.blue() as f32 * inv).round().clamp(0.0, 255.0) as u8,
            )
        };
        let lum = linear_luma_u8(ur, ug, ub);
        let dot_r = lum.sqrt() * cell * 0.58;
        let cov = (dot_r - dist + 0.75).clamp(0.0, 1.0);
        let mult = 0.22 + 0.78 * cov;

        let nr = (p.red() as f32 * mult).round().min(a as f32) as u8;
        let ng = (p.green() as f32 * mult).round().min(a as f32) as u8;
        let nb = (p.blue() as f32 * mult).round().min(a as f32) as u8;
        if let Some(np) = PremultipliedColorU8::from_rgba(nr, ng, nb, a) {
            *p = np;
        }
    }
}

fn apply_chroma_key(pm: &mut Pixmap, key: Color, tolerance: f32, feather: f32) {
    let kr = key.r as f32 / 255.0;
    let kg = key.g as f32 / 255.0;
    let kb = key.b as f32 / 255.0;
    let is_green_screen = kg > kr + 0.35 && kg > kb + 0.35;
    let is_blue_screen = kb > kr + 0.35 && kb > kg + 0.35;

    for p in pm.pixels_mut() {
        let a = p.alpha();
        if a == 0 {
            continue;
        }
        let inv = 1.0 / a as f32;
        let r = (p.red() as f32 * inv).clamp(0.0, 1.0);
        let mut g = (p.green() as f32 * inv).clamp(0.0, 1.0);
        let mut b = (p.blue() as f32 * inv).clamp(0.0, 1.0);

        let dist = ((r - kr).powi(2) + (g - kg).powi(2) + (b - kb).powi(2)).sqrt() / 1.73205;
        let mut keep = if dist <= tolerance {
            0.0
        } else if dist < tolerance + feather {
            let t = (dist - tolerance) / feather.max(0.001);
            t * t * (3.0 - 2.0 * t)
        } else {
            1.0
        };

        if is_green_screen {
            let g_excess = g - r.max(b);
            if g_excess > 0.14 && g > 0.22 {
                let k2 = (1.0 - ((g_excess - 0.14) / (feather + 0.12)).clamp(0.0, 1.0)).powf(1.4);
                keep = keep.min(k2);
            }
            if g > r.max(b) {
                let spill = g - r.max(b);
                let clamp_g = r.max(b) + spill * 0.15;
                g = g.min(clamp_g);
            }
        } else if is_blue_screen {
            let b_excess = b - r.max(g);
            if b_excess > 0.14 && b > 0.22 {
                let k2 = (1.0 - ((b_excess - 0.14) / (feather + 0.12)).clamp(0.0, 1.0)).powf(1.4);
                keep = keep.min(k2);
            }
            if b > r.max(g) {
                b = b.min(r.max(g) + (b - r.max(g)) * 0.15);
            }
        }

        let na = (a as f32 * keep).round().clamp(0.0, 255.0) as u8;
        let naf = na as f32 / 255.0;
        let nr = (r * 255.0 * naf).round().clamp(0.0, na as f32) as u8;
        let ng = (g * 255.0 * naf).round().clamp(0.0, na as f32) as u8;
        let nb = (b * 255.0 * naf).round().clamp(0.0, na as f32) as u8;
        if let Some(np) = PremultipliedColorU8::from_rgba(nr, ng, nb, na) {
            *p = np;
        }
    }
}

/// O(W*H) rim light using directional DP distance sweep (for Left/Right/Top/Bottom)
/// or exact 2-pass Felzenszwalb-Huttenlocher EDT (for omnidirectional rim).
fn apply_rim_light(
    pm: &mut Pixmap,
    color: Color,
    dir: Option<Direction>,
    width: f32,
    strength: f32,
) -> Result<(), String> {
    let w = pm.width() as usize;
    let h = pm.height() as usize;
    if w == 0 || h == 0 || width <= 0.1 {
        return Ok(());
    }
    let alpha_buf: Vec<u8> = pm.pixels().iter().map(|p| p.alpha()).collect();
    let n = w * h;
    let mut dist = vec![width + 1.0; n];

    match dir {
        None => {
            const INF: f32 = 1e9;
            // Pad by 1px transparent border so pixels on canvas edge have distance 1.0.
            let pw = w + 2;
            let ph = h + 2;
            let mut grid = vec![0.0f32; pw * ph];
            for y in 0..h {
                for x in 0..w {
                    if alpha_buf[y * w + x] >= 40 {
                        grid[(y + 1) * pw + (x + 1)] = INF;
                    }
                }
            }
            edt_2d(&mut grid, pw, ph);
            for y in 0..h {
                for x in 0..w {
                    dist[y * w + x] = grid[(y + 1) * pw + (x + 1)].sqrt();
                }
            }
        }
        Some(Direction::Left) => {
            let sq2 = std::f32::consts::SQRT_2;
            for x in 0..w {
                for y in 0..h {
                    let idx = y * w + x;
                    if alpha_buf[idx] < 40 {
                        dist[idx] = 0.0;
                    } else if x == 0 {
                        dist[idx] = 1.0;
                    } else {
                        let mut d = dist[y * w + (x - 1)] + 1.0;
                        if y > 0 {
                            d = d.min(dist[(y - 1) * w + (x - 1)] + sq2);
                        } else {
                            d = d.min(sq2);
                        }
                        if y + 1 < h {
                            d = d.min(dist[(y + 1) * w + (x - 1)] + sq2);
                        } else {
                            d = d.min(sq2);
                        }
                        dist[idx] = d;
                    }
                }
            }
        }
        Some(Direction::Right) => {
            let sq2 = std::f32::consts::SQRT_2;
            for x in (0..w).rev() {
                for y in 0..h {
                    let idx = y * w + x;
                    if alpha_buf[idx] < 40 {
                        dist[idx] = 0.0;
                    } else if x + 1 == w {
                        dist[idx] = 1.0;
                    } else {
                        let mut d = dist[y * w + (x + 1)] + 1.0;
                        if y > 0 {
                            d = d.min(dist[(y - 1) * w + (x + 1)] + sq2);
                        } else {
                            d = d.min(sq2);
                        }
                        if y + 1 < h {
                            d = d.min(dist[(y + 1) * w + (x + 1)] + sq2);
                        } else {
                            d = d.min(sq2);
                        }
                        dist[idx] = d;
                    }
                }
            }
        }
        Some(Direction::Top) => {
            let sq2 = std::f32::consts::SQRT_2;
            for y in 0..h {
                for x in 0..w {
                    let idx = y * w + x;
                    if alpha_buf[idx] < 40 {
                        dist[idx] = 0.0;
                    } else if y == 0 {
                        dist[idx] = 1.0;
                    } else {
                        let mut d = dist[(y - 1) * w + x] + 1.0;
                        if x > 0 {
                            d = d.min(dist[(y - 1) * w + (x - 1)] + sq2);
                        } else {
                            d = d.min(sq2);
                        }
                        if x + 1 < w {
                            d = d.min(dist[(y - 1) * w + (x + 1)] + sq2);
                        } else {
                            d = d.min(sq2);
                        }
                        dist[idx] = d;
                    }
                }
            }
        }
        Some(Direction::Bottom) => {
            let sq2 = std::f32::consts::SQRT_2;
            for y in (0..h).rev() {
                for x in 0..w {
                    let idx = y * w + x;
                    if alpha_buf[idx] < 40 {
                        dist[idx] = 0.0;
                    } else if y + 1 == h {
                        dist[idx] = 1.0;
                    } else {
                        let mut d = dist[(y + 1) * w + x] + 1.0;
                        if x > 0 {
                            d = d.min(dist[(y + 1) * w + (x - 1)] + sq2);
                        } else {
                            d = d.min(sq2);
                        }
                        if x + 1 < w {
                            d = d.min(dist[(y + 1) * w + (x + 1)] + sq2);
                        } else {
                            d = d.min(sq2);
                        }
                        dist[idx] = d;
                    }
                }
            }
        }
    }

    let cr = color.r as f32 / 255.0;
    let cg = color.g as f32 / 255.0;
    let cb = color.b as f32 / 255.0;
    let ca = (color.a as f32 / 255.0) * strength;
    let inv_w = 1.0 / width;
    let pixels = pm.pixels_mut();

    for idx in 0..n {
        let a = alpha_buf[idx];
        if a < 16 {
            continue;
        }
        let d = dist[idx];
        if d > width {
            continue;
        }
        let rim = (1.0 - d * inv_w).clamp(0.0, 1.0).powf(1.6) * ca;
        if rim <= 0.005 {
            continue;
        }
        let p = pixels[idx];
        let inv = 1.0 / a as f32;
        let dr = (p.red() as f32 * inv).clamp(0.0, 1.0);
        let dg = (p.green() as f32 * inv).clamp(0.0, 1.0);
        let db = (p.blue() as f32 * inv).clamp(0.0, 1.0);
        let sr = (1.0 - (1.0 - dr) * (1.0 - cr * rim)).clamp(0.0, 1.0);
        let sg = (1.0 - (1.0 - dg) * (1.0 - cg * rim)).clamp(0.0, 1.0);
        let sb = (1.0 - (1.0 - db) * (1.0 - cb * rim)).clamp(0.0, 1.0);
        let af = a as f32;
        let nr = dither_u8(sr * af, (idx % w) as u32, (idx / w) as u32).min(a);
        let ng = dither_u8(sg * af, (idx % w) as u32, (idx / w) as u32).min(a);
        let nb = dither_u8(sb * af, (idx % w) as u32, (idx / w) as u32).min(a);
        if let Some(np) = PremultipliedColorU8::from_rgba(nr, ng, nb, a) {
            pixels[idx] = np;
        }
    }
    Ok(())
}

/// Premultiplied-alpha safe unsharp mask: weights neighbor samples by alpha so transparent pixels
/// outside cutouts/glyphs (e.g. `fill_img` clipped text) never cause bright ringing halos.
fn apply_sharpen(pm: &mut Pixmap, amount: f32) {
    let w = pm.width() as usize;
    let h = pm.height() as usize;
    if w < 3 || h < 3 {
        return;
    }
    let src = pm.pixels().to_vec();
    let dst = pm.pixels_mut();
    for y in 1..(h - 1) {
        let row = y * w;
        for x in 1..(w - 1) {
            let idx = row + x;
            let c = src[idx];
            let a = c.alpha();
            if a == 0 {
                continue;
            }
            let up = src[idx - w];
            let dn = src[idx + w];
            let lf = src[idx - 1];
            let rt = src[idx + 1];

            // Fast path for fully opaque interior pixels
            if a == 255
                && up.alpha() == 255
                && dn.alpha() == 255
                && lf.alpha() == 255
                && rt.alpha() == 255
            {
                let br = (up.red() as f32 + dn.red() as f32 + lf.red() as f32 + rt.red() as f32) * 0.25;
                let bg = (up.green() as f32 + dn.green() as f32 + lf.green() as f32 + rt.green() as f32) * 0.25;
                let bb = (up.blue() as f32 + dn.blue() as f32 + lf.blue() as f32 + rt.blue() as f32) * 0.25;
                let nr = (c.red() as f32 + (c.red() as f32 - br) * amount).round().clamp(0.0, 255.0) as u8;
                let ng = (c.green() as f32 + (c.green() as f32 - bg) * amount).round().clamp(0.0, 255.0) as u8;
                let nb = (c.blue() as f32 + (c.blue() as f32 - bb) * amount).round().clamp(0.0, 255.0) as u8;
                if let Some(np) = PremultipliedColorU8::from_rgba(nr, ng, nb, 255) {
                    dst[idx] = np;
                }
                continue;
            }

            // Alpha-normalized neighbor average prevents transparent zero-RGB pixels from pulling
            // the local blur down and creating bright edge halos on cutouts/text silhouettes.
            let mut sum_a = 0.0f32;
            let mut sum_r = 0.0f32;
            let mut sum_g = 0.0f32;
            let mut sum_b = 0.0f32;
            for nb in [up, dn, lf, rt] {
                let na = nb.alpha() as f32;
                if na > 0.0 {
                    sum_a += na;
                    sum_r += nb.red() as f32;
                    sum_g += nb.green() as f32;
                    sum_b += nb.blue() as f32;
                }
            }
            if sum_a <= 1.0 {
                continue;
            }
            let inv_a = 255.0 / a as f32;
            let cr = c.red() as f32 * inv_a;
            let cg = c.green() as f32 * inv_a;
            let cb = c.blue() as f32 * inv_a;
            let inv_sa = 255.0 / sum_a;
            let br = sum_r * inv_sa;
            let bg = sum_g * inv_sa;
            let bb = sum_b * inv_sa;
            // Taper sharpen slightly on very faint fringe pixels
            let edge_scale = (sum_a / (4.0 * 255.0)).clamp(0.0, 1.0);
            let amt = amount * edge_scale;
            let af = a as f32 / 255.0;
            let nr = ((cr + (cr - br) * amt).clamp(0.0, 255.0) * af)
                .round()
                .clamp(0.0, a as f32) as u8;
            let ng = ((cg + (cg - bg) * amt).clamp(0.0, 255.0) * af)
                .round()
                .clamp(0.0, a as f32) as u8;
            let nb = ((cb + (cb - bb) * amt).clamp(0.0, 255.0) * af)
                .round()
                .clamp(0.0, a as f32) as u8;
            if let Some(np) = PremultipliedColorU8::from_rgba(nr, ng, nb, a) {
                dst[idx] = np;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edt_2d_computes_exact_squared_euclidean_distance() {
        const INF: f32 = 1e9;
        let w = 9;
        let h = 9;
        let mut grid = vec![INF; w * h];
        grid[4 * w + 4] = 0.0;
        edt_2d(&mut grid, w, h);
        for y in 0..h {
            for x in 0..w {
                let dx = x as f32 - 4.0;
                let dy = y as f32 - 4.0;
                let expected = dx * dx + dy * dy;
                assert!(
                    (grid[y * w + x] - expected).abs() < 1e-4,
                    "edt mismatch at ({x},{y}): got {}, expected {expected}",
                    grid[y * w + x]
                );
            }
        }
    }

    #[test]
    fn sharpen_preserves_transparent_cutout_edges_without_bright_halo() {
        let mut pm = Pixmap::new(16, 16).unwrap();
        let px = pm.pixels_mut();
        // Solid mid-gray 6x6 square centered on transparent backdrop
        for y in 5..11 {
            for x in 5..11 {
                px[y * 16 + x] = PremultipliedColorU8::from_rgba(120, 120, 120, 255).unwrap();
            }
        }
        apply_sharpen(&mut pm, 1.0);
        // Edge pixel of uniform gray square must stay 120 (old premul bug spiked it to 180!)
        let edge = pm.pixels()[5 * 16 + 5];
        assert!(
            (edge.red() as i16 - 120).abs() <= 2,
            "cutout edge ringed to {} instead of 120",
            edge.red()
        );
    }

    #[test]
    fn fill_img_canvas_matches_full_bleed_background_pixels_1_to_1() {
        use crate::{execute_dsl_pixmap, FontCtx, RunOptions};
        use image::{Rgba, RgbaImage};

        // Write a deterministic non-square gradient test PNG so cover crop + focus=bottom is nontrivial.
        let tmp = std::env::temp_dir().join(format!(
            "picta_test_fill_img_canvas_{}.png",
            std::process::id()
        ));
        let mut src = RgbaImage::new(240, 180);
        for (x, y, p) in src.enumerate_pixels_mut() {
            *p = Rgba([
                ((x * 255) / 239) as u8,
                ((y * 255) / 179) as u8,
                (((x + y) * 255) / 418) as u8,
                255,
            ]);
        }
        src.save(&tmp).unwrap();
        let path_str = tmp.to_string_lossy().replace('\\', "/");

        let mut fc = FontCtx::new();
        // 1) Reference: full-bleed 200x100 background with fit=cover focus=bottom
        let ref_dsl = format!(
            "canvas 200x100 #000000\n  img \"{path_str}\" fit=cover focus=bottom\n"
        );
        let (_, ref_pm) =
            execute_dsl_pixmap(&ref_dsl, Path::new("."), &mut fc, RunOptions::default()).unwrap();

        // 2) Child rect at (x=60, y=25, w=50, h=40) clipped with fill_img(..., canvas, bottom)
        let clipped_dsl = format!(
            "canvas 200x100 #000000\n  rect @top-left margin=25,60 w=50 h=40 bg=#ffffff decorative | fill_img(\"{path_str}\", canvas, bottom)\n"
        );
        let (_, clipped_pm) =
            execute_dsl_pixmap(&clipped_dsl, Path::new("."), &mut fc, RunOptions::default())
                .unwrap();

        let w = ref_pm.width() as usize;
        for y in 25..65 {
            for x in 60..110 {
                let expected = ref_pm.pixels()[y * w + x];
                let actual = clipped_pm.pixels()[y * w + x];
                assert_eq!(
                    actual, expected,
                    "pixel mismatch at ({x},{y}): got {actual:?}, expected {expected:?}"
                );
            }
        }
        // Outside the rect must remain canvas black
        let outside = clipped_pm.pixels()[10 * w + 10];
        assert_eq!((outside.red(), outside.green(), outside.blue()), (0, 0, 0));

        // 3) Pipe filter after fill_img(..., canvas, bottom) must brighten the clipped pixels
        let graded_dsl = format!(
            "canvas 200x100 #000000\n  rect @top-left margin=25,60 w=50 h=40 bg=#ffffff decorative | fill_img(\"{path_str}\", canvas, bottom) | exposure(0.8)\n"
        );
        let (_, graded_pm) =
            execute_dsl_pixmap(&graded_dsl, Path::new("."), &mut fc, RunOptions::default())
                .unwrap();
        let ref_mid = ref_pm.pixels()[45 * w + 85];
        let graded_mid = graded_pm.pixels()[45 * w + 85];
        assert!(
            graded_mid.red() > ref_mid.red(),
            "expected exposure(0.8) after fill_img(canvas) to brighten pixel: {} vs {}",
            graded_mid.red(),
            ref_mid.red()
        );

        let _ = std::fs::remove_file(&tmp);
    }
}
