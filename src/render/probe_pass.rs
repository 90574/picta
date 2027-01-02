use tiny_skia::{
    FillRule, FilterQuality, Paint, Pixmap, PixmapPaint, Point, PremultipliedColorU8, Transform,
};

use crate::asset::{
    composite_fg_lum, contrast_ratio, relative_luminance, BackdropPoint, BackdropStats, TextSample,
};
use crate::dsl::{Color, NodeKind};
use crate::layout::{RectF, ResolvedNode};

use super::blur::{gaussian_blur_plane_in_place, BlurScratch};
use super::color::{dither_u8, to_sk_color};
use super::shapes::rounded_rect_path;
use super::text::GlyphMask;

pub(crate) struct TextProbeTile {
    pub(crate) fg: Vec<(f32, f32, u8)>,
    pub(crate) bg: Vec<(f32, f32)>,
}

pub(crate) struct TextProbe {
    pub(crate) node_id: String,
    pub(crate) size: f32,
    pub(crate) bold: bool,
    pub(crate) effective_alpha: f32,
    pub(crate) force_invisible: bool,
    pub(crate) tiles: Vec<TextProbeTile>,
    pub(crate) fallback_bg: Vec<(f32, f32)>,
}

pub(crate) enum ProbePruneMode<'a> {
    Bounds(u32, u32),
    SurfaceMask { surface: &'a Pixmap, clip_bg: bool },
    ClipMask(&'a Pixmap),
}

pub(crate) fn collect_invisible_text_probes(
    rnode: &ResolvedNode,
    text_probes: &mut Vec<TextProbe>,
) {
    if let NodeKind::Text { content, size, weight, .. } = &rnode.node.kind {
        if !rnode.node.common.decorative && !content.trim().is_empty() {
            text_probes.push(TextProbe {
                node_id: rnode.id.clone(),
                size: *size,
                bold: weight.is_bold(),
                effective_alpha: 0.0,
                force_invisible: true,
                tiles: Vec::new(),
                fallback_bg: Vec::new(),
            });
        }
    }
    for child in &rnode.children {
        collect_invisible_text_probes(child, text_probes);
    }
}

/// Sample p15/p50/p85 WCAG relative luminance + RGB of rendered backdrop inside `rect`,
/// compositing over optional parent canvas when rendering on an offscreen surface.
pub(crate) fn sample_backdrop_stats(
    pm: &Pixmap,
    rect: RectF,
    fallback_bg: Option<(&Pixmap, RectF)>,
) -> BackdropStats {
    let zero = BackdropPoint { r: 0, g: 0, b: 0, lum: 0.0 };
    let empty = BackdropStats { low: zero, median: zero, high: zero };
    let pw = pm.width() as i32;
    let ph = pm.height() as i32;
    let x0 = (rect.x.floor() as i32).clamp(0, pw);
    let y0 = (rect.y.floor() as i32).clamp(0, ph);
    let x1 = (rect.right().ceil() as i32).clamp(0, pw);
    let y1 = (rect.bottom().ceil() as i32).clamp(0, ph);
    if x1 <= x0 || y1 <= y0 {
        return empty;
    }

    let step_x = ((x1 - x0) / 20).max(1);
    let step_y = ((y1 - y0) / 20).max(1);
    let pixels = pm.pixels();
    let mut pts: Vec<BackdropPoint> = Vec::with_capacity(400);

    let mut y = y0;
    while y < y1 {
        let mut x = x0;
        while x < x1 {
            let mut p = pixels[(y * pw + x) as usize];
            if p.alpha() < 255 {
                if let Some((bg_pm, bg_rect)) = fallback_bg {
                    let bx =
                        (bg_rect.x.floor() as i32 + (x - x0)).clamp(0, bg_pm.width() as i32 - 1);
                    let by =
                        (bg_rect.y.floor() as i32 + (y - y0)).clamp(0, bg_pm.height() as i32 - 1);
                    let bp = bg_pm.pixels()[(by * bg_pm.width() as i32 + bx) as usize];
                    let inv_a = 1.0 - (p.alpha() as f32 / 255.0);
                    let r = (p.red() as f32 + bp.red() as f32 * inv_a)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    let g = (p.green() as f32 + bp.green() as f32 * inv_a)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    let b = (p.blue() as f32 + bp.blue() as f32 * inv_a)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    let a = (p.alpha() as f32 + bp.alpha() as f32 * inv_a)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    if let Some(comp) =
                        PremultipliedColorU8::from_rgba(r.min(a), g.min(a), b.min(a), a)
                    {
                        p = comp;
                    }
                }
            }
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
            pts.push(BackdropPoint { r, g, b, lum: relative_luminance(r, g, b) });
            x += step_x;
        }
        y += step_y;
    }

    if pts.is_empty() {
        return empty;
    }
    pts.sort_by(|a, b| a.lum.total_cmp(&b.lum));
    let n = pts.len();
    BackdropStats {
        low: pts[n * 15 / 100],
        median: pts[n / 2],
        high: pts[(n * 85 / 100).min(n - 1)],
    }
}

/// Classify a transform for scrim contrast-headroom calculation:
/// returns `(is_scaled_or_skewed, is_oblique_rot)`.
/// Exact orthonormal 90°/180°/270° rotations return `(false, false)` so crisp rotated folios
/// never trigger the 3.3× resampled-text contrast multiplier.
pub(crate) fn classify_scrim_transform(scrim_tf: Transform) -> (bool, bool) {
    let col0_sq = scrim_tf.sx * scrim_tf.sx + scrim_tf.ky * scrim_tf.ky;
    let col1_sq = scrim_tf.kx * scrim_tf.kx + scrim_tf.sy * scrim_tf.sy;
    let dot = scrim_tf.sx * scrim_tf.kx + scrim_tf.ky * scrim_tf.sy;
    let is_axis_90 = ((scrim_tf.sx.abs() - 1.0).abs() < 1e-3
        && (scrim_tf.sy.abs() - 1.0).abs() < 1e-3
        && scrim_tf.kx.abs() < 1e-3
        && scrim_tf.ky.abs() < 1e-3)
        || (scrim_tf.sx.abs() < 1e-3
            && scrim_tf.sy.abs() < 1e-3
            && (scrim_tf.kx.abs() - 1.0).abs() < 1e-3
            && (scrim_tf.ky.abs() - 1.0).abs() < 1e-3);
    let is_scaled_or_skewed =
        (col0_sq - 1.0).abs() > 1e-3 || (col1_sq - 1.0).abs() > 1e-3 || dot.abs() > 1e-3;
    let is_oblique_rot = !is_axis_90 && !is_scaled_or_skewed;
    (is_scaled_or_skewed, is_oblique_rot)
}

/// Soft-feathered, backdrop-harmonized atmospheric scrim behind text.
/// Fixes the orthonormal 90° rotation bug in `is_resampled_tf` so rotated folios no longer
/// trigger a false 3.3× contrast multiplier / garish solid white sticker pill.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_text_scrim(
    target: &mut Pixmap,
    rect: RectF,
    sample_colors: &[Color],
    node_opacity: f32,
    is_large: bool,
    strength: Option<f32>,
    backdrop: BackdropStats,
    scrim_tf: Transform,
) {
    let min_ratio = if is_large { 3.0 } else { 4.5 };
    let worst_ratio = |bg: BackdropStats| -> f32 {
        let pts = [bg.low, bg.median, bg.high];
        let mut worst = f32::INFINITY;
        for &fg in sample_colors {
            for &pt in &pts {
                let fl = composite_fg_lum(fg, node_opacity, pt);
                worst = worst.min(contrast_ratio(fl, pt.lum));
            }
        }
        worst
    };
    let cur_ratio = worst_ratio(backdrop);

    let rep = sample_colors.get(sample_colors.len() / 2).copied().unwrap_or(Color::WHITE);
    let rep_fg_lum = relative_luminance(rep.r, rep.g, rep.b);

    // Harmonize dark/light scrim base gently with the backdrop's median hue so the veil
    // blends organically with the photo instead of looking like a cold UI sticker.
    let med = backdrop.median;
    let mix_u8 = |base: u8, tint: u8, t: f32| -> u8 {
        (base as f32 * (1.0 - t) + tint as f32 * t).round().clamp(0.0, 255.0) as u8
    };
    let dark_scrim = Color {
        r: mix_u8(14, (med.r as f32 * 0.22) as u8, 0.25),
        g: mix_u8(17, (med.g as f32 * 0.22) as u8, 0.25),
        b: mix_u8(24, (med.b as f32 * 0.22) as u8, 0.25),
        a: 255,
    };
    let light_scrim = Color {
        r: mix_u8(246, (215.0 + med.r as f32 * 0.15).min(255.0) as u8, 0.25),
        g: mix_u8(245, (215.0 + med.g as f32 * 0.15).min(255.0) as u8, 0.25),
        b: mix_u8(242, (215.0 + med.b as f32 * 0.15).min(255.0) as u8, 0.25),
        a: 255,
    };
    let dark_lum = relative_luminance(dark_scrim.r, dark_scrim.g, dark_scrim.b);
    let light_lum = relative_luminance(light_scrim.r, light_scrim.g, light_scrim.b);
    let scrim_base =
        if contrast_ratio(rep_fg_lum, dark_lum) >= contrast_ratio(rep_fg_lum, light_lum) {
            dark_scrim
        } else {
            light_scrim
        };

    let blend_pt = |pt: BackdropPoint, a: f32| -> BackdropPoint {
        let r = (pt.r as f32 * (1.0 - a) + scrim_base.r as f32 * a)
            .round()
            .clamp(0.0, 255.0) as u8;
        let g = (pt.g as f32 * (1.0 - a) + scrim_base.g as f32 * a)
            .round()
            .clamp(0.0, 255.0) as u8;
        let b = (pt.b as f32 * (1.0 - a) + scrim_base.b as f32 * a)
            .round()
            .clamp(0.0, 255.0) as u8;
        BackdropPoint { r, g, b, lum: relative_luminance(r, g, b) }
    };

    // Properly distinguish orthonormal 90° rotations (zero resampling!) from scale/skew transforms.
    let (is_scaled_or_skewed, is_oblique_rot) = classify_scrim_transform(scrim_tf);

    let target_ratio = if is_scaled_or_skewed {
        min_ratio * 3.3
    } else if is_oblique_rot {
        min_ratio + 1.2
    } else {
        min_ratio + 0.6
    };

    let chosen_alpha = match strength {
        Some(a) => Some(a.clamp(0.0, 1.0)),
        None if cur_ratio < target_ratio => {
            let mut found = 0.92f32;
            for cand in [0.32f32, 0.46, 0.60, 0.74, 0.86, 0.95] {
                let blended = BackdropStats {
                    low: blend_pt(backdrop.low, cand),
                    median: blend_pt(backdrop.median, cand),
                    high: blend_pt(backdrop.high, cand),
                };
                if worst_ratio(blended) >= target_ratio {
                    found = cand;
                    break;
                }
            }
            Some(found)
        }
        None => None,
    };

    if let Some(alpha) = chosen_alpha {
        // Build a soft-feathered atmospheric scrim: expand the solid core slightly past the glyph box
        // so the interior under every glyph stays at >=98% of `alpha` (guaranteeing WCAG contrast),
        // then Gaussian-feather the perimeter so it melts seamlessly into the backdrop.
        let feather = (rect.h * 0.24).clamp(6.0, 14.0);
        let core_pad_x = 12.0 + feather * 0.65;
        let core_pad_y = 7.0 + feather * 0.65;
        let blur_margin = (feather * 2.4).ceil();

        let core_w = (rect.w + core_pad_x * 2.0).max(2.0);
        let core_h = (rect.h + core_pad_y * 2.0).max(2.0);
        let sw = (core_w + blur_margin * 2.0).ceil().max(4.0) as u32;
        let sh = (core_h + blur_margin * 2.0).ceil().max(4.0) as u32;
        let sw_u = sw as usize;
        let sh_u = sh as usize;

        if let Some(mut spm) = Pixmap::new(sw, sh) {
            let corner_r = (core_h * 0.32).clamp(8.0, 22.0);
            if let Some(path) = rounded_rect_path(blur_margin, blur_margin, core_w, core_h, corner_r)
            {
                let mut paint = Paint::default();
                paint.set_color(to_sk_color(Color {
                    a: (alpha * 255.0).round().clamp(0.0, 255.0) as u8,
                    ..scrim_base
                }));
                paint.anti_alias = true;
                spm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
            }

            let mut a_plane: Vec<f32> = spm.pixels().iter().map(|p| p.alpha() as f32).collect();
            let mut scratch = BlurScratch::new(sw_u, sh_u);
            gaussian_blur_plane_in_place(&mut a_plane, &mut scratch, sw_u, sh_u, feather);

            let rf = scrim_base.r as f32 / 255.0;
            let gf = scrim_base.g as f32 / 255.0;
            let bf = scrim_base.b as f32 / 255.0;
            for (i, (dst, &av)) in spm.pixels_mut().iter_mut().zip(a_plane.iter()).enumerate() {
                let a = dither_u8(av, (i % sw_u) as u32, (i / sw_u) as u32);
                if a == 0 {
                    *dst = PremultipliedColorU8::TRANSPARENT;
                } else {
                    let af = a as f32;
                    *dst = PremultipliedColorU8::from_rgba(
                        (rf * af).round().min(af) as u8,
                        (gf * af).round().min(af) as u8,
                        (bf * af).round().min(af) as u8,
                        a,
                    )
                    .unwrap_or(PremultipliedColorU8::TRANSPARENT);
                }
            }

            let ox = rect.x - core_pad_x - blur_margin;
            let oy = rect.y - core_pad_y - blur_margin;
            if scrim_tf == Transform::identity() {
                target.draw_pixmap(
                    ox.round() as i32,
                    oy.round() as i32,
                    spm.as_ref(),
                    &PixmapPaint::default(),
                    Transform::identity(),
                    None,
                );
            } else {
                let paint =
                    PixmapPaint { quality: FilterQuality::Bilinear, ..PixmapPaint::default() };
                let tf = scrim_tf.pre_translate(ox, oy);
                target.draw_pixmap(0, 0, spm.as_ref(), &paint, tf, None);
            }
        }
    }
}

