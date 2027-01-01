//! Pure-Rust photographic darkroom, OkLab/Linear-f32 color science, Fast Guided Filter,
//! `.cube` 3D LUT interpolation, projective mockup warping, parametric local masks,
//! and deterministic tone analysis. Zero external dependencies beyond Picta's existing crates.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::OnceLock;

use image::{imageops::FilterType, RgbaImage};
use rayon::prelude::*;
use serde::Serialize;
use tiny_skia::{Pixmap, PremultipliedColorU8};

const PAR_MIN_PIXELS: usize = 65_536;
const PAR_CHUNK: usize = 8_192;

#[inline]
fn par_for_each_pixels(rgba: &mut [[f32; 4]], f: impl Fn(&mut [f32; 4]) + Sync) {
    if rgba.len() >= PAR_MIN_PIXELS {
        rgba.par_chunks_mut(PAR_CHUNK).for_each(|chunk| {
            for px in chunk {
                f(px);
            }
        });
    } else {
        for px in rgba {
            f(px);
        }
    }
}

#[inline]
fn srgb_to_linear_table() -> &'static [f32; 4096] {
    static LUT: OnceLock<[f32; 4096]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = [0.0f32; 4096];
        for (i, slot) in t.iter_mut().enumerate() {
            let x = i as f32 / 4095.0;
            *slot = if x <= 0.04045 { x / 12.92 } else { ((x + 0.055) / 1.055).powf(2.4) };
        }
        t
    })
}

#[inline]
fn linear_to_srgb_table() -> &'static [f32; 4096] {
    static LUT: OnceLock<[f32; 4096]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = [0.0f32; 4096];
        for (i, slot) in t.iter_mut().enumerate() {
            let x = i as f32 / 4095.0;
            *slot = if x <= 0.0031308 { x * 12.92 } else { 1.055 * x.powf(1.0 / 2.4) - 0.055 };
        }
        t
    })
}

#[inline]
fn srgb_to_linear_lut(table: &[f32; 4096], u: f32) -> f32 {
    let f = u.clamp(0.0, 1.0) * 4095.0;
    let i = f as usize;
    if i >= 4095 {
        table[4095]
    } else {
        table[i] + (table[i + 1] - table[i]) * (f - i as f32)
    }
}

#[inline]
fn linear_to_srgb_lut(table: &[f32; 4096], l: f32) -> f32 {
    let cl = l.clamp(0.0, 1.0);
    if cl <= 0.0031308 {
        return cl * 12.92;
    }
    let f = cl * 4095.0;
    let i = f as usize;
    if i >= 4095 {
        table[4095]
    } else {
        table[i] + (table[i + 1] - table[i]) * (f - i as f32)
    }
}

/// Fast, vectorizable positive cube root (< 1e-6 relative error after 2 Newton iterations).
#[inline]
fn fast_cbrt(x: f32) -> f32 {
    if x <= 1e-30 {
        return 0.0;
    }
    let mut y = f32::from_bits(x.to_bits() / 3 + 0x2a51_7d47);
    y = (2.0 * y + x / (y * y)) * (1.0 / 3.0);
    y = (2.0 * y + x / (y * y)) * (1.0 / 3.0);
    y
}

use crate::dsl::{Color, CurveChannel, Filter, LookKind};
use crate::layout::resolve_path;

// ============================================================================
// 1. Linear-f32 Image Buffer & Exact sRGB / OkLab / OkLCh Color Kernel
// ============================================================================

#[derive(Clone)]
pub struct LinearImage {
    pub w: u32,
    pub h: u32,
    /// Unpremultiplied linear RGB (`>= 0.0`, unclamped for highlight headroom) + straight alpha `[0..1]`.
    pub rgba: Vec<[f32; 4]>,
}

#[inline]
pub fn srgb_to_linear(u: f32) -> f32 {
    srgb_to_linear_lut(srgb_to_linear_table(), u)
}

#[inline]
pub fn linear_to_srgb(l: f32) -> f32 {
    linear_to_srgb_lut(linear_to_srgb_table(), l)
}

#[inline]
fn srgb_u8_to_linear_lut() -> &'static [f32; 256] {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut lut = [0.0f32; 256];
        let mut i = 0;
        while i < 256 {
            lut[i] = srgb_to_linear(i as f32 / 255.0);
            i += 1;
        }
        lut
    })
}

#[inline]
pub fn linear_luma(r: f32, g: f32, b: f32) -> f32 {
    (0.2126 * r + 0.7152 * g + 0.0722 * b).max(0.0)
}

#[inline]
pub fn srgb_luma(r: f32, g: f32, b: f32) -> f32 {
    (0.2126 * r + 0.7152 * g + 0.0722 * b).clamp(0.0, 1.0)
}

#[inline]
pub fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    if (edge1 - edge0).abs() < 1e-6 {
        return if x >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Björn Ottosson linear sRGB -> OkLab (uses fast vectorizable cube root).
#[inline]
pub fn linear_to_oklab(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).max(0.0);
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).max(0.0);
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).max(0.0);
    let l_ = fast_cbrt(l);
    let m_ = fast_cbrt(m);
    let s_ = fast_cbrt(s);
    (
        0.2104542553 * l_ + 0.7936177850 * m_ - 0.0040720468 * s_,
        1.9779984951 * l_ - 2.4285922050 * m_ + 0.4505937099 * s_,
        0.0259040371 * l_ + 0.7827717662 * m_ - 0.8086757660 * s_,
    )
}

/// Björn Ottosson OkLab -> linear sRGB.
#[inline]
pub fn oklab_to_linear(big_l: f32, a: f32, b: f32) -> (f32, f32, f32) {
    let l_ = big_l + 0.3963377774 * a + 0.2158037573 * b;
    let m_ = big_l - 0.1055613458 * a - 0.0638541728 * b;
    let s_ = big_l - 0.0894841775 * a - 1.2914855480 * b;
    let l = l_ * l_ * l_;
    let m = m_ * m_ * m_;
    let s = s_ * s_ * s_;
    (
        (4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s).max(0.0),
        (-1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s).max(0.0),
        (-0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s).max(0.0),
    )
}

#[inline]
pub fn oklab_to_oklch(l: f32, a: f32, b: f32) -> (f32, f32, f32) {
    let c = (a * a + b * b).sqrt();
    let mut h = b.atan2(a).to_degrees();
    if h < 0.0 {
        h += 360.0;
    }
    (l, c, h)
}

#[inline]
pub fn oklch_to_oklab(l: f32, c: f32, h_deg: f32) -> (f32, f32, f32) {
    let rad = h_deg.to_radians();
    (l, c * rad.cos(), c * rad.sin())
}

impl LinearImage {
    pub fn from_pixmap(pm: &Pixmap) -> Self {
        let lut = srgb_u8_to_linear_lut();
        let s2l = srgb_to_linear_table();
        let w = pm.width();
        let h = pm.height();
        let src = pm.pixels();
        let mut rgba = vec![[0.0f32; 4]; src.len()];
        let convert = |dst: &mut [f32; 4], p: PremultipliedColorU8| {
            let a_u8 = p.alpha();
            if a_u8 == 0 {
                *dst = [0.0, 0.0, 0.0, 0.0];
            } else if a_u8 == 255 {
                *dst = [lut[p.red() as usize], lut[p.green() as usize], lut[p.blue() as usize], 1.0];
            } else {
                let af = a_u8 as f32 / 255.0;
                let inv = 1.0 / af;
                let sr = (p.red() as f32 / 255.0 * inv).clamp(0.0, 1.0);
                let sg = (p.green() as f32 / 255.0 * inv).clamp(0.0, 1.0);
                let sb = (p.blue() as f32 / 255.0 * inv).clamp(0.0, 1.0);
                *dst = [
                    srgb_to_linear_lut(s2l, sr),
                    srgb_to_linear_lut(s2l, sg),
                    srgb_to_linear_lut(s2l, sb),
                    af,
                ];
            }
        };
        if src.len() >= PAR_MIN_PIXELS {
            rgba.par_chunks_mut(PAR_CHUNK)
                .zip(src.par_chunks(PAR_CHUNK))
                .for_each(|(dc, sc)| {
                    for (d, &p) in dc.iter_mut().zip(sc.iter()) {
                        convert(d, p);
                    }
                });
        } else {
            for (d, &p) in rgba.iter_mut().zip(src.iter()) {
                convert(d, p);
            }
        }
        Self { w, h, rgba }
    }

    pub fn write_to_pixmap(&self, pm: &mut Pixmap) {
        debug_assert_eq!(self.w, pm.width());
        debug_assert_eq!(self.h, pm.height());
        let l2s = linear_to_srgb_table();
        let dst_all = pm.pixels_mut();
        let write_px = |dst: &mut PremultipliedColorU8, px: &[f32; 4]| {
            let a = px[3].clamp(0.0, 1.0);
            let a_u8 = (a * 255.0).round() as u8;
            if a_u8 == 0 {
                *dst = PremultipliedColorU8::TRANSPARENT;
                return;
            }
            let sr = linear_to_srgb_lut(l2s, px[0]);
            let sg = linear_to_srgb_lut(l2s, px[1]);
            let sb = linear_to_srgb_lut(l2s, px[2]);
            let scale = a * 255.0;
            let r = (sr * scale).round().clamp(0.0, a_u8 as f32) as u8;
            let g = (sg * scale).round().clamp(0.0, a_u8 as f32) as u8;
            let b = (sb * scale).round().clamp(0.0, a_u8 as f32) as u8;
            if let Some(np) = PremultipliedColorU8::from_rgba(r, g, b, a_u8) {
                *dst = np;
            }
        };
        if dst_all.len() >= PAR_MIN_PIXELS {
            dst_all
                .par_chunks_mut(PAR_CHUNK)
                .zip(self.rgba.par_chunks(PAR_CHUNK))
                .for_each(|(dc, sc)| {
                    for (d, px) in dc.iter_mut().zip(sc.iter()) {
                        write_px(d, px);
                    }
                });
        } else {
            for (d, px) in dst_all.iter_mut().zip(self.rgba.iter()) {
                write_px(d, px);
            }
        }
    }
}

/// True if this filter runs inside the fused Linear-f32 darkroom pass.
pub fn is_darkroom_filter(f: &Filter) -> bool {
    matches!(
        f,
        Filter::Exposure(_)
            | Filter::Highlights(_)
            | Filter::Shadows(_)
            | Filter::Whites(_)
            | Filter::Blacks(_)
            | Filter::WhiteBalance { .. }
            | Filter::Curve { .. }
            | Filter::Hsl { .. }
            | Filter::SplitTone { .. }
            | Filter::Clarity(_)
            | Filter::Dehaze(_)
            | Filter::Denoise { .. }
            | Filter::Lut { .. }
            | Filter::Look { .. }
            | Filter::ColorMatch { .. }
            | Filter::AutoTone(_)
            | Filter::Contrast(_)
            | Filter::Saturate(_)
            | Filter::Warmth(_)
            | Filter::Vibrance(_)
            | Filter::Levels { .. }
            | Filter::Grayscale
            | Filter::Dim(_)
            | Filter::Tint(_, _)
            | Filter::Opacity(_)
            | Filter::Duotone(_, _)
            | Filter::GradientMap(_)
            | Filter::Vignette(_)
            | Filter::Grain(_)
            | Filter::Sharpen(_)
    )
}

/// True if this filter is a parametric/image local mask (acts as blend mask on `adjust`, alpha mask on nodes).
pub fn is_local_mask_filter(f: &Filter) -> bool {
    matches!(
        f,
        Filter::MaskRadial { .. }
            | Filter::MaskLinear { .. }
            | Filter::MaskLuma { .. }
            | Filter::MaskSkin { .. }
    )
}

/// Filters bypassed during Studio Before/After comparison so "Before" shows ungraded photo+layout.
pub fn is_studio_compare_strip_filter(f: &Filter) -> bool {
    is_darkroom_filter(f) || matches!(f, Filter::Lens { .. })
}

// ============================================================================
// 2. Shared Primitive: Fast Guided Filter (O(N) box filter + smart subsampling)
// ============================================================================

#[inline]
fn box_mean_1d_row(src: &[f32], dst: &mut [f32], r: usize, inv_k: f64) {
    let n = src.len();
    let mut sum = src[0] as f64 * (r as f64 + 1.0);
    for x in 1..=r {
        sum += src[x.min(n - 1)] as f64;
    }
    dst[0] = (sum * inv_k) as f32;
    for x in 1..n {
        let add_x = (x + r).min(n - 1);
        let sub_x = x.saturating_sub(r + 1);
        sum += src[add_x] as f64 - src[sub_x] as f64;
        dst[x] = (sum * inv_k) as f32;
    }
}

/// Exact O(N) separable sliding-window box mean with clamp-to-edge boundaries (parallelized on large planes).
fn box_mean(src: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    if w == 0 || h == 0 || r == 0 {
        return src.to_vec();
    }
    let n = w * h;
    let inv_k = 1.0 / (2 * r + 1) as f64;
    let mut tmp = vec![0.0f32; n];

    if n >= PAR_MIN_PIXELS {
        // Horizontal pass (row-parallel)
        tmp.par_chunks_mut(w)
            .zip(src.par_chunks(w))
            .for_each(|(dst_row, src_row)| box_mean_1d_row(src_row, dst_row, r, inv_k));

        // Vertical pass via parallel transpose -> contiguous 1D box mean -> parallel transpose back
        // (100% safe Rust, avoids column-stride L1 cache misses on 2K/4K images).
        let mut trans = vec![0.0f32; n];
        trans.par_chunks_mut(h).enumerate().for_each(|(x, col)| {
            for y in 0..h {
                col[y] = tmp[y * w + x];
            }
        });
        let mut trans_out = vec![0.0f32; n];
        trans_out
            .par_chunks_mut(h)
            .zip(trans.par_chunks(h))
            .for_each(|(dst_col, src_col)| box_mean_1d_row(src_col, dst_col, r, inv_k));
        let mut out = vec![0.0f32; n];
        out.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
            for x in 0..w {
                row[x] = trans_out[x * h + y];
            }
        });
        return out;
    }

    // Small plane: lightweight sequential path (zero thread/transpose overhead).
    for (dst_row, src_row) in tmp.chunks_mut(w).zip(src.chunks(w)) {
        box_mean_1d_row(src_row, dst_row, r, inv_k);
    }
    let mut out = vec![0.0f32; n];
    for x in 0..w {
        let mut sum = tmp[x] as f64 * (r as f64 + 1.0);
        for y in 1..=r {
            sum += tmp[y.min(h - 1) * w + x] as f64;
        }
        out[x] = (sum * inv_k) as f32;
        for y in 1..h {
            let add_y = (y + r).min(h - 1);
            let sub_y = y.saturating_sub(r + 1);
            sum += tmp[add_y * w + x] as f64 - tmp[sub_y * w + x] as f64;
            out[y * w + x] = (sum * inv_k) as f32;
        }
    }
    out
}

