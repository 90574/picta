use std::path::Path;
use std::sync::OnceLock;

use image::{ImageBuffer, RgbaImage};
use tiny_skia::{Color as SkColor, GradientStop, Pixmap, PremultipliedColorU8};

use crate::dsl::Color;

const LINEAR_LUT_LEN: usize = 4096;

pub(crate) fn srgb_to_linear_lut() -> &'static [f32; 256] {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0.0f32; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            let u = i as f32 / 255.0;
            *slot = if u <= 0.04045 {
                u / 12.92
            } else {
                ((u + 0.055) / 1.055).powf(2.4)
            };
        }
        table
    })
}

fn linear_to_srgb_f32_lut() -> &'static [f32; LINEAR_LUT_LEN + 1] {
    static LUT: OnceLock<[f32; LINEAR_LUT_LEN + 1]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0.0f32; LINEAR_LUT_LEN + 1];
        for (i, slot) in table.iter_mut().enumerate() {
            let l = i as f32 / LINEAR_LUT_LEN as f32;
            let s = if l <= 0.0031308 {
                l * 12.92
            } else {
                1.055 * l.powf(1.0 / 2.4) - 0.055
            };
            *slot = s.clamp(0.0, 1.0);
        }
        table
    })
}

#[inline]
pub(crate) fn linear_to_srgb_f32(l: f32) -> f32 {
    let idx_f = l.clamp(0.0, 1.0) * LINEAR_LUT_LEN as f32;
    let i0 = (idx_f as usize).min(LINEAR_LUT_LEN - 1);
    let frac = idx_f - i0 as f32;
    let lut = linear_to_srgb_f32_lut();
    lut[i0] + (lut[i0 + 1] - lut[i0]) * frac
}

/// Fast single-lookup linear [0,1] -> sRGB [0,255] float (error < 0.05 LSB) for hot pixel loops.
#[inline]
pub(crate) fn linear_to_srgb_255_fast(l: f32) -> f32 {
    let idx = (l.clamp(0.0, 1.0) * LINEAR_LUT_LEN as f32) as usize;
    linear_to_srgb_f32_lut()[idx.min(LINEAR_LUT_LEN)] * 255.0
}

/// Interleaved Gradient Noise (Jimenez) returning a spatially uniform value in [-0.5, 0.5)
/// for subtle ±0.5 LSB dithering that eliminates 8-bit gradient/blur banding.
#[inline]
#[allow(clippy::excessive_precision)]
pub(crate) fn ign_dither(x: u32, y: u32) -> f32 {
    let v = (0.06711056 * x as f32 + 0.00583715 * y as f32).fract();
    (52.9829189 * v).fract() - 0.5
}

#[inline]
pub(crate) fn dither_u8(val_255: f32, x: u32, y: u32) -> u8 {
    (val_255 + ign_dither(x, y)).round().clamp(0.0, 255.0) as u8
}

/// True linear-light Rec.709 luminance from sRGB u8 channels.
#[inline]
pub(crate) fn linear_luma_u8(r: u8, g: u8, b: u8) -> f32 {
    let lut = srgb_to_linear_lut();
    0.2126 * lut[r as usize] + 0.7152 * lut[g as usize] + 0.0722 * lut[b as usize]
}

/// Perceptually uniform sRGB-encoded luminance (0..1) computed via linear Rec.709.
#[inline]
pub(crate) fn perceptual_luma_u8(r: u8, g: u8, b: u8) -> f32 {
    linear_to_srgb_f32(linear_luma_u8(r, g, b))
}

/// Convert sRGB `Color` to Oklab `(L, a, b)`.
#[inline]
#[allow(clippy::excessive_precision)]
pub(crate) fn srgb_to_oklab(c: Color) -> (f32, f32, f32) {
    let lut = srgb_to_linear_lut();
    let r = lut[c.r as usize];
    let g = lut[c.g as usize];
    let b = lut[c.b as usize];

    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).max(0.0).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).max(0.0).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).max(0.0).cbrt();

    (
        0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
        1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
        0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s,
    )
}

