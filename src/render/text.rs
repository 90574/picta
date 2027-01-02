use cosmic_text::Color as CtColor;
use tiny_skia::{Pixmap, PremultipliedColorU8, Transform};

use crate::asset::pick_auto_text_color;
use crate::dsl::{Align, Color, Filter, FontWeight, TextColor};
use crate::font::{compute_glyph_offsets, FontCtx, ShapedText, TextStyle};
use crate::layout::{RectF, ResolvedNode};

use super::color::sample_linear_grad;
use super::filters::edt_2d;
use super::probe_pass::{
    extract_text_probe, paint_text_scrim, sample_backdrop_stats, TextProbe,
};
use super::shapes::draw_mark_pill;

pub(crate) struct GlyphMask {
    pub(crate) ox: i32,
    pub(crate) oy: i32,
    pub(crate) w: usize,
    pub(crate) h: usize,
    pub(crate) data: Vec<u8>,
}

impl GlyphMask {
    pub(crate) fn new(ox: i32, oy: i32, w: usize, h: usize) -> Self {
        Self {
            ox,
            oy,
            w: w.max(1),
            h: h.max(1),
            data: vec![0u8; w.max(1) * h.max(1)],
        }
    }

    #[inline]
    pub(crate) fn record(&mut self, px: i32, py: i32, cov: u8) {
        let lx = px - self.ox;
        let ly = py - self.oy;
        if lx >= 0 && (lx as usize) < self.w && ly >= 0 && (ly as usize) < self.h {
            let idx = ly as usize * self.w + lx as usize;
            if cov > self.data[idx] {
                self.data[idx] = cov;
            }
        }
    }
}