/// Kovesi 3-pass separable box blur approximating a Gaussian with std-dev `sigma` in O(N) time.
pub(crate) fn gaussian_blur_plane(src: &[f32], w: usize, h: usize, sigma: f32) -> Vec<f32> {
    if w == 0 || h == 0 || sigma <= 0.1 {
        return src.to_vec();
    }
    let w_ideal = (4.0 * sigma * sigma + 1.0).sqrt();
    let mut wl = w_ideal.floor() as usize;
    if wl % 2 == 0 {
        wl = wl.saturating_sub(1);
    }
    wl = wl.max(1);
    let wu = wl + 2;
    let wl_f = wl as f32;
    let m_ideal = (12.0 * sigma * sigma - 3.0 * wl_f * wl_f - 12.0 * wl_f - 9.0) / (-4.0 * wl_f - 4.0);
    let m = m_ideal.round().clamp(0.0, 3.0) as usize;
    let mut cur = src.to_vec();
    for pass in 0..3 {
        let r = ((if pass < m { wl } else { wu }) - 1) / 2;
        if r > 0 {
            cur = box_mean(&cur, w, h, r);
        }
    }
    cur
}

/// Fast O(N) Gaussian blur directly on a premultiplied `Pixmap` (avoids RGBA unpremultiply fringes).
pub(crate) fn blur_pixmap_fast(pm: &Pixmap, sigma: f32) -> Result<Pixmap, String> {
    let w = pm.width() as usize;
    let h = pm.height() as usize;
    let n = w * h;
    let mut ch = [vec![0.0f32; n], vec![0.0f32; n], vec![0.0f32; n], vec![0.0f32; n]];
    for (i, p) in pm.pixels().iter().enumerate() {
        ch[0][i] = p.red() as f32;
        ch[1][i] = p.green() as f32;
        ch[2][i] = p.blue() as f32;
        ch[3][i] = p.alpha() as f32;
    }
    if n >= 16_384 {
        ch.par_iter_mut().for_each(|plane| {
            *plane = gaussian_blur_plane(plane, w, h, sigma);
        });
    } else {
        for plane in &mut ch {
            *plane = gaussian_blur_plane(plane, w, h, sigma);
        }
    }
    let mut out = Pixmap::new(pm.width(), pm.height()).ok_or("failed allocating blurred pixmap")?;
    if n >= PAR_MIN_PIXELS {
        let (r_ch, g_ch, b_ch, a_ch) = (&ch[0], &ch[1], &ch[2], &ch[3]);
        out.pixels_mut()
            .par_chunks_mut(PAR_CHUNK)
            .enumerate()
            .for_each(|(ci, chunk)| {
                let base = ci * PAR_CHUNK;
                for (j, dst) in chunk.iter_mut().enumerate() {
                    let i = base + j;
                    let a = a_ch[i].round().clamp(0.0, 255.0) as u8;
                    let r = r_ch[i].round().clamp(0.0, a as f32) as u8;
                    let g = g_ch[i].round().clamp(0.0, a as f32) as u8;
                    let b = b_ch[i].round().clamp(0.0, a as f32) as u8;
                    *dst = PremultipliedColorU8::from_rgba(r, g, b, a)
                        .unwrap_or(PremultipliedColorU8::TRANSPARENT);
                }
            });
    } else {
        for (i, dst) in out.pixels_mut().iter_mut().enumerate() {
            let a = ch[3][i].round().clamp(0.0, 255.0) as u8;
            let r = ch[0][i].round().clamp(0.0, a as f32) as u8;
            let g = ch[1][i].round().clamp(0.0, a as f32) as u8;
            let b = ch[2][i].round().clamp(0.0, a as f32) as u8;
            *dst = PremultipliedColorU8::from_rgba(r, g, b, a).unwrap_or(PremultipliedColorU8::TRANSPARENT);
        }
    }
    Ok(out)
}

fn downsample_plane(src: &[f32], w: usize, h: usize, sw: usize, sh: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; sw * sh];
    let sx = w as f32 / sw as f32;
    let sy = h as f32 / sh as f32;
    let fill_row = |y: usize, row: &mut [f32]| {
        let fy = ((y as f32 + 0.5) * sy - 0.5).clamp(0.0, (h - 1) as f32);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(h - 1);
        let wy = fy - y0 as f32;
        for (x, slot) in row.iter_mut().enumerate() {
            let fx = ((x as f32 + 0.5) * sx - 0.5).clamp(0.0, (w - 1) as f32);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(w - 1);
            let wx = fx - x0 as f32;
            let v00 = src[y0 * w + x0];
            let v10 = src[y0 * w + x1];
            let v01 = src[y1 * w + x0];
            let v11 = src[y1 * w + x1];
            let top = v00 + (v10 - v00) * wx;
            let bot = v01 + (v11 - v01) * wx;
            *slot = top + (bot - top) * wy;
        }
    };
    if sw * sh >= PAR_MIN_PIXELS && sw > 0 {
        out.par_chunks_mut(sw).enumerate().for_each(|(y, row)| fill_row(y, row));
    } else if sw > 0 {
        for (y, row) in out.chunks_mut(sw).enumerate() {
            fill_row(y, row);
        }
    }
    out
}

fn guided_ab(guide: &[f32], src: &[f32], w: usize, h: usize, r: usize, eps: f32) -> (Vec<f32>, Vec<f32>) {
    let n = w * h;
    let mean_i = box_mean(guide, w, h, r);
    let mean_p = box_mean(src, w, h, r);
    let mut ii = vec![0.0f32; n];
    let mut ip = vec![0.0f32; n];
    for k in 0..n {
        ii[k] = guide[k] * guide[k];
        ip[k] = guide[k] * src[k];
    }
    let mean_ii = box_mean(&ii, w, h, r);
    let mean_ip = box_mean(&ip, w, h, r);
    let mut a = vec![0.0f32; n];
    let mut b = vec![0.0f32; n];
    for k in 0..n {
        let var_i = (mean_ii[k] - mean_i[k] * mean_i[k]).max(0.0);
        let cov_ip = mean_ip[k] - mean_i[k] * mean_p[k];
        let ak = cov_ip / (var_i + eps);
        a[k] = ak;
        b[k] = mean_p[k] - ak * mean_i[k];
    }
    let mean_a = box_mean(&a, w, h, r);
    let mean_b = box_mean(&b, w, h, r);
    (mean_a, mean_b)
}

/// He & Sun Fast Guided Filter: edge-preserving O(N) smoothing with automatic subsampling on large canvases.
pub fn guided_filter_gray(guide: &[f32], src: &[f32], w: usize, h: usize, radius: usize, eps: f32) -> Vec<f32> {
    if w == 0 || h == 0 || radius == 0 {
        return src.to_vec();
    }
    let max_d = w.max(h);
    let sub = if max_d >= 900 && radius >= 8 {
        4
    } else if max_d > 500 && radius >= 6 {
        2
    } else {
        1
    };
    let (mean_a, mean_b) = if sub > 1 {
        let sw = (w / sub).max(8);
        let sh = (h / sub).max(8);
        let sg = downsample_plane(guide, w, h, sw, sh);
        let sp = downsample_plane(src, w, h, sw, sh);
        let (sa, sb) = guided_ab(&sg, &sp, sw, sh, (radius / sub).max(1), eps);
        (downsample_plane(&sa, sw, sh, w, h), downsample_plane(&sb, sw, sh, w, h))
    } else {
        guided_ab(guide, src, w, h, radius, eps)
    };
    let mut out = vec![0.0f32; w * h];
    for k in 0..(w * h) {
        out[k] = mean_a[k] * guide[k] + mean_b[k];
    }
    out
}

/// Separable sliding-window minimum filter (O(N) using monotonic deque) for Dark Channel Prior.
fn box_min(src: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    if w == 0 || h == 0 || r == 0 {
        return src.to_vec();
    }
    let mut tmp = vec![0.0f32; w * h];
    let mut dq: VecDeque<usize> = VecDeque::with_capacity(2 * r + 2);
    // Horizontal min
    for y in 0..h {
        let row = y * w;
        dq.clear();
        let mut pushed = 0usize;
        for x in 0..w {
            let right = (x + r).min(w - 1);
            while pushed <= right {
                let v = src[row + pushed];
                while let Some(&back) = dq.back() {
                    if src[row + back] >= v {
                        dq.pop_back();
                    } else {
                        break;
                    }
                }
                dq.push_back(pushed);
                pushed += 1;
            }
            let left = x.saturating_sub(r);
            while let Some(&front) = dq.front() {
                if front < left {
                    dq.pop_front();
                } else {
                    break;
                }
            }
            tmp[row + x] = src[row + *dq.front().unwrap()];
        }
    }
    // Vertical min
    let mut out = vec![0.0f32; w * h];
    for x in 0..w {
        dq.clear();
        let mut pushed = 0usize;
        for y in 0..h {
            let bot = (y + r).min(h - 1);
            while pushed <= bot {
                let v = tmp[pushed * w + x];
                while let Some(&back) = dq.back() {
                    if tmp[back * w + x] >= v {
                        dq.pop_back();
                    } else {
                        break;
                    }
                }
                dq.push_back(pushed);
                pushed += 1;
            }
            let top = y.saturating_sub(r);
            while let Some(&front) = dq.front() {
                if front < top {
                    dq.pop_front();
                } else {
                    break;
                }
            }
            out[y * w + x] = tmp[*dq.front().unwrap() * w + x];
        }
    }
    out
}

// ============================================================================
// 3. Fused Darkroom Filter Execution (runs inside LinearImage)
// ============================================================================

pub fn apply_darkroom_filter(
    img: &mut LinearImage,
    filter: &Filter,
    base_dir: &Path,
) -> Result<(), String> {
    match filter {
        Filter::Exposure(ev) => apply_exposure(img, *ev),
        Filter::Highlights(amt) => apply_highlights_shadows(img, *amt, 0.0),
        Filter::Shadows(amt) => apply_highlights_shadows(img, 0.0, *amt),
        Filter::Whites(amt) => apply_whites_blacks(img, *amt, 0.0),
        Filter::Blacks(amt) => apply_whites_blacks(img, 0.0, *amt),
        Filter::WhiteBalance { temp, tint } => apply_wb(img, *temp, *tint),
        Filter::Curve { channel, points } => apply_curve(img, *channel, points),
        Filter::Hsl { center_deg, dh, ds, dl } => apply_hsl(img, *center_deg, *dh, *ds, *dl),
        Filter::SplitTone { shadow, highlight, balance, strength } => {
            apply_split_tone(img, *shadow, *highlight, *balance, *strength)
        }
        Filter::Clarity(amt) => apply_clarity(img, *amt),
        Filter::Dehaze(amt) => apply_dehaze(img, *amt),
        Filter::Denoise { strength, luma } => apply_denoise(img, *strength, *luma),
        Filter::Lut { path, strength } => apply_lut(img, path, *strength, base_dir)?,
        Filter::Look { kind, strength } => apply_look(img, *kind, *strength),
        Filter::ColorMatch { path, strength } => apply_color_match(img, path, *strength, base_dir)?,
        Filter::AutoTone(strength) => apply_auto_tone(img, *strength),
        // Backward-compatible v0.6 filters upgraded to f32 precision inside the fused pass:
        Filter::Contrast(f) => apply_contrast_f32(img, *f),
        Filter::Saturate(f) => apply_saturate_f32(img, *f),
        Filter::Warmth(w) => apply_warmth_f32(img, *w),
        Filter::Vibrance(v) => apply_vibrance_f32(img, *v),
        Filter::Levels { in_black, gamma, in_white, out_black, out_white } => {
            apply_levels_f32(img, *in_black, *gamma, *in_white, *out_black, *out_white)
        }
        Filter::Grayscale => apply_grayscale_f32(img),
        Filter::Dim(f) => apply_dim_f32(img, *f),
        Filter::Tint(c, f) => apply_tint_f32(img, *c, *f),
        Filter::Opacity(f) => {
            for px in &mut img.rgba {
                px[3] = (px[3] * *f).clamp(0.0, 1.0);
            }
        }
        Filter::Duotone(dark, light) => apply_duotone_f32(img, *dark, *light),
        Filter::GradientMap(cols) => apply_gradient_map_f32(img, cols),
        Filter::Vignette(s) => apply_vignette_f32(img, *s),
        Filter::Grain(s) => apply_grain_f32(img, *s),
        Filter::Sharpen(a) => apply_sharpen_f32(img, *a),
        _ => {}
    }
    Ok(())
}

fn apply_exposure(img: &mut LinearImage, ev: f32) {
    if ev.abs() < 1e-4 {
        return;
    }
    let gain = 2.0f32.powf(ev);
    let soft_rolloff = ev > 0.0;
    par_for_each_pixels(&mut img.rgba, |px| {
        if px[3] <= 0.0 {
            return;
        }
        for c in 0..3 {
            let mut v = px[c] * gain;
            // Filmic highlight shoulder prevents harsh digital clipping on positive EV boosts.
            if soft_rolloff && v > 0.85 {
                let excess = v - 0.85;
                v = 0.85 + 0.15 * (excess / (excess + 0.15));
            }
            px[c] = v.max(0.0);
        }
    });
}

pub fn apply_highlights_shadows_pair(img: &mut LinearImage, highlights: f32, shadows: f32) {
    apply_highlights_shadows(img, highlights, shadows);
}