pub(crate) fn sample_local_fg_swatch(local: &Pixmap) -> (Vec<Color>, f32) {
    let pixels = local.pixels();
    let max_a = pixels.iter().map(|p| p.alpha()).max().unwrap_or(0);
    if max_a == 0 {
        return (vec![Color::WHITE], 0.0);
    }
    let thresh = ((max_a as f32) * 0.75).max(16.0) as u8;
    let step = (pixels.len() / 2000).max(1);
    let mut cols: Vec<(f32, Color)> = Vec::new();
    for p in pixels.iter().step_by(step) {
        let a = p.alpha();
        if a >= thresh {
            let inv = 255.0 / a as f32;
            let r = (p.red() as f32 * inv).round().clamp(0.0, 255.0) as u8;
            let g = (p.green() as f32 * inv).round().clamp(0.0, 255.0) as u8;
            let b = (p.blue() as f32 * inv).round().clamp(0.0, 255.0) as u8;
            cols.push((relative_luminance(r, g, b), Color { r, g, b, a: 255 }));
        }
    }
    if cols.is_empty() {
        return (vec![Color::WHITE], max_a as f32 / 255.0);
    }
    cols.sort_by(|a, b| a.0.total_cmp(&b.0));
    let n = cols.len();
    let picks = vec![
        cols[n * 15 / 100].1,
        cols[n / 2].1,
        cols[(n * 85 / 100).min(n - 1)].1,
    ];
    (picks, max_a as f32 / 255.0)
}

