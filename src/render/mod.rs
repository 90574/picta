mod blur;
mod cache;
mod color;
mod debug;
mod filters;
mod probe_pass;
mod shapes;
mod text;

use std::path::Path;
use std::sync::Arc;

use tiny_skia::{
    BlendMode, FillRule, FilterQuality, LineCap, LineJoin, Paint, Pixmap, PixmapPaint, Stroke,
    Transform,
};

use crate::asset::{pick_auto_text_color, resolve_path, TextSample};
use crate::dsl::{Background, BlendKind, Color, Document, Filter, NodeKind, TextColor};
use crate::font::FontCtx;
use crate::layout::{RectF, ResolvedNode};

pub use color::{pixmap_to_rgba, save_pixmap_with_quality};
pub(crate) use color::rgba_to_pixmap;
pub use debug::render_debug_overlay;
pub use filters::apply_adjust_filters;
pub(crate) use text::blend_glyph_pixel;

use blur::{paint_glass, paint_shadow, paint_silhouette_glow};
use cache::{load_fitted_pixmap_cached, render_filtered_img_cached};
use color::to_sk_color;
use filters::{apply_filter, apply_filter_pipe, FilterCtx};
use probe_pass::{
    collect_invisible_text_probes, evaluate_text_probes, map_screen_pt, paint_text_scrim,
    prune_erased_probe_points, sample_backdrop_stats, sample_local_fg_swatch, ProbePruneMode,
    TextProbe,
};
use shapes::{
    draw_box, draw_box_bg_only, draw_box_border_only, draw_qr, draw_seal, draw_sparkline,
    fill_background, fill_background_with_radius, rounded_rect_path,
};
use text::paint_text_node;

pub struct RenderOutput {
    pub pixmap: Pixmap,
    pub text_samples: Vec<TextSample>,
}

pub fn render(
    doc: &Document,
    nodes: &[ResolvedNode],
    font_ctx: &mut FontCtx,
    base_dir: &Path,
) -> Result<RenderOutput, String> {
    let mut pixmap = Pixmap::new(doc.width, doc.height)
        .ok_or_else(|| format!("failed to allocate {}x{} canvas", doc.width, doc.height))?;
    let canvas_rect = RectF { x: 0.0, y: 0.0, w: doc.width as f32, h: doc.height as f32 };
    match &doc.background {
        Background::Solid(c) => pixmap.fill(to_sk_color(*c)),
        Background::LinearGrad { .. } | Background::RadialGrad { .. } => {
            if let Some(path) = rounded_rect_path(0.0, 0.0, canvas_rect.w, canvas_rect.h, 0.0) {
                fill_background_with_radius(&mut pixmap, &path, &doc.background, canvas_rect, 0.0);
            }
        }
    }

    let mut text_probes = Vec::new();
    let canvas_size = (doc.width, doc.height);
    paint_sibling_list(
        &mut pixmap,
        nodes,
        0.0,
        0.0,
        font_ctx,
        base_dir,
        &mut text_probes,
        None,
        1.0,
        Transform::identity(),
        canvas_size,
        doc.scale,
    )?;
    let text_samples = evaluate_text_probes(&pixmap, &text_probes);

    Ok(RenderOutput { pixmap, text_samples })
}