fn apply_highlights_shadows(img: &mut LinearImage, highlights: f32, shadows: f32) {
    if highlights.abs() < 1e-4 && shadows.abs() < 1e-4 {
        return;
    }
    let w = img.w as usize;
    let h = img.h as usize;
    let n = w * h;
    let l2s = linear_to_srgb_table();
    let mut l_srgb = vec![0.0f32; n];
    if n >= PAR_MIN_PIXELS {
        l_srgb
            .par_chunks_mut(PAR_CHUNK)
            .zip(img.rgba.par_chunks(PAR_CHUNK))
            .for_each(|(lc, pc)| {
                for (l, px) in lc.iter_mut().zip(pc.iter()) {
                    *l = linear_to_srgb_lut(l2s, linear_luma(px[0], px[1], px[2]));
                }
            });
    } else {
        for (l, px) in l_srgb.iter_mut().zip(img.rgba.iter()) {
            *l = linear_to_srgb_lut(l2s, linear_luma(px[0], px[1], px[2]));
        }
    }
    let radius = ((w.min(h) as f32 * 0.04).round() as usize).clamp(4, 48);
    let base = guided_filter_gray(&l_srgb, &l_srgb, w, h, radius, 0.02);

    let apply_px = |px: &mut [f32; 4], b_raw: f32| {
        if px[3] <= 0.0 {
            return;
        }
        let b = b_raw.clamp(0.0, 1.0);
        let mut ev_shift = 0.0f32;
        if highlights.abs() >= 1e-4 {
            let w_hi = smoothstep(0.45, 0.95, b);
            ev_shift += highlights * 1.25 * w_hi;
        }
        if shadows.abs() >= 1e-4 {
            // Keep deep black point anchored so lifting shadows never washes out blacks.
            let w_sh = (1.0 - smoothstep(0.06, 0.55, b)) * smoothstep(0.0, 0.04, b.max(0.008));
            ev_shift += shadows * 1.4 * w_sh;
        }
        if ev_shift.abs() > 1e-5 {
            let gain = 2.0f32.powf(ev_shift);
            for c in 0..3 {
                let mut v = px[c] * gain;
                if ev_shift > 0.0 && v > 0.9 {
                    let ex = v - 0.9;
                    v = 0.9 + 0.1 * (ex / (ex + 0.1));
                }
                px[c] = v.max(0.0);
            }
        }
    };
    if n >= PAR_MIN_PIXELS {
        img.rgba
            .par_chunks_mut(PAR_CHUNK)
            .zip(base.par_chunks(PAR_CHUNK))
            .for_each(|(pc, bc)| {
                for (px, &b) in pc.iter_mut().zip(bc.iter()) {
                    apply_px(px, b);
                }
            });
    } else {
        for (px, &b) in img.rgba.iter_mut().zip(base.iter()) {
            apply_px(px, b);
        }
    }
}

fn apply_whites_blacks(img: &mut LinearImage, whites: f32, blacks: f32) {
    if whites.abs() < 1e-4 && blacks.abs() < 1e-4 {
        return;
    }
    for px in &mut img.rgba {
        if px[3] <= 0.0 {
            continue;
        }
        let l_lin = linear_luma(px[0], px[1], px[2]);
        let l_s = linear_to_srgb(l_lin);
        let mut delta = 0.0f32;
        if whites.abs() >= 1e-4 {
            delta += whites * 0.22 * smoothstep(0.55, 0.98, l_s);
        }
        if blacks.abs() >= 1e-4 {
            delta += blacks * 0.20 * (1.0 - smoothstep(0.02, 0.42, l_s));
        }
        let target_s = (l_s + delta).clamp(0.0, 1.0);
        let target_lin = srgb_to_linear(target_s);
        if l_lin > 1e-5 {
            let ratio = (target_lin / l_lin).clamp(0.0, 6.0);
            px[0] *= ratio;
            px[1] *= ratio;
            px[2] *= ratio;
        } else if target_lin > 0.0 {
            px[0] = target_lin;
            px[1] = target_lin;
            px[2] = target_lin;
        }
    }
}

fn apply_wb(img: &mut LinearImage, temp: f32, tint: f32) {
    if temp.abs() < 1e-4 && tint.abs() < 1e-4 {
        return;
    }
    par_for_each_pixels(&mut img.rgba, |px| {
        if px[3] <= 0.0 {
            return;
        }
        let (l, a, b) = linear_to_oklab(px[0], px[1], px[2]);
        let w = smoothstep(0.0, 0.12, l) * (1.0 - smoothstep(0.88, 1.0, l));
        let na = a + tint * 0.065 * w;
        let nb = b + temp * 0.075 * w;
        let (nr, ng, nb_lin) = oklab_to_linear(l, na, nb);
        px[0] = nr;
        px[1] = ng;
        px[2] = nb_lin;
    });
}

fn apply_hsl(img: &mut LinearImage, center_deg: f32, dh: f32, ds: f32, dl: f32) {
    apply_hsl_multi(img, &[(center_deg, dh, ds, dl)]);
}

/// Fused multi-band OkLCh HSL adjustment (runs one OkLab/OkLCh round-trip instead of N).
fn apply_hsl_multi(img: &mut LinearImage, bands: &[(f32, f32, f32, f32)]) {
    if bands.iter().all(|&(_, dh, ds, dl)| dh.abs() < 1e-3 && ds.abs() < 1e-4 && dl.abs() < 1e-4) {
        return;
    }
    let half_w = 42.0f32;
    par_for_each_pixels(&mut img.rgba, |px| {
        if px[3] <= 0.0 {
            return;
        }
        let (l0, a0, b0) = linear_to_oklab(px[0], px[1], px[2]);
        let (mut l, mut c, mut h) = oklab_to_oklch(l0, a0, b0);
        if c < 0.008 {
            return;
        }
        let chroma_w = smoothstep(0.008, 0.038, c);
        let mut touched = false;
        for &(center_deg, dh, ds, dl) in bands {
            let diff = ((h - center_deg + 540.0) % 360.0 - 180.0).abs();
            if diff >= half_w {
                continue;
            }
            let ang_w = 0.5 * (1.0 + (std::f32::consts::PI * diff / half_w).cos());
            let w = ang_w * chroma_w;
            h = (h + dh * w + 360.0) % 360.0;
            c = (c * (1.0 + ds * w)).clamp(0.0, 0.42);
            l = (l + dl * 0.18 * w).clamp(0.0, 1.0);
            touched = true;
        }
        if touched {
            let (ol, oa, ob) = oklch_to_oklab(l, c, h);
            let (nr, ng, nb) = oklab_to_linear(ol, oa, ob);
            px[0] = nr;
            px[1] = ng;
            px[2] = nb;
        }
    });
}

fn split_tone_ab(shadow: Color, highlight: Color) -> ((f32, f32), (f32, f32)) {
    let (_, sa, sb) = linear_to_oklab(
        srgb_to_linear(shadow.r as f32 / 255.0),
        srgb_to_linear(shadow.g as f32 / 255.0),
        srgb_to_linear(shadow.b as f32 / 255.0),
    );
    let (_, ha, hb) = linear_to_oklab(
        srgb_to_linear(highlight.r as f32 / 255.0),
        srgb_to_linear(highlight.g as f32 / 255.0),
        srgb_to_linear(highlight.b as f32 / 255.0),
    );
    let norm = |a: f32, b: f32| -> (f32, f32) {
        let c = (a * a + b * b).sqrt();
        if c < 1e-4 { (0.0, 0.0) } else { let target = c.min(0.14); (a / c * target, b / c * target) }
    };
    (norm(sa, sb), norm(ha, hb))
}

/// Fused single-OkLab-trip pass combining optional white-balance, multi-band HSL, and split-tone.
fn apply_oklab_fused(
    img: &mut LinearImage,
    wb: Option<(f32, f32)>,
    hsl_bands: &[(f32, f32, f32, f32)],
    split: Option<(Color, Color, f32, f32)>,
) {
    let split_params = split.and_then(|(sh, hi, bal, str_)| {
        if str_ <= 1e-4 {
            None
        } else {
            let ((sa, sb), (ha, hb)) = split_tone_ab(sh, hi);
            let pivot = (0.5 - bal * 0.25).clamp(0.2, 0.8);
            Some((sa, sb, ha, hb, pivot, str_ * 0.65))
        }
    });
    let half_w = 42.0f32;
    par_for_each_pixels(&mut img.rgba, |px| {
        if px[3] <= 0.0 {
            return;
        }
        let (mut l, mut a, mut b) = linear_to_oklab(px[0], px[1], px[2]);
        if let Some((temp, tint)) = wb {
            let w = smoothstep(0.0, 0.12, l) * (1.0 - smoothstep(0.88, 1.0, l));
            a += tint * 0.065 * w;
            b += temp * 0.075 * w;
        }
        if !hsl_bands.is_empty() {
            let (mut lh, mut c, mut h) = oklab_to_oklch(l, a, b);
            if c >= 0.008 {
                let chroma_w = smoothstep(0.008, 0.038, c);
                let mut touched = false;
                for &(center_deg, dh, ds, dl) in hsl_bands {
                    let diff = ((h - center_deg + 540.0) % 360.0 - 180.0).abs();
                    if diff >= half_w {
                        continue;
                    }
                    let ang_w = 0.5 * (1.0 + (std::f32::consts::PI * diff / half_w).cos());
                    let w = ang_w * chroma_w;
                    h = (h + dh * w + 360.0) % 360.0;
                    c = (c * (1.0 + ds * w)).clamp(0.0, 0.42);
                    lh = (lh + dl * 0.18 * w).clamp(0.0, 1.0);
                    touched = true;
                }
                if touched {
                    let (ol, oa, ob) = oklch_to_oklab(lh, c, h);
                    l = ol;
                    a = oa;
                    b = ob;
                }
            }
        }
        if let Some((sa, sb, ha, hb, pivot, scale)) = split_params {
            let ws = (1.0 - smoothstep(0.06, (pivot + 0.22).min(0.95), l)) * smoothstep(0.0, 0.07, l);
            let wh = smoothstep((pivot - 0.22).max(0.05), 0.92, l) * (1.0 - smoothstep(0.94, 1.0, l));
            a += (sa * ws + ha * wh) * scale;
            b += (sb * ws + hb * wh) * scale;
        }
        let (nr, ng, nb_lin) = oklab_to_linear(l, a, b);
        px[0] = nr;
        px[1] = ng;
        px[2] = nb_lin;
    });
}

fn apply_split_tone(img: &mut LinearImage, shadow: Color, highlight: Color, balance: f32, strength: f32) {
    if strength <= 1e-4 {
        return;
    }
    let ((sa, sb), (ha, hb)) = split_tone_ab(shadow, highlight);
    let pivot = (0.5 - balance * 0.25).clamp(0.2, 0.8);
    let scale = strength * 0.65;

    par_for_each_pixels(&mut img.rgba, |px| {
        if px[3] <= 0.0 {
            return;
        }
        let (l, a, b) = linear_to_oklab(px[0], px[1], px[2]);
        let ws = (1.0 - smoothstep(0.06, (pivot + 0.22).min(0.95), l)) * smoothstep(0.0, 0.07, l);
        let wh = smoothstep((pivot - 0.22).max(0.05), 0.92, l) * (1.0 - smoothstep(0.94, 1.0, l));
        let na = a + (sa * ws + ha * wh) * scale;
        let nb = b + (sb * ws + hb * wh) * scale;
        let (nr, ng, nb_lin) = oklab_to_linear(l, na, nb);
        px[0] = nr;
        px[1] = ng;
        px[2] = nb_lin;
    });
}

/// Fritsch-Carlson monotone cubic Hermite spline LUT (1024 entries in sRGB `[0, 1]`).
fn build_monotone_curve_lut(raw_pts: &[(f32, f32)]) -> [f32; 1024] {
    let mut pts: Vec<(f32, f32)> = raw_pts
        .iter()
        .map(|&(x, y)| (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)))
        .collect();
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    pts.dedup_by(|a, b| (a.0 - b.0).abs() < 1e-4);
    if pts.is_empty() {
        pts = vec![(0.0, 0.0), (1.0, 1.0)];
    } else {
        if pts[0].0 > 0.0 {
            pts.insert(0, (0.0, pts[0].1));
        }
        if pts.last().unwrap().0 < 1.0 {
            let last_y = pts.last().unwrap().1;
            pts.push((1.0, last_y));
        }
    }
    let n = pts.len();
    let mut d = vec![0.0f32; n - 1];
    let mut h = vec![0.0f32; n - 1];
    for i in 0..(n - 1) {
        h[i] = (pts[i + 1].0 - pts[i].0).max(1e-5);
        d[i] = (pts[i + 1].1 - pts[i].1) / h[i];
    }
    let mut m = vec![0.0f32; n];
    m[0] = d[0];
    m[n - 1] = d[n - 2];
    for i in 1..(n - 1) {
        if d[i - 1] * d[i] <= 0.0 {
            m[i] = 0.0;
        } else {
            m[i] = 0.5 * (d[i - 1] + d[i]);
        }
    }
    // Enforce monotonicity (Fritsch-Carlson alpha/beta clamping)
    for i in 0..(n - 1) {
        if d[i].abs() < 1e-6 {
            m[i] = 0.0;
            m[i + 1] = 0.0;
        } else {
            let a = m[i] / d[i];
            let b = m[i + 1] / d[i];
            let sq = a * a + b * b;
            if sq > 9.0 {
                let t = 3.0 / sq.sqrt();
                m[i] = t * a * d[i];
                m[i + 1] = t * b * d[i];
            }
        }
    }
    let mut lut = [0.0f32; 1024];
    let mut seg = 0usize;
    for (idx, slot) in lut.iter_mut().enumerate() {
        let x = idx as f32 / 1023.0;
        while seg + 1 < n - 1 && x > pts[seg + 1].0 {
            seg += 1;
        }
        let t = ((x - pts[seg].0) / h[seg]).clamp(0.0, 1.0);
        let t2 = t * t;
        let t3 = t2 * t;
        let h00 = 2.0 * t3 - 3.0 * t2 + 1.0;
        let h10 = t3 - 2.0 * t2 + t;
        let h01 = -2.0 * t3 + 3.0 * t2;
        let h11 = t3 - t2;
        let y = h00 * pts[seg].1 + h10 * h[seg] * m[seg] + h01 * pts[seg + 1].1 + h11 * h[seg] * m[seg + 1];
        *slot = y.clamp(0.0, 1.0);
    }
    lut
}