#[inline]
pub(crate) fn map_screen_pt(tf: Transform, x: f32, y: f32) -> (f32, f32) {
    let mut pts = [Point::from_xy(x, y)];
    tf.map_points(&mut pts);
    (pts[0].x, pts[0].y)
}

fn subsample_evenly<T: Copy>(src: &[T], max_n: usize) -> Vec<T> {
    if src.len() <= max_n {
        return src.to_vec();
    }
    let mut out = Vec::with_capacity(max_n);
    for i in 0..max_n {
        let idx = i * src.len() / max_n;
        out.push(src[idx]);
    }
    out
}

fn is_clean_bg(gm: &GlyphMask, x: usize, y: usize) -> bool {
    let w = gm.w;
    let h = gm.h;
    if gm.data[y * w + x] != 0 {
        return false;
    }
    if x > 0 && gm.data[y * w + x - 1] != 0 {
        return false;
    }
    if x + 1 < w && gm.data[y * w + x + 1] != 0 {
        return false;
    }
    if y > 0 && gm.data[(y - 1) * w + x] != 0 {
        return false;
    }
    if y + 1 < h && gm.data[(y + 1) * w + x] != 0 {
        return false;
    }
    true
}

pub(crate) fn extract_text_probe(
    node_id: &str,
    content: &str,
    size: f32,
    bold: bool,
    effective_alpha: f32,
    gm: &GlyphMask,
    screen_tf: Transform,
) -> Option<TextProbe> {
    let mut gx0 = usize::MAX;
    let mut gy0 = usize::MAX;
    let mut gx1 = 0usize;
    let mut gy1 = 0usize;
    for y in 0..gm.h {
        let row = y * gm.w;
        for x in 0..gm.w {
            if gm.data[row + x] >= 100 {
                gx0 = gx0.min(x);
                gy0 = gy0.min(y);
                gx1 = gx1.max(x);
                gy1 = gy1.max(y);
            }
        }
    }
    if gx0 == usize::MAX {
        if !content.trim().is_empty() && effective_alpha <= 0.01 {
            return Some(TextProbe {
                node_id: node_id.to_string(),
                size,
                bold,
                effective_alpha,
                force_invisible: true,
                tiles: Vec::new(),
                fallback_bg: Vec::new(),
            });
        }
        return None;
    }

    let gw = (gx1 - gx0 + 1) as f32;
    let gh = (gy1 - gy0 + 1) as f32;
    let nx = ((gw / 36.0).ceil() as usize).clamp(1, 6);
    let ny = ((gh / 12.0).ceil() as usize).clamp(1, 3);

    let bx0 = gx0.saturating_sub(8);
    let by0 = gy0.saturating_sub(8);
    let bx1 = (gx1 + 8).min(gm.w - 1);
    let by1 = (gy1 + 8).min(gm.h - 1);
    let mut all_clean_bg = Vec::new();
    let mut all_any_bg = Vec::new();
    for y in by0..=by1 {
        for x in bx0..=bx1 {
            if gm.data[y * gm.w + x] == 0 {
                all_any_bg.push((x, y));
                if is_clean_bg(gm, x, y) {
                    all_clean_bg.push((x, y));
                }
            }
        }
    }
    let fb_src = if all_clean_bg.len() >= 4 { &all_clean_bg } else { &all_any_bg };
    let fallback_bg: Vec<(f32, f32)> = subsample_evenly(fb_src, 32)
        .into_iter()
        .map(|(x, y)| {
            map_screen_pt(
                screen_tf,
                gm.ox as f32 + x as f32 + 0.5,
                gm.oy as f32 + y as f32 + 0.5,
            )
        })
        .collect();

    let mut tiles = Vec::with_capacity(nx * ny);
    for ty in 0..ny {
        let y0 = gy0 + ty * (gy1 - gy0 + 1) / ny;
        let y1 = gy0 + ((ty + 1) * (gy1 - gy0 + 1) / ny).saturating_sub(1);
        for tx in 0..nx {
            let x0 = gx0 + tx * (gx1 - gx0 + 1) / nx;
            let x1 = gx0 + ((tx + 1) * (gx1 - gx0 + 1) / nx).saturating_sub(1);
            let mut fg_hi = Vec::new();
            let mut fg_mid = Vec::new();
            for y in y0..=y1 {
                let row = y * gm.w;
                for x in x0..=x1 {
                    let c = gm.data[row + x];
                    if c >= 220 {
                        fg_hi.push((x, y, c));
                    } else if c >= 120 {
                        fg_mid.push((x, y, c));
                    }
                }
            }
            let fg_src = if fg_hi.len() >= 4 {
                fg_hi
            } else {
                fg_hi.extend(fg_mid);
                fg_hi
            };
            if fg_src.is_empty() {
                continue;
            }
            let fg: Vec<(f32, f32, u8)> = subsample_evenly(&fg_src, 24)
                .into_iter()
                .map(|(x, y, cov)| {
                    let (sx, sy) = map_screen_pt(
                        screen_tf,
                        gm.ox as f32 + x as f32 + 0.5,
                        gm.oy as f32 + y as f32 + 0.5,
                    );
                    (sx, sy, cov)
                })
                .collect();

            let tx0 = x0.saturating_sub(6);
            let ty0 = y0.saturating_sub(6);
            let tx1 = (x1 + 6).min(gm.w - 1);
            let ty1 = (y1 + 6).min(gm.h - 1);
            let mut bg_clean = Vec::new();
            let mut bg_any = Vec::new();
            for y in ty0..=ty1 {
                for x in tx0..=tx1 {
                    if gm.data[y * gm.w + x] == 0 {
                        bg_any.push((x, y));
                        if is_clean_bg(gm, x, y) {
                            bg_clean.push((x, y));
                        }
                    }
                }
            }
            let bg_src = if bg_clean.len() >= 4 { &bg_clean } else { &bg_any };
            let bg: Vec<(f32, f32)> = subsample_evenly(bg_src, 24)
                .into_iter()
                .map(|(x, y)| {
                    map_screen_pt(
                        screen_tf,
                        gm.ox as f32 + x as f32 + 0.5,
                        gm.oy as f32 + y as f32 + 0.5,
                    )
                })
                .collect();
            tiles.push(TextProbeTile { fg, bg });
        }
    }

    Some(TextProbe {
        node_id: node_id.to_string(),
        size,
        bold,
        effective_alpha,
        force_invisible: false,
        tiles,
        fallback_bg,
    })
}