#[allow(clippy::too_many_arguments)]
fn paint_sibling_list(
    target: &mut Pixmap,
    nodes: &[ResolvedNode],
    dx: f32,
    dy: f32,
    font_ctx: &mut FontCtx,
    base_dir: &Path,
    text_probes: &mut Vec<TextProbe>,
    backdrop_ref: Option<(&Pixmap, f32, f32)>,
    ancestor_opacity: f32,
    screen_tf: Transform,
    canvas_size: (u32, u32),
    doc_scale: f32,
) -> Result<(), String> {
    let mut prev_mask: Option<Pixmap> = None;
    for (idx, child) in nodes.iter().enumerate() {
        let next_clips_this = nodes
            .get(idx + 1)
            .map(|n| n.node.common.clip_prev)
            .unwrap_or(false);
        let clip_mask = if child.node.common.clip_prev {
            prev_mask.take()
        } else {
            prev_mask = None;
            None
        };

        if let Some(mask_pm) = clip_mask {
            let mut clipped = Pixmap::new(target.width(), target.height())
                .ok_or("failed allocating clip-prev surface")?;
            let probe_start = text_probes.len();
            paint_node(
                &mut clipped,
                child,
                dx,
                dy,
                font_ctx,
                base_dir,
                text_probes,
                Some(backdrop_ref.unwrap_or((target, 0.0, 0.0))),
                ancestor_opacity,
                screen_tf,
                canvas_size,
                doc_scale,
            )?;
            let mp =
                PixmapPaint { blend_mode: BlendMode::DestinationIn, ..PixmapPaint::default() };
            clipped.draw_pixmap(0, 0, mask_pm.as_ref(), &mp, Transform::identity(), None);
            prune_erased_probe_points(
                &mut text_probes[probe_start..],
                screen_tf,
                ProbePruneMode::ClipMask(&mask_pm),
            );
            let cp = PixmapPaint {
                blend_mode: to_blend_mode(child.node.common.blend),
                ..PixmapPaint::default()
            };
            target.draw_pixmap(0, 0, clipped.as_ref(), &cp, Transform::identity(), None);
            if next_clips_this {
                prev_mask = Some(mask_pm);
            }
        } else if next_clips_this {
            let mut capture = Pixmap::new(target.width(), target.height())
                .ok_or("failed allocating clip-prev capture surface")?;
            paint_node(
                &mut capture,
                child,
                dx,
                dy,
                font_ctx,
                base_dir,
                text_probes,
                Some(backdrop_ref.unwrap_or((target, 0.0, 0.0))),
                ancestor_opacity,
                screen_tf,
                canvas_size,
                doc_scale,
            )?;
            target.draw_pixmap(
                0,
                0,
                capture.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
            prev_mask = Some(capture);
        } else {
            paint_node(
                target,
                child,
                dx,
                dy,
                font_ctx,
                base_dir,
                text_probes,
                backdrop_ref,
                ancestor_opacity,
                screen_tf,
                canvas_size,
                doc_scale,
            )?;
        }
    }
    Ok(())
}

fn node_self_opacity(rnode: &ResolvedNode) -> f32 {
    let mut op = rnode.node.common.alpha.clamp(0.0, 1.0);
    for f in &rnode.node.common.filters {
        if let Filter::Opacity(a) = *f {
            op *= a.clamp(0.0, 1.0);
        }
    }
    op
}

#[allow(clippy::too_many_arguments)]
fn paint_node(
    target: &mut Pixmap,
    rnode: &ResolvedNode,
    dx: f32,
    dy: f32,
    font_ctx: &mut FontCtx,
    base_dir: &Path,
    text_probes: &mut Vec<TextProbe>,
    backdrop_ref: Option<(&Pixmap, f32, f32)>,
    ancestor_opacity: f32,
    screen_tf: Transform,
    canvas_size: (u32, u32),
    doc_scale: f32,
) -> Result<(), String> {
    if matches!(rnode.node.kind, NodeKind::Adjust) {
        apply_adjust_filters(target, &rnode.node.common.filters, base_dir)?;
        return Ok(());
    }

    let alpha = rnode.node.common.alpha.clamp(0.0, 1.0);
    if alpha <= 0.001 {
        collect_invisible_text_probes(rnode, text_probes);
        return Ok(());
    }
    let rect = RectF {
        x: rnode.rect.x + dx,
        y: rnode.rect.y + dy,
        w: rnode.rect.w,
        h: rnode.rect.h,
    };
    if rect.w < 0.5 || rect.h < 0.5 {
        return Ok(());
    }
    let tx = rnode.node.common.tx;
    let ty = rnode.node.common.ty;
    let uni_scale = rnode.node.common.scale.clamp(0.01, 10.0);
    let shifted_rect = RectF { x: rect.x + tx, y: rect.y + ty, w: rect.w, h: rect.h };

    let box_radius = match &rnode.node.kind {
        NodeKind::Col(bp) | NodeKind::Row(bp) | NodeKind::Rect(bp) => bp.radius,
        _ => 0.0,
    };
    let round_radius = rnode
        .node
        .common
        .filters
        .iter()
        .rev()
        .find_map(|f| match *f {
            Filter::Round(r) => Some(r),
            _ => None,
        })
        .unwrap_or(box_radius);

    let rotate_deg = rnode.node.common.rotate;
    let skew_deg = rnode.node.common.skew;
    let scale_x = rnode.node.common.scale_x;
    let sx = scale_x * uni_scale;
    let sy = uni_scale;
    let has_scale = (sx - 1.0).abs() > 1e-4 || (sy - 1.0).abs() > 1e-4;
    let has_skew = skew_deg.abs() > 1e-4;
    let has_rot = rotate_deg.abs() > 1e-4;
    let has_translate = tx.abs() > 1e-4 || ty.abs() > 1e-4;
    let has_transform = has_rot || has_skew || has_scale || has_translate;

    // Combined center-pivot transform: scale -> skew -> rotate -> translate(tx, ty).
    let cx = rect.x + rect.w * 0.5;
    let cy = rect.y + rect.h * 0.5;
    let mut tf = Transform::from_translate(rect.x, rect.y);
    if has_scale {
        tf = tf.post_translate(-cx, -cy).post_scale(sx, sy).post_translate(cx, cy);
    }
    if has_skew {
        let kx = skew_deg.to_radians().tan();
        tf = tf
            .post_translate(-cx, -cy)
            .post_concat(Transform::from_skew(kx, 0.0))
            .post_translate(cx, cy);
    }
    if has_rot {
        tf = tf.post_rotate_at(rotate_deg, cx, cy);
    }
    if has_translate {
        tf = tf.post_translate(tx, ty);
    }

    // Snap strictly non-zero 90/180/270-degree rotations (with no scale/skew and integer tx/ty)
    // onto the integer pixel grid so rotated text keeps crisp 1:1 coverage, while fractional
    // animated translations (`tx`/`ty`) stay smooth with Bilinear filtering (zero 1px jitter).
    let rem90 = rotate_deg.rem_euclid(90.0);
    let is_nonzero_90 = has_rot && (rem90 < 1e-3 || (90.0 - rem90) < 1e-3);
    let int_trans = (tx - tx.round()).abs() < 1e-3 && (ty - ty.round()).abs() < 1e-3;
    let axis_aligned_rot = is_nonzero_90 && !has_scale && !has_skew && int_trans;
    if axis_aligned_rot {
        let snap_unit = |v: f32| {
            if v.abs() < 1e-4 {
                0.0
            } else if (v - 1.0).abs() < 1e-4 {
                1.0
            } else if (v + 1.0).abs() < 1e-4 {
                -1.0
            } else {
                v
            }
        };
        tf.sx = snap_unit(tf.sx);
        tf.sy = snap_unit(tf.sy);
        tf.kx = snap_unit(tf.kx);
        tf.ky = snap_unit(tf.ky);
        tf.tx = tf.tx.round();
        tf.ty = tf.ty.round();
    }

    // Pre-pass filters operating on target backdrop before node content paints: shadow & glass
    // (now transform-aware so rotated/scaled/skewed cards cast matching shadows and glass).
    for f in &rnode.node.common.filters {
        match *f {
            Filter::Shadow { dx: sdx, dy: sdy, blur, color } => {
                let mut sc = color;
                sc.a = (sc.a as f32 * alpha).round().clamp(0.0, 255.0) as u8;
                paint_shadow(
                    target,
                    shifted_rect,
                    round_radius,
                    sdx,
                    sdy,
                    blur,
                    sc,
                    tf,
                    has_transform,
                )?;
            }
            Filter::Glass(radius) => {
                paint_glass(target, shifted_rect, round_radius, radius, tf, has_transform)?;
            }
            _ => {}
        }
    }

    let box_clip = match &rnode.node.kind {
        NodeKind::Col(bp) | NodeKind::Row(bp) | NodeKind::Rect(bp) if bp.clip => Some(bp.radius),
        _ => None,
    };
    let has_glow = rnode
        .node
        .common
        .filters
        .iter()
        .any(|f| matches!(f, Filter::Glow { .. }));
    let has_post_filters = rnode.node.common.filters.iter().any(|f| {
        !matches!(
            f,
            Filter::Scrim(_) | Filter::Glass(_) | Filter::Shadow { .. } | Filter::Glow { .. }
        )
    });
    let blend_mode = to_blend_mode(rnode.node.common.blend);
    let has_blend = rnode.node.common.blend != BlendKind::Normal || alpha < 0.999;
    let needs_offscreen =
        has_post_filters || has_glow || box_clip.is_some() || has_blend || has_transform;

    if needs_offscreen {
        let lw = rect.w.ceil().max(1.0) as u32;
        let lh = rect.h.ceil().max(1.0) as u32;
        let node_tf = if has_transform {
            tf
        } else {
            Transform::from_translate(rect.x.round(), rect.y.round())
        };
        let child_screen_tf = node_tf.post_concat(screen_tf);

        let can_cache_img = has_post_filters
            && matches!(rnode.node.kind, NodeKind::Img { .. })
            && !rnode
                .node
                .common
                .filters
                .iter()
                .any(|f| matches!(f, Filter::MaskImg { .. } | Filter::FillImg { .. }));

        let cached_arc: Option<Arc<Pixmap>>;
        let mut owned_local: Option<Pixmap> = None;
        if can_cache_img {
            if let NodeKind::Img { src, fit, focus } = &rnode.node.kind {
                let p = resolve_path(base_dir, src);
                let arc = render_filtered_img_cached(
                    &p,
                    lw,
                    lh,
                    *fit,
                    *focus,
                    box_clip,
                    &rnode.node.common.filters,
                    base_dir,
                )?;
                cached_arc = Some(arc);
            } else {
                cached_arc = None;
            }
        } else {
            let mut local = Pixmap::new(lw, lh)
                .ok_or_else(|| format!("failed allocating offscreen surface for '{}'", rnode.id))?;
            let child_bg = match backdrop_ref {
                Some((bg, ox, oy)) => (bg, ox + rect.x + tx, oy + rect.y + ty),
                None => (&*target, rect.x + tx, rect.y + ty),
            };
            let eff_opacity = ancestor_opacity * node_self_opacity(rnode);
            let probe_start = text_probes.len();

            // Prevent double-AA rounded corner seams when `box_clip` clips a rounded box:
            // fill box bg square (radius=0), paint children, apply ONE single `Filter::Round` mask,
            // then stroke the border on top so corner edges are never double-attenuated or clipped.
            let defer_clipped_box_round = matches!(
                &rnode.node.kind,
                NodeKind::Col(bp) | NodeKind::Row(bp) | NodeKind::Rect(bp)
                    if bp.clip && bp.radius > 0.01
            );

            paint_node_inner(
                &mut local,
                rnode,
                -rnode.rect.x,
                -rnode.rect.y,
                font_ctx,
                base_dir,
                text_probes,
                Some(child_bg),
                eff_opacity,
                child_screen_tf,
                canvas_size,
                true,
                defer_clipped_box_round,
                doc_scale,
            )?;

            let filter_ctx = FilterCtx {
                base_dir,
                canvas_w: canvas_size.0,
                canvas_h: canvas_size.1,
                screen_tf: child_screen_tf,
            };

            if let Some(radius) = box_clip {
                if radius > 0.01 {
                    apply_filter(&mut local, &Filter::Round(radius), filter_ctx)?;
                }
            }
            if defer_clipped_box_round {
                if let NodeKind::Col(bp) | NodeKind::Row(bp) | NodeKind::Rect(bp) = &rnode.node.kind
                {
                    draw_box_border_only(&mut local, 0.0, 0.0, rect.w, rect.h, bp);
                }
            }

            // Skip redundant `Filter::Round(r)` when a childless box already drew exact rounded AA corners.
            let skip_same_round = rnode.children.is_empty() && box_radius > 0.01;
            if skip_same_round {
                let filtered: Vec<Filter> = rnode
                    .node
                    .common
                    .filters
                    .iter()
                    .filter(|f| !matches!(f, Filter::Round(r) if (*r - box_radius).abs() < 0.01))
                    .cloned()
                    .collect();
                apply_filter_pipe(&mut local, &filtered, filter_ctx)?;
            } else {
                apply_filter_pipe(&mut local, &rnode.node.common.filters, filter_ctx)?;
            }

            let has_mask_filter = rnode.node.common.filters.iter().any(|f| {
                matches!(
                    f,
                    Filter::Mask(_)
                        | Filter::MaskImg { .. }
                        | Filter::Round(_)
                        | Filter::ChromaKey { .. }
                )
            });
            if has_mask_filter {
                prune_erased_probe_points(
                    &mut text_probes[probe_start..],
                    child_screen_tf,
                    ProbePruneMode::SurfaceMask { surface: &local, clip_bg: box_clip.is_some() },
                );
            } else if box_clip.is_some() {
                prune_erased_probe_points(
                    &mut text_probes[probe_start..],
                    child_screen_tf,
                    ProbePruneMode::Bounds(local.width(), local.height()),
                );
            }
            cached_arc = None;
            owned_local = Some(local);
        }
        let local: &Pixmap = cached_arc
            .as_deref()
            .or(owned_local.as_ref())
            .expect("offscreen surface");

        // Paint deferred text scrim onto target AFTER post-filters ran on `local`.
        if let NodeKind::Text { size, weight, .. } = &rnode.node.kind {
            if let Some(Filter::Scrim(strength)) = rnode
                .node
                .common
                .filters
                .iter()
                .find(|f| matches!(f, Filter::Scrim(_)))
            {
                let sample_rect = if has_transform {
                    let corners = [
                        map_screen_pt(node_tf, 0.0, 0.0),
                        map_screen_pt(node_tf, rect.w, 0.0),
                        map_screen_pt(node_tf, 0.0, rect.h),
                        map_screen_pt(node_tf, rect.w, rect.h),
                    ];
                    let min_x = corners.iter().map(|p| p.0).fold(f32::INFINITY, f32::min);
                    let max_x = corners.iter().map(|p| p.0).fold(f32::NEG_INFINITY, f32::max);
                    let min_y = corners.iter().map(|p| p.1).fold(f32::INFINITY, f32::min);
                    let max_y = corners.iter().map(|p| p.1).fold(f32::NEG_INFINITY, f32::max);
                    RectF {
                        x: min_x,
                        y: min_y,
                        w: (max_x - min_x).max(1.0),
                        h: (max_y - min_y).max(1.0),
                    }
                } else {
                    shifted_rect
                };
                let bg_arg = backdrop_ref.map(|(bg, ox, oy)| {
                    (
                        bg,
                        RectF {
                            x: sample_rect.x + ox,
                            y: sample_rect.y + oy,
                            w: sample_rect.w,
                            h: sample_rect.h,
                        },
                    )
                });
                let backdrop = sample_backdrop_stats(target, sample_rect, bg_arg);
                let (fg_colors, local_peak_a) = sample_local_fg_swatch(local);
                let logical_size = *size / doc_scale.max(0.25);
                let is_large = logical_size >= 24.0 || (weight.is_bold() && logical_size >= 18.67);
                let scrim_opacity = (ancestor_opacity * alpha * local_peak_a).clamp(0.0, 1.0);
                paint_text_scrim(
                    target,
                    RectF { x: 0.0, y: 0.0, w: rect.w, h: rect.h },
                    &fg_colors,
                    scrim_opacity,
                    is_large,
                    *strength,
                    backdrop,
                    node_tf,
                );
            }
        }

        for f in &rnode.node.common.filters {
            if let Filter::Glow { radius, color } = *f {
                paint_silhouette_glow(target, local, rect, radius, color, tf, has_transform)?;
            }
        }

        let mut paint = PixmapPaint {
            blend_mode,
            opacity: alpha,
            ..PixmapPaint::default()
        };
        if has_transform {
            paint.quality = if axis_aligned_rot {
                FilterQuality::Nearest
            } else {
                FilterQuality::Bilinear
            };
            target.draw_pixmap(0, 0, local.as_ref(), &paint, tf, None);
        } else {
            target.draw_pixmap(
                rect.x.round() as i32,
                rect.y.round() as i32,
                local.as_ref(),
                &paint,
                Transform::identity(),
                None,
            );
        }
    } else {
        let eff_opacity = ancestor_opacity * node_self_opacity(rnode);
        paint_node_inner(
            target,
            rnode,
            dx,
            dy,
            font_ctx,
            base_dir,
            text_probes,
            backdrop_ref,
            eff_opacity,
            screen_tf,
            canvas_size,
            false,
            false,
            doc_scale,
        )?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn paint_node_inner(
    target: &mut Pixmap,
    rnode: &ResolvedNode,
    dx: f32,
    dy: f32,
    font_ctx: &mut FontCtx,
    base_dir: &Path,
    text_probes: &mut Vec<TextProbe>,
    backdrop_ref: Option<(&Pixmap, f32, f32)>,
    effective_opacity: f32,
    screen_tf: Transform,
    canvas_size: (u32, u32),
    defer_scrim: bool,
    defer_clipped_box_round: bool,
    doc_scale: f32,
) -> Result<(), String> {
    let x = rnode.rect.x + dx;
    let y = rnode.rect.y + dy;
    let w = rnode.rect.w;
    let h = rnode.rect.h;

    match &rnode.node.kind {
        NodeKind::Col(bp) | NodeKind::Row(bp) | NodeKind::Rect(bp) => {
            if defer_clipped_box_round {
                draw_box_bg_only(target, x, y, w, h, bp, 0.0);
            } else {
                draw_box(target, x, y, w, h, bp);
            }
            paint_sibling_list(
                target,
                &rnode.children,
                dx,
                dy,
                font_ctx,
                base_dir,
                text_probes,
                backdrop_ref,
                effective_opacity,
                screen_tf,
                canvas_size,
                doc_scale,
            )?;
        }
        NodeKind::Img { src, fit, focus } => {
            let p = resolve_path(base_dir, src);
            let img_pm = load_fitted_pixmap_cached(
                &p,
                w.round().max(1.0) as u32,
                h.round().max(1.0) as u32,
                *fit,
                *focus,
            )?;
            target.draw_pixmap(
                x.round() as i32,
                y.round() as i32,
                img_pm.as_ref().as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
        }
        NodeKind::Text {
            content,
            size,
            balance,
            vertical,
            pangu,
            color,
            accent,
            mark,
            stroke,
            outline_only,
            weight,
            serif,
            tracking,
            align,
            font,
            line_height,
            ..
        } => {
            paint_text_node(
                target,
                rnode,
                x,
                y,
                w,
                h,
                content,
                *size,
                *balance,
                *vertical,
                *pangu,
                color,
                *accent,
                *mark,
                *stroke,
                *outline_only,
                *weight,
                *serif,
                *tracking,
                *align,
                font.as_deref(),
                *line_height,
                font_ctx,
                text_probes,
                backdrop_ref,
                effective_opacity,
                screen_tf,
                defer_scrim,
                doc_scale,
            )?;
        }
        NodeKind::Icon { path, color, stroke, fill, .. } => {
            let resolved_color = match color {
                TextColor::Fixed(c) => *c,
                TextColor::Grad { colors, .. } => colors.first().copied().unwrap_or(Color::WHITE),
                TextColor::Auto => {
                    let bg = sample_backdrop_stats(
                        target,
                        RectF { x, y, w, h },
                        backdrop_ref.map(|(b, ox, oy)| (b, RectF { x: x + ox, y: y + oy, w, h })),
                    );
                    pick_auto_text_color(bg.median.lum)
                }
            };
            let sk_path = crate::icon::parse_svg_path(path, x, y, w, h)
                .map_err(|e| format!("icon '{}': {e}", rnode.id))?;
            let mut paint = Paint::default();
            paint.set_color(to_sk_color(resolved_color));
            paint.anti_alias = true;
            if *fill {
                target.fill_path(&sk_path, &paint, FillRule::Winding, Transform::identity(), None);
            } else {
                let st = Stroke {
                    width: (*stroke * (w.min(h) / 24.0)).max(0.75),
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    ..Default::default()
                };
                target.stroke_path(&sk_path, &paint, &st, Transform::identity(), None);
            }
        }
        NodeKind::Sparkline { values, color, fill, stroke, dots, smooth } => {
            draw_sparkline(target, RectF { x, y, w, h }, values, *color, *fill, *stroke, *dots, *smooth);
        }
        NodeKind::Bar { value, color, track, radius } => {
            if let Some(tpath) = rounded_rect_path(x, y, w, h, *radius) {
                let mut paint = Paint::default();
                paint.set_color(to_sk_color(*track));
                paint.anti_alias = true;
                target.fill_path(&tpath, &paint, FillRule::Winding, Transform::identity(), None);
            }
            let fw = (w * value.clamp(0.0, 1.0)).max(0.0);
            if fw >= 0.5 {
                if let Some(fpath) = rounded_rect_path(x, y, fw, h, *radius) {
                    fill_background(target, &fpath, color, RectF { x, y, w: fw, h });
                }
            }
        }
        NodeKind::Qr { content, color, bg, dots, quiet, radius, .. } => {
            draw_qr(target, RectF { x, y, w, h }, content, *color, *bg, *dots, *quiet, *radius)?;
        }
        NodeKind::Seal { content, color, style, radius, rough, .. } => {
            draw_seal(target, RectF { x, y, w, h }, content, *color, *style, *radius, *rough, font_ctx)?;
        }
        NodeKind::Adjust => {}
    }

    Ok(())
}

fn to_blend_mode(b: BlendKind) -> BlendMode {
    match b {
        BlendKind::Normal => BlendMode::SourceOver,
        BlendKind::Multiply => BlendMode::Multiply,
        BlendKind::Screen => BlendMode::Screen,
        BlendKind::Overlay => BlendMode::Overlay,
        BlendKind::SoftLight => BlendMode::SoftLight,
        BlendKind::Darken => BlendMode::Darken,
        BlendKind::Lighten => BlendMode::Lighten,
        BlendKind::ColorDodge => BlendMode::ColorDodge,
        BlendKind::ColorBurn => BlendMode::ColorBurn,
        BlendKind::HardLight => BlendMode::HardLight,
        BlendKind::Difference => BlendMode::Difference,
    }
}