fn eval_curve_lut(lut: &[f32; 1024], u: f32) -> f32 {
    let f = u.clamp(0.0, 1.0) * 1023.0;
    let i0 = f.floor() as usize;
    let i1 = (i0 + 1).min(1023);
    let t = f - i0 as f32;
    lut[i0] + (lut[i1] - lut[i0]) * t
}

fn apply_curve(img: &mut LinearImage, channel: CurveChannel, points: &[(f32, f32)]) {
    if points.len() < 2 {
        return;
    }
    let lut = build_monotone_curve_lut(points);
    let l2s = linear_to_srgb_table();
    let s2l = srgb_to_linear_table();
    par_for_each_pixels(&mut img.rgba, |px| {
        if px[3] <= 0.0 {
            return;
        }
        match channel {
            CurveChannel::Rgb => {
                for c in 0..3 {
                    px[c] = srgb_to_linear_lut(s2l, eval_curve_lut(&lut, linear_to_srgb_lut(l2s, px[c])));
                }
            }
            CurveChannel::R => px[0] = srgb_to_linear_lut(s2l, eval_curve_lut(&lut, linear_to_srgb_lut(l2s, px[0]))),
            CurveChannel::G => px[1] = srgb_to_linear_lut(s2l, eval_curve_lut(&lut, linear_to_srgb_lut(l2s, px[1]))),
            CurveChannel::B => px[2] = srgb_to_linear_lut(s2l, eval_curve_lut(&lut, linear_to_srgb_lut(l2s, px[2]))),
        }
    });
}

fn apply_clarity(img: &mut LinearImage, amt: f32) {
    if amt.abs() < 1e-4 {
        return;
    }
    let w = img.w as usize;
    let h = img.h as usize;
    let n = w * h;
    let l2s = linear_to_srgb_table();
    let s2l = srgb_to_linear_table();
    let mut l_s = vec![0.0f32; n];
    if n >= PAR_MIN_PIXELS {
        l_s.par_chunks_mut(PAR_CHUNK)
            .zip(img.rgba.par_chunks(PAR_CHUNK))
            .for_each(|(lc, pc)| {
                for (l, px) in lc.iter_mut().zip(pc.iter()) {
                    *l = linear_to_srgb_lut(l2s, linear_luma(px[0], px[1], px[2]));
                }
            });
    } else {
        for (l, px) in l_s.iter_mut().zip(img.rgba.iter()) {
            *l = linear_to_srgb_lut(l2s, linear_luma(px[0], px[1], px[2]));
        }
    }
    let r = ((w.min(h) as f32 * 0.025).round() as usize).clamp(3, 32);
    let base = guided_filter_gray(&l_s, &l_s, w, h, r, 0.015);

    let apply_px = |px: &mut [f32; 4], l: f32, b: f32| {
        if px[3] <= 0.0 {
            return;
        }
        let mid_w = (4.0 * l * (1.0 - l)).clamp(0.0, 1.0);
        let detail = l - b;
        let target_s = (l + amt * 0.85 * detail * mid_w).clamp(0.0, 1.0);
        let old_lin = linear_luma(px[0], px[1], px[2]);
        let new_lin = srgb_to_linear_lut(s2l, target_s);
        if old_lin > 1e-5 {
            let ratio = (new_lin / old_lin).clamp(0.2, 4.0);
            px[0] *= ratio;
            px[1] *= ratio;
            px[2] *= ratio;
        }
    };
    if n >= PAR_MIN_PIXELS {
        img.rgba
            .par_chunks_mut(PAR_CHUNK)
            .zip(l_s.par_chunks(PAR_CHUNK))
            .zip(base.par_chunks(PAR_CHUNK))
            .for_each(|((pc, lc), bc)| {
                for ((px, &l), &b) in pc.iter_mut().zip(lc.iter()).zip(bc.iter()) {
                    apply_px(px, l, b);
                }
            });
    } else {
        for ((px, &l), &b) in img.rgba.iter_mut().zip(l_s.iter()).zip(base.iter()) {
            apply_px(px, l, b);
        }
    }
}

fn apply_dehaze(img: &mut LinearImage, amt: f32) {
    if amt.abs() < 1e-4 {
        return;
    }
    let w = img.w as usize;
    let h = img.h as usize;
    let n = w * h;
    let l2s = linear_to_srgb_table();
    let s2l = srgb_to_linear_table();

    // Compute dark channel & guided transmission on subsampled grid (4x-16x faster, identical visual smoothness).
    let max_d = w.max(h);
    let sub = if max_d >= 900 { 4 } else if max_d >= 450 { 2 } else { 1 };
    let sw = (w / sub).max(8).min(w);
    let sh = (h / sub).max(8).min(h);
    let sn = sw * sh;
    let mut s_rgb = vec![[0.0f32; 3]; sn];
    let mut s_min = vec![0.0f32; sn];
    let mut s_luma = vec![0.0f32; sn];
    let mut s_alpha = vec![0.0f32; sn];
    for sy in 0..sh {
        let y = ((sy * h) / sh).min(h - 1);
        for sx in 0..sw {
            let x = ((sx * w) / sw).min(w - 1);
            let px = img.rgba[y * w + x];
            let sr = linear_to_srgb_lut(l2s, px[0]);
            let sg = linear_to_srgb_lut(l2s, px[1]);
            let sb = linear_to_srgb_lut(l2s, px[2]);
            let idx = sy * sw + sx;
            s_rgb[idx] = [sr, sg, sb];
            s_min[idx] = sr.min(sg).min(sb);
            s_luma[idx] = srgb_luma(sr, sg, sb);
            s_alpha[idx] = px[3];
        }
    }

    let r_dc = ((w.min(h) / 80).clamp(3, 15) / sub).max(1);
    let dc = box_min(&s_min, sw, sh, r_dc);

    // Estimate atmospheric light A from top 0.1% brightest dark-channel pixels (O(N) 256-bin histogram).
    let mut hist = [0usize; 256];
    for &v in &dc {
        hist[(v.clamp(0.0, 1.0) * 255.0) as usize] += 1;
    }
    let target_top = ((sn as f32 * 0.001).ceil() as usize).max(1);
    let mut acc = 0usize;
    let mut thresh_bin = 255usize;
    for bin in (0..256).rev() {
        acc += hist[bin];
        thresh_bin = bin;
        if acc >= target_top {
            break;
        }
    }
    let thresh = thresh_bin as f32 / 255.0;
    let mut air = [0.0f64; 3];
    let mut count = 0usize;
    for i in 0..sn {
        if dc[i] >= thresh && s_alpha[i] > 0.5 {
            air[0] += s_rgb[i][0] as f64;
            air[1] += s_rgb[i][1] as f64;
            air[2] += s_rgb[i][2] as f64;
            count += 1;
        }
    }
    let a_col = if count > 0 {
        [
            (air[0] / count as f64).clamp(0.55, 0.98) as f32,
            (air[1] / count as f64).clamp(0.55, 0.98) as f32,
            (air[2] / count as f64).clamp(0.55, 0.98) as f32,
        ]
    } else {
        [0.85, 0.85, 0.85]
    };

    let mut norm_min = vec![0.0f32; sn];
    for i in 0..sn {
        norm_min[i] = (s_rgb[i][0] / a_col[0])
            .min(s_rgb[i][1] / a_col[1])
            .min(s_rgb[i][2] / a_col[2]);
    }
    let norm_dc = box_min(&norm_min, sw, sh, r_dc);
    let mut t_raw = vec![0.0f32; sn];
    for i in 0..sn {
        t_raw[i] = (1.0 - 0.85 * norm_dc[i]).clamp(0.15, 1.0);
    }
    let r_gf = ((w.min(h) / 30).clamp(8, 32) / sub).max(2);
    let (sa, sb) = guided_ab(&s_luma, &t_raw, sw, sh, r_gf, 0.001);
    let (mean_a, mean_b) = if sub > 1 {
        (downsample_plane(&sa, sw, sh, w, h), downsample_plane(&sb, sw, sh, w, h))
    } else {
        (sa, sb)
    };

    let apply_px = |px: &mut [f32; 4], ma: f32, mb: f32| {
        if px[3] <= 0.0 {
            return;
        }
        let sr = linear_to_srgb_lut(l2s, px[0]);
        let sg = linear_to_srgb_lut(l2s, px[1]);
        let sb = linear_to_srgb_lut(l2s, px[2]);
        let luma = srgb_luma(sr, sg, sb);
        let t = (ma * luma + mb).clamp(0.18, 1.0);
        let orig = [sr, sg, sb];
        for c in 0..3 {
            let out_s = if amt > 0.0 {
                let recovered = ((orig[c] - a_col[c]) / t + a_col[c]).clamp(0.0, 1.0);
                orig[c] + amt * (recovered - orig[c])
            } else {
                let veiled = orig[c] * (1.0 + amt * 0.45) + a_col[c] * (-amt * 0.45);
                veiled.clamp(0.0, 1.0)
            };
            px[c] = srgb_to_linear_lut(s2l, out_s);
        }
    };
    if n >= PAR_MIN_PIXELS {
        img.rgba
            .par_chunks_mut(PAR_CHUNK)
            .zip(mean_a.par_chunks(PAR_CHUNK))
            .zip(mean_b.par_chunks(PAR_CHUNK))
            .for_each(|((pc, ac), bc)| {
                for ((px, &ma), &mb) in pc.iter_mut().zip(ac.iter()).zip(bc.iter()) {
                    apply_px(px, ma, mb);
                }
            });
    } else {
        for ((px, &ma), &mb) in img.rgba.iter_mut().zip(mean_a.iter()).zip(mean_b.iter()) {
            apply_px(px, ma, mb);
        }
    }
}

fn apply_denoise(img: &mut LinearImage, strength: f32, luma_amt: f32) {
    if strength <= 1e-4 && luma_amt <= 1e-4 {
        return;
    }
    let w = img.w as usize;
    let h = img.h as usize;
    let n = w * h;
    let mut y_ch = vec![0.0f32; n];
    let mut cb_ch = vec![0.0f32; n];
    let mut cr_ch = vec![0.0f32; n];
    for (i, px) in img.rgba.iter().enumerate() {
        let r = linear_to_srgb(px[0]);
        let g = linear_to_srgb(px[1]);
        let b = linear_to_srgb(px[2]);
        let y = 0.299 * r + 0.587 * g + 0.114 * b;
        y_ch[i] = y;
        cb_ch[i] = (b - y) * 0.564 + 0.5;
        cr_ch[i] = (r - y) * 0.713 + 0.5;
    }

    let r_c = (4.0 + strength * 6.0).round() as usize;
    let eps_c = 0.002 + strength * strength * 0.045;
    let cb_f = if strength > 1e-4 {
        guided_filter_gray(&y_ch, &cb_ch, w, h, r_c, eps_c)
    } else {
        cb_ch.clone()
    };
    let cr_f = if strength > 1e-4 {
        guided_filter_gray(&y_ch, &cr_ch, w, h, r_c, eps_c)
    } else {
        cr_ch.clone()
    };
    let y_f = if luma_amt > 1e-4 {
        let eps_y = 0.0004 + luma_amt * luma_amt * 0.014;
        guided_filter_gray(&y_ch, &y_ch, w, h, 3, eps_y)
    } else {
        y_ch.clone()
    };

    for i in 0..n {
        if img.rgba[i][3] <= 0.0 {
            continue;
        }
        let y = y_ch[i] + (y_f[i] - y_ch[i]) * luma_amt.clamp(0.0, 1.0);
        let cb = cb_ch[i] + (cb_f[i] - cb_ch[i]) * strength.clamp(0.0, 1.0) - 0.5;
        let cr = cr_ch[i] + (cr_f[i] - cr_ch[i]) * strength.clamp(0.0, 1.0) - 0.5;
        let r = (y + 1.403 * cr).clamp(0.0, 1.0);
        let g = (y - 0.344 * cb - 0.714 * cr).clamp(0.0, 1.0);
        let b = (y + 1.773 * cb).clamp(0.0, 1.0);
        img.rgba[i][0] = srgb_to_linear(r);
        img.rgba[i][1] = srgb_to_linear(g);
        img.rgba[i][2] = srgb_to_linear(b);
    }
}

// ============================================================================
// 4. `.cube` 1D / 3D LUT Parser & Tetrahedral Interpolation
// ============================================================================

enum CubeLut {
    Lut1D { size: usize, domain_min: [f32; 3], domain_max: [f32; 3], table: Vec<[f32; 3]> },
    Lut3D { size: usize, domain_min: [f32; 3], domain_max: [f32; 3], table: Vec<[f32; 3]> },
}

fn parse_cube_lut(src: &str) -> Result<CubeLut, String> {
    let mut size_1d = None;
    let mut size_3d = None;
    let mut domain_min = [0.0f32; 3];
    let mut domain_max = [1.0f32; 3];
    let mut table: Vec<[f32; 3]> = Vec::new();

    for raw in src.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(first) = parts.next() else { continue };
        match first {
            "TITLE" => {}
            "LUT_1D_SIZE" => {
                let s: usize = parts
                    .next()
                    .ok_or("LUT_1D_SIZE missing value")?
                    .parse()
                    .map_err(|_| "invalid LUT_1D_SIZE")?;
                size_1d = Some(s);
            }
            "LUT_3D_SIZE" => {
                let s: usize = parts
                    .next()
                    .ok_or("LUT_3D_SIZE missing value")?
                    .parse()
                    .map_err(|_| "invalid LUT_3D_SIZE")?;
                size_3d = Some(s);
            }
            "DOMAIN_MIN" => {
                let vals: Vec<f32> = parts.filter_map(|p| p.parse().ok()).collect();
                if vals.len() == 3 {
                    domain_min = [vals[0], vals[1], vals[2]];
                }
            }
            "DOMAIN_MAX" => {
                let vals: Vec<f32> = parts.filter_map(|p| p.parse().ok()).collect();
                if vals.len() == 3 {
                    domain_max = [vals[0], vals[1], vals[2]];
                }
            }
            _ => {
                if let (Ok(r), Some(Ok(g)), Some(Ok(b))) = (
                    first.parse::<f32>(),
                    parts.next().map(|s| s.parse::<f32>()),
                    parts.next().map(|s| s.parse::<f32>()),
                ) {
                    table.push([r, g, b]);
                }
            }
        }
    }

    if let Some(s) = size_3d {
        let expected = s * s * s;
        if s < 2 || table.len() < expected {
            return Err(format!("3D LUT size {s} expects {expected} entries, got {}", table.len()));
        }
        table.truncate(expected);
        Ok(CubeLut::Lut3D { size: s, domain_min, domain_max, table })
    } else if let Some(s) = size_1d {
        if s < 2 || table.len() < s {
            return Err(format!("1D LUT size {s} expects {s} entries, got {}", table.len()));
        }
        table.truncate(s);
        Ok(CubeLut::Lut1D { size: s, domain_min, domain_max, table })
    } else {
        Err("cube file missing LUT_1D_SIZE or LUT_3D_SIZE".into())
    }
}