pub(crate) fn prune_erased_probe_points(
    probes: &mut [TextProbe],
    surface_to_screen_tf: Transform,
    mode: ProbePruneMode<'_>,
) {
    let Some(inv_tf) = surface_to_screen_tf.invert() else {
        return;
    };
    let in_bounds = |sx: f32, sy: f32, w: u32, h: u32| -> bool {
        let (lx, ly) = map_screen_pt(inv_tf, sx, sy);
        let ix = lx.floor() as i32;
        let iy = ly.floor() as i32;
        ix >= 0 && iy >= 0 && ix < w as i32 && iy < h as i32
    };
    let in_alpha = |sx: f32, sy: f32, pm: &Pixmap, min_a: u8| -> bool {
        let (lx, ly) = map_screen_pt(inv_tf, sx, sy);
        let ix = lx.floor() as i32;
        let iy = ly.floor() as i32;
        if ix < 0 || iy < 0 || ix >= pm.width() as i32 || iy >= pm.height() as i32 {
            return false;
        }
        pm.pixels()[(iy as usize) * (pm.width() as usize) + (ix as usize)].alpha() >= min_a
    };
    let fg_visible = |sx: f32, sy: f32| -> bool {
        match mode {
            ProbePruneMode::Bounds(w, h) => in_bounds(sx, sy, w, h),
            ProbePruneMode::SurfaceMask { surface, .. } => in_alpha(sx, sy, surface, 1),
            ProbePruneMode::ClipMask(mask) => in_alpha(sx, sy, mask, 8),
        }
    };
    let bg_visible = |sx: f32, sy: f32| -> bool {
        match mode {
            ProbePruneMode::Bounds(w, h) => in_bounds(sx, sy, w, h),
            ProbePruneMode::SurfaceMask { surface, clip_bg } => {
                !clip_bg || in_bounds(sx, sy, surface.width(), surface.height())
            }
            ProbePruneMode::ClipMask(mask) => in_alpha(sx, sy, mask, 8),
        }
    };
    for probe in probes {
        if probe.force_invisible {
            continue;
        }
        let had_fg = probe.tiles.iter().any(|t| !t.fg.is_empty());
        for tile in &mut probe.tiles {
            tile.fg.retain(|&(sx, sy, _)| fg_visible(sx, sy));
            tile.bg.retain(|&(sx, sy)| bg_visible(sx, sy));
        }
        probe.fallback_bg.retain(|&(sx, sy)| bg_visible(sx, sy));
        probe.tiles.retain(|t| !t.fg.is_empty());
        if had_fg && probe.tiles.is_empty() && probe.effective_alpha < 0.05 {
            probe.force_invisible = true;
        }
    }
}