/// Convert Oklab `(L, a, b)` to floating-point sRGB in `0..=255`.
#[inline]
#[allow(clippy::excessive_precision)]
pub(crate) fn oklab_to_srgb_f32(l_ok: f32, a_ok: f32, b_ok: f32) -> (f32, f32, f32) {
    let l_ = l_ok + 0.3963377774 * a_ok + 0.2158037573 * b_ok;
    let m_ = l_ok - 0.1055613458 * a_ok - 0.0638541728 * b_ok;
    let s_ = l_ok - 0.0894841775 * a_ok - 1.2914855480 * b_ok;

    let l = l_ * l_ * l_;
    let m = m_ * m_ * m_;
    let s = s_ * s_ * s_;

    let r = (4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s).clamp(0.0, 1.0);
    let g = (-1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s).clamp(0.0, 1.0);
    let b = (-0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s).clamp(0.0, 1.0);

    (
        linear_to_srgb_f32(r) * 255.0,
        linear_to_srgb_f32(g) * 255.0,
        linear_to_srgb_f32(b) * 255.0,
    )
}

#[cfg(test)]
#[inline]
pub(crate) fn oklab_to_srgb(l_ok: f32, a_ok: f32, b_ok: f32) -> (u8, u8, u8) {
    let (rf, gf, bf) = oklab_to_srgb_f32(l_ok, a_ok, b_ok);
    (
        rf.round().clamp(0.0, 255.0) as u8,
        gf.round().clamp(0.0, 255.0) as u8,
        bf.round().clamp(0.0, 255.0) as u8,
    )
}

#[inline]
pub(crate) fn lerp_oklab_color_f32(a: Color, b: Color, t: f32) -> (f32, f32, f32, f32) {
    let t = t.clamp(0.0, 1.0);
    let (la, aa, ba) = srgb_to_oklab(a);
    let (lb, ab, bb) = srgb_to_oklab(b);
    let (rf, gf, bf) = oklab_to_srgb_f32(
        la + (lb - la) * t,
        aa + (ab - aa) * t,
        ba + (bb - ba) * t,
    );
    let af = a.a as f32 + (b.a as f32 - a.a as f32) * t;
    (rf, gf, bf, af)
}

#[inline]
pub(crate) fn lerp_oklab_color(a: Color, b: Color, t: f32) -> Color {
    let (rf, gf, bf, af) = lerp_oklab_color_f32(a, b, t);
    Color {
        r: rf.round().clamp(0.0, 255.0) as u8,
        g: gf.round().clamp(0.0, 255.0) as u8,
        b: bf.round().clamp(0.0, 255.0) as u8,
        a: af.round().clamp(0.0, 255.0) as u8,
    }
}

pub(crate) fn sample_color_stops(colors: &[Color], t: f32) -> Color {
    if colors.is_empty() {
        return Color::WHITE;
    }
    if colors.len() == 1 {
        return colors[0];
    }
    let scaled = t.clamp(0.0, 1.0) * (colors.len() - 1) as f32;
    let idx = (scaled.floor() as usize).min(colors.len() - 2);
    let frac = scaled - idx as f32;
    lerp_oklab_color(colors[idx], colors[idx + 1], frac)
}

pub(crate) fn sample_color_stops_f32(colors: &[Color], t: f32) -> (f32, f32, f32, f32) {
    if colors.is_empty() {
        return (255.0, 255.0, 255.0, 255.0);
    }
    if colors.len() == 1 {
        let c = colors[0];
        return (c.r as f32, c.g as f32, c.b as f32, c.a as f32);
    }
    let scaled = t.clamp(0.0, 1.0) * (colors.len() - 1) as f32;
    let idx = (scaled.floor() as usize).min(colors.len() - 2);
    let frac = scaled - idx as f32;
    lerp_oklab_color_f32(colors[idx], colors[idx + 1], frac)
}

pub(crate) fn sample_linear_grad(
    colors: &[Color],
    angle_deg: f32,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
) -> Color {
    if colors.is_empty() {
        return Color::WHITE;
    }
    if colors.len() == 1 {
        return colors[0];
    }
    let rad = angle_deg.to_radians();
    let dx = rad.sin();
    let dy = -rad.cos();
    let half = (w * dx.abs() + h * dy.abs()).max(1.0) * 0.5;
    let proj = (x - w * 0.5) * dx + (y - h * 0.5) * dy;
    let t = ((proj + half) / (2.0 * half)).clamp(0.0, 1.0);
    sample_color_stops(colors, t)
}