impl CubeLut {
    fn sample(&self, r: f32, g: f32, b: f32) -> [f32; 3] {
        match self {
            CubeLut::Lut1D { size, domain_min, domain_max, table } => {
                let max_i = (*size - 1) as f32;
                let mut out = [0.0f32; 3];
                let inp = [r, g, b];
                for c in 0..3 {
                    let t = ((inp[c] - domain_min[c]) / (domain_max[c] - domain_min[c]).max(1e-5))
                        .clamp(0.0, 1.0)
                        * max_i;
                    let i0 = t.floor() as usize;
                    let i1 = (i0 + 1).min(*size - 1);
                    let f = t - i0 as f32;
                    out[c] = table[i0][c] + (table[i1][c] - table[i0][c]) * f;
                }
                out
            }
            CubeLut::Lut3D { size, domain_min, domain_max, table } => {
                let s = *size;
                let max_i = (s - 1) as f32;
                let rx = ((r - domain_min[0]) / (domain_max[0] - domain_min[0]).max(1e-5)).clamp(0.0, 1.0) * max_i;
                let gy = ((g - domain_min[1]) / (domain_max[1] - domain_min[1]).max(1e-5)).clamp(0.0, 1.0) * max_i;
                let bz = ((b - domain_min[2]) / (domain_max[2] - domain_min[2]).max(1e-5)).clamp(0.0, 1.0) * max_i;

                let r0 = rx.floor() as usize;
                let g0 = gy.floor() as usize;
                let b0 = bz.floor() as usize;
                let r1 = (r0 + 1).min(s - 1);
                let g1 = (g0 + 1).min(s - 1);
                let b1 = (b0 + 1).min(s - 1);
                let dr = rx - r0 as f32;
                let dg = gy - g0 as f32;
                let db = bz - b0 as f32;

                // Standard .cube layout: R varies fastest, then G, then B.
                let at = |ri: usize, gi: usize, bi: usize| -> [f32; 3] {
                    table[bi * s * s + gi * s + ri]
                };
                let c000 = at(r0, g0, b0);
                let c111 = at(r1, g1, b1);

                // Tetrahedral interpolation across the 6 simplices of the unit cube.
                let (c_a, c_b, w1, w2, w3) = if dr >= dg {
                    if dg >= db {
                        (at(r1, g0, b0), at(r1, g1, b0), dr, dg, db)
                    } else if dr >= db {
                        (at(r1, g0, b0), at(r1, g0, b1), dr, db, dg)
                    } else {
                        (at(r0, g0, b1), at(r1, g0, b1), db, dr, dg)
                    }
                } else if db > dg {
                    (at(r0, g0, b1), at(r0, g1, b1), db, dg, dr)
                } else if db > dr {
                    (at(r0, g1, b0), at(r0, g1, b1), dg, db, dr)
                } else {
                    (at(r0, g1, b0), at(r1, g1, b0), dg, dr, db)
                };

                let mut out = [0.0f32; 3];
                for c in 0..3 {
                    out[c] = c000[c]
                        + (c_a[c] - c000[c]) * w1
                        + (c_b[c] - c_a[c]) * w2
                        + (c111[c] - c_b[c]) * w3;
                }
                out
            }
        }
    }
}

fn apply_lut(img: &mut LinearImage, path: &str, strength: f32, base_dir: &Path) -> Result<(), String> {
    if strength <= 1e-4 {
        return Ok(());
    }
    let full = resolve_path(base_dir, path);
    let src = std::fs::read_to_string(&full)
        .map_err(|e| format!("lut '{}': {e}", full.display()))?;
    let lut = parse_cube_lut(&src).map_err(|e| format!("lut '{}': {e}", full.display()))?;
    let s = strength.clamp(0.0, 1.0);
    for px in &mut img.rgba {
        if px[3] <= 0.0 {
            continue;
        }
        let sr = linear_to_srgb(px[0]);
        let sg = linear_to_srgb(px[1]);
        let sb = linear_to_srgb(px[2]);
        let mapped = lut.sample(sr, sg, sb);
        px[0] = srgb_to_linear((sr + (mapped[0] - sr) * s).clamp(0.0, 1.0));
        px[1] = srgb_to_linear((sg + (mapped[1] - sg) * s).clamp(0.0, 1.0));
        px[2] = srgb_to_linear((sb + (mapped[2] - sb) * s).clamp(0.0, 1.0));
    }
    Ok(())
}

// ============================================================================
// 5. Built-in Zero-Asset Film / Editorial Looks, Color Match & Auto-Tone
// ============================================================================

fn apply_look(img: &mut LinearImage, kind: LookKind, strength: f32) {
    let s = strength.clamp(0.0, 1.0);
    if s <= 1e-4 {
        return;
    }
    let orig = if s < 0.999 { Some(img.rgba.clone()) } else { None };
    match kind {
        LookKind::Portra => {
            apply_highlights_shadows(img, -0.25, 0.22);
            apply_curve(img, CurveChannel::Rgb, &[(0.0, 0.03), (0.25, 0.23), (0.75, 0.78), (1.0, 0.96)]);
            // Single fused OkLab pass for wb + warm skin/tamed greens HSL + split-tone
            apply_oklab_fused(
                img,
                Some((0.14, 0.04)),
                &[(55.0, 4.0, 0.10, 0.08), (142.0, -8.0, -0.18, -0.05)],
                Some((
                    Color { r: 62, g: 78, b: 92, a: 255 },
                    Color { r: 245, g: 214, b: 174, a: 255 },
                    0.1,
                    0.28,
                )),
            );
            apply_grain_f32(img, 0.016);
        }
        LookKind::Chrome => {
            // Fuji Classic Chrome: muted greens/blues, rich crisp shadows, subtle warm highlights
            apply_curve(img, CurveChannel::Rgb, &[(0.0, 0.015), (0.22, 0.17), (0.55, 0.55), (0.85, 0.87), (1.0, 0.97)]);
            apply_clarity(img, 0.18);
            apply_oklab_fused(
                img,
                None,
                &[
                    (142.0, -10.0, -0.35, -0.10),
                    (255.0, -12.0, -0.28, -0.08),
                    (25.0, 4.0, -0.08, -0.04),
                ],
                Some((
                    Color { r: 44, g: 64, b: 78, a: 255 },
                    Color { r: 242, g: 228, b: 204, a: 255 },
                    0.0,
                    0.22,
                )),
            );
        }
        LookKind::CineStill => {
            // Cool cyan/teal shadows + warm amber highlights + punchy cinema contrast
            apply_curve(img, CurveChannel::Rgb, &[(0.0, 0.02), (0.22, 0.18), (0.78, 0.83), (1.0, 0.98)]);
            apply_oklab_fused(
                img,
                None,
                &[(195.0, -6.0, 0.15, 0.0)],
                Some((
                    Color { r: 30, g: 120, b: 145, a: 255 },
                    Color { r: 255, g: 192, b: 132, a: 255 },
                    -0.05,
                    0.48,
                )),
            );
            apply_clarity(img, 0.15);
            apply_grain_f32(img, 0.02);
        }
        LookKind::Noir => {
            // High-microcontrast B&W with red-weighted luminous skin tones
            for px in &mut img.rgba {
                if px[3] <= 0.0 {
                    continue;
                }
                let l = (0.34 * px[0] + 0.56 * px[1] + 0.10 * px[2]).max(0.0);
                px[0] = l;
                px[1] = l;
                px[2] = l;
            }
            apply_clarity(img, 0.35);
            apply_curve(img, CurveChannel::Rgb, &[(0.0, 0.02), (0.25, 0.18), (0.75, 0.82), (1.0, 0.97)]);
            apply_vignette_f32(img, 0.28);
            apply_grain_f32(img, 0.028);
        }
        LookKind::Clean => {
            apply_dehaze(img, 0.14);
            apply_clarity(img, 0.14);
            apply_vibrance_f32(img, 0.14);
            apply_curve(img, CurveChannel::Rgb, &[(0.0, 0.0), (0.25, 0.235), (0.75, 0.77), (1.0, 1.0)]);
        }
    }
    if let Some(base) = orig {
        for (dst, src) in img.rgba.iter_mut().zip(base.iter()) {
            for c in 0..3 {
                dst[c] = src[c] + (dst[c] - src[c]) * s;
            }
        }
    }
}

fn oklab_stats_linear(pixels: &[[f32; 4]]) -> ([f32; 3], [f32; 3]) {
    let mut sum = [0.0f64; 3];
    let mut sq = [0.0f64; 3];
    let mut cnt = 0usize;
    for px in pixels {
        if px[3] < 0.25 {
            continue;
        }
        let (l, a, b) = linear_to_oklab(px[0], px[1], px[2]);
        sum[0] += l as f64;
        sum[1] += a as f64;
        sum[2] += b as f64;
        sq[0] += (l * l) as f64;
        sq[1] += (a * a) as f64;
        sq[2] += (b * b) as f64;
        cnt += 1;
    }
    if cnt == 0 {
        return ([0.5, 0.0, 0.0], [0.2, 0.05, 0.05]);
    }
    let inv = 1.0 / cnt as f64;
    let mean = [(sum[0] * inv) as f32, (sum[1] * inv) as f32, (sum[2] * inv) as f32];
    let std = [
        ((sq[0] * inv - (mean[0] as f64).powi(2)).max(1e-6)).sqrt() as f32,
        ((sq[1] * inv - (mean[1] as f64).powi(2)).max(1e-6)).sqrt() as f32,
        ((sq[2] * inv - (mean[2] as f64).powi(2)).max(1e-6)).sqrt() as f32,
    ];
    (mean, std)
}

fn apply_color_match(img: &mut LinearImage, path: &str, strength: f32, base_dir: &Path) -> Result<(), String> {
    let s = strength.clamp(0.0, 1.0);
    if s <= 1e-4 {
        return Ok(());
    }
    let full = resolve_path(base_dir, path);
    let ref_rgba = crate::render::load_rgba_cached(&full).map_err(|e| format!("color_match: {e}"))?;
    let max_d = ref_rgba.width().max(ref_rgba.height()).max(1);
    let ref_small;
    let ref_view: &RgbaImage = if max_d > 256 {
        let sc = 256.0 / max_d as f32;
        ref_small = image::imageops::resize(
            ref_rgba.as_ref(),
            ((ref_rgba.width() as f32 * sc).round() as u32).max(1),
            ((ref_rgba.height() as f32 * sc).round() as u32).max(1),
            FilterType::Triangle,
        );
        &ref_small
    } else {
        ref_rgba.as_ref()
    };
    let ref_lin: Vec<[f32; 4]> = ref_view
        .pixels()
        .map(|p| {
            [
                srgb_to_linear(p[0] as f32 / 255.0),
                srgb_to_linear(p[1] as f32 / 255.0),
                srgb_to_linear(p[2] as f32 / 255.0),
                p[3] as f32 / 255.0,
            ]
        })
        .collect();

    let (src_m, src_sd) = oklab_stats_linear(&img.rgba);
    let (ref_m, ref_sd) = oklab_stats_linear(&ref_lin);
    let ratio = [
        (ref_sd[0] / src_sd[0]).clamp(0.65, 1.65),
        (ref_sd[1] / src_sd[1]).clamp(0.45, 2.2),
        (ref_sd[2] / src_sd[2]).clamp(0.45, 2.2),
    ];

    for px in &mut img.rgba {
        if px[3] <= 0.0 {
            continue;
        }
        let (l, a, b) = linear_to_oklab(px[0], px[1], px[2]);
        // Keep luminance transfer gentler than chromatic transfer so subject exposure isn't crushed.
        let nl_t = ((l - src_m[0]) * ratio[0] + ref_m[0]).clamp(0.0, 1.0);
        let na_t = ((a - src_m[1]) * ratio[1] + ref_m[1]).clamp(-0.35, 0.35);
        let nb_t = ((b - src_m[2]) * ratio[2] + ref_m[2]).clamp(-0.35, 0.35);
        let nl = l + (nl_t - l) * (s * 0.55);
        let na = a + (na_t - a) * s;
        let nb = b + (nb_t - b) * s;
        let (nr, ng, nb_lin) = oklab_to_linear(nl, na, nb);
        px[0] = nr;
        px[1] = ng;
        px[2] = nb_lin;
    }
    Ok(())
}

// ============================================================================
// 6. Deterministic Tone Diagnosis (`probe` + `auto_tone` shared core)
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct ToneReport {
    pub mean_luma: f32,
    pub p02_luma: f32,
    pub p98_luma: f32,
    pub shadow_clip_pct: f32,
    pub highlight_clip_pct: f32,
    pub cast_temp: f32,
    pub cast_tint: f32,
    pub haze_score: f32,
    pub issues: Vec<String>,
    pub suggested_adjust: String,
}

#[derive(Debug, Clone, Copy)]
struct AutoToneParams {
    ev: f32,
    highlights: f32,
    shadows: f32,
    whites: f32,
    blacks: f32,
    temp: f32,
    tint: f32,
    dehaze: f32,
    clarity: f32,
}