fn read_pixmap_rgb(pm: &Pixmap, sx: f32, sy: f32) -> Option<(u8, u8, u8)> {
    let ix = sx.floor() as i32;
    let iy = sy.floor() as i32;
    if ix < 0 || iy < 0 || ix >= pm.width() as i32 || iy >= pm.height() as i32 {
        return None;
    }
    let p = pm.pixels()[(iy as usize) * (pm.width() as usize) + (ix as usize)];
    let a = p.alpha();
    if a == 0 {
        return Some((0, 0, 0));
    }
    if a == 255 {
        return Some((p.red(), p.green(), p.blue()));
    }
    let inv = 255.0 / a as f32;
    Some((
        (p.red() as f32 * inv).round().clamp(0.0, 255.0) as u8,
        (p.green() as f32 * inv).round().clamp(0.0, 255.0) as u8,
        (p.blue() as f32 * inv).round().clamp(0.0, 255.0) as u8,
    ))
}

pub(crate) fn evaluate_text_probes(pixmap: &Pixmap, probes: &[TextProbe]) -> Vec<TextSample> {
    let mut out = Vec::with_capacity(probes.len());
    for probe in probes {
        if probe.force_invisible {
            out.push(TextSample {
                node_id: probe.node_id.clone(),
                size: probe.size,
                bold: probe.bold,
                effective_alpha: probe.effective_alpha,
                worst_ratio: 1.0,
                worst_fg_lum: 0.5,
                worst_bg_lum: 0.5,
            });
            continue;
        }
        let mut worst_ratio = f32::INFINITY;
        let mut worst_fg_lum = 0.0f32;
        let mut worst_bg_lum = 0.0f32;

        for tile in &probe.tiles {
            let bg_coords = if tile.bg.is_empty() { &probe.fallback_bg } else { &tile.bg };
            let mut bgs: Vec<BackdropPoint> = Vec::with_capacity(bg_coords.len());
            for &(sx, sy) in bg_coords {
                if let Some((r, g, b)) = read_pixmap_rgb(pixmap, sx, sy) {
                    bgs.push(BackdropPoint { r, g, b, lum: relative_luminance(r, g, b) });
                }
            }
            if bgs.is_empty() {
                continue;
            }
            bgs.sort_by(|a, b| a.lum.total_cmp(&b.lum));
            let nb = bgs.len();
            let bg_low = bgs[nb * 15 / 100];
            let bg_med = bgs[nb / 2];
            let bg_high = bgs[(nb * 85 / 100).min(nb - 1)];
            let uniform_bg = (bg_high.lum - bg_low.lum) < 0.25;

            let mut fg_lums: Vec<f32> = Vec::with_capacity(tile.fg.len());
            for &(sx, sy, cov) in &tile.fg {
                if let Some((or, og, ob)) = read_pixmap_rgb(pixmap, sx, sy) {
                    let (fr, fg_g, fb) = if cov < 235 && uniform_bg {
                        let c = (cov as f32 / 255.0).max(0.35);
                        (
                            ((or as f32 - (1.0 - c) * bg_med.r as f32) / c)
                                .round()
                                .clamp(0.0, 255.0) as u8,
                            ((og as f32 - (1.0 - c) * bg_med.g as f32) / c)
                                .round()
                                .clamp(0.0, 255.0) as u8,
                            ((ob as f32 - (1.0 - c) * bg_med.b as f32) / c)
                                .round()
                                .clamp(0.0, 255.0) as u8,
                        )
                    } else {
                        (or, og, ob)
                    };
                    fg_lums.push(relative_luminance(fr, fg_g, fb));
                }
            }
            if fg_lums.is_empty() {
                continue;
            }
            fg_lums.sort_by(|a, b| a.total_cmp(b));
            let fg_med = fg_lums[fg_lums.len() / 2];
            for bg_pt in [bg_low, bg_med, bg_high] {
                let ratio = contrast_ratio(fg_med, bg_pt.lum);
                if ratio < worst_ratio {
                    worst_ratio = ratio;
                    worst_fg_lum = fg_med;
                    worst_bg_lum = bg_pt.lum;
                }
            }
        }

        if worst_ratio.is_finite() {
            out.push(TextSample {
                node_id: probe.node_id.clone(),
                size: probe.size,
                bold: probe.bold,
                effective_alpha: probe.effective_alpha,
                worst_ratio,
                worst_fg_lum,
                worst_bg_lum,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrim_transform_treats_exact_90_deg_rotation_as_unresampled() {
        assert_eq!(classify_scrim_transform(Transform::identity()), (false, false));
        assert_eq!(classify_scrim_transform(Transform::from_rotate(90.0)), (false, false));
        assert_eq!(classify_scrim_transform(Transform::from_rotate(180.0)), (false, false));
        assert_eq!(classify_scrim_transform(Transform::from_rotate(270.0)), (false, false));
        assert_eq!(classify_scrim_transform(Transform::from_rotate(15.0)), (false, true));
        assert_eq!(classify_scrim_transform(Transform::from_scale(1.25, 1.0)), (true, false));
        assert_eq!(classify_scrim_transform(Transform::from_skew(0.2, 0.0)), (true, false));
    }
}