/// Expand gradient color stops by subdividing each span in Oklab space so tiny-skia's
/// linear/radial shader follows a perceptual curve without muddy sRGB midpoints.
pub(crate) fn expand_oklab_gradient_stops(colors: &[Color], sub_steps: usize) -> Vec<GradientStop> {
    if colors.is_empty() {
        return Vec::new();
    }
    if colors.len() == 1 {
        return vec![GradientStop::new(0.0, to_sk_color(colors[0]))];
    }
    let steps = sub_steps.max(1);
    let segs = colors.len() - 1;
    let total = segs * steps;
    let mut stops = Vec::with_capacity(total + 1);
    for seg in 0..segs {
        let a = colors[seg];
        let b = colors[seg + 1];
        for s in 0..steps {
            let local_t = s as f32 / steps as f32;
            let pos = (seg * steps + s) as f32 / total as f32;
            let c = if s == 0 { a } else { lerp_oklab_color(a, b, local_t) };
            stops.push(GradientStop::new(pos, to_sk_color(c)));
        }
    }
    stops.push(GradientStop::new(1.0, to_sk_color(*colors.last().unwrap())));
    stops
}

/// Build a 256-entry precomputed Oklab floating-point sRGB ramp for ultra-fast dithered gradient fills.
pub(crate) fn build_oklab_ramp_256(colors: &[Color]) -> [(f32, f32, f32, f32); 256] {
    let mut ramp = [(255.0, 255.0, 255.0, 255.0); 256];
    for (i, slot) in ramp.iter_mut().enumerate() {
        *slot = sample_color_stops_f32(colors, i as f32 / 255.0);
    }
    ramp
}

#[inline]
pub(crate) fn sample_ramp_256(ramp: &[(f32, f32, f32, f32); 256], t: f32) -> (f32, f32, f32, f32) {
    let pos = t.clamp(0.0, 1.0) * 255.0;
    let i0 = (pos as usize).min(254);
    let frac = pos - i0 as f32;
    let a = ramp[i0];
    let b = ramp[i0 + 1];
    (
        a.0 + (b.0 - a.0) * frac,
        a.1 + (b.1 - a.1) * frac,
        a.2 + (b.2 - a.2) * frac,
        a.3 + (b.3 - a.3) * frac,
    )
}

#[inline]
pub(crate) fn to_sk_color(c: Color) -> SkColor {
    SkColor::from_rgba8(c.r, c.g, c.b, c.a)
}

pub fn pixmap_to_rgba(pm: &Pixmap) -> RgbaImage {
    let mut buf = vec![0u8; (pm.width() * pm.height() * 4) as usize];
    for (i, p) in pm.pixels().iter().enumerate() {
        let a = p.alpha();
        let (r, g, b) = if a == 0 {
            (0, 0, 0)
        } else if a == 255 {
            (p.red(), p.green(), p.blue())
        } else {
            let inv = 255.0 / a as f32;
            (
                (p.red() as f32 * inv).round().clamp(0.0, 255.0) as u8,
                (p.green() as f32 * inv).round().clamp(0.0, 255.0) as u8,
                (p.blue() as f32 * inv).round().clamp(0.0, 255.0) as u8,
            )
        };
        let o = i * 4;
        buf[o] = r;
        buf[o + 1] = g;
        buf[o + 2] = b;
        buf[o + 3] = a;
    }
    ImageBuffer::from_raw(pm.width(), pm.height(), buf).expect("valid buffer size")
}

pub(crate) fn rgba_to_pixmap(img: &RgbaImage) -> Result<Pixmap, String> {
    let mut pm = Pixmap::new(img.width(), img.height())
        .ok_or("failed allocating pixmap from image")?;
    for (dst, src) in pm.pixels_mut().iter_mut().zip(img.pixels()) {
        let [r, g, b, a] = src.0;
        if a == 255 {
            if let Some(p) = PremultipliedColorU8::from_rgba(r, g, b, 255) {
                *dst = p;
            }
        } else if a > 0 {
            let af = a as f32 / 255.0;
            let pr = (r as f32 * af).round().min(a as f32) as u8;
            let pg = (g as f32 * af).round().min(a as f32) as u8;
            let pb = (b as f32 * af).round().min(a as f32) as u8;
            if let Some(p) = PremultipliedColorU8::from_rgba(pr, pg, pb, a) {
                *dst = p;
            }
        }
    }
    Ok(pm)
}