fn derive_tone_report_and_params(pixels: &[[f32; 4]]) -> (ToneReport, AutoToneParams) {
    let mut lumas: Vec<f32> = Vec::with_capacity(pixels.len());
    let mut darks: Vec<f32> = Vec::with_capacity(pixels.len());
    let mut sum_l = 0.0f64;
    let mut sum_a = 0.0f64;
    let mut sum_b = 0.0f64;
    let mut mid_cnt = 0usize;
    let mut sh_clip = 0usize;
    let mut hi_clip = 0usize;

    for px in pixels {
        if px[3] < 0.25 {
            continue;
        }
        let sr = linear_to_srgb(px[0]);
        let sg = linear_to_srgb(px[1]);
        let sb = linear_to_srgb(px[2]);
        let l = srgb_luma(sr, sg, sb);
        lumas.push(l);
        darks.push(sr.min(sg).min(sb));
        sum_l += l as f64;
        if l < 0.03 {
            sh_clip += 1;
        }
        if l > 0.97 {
            hi_clip += 1;
        }
        // Estimate white-balance cast on non-extreme midtones (gray-world in OkLab)
        if l > 0.12 && l < 0.88 {
            let (_, a, b) = linear_to_oklab(px[0], px[1], px[2]);
            sum_a += a as f64;
            sum_b += b as f64;
            mid_cnt += 1;
        }
    }

    if lumas.is_empty() {
        let rep = ToneReport {
            mean_luma: 0.5,
            p02_luma: 0.0,
            p98_luma: 1.0,
            shadow_clip_pct: 0.0,
            highlight_clip_pct: 0.0,
            cast_temp: 0.0,
            cast_tint: 0.0,
            haze_score: 0.0,
            issues: Vec::new(),
            suggested_adjust: String::new(),
        };
        let p = AutoToneParams {
            ev: 0.0, highlights: 0.0, shadows: 0.0, whites: 0.0, blacks: 0.0,
            temp: 0.0, tint: 0.0, dehaze: 0.0, clarity: 0.0,
        };
        return (rep, p);
    }

    let n = lumas.len();
    lumas.sort_by(|a, b| a.total_cmp(b));
    darks.sort_by(|a, b| a.total_cmp(b));

    let mean_luma = (sum_l / n as f64) as f32;
    let p02 = lumas[(n * 2 / 100).min(n - 1)];
    let p98 = lumas[(n * 98 / 100).min(n - 1)];
    let shadow_clip_pct = sh_clip as f32 * 100.0 / n as f32;
    let highlight_clip_pct = hi_clip as f32 * 100.0 / n as f32;
    let avg_a = if mid_cnt > 0 { (sum_a / mid_cnt as f64) as f32 } else { 0.0 };
    let avg_b = if mid_cnt > 0 { (sum_b / mid_cnt as f64) as f32 } else { 0.0 };
    // Convert OkLab cast into normalized wb units (~0.075 per unit)
    let cast_temp = (avg_b / 0.075).clamp(-1.0, 1.0);
    let cast_tint = (avg_a / 0.065).clamp(-1.0, 1.0);
    let haze_score = darks[(n * 10 / 100).min(n - 1)].clamp(0.0, 1.0);

    let mut issues = Vec::new();
    let mut ev = 0.0f32;
    let mut highlights = 0.0f32;
    let mut shadows = 0.0f32;
    let mut whites = 0.0f32;
    let mut blacks = 0.0f32;
    let mut wb_temp = 0.0f32;
    let mut wb_tint = 0.0f32;
    let mut dehaze = 0.0f32;
    let mut clarity = 0.0f32;

    if mean_luma < 0.34 {
        issues.push("underexposed".into());
        ev = ((0.44 - mean_luma) * 2.2).clamp(0.12, 0.95);
    } else if mean_luma > 0.72 {
        issues.push("overexposed".into());
        ev = -((mean_luma - 0.62) * 2.0).clamp(0.12, 0.85);
    }

    if shadow_clip_pct > 6.0 && mean_luma < 0.55 {
        issues.push("crushed_shadows".into());
        shadows = (shadow_clip_pct / 45.0).clamp(0.15, 0.55);
    }
    if highlight_clip_pct > 4.0 {
        issues.push("clipped_highlights".into());
        highlights = -(highlight_clip_pct / 35.0).clamp(0.18, 0.65);
    }

    let dyn_range = p98 - p02;
    if dyn_range < 0.68 {
        issues.push("flat_contrast".into());
        if p98 < 0.88 {
            whites = ((0.92 - p98) * 1.4).clamp(0.1, 0.45);
        }
        if p02 > 0.08 {
            blacks = -((p02 - 0.04) * 1.4).clamp(0.1, 0.45);
        }
        clarity = 0.16;
    }

    if haze_score > 0.18 {
        issues.push("hazy".into());
        dehaze = ((haze_score - 0.10) * 1.35).clamp(0.15, 0.55);
    }

    // Gentle gray-world cast correction only when cast is noticeable (preserve intentional color mood!)
    if cast_temp.abs() > 0.28 {
        issues.push(if cast_temp < 0.0 { "cool_cast" } else { "warm_cast" }.into());
        wb_temp = (-cast_temp * 0.42).clamp(-0.35, 0.35);
    }
    if cast_tint.abs() > 0.28 {
        issues.push(if cast_tint < 0.0 { "green_cast" } else { "magenta_cast" }.into());
        wb_tint = (-cast_tint * 0.38).clamp(-0.3, 0.3);
    }

    let mut segs: Vec<String> = Vec::new();
    if ev.abs() >= 0.05 {
        segs.push(format!("exposure({ev:.2})"));
    }
    if highlights.abs() >= 0.05 {
        segs.push(format!("highlights({highlights:.2})"));
    }
    if shadows.abs() >= 0.05 {
        segs.push(format!("shadows({shadows:.2})"));
    }
    if whites.abs() >= 0.05 {
        segs.push(format!("whites({whites:.2})"));
    }
    if blacks.abs() >= 0.05 {
        segs.push(format!("blacks({blacks:.2})"));
    }
    if wb_temp.abs() >= 0.04 || wb_tint.abs() >= 0.04 {
        segs.push(format!("wb({wb_temp:.2}, {wb_tint:.2})"));
    }
    if dehaze.abs() >= 0.05 {
        segs.push(format!("dehaze({dehaze:.2})"));
    }
    if clarity.abs() >= 0.05 {
        segs.push(format!("clarity({clarity:.2})"));
    }
    let suggested_adjust = if segs.is_empty() {
        String::new()
    } else {
        format!("adjust | {}", segs.join(" | "))
    };

    let round2 = |v: f32| (v * 100.0).round() / 100.0;
    let rep = ToneReport {
        mean_luma: round2(mean_luma),
        p02_luma: round2(p02),
        p98_luma: round2(p98),
        shadow_clip_pct: round2(shadow_clip_pct),
        highlight_clip_pct: round2(highlight_clip_pct),
        cast_temp: round2(cast_temp),
        cast_tint: round2(cast_tint),
        haze_score: round2(haze_score),
        issues,
        suggested_adjust,
    };
    let params = AutoToneParams {
        ev, highlights, shadows, whites, blacks,
        temp: wb_temp, tint: wb_tint, dehaze, clarity,
    };
    (rep, params)
}

pub fn analyze_tone_rgba(img: &RgbaImage) -> ToneReport {
    let lut = srgb_u8_to_linear_lut();
    let lin: Vec<[f32; 4]> = img
        .pixels()
        .map(|p| [lut[p[0] as usize], lut[p[1] as usize], lut[p[2] as usize], p[3] as f32 / 255.0])
        .collect();
    derive_tone_report_and_params(&lin).0
}

fn apply_auto_tone(img: &mut LinearImage, strength: f32) {
    let s = strength.clamp(0.0, 1.0);
    if s <= 1e-4 {
        return;
    }
    // Subsample evenly to ~16k pixels for sub-millisecond analysis on huge images.
    let stride = (img.rgba.len() / 16000).max(1);
    let sample: Vec<[f32; 4]> = img.rgba.iter().step_by(stride).copied().collect();
    let (_, p) = derive_tone_report_and_params(&sample);
    apply_exposure(img, p.ev * s);
    apply_highlights_shadows(img, p.highlights * s, p.shadows * s);
    apply_whites_blacks(img, p.whites * s, p.blacks * s);
    apply_wb(img, p.temp * s, p.tint * s);
    apply_dehaze(img, p.dehaze * s);
    apply_clarity(img, p.clarity * s);
}

// ============================================================================
// 7. Backward-Compatible v0.6 Filters Upgraded to f32 Precision
// ============================================================================

fn apply_contrast_f32(img: &mut LinearImage, factor: f32) {
    if (factor - 1.0).abs() < 1e-4 {
        return;
    }
    for px in &mut img.rgba {
        if px[3] <= 0.0 {
            continue;
        }
        for c in 0..3 {
            let u = linear_to_srgb(px[c]);
            let v = ((u - 0.5) * factor + 0.5).clamp(0.0, 1.0);
            px[c] = srgb_to_linear(v);
        }
    }
}

fn apply_saturate_f32(img: &mut LinearImage, factor: f32) {
    if (factor - 1.0).abs() < 1e-4 {
        return;
    }
    for px in &mut img.rgba {
        if px[3] <= 0.0 {
            continue;
        }
        let r = linear_to_srgb(px[0]);
        let g = linear_to_srgb(px[1]);
        let b = linear_to_srgb(px[2]);
        let l = srgb_luma(r, g, b);
        px[0] = srgb_to_linear((l + (r - l) * factor).clamp(0.0, 1.0));
        px[1] = srgb_to_linear((l + (g - l) * factor).clamp(0.0, 1.0));
        px[2] = srgb_to_linear((l + (b - l) * factor).clamp(0.0, 1.0));
    }
}

fn apply_warmth_f32(img: &mut LinearImage, w: f32) {
    if w.abs() < 1e-4 {
        return;
    }
    let dr = w * (26.0 / 255.0);
    let dg = w * (8.0 / 255.0);
    let db = -w * (28.0 / 255.0);
    for px in &mut img.rgba {
        if px[3] <= 0.0 {
            continue;
        }
        px[0] = srgb_to_linear((linear_to_srgb(px[0]) + dr).clamp(0.0, 1.0));
        px[1] = srgb_to_linear((linear_to_srgb(px[1]) + dg).clamp(0.0, 1.0));
        px[2] = srgb_to_linear((linear_to_srgb(px[2]) + db).clamp(0.0, 1.0));
    }
}

fn apply_vibrance_f32(img: &mut LinearImage, amount: f32) {
    if amount.abs() < 1e-4 {
        return;
    }
    static POW_LUT: OnceLock<[f32; 256]> = OnceLock::new();
    let pow_lut = POW_LUT.get_or_init(|| {
        let mut t = [0.0f32; 256];
        for (i, slot) in t.iter_mut().enumerate() {
            *slot = (1.0 - i as f32 / 255.0).powf(1.3);
        }
        t
    });
    let l2s = linear_to_srgb_table();
    let s2l = srgb_to_linear_table();
    par_for_each_pixels(&mut img.rgba, |px| {
        if px[3] <= 0.0 {
            return;
        }
        let r = linear_to_srgb_lut(l2s, px[0]);
        let g = linear_to_srgb_lut(l2s, px[1]);
        let b = linear_to_srgb_lut(l2s, px[2]);
        let mx = r.max(g).max(b);
        let mn = r.min(g).min(b);
        let sat = if mx > 1e-4 { (mx - mn) / mx } else { 0.0 };
        let skin_guard = if r > g && g > b && (r - b) > 0.08 { 0.55 } else { 1.0 };
        let boost = 1.0 + amount * pow_lut[(sat.clamp(0.0, 1.0) * 255.0) as usize] * skin_guard;
        let l = srgb_luma(r, g, b);
        px[0] = srgb_to_linear_lut(s2l, (l + (r - l) * boost).clamp(0.0, 1.0));
        px[1] = srgb_to_linear_lut(s2l, (l + (g - l) * boost).clamp(0.0, 1.0));
        px[2] = srgb_to_linear_lut(s2l, (l + (b - l) * boost).clamp(0.0, 1.0));
    });
}

fn apply_levels_f32(
    img: &mut LinearImage,
    in_black: f32,
    gamma: f32,
    in_white: f32,
    out_black: f32,
    out_white: f32,
) {
    let span = (in_white - in_black).max(0.01);
    let inv_gamma = 1.0 / gamma.max(0.1);
    let out_span = out_white - out_black;
    for px in &mut img.rgba {
        if px[3] <= 0.0 {
            continue;
        }
        for c in 0..3 {
            let u = linear_to_srgb(px[c]);
            let norm = ((u - in_black) / span).clamp(0.0, 1.0);
            let mapped = (out_black + norm.powf(inv_gamma) * out_span).clamp(0.0, 1.0);
            px[c] = srgb_to_linear(mapped);
        }
    }
}

fn apply_grayscale_f32(img: &mut LinearImage) {
    for px in &mut img.rgba {
        if px[3] <= 0.0 {
            continue;
        }
        let l = srgb_luma(linear_to_srgb(px[0]), linear_to_srgb(px[1]), linear_to_srgb(px[2]));
        let ll = srgb_to_linear(l);
        px[0] = ll;
        px[1] = ll;
        px[2] = ll;
    }
}

fn apply_dim_f32(img: &mut LinearImage, factor: f32) {
    let keep = (1.0 - factor).clamp(0.0, 1.0);
    let l2s = linear_to_srgb_table();
    let s2l = srgb_to_linear_table();
    par_for_each_pixels(&mut img.rgba, |px| {
        if px[3] <= 0.0 {
            return;
        }
        for c in 0..3 {
            px[c] = srgb_to_linear_lut(s2l, (linear_to_srgb_lut(l2s, px[c]) * keep).clamp(0.0, 1.0));
        }
    });
}

