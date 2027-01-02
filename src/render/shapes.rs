use cosmic_text::Color as CtColor;
use tiny_skia::{
    FillRule, GradientStop, LinearGradient, Paint, Path as SkPath, PathBuilder, Pixmap,
    PixmapPaint, Point, PremultipliedColorU8, RadialGradient, SpreadMode, Stroke, Transform,
};

use crate::dsl::{Align, Background, BoxProps, Color, FontWeight, FrameKind, SealStyle};
use crate::font::{FontCtx, TextStyle};
use crate::layout::RectF;

use super::cache::resize_rgba_premul_safe;
use super::color::{
    build_oklab_ramp_256, expand_oklab_gradient_stops, ign_dither, pixmap_to_rgba, rgba_to_pixmap,
    sample_ramp_256, to_sk_color,
};
use super::filters::{apply_filter, FilterCtx};
use super::text::blend_glyph_pixel;

pub(crate) fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<SkPath> {
    let r = radius.min(w * 0.5).min(h * 0.5).max(0.0);
    let mut pb = PathBuilder::new();
    if r <= 0.01 {
        pb.push_rect(tiny_skia::Rect::from_xywh(x, y, w, h)?);
        return pb.finish();
    }
    // Cubic Bezier circle approximation constant.
    let k = r * 0.5522848;
    let x2 = x + w;
    let y2 = y + h;

    pb.move_to(x + r, y);
    pb.line_to(x2 - r, y);
    pb.cubic_to(x2 - r + k, y, x2, y + r - k, x2, y + r);
    pb.line_to(x2, y2 - r);
    pb.cubic_to(x2, y2 - r + k, x2 - r + k, y2, x2 - r, y2);
    pb.line_to(x + r, y2);
    pb.cubic_to(x + r - k, y2, x, y2 - r + k, x, y2 - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

pub(crate) fn arch_path(w: f32, h: f32) -> Option<SkPath> {
    let r = (w * 0.5).min(h);
    let k = r * 0.5522848;
    let mut pb = PathBuilder::new();
    pb.move_to(0.0, h);
    pb.line_to(0.0, r);
    pb.cubic_to(0.0, r - k, w * 0.5 - k, 0.0, w * 0.5, 0.0);
    pb.cubic_to(w * 0.5 + k, 0.0, w, r - k, w, r);
    pb.line_to(w, h);
    pb.close();
    pb.finish()
}

/// Fill a rectangular region directly with an Oklab perceptual gradient + ±0.5 LSB IGN dithering
/// to eliminate 8-bit contour banding on dark posters and muddy sRGB midpoints.
fn fill_rect_gradient_dithered(target: &mut Pixmap, bg: &Background, rect: RectF) {
    let tw = target.width() as i32;
    let th = target.height() as i32;
    let x0 = (rect.x.floor() as i32).clamp(0, tw);
    let y0 = (rect.y.floor() as i32).clamp(0, th);
    let x1 = (rect.right().ceil() as i32).clamp(0, tw);
    let y1 = (rect.bottom().ceil() as i32).clamp(0, th);
    if x1 <= x0 || y1 <= y0 {
        return;
    }

    match bg {
        Background::LinearGrad { colors, angle_deg } if colors.len() >= 2 => {
            let ramp = build_oklab_ramp_256(colors);
            let rad = angle_deg.to_radians();
            let dx = rad.sin();
            let dy = -rad.cos();
            let half = (rect.w * dx.abs() + rect.h * dy.abs()).max(1.0) * 0.5;
            let inv_span = 1.0 / (2.0 * half);
            let cx = rect.x + rect.w * 0.5;
            let cy = rect.y + rect.h * 0.5;
            let pixels = target.pixels_mut();
            let tw_u = tw as usize;

            for y in y0..y1 {
                let py = y as f32 + 0.5 - cy;
                let row_off = (y as usize) * tw_u;
                for x in x0..x1 {
                    let px = x as f32 + 0.5 - cx;
                    let t = ((px * dx + py * dy + half) * inv_span).clamp(0.0, 1.0);
                    let (rf, gf, bf, af) = sample_ramp_256(&ramp, t);
                    let a = af.round().clamp(0.0, 255.0) as u8;
                    if a == 0 {
                        continue;
                    }
                    let idx = row_off + x as usize;
                    let d = ign_dither(x as u32, y as u32);
                    if a == 255 {
                        let r = (rf + d).round().clamp(0.0, 255.0) as u8;
                        let g = (gf + d).round().clamp(0.0, 255.0) as u8;
                        let b = (bf + d).round().clamp(0.0, 255.0) as u8;
                        if let Some(pm) = PremultipliedColorU8::from_rgba(r, g, b, 255) {
                            pixels[idx] = pm;
                        }
                    } else {
                        let sa = a as f32 / 255.0;
                        let inv_a = 1.0 - sa;
                        let dst = pixels[idx];
                        let out_r = (rf * sa + dst.red() as f32 * inv_a + d).round().clamp(0.0, 255.0) as u8;
                        let out_g = (gf * sa + dst.green() as f32 * inv_a + d).round().clamp(0.0, 255.0) as u8;
                        let out_b = (bf * sa + dst.blue() as f32 * inv_a + d).round().clamp(0.0, 255.0) as u8;
                        let out_a = (af + dst.alpha() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
                        if let Some(pm) = PremultipliedColorU8::from_rgba(
                            out_r.min(out_a),
                            out_g.min(out_a),
                            out_b.min(out_a),
                            out_a,
                        ) {
                            pixels[idx] = pm;
                        }
                    }
                }
            }
        }
        Background::RadialGrad { colors, cx, cy, radius } if colors.len() >= 2 => {
            let ramp = build_oklab_ramp_256(colors);
            let center_x = rect.x + rect.w * cx;
            let center_y = rect.y + rect.h * cy;
            let inv_r = 1.0 / (rect.w.max(rect.h) * radius).max(1.0);
            let pixels = target.pixels_mut();
            let tw_u = tw as usize;

            for y in y0..y1 {
                let dy = y as f32 + 0.5 - center_y;
                let dy2 = dy * dy;
                let row_off = (y as usize) * tw_u;
                for x in x0..x1 {
                    let dx = x as f32 + 0.5 - center_x;
                    let t = ((dx * dx + dy2).sqrt() * inv_r).clamp(0.0, 1.0);
                    let (rf, gf, bf, af) = sample_ramp_256(&ramp, t);
                    let a = af.round().clamp(0.0, 255.0) as u8;
                    if a == 0 {
                        continue;
                    }
                    let idx = row_off + x as usize;
                    let d = ign_dither(x as u32, y as u32);
                    if a == 255 {
                        let r = (rf + d).round().clamp(0.0, 255.0) as u8;
                        let g = (gf + d).round().clamp(0.0, 255.0) as u8;
                        let b = (bf + d).round().clamp(0.0, 255.0) as u8;
                        if let Some(pm) = PremultipliedColorU8::from_rgba(r, g, b, 255) {
                            pixels[idx] = pm;
                        }
                    } else {
                        let sa = a as f32 / 255.0;
                        let inv_a = 1.0 - sa;
                        let dst = pixels[idx];
                        let out_r = (rf * sa + dst.red() as f32 * inv_a + d).round().clamp(0.0, 255.0) as u8;
                        let out_g = (gf * sa + dst.green() as f32 * inv_a + d).round().clamp(0.0, 255.0) as u8;
                        let out_b = (bf * sa + dst.blue() as f32 * inv_a + d).round().clamp(0.0, 255.0) as u8;
                        let out_a = (af + dst.alpha() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
                        if let Some(pm) = PremultipliedColorU8::from_rgba(
                            out_r.min(out_a),
                            out_g.min(out_a),
                            out_b.min(out_a),
                            out_a,
                        ) {
                            pixels[idx] = pm;
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn fill_background(target: &mut Pixmap, path: &SkPath, bg: &Background, rect: RectF) {
    fill_background_with_radius(target, path, bg, rect, -1.0);
}

pub(crate) fn fill_background_with_radius(
    target: &mut Pixmap,
    path: &SkPath,
    bg: &Background,
    rect: RectF,
    radius_hint: f32,
) {
    // Use direct dithered Oklab gradient fill for sharp rectangles (e.g. canvas backgrounds, cards with r=0)
    // to completely eliminate 8-bit banding and muddy sRGB midpoints.
    if (0.0..=0.01).contains(&radius_hint)
        && matches!(bg, Background::LinearGrad { .. } | Background::RadialGrad { .. })
    {
        fill_rect_gradient_dithered(target, bg, rect);
        return;
    }

    let mut paint = Paint { anti_alias: true, ..Paint::default() };
    match bg {
        Background::Solid(c) => paint.set_color(to_sk_color(*c)),
        Background::LinearGrad { colors, angle_deg } => {
            let rad = angle_deg.to_radians();
            // CSS linear-gradient convention: 0deg = up, 90deg = right, 135deg = bottom-right.
            let dx = rad.sin();
            let dy = -rad.cos();
            let half = (rect.w * dx.abs() + rect.h * dy.abs()) * 0.5;
            let cx = rect.x + rect.w * 0.5;
            let cy = rect.y + rect.h * 0.5;
            let p0 = Point::from_xy(cx - dx * half, cy - dy * half);
            let p1 = Point::from_xy(cx + dx * half, cy + dy * half);
            let stops = expand_oklab_gradient_stops(colors, 8);
            if let Some(shader) =
                LinearGradient::new(p0, p1, stops, SpreadMode::Pad, Transform::identity())
            {
                paint.shader = shader;
            } else if let Some(first) = colors.first() {
                paint.set_color(to_sk_color(*first));
            }
        }
        Background::RadialGrad { colors, cx, cy, radius } => {
            let center = Point::from_xy(rect.x + rect.w * cx, rect.y + rect.h * cy);
            let r_px = (rect.w.max(rect.h) * radius).max(1.0);
            let stops = expand_oklab_gradient_stops(colors, 8);
            if let Some(shader) =
                RadialGradient::new(center, center, r_px, stops, SpreadMode::Pad, Transform::identity())
            {
                paint.shader = shader;
            } else if let Some(first) = colors.first() {
                paint.set_color(to_sk_color(*first));
            }
        }
    }
    target.fill_path(path, &paint, FillRule::Winding, Transform::identity(), None);
}

pub(crate) fn draw_box(target: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, bp: &BoxProps) {
    draw_box_bg_only(target, x, y, w, h, bp, bp.radius);
    draw_box_border_only(target, x, y, w, h, bp);
}

pub(crate) fn draw_box_bg_only(
    target: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    bp: &BoxProps,
    radius: f32,
) {
    let Some(bg) = &bp.bg else {
        return;
    };
    let Some(path) = rounded_rect_path(x, y, w, h, radius) else {
        return;
    };
    fill_background_with_radius(target, &path, bg, RectF { x, y, w, h }, radius);
}

/// Stroke box border with crisp `.floor() + 0.5` pixel snapping for 1px hairlines.
pub(crate) fn draw_box_border_only(
    target: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    bp: &BoxProps,
) {
    let Some(border) = bp.border else {
        return;
    };
    let inset = border.width * 0.5;
    let is_hairline = border.width <= 1.5;
    let (bx, by, bw, bh, br) = if is_hairline && bp.radius <= 0.01 {
        let sx0 = x.floor() + 0.5;
        let sy0 = y.floor() + 0.5;
        let sx1 = (x + w).floor() - 0.5;
        let sy1 = (y + h).floor() - 0.5;
        (sx0, sy0, (sx1 - sx0).max(0.0), (sy1 - sy0).max(0.0), 0.0)
    } else if is_hairline {
        let rx = x.round();
        let ry = y.round();
        let rw = w.round().max(1.0);
        let rh = h.round().max(1.0);
        (
            rx + inset,
            ry + inset,
            (rw - border.width).max(0.0),
            (rh - border.width).max(0.0),
            (bp.radius - inset).max(0.0),
        )
    } else {
        (
            x + inset,
            y + inset,
            (w - border.width).max(0.0),
            (h - border.width).max(0.0),
            (bp.radius - inset).max(0.0),
        )
    };
    if let Some(bpath) = rounded_rect_path(bx, by, bw, bh, br) {
        let mut paint = Paint::default();
        paint.set_color(to_sk_color(border.color));
        paint.anti_alias = true;
        let stroke = Stroke { width: border.width, ..Default::default() };
        target.stroke_path(&bpath, &paint, &stroke, Transform::identity(), None);
    }
}

pub(crate) fn draw_mark_pill(target: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, color: Color) {
    if w < 1.0 || h < 1.0 {
        return;
    }
    let pad_x = 6.0;
    let inset_y = (h * 0.03).clamp(0.0, 2.0);
    if let Some(path) = rounded_rect_path(
        x - pad_x,
        y + inset_y,
        w + pad_x * 2.0,
        (h - inset_y * 2.0).max(4.0),
        6.0,
    ) {
        let mut paint = Paint::default();
        paint.set_color(to_sk_color(color));
        paint.anti_alias = true;
        target.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_qr(
    target: &mut Pixmap,
    rect: RectF,
    content: &str,
    color: Color,
    bg: Option<Color>,
    dots: bool,
    quiet: u32,
    radius: f32,
) -> Result<(), String> {
    let matrix = crate::qr::encode(content)?;
    let side = rect.w.min(rect.h).max(1.0);
    let ox = rect.x + (rect.w - side) * 0.5;
    let oy = rect.y + (rect.h - side) * 0.5;

    if let Some(bg_col) = bg {
        if let Some(bp) = rounded_rect_path(ox, oy, side, side, radius) {
            let mut paint = Paint::default();
            paint.set_color(to_sk_color(bg_col));
            paint.anti_alias = true;
            target.fill_path(&bp, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }

    let total_mods = matrix.size + (quiet as usize) * 2;
    let cell = side / total_mods as f32;
    let mut paint = Paint::default();
    paint.set_color(to_sk_color(color));
    paint.anti_alias = dots;

    for my in 0..matrix.size {
        for mx in 0..matrix.size {
            if !matrix.get(mx, my) {
                continue;
            }
            let px = ox + (mx + quiet as usize) as f32 * cell;
            let py = oy + (my + quiet as usize) as f32 * cell;
            let in_finder = (mx < 7 && my < 7)
                || (mx >= matrix.size - 7 && my < 7)
                || (mx < 7 && my >= matrix.size - 7);
            if dots && !in_finder {
                let r = cell * 0.42;
                let cx = px + cell * 0.5;
                let cy = py + cell * 0.5;
                if let Some(dp) = rounded_rect_path(cx - r, cy - r, r * 2.0, r * 2.0, r) {
                    target.fill_path(&dp, &paint, FillRule::Winding, Transform::identity(), None);
                }
            } else {
                let x0 = px.floor();
                let y0 = py.floor();
                let x1 = (px + cell).ceil();
                let y1 = (py + cell).ceil();
                if let Some(rp) = rounded_rect_path(x0, y0, (x1 - x0).max(1.0), (y1 - y0).max(1.0), 0.0) {
                    target.fill_path(&rp, &paint, FillRule::Winding, Transform::identity(), None);
                }
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_seal(
    target: &mut Pixmap,
    rect: RectF,
    content: &str,
    color: Color,
    style: SealStyle,
    radius: f32,
    rough: bool,
    font_ctx: &mut FontCtx,
) -> Result<(), String> {
    let side = rect.w.min(rect.h).max(16.0);
    let lw = side.ceil() as u32;
    let mut local = Pixmap::new(lw, lw).ok_or("failed allocating seal surface")?;
    let pad = (side * 0.11).max(2.0);
    let border_w = (side * 0.07).clamp(1.5, 4.0);

    match style {
        SealStyle::Baiwen => {
            if let Some(path) = rounded_rect_path(0.0, 0.0, side, side, radius) {
                let mut paint = Paint::default();
                paint.set_color(to_sk_color(color));
                paint.anti_alias = true;
                local.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
            }
        }
        SealStyle::Zhuwen => {
            let inset = border_w * 0.5;
            if let Some(path) =
                rounded_rect_path(inset, inset, side - border_w, side - border_w, radius)
            {
                let mut paint = Paint::default();
                paint.set_color(to_sk_color(color));
                paint.anti_alias = true;
                let st = Stroke { width: border_w, ..Default::default() };
                local.stroke_path(&path, &paint, &st, Transform::identity(), None);
            }
        }
    }

    let chars: Vec<char> = content.chars().filter(|c| !c.is_whitespace()).take(4).collect();
    if !chars.is_empty() {
        let inner = (side - pad * 2.0).max(8.0);
        // Traditional chop layout (right-to-left, top-to-bottom):
        // 1 char: centered; 2 chars: single vertical column; 3-4 chars: 2x2 grid reading right col then left col.
        type SealCell = (char, f32, f32, f32, f32);
        let (cells, font_sz): (Vec<SealCell>, f32) = match chars.len() {
            1 => (vec![(chars[0], pad, pad, inner, inner)], inner * 0.82),
            2 => {
                let ch_h = inner * 0.5;
                (
                    vec![
                        (chars[0], pad, pad, inner, ch_h),
                        (chars[1], pad, pad + ch_h, inner, ch_h),
                    ],
                    ch_h * 0.86,
                )
            }
            _ => {
                let half = inner * 0.5;
                let slots = [
                    (pad + half, pad),        // top-right
                    (pad + half, pad + half), // bottom-right
                    (pad, pad),               // top-left
                    (pad, pad + half),        // bottom-left
                ];
                let list = chars
                    .iter()
                    .enumerate()
                    .map(|(i, &ch)| (ch, slots[i].0, slots[i].1, half, half))
                    .collect();
                (list, half * 0.86)
            }
        };

        let glyph_col = match style {
            SealStyle::Baiwen => CtColor::rgba(250, 248, 242, 245),
            SealStyle::Zhuwen => CtColor::rgba(color.r, color.g, color.b, color.a),
        };
        let glyph_alpha_scale = glyph_col.a() as f32 / 255.0;
        let tw = local.width() as i32;
        let th = local.height() as i32;
        let pixels = local.pixels_mut();

        for (ch, cx, cy, cw, ch_h) in cells {
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            let ts = TextStyle {
                size: font_sz.max(8.0),
                line_height: 1.0,
                weight: FontWeight::Bold,
                serif: true,
                tracking: 0.0,
                align: Align::Start,
                font: None,
                accent: None,
                balance: false,
                vertical: false,
                pangu: false,
            };
            if let Ok(shaped) = font_ctx.shape_styled(s, ts, None) {
                for run in shaped.buffer.layout_runs() {
                    let ox = (cx + (cw - run.line_w) * 0.5).round() as i32;
                    let oy = (cy + (ch_h - font_sz) * 0.5).round() as i32;
                    for g in run.glyphs.iter() {
                        let phys = g.physical((0.0, 0.0), 1.0);
                        font_ctx.swash_cache.with_pixels(
                            &mut font_ctx.font_system,
                            phys.cache_key,
                            glyph_col,
                            |px, py, c| {
                                let a = (c.a() as f32 * glyph_alpha_scale)
                                    .round()
                                    .clamp(0.0, 255.0) as u8;
                                blend_glyph_pixel(
                                    pixels,
                                    tw,
                                    th,
                                    ox + phys.x + px,
                                    oy + run.line_y as i32 + phys.y + py,
                                    CtColor::rgba(c.r(), c.g(), c.b(), a),
                                );
                            },
                        );
                    }
                }
            }
        }
    }

    // Optional restrained stone-carved weathered texture near outer edges.
    if rough {
        let w_u = local.width();
        let h_u = local.height();
        for (idx, p) in local.pixels_mut().iter_mut().enumerate() {
            let a = p.alpha();
            if a == 0 {
                continue;
            }
            let x = idx as u32 % w_u;
            let y = idx as u32 / w_u;
            let edge = x.min(y).min(w_u.saturating_sub(1 + x)).min(h_u.saturating_sub(1 + y));
            let mut h = x.wrapping_mul(2654435761).wrapping_add(y.wrapping_mul(2246822519));
            h = (h ^ (h >> 13)).wrapping_mul(3266489917);
            h ^= h >> 16;
            let rnd = (h & 0xff) as f32 / 255.0;
            let keep = if edge <= 1 && rnd < 0.28 {
                0.35
            } else if rnd < 0.06 {
                0.78
            } else {
                1.0
            };
            if keep < 0.999 {
                let na = (a as f32 * keep).round() as u8;
                let nr = (p.red() as f32 * keep).round().min(na as f32) as u8;
                let ng = (p.green() as f32 * keep).round().min(na as f32) as u8;
                let nb = (p.blue() as f32 * keep).round().min(na as f32) as u8;
                if let Some(np) = PremultipliedColorU8::from_rgba(nr, ng, nb, na) {
                    *p = np;
                }
            }
        }
    }

    let ox = (rect.x + (rect.w - side) * 0.5).round() as i32;
    let oy = (rect.y + (rect.h - side) * 0.5).round() as i32;
    target.draw_pixmap(ox, oy, local.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_sparkline(
    target: &mut Pixmap,
    rect: RectF,
    values: &[f32],
    color: Color,
    fill: Option<Color>,
    stroke_w: f32,
    dots: bool,
    smooth: bool,
) {
    if values.len() < 2 || rect.w < 4.0 || rect.h < 4.0 {
        return;
    }
    let pad = stroke_w.max(4.0);
    let inner_w = (rect.w - pad * 2.0).max(1.0);
    let inner_h = (rect.h - pad * 2.0).max(1.0);
    let min_v = values.iter().copied().fold(f32::INFINITY, f32::min);
    let max_v = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let span = max_v - min_v;
    let denom = (values.len() - 1) as f32;

    let pts: Vec<(f32, f32)> = values
        .iter()
        .enumerate()
        .map(|(i, &v)| {
            let px = rect.x + pad + (i as f32 / denom) * inner_w;
            let norm = if span.abs() < 1e-6 { 0.5 } else { (v - min_v) / span };
            let py = rect.y + pad + (1.0 - norm) * inner_h;
            (px, py)
        })
        .collect();

    let build_curve = |pb: &mut PathBuilder| {
        pb.move_to(pts[0].0, pts[0].1);
        if smooth && pts.len() >= 3 {
            // Centripetal-style Catmull-Rom cubic spline so the curve passes through every data dot.
            let n = pts.len();
            for i in 0..(n - 1) {
                let p0 = if i == 0 { pts[0] } else { pts[i - 1] };
                let p1 = pts[i];
                let p2 = pts[i + 1];
                let p3 = if i + 2 < n { pts[i + 2] } else { pts[n - 1] };
                let c1x = p1.0 + (p2.0 - p0.0) / 6.0;
                let c1y = (p1.1 + (p2.1 - p0.1) / 6.0).clamp(rect.y + pad, rect.y + rect.h - pad);
                let c2x = p2.0 - (p3.0 - p1.0) / 6.0;
                let c2y = (p2.1 - (p3.1 - p1.1) / 6.0).clamp(rect.y + pad, rect.y + rect.h - pad);
                pb.cubic_to(c1x, c1y, c2x, c2y, p2.0, p2.1);
            }
        } else {
            for &(px, py) in &pts[1..] {
                pb.line_to(px, py);
            }
        }
    };

    // Optional soft vertical gradient area fill flush to the bottom baseline of the sparkline rect.
    if let Some(fc) = fill {
        let mut apb = PathBuilder::new();
        build_curve(&mut apb);
        let base_y = rect.y + rect.h;
        apb.line_to(pts.last().unwrap().0, base_y);
        apb.line_to(pts[0].0, base_y);
        apb.close();
        if let Some(apath) = apb.finish() {
            let mut paint = Paint { anti_alias: true, ..Paint::default() };
            let stops = vec![
                GradientStop::new(0.0, to_sk_color(fc)),
                GradientStop::new(1.0, to_sk_color(Color { a: 0, ..fc })),
            ];
            if let Some(shader) = LinearGradient::new(
                Point::from_xy(rect.x, rect.y + pad),
                Point::from_xy(rect.x, base_y),
                stops,
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                paint.shader = shader;
            } else {
                paint.set_color(to_sk_color(fc));
            }
            target.fill_path(&apath, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }

    let mut lpb = PathBuilder::new();
    build_curve(&mut lpb);
    if let Some(lpath) = lpb.finish() {
        let mut paint = Paint::default();
        paint.set_color(to_sk_color(color));
        paint.anti_alias = true;
        let st = Stroke {
            width: stroke_w,
            line_cap: tiny_skia::LineCap::Round,
            line_join: tiny_skia::LineJoin::Round,
            ..Default::default()
        };
        target.stroke_path(&lpath, &paint, &st, Transform::identity(), None);
    }

    if dots {
        let mut paint = Paint::default();
        paint.set_color(to_sk_color(color));
        paint.anti_alias = true;
        if pts.len() <= 14 {
            for &(px, py) in &pts[..pts.len() - 1] {
                let r = (stroke_w * 0.95).max(2.0);
                if let Some(dp) = rounded_rect_path(px - r, py - r, r * 2.0, r * 2.0, r) {
                    target.fill_path(&dp, &paint, FillRule::Winding, Transform::identity(), None);
                }
            }
        }
        let &(lx, ly) = pts.last().unwrap();
        let er = (stroke_w * 1.5).max(3.5);
        if let Some(ep) = rounded_rect_path(lx - er, ly - er, er * 2.0, er * 2.0, er) {
            target.fill_path(&ep, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }
}

pub(crate) fn apply_device_frame(
    pm: &mut Pixmap,
    kind: FrameKind,
    bg_opt: Option<Color>,
) -> Result<(), String> {
    let w = pm.width();
    let h = pm.height();
    if w < 32 || h < 32 {
        return Ok(());
    }
    let wf = w as f32;
    let hf = h as f32;
    let src = pixmap_to_rgba(pm);
    let mut framed = Pixmap::new(w, h).ok_or("failed allocating frame surface")?;

    match kind {
        FrameKind::Mac | FrameKind::Browser => {
            let radius = 12.0f32.min(wf * 0.08);
            let bar_h = if kind == FrameKind::Browser {
                (hf * 0.09).clamp(32.0, 44.0).round()
            } else {
                (hf * 0.065).clamp(24.0, 34.0).round()
            };
            let chrome_bg = bg_opt.unwrap_or(Color { r: 30, g: 32, b: 38, a: 255 });
            if let Some(bg_path) = rounded_rect_path(0.0, 0.0, wf, hf, radius) {
                let mut paint = Paint::default();
                paint.set_color(to_sk_color(chrome_bg));
                paint.anti_alias = true;
                framed.fill_path(&bg_path, &paint, FillRule::Winding, Transform::identity(), None);
            }
            let dot_r = (bar_h * 0.16).clamp(3.0, 5.5);
            let dot_y = bar_h * 0.5;
            let dot_colors = [
                Color { r: 239, g: 95, b: 86, a: 220 },
                Color { r: 245, g: 189, b: 68, a: 220 },
                Color { r: 96, g: 196, b: 84, a: 220 },
            ];
            for (i, dc) in dot_colors.iter().enumerate() {
                let cx = 16.0 + i as f32 * (dot_r * 3.1);
                if let Some(dp) =
                    rounded_rect_path(cx - dot_r, dot_y - dot_r, dot_r * 2.0, dot_r * 2.0, dot_r)
                {
                    let mut paint = Paint::default();
                    paint.set_color(to_sk_color(*dc));
                    paint.anti_alias = true;
                    framed.fill_path(&dp, &paint, FillRule::Winding, Transform::identity(), None);
                }
            }
            if kind == FrameKind::Browser {
                let pill_w = (wf * 0.44).max(80.0);
                let pill_h = (bar_h * 0.52).clamp(14.0, 24.0);
                let px = (wf - pill_w) * 0.5;
                let py = (bar_h - pill_h) * 0.5;
                if let Some(pp) = rounded_rect_path(px, py, pill_w, pill_h, pill_h * 0.5) {
                    let mut paint = Paint::default();
                    paint.set_color(to_sk_color(Color { r: 255, g: 255, b: 255, a: 24 }));
                    paint.anti_alias = true;
                    framed.fill_path(&pp, &paint, FillRule::Winding, Transform::identity(), None);
                }
            }
            let vp_h = (h as f32 - bar_h).round().max(1.0) as u32;
            let content_img = resize_rgba_premul_safe(&src, w, vp_h);
            let content_pm = rgba_to_pixmap(&content_img)?;
            framed.draw_pixmap(
                0,
                bar_h as i32,
                content_pm.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
            apply_filter(
                &mut framed,
                &crate::dsl::Filter::Round(radius),
                FilterCtx::local_only(std::path::Path::new("."), w, h),
            )?;
            if let Some(rim) = rounded_rect_path(0.5, 0.5, wf - 1.0, hf - 1.0, radius) {
                let mut paint = Paint::default();
                paint.set_color(to_sk_color(Color { r: 255, g: 255, b: 255, a: 45 }));
                paint.anti_alias = true;
                let st = Stroke { width: 1.0, ..Default::default() };
                framed.stroke_path(&rim, &paint, &st, Transform::identity(), None);
            }
        }
        FrameKind::Phone => {
            let bezel = (wf.min(hf) * 0.045).clamp(6.0, 14.0);
            let outer_r = (wf.min(hf) * 0.14).clamp(18.0, 42.0);
            let inner_r = (outer_r - bezel * 0.7).max(6.0);
            let chrome_bg = bg_opt.unwrap_or(Color { r: 20, g: 20, b: 24, a: 255 });
            if let Some(outer) = rounded_rect_path(0.0, 0.0, wf, hf, outer_r) {
                let mut paint = Paint::default();
                paint.set_color(to_sk_color(chrome_bg));
                paint.anti_alias = true;
                framed.fill_path(&outer, &paint, FillRule::Winding, Transform::identity(), None);
            }
            let iw = (wf - bezel * 2.0).round().max(1.0) as u32;
            let ih = (hf - bezel * 2.0).round().max(1.0) as u32;
            let inner_img = resize_rgba_premul_safe(&src, iw, ih);
            let mut inner_pm = rgba_to_pixmap(&inner_img)?;
            apply_filter(
                &mut inner_pm,
                &crate::dsl::Filter::Round(inner_r),
                FilterCtx::local_only(std::path::Path::new("."), iw, ih),
            )?;
            framed.draw_pixmap(
                bezel.round() as i32,
                bezel.round() as i32,
                inner_pm.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
            let pill_w = (iw as f32 * 0.28).clamp(28.0, 76.0);
            let pill_h = (bezel * 1.1).clamp(7.0, 14.0);
            let px = (wf - pill_w) * 0.5;
            let py = bezel + (pill_h * 0.65);
            if let Some(ip) = rounded_rect_path(px, py, pill_w, pill_h, pill_h * 0.5) {
                let mut paint = Paint::default();
                paint.set_color(to_sk_color(chrome_bg));
                paint.anti_alias = true;
                framed.fill_path(&ip, &paint, FillRule::Winding, Transform::identity(), None);
            }
            if let Some(rim) = rounded_rect_path(0.75, 0.75, wf - 1.5, hf - 1.5, outer_r) {
                let mut paint = Paint::default();
                paint.set_color(to_sk_color(Color { r: 255, g: 255, b: 255, a: 52 }));
                paint.anti_alias = true;
                let st = Stroke { width: 1.5, ..Default::default() };
                framed.stroke_path(&rim, &paint, &st, Transform::identity(), None);
            }
        }
    }

    *pm = framed;
    Ok(())
}