#[inline]
pub(crate) fn blend_glyph_pixel(
    pixels: &mut [PremultipliedColorU8],
    tw: i32,
    th: i32,
    tx: i32,
    ty: i32,
    c: CtColor,
) {
    let a = c.a();
    if a == 0 || tx < 0 || tx >= tw || ty < 0 || ty >= th {
        return;
    }
    let src_a = a as f32 / 255.0;
    let sr = c.r() as f32 * src_a;
    let sg = c.g() as f32 * src_a;
    let sb = c.b() as f32 * src_a;
    let inv_a = 1.0 - src_a;
    let idx = (ty * tw + tx) as usize;
    let dst = pixels[idx];
    let out_r = (sr + dst.red() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
    let out_g = (sg + dst.green() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
    let out_b = (sb + dst.blue() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
    let out_a = (a as f32 + dst.alpha() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
    if let Some(pm) = PremultipliedColorU8::from_rgba(
        out_r.min(out_a),
        out_g.min(out_a),
        out_b.min(out_a),
        out_a,
    ) {
        pixels[idx] = pm;
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_text_node(
    target: &mut Pixmap,
    rnode: &ResolvedNode,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    content: &str,
    size: f32,
    balance: bool,
    vertical: bool,
    pangu: bool,
    color: &TextColor,
    accent: Option<Color>,
    mark: Option<Color>,
    stroke: Option<(Color, f32)>,
    outline_only: bool,
    weight: FontWeight,
    serif: bool,
    tracking: f32,
    align: Align,
    font: Option<&str>,
    line_height: f32,
    font_ctx: &mut FontCtx,
    text_probes: &mut Vec<TextProbe>,
    backdrop_ref: Option<(&Pixmap, f32, f32)>,
    effective_opacity: f32,
    screen_tf: Transform,
    defer_scrim: bool,
    doc_scale: f32,
) -> Result<(), String> {
    let bg_arg = backdrop_ref.map(|(bg, ox, oy)| (bg, RectF { x: x + ox, y: y + oy, w, h }));
    let backdrop = sample_backdrop_stats(target, RectF { x, y, w, h }, bg_arg);
    let (resolved_color, text_grad, sample_colors) = match color {
        TextColor::Fixed(c) => (*c, None, vec![*c]),
        TextColor::Grad { colors, angle_deg } => {
            let rep = colors.first().copied().unwrap_or(Color::WHITE);
            let stops = if colors.is_empty() { vec![Color::WHITE] } else { colors.clone() };
            (rep, Some((colors.as_slice(), *angle_deg)), stops)
        }
        TextColor::Auto => {
            let c = pick_auto_text_color(backdrop.median.lum);
            (c, None, vec![c])
        }
    };
    let node_opacity = effective_opacity.clamp(0.0, 1.0);
    let min_color_a = sample_colors
        .iter()
        .map(|c| c.a as f32 / 255.0)
        .fold(1.0f32, f32::min);
    let effective_alpha = (min_color_a * node_opacity).clamp(0.0, 1.0);

    if !defer_scrim {
        if let Some(Filter::Scrim(strength)) = rnode
            .node
            .common
            .filters
            .iter()
            .find(|f| matches!(f, Filter::Scrim(_)))
        {
            let logical_size = size / doc_scale.max(0.25);
            let is_large = logical_size >= 24.0 || (weight.is_bold() && logical_size >= 18.67);
            paint_text_scrim(
                target,
                RectF { x, y, w, h },
                &sample_colors,
                node_opacity,
                is_large,
                *strength,
                backdrop,
                Transform::identity(),
            );
        }
    }

    let ox_box = x.round() as i32;
    let oy_box = y.round() as i32;
    let mut gmask = if !rnode.node.common.decorative {
        Some(GlyphMask::new(
            ox_box,
            oy_box,
            w.ceil().max(1.0) as usize,
            h.ceil().max(1.0) as usize,
        ))
    } else {
        None
    };

    let ts = TextStyle {
        size,
        line_height,
        weight,
        serif,
        tracking,
        align,
        font,
        accent,
        balance,
        vertical,
        pangu,
    };

    let mark_color = mark.unwrap_or_else(|| {
        accent
            .map(|c| Color { a: 76, ..c })
            .unwrap_or(Color { r: 253, g: 224, b: 71, a: 136 })
    });
    let ct_col = CtColor::rgba(resolved_color.r, resolved_color.g, resolved_color.b, resolved_color.a);

    if vertical {
        let shaped_v_owned;
        let shaped_v = match rnode.shaped_vertical.as_deref() {
            Some(v) => v,
            None => {
                shaped_v_owned = font_ctx.shape_vertical(content, ts, Some(h.max(1.0)))?;
                &shaped_v_owned
            }
        };
        for cell in &shaped_v.cells {
            if cell.mark {
                draw_mark_pill(target, x + cell.x, y + cell.y, cell.col_w, cell.cell_h, mark_color);
            }
        }
        let tw = target.width() as i32;
        let th = target.height() as i32;
        let pixels = target.pixels_mut();
        for cell in &shaped_v.cells {
            if cell.ch.is_whitespace() || cell.ch.is_control() {
                continue;
            }
            let mut buf_s = [0u8; 4];
            let s = cell.ch.encode_utf8(&mut buf_s);
            let cell_style = TextStyle {
                size,
                line_height: 1.0,
                weight: if cell.bold { FontWeight::Bold } else { weight },
                serif,
                tracking: 0.0,
                align: Align::Start,
                font,
                accent: None,
                balance: false,
                vertical: false,
                pangu: false,
            };
            let shaped_ch = font_ctx.shape_styled(s, cell_style, None)?;
            let cell_col = cell
                .accent
                .map(|c| CtColor::rgba(c.r, c.g, c.b, c.a))
                .unwrap_or(ct_col);
            let cell_a_scale = cell_col.a() as f32 / 255.0;

            // Optically center each vertical glyph using its actual rasterized ink bounding box
            // inside (cell.col_w, cell.cell_h) so brackets & punctuation sit cleanly without colliding.
            for run in shaped_ch.buffer.layout_runs() {
                for g in run.glyphs.iter() {
                    let phys = g.physical((0.0, 0.0), 1.0);
                    let mut min_x = i32::MAX;
                    let mut max_x = i32::MIN;
                    let mut min_y = i32::MAX;
                    let mut max_y = i32::MIN;
                    font_ctx.swash_cache.with_pixels(
                        &mut font_ctx.font_system,
                        phys.cache_key,
                        cell_col,
                        |px, py, c| {
                            if c.a() > 8 {
                                min_x = min_x.min(px);
                                max_x = max_x.max(px);
                                min_y = min_y.min(py);
                                max_y = max_y.max(py);
                            }
                        },
                    );
                    let (base_x, base_y) = if min_x <= max_x && min_y <= max_y {
                        let ink_w = (max_x - min_x + 1) as f32;
                        let ink_h = (max_y - min_y + 1) as f32;
                        let target_x = x + cell.x + (cell.col_w - ink_w) * 0.5;
                        // Subtle optical vertical alignment: open brackets sit slightly lower toward
                        // the following character, close brackets slightly higher toward the preceding one.
                        let vert_bias = match cell.ch {
                            '﹁' | '﹃' | '︵' | '︿' | '︽' | '︹' | '︻' => 0.62,
                            '﹂' | '﹄' | '︶' | '﹀' | '︾' | '︺' | '︼' => 0.36,
                            _ => 0.5,
                        };
                        let target_y = y + cell.y + (cell.cell_h - ink_h) * vert_bias;
                        (target_x.round() as i32 - min_x, target_y.round() as i32 - min_y)
                    } else {
                        let gx_center = ((cell.col_w - run.line_w) * 0.5).max(0.0);
                        (
                            (x + cell.x + gx_center).round() as i32 + phys.x,
                            (y + cell.y).round() as i32 + run.line_y as i32 + phys.y,
                        )
                    };
                    font_ctx.swash_cache.with_pixels(
                        &mut font_ctx.font_system,
                        phys.cache_key,
                        cell_col,
                        |px, py, c| {
                            let gx = base_x + px;
                            let gy = base_y + py;
                            if let Some(gm) = gmask.as_mut() {
                                gm.record(gx, gy, c.a());
                            }
                            let a = ((c.a() as f32) * cell_a_scale).round().clamp(0.0, 255.0) as u8;
                            blend_glyph_pixel(
                                pixels,
                                tw,
                                th,
                                gx,
                                gy,
                                CtColor::rgba(c.r(), c.g(), c.b(), a),
                            );
                        },
                    );
                }
            }
        }
        if let Some(gm) = gmask {
            if let Some(probe) = extract_text_probe(
                &rnode.id,
                content,
                size,
                weight.is_bold(),
                effective_alpha,
                &gm,
                screen_tf,
            ) {
                text_probes.push(probe);
            }
        }
        return Ok(());
    }

    let shaped_owned;
    let shaped = match rnode.shaped_text.as_deref() {
        Some(s) => s,
        None => {
            shaped_owned = font_ctx.shape_styled(content, ts, Some(w.max(1.0)))?;
            &shaped_owned
        }
    };

    // Paint rounded highlight pills behind `==...==` spans (tagged metadata == 1).
    for run in shaped.buffer.layout_runs() {
        let (offsets, extra_total) =
            compute_glyph_offsets(&run, shaped.tracking, shaped.size, shaped.pangu);
        let align_dx = match shaped.align {
            Align::Start => 0.0,
            Align::Center => -extra_total * 0.5,
            Align::End => -extra_total,
        };
        let mut span_start: Option<(f32, f32)> = None;
        for (gi, g) in run.glyphs.iter().enumerate() {
            let gx0 = g.x + offsets[gi] + align_dx;
            let gx1 = gx0 + g.w;
            if g.metadata == 1 {
                span_start = Some(match span_start {
                    Some((s, e)) => (s.min(gx0), e.max(gx1)),
                    None => (gx0, gx1),
                });
            } else if let Some((s, e)) = span_start.take() {
                draw_mark_pill(target, x + s, y + run.line_top, e - s, run.line_height, mark_color);
            }
        }
        if let Some((s, e)) = span_start {
            draw_mark_pill(target, x + s, y + run.line_top, e - s, run.line_height, mark_color);
        }
    }

    let ox = ox_box;
    let oy = oy_box;
    let tw = target.width() as i32;
    let th = target.height() as i32;

    if let Some((stroke_col, stroke_w)) = stroke {
        draw_stroked_text(
            target,
            shaped,
            font_ctx,
            ox,
            oy,
            w,
            h,
            ct_col,
            text_grad,
            stroke_col,
            stroke_w,
            outline_only,
            gmask.as_mut(),
        );
    } else {
        let pixels = target.pixels_mut();
        for run in shaped.buffer.layout_runs() {
            let (offsets, extra_total) =
                compute_glyph_offsets(&run, shaped.tracking, shaped.size, shaped.pangu);
            let align_dx = match shaped.align {
                Align::Start => 0.0,
                Align::Center => -extra_total * 0.5,
                Align::End => -extra_total,
            };
            for (gi, g) in run.glyphs.iter().enumerate() {
                let phys = g.physical((offsets[gi] + align_dx, 0.0), 1.0);
                let glyph_color = g.color_opt.unwrap_or(ct_col);
                font_ctx.swash_cache.with_pixels(
                    &mut font_ctx.font_system,
                    phys.cache_key,
                    glyph_color,
                    |px, py, c| {
                        let gx = ox + phys.x + px;
                        let gy = oy + run.line_y as i32 + phys.y + py;
                        if let Some(gm) = gmask.as_mut() {
                            gm.record(gx, gy, c.a());
                        }
                        let lx = (phys.x + px) as f32;
                        let ly = (run.line_y as i32 + phys.y + py) as f32;
                        let shaded = if g.color_opt.is_none() {
                            if let Some((cols, ang)) = text_grad {
                                let gc = sample_linear_grad(cols, ang, lx, ly, w, h);
                                let a = ((c.a() as f32) * (gc.a as f32 / 255.0))
                                    .round()
                                    .clamp(0.0, 255.0) as u8;
                                CtColor::rgba(gc.r, gc.g, gc.b, a)
                            } else {
                                let a = ((c.a() as f32) * (glyph_color.a() as f32 / 255.0))
                                    .round()
                                    .clamp(0.0, 255.0) as u8;
                                CtColor::rgba(c.r(), c.g(), c.b(), a)
                            }
                        } else {
                            let a = ((c.a() as f32) * (glyph_color.a() as f32 / 255.0))
                                .round()
                                .clamp(0.0, 255.0) as u8;
                            CtColor::rgba(c.r(), c.g(), c.b(), a)
                        };
                        blend_glyph_pixel(pixels, tw, th, gx, gy, shaded);
                    },
                );
            }
        }
    }

    if let Some(gm) = gmask {
        if let Some(probe) = extract_text_probe(
            &rnode.id,
            content,
            size,
            weight.is_bold(),
            effective_alpha,
            &gm,
            screen_tf,
        ) {
            text_probes.push(probe);
        }
    }

    Ok(())
}

/// O(W*H) exact anti-aliased stroked text using a 2-pass Felzenszwalb-Huttenlocher
/// Euclidean Distance Transform (replaces O(W*H*r^2) 2D disk dilation, ~20x faster at r=8).
#[allow(clippy::too_many_arguments)]
fn draw_stroked_text(
    target: &mut Pixmap,
    shaped: &ShapedText,
    font_ctx: &mut FontCtx,
    ox: i32,
    oy: i32,
    w: f32,
    h: f32,
    fill_col: CtColor,
    text_grad: Option<(&[Color], f32)>,
    stroke_col: Color,
    stroke_w: f32,
    outline_only: bool,
    mut gmask: Option<&mut GlyphMask>,
) {
    let rad = stroke_w.ceil().clamp(1.0, 16.0) as i32;
    let pad = rad + 2;
    let mw = (w.ceil() as i32 + pad * 2).max(1) as usize;
    let mh = (h.ceil() as i32 + pad * 2).max(1) as usize;
    let mut alpha_mask = vec![0u8; mw * mh];

    for run in shaped.buffer.layout_runs() {
        let (offsets, extra_total) =
            compute_glyph_offsets(&run, shaped.tracking, shaped.size, shaped.pangu);
        let align_dx = match shaped.align {
            Align::Start => 0.0,
            Align::Center => -extra_total * 0.5,
            Align::End => -extra_total,
        };
        for (gi, g) in run.glyphs.iter().enumerate() {
            let phys = g.physical((offsets[gi] + align_dx, 0.0), 1.0);
            font_ctx.swash_cache.with_pixels(
                &mut font_ctx.font_system,
                phys.cache_key,
                CtColor::rgba(255, 255, 255, 255),
                |px, py, c| {
                    let mx = pad + phys.x + px;
                    let my = pad + run.line_y as i32 + phys.y + py;
                    if mx >= 0 && (mx as usize) < mw && my >= 0 && (my as usize) < mh {
                        let idx = my as usize * mw + mx as usize;
                        alpha_mask[idx] = alpha_mask[idx].max(c.a());
                    }
                },
            );
        }
    }

    // Seed squared-distance grid from glyph coverage (>= 128 -> distance 0; anti-aliased fringe seeds subpixel offset).
    const INF: f32 = 1e9;
    let mut dist2 = vec![INF; mw * mh];
    for (dst, &a) in dist2.iter_mut().zip(alpha_mask.iter()) {
        if a >= 192 {
            *dst = 0.0;
        } else if a >= 64 {
            let t = (192.0 - a as f32) / 128.0;
            *dst = t * t * 0.5;
        }
    }
    edt_2d(&mut dist2, mw, mh);

    let tw = target.width() as i32;
    let th = target.height() as i32;
    let pixels = target.pixels_mut();
    let s_alpha_scale = stroke_col.a as f32 / 255.0;
    let outer_edge = stroke_w + 0.5;
    let outer_edge_sq = (outer_edge + 1.0) * (outer_edge + 1.0);

    for my in 0..mh as i32 {
        let row = my as usize * mw;
        for mx in 0..mw as i32 {
            let idx = row + mx as usize;
            let d2 = dist2[idx];
            let inner = alpha_mask[idx] as f32;
            if d2 > outer_edge_sq && inner < 1.0 {
                continue;
            }
            let d = d2.sqrt();
            let edt_a = ((outer_edge - d).clamp(0.0, 1.0)) * 255.0;
            let max_a = edt_a.max(inner);
            if max_a < 1.0 {
                continue;
            }
            let ring_a = if outline_only {
                (max_a - inner).clamp(0.0, 255.0)
            } else {
                max_a
            };
            let final_a = (ring_a * s_alpha_scale).round().clamp(0.0, 255.0) as u8;
            if outline_only && ring_a >= 1.0 {
                if let Some(gm) = gmask.as_deref_mut() {
                    gm.record(
                        ox + mx - pad,
                        oy + my - pad,
                        ring_a.round().clamp(0.0, 255.0) as u8,
                    );
                }
            } else if !outline_only {
                if let Some(gm) = gmask.as_deref_mut() {
                    if inner >= 1.0 {
                        gm.record(ox + mx - pad, oy + my - pad, inner as u8);
                    } else if ring_a >= 1.0 {
                        gm.record(
                            ox + mx - pad,
                            oy + my - pad,
                            (ring_a * 0.3).round().clamp(1.0, 80.0) as u8,
                        );
                    }
                }
            }
            if final_a > 0 {
                blend_glyph_pixel(
                    pixels,
                    tw,
                    th,
                    ox + mx - pad,
                    oy + my - pad,
                    CtColor::rgba(stroke_col.r, stroke_col.g, stroke_col.b, final_a),
                );
            }
        }
    }

    if !outline_only {
        for run in shaped.buffer.layout_runs() {
            let (offsets, extra_total) =
                compute_glyph_offsets(&run, shaped.tracking, shaped.size, shaped.pangu);
            let align_dx = match shaped.align {
                Align::Start => 0.0,
                Align::Center => -extra_total * 0.5,
                Align::End => -extra_total,
            };
            for (gi, g) in run.glyphs.iter().enumerate() {
                let phys = g.physical((offsets[gi] + align_dx, 0.0), 1.0);
                let glyph_color = g.color_opt.unwrap_or(fill_col);
                font_ctx.swash_cache.with_pixels(
                    &mut font_ctx.font_system,
                    phys.cache_key,
                    glyph_color,
                    |px, py, c| {
                        let lx = (phys.x + px) as f32;
                        let ly = (run.line_y as i32 + phys.y + py) as f32;
                        let shaded = if g.color_opt.is_none() {
                            if let Some((cols, ang)) = text_grad {
                                let gc = sample_linear_grad(cols, ang, lx, ly, w, h);
                                let a = ((c.a() as f32) * (gc.a as f32 / 255.0))
                                    .round()
                                    .clamp(0.0, 255.0) as u8;
                                CtColor::rgba(gc.r, gc.g, gc.b, a)
                            } else {
                                let a = ((c.a() as f32) * (glyph_color.a() as f32 / 255.0))
                                    .round()
                                    .clamp(0.0, 255.0) as u8;
                                CtColor::rgba(c.r(), c.g(), c.b(), a)
                            }
                        } else {
                            let a = ((c.a() as f32) * (glyph_color.a() as f32 / 255.0))
                                .round()
                                .clamp(0.0, 255.0) as u8;
                            CtColor::rgba(c.r(), c.g(), c.b(), a)
                        };
                        blend_glyph_pixel(
                            pixels,
                            tw,
                            th,
                            ox + phys.x + px,
                            oy + run.line_y as i32 + phys.y + py,
                            shaded,
                        );
                    },
                );
            }
        }
    }
}