fn apply_tint_f32(img: &mut LinearImage, col: Color, factor: f32) {
    let keep = (1.0 - factor).clamp(0.0, 1.0);
    let tr = col.r as f32 / 255.0 * factor;
    let tg = col.g as f32 / 255.0 * factor;
    let tb = col.b as f32 / 255.0 * factor;
    for px in &mut img.rgba {
        if px[3] <= 0.0 {
            continue;
        }
        px[0] = srgb_to_linear((linear_to_srgb(px[0]) * keep + tr).clamp(0.0, 1.0));
        px[1] = srgb_to_linear((linear_to_srgb(px[1]) * keep + tg).clamp(0.0, 1.0));
        px[2] = srgb_to_linear((linear_to_srgb(px[2]) * keep + tb).clamp(0.0, 1.0));
    }
}

fn apply_duotone_f32(img: &mut LinearImage, dark: Color, light: Color) {
    let dr = dark.r as f32 / 255.0;
    let dg = dark.g as f32 / 255.0;
    let db = dark.b as f32 / 255.0;
    let lr = light.r as f32 / 255.0;
    let lg = light.g as f32 / 255.0;
    let lb = light.b as f32 / 255.0;
    for px in &mut img.rgba {
        if px[3] <= 0.0 {
            continue;
        }
        let t = srgb_luma(linear_to_srgb(px[0]), linear_to_srgb(px[1]), linear_to_srgb(px[2]));
        px[0] = srgb_to_linear(dr + (lr - dr) * t);
        px[1] = srgb_to_linear(dg + (lg - dg) * t);
        px[2] = srgb_to_linear(db + (lb - db) * t);
    }
}

fn apply_gradient_map_f32(img: &mut LinearImage, cols: &[Color]) {
    if cols.is_empty() {
        return;
    }
    for px in &mut img.rgba {
        if px[3] <= 0.0 {
            continue;
        }
        let lum = srgb_luma(linear_to_srgb(px[0]), linear_to_srgb(px[1]), linear_to_srgb(px[2]));
        let scaled = lum * (cols.len() - 1) as f32;
        let i0 = (scaled.floor() as usize).min(cols.len() - 1);
        let i1 = (i0 + 1).min(cols.len() - 1);
        let f = scaled - i0 as f32;
        let a = cols[i0];
        let b = cols[i1];
        px[0] = srgb_to_linear((a.r as f32 + (b.r as f32 - a.r as f32) * f) / 255.0);
        px[1] = srgb_to_linear((a.g as f32 + (b.g as f32 - a.g as f32) * f) / 255.0);
        px[2] = srgb_to_linear((a.b as f32 + (b.b as f32 - a.b as f32) * f) / 255.0);
    }
}

fn apply_vignette_f32(img: &mut LinearImage, strength: f32) {
    if strength <= 1e-4 {
        return;
    }
    let w = img.w.max(1) as f32;
    let h = img.h.max(1) as f32;
    let pw = img.w as usize;
    let cx = w * 0.5;
    let cy = h * 0.5;
    for (idx, px) in img.rgba.iter_mut().enumerate() {
        if px[3] <= 0.0 {
            continue;
        }
        let nx = ((idx % pw) as f32 - cx) / cx.max(1.0);
        let ny = ((idx / pw) as f32 - cy) / cy.max(1.0);
        let dist = (nx * nx + ny * ny).sqrt();
        let falloff = smoothstep(0.55, 1.4, dist);
        let keep = (1.0 - falloff * strength).clamp(0.0, 1.0);
        for c in 0..3 {
            px[c] = srgb_to_linear((linear_to_srgb(px[c]) * keep).clamp(0.0, 1.0));
        }
    }
}

fn apply_grain_f32(img: &mut LinearImage, strength: f32) {
    if strength <= 1e-4 {
        return;
    }
    let pw = img.w as usize;
    let l2s = linear_to_srgb_table();
    let s2l = srgb_to_linear_table();
    let apply_row = |y: usize, row: &mut [[f32; 4]]| {
        let y_h = (y as u32).wrapping_mul(668265263);
        for (x, px) in row.iter_mut().enumerate() {
            if px[3] <= 0.0 {
                continue;
            }
            let mut h = (x as u32).wrapping_mul(374761393).wrapping_add(y_h);
            h = (h ^ (h >> 13)).wrapping_mul(1274126177);
            h ^= h >> 16;
            let n = ((h as f32 / u32::MAX as f32) * 2.0 - 1.0) * strength;
            for c in 0..3 {
                px[c] = srgb_to_linear_lut(s2l, (linear_to_srgb_lut(l2s, px[c]) + n).clamp(0.0, 1.0));
            }
        }
    };
    if img.rgba.len() >= PAR_MIN_PIXELS && pw > 0 {
        img.rgba.par_chunks_mut(pw).enumerate().for_each(|(y, row)| apply_row(y, row));
    } else if pw > 0 {
        for (y, row) in img.rgba.chunks_mut(pw).enumerate() {
            apply_row(y, row);
        }
    }
}

fn apply_sharpen_f32(img: &mut LinearImage, amount: f32) {
    if amount <= 0.01 {
        return;
    }
    let w = img.w as usize;
    let h = img.h as usize;
    let n = w * h;
    let mut r_ch = vec![0.0f32; n];
    let mut g_ch = vec![0.0f32; n];
    let mut b_ch = vec![0.0f32; n];
    for (i, px) in img.rgba.iter().enumerate() {
        r_ch[i] = linear_to_srgb(px[0]);
        g_ch[i] = linear_to_srgb(px[1]);
        b_ch[i] = linear_to_srgb(px[2]);
    }
    let r_b = box_mean(&r_ch, w, h, 1);
    let g_b = box_mean(&g_ch, w, h, 1);
    let b_b = box_mean(&b_ch, w, h, 1);
    for i in 0..n {
        if img.rgba[i][3] <= 0.0 {
            continue;
        }
        let nr = (r_ch[i] + amount * (r_ch[i] - r_b[i])).clamp(0.0, 1.0);
        let ng = (g_ch[i] + amount * (g_ch[i] - g_b[i])).clamp(0.0, 1.0);
        let nb = (b_ch[i] + amount * (b_ch[i] - b_b[i])).clamp(0.0, 1.0);
        img.rgba[i][0] = srgb_to_linear(nr);
        img.rgba[i][1] = srgb_to_linear(ng);
        img.rgba[i][2] = srgb_to_linear(nb);
    }
}

// ============================================================================
// 8. Geometric & Studio Cutout Substitutes (`lens`, `perspective`, `auto_cutout`)
// ============================================================================

#[inline]
fn sample_pixmap_bilinear(src: &[PremultipliedColorU8], w: usize, h: usize, x: f32, y: f32) -> [f32; 4] {
    if x < -0.5 || y < -0.5 || x > (w as f32 - 0.5) || y > (h as f32 - 0.5) {
        return [0.0, 0.0, 0.0, 0.0];
    }
    let cx = x.clamp(0.0, (w - 1) as f32);
    let cy = y.clamp(0.0, (h - 1) as f32);
    let x0 = cx.floor() as usize;
    let y0 = cy.floor() as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let wx = cx - x0 as f32;
    let wy = cy - y0 as f32;

    let p00 = src[y0 * w + x0];
    let p10 = src[y0 * w + x1];
    let p01 = src[y1 * w + x0];
    let p11 = src[y1 * w + x1];
    let lerp = |a: u8, b: u8, c: u8, d: u8| -> f32 {
        let top = a as f32 + (b as f32 - a as f32) * wx;
        let bot = c as f32 + (d as f32 - c as f32) * wx;
        top + (bot - top) * wy
    };
    [
        lerp(p00.red(), p10.red(), p01.red(), p11.red()),
        lerp(p00.green(), p10.green(), p01.green(), p11.green()),
        lerp(p00.blue(), p10.blue(), p01.blue(), p11.blue()),
        lerp(p00.alpha(), p10.alpha(), p01.alpha(), p11.alpha()),
    ]
}

/// Parametric Brown-Conrady radial lens distortion + lateral chromatic aberration correction.
pub fn apply_lens(pm: &mut Pixmap, k1: f32, ca_px: f32) {
    if k1.abs() < 1e-4 && ca_px.abs() < 1e-3 {
        return;
    }
    let w = pm.width() as usize;
    let h = pm.height() as usize;
    let src = pm.pixels().to_vec();
    let cx = (w as f32 - 1.0) * 0.5;
    let cy = (h as f32 - 1.0) * 0.5;
    let norm = (cx * cx + cy * cy).sqrt().max(1.0);
    // Auto-zoom slightly on barrel/pincushion fix so corners never reveal empty black borders.
    let zoom = if k1 < 0.0 { 1.0 / (1.0 + k1).max(0.5) } else { 1.0 + k1 * 0.5 };
    let ca_scale = ca_px / norm;

    let out = pm.pixels_mut();
    let render_row = |y: usize, row: &mut [PremultipliedColorU8]| {
        let dy = (y as f32 - cy) / norm;
        for (x, dst) in row.iter_mut().enumerate() {
            let dx = (x as f32 - cx) / norm;
            let r2 = dx * dx + dy * dy;
            let base_f = (1.0 + k1 * r2) / zoom;
            let gx = cx + dx * base_f * norm;
            let gy = cy + dy * base_f * norm;
            let pg = sample_pixmap_bilinear(&src, w, h, gx, gy);

            let (r, b) = if ca_px.abs() >= 1e-3 {
                let rf = base_f * (1.0 + ca_scale);
                let bf = base_f * (1.0 - ca_scale);
                let pr = sample_pixmap_bilinear(&src, w, h, cx + dx * rf * norm, cy + dy * rf * norm);
                let pb = sample_pixmap_bilinear(&src, w, h, cx + dx * bf * norm, cy + dy * bf * norm);
                (pr[0], pb[2])
            } else {
                (pg[0], pg[2])
            };
            let a = pg[3].round().clamp(0.0, 255.0) as u8;
            let ru = r.round().clamp(0.0, a as f32) as u8;
            let gu = pg[1].round().clamp(0.0, a as f32) as u8;
            let bu = b.round().clamp(0.0, a as f32) as u8;
            if let Some(np) = PremultipliedColorU8::from_rgba(ru, gu, bu, a) {
                *dst = np;
            }
        }
    };
    if w * h >= PAR_MIN_PIXELS && w > 0 {
        out.par_chunks_mut(w).enumerate().for_each(|(y, row)| render_row(y, row));
    } else if w > 0 {
        for (y, row) in out.chunks_mut(w).enumerate() {
            render_row(y, row);
        }
    }
}

/// Solve 8x8 linear system `A x = b` via Gaussian elimination with partial pivoting.
fn solve_8x8(mut a: [[f64; 9]; 8]) -> Option<[f64; 8]> {
    for col in 0..8 {
        let mut piv = col;
        let mut best = a[col][col].abs();
        for row in (col + 1)..8 {
            let v = a[row][col].abs();
            if v > best {
                best = v;
                piv = row;
            }
        }
        if best < 1e-12 {
            return None;
        }
        if piv != col {
            a.swap(col, piv);
        }
        let diag = a[col][col];
        for k in col..9 {
            a[col][k] /= diag;
        }
        for row in 0..8 {
            if row == col {
                continue;
            }
            let f = a[row][col];
            if f.abs() > 1e-15 {
                for k in col..9 {
                    a[row][k] -= f * a[col][k];
                }
            }
        }
    }
    let mut x = [0.0f64; 8];
    for i in 0..8 {
        x[i] = a[i][8];
    }
    Some(x)
}

/// Projective homography mockup warp: maps the node's 4 corners (TL, TR, BR, BL) to `pts`.
pub fn apply_perspective(pm: &mut Pixmap, pts: [(f32, f32); 4], normalized: bool) -> Result<(), String> {
    let w = pm.width() as usize;
    let h = pm.height() as usize;
    let wf = (w.saturating_sub(1)).max(1) as f64;
    let hf = (h.saturating_sub(1)).max(1) as f64;

    let dst: [(f64, f64); 4] = if normalized {
        [
            (pts[0].0 as f64 * wf, pts[0].1 as f64 * hf),
            (pts[1].0 as f64 * wf, pts[1].1 as f64 * hf),
            (pts[2].0 as f64 * wf, pts[2].1 as f64 * hf),
            (pts[3].0 as f64 * wf, pts[3].1 as f64 * hf),
        ]
    } else {
        [
            (pts[0].0 as f64, pts[0].1 as f64),
            (pts[1].0 as f64, pts[1].1 as f64),
            (pts[2].0 as f64, pts[2].1 as f64),
            (pts[3].0 as f64, pts[3].1 as f64),
        ]
    };
    let src_corners = [(0.0, 0.0), (wf, 0.0), (wf, hf), (0.0, hf)];

    // Solve inverse homography: dst (x, y) -> src (u, v)
    let mut mat = [[0.0f64; 9]; 8];
    for i in 0..4 {
        let (x, y) = dst[i];
        let (u, v) = src_corners[i];
        mat[2 * i] = [x, y, 1.0, 0.0, 0.0, 0.0, -u * x, -u * y, u];
        mat[2 * i + 1] = [0.0, 0.0, 0.0, x, y, 1.0, -v * x, -v * y, v];
    }
    let h_inv = solve_8x8(mat).ok_or("perspective quad is degenerate (collinear corners)")?;
    let src = pm.pixels().to_vec();
    let out = pm.pixels_mut();
    let render_row = |y: usize, row: &mut [PremultipliedColorU8]| {
        let yf = y as f64;
        for (x, dst) in row.iter_mut().enumerate() {
            let xf = x as f64;
            let denom = h_inv[6] * xf + h_inv[7] * yf + 1.0;
            if denom.abs() < 1e-9 {
                *dst = PremultipliedColorU8::TRANSPARENT;
                continue;
            }
            let u = ((h_inv[0] * xf + h_inv[1] * yf + h_inv[2]) / denom) as f32;
            let v = ((h_inv[3] * xf + h_inv[4] * yf + h_inv[5]) / denom) as f32;

            // Smooth 1px edge anti-aliasing ramp outside [0..wf, 0..hf] (exact 1.0 on interior & border pixels)
            let edge_u = (u + 1.0).min(wf as f32 + 1.0 - u).clamp(0.0, 1.0);
            let edge_v = (v + 1.0).min(hf as f32 + 1.0 - v).clamp(0.0, 1.0);
            let cov = edge_u * edge_v;
            if cov <= 1e-4 {
                *dst = PremultipliedColorU8::TRANSPARENT;
                continue;
            }
            let p = sample_pixmap_bilinear(&src, w, h, u.clamp(0.0, wf as f32), v.clamp(0.0, hf as f32));
            let a = (p[3] * cov).round().clamp(0.0, 255.0) as u8;
            let r = (p[0] * cov).round().clamp(0.0, a as f32) as u8;
            let g = (p[1] * cov).round().clamp(0.0, a as f32) as u8;
            let b = (p[2] * cov).round().clamp(0.0, a as f32) as u8;
            *dst = PremultipliedColorU8::from_rgba(r, g, b, a)
                .unwrap_or(PremultipliedColorU8::TRANSPARENT);
        }
    };
    if w * h >= PAR_MIN_PIXELS && w > 0 {
        out.par_chunks_mut(w).enumerate().for_each(|(y, row)| render_row(y, row));
    } else if w > 0 {
        for (y, row) in out.chunks_mut(w).enumerate() {
            render_row(y, row);
        }
    }
    Ok(())
}