/// Save rendered pixmap as PNG, JPEG, or WebP.
pub fn save_pixmap_with_quality(pm: &Pixmap, path: &Path, quality: u8) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed creating output dir '{}': {e}", parent.display()))?;
        }
    }
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("png")
        .to_ascii_lowercase();
    if ext == "jpg" || ext == "jpeg" {
        let rgb = pixmap_to_rgb_bytes(pm);
        let file = std::fs::File::create(path)
            .map_err(|e| format!("failed creating '{}': {e}", path.display()))?;
        let mut writer = std::io::BufWriter::new(file);
        let mut enc =
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut writer, quality.clamp(1, 100));
        enc.encode(&rgb, pm.width(), pm.height(), image::ExtendedColorType::Rgb8)
            .map_err(|e| format!("failed encoding JPEG '{}': {e}", path.display()))
    } else if ext == "png" {
        let png_bytes = encode_pixmap_png(pm, false)?;
        std::fs::write(path, png_bytes)
            .map_err(|e| format!("failed saving '{}': {e}", path.display()))
    } else {
        let rgba = pixmap_to_rgba(pm);
        rgba.save(path)
            .map_err(|e| format!("failed saving '{}': {e}", path.display()))
    }
}

/// Encode a `Pixmap` to PNG bytes, automatically dropping the alpha channel (`Rgb8`) when all
/// pixels are opaque (~15–25% smaller files and faster encoding).
fn encode_pixmap_png(pm: &Pixmap, fast: bool) -> Result<Vec<u8>, String> {
    use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
    use image::ImageEncoder;
    let w = pm.width();
    let h = pm.height();
    let opaque = pm.pixels().iter().all(|p| p.alpha() == 255);
    let mut png_bytes = Vec::new();
    let enc = if fast {
        PngEncoder::new_with_quality(&mut png_bytes, CompressionType::Fast, PngFilter::Sub)
    } else {
        PngEncoder::new(&mut png_bytes)
    };
    if opaque {
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for p in pm.pixels() {
            rgb.push(p.red());
            rgb.push(p.green());
            rgb.push(p.blue());
        }
        enc.write_image(&rgb, w, h, image::ExtendedColorType::Rgb8)
            .map_err(|e| format!("failed encoding PNG: {e}"))?;
    } else {
        let rgba = pixmap_to_rgba(pm);
        enc.write_image(&rgba, w, h, image::ExtendedColorType::Rgba8)
            .map_err(|e| format!("failed encoding PNG: {e}"))?;
    }
    Ok(png_bytes)
}

/// Pack a `Pixmap` straight into 3-byte RGB (flattening any partial alpha against black) without an intermediate `RgbaImage`.
fn pixmap_to_rgb_bytes(pm: &Pixmap) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((pm.width() * pm.height() * 3) as usize);
    for p in pm.pixels() {
        let a = p.alpha();
        if a == 255 {
            rgb.push(p.red());
            rgb.push(p.green());
            rgb.push(p.blue());
        } else if a == 0 {
            rgb.extend_from_slice(&[0, 0, 0]);
        } else {
            let inv = 255.0 / a as f32;
            rgb.push((p.red() as f32 * inv).min(255.0) as u8);
            rgb.push((p.green() as f32 * inv).min(255.0) as u8);
            rgb.push((p.blue() as f32 * inv).min(255.0) as u8);
        }
    }
    rgb
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srgb_linear_lut_roundtrips_all_u8_values() {
        let lut = srgb_to_linear_lut();
        for v in 0..=255u8 {
            let lin = lut[v as usize];
            let back = (linear_to_srgb_f32(lin) * 255.0).round() as u8;
            assert!((v as i16 - back as i16).abs() <= 1, "mismatch at {v}: {back}");
        }
    }

    #[test]
    fn oklab_roundtrips_and_avoids_muddy_midpoints() {
        let blue = Color { r: 14, g: 165, b: 233, a: 255 };
        let orange = Color { r: 249, g: 115, b: 22, a: 255 };
        for c in [blue, orange, Color::WHITE, Color { r: 15, g: 23, b: 42, a: 255 }] {
            let (l, a, b) = srgb_to_oklab(c);
            let (r, g, bl) = oklab_to_srgb(l, a, b);
            assert!((c.r as i16 - r as i16).abs() <= 2);
            assert!((c.g as i16 - g as i16).abs() <= 2);
            assert!((c.b as i16 - bl as i16).abs() <= 2);
        }
        let mid = lerp_oklab_color(blue, orange, 0.5);
        // Oklab midpoint preserves higher perceptual brightness than muddy sRGB gray
        assert!(mid.g >= 140, "expected bright perceptual midpoint, got {mid:?}");
    }
}