/// Studio/solid-backdrop cutout: border median OkLab + border-seeded BFS + Guided Filter alpha matte.
pub fn apply_auto_cutout(pm: &mut Pixmap, tolerance: f32, feather: f32) {
    let w = pm.width() as usize;
    let h = pm.height() as usize;
    if w < 3 || h < 3 {
        return;
    }
    let n = w * h;
    let lin = LinearImage::from_pixmap(pm);
    let mut lab = vec![(0.0f32, 0.0f32, 0.0f32); n];
    let mut luma = vec![0.0f32; n];
    for (i, px) in lin.rgba.iter().enumerate() {
        lab[i] = linear_to_oklab(px[0], px[1], px[2]);
        luma[i] = lab[i].0;
    }

    // Collect perimeter pixels to estimate median studio backdrop color robustly.
    let mut bl = Vec::with_capacity(2 * (w + h));
    let mut ba = Vec::with_capacity(2 * (w + h));
    let mut bb = Vec::with_capacity(2 * (w + h));
    for x in 0..w {
        for &y in &[0, h - 1] {
            let (l, a, b) = lab[y * w + x];
            bl.push(l);
            ba.push(a);
            bb.push(b);
        }
    }
    for y in 1..(h - 1) {
        for &x in &[0, w - 1] {
            let (l, a, b) = lab[y * w + x];
            bl.push(l);
            ba.push(a);
            bb.push(b);
        }
    }
    bl.sort_by(|a, b| a.total_cmp(b));
    ba.sort_by(|a, b| a.total_cmp(b));
    bb.sort_by(|a, b| a.total_cmp(b));
    let mid = bl.len() / 2;
    let bg = (bl[mid], ba[mid], bb[mid]);

    // Border-seeded BFS prevents punching holes inside the subject even if an internal highlight matches bg.
    let tol_dist = tolerance.clamp(0.03, 0.65) * 0.45;
    let mut is_bg = vec![false; n];
    let mut q: VecDeque<usize> = VecDeque::new();
    let dist_ok = |idx: usize| -> bool {
        let (l, a, b) = lab[idx];
        let d = ((l - bg.0).powi(2) * 0.65 + (a - bg.1).powi(2) * 2.5 + (b - bg.2).powi(2) * 2.5).sqrt();
        d <= tol_dist
    };
    for x in 0..w {
        for &y in &[0, h - 1] {
            let idx = y * w + x;
            if !is_bg[idx] && dist_ok(idx) {
                is_bg[idx] = true;
                q.push_back(idx);
            }
        }
    }
    for y in 1..(h - 1) {
        for &x in &[0, w - 1] {
            let idx = y * w + x;
            if !is_bg[idx] && dist_ok(idx) {
                is_bg[idx] = true;
                q.push_back(idx);
            }
        }
    }
    while let Some(cur) = q.pop_front() {
        let cx = cur % w;
        let cy = cur / w;
        let neighbors = [
            if cx > 0 { Some(cur - 1) } else { None },
            if cx + 1 < w { Some(cur + 1) } else { None },
            if cy > 0 { Some(cur - w) } else { None },
            if cy + 1 < h { Some(cur + w) } else { None },
        ];
        for nb in neighbors.into_iter().flatten() {
            if !is_bg[nb] && dist_ok(nb) {
                is_bg[nb] = true;
                q.push_back(nb);
            }
        }
    }

    let raw_fg: Vec<f32> = is_bg.iter().map(|&b| if b { 0.0 } else { 1.0 }).collect();
    let r = (2.0 + feather.clamp(0.0, 1.0) * 14.0).round() as usize;
    let matte = guided_filter_gray(&luma, &raw_fg, w, h, r.max(2), 0.002);

    for (i, p) in pm.pixels_mut().iter_mut().enumerate() {
        let m = smoothstep(0.18, 0.82, matte[i]);
        let a = (p.alpha() as f32 * m).round().clamp(0.0, 255.0) as u8;
        let r = (p.red() as f32 * m).round().min(a as f32) as u8;
        let g = (p.green() as f32 * m).round().min(a as f32) as u8;
        let b = (p.blue() as f32 * m).round().min(a as f32) as u8;
        *p = PremultipliedColorU8::from_rgba(r, g, b, a).unwrap_or(PremultipliedColorU8::TRANSPARENT);
    }
}

// ============================================================================
// 9. Parametric Local Masks (`mask_radial`, `mask_linear`, `mask_luma`, `mask_skin`, `mask_img`)
// ============================================================================

pub fn compute_local_mask(pm: &Pixmap, filter: &Filter, base_dir: &Path) -> Result<Vec<f32>, String> {
    let w = pm.width() as usize;
    let h = pm.height() as usize;
    let n = w * h;
    let wf = w.max(1) as f32;
    let hf = h.max(1) as f32;

    match filter {
        Filter::MaskRadial { cx, cy, rx, ry, feather, invert } => {
            let rx = rx.max(0.01);
            let ry = ry.max(0.01);
            let f = feather.clamp(0.01, 1.0);
            let inner = (1.0 - f).max(0.0);
            let mut out = vec![0.0f32; n];
            for y in 0..h {
                let ny = (y as f32 + 0.5) / hf;
                let dy = (ny - *cy) / ry;
                for x in 0..w {
                    let nx = (x as f32 + 0.5) / wf;
                    let dx = (nx - *cx) / rx;
                    let d = (dx * dx + dy * dy).sqrt();
                    let mut m = 1.0 - smoothstep(inner, 1.0, d);
                    if *invert {
                        m = 1.0 - m;
                    }
                    out[y * w + x] = m;
                }
            }
            Ok(out)
        }
        Filter::MaskLinear { x0, y0, x1, y1 } => {
            let vx = *x1 - *x0;
            let vy = *y1 - *y0;
            let len2 = (vx * vx + vy * vy).max(1e-6);
            let mut out = vec![0.0f32; n];
            for y in 0..h {
                let ny = (y as f32 + 0.5) / hf;
                for x in 0..w {
                    let nx = (x as f32 + 0.5) / wf;
                    let t = ((nx - *x0) * vx + (ny - *y0) * vy) / len2;
                    out[y * w + x] = 1.0 - smoothstep(0.0, 1.0, t);
                }
            }
            Ok(out)
        }
        Filter::MaskLuma { low, high, feather } => {
            let f = feather.clamp(0.01, 0.5);
            let mut out = vec![0.0f32; n];
            for (i, p) in pm.pixels().iter().enumerate() {
                let a = p.alpha();
                if a == 0 {
                    continue;
                }
                let af = a as f32 / 255.0;
                let r = (p.red() as f32 / 255.0 / af).clamp(0.0, 1.0);
                let g = (p.green() as f32 / 255.0 / af).clamp(0.0, 1.0);
                let b = (p.blue() as f32 / 255.0 / af).clamp(0.0, 1.0);
                let l = srgb_luma(r, g, b);
                let up = if *low <= 0.001 { 1.0 } else { smoothstep(*low - f, *low + f, l) };
                let dn = if *high >= 0.999 { 1.0 } else { 1.0 - smoothstep(*high - f, *high + f, l) };
                out[i] = (up * dn).clamp(0.0, 1.0);
            }
            Ok(out)
        }
        Filter::MaskSkin { feather } => {
            let f = feather.clamp(0.05, 1.0);
            let mut out = vec![0.0f32; n];
            for (i, p) in pm.pixels().iter().enumerate() {
                let a = p.alpha();
                if a == 0 {
                    continue;
                }
                let af = a as f32 / 255.0;
                let r = srgb_to_linear((p.red() as f32 / 255.0 / af).clamp(0.0, 1.0));
                let g = srgb_to_linear((p.green() as f32 / 255.0 / af).clamp(0.0, 1.0));
                let b = srgb_to_linear((p.blue() as f32 / 255.0 / af).clamp(0.0, 1.0));
                let (l, oa, ob) = linear_to_oklab(r, g, b);
                let (l, c, h_deg) = oklab_to_oklch(l, oa, ob);
                let hue_dist = ((h_deg - 46.0 + 540.0) % 360.0 - 180.0).abs();
                let w_h = 1.0 - smoothstep(18.0, 18.0 + 26.0 * f, hue_dist);
                let w_c = smoothstep(0.025, 0.055, c) * (1.0 - smoothstep(0.16, 0.24, c));
                let w_l = smoothstep(0.18, 0.30, l) * (1.0 - smoothstep(0.84, 0.95, l));
                out[i] = (w_h * w_c * w_l).clamp(0.0, 1.0);
            }
            Ok(out)
        }
        Filter::MaskImg { path, invert } => {
            let full = resolve_path(base_dir, path);
            let mimg = crate::render::load_rgba_cached(&full).map_err(|e| format!("mask_img: {e}"))?;
            let resized = image::imageops::resize(mimg.as_ref(), pm.width(), pm.height(), FilterType::Triangle);
            let has_alpha_var = resized.pixels().any(|p| p[3] < 250);
            let mut out = vec![0.0f32; n];
            for (i, mp) in resized.pixels().enumerate() {
                let mut m = if has_alpha_var {
                    mp[3] as f32 / 255.0
                } else {
                    srgb_luma(mp[0] as f32 / 255.0, mp[1] as f32 / 255.0, mp[2] as f32 / 255.0)
                };
                if *invert {
                    m = 1.0 - m;
                }
                out[i] = m.clamp(0.0, 1.0);
            }
            Ok(out)
        }
        _ => Ok(vec![1.0; n]),
    }
}

pub fn apply_alpha_mask_to_pixmap(pm: &mut Pixmap, mask: &[f32]) {
    for (p, &m) in pm.pixels_mut().iter_mut().zip(mask.iter()) {
        let m = m.clamp(0.0, 1.0);
        let a = (p.alpha() as f32 * m).round().clamp(0.0, 255.0) as u8;
        let r = (p.red() as f32 * m).round().min(a as f32) as u8;
        let g = (p.green() as f32 * m).round().min(a as f32) as u8;
        let b = (p.blue() as f32 * m).round().min(a as f32) as u8;
        *p = PremultipliedColorU8::from_rgba(r, g, b, a).unwrap_or(PremultipliedColorU8::TRANSPARENT);
    }
}

pub fn blend_pixmap_with_mask(dst: &mut Pixmap, graded: &Pixmap, mask: &[f32]) {
    for ((d, g), &m) in dst.pixels_mut().iter_mut().zip(graded.pixels().iter()).zip(mask.iter()) {
        let m = m.clamp(0.0, 1.0);
        if m <= 1e-4 {
            continue;
        }
        if m >= 0.9999 {
            *d = *g;
            continue;
        }
        let inv = 1.0 - m;
        let a = (d.alpha() as f32 * inv + g.alpha() as f32 * m).round().clamp(0.0, 255.0) as u8;
        let r = (d.red() as f32 * inv + g.red() as f32 * m).round().clamp(0.0, a as f32) as u8;
        let gr = (d.green() as f32 * inv + g.green() as f32 * m).round().clamp(0.0, a as f32) as u8;
        let b = (d.blue() as f32 * inv + g.blue() as f32 * m).round().clamp(0.0, a as f32) as u8;
        if let Some(np) = PremultipliedColorU8::from_rgba(r, gr, b, a) {
            *d = np;
        }
    }
}

// ============================================================================
// 10. 64-bin RGB + Luma Histogram for Picta Studio
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct Histogram {
    pub r: Vec<u16>,
    pub g: Vec<u16>,
    pub b: Vec<u16>,
    pub l: Vec<u16>,
}

pub fn compute_histogram(pm: &Pixmap) -> Histogram {
    const BINS: usize = 64;
    let mut rc = [0u32; BINS];
    let mut gc = [0u32; BINS];
    let mut bc = [0u32; BINS];
    let mut lc = [0u32; BINS];
    let pixels = pm.pixels();
    let stride = (pixels.len() / 65536).max(1);
    for p in pixels.iter().step_by(stride) {
        let a = p.alpha();
        if a < 16 {
            continue;
        }
        let (r, g, b) = if a == 255 {
            (p.red(), p.green(), p.blue())
        } else {
            let inv = 255.0 / a as f32;
            (
                (p.red() as f32 * inv).min(255.0) as u8,
                (p.green() as f32 * inv).min(255.0) as u8,
                (p.blue() as f32 * inv).min(255.0) as u8,
            )
        };
        let l = (0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32).round().clamp(0.0, 255.0) as u8;
        rc[(r as usize) >> 2] += 1;
        gc[(g as usize) >> 2] += 1;
        bc[(b as usize) >> 2] += 1;
        lc[(l as usize) >> 2] += 1;
    }
    // Normalize against 98th-percentile bin peak so single clipped white/black spikes don't flatten the curve.
    let norm = |arr: &[u32; BINS]| -> Vec<u16> {
        let mut s = *arr;
        s.sort_unstable();
        let peak = s[BINS - 2].max(s[BINS - 1] / 3).max(1) as f32;
        arr.iter()
            .map(|&v| ((v as f32 / peak).min(1.0) * 1000.0).round() as u16)
            .collect()
    };
    Histogram {
        r: norm(&rc),
        g: norm(&gc),
        b: norm(&bc),
        l: norm(&lc),
    }
}
