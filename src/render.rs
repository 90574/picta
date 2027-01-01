use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use cosmic_text::Color as CtColor;
use image::{imageops::FilterType, ImageBuffer, Rgba, RgbaImage};
use tiny_skia::{
    BlendMode, Color as SkColor, FillRule, FilterQuality, GradientStop, LineCap, LineJoin,
    LinearGradient, Paint, Path as SkPath, PathBuilder, Pixmap, PixmapPaint, Point,
    PremultipliedColorU8, RadialGradient, SpreadMode, Stroke, Transform,
};

use crate::darkroom::{self, LinearImage};
use crate::dsl::{
    Align, Background, BlendKind, BoxProps, Color, Direction, Document, Filter, Fit, Focus,
    FontWeight, FrameKind, MaskShape, NodeKind, RevealDir, SealStyle, TextColor,
};
use crate::font::{compute_glyph_offsets, FontCtx, TextStyle};
use crate::layout::{resolve_path, RectF, ResolvedNode};
use crate::oracle::Diagnostic;
use crate::probe;

#[derive(Debug, Clone)]
pub struct TextSample {
    pub node_id: String,
    pub color: Color,
    pub size: f32,
    pub bold: bool,
    pub backdrop_luminance: f32,
}

pub struct RenderOutput {
    pub pixmap: Pixmap,
    pub text_samples: Vec<TextSample>,
}

/// Process-wide mtime-validated decoded RGBA image cache (eliminates repeat JPEG/PNG disk decodes in Studio/watch/batch).
/// ponytail: capped at 16 entries with full clear on overflow; replace with LRU if >16 distinct large images per session matter.
pub fn load_rgba_cached(path: &Path) -> Result<Arc<RgbaImage>, String> {
    static CACHE: OnceLock<Mutex<HashMap<(PathBuf, u128), Arc<RgbaImage>>>> = OnceLock::new();
    let mtime = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let key = (path.to_path_buf(), mtime);
    let lock = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(map) = lock.lock() {
        if let Some(hit) = map.get(&key) {
            return Ok(Arc::clone(hit));
        }
    }
    let img = Arc::new(
        image::open(path)
            .map_err(|e| format!("failed to open image '{}': {e}", path.display()))?
            .to_rgba8(),
    );
    if let Ok(mut map) = lock.lock() {
        if map.len() >= 16 {
            map.clear();
        }
        map.insert(key, Arc::clone(&img));
    }
    Ok(img)
}

/// Cached fitted & premultiplied Pixmap for static `img` nodes (avoids repeat Lanczos3 resize & focus crop across video frames & Studio scrubs).
/// ponytail: capped at 16 entries with full clear on overflow; replace with LRU if >16 distinct fitted sizes per session matter.
fn load_fitted_pixmap_cached(
    path: &Path,
    tw: u32,
    th: u32,
    fit: Fit,
    focus: Focus,
) -> Result<Arc<Pixmap>, String> {
    static FIT_CACHE: OnceLock<Mutex<HashMap<(PathBuf, u128, u32, u32, u8, u8), Arc<Pixmap>>>> =
        OnceLock::new();
    let mtime = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let fit_tag = match fit {
        Fit::Fill => 0,
        Fit::Cover => 1,
        Fit::Contain => 2,
    };
    let focus_tag = match focus {
        Focus::Center => 0,
        Focus::Top => 1,
        Focus::Bottom => 2,
        Focus::Left => 3,
        Focus::Right => 4,
        Focus::Auto => 5,
    };
    let key = (path.to_path_buf(), mtime, tw, th, fit_tag, focus_tag);
    let lock = FIT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(map) = lock.lock() {
        if let Some(hit) = map.get(&key) {
            return Ok(Arc::clone(hit));
        }
    }
    let img = load_rgba_cached(path)?;
    let fitted = fit_image(&img, tw, th, fit, focus);
    let pm = Arc::new(rgba_to_pixmap(&fitted)?);
    if let Ok(mut map) = lock.lock() {
        if map.len() >= 16 {
            map.clear();
        }
        map.insert(key, Arc::clone(&pm));
    }
    Ok(pm)
}

/// Cached post-filter `Pixmap` for `img` nodes (eliminates repeat darkroom/perspective/frame passes across video frames & Studio scrubs).
/// ponytail: capped at 16 entries with full clear on overflow; replace with LRU if >16 distinct filtered images per session matter.
fn render_filtered_img_cached(
    path: &Path,
    lw: u32,
    lh: u32,
    fit: Fit,
    focus: Focus,
    box_clip: Option<f32>,
    filters: &[Filter],
    base_dir: &Path,
) -> Result<Arc<Pixmap>, String> {
    static FILTERED_CACHE: OnceLock<
        Mutex<HashMap<(PathBuf, u128, u32, u32, u8, u8, u32, String), Arc<Pixmap>>>,
    > = OnceLock::new();
    let mtime = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let fit_tag = match fit {
        Fit::Fill => 0,
        Fit::Cover => 1,
        Fit::Contain => 2,
    };
    let focus_tag = match focus {
        Focus::Center => 0,
        Focus::Top => 1,
        Focus::Bottom => 2,
        Focus::Left => 3,
        Focus::Right => 4,
        Focus::Auto => 5,
    };
    let clip_bits = box_clip.map(f32::to_bits).unwrap_or(u32::MAX);
    let post_filters: Vec<&Filter> = filters
        .iter()
        .filter(|f| !matches!(f, Filter::Scrim(_) | Filter::Glass(_) | Filter::Shadow { .. } | Filter::Glow { .. }))
        .collect();
    let sig = format!("{post_filters:?}");
    let key = (path.to_path_buf(), mtime, lw, lh, fit_tag, focus_tag, clip_bits, sig);
    let lock = FILTERED_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(map) = lock.lock() {
        if let Some(hit) = map.get(&key) {
            return Ok(Arc::clone(hit));
        }
    }
    let img_pm = load_fitted_pixmap_cached(path, lw, lh, fit, focus)?;
    let mut local = (*img_pm).clone();
    if let Some(radius) = box_clip {
        apply_filter(&mut local, &Filter::Round(radius), base_dir)?;
    }
    apply_filter_pipe(&mut local, filters, base_dir)?;
    let arc = Arc::new(local);
    if let Ok(mut map) = lock.lock() {
        if map.len() >= 16 {
            map.clear();
        }
        map.insert(key, Arc::clone(&arc));
    }
    Ok(arc)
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
                fill_background(&mut pixmap, &path, &doc.background, canvas_rect);
            }
        }
    }

    let mut text_samples = Vec::new();
    paint_sibling_list(&mut pixmap, nodes, 0.0, 0.0, font_ctx, base_dir, &mut text_samples)?;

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
    text_samples: &mut Vec<TextSample>,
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

        let mut shifted_owned;
        let node_ref = if dx == 0.0 && dy == 0.0 {
            child
        } else {
            shifted_owned = child.clone();
            shift_resolved(&mut shifted_owned, dx, dy);
            &shifted_owned
        };

        if let Some(mask_pm) = clip_mask {
            let mut clipped = Pixmap::new(target.width(), target.height())
                .ok_or("failed allocating clip-prev surface")?;
            paint_node(&mut clipped, node_ref, font_ctx, base_dir, text_samples)?;
            let mut mp = PixmapPaint::default();
            mp.blend_mode = BlendMode::DestinationIn;
            clipped.draw_pixmap(0, 0, mask_pm.as_ref(), &mp, Transform::identity(), None);
            let mut cp = PixmapPaint::default();
            cp.blend_mode = to_blend_mode(node_ref.node.common.blend);
            target.draw_pixmap(0, 0, clipped.as_ref(), &cp, Transform::identity(), None);
            if next_clips_this {
                prev_mask = Some(mask_pm);
            }
        } else if next_clips_this {
            let mut capture = Pixmap::new(target.width(), target.height())
                .ok_or("failed allocating clip-prev capture surface")?;
            paint_node(&mut capture, node_ref, font_ctx, base_dir, text_samples)?;
            target.draw_pixmap(0, 0, capture.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
            prev_mask = Some(capture);
        } else {
            paint_node(target, node_ref, font_ctx, base_dir, text_samples)?;
        }
    }
    Ok(())
}

fn paint_node(
    target: &mut Pixmap,
    rnode: &ResolvedNode,
    font_ctx: &mut FontCtx,
    base_dir: &Path,
    text_samples: &mut Vec<TextSample>,
) -> Result<(), String> {
    // Non-destructive adjustment layer: applies its filter pipe onto the composited canvas,
    // optionally scoped by one or more parametric/image local masks (intersected via product).
    if matches!(rnode.node.kind, NodeKind::Adjust) {
        apply_adjust_filters(target, &rnode.node.common.filters, base_dir)?;
        return Ok(());
    }

    let alpha = rnode.node.common.alpha.clamp(0.0, 1.0);
    if alpha <= 0.001 {
        return Ok(());
    }
    let rect = rnode.rect;
    if rect.w < 0.5 || rect.h < 0.5 {
        return Ok(());
    }
    let tx = rnode.node.common.tx;
    let ty = rnode.node.common.ty;
    let uni_scale = rnode.node.common.scale.clamp(0.01, 10.0);
    let reveal = rnode.node.common.reveal;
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

    // Pre-pass filters operating on target backdrop before node content paints: shadow & glass.
    for f in &rnode.node.common.filters {
        match *f {
            Filter::Shadow { dx, dy, blur, color } => {
                let mut sc = color;
                sc.a = (sc.a as f32 * alpha).round().clamp(0.0, 255.0) as u8;
                paint_shadow(target, shifted_rect, round_radius, dx, dy, blur, sc)?;
            }
            Filter::Glass(radius) => {
                paint_glass(target, shifted_rect, round_radius, radius)?;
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
    let has_post_filters = rnode
        .node
        .common
        .filters
        .iter()
        .any(|f| !matches!(f, Filter::Scrim(_) | Filter::Glass(_) | Filter::Shadow { .. } | Filter::Glow { .. }));
    let blend_mode = to_blend_mode(rnode.node.common.blend);
    let rotate_deg = rnode.node.common.rotate;
    let skew_deg = rnode.node.common.skew;
    let scale_x = rnode.node.common.scale_x;
    let has_transform = rotate_deg.abs() > 0.01
        || skew_deg.abs() > 0.01
        || (scale_x - 1.0).abs() > 0.005
        || (uni_scale - 1.0).abs() > 0.005
        || tx.abs() > 0.01
        || ty.abs() > 0.01;
    let has_blend = rnode.node.common.blend != BlendKind::Normal || alpha < 0.999;
    let needs_offscreen =
        has_post_filters || has_glow || box_clip.is_some() || has_blend || has_transform || reveal.is_some();
    if needs_offscreen {
        let lw = rect.w.ceil().max(1.0) as u32;
        let lh = rect.h.ceil().max(1.0) as u32;
        let can_cache_img = has_post_filters
            && matches!(rnode.node.kind, NodeKind::Img { .. })
            && !rnode.node.common.filters.iter().any(|f| {
                matches!(
                    f,
                    Filter::Lut { .. }
                        | Filter::ColorMatch { .. }
                        | Filter::MaskImg { .. }
                        | Filter::FillImg { .. }
                )
            });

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
                if let Some((rdir, prog)) = reveal {
                    let mut tmp = (*arc).clone();
                    apply_reveal_clip(&mut tmp, rdir, prog);
                    cached_arc = None;
                    owned_local = Some(tmp);
                } else {
                    cached_arc = Some(arc);
                }
            } else {
                cached_arc = None;
            }
        } else {
            let mut local = Pixmap::new(lw, lh)
                .ok_or_else(|| format!("failed allocating offscreen surface for '{}'", rnode.id))?;
            paint_node_inner(&mut local, rnode, -rect.x, -rect.y, font_ctx, base_dir, text_samples, Some(target))?;
            if let Some(radius) = box_clip {
                apply_filter(&mut local, &Filter::Round(radius), base_dir)?;
            }
            apply_filter_pipe(&mut local, &rnode.node.common.filters, base_dir)?;
            if let Some((rdir, prog)) = reveal {
                apply_reveal_clip(&mut local, rdir, prog);
            }
            cached_arc = None;
            owned_local = Some(local);
        }
        let local: &Pixmap = cached_arc
            .as_deref()
            .or(owned_local.as_ref())
            .expect("offscreen surface");

        // Combined center-pivot transform: scale -> skew -> rotate -> translate(tx, ty).
        let cx = rect.x + rect.w * 0.5;
        let cy = rect.y + rect.h * 0.5;
        let mut tf = Transform::from_translate(rect.x, rect.y);
        let sx = scale_x * uni_scale;
        let sy = uni_scale;
        if (sx - 1.0).abs() > 0.005 || (sy - 1.0).abs() > 0.005 {
            tf = tf
                .post_translate(-cx, -cy)
                .post_scale(sx, sy)
                .post_translate(cx, cy);
        }
        if skew_deg.abs() > 0.01 {
            let kx = skew_deg.to_radians().tan();
            tf = tf
                .post_translate(-cx, -cy)
                .post_concat(Transform::from_skew(kx, 0.0))
                .post_translate(cx, cy);
        }
        if rotate_deg.abs() > 0.01 {
            tf = tf.post_rotate_at(rotate_deg, cx, cy);
        }
        if tx.abs() > 0.01 || ty.abs() > 0.01 {
            tf = tf.post_translate(tx, ty);
        }

        for f in &rnode.node.common.filters {
            if let Filter::Glow { radius, color } = *f {
                paint_silhouette_glow(target, &local, rect, radius, color, tf, has_transform)?;
            }
        }

        let mut paint = PixmapPaint::default();
        paint.blend_mode = blend_mode;
        paint.opacity = alpha;
        if has_transform {
            paint.quality = FilterQuality::Bilinear;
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
        paint_node_inner(target, rnode, 0.0, 0.0, font_ctx, base_dir, text_samples, None)?;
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
    text_samples: &mut Vec<TextSample>,
    backdrop_ref: Option<&Pixmap>,
) -> Result<(), String> {
    let x = rnode.rect.x + dx;
    let y = rnode.rect.y + dy;
    let w = rnode.rect.w;
    let h = rnode.rect.h;

    match &rnode.node.kind {
        NodeKind::Col(bp) | NodeKind::Row(bp) | NodeKind::Rect(bp) => {
            draw_box(target, x, y, w, h, bp);
            paint_sibling_list(target, &rnode.children, dx, dy, font_ctx, base_dir, text_samples)?;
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
        NodeKind::Video { src, fit, focus, trim_start, frame_rgba, .. } => {
            let tw = w.round().max(1.0) as u32;
            let th = h.round().max(1.0) as u32;
            let frame = if let Some(f) = frame_rgba {
                Arc::clone(f)
            } else {
                let p = resolve_path(base_dir, src);
                crate::timeline::decode_video_frame_cached(&p, *trim_start, tw, th)?
            };
            let fitted = fit_image(&frame, tw, th, *fit, *focus);
            let img_pm = rgba_to_pixmap(&fitted)?;
            target.draw_pixmap(
                x.round() as i32,
                y.round() as i32,
                img_pm.as_ref(),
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
            // Sample rendered backdrop behind text (combining local surface over parent canvas if offscreen).
            let mut backdrop_lum = sample_backdrop_luminance(
                target,
                RectF { x, y, w, h },
                backdrop_ref.map(|bg| (bg, rnode.rect)),
            );
            let (resolved_color, text_grad) = match color {
                TextColor::Fixed(c) => (*c, None),
                TextColor::Grad { colors, angle_deg } => {
                    let rep = colors.first().copied().unwrap_or(Color::WHITE);
                    (rep, Some((colors.as_slice(), *angle_deg)))
                }
                TextColor::Auto => (pick_auto_text_color(backdrop_lum), None),
            };

            // Optional `| scrim(auto)` / `| scrim(0.5)` paints a rounded backdrop pill behind text
            // when needed to guarantee WCAG legibility over busy/bright photos.
            if let Some(Filter::Scrim(strength)) = rnode
                .node
                .common
                .filters
                .iter()
                .find(|f| matches!(f, Filter::Scrim(_)))
            {
                let fg_lum = relative_luminance(resolved_color.r, resolved_color.g, resolved_color.b);
                let is_large = *size >= 24.0 || (weight.is_bold() && *size >= 18.67);
                let min_ratio = if is_large { 3.0 } else { 4.5 };
                let cur_ratio = contrast_ratio(fg_lum, backdrop_lum);

                let scrim_base = if fg_lum > 0.35 {
                    Color { r: 15, g: 23, b: 42, a: 255 } // dark slate scrim for light text
                } else {
                    Color { r: 248, g: 250, b: 252, a: 255 } // light scrim for dark text
                };
                let scrim_lum = relative_luminance(scrim_base.r, scrim_base.g, scrim_base.b);

                let chosen_alpha = match *strength {
                    Some(a) => Some(a),
                    None if cur_ratio < min_ratio => {
                        let mut found = 0.88f32;
                        for cand in [0.25f32, 0.40, 0.55, 0.70, 0.82, 0.90] {
                            let blended_lum = backdrop_lum * (1.0 - cand) + scrim_lum * cand;
                            if contrast_ratio(fg_lum, blended_lum) >= min_ratio + 0.2 {
                                found = cand;
                                break;
                            }
                        }
                        Some(found)
                    }
                    None => None,
                };

                if let Some(alpha) = chosen_alpha {
                    let pad_x = 14.0f32;
                    let pad_y = 8.0f32;
                    let sx = (x - pad_x).max(0.0);
                    let sy = (y - pad_y).max(0.0);
                    let sw = (w + pad_x * 2.0).min(target.width() as f32 - sx);
                    let sh = (h + pad_y * 2.0).min(target.height() as f32 - sy);
                    if let Some(path) = rounded_rect_path(sx, sy, sw, sh, 10.0) {
                        let mut paint = Paint::default();
                        paint.set_color(to_sk_color(Color {
                            a: (alpha * 255.0).round().clamp(0.0, 255.0) as u8,
                            ..scrim_base
                        }));
                        paint.anti_alias = true;
                        target.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
                    }
                    backdrop_lum = sample_backdrop_luminance(
                        target,
                        RectF { x, y, w, h },
                        backdrop_ref.map(|bg| (bg, rnode.rect)),
                    );
                }
            }

            if !rnode.node.common.decorative {
                text_samples.push(TextSample {
                    node_id: rnode.id.clone(),
                    color: resolved_color,
                    size: *size,
                    bold: weight.is_bold(),
                    backdrop_luminance: backdrop_lum,
                });
            }

            let ts = TextStyle {
                size: *size,
                line_height: *line_height,
                weight: *weight,
                serif: *serif,
                tracking: *tracking,
                align: *align,
                font: font.as_deref(),
                accent: *accent,
                balance: *balance,
                vertical: *vertical,
                pangu: *pangu,
            };

            let mark_color = mark.unwrap_or_else(|| {
                accent
                    .map(|c| Color { a: 76, ..c })
                    .unwrap_or(Color { r: 253, g: 224, b: 71, a: 136 })
            });
            let ct_col = CtColor::rgba(resolved_color.r, resolved_color.g, resolved_color.b, resolved_color.a);

            if *vertical {
                let shaped_v = font_ctx.shape_vertical(content, ts, Some(h.max(1.0)))?;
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
                        size: *size,
                        line_height: 1.0,
                        weight: if cell.bold { FontWeight::Bold } else { *weight },
                        serif: *serif,
                        tracking: 0.0,
                        align: Align::Start,
                        font: font.as_deref(),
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
                    for run in shaped_ch.buffer.layout_runs() {
                        let gx_center = ((cell.col_w - run.line_w) * 0.5).max(0.0);
                        let ox = (x + cell.x + gx_center).round() as i32;
                        let oy = (y + cell.y).round() as i32;
                        for g in run.glyphs.iter() {
                            let phys = g.physical((0.0, 0.0), 1.0);
                            font_ctx.swash_cache.with_pixels(
                                &mut font_ctx.font_system,
                                phys.cache_key,
                                cell_col,
                                |px, py, c| {
                                    blend_glyph_pixel(
                                        pixels,
                                        tw,
                                        th,
                                        ox + phys.x + px,
                                        oy + run.line_y as i32 + phys.y + py,
                                        c,
                                    );
                                },
                            );
                        }
                    }
                }
                return Ok(());
            }

            let shaped = font_ctx.shape_styled(content, ts, Some(w.max(1.0)))?;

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

            let ox = x.round() as i32;
            let oy = y.round() as i32;
            let tw = target.width() as i32;
            let th = target.height() as i32;

            if let Some((stroke_col, stroke_w)) = *stroke {
                draw_stroked_text(
                    target,
                    &shaped,
                    font_ctx,
                    ox,
                    oy,
                    w,
                    h,
                    ct_col,
                    text_grad,
                    stroke_col,
                    stroke_w,
                    *outline_only,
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
                                let lx = (phys.x + px) as f32;
                                let ly = (run.line_y as i32 + phys.y + py) as f32;
                                let shaded = if g.color_opt.is_none() {
                                    if let Some((cols, ang)) = text_grad {
                                        let gc = sample_linear_grad(cols, ang, lx, ly, w, h);
                                        let a = ((c.a() as f32) * (gc.a as f32 / 255.0)).round().clamp(0.0, 255.0) as u8;
                                        CtColor::rgba(gc.r, gc.g, gc.b, a)
                                    } else {
                                        c
                                    }
                                } else {
                                    c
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
        NodeKind::Icon { path, color, stroke, fill, .. } => {
            let resolved_color = match color {
                TextColor::Fixed(c) => *c,
                TextColor::Grad { colors, .. } => colors.first().copied().unwrap_or(Color::WHITE),
                TextColor::Auto => {
                    let lum = sample_backdrop_luminance(
                        target,
                        RectF { x, y, w, h },
                        backdrop_ref.map(|bg| (bg, rnode.rect)),
                    );
                    pick_auto_text_color(lum)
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

#[allow(clippy::too_many_arguments)]
fn draw_stroked_text(
    target: &mut Pixmap,
    shaped: &crate::font::ShapedText,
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
) {
    let rad = stroke_w.ceil().clamp(1.0, 12.0) as i32;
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

    // Build circular disk offsets for anti-aliased stroke contour dilation.
    let mut disk = Vec::new();
    let r2 = stroke_w * stroke_w;
    for dy in -rad..=rad {
        for dx in -rad..=rad {
            let d2 = (dx * dx + dy * dy) as f32;
            if d2 <= r2 + stroke_w {
                let weight = if d2 <= r2 {
                    1.0
                } else {
                    (1.0 - (d2.sqrt() - stroke_w)).clamp(0.0, 1.0)
                };
                if weight > 0.01 {
                    disk.push((dx, dy, weight));
                }
            }
        }
    }

    let tw = target.width() as i32;
    let th = target.height() as i32;
    let pixels = target.pixels_mut();
    let s_alpha_scale = stroke_col.a as f32 / 255.0;

    for my in 0..mh as i32 {
        for mx in 0..mw as i32 {
            let mut max_a = 0.0f32;
            for &(dx, dy, wt) in &disk {
                let sx = mx + dx;
                let sy = my + dy;
                if sx >= 0 && (sx as usize) < mw && sy >= 0 && (sy as usize) < mh {
                    let a = alpha_mask[sy as usize * mw + sx as usize] as f32 * wt;
                    if a > max_a {
                        max_a = a;
                    }
                }
            }
            if max_a < 1.0 {
                continue;
            }
            let inner = alpha_mask[my as usize * mw + mx as usize] as f32;
            let ring_a = if outline_only {
                (max_a - inner).clamp(0.0, 255.0)
            } else {
                max_a
            };
            let final_a = (ring_a * s_alpha_scale).round().clamp(0.0, 255.0) as u8;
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
                                let a = ((c.a() as f32) * (gc.a as f32 / 255.0)).round().clamp(0.0, 255.0) as u8;
                                CtColor::rgba(gc.r, gc.g, gc.b, a)
                            } else {
                                c
                            }
                        } else {
                            c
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

#[allow(clippy::too_many_arguments)]
fn draw_qr(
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
            } else if let Some(rp) = rounded_rect_path(px, py, cell.ceil(), cell.ceil(), 0.0) {
                target.fill_path(&rp, &paint, FillRule::Winding, Transform::identity(), None);
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn draw_seal(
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
            if let Some(path) = rounded_rect_path(inset, inset, side - border_w, side - border_w, radius) {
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
        let (cells, font_sz): (Vec<(char, f32, f32, f32, f32)>, f32) = match chars.len() {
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
                                blend_glyph_pixel(
                                    pixels,
                                    tw,
                                    th,
                                    ox + phys.x + px,
                                    oy + run.line_y as i32 + phys.y + py,
                                    c,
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
fn draw_sparkline(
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

    // Optional soft vertical gradient area fill underneath the curve.
    if let Some(fc) = fill {
        let mut apb = PathBuilder::new();
        build_curve(&mut apb);
        let base_y = rect.y + rect.h - pad;
        apb.line_to(pts.last().unwrap().0, base_y);
        apb.line_to(pts[0].0, base_y);
        apb.close();
        if let Some(apath) = apb.finish() {
            let mut paint = Paint::default();
            paint.anti_alias = true;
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
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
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

fn blend_glyph_pixel(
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

fn shift_resolved(r: &mut ResolvedNode, dx: f32, dy: f32) {
    r.rect.x += dx;
    r.rect.y += dy;
    for c in &mut r.children {
        shift_resolved(c, dx, dy);
    }
}

fn draw_mark_pill(target: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, color: Color) {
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

fn fill_background(target: &mut Pixmap, path: &SkPath, bg: &Background, rect: RectF) {
    let mut paint = Paint::default();
    paint.anti_alias = true;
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
            let denom = (colors.len().saturating_sub(1)).max(1) as f32;
            let stops: Vec<GradientStop> = colors
                .iter()
                .enumerate()
                .map(|(i, c)| GradientStop::new(i as f32 / denom, to_sk_color(*c)))
                .collect();
            if let Some(shader) = LinearGradient::new(p0, p1, stops, SpreadMode::Pad, Transform::identity()) {
                paint.shader = shader;
            } else if let Some(first) = colors.first() {
                paint.set_color(to_sk_color(*first));
            }
        }
        Background::RadialGrad { colors, cx, cy, radius } => {
            let center = Point::from_xy(rect.x + rect.w * cx, rect.y + rect.h * cy);
            let r_px = (rect.w.max(rect.h) * radius).max(1.0);
            let denom = (colors.len().saturating_sub(1)).max(1) as f32;
            let stops: Vec<GradientStop> = colors
                .iter()
                .enumerate()
                .map(|(i, c)| GradientStop::new(i as f32 / denom, to_sk_color(*c)))
                .collect();
            if let Some(shader) = RadialGradient::new(center, center, r_px, stops, SpreadMode::Pad, Transform::identity()) {
                paint.shader = shader;
            } else if let Some(first) = colors.first() {
                paint.set_color(to_sk_color(*first));
            }
        }
    }
    target.fill_path(path, &paint, FillRule::Winding, Transform::identity(), None);
}

fn sample_linear_grad(colors: &[Color], angle_deg: f32, x: f32, y: f32, w: f32, h: f32) -> Color {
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

fn sample_color_stops(colors: &[Color], t: f32) -> Color {
    if colors.is_empty() {
        return Color::WHITE;
    }
    if colors.len() == 1 {
        return colors[0];
    }
    let scaled = t.clamp(0.0, 1.0) * (colors.len() - 1) as f32;
    let idx = (scaled.floor() as usize).min(colors.len() - 2);
    let frac = scaled - idx as f32;
    let a = colors[idx];
    let b = colors[idx + 1];
    Color {
        r: (a.r as f32 * (1.0 - frac) + b.r as f32 * frac).round().clamp(0.0, 255.0) as u8,
        g: (a.g as f32 * (1.0 - frac) + b.g as f32 * frac).round().clamp(0.0, 255.0) as u8,
        b: (a.b as f32 * (1.0 - frac) + b.b as f32 * frac).round().clamp(0.0, 255.0) as u8,
        a: (a.a as f32 * (1.0 - frac) + b.a as f32 * frac).round().clamp(0.0, 255.0) as u8,
    }
}

fn paint_silhouette_glow(
    target: &mut Pixmap,
    local: &Pixmap,
    rect: RectF,
    radius: f32,
    color: Color,
    tf: Transform,
    has_transform: bool,
) -> Result<(), String> {
    let pad = (radius * 2.2).ceil().max(4.0) as u32;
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
    let blurred_a = darkroom::gaussian_blur_plane(&alpha, gw_u, gh_u, radius);
    let mut glow_pm = Pixmap::new(gw, gh).ok_or("failed allocating glow surface")?;
    let rf = color.r as f32 / 255.0;
    let gf = color.g as f32 / 255.0;
    let bf = color.b as f32 / 255.0;
    for (dst, &a_val) in glow_pm.pixels_mut().iter_mut().zip(blurred_a.iter()) {
        let a = a_val.round().clamp(0.0, 255.0) as u8;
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
    let mut paint = PixmapPaint::default();
    paint.blend_mode = BlendMode::Screen;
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

fn paint_shadow(
    target: &mut Pixmap,
    rect: RectF,
    radius: f32,
    dx: f32,
    dy: f32,
    blur: f32,
    color: Color,
) -> Result<(), String> {
    let pad = (blur * 2.5).ceil().max(2.0);
    let sw = (rect.w.ceil() + pad * 2.0).max(1.0) as u32;
    let sh = (rect.h.ceil() + pad * 2.0).max(1.0) as u32;
    let mut spm = Pixmap::new(sw, sh).ok_or("failed allocating shadow surface")?;
    if let Some(path) = rounded_rect_path(pad, pad, rect.w, rect.h, radius) {
        let mut paint = Paint::default();
        paint.set_color(to_sk_color(color));
        paint.anti_alias = true;
        spm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
    if blur > 0.1 {
        // Solid-color shadow only needs 1-channel O(N) alpha blur (4x faster than RGBA blur).
        let alpha: Vec<f32> = spm.pixels().iter().map(|p| p.alpha() as f32).collect();
        let blurred_a = darkroom::gaussian_blur_plane(&alpha, sw as usize, sh as usize, blur);
        let rf = color.r as f32 / 255.0;
        let gf = color.g as f32 / 255.0;
        let bf = color.b as f32 / 255.0;
        for (dst, &a_val) in spm.pixels_mut().iter_mut().zip(blurred_a.iter()) {
            let a = a_val.round().clamp(0.0, 255.0) as u8;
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
    target.draw_pixmap(
        (rect.x + dx - pad).round() as i32,
        (rect.y + dy - pad).round() as i32,
        spm.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
    Ok(())
}

fn paint_glass(target: &mut Pixmap, rect: RectF, radius: f32, blur_radius: f32) -> Result<(), String> {
    let tw = target.width() as i32;
    let th = target.height() as i32;
    let rx = rect.x.round() as i32;
    let ry = rect.y.round() as i32;
    let rw = rect.w.ceil().max(1.0) as i32;
    let rh = rect.h.ceil().max(1.0) as i32;

    let pad = (blur_radius.ceil() as i32).clamp(0, 32);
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
        darkroom::blur_pixmap_fast(&crop, blur_radius)?
    } else {
        crop
    };

    let sx = (rx - cx0).max(0) as usize;
    let sy = (ry - cy0).max(0) as usize;
    let sw = (rw as u32).min(cw.saturating_sub(sx as u32)).max(1);
    let sh = (rh as u32).min(ch.saturating_sub(sy as u32)).max(1);
    let mut glass_pm = Pixmap::new(sw, sh).ok_or("failed allocating glass surface")?;
    {
        let src_px = blurred.pixels();
        let dst_px = glass_pm.pixels_mut();
        for y in 0..sh as usize {
            let src_row = (sy + y) * cw as usize + sx;
            let dst_row = y * sw as usize;
            dst_px[dst_row..dst_row + sw as usize]
                .copy_from_slice(&src_px[src_row..src_row + sw as usize]);
        }
    }
    if radius > 0.01 {
        apply_filter(&mut glass_pm, &Filter::Round(radius), Path::new("."))?;
    }
    target.draw_pixmap(
        rx.max(0),
        ry.max(0),
        glass_pm.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
    Ok(())
}

fn draw_box(target: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, bp: &BoxProps) {
    let Some(path) = rounded_rect_path(x, y, w, h, bp.radius) else {
        return;
    };
    if let Some(bg) = &bp.bg {
        fill_background(target, &path, bg, RectF { x, y, w, h });
    }
    if let Some(border) = bp.border {
        let inset = border.width * 0.5;
        if let Some(bpath) = rounded_rect_path(
            x + inset,
            y + inset,
            (w - border.width).max(0.0),
            (h - border.width).max(0.0),
            (bp.radius - inset).max(0.0),
        ) {
            let mut paint = Paint::default();
            paint.set_color(to_sk_color(border.color));
            paint.anti_alias = true;
            let stroke = Stroke { width: border.width, ..Default::default() };
            target.stroke_path(&bpath, &paint, &stroke, Transform::identity(), None);
        }
    }
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<SkPath> {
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

fn fit_image(src: &RgbaImage, tw: u32, th: u32, fit: Fit, focus: Focus) -> RgbaImage {
    let (sw, sh) = src.dimensions();
    if sw == 0 || sh == 0 || tw == 0 || th == 0 {
        return RgbaImage::new(tw.max(1), th.max(1));
    }
    match fit {
        Fit::Fill => image::imageops::resize(src, tw, th, FilterType::Lanczos3),
        Fit::Cover => {
            let (sx, sy, cw, ch) = probe::compute_cover_crop(src, tw, th, focus);
            let cropped = image::imageops::crop_imm(src, sx, sy, cw, ch).to_image();
            image::imageops::resize(&cropped, tw, th, FilterType::Lanczos3)
        }
        Fit::Contain => {
            let scale = (tw as f32 / sw as f32).min(th as f32 / sh as f32);
            let rw = (sw as f32 * scale).round().max(1.0) as u32;
            let rh = (sh as f32 * scale).round().max(1.0) as u32;
            let resized = image::imageops::resize(src, rw, rh, FilterType::Lanczos3);
            let mut canvas = RgbaImage::from_pixel(tw, th, Rgba([0, 0, 0, 0]));
            let ox = ((tw - rw) / 2) as i64;
            let oy = ((th - rh) / 2) as i64;
            image::imageops::overlay(&mut canvas, &resized, ox, oy);
            canvas
        }
    }
}

/// Directional rectangular clip reveal (`0..1`) for kinetic typography & wipe entrances.
fn apply_reveal_clip(pm: &mut Pixmap, dir: RevealDir, progress: f32) {
    let p = progress.clamp(0.0, 1.0);
    if p >= 0.999 {
        return;
    }
    let w = pm.width() as usize;
    let h = pm.height() as usize;
    let (x0, x1, y0, y1) = match dir {
        RevealDir::Left => (0, (w as f32 * p).round() as usize, 0, h),
        RevealDir::Right => (w.saturating_sub((w as f32 * p).round() as usize), w, 0, h),
        RevealDir::Top => (0, w, 0, (h as f32 * p).round() as usize),
        RevealDir::Bottom => (0, w, h.saturating_sub((h as f32 * p).round() as usize), h),
        RevealDir::Center => {
            let rw = (w as f32 * p).round() as usize;
            let rh = (h as f32 * p).round() as usize;
            let cx0 = (w - rw) / 2;
            let cy0 = (h - rh) / 2;
            (cx0, cx0 + rw, cy0, cy0 + rh)
        }
    };
    let pixels = pm.pixels_mut();
    for y in 0..h {
        let row = y * w;
        if y < y0 || y >= y1 {
            for x in 0..w {
                pixels[row + x] = PremultipliedColorU8::TRANSPARENT;
            }
        } else {
            for x in 0..x0.min(w) {
                pixels[row + x] = PremultipliedColorU8::TRANSPARENT;
            }
            for x in x1.min(w)..w {
                pixels[row + x] = PremultipliedColorU8::TRANSPARENT;
            }
        }
    }
}

pub fn apply_adjust_filters(
    target: &mut Pixmap,
    filters: &[Filter],
    base_dir: &Path,
) -> Result<(), String> {
    let has_mask = filters
        .iter()
        .any(|f| darkroom::is_local_mask_filter(f) || matches!(f, Filter::MaskImg { .. }));
    if !has_mask {
        return apply_filter_pipe(target, filters, base_dir);
    }
    let n = (target.width() * target.height()) as usize;
    let mut combined = vec![1.0f32; n];
    let mut grade_filters: Vec<Filter> = Vec::new();
    for f in filters {
        if darkroom::is_local_mask_filter(f) || matches!(f, Filter::MaskImg { .. }) {
            let m = darkroom::compute_local_mask(target, f, base_dir)?;
            for (dst, mv) in combined.iter_mut().zip(m.iter()) {
                *dst *= *mv;
            }
        } else {
            grade_filters.push(f.clone());
        }
    }
    if !grade_filters.is_empty() {
        let w = target.width() as usize;
        let h = target.height() as usize;
        let mut min_x = w;
        let mut min_y = h;
        let mut max_x = 0usize;
        let mut max_y = 0usize;
        for y in 0..h {
            let row = y * w;
            for x in 0..w {
                if combined[row + x] > 1e-4 {
                    if x < min_x { min_x = x; }
                    if x > max_x { max_x = x; }
                    if y < min_y { min_y = y; }
                    if y > max_y { max_y = y; }
                }
            }
        }
        if min_x > max_x || min_y > max_y {
            return Ok(());
        }
        // Pad ROI for neighborhood-dependent filters so edge context stays identical to full-canvas.
        let needs_pad = grade_filters.iter().any(|f| {
            matches!(
                f,
                Filter::Clarity(_)
                    | Filter::Dehaze(_)
                    | Filter::Highlights(_)
                    | Filter::Shadows(_)
                    | Filter::Denoise { .. }
                    | Filter::Sharpen(_)
                    | Filter::Blur(_)
                    | Filter::AutoTone(_)
                    | Filter::Look { .. }
            )
        });
        let pad = if needs_pad { 32usize } else { 0usize };
        let rx0 = min_x.saturating_sub(pad);
        let ry0 = min_y.saturating_sub(pad);
        let rx1 = (max_x + 1 + pad).min(w);
        let ry1 = (max_y + 1 + pad).min(h);
        let rw = rx1 - rx0;
        let rh = ry1 - ry0;

        if rw * rh * 5 < w * h * 4 {
            let mut roi = Pixmap::new(rw as u32, rh as u32).ok_or("failed allocating masked adjust ROI")?;
            {
                let src_px = target.pixels();
                let dst_px = roi.pixels_mut();
                for y in 0..rh {
                    let s_off = (ry0 + y) * w + rx0;
                    let d_off = y * rw;
                    dst_px[d_off..d_off + rw].copy_from_slice(&src_px[s_off..s_off + rw]);
                }
            }
            apply_filter_pipe(&mut roi, &grade_filters, base_dir)?;
            let graded_px = roi.pixels();
            let dst_px = target.pixels_mut();
            for y in 0..rh {
                let d_row = (ry0 + y) * w + rx0;
                let g_row = y * rw;
                for x in 0..rw {
                    let m = combined[d_row + x].clamp(0.0, 1.0);
                    if m <= 1e-4 {
                        continue;
                    }
                    let g = graded_px[g_row + x];
                    if m >= 0.9999 {
                        dst_px[d_row + x] = g;
                        continue;
                    }
                    let d = dst_px[d_row + x];
                    let inv = 1.0 - m;
                    let a = (d.alpha() as f32 * inv + g.alpha() as f32 * m).round().clamp(0.0, 255.0) as u8;
                    let r = (d.red() as f32 * inv + g.red() as f32 * m).round().clamp(0.0, a as f32) as u8;
                    let gr = (d.green() as f32 * inv + g.green() as f32 * m).round().clamp(0.0, a as f32) as u8;
                    let b = (d.blue() as f32 * inv + g.blue() as f32 * m).round().clamp(0.0, a as f32) as u8;
                    if let Some(np) = PremultipliedColorU8::from_rgba(r, gr, b, a) {
                        dst_px[d_row + x] = np;
                    }
                }
            }
        } else {
            let mut graded = target.clone();
            apply_filter_pipe(&mut graded, &grade_filters, base_dir)?;
            darkroom::blend_pixmap_with_mask(target, &graded, &combined);
        }
    }
    Ok(())
}

/// Executes a filter pipe left-to-right, fusing contiguous darkroom-class filters
/// into a single Linear-f32 buffer pass to avoid intermediate 8-bit quantization.
fn apply_filter_pipe(pm: &mut Pixmap, filters: &[Filter], base_dir: &Path) -> Result<(), String> {
    let mut i = 0;
    while i < filters.len() {
        if darkroom::is_darkroom_filter(&filters[i]) {
            let mut lin = LinearImage::from_pixmap(pm);
            while i < filters.len() && darkroom::is_darkroom_filter(&filters[i]) {
                // Fuse adjacent Highlights + Shadows into one Guided Filter pass.
                if i + 1 < filters.len() {
                    match (&filters[i], &filters[i + 1]) {
                        (Filter::Highlights(h), Filter::Shadows(s))
                        | (Filter::Shadows(s), Filter::Highlights(h)) => {
                            darkroom::apply_highlights_shadows_pair(&mut lin, *h, *s);
                            i += 2;
                            continue;
                        }
                        _ => {}
                    }
                }
                darkroom::apply_darkroom_filter(&mut lin, &filters[i], base_dir)?;
                i += 1;
            }
            lin.write_to_pixmap(pm);
        } else {
            apply_filter(pm, &filters[i], base_dir)?;
            i += 1;
        }
    }
    Ok(())
}

fn apply_filter(pm: &mut Pixmap, filter: &Filter, base_dir: &Path) -> Result<(), String> {
    match filter {
        Filter::Blur(radius) => {
            let radius = *radius;
            if radius > 0.1 {
                *pm = darkroom::blur_pixmap_fast(pm, radius)?;
            }
        }
        Filter::Dim(factor) => {
            let factor = *factor;
            let keep = 1.0 - factor;
            for p in pm.pixels_mut() {
                let r = (p.red() as f32 * keep).round() as u8;
                let g = (p.green() as f32 * keep).round() as u8;
                let b = (p.blue() as f32 * keep).round() as u8;
                let a = p.alpha();
                if let Some(np) = PremultipliedColorU8::from_rgba(r.min(a), g.min(a), b.min(a), a) {
                    *p = np;
                }
            }
        }
        Filter::Tint(c, factor) => {
            let (c, factor) = (*c, *factor);
            let keep = 1.0 - factor;
            for p in pm.pixels_mut() {
                let a = p.alpha();
                if a == 0 {
                    continue;
                }
                let af = a as f32 / 255.0;
                let r = ((p.red() as f32 * keep) + (c.r as f32 * af * factor)).round().clamp(0.0, 255.0) as u8;
                let g = ((p.green() as f32 * keep) + (c.g as f32 * af * factor)).round().clamp(0.0, 255.0) as u8;
                let b = ((p.blue() as f32 * keep) + (c.b as f32 * af * factor)).round().clamp(0.0, 255.0) as u8;
                if let Some(np) = PremultipliedColorU8::from_rgba(r.min(a), g.min(a), b.min(a), a) {
                    *p = np;
                }
            }
        }
        Filter::Opacity(factor) => {
            let factor = *factor;
            for p in pm.pixels_mut() {
                let a = (p.alpha() as f32 * factor).round() as u8;
                let r = (p.red() as f32 * factor).round().min(a as f32) as u8;
                let g = (p.green() as f32 * factor).round().min(a as f32) as u8;
                let b = (p.blue() as f32 * factor).round().min(a as f32) as u8;
                if let Some(np) = PremultipliedColorU8::from_rgba(r, g, b, a) {
                    *p = np;
                }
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
                let mut mp = PixmapPaint::default();
                mp.blend_mode = BlendMode::DestinationIn;
                pm.draw_pixmap(0, 0, mask.as_ref(), &mp, Transform::identity(), None);
            }
        }
        Filter::Grayscale => {
            for p in pm.pixels_mut() {
                let a = p.alpha();
                let l = (0.2126 * p.red() as f32 + 0.7152 * p.green() as f32 + 0.0722 * p.blue() as f32)
                    .round()
                    .min(a as f32) as u8;
                if let Some(np) = PremultipliedColorU8::from_rgba(l, l, l, a) {
                    *p = np;
                }
            }
        }
        Filter::Fade { dir, span, color } => {
            let (dir, span, color) = (*dir, *span, *color);
            let w = pm.width().max(1) as f32;
            let h = pm.height().max(1) as f32;
            let pw = pm.width() as usize;
            for (idx, p) in pm.pixels_mut().iter_mut().enumerate() {
                let x = (idx % pw) as f32;
                let y = (idx / pw) as f32;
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
                // Smoothstep falloff for natural edge transitions.
                let t = raw * raw * (3.0 - 2.0 * raw);
                match color {
                    None => {
                        let keep = 1.0 - t;
                        let a = (p.alpha() as f32 * keep).round() as u8;
                        let r = (p.red() as f32 * keep).round().min(a as f32) as u8;
                        let g = (p.green() as f32 * keep).round().min(a as f32) as u8;
                        let b = (p.blue() as f32 * keep).round().min(a as f32) as u8;
                        if let Some(np) = PremultipliedColorU8::from_rgba(r, g, b, a) {
                            *p = np;
                        }
                    }
                    Some(c) => {
                        let src_a = t * (c.a as f32 / 255.0);
                        let inv_a = 1.0 - src_a;
                        let out_r = (c.r as f32 * src_a + p.red() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
                        let out_g = (c.g as f32 * src_a + p.green() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
                        let out_b = (c.b as f32 * src_a + p.blue() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
                        let out_a = (src_a * 255.0 + p.alpha() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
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
            let strength = *strength;
            if strength > 0.0001 {
                let pw = pm.width();
                let amp = strength * 255.0;
                for (idx, p) in pm.pixels_mut().iter_mut().enumerate() {
                    let a = p.alpha();
                    if a == 0 {
                        continue;
                    }
                    let x = idx as u32 % pw;
                    let y = idx as u32 / pw;
                    let mut h = x.wrapping_mul(374761393).wrapping_add(y.wrapping_mul(668265263));
                    h = (h ^ (h >> 13)).wrapping_mul(1274126177);
                    h ^= h >> 16;
                    let n = ((h as f32 / u32::MAX as f32) * 2.0 - 1.0) * amp * (a as f32 / 255.0);
                    let r = (p.red() as f32 + n).round().clamp(0.0, a as f32) as u8;
                    let g = (p.green() as f32 + n).round().clamp(0.0, a as f32) as u8;
                    let b = (p.blue() as f32 + n).round().clamp(0.0, a as f32) as u8;
                    if let Some(np) = PremultipliedColorU8::from_rgba(r, g, b, a) {
                        *p = np;
                    }
                }
            }
        }
        Filter::Duotone(dark, light) => {
            let (dark, light) = (*dark, *light);
            for p in pm.pixels_mut() {
                let a = p.alpha();
                if a == 0 {
                    continue;
                }
                let af = a as f32 / 255.0;
                let ur = (p.red() as f32 / af).clamp(0.0, 255.0);
                let ug = (p.green() as f32 / af).clamp(0.0, 255.0);
                let ub = (p.blue() as f32 / af).clamp(0.0, 255.0);
                let t = ((0.2126 * ur + 0.7152 * ug + 0.0722 * ub) / 255.0).clamp(0.0, 1.0);
                let r = ((dark.r as f32 * (1.0 - t) + light.r as f32 * t) * af).round().clamp(0.0, a as f32) as u8;
                let g = ((dark.g as f32 * (1.0 - t) + light.g as f32 * t) * af).round().clamp(0.0, a as f32) as u8;
                let b = ((dark.b as f32 * (1.0 - t) + light.b as f32 * t) * af).round().clamp(0.0, a as f32) as u8;
                if let Some(np) = PremultipliedColorU8::from_rgba(r, g, b, a) {
                    *p = np;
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
            for (idx, p) in pm.pixels_mut().iter_mut().enumerate() {
                let a = p.alpha();
                if a == 0 {
                    continue;
                }
                let nx = ((idx % pw) as f32 - cx) / cx.max(1.0);
                let ny = ((idx / pw) as f32 - cy) / cy.max(1.0);
                let dist = (nx * nx + ny * ny).sqrt();
                let raw = ((dist - 0.55) / 0.85).clamp(0.0, 1.0);
                let falloff = raw * raw * (3.0 - 2.0 * raw);
                let keep = (1.0 - falloff * strength).clamp(0.0, 1.0);
                let r = (p.red() as f32 * keep).round().min(a as f32) as u8;
                let g = (p.green() as f32 * keep).round().min(a as f32) as u8;
                let b = (p.blue() as f32 * keep).round().min(a as f32) as u8;
                if let Some(np) = PremultipliedColorU8::from_rgba(r, g, b, a) {
                    *p = np;
                }
            }
        }
        Filter::Contrast(factor) => {
            let factor = *factor;
            for p in pm.pixels_mut() {
                let a = p.alpha();
                if a == 0 {
                    continue;
                }
                let af = a as f32 / 255.0;
                let adj = |c: u8| -> u8 {
                    let u = (c as f32 / af) / 255.0;
                    let v = ((u - 0.5) * factor + 0.5).clamp(0.0, 1.0);
                    (v * 255.0 * af).round().clamp(0.0, a as f32) as u8
                };
                if let Some(np) = PremultipliedColorU8::from_rgba(adj(p.red()), adj(p.green()), adj(p.blue()), a) {
                    *p = np;
                }
            }
        }
        Filter::Saturate(factor) => {
            let factor = *factor;
            for p in pm.pixels_mut() {
                let a = p.alpha();
                if a == 0 {
                    continue;
                }
                let af = a as f32 / 255.0;
                let r = p.red() as f32 / af;
                let g = p.green() as f32 / af;
                let b = p.blue() as f32 / af;
                let l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                let nr = ((l + (r - l) * factor).clamp(0.0, 255.0) * af).round().clamp(0.0, a as f32) as u8;
                let ng = ((l + (g - l) * factor).clamp(0.0, 255.0) * af).round().clamp(0.0, a as f32) as u8;
                let nb = ((l + (b - l) * factor).clamp(0.0, 255.0) * af).round().clamp(0.0, a as f32) as u8;
                if let Some(np) = PremultipliedColorU8::from_rgba(nr, ng, nb, a) {
                    *p = np;
                }
            }
        }
        Filter::Warmth(w) => {
            let w = *w;
            let dr = w * 26.0;
            let dg = w * 8.0;
            let db = -w * 28.0;
            for p in pm.pixels_mut() {
                let a = p.alpha();
                if a == 0 {
                    continue;
                }
                let af = a as f32 / 255.0;
                let nr = ((p.red() as f32 / af + dr).clamp(0.0, 255.0) * af).round().clamp(0.0, a as f32) as u8;
                let ng = ((p.green() as f32 / af + dg).clamp(0.0, 255.0) * af).round().clamp(0.0, a as f32) as u8;
                let nb = ((p.blue() as f32 / af + db).clamp(0.0, 255.0) * af).round().clamp(0.0, a as f32) as u8;
                if let Some(np) = PremultipliedColorU8::from_rgba(nr, ng, nb, a) {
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
                let mut mp = PixmapPaint::default();
                mp.blend_mode = BlendMode::DestinationIn;
                pm.draw_pixmap(0, 0, mask.as_ref(), &mp, Transform::identity(), None);
            }
        }
        Filter::Frame { kind, bg } => {
            apply_device_frame(pm, *kind, *bg)?;
        }
        Filter::MaskImg { path, invert } => {
            let full = resolve_path(base_dir, path);
            let mimg = load_rgba_cached(&full).map_err(|e| format!("mask_img: {e}"))?;
            let resized = image::imageops::resize(mimg.as_ref(), pm.width(), pm.height(), FilterType::Triangle);
            let has_alpha_var = resized.pixels().any(|p| p[3] < 250);
            for (dst, mp) in pm.pixels_mut().iter_mut().zip(resized.pixels()) {
                let mut m = if has_alpha_var {
                    mp[3] as f32 / 255.0
                } else {
                    (0.2126 * mp[0] as f32 + 0.7152 * mp[1] as f32 + 0.0722 * mp[2] as f32) / 255.0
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
        Filter::GradientMap(colors) => {
            for p in pm.pixels_mut() {
                let a = p.alpha();
                if a == 0 {
                    continue;
                }
                let af = a as f32 / 255.0;
                let ur = (p.red() as f32 / af).clamp(0.0, 255.0);
                let ug = (p.green() as f32 / af).clamp(0.0, 255.0);
                let ub = (p.blue() as f32 / af).clamp(0.0, 255.0);
                let lum = ((0.2126 * ur + 0.7152 * ug + 0.0722 * ub) / 255.0).clamp(0.0, 1.0);
                let mapped = sample_color_stops(colors, lum);
                let nr = (mapped.r as f32 * af).round().min(a as f32) as u8;
                let ng = (mapped.g as f32 * af).round().min(a as f32) as u8;
                let nb = (mapped.b as f32 * af).round().min(a as f32) as u8;
                if let Some(np) = PremultipliedColorU8::from_rgba(nr, ng, nb, a) {
                    *p = np;
                }
            }
        }
        Filter::ChromaKey { color, tolerance, feather } => {
            apply_chroma_key(pm, *color, *tolerance, *feather);
        }
        Filter::RimLight { color, dir, width, strength } => {
            apply_rim_light(pm, *color, *dir, *width, *strength)?;
        }
        Filter::FillImg { path, fit } => {
            let full = resolve_path(base_dir, path);
            let img = load_rgba_cached(&full).map_err(|e| format!("fill_img: {e}"))?;
            let fitted = fit_image(&img, pm.width(), pm.height(), *fit, Focus::Center);
            let fill_pm = rgba_to_pixmap(&fitted)?;
            let mut mp = PixmapPaint::default();
            mp.blend_mode = BlendMode::SourceIn;
            pm.draw_pixmap(0, 0, fill_pm.as_ref(), &mp, Transform::identity(), None);
        }
        Filter::Vibrance(amount) => {
            apply_vibrance(pm, *amount);
        }
        Filter::Levels { in_black, gamma, in_white, out_black, out_white } => {
            apply_levels(pm, *in_black, *gamma, *in_white, *out_black, *out_white);
        }
        Filter::Sharpen(amount) => {
            if *amount > 0.01 {
                apply_sharpen(pm, *amount);
            }
        }
        Filter::Lens { k1, ca } => {
            darkroom::apply_lens(pm, *k1, *ca);
        }
        Filter::Perspective { pts, normalized } => {
            darkroom::apply_perspective(pm, *pts, *normalized)?;
        }
        Filter::AutoCutout { tolerance, feather } => {
            darkroom::apply_auto_cutout(pm, *tolerance, *feather);
        }
        Filter::MaskRadial { .. }
        | Filter::MaskLinear { .. }
        | Filter::MaskLuma { .. }
        | Filter::MaskSkin { .. } => {
            let m = darkroom::compute_local_mask(pm, filter, base_dir)?;
            darkroom::apply_alpha_mask_to_pixmap(pm, &m);
        }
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
        | Filter::AutoTone(_) => {
            let mut lin = LinearImage::from_pixmap(pm);
            darkroom::apply_darkroom_filter(&mut lin, filter, base_dir)?;
            lin.write_to_pixmap(pm);
        }
        Filter::Scrim(_) | Filter::Glass(_) | Filter::Shadow { .. } | Filter::Glow { .. } => {}
    }
    Ok(())
}

pub fn render_debug_overlay(
    base: &Pixmap,
    nodes: &[ResolvedNode],
    diagnostics: &[Diagnostic],
    font_ctx: &mut FontCtx,
) -> Pixmap {
    let mut pm = base.clone();
    let mut flagged: HashMap<&str, &str> = HashMap::new();
    for d in diagnostics {
        let entry = flagged.entry(d.node.as_str()).or_insert(d.severity);
        if d.severity == "error" || (d.severity == "warning" && *entry == "hint") {
            *entry = d.severity;
        }
    }
    draw_debug_nodes(&mut pm, nodes, &flagged, font_ctx);
    pm
}

fn draw_debug_nodes(
    pm: &mut Pixmap,
    nodes: &[ResolvedNode],
    flagged: &HashMap<&str, &str>,
    font_ctx: &mut FontCtx,
) {
    for n in nodes {
        let sev = flagged.get(n.id.as_str()).copied();
        let is_bad = matches!(sev, Some("error") | Some("warning"));
        let color = match sev {
            Some("error") | Some("warning") => Color { r: 239, g: 68, b: 68, a: 230 },
            Some("hint") => Color { r: 245, g: 158, b: 11, a: 220 },
            _ => Color { r: 6, g: 182, b: 212, a: 190 },
        };
        if let Some(path) = rounded_rect_path(n.rect.x, n.rect.y, n.rect.w, n.rect.h, 0.0) {
            let mut paint = Paint::default();
            paint.set_color(to_sk_color(color));
            let stroke = Stroke { width: if is_bad { 2.5 } else { 1.5 }, ..Default::default() };
            pm.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
        // Compact label pill just above top-left of node rect (clamped inside canvas).
        let label_w = (n.id.len() as f32 * 7.5 + 8.0).max(24.0);
        let lx = n.rect.x.clamp(0.0, (pm.width() as f32 - label_w).max(0.0));
        let ly = (n.rect.y - 16.0).clamp(0.0, (pm.height() as f32 - 16.0).max(0.0));
        if let Some(bg) = rounded_rect_path(lx, ly, label_w, 16.0, 2.0) {
            let mut paint = Paint::default();
            paint.set_color(to_sk_color(color));
            pm.fill_path(&bg, &paint, FillRule::Winding, Transform::identity(), None);
        }
        if let Ok(shaped) = font_ctx.shape(&n.id, 11.0, 1.1, true, crate::dsl::Align::Start, None, Some(label_w)) {
            let tw = pm.width() as i32;
            let th = pm.height() as i32;
            let pixels = pm.pixels_mut();
            let ox = (lx + 3.0) as i32;
            let oy = (ly + 1.0) as i32;
            shaped.buffer.draw(
                &mut font_ctx.font_system,
                &mut font_ctx.swash_cache,
                CtColor::rgb(255, 255, 255),
                |gx, gy, gw, gh, c| {
                    let a = c.a();
                    if a == 0 {
                        return;
                    }
                    let src_a = a as f32 / 255.0;
                    let inv_a = 1.0 - src_a;
                    for py in 0..gh as i32 {
                        let ty = oy + gy + py;
                        if ty < 0 || ty >= th {
                            continue;
                        }
                        for px in 0..gw as i32 {
                            let tx = ox + gx + px;
                            if tx < 0 || tx >= tw {
                                continue;
                            }
                            let idx = (ty * tw + tx) as usize;
                            let dst = pixels[idx];
                            let r = (255.0 * src_a + dst.red() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
                            let g = (255.0 * src_a + dst.green() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
                            let b = (255.0 * src_a + dst.blue() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
                            if let Some(p) = PremultipliedColorU8::from_rgba(r, g, b, 255) {
                                pixels[idx] = p;
                            }
                        }
                    }
                },
            );
        }
        draw_debug_nodes(pm, &n.children, flagged, font_ctx);
    }
}

pub fn save_pixmap_with_quality(pm: &Pixmap, path: &Path, quality: u8) -> Result<(), String> {
    save_pixmap_with_meta(pm, path, quality, None)
}

/// Encode a `Pixmap` to PNG bytes, automatically dropping the alpha channel (`Rgb8`) when all
/// pixels are opaque (~15–25% smaller files and faster encoding). Set `fast = true` for interactive
/// previews or PNG frame sequences.
pub fn encode_pixmap_png(pm: &Pixmap, fast: bool) -> Result<Vec<u8>, String> {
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
pub fn pixmap_to_rgb_bytes(pm: &Pixmap) -> Vec<u8> {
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

/// Save rendered pixmap as PNG, JPEG, or WebP. For PNG outputs, optionally embeds the source
/// Picta DSL inside a standard `iTXt` metadata chunk (`picta_dsl`) so any exported PNG can
/// be dragged straight back into Picta Studio for lossless layer editing.
pub fn save_pixmap_with_meta(
    pm: &Pixmap,
    path: &Path,
    quality: u8,
    dsl_meta: Option<&str>,
) -> Result<(), String> {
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
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut writer, quality.clamp(1, 100));
        enc.encode(&rgb, pm.width(), pm.height(), image::ExtendedColorType::Rgb8)
            .map_err(|e| format!("failed encoding JPEG '{}': {e}", path.display()))
    } else if ext == "png" {
        let mut png_bytes = encode_pixmap_png(pm, false)?;
        if let Some(dsl) = dsl_meta {
            png_bytes = inject_png_itxt(&png_bytes, "picta_dsl", dsl);
        }
        std::fs::write(path, png_bytes)
            .map_err(|e| format!("failed saving '{}': {e}", path.display()))
    } else {
        let rgba = pixmap_to_rgba(pm);
        rgba.save(path)
            .map_err(|e| format!("failed saving '{}': {e}", path.display()))
    }
}

/// Inject a standard PNG `iTXt` (UTF-8 uncompressed) chunk immediately before `IEND`.
pub fn inject_png_itxt(png: &[u8], keyword: &str, text: &str) -> Vec<u8> {
    if png.len() < 20 || &png[..8] != b"\x89PNG\r\n\x1a\n" {
        return png.to_vec();
    }
    // Locate IEND chunk boundary (last 12 bytes of a valid PNG).
    let iend_pos = png.len().saturating_sub(12);
    if &png[iend_pos + 4..iend_pos + 8] != b"IEND" {
        return png.to_vec();
    }
    let mut data = Vec::with_capacity(keyword.len() + 5 + text.len());
    data.extend_from_slice(keyword.as_bytes());
    data.push(0); // null separator after keyword
    data.push(0); // compression flag = 0 (uncompressed)
    data.push(0); // compression method = 0
    data.push(0); // language tag empty + null
    data.push(0); // translated keyword empty + null
    data.extend_from_slice(text.as_bytes());

    let mut out = Vec::with_capacity(png.len() + data.len() + 12);
    out.extend_from_slice(&png[..iend_pos]);
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(b"iTXt");
    out.extend_from_slice(&data);
    let crc = png_crc32(b"iTXt", &data);
    out.extend_from_slice(&crc.to_be_bytes());
    out.extend_from_slice(&png[iend_pos..]);
    out
}

/// Extract embedded `picta_dsl` UTF-8 text from a Picta-exported PNG's `iTXt` chunk.
pub fn extract_png_dsl(png: &[u8]) -> Option<String> {
    if png.len() < 20 || &png[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let mut pos = 8usize;
    while pos + 12 <= png.len() {
        let len = u32::from_be_bytes([png[pos], png[pos + 1], png[pos + 2], png[pos + 3]]) as usize;
        let ctype = &png[pos + 4..pos + 8];
        let data_start = pos + 8;
        let data_end = data_start.saturating_add(len);
        if data_end + 4 > png.len() {
            break;
        }
        if ctype == b"iTXt" {
            let chunk = &png[data_start..data_end];
            if let Some(rest) = chunk.strip_prefix(b"picta_dsl\0") {
                if rest.len() >= 4 && rest[0] == 0 {
                    // Skip compression flag (1), method (1), language tag\0, translated keyword\0
                    let after_hdr = &rest[2..];
                    if let Some(n1) = after_hdr.iter().position(|&b| b == 0) {
                        let after_lang = &after_hdr[n1 + 1..];
                        if let Some(n2) = after_lang.iter().position(|&b| b == 0) {
                            let text_bytes = &after_lang[n2 + 1..];
                            if let Ok(s) = std::str::from_utf8(text_bytes) {
                                return Some(s.to_string());
                            }
                        }
                    }
                }
            }
        }
        pos = data_end + 4;
    }
    None
}

fn png_crc32(ctype: &[u8], data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in ctype.iter().chain(data.iter()) {
        crc ^= b as u32;
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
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

fn arch_path(w: f32, h: f32) -> Option<SkPath> {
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

fn apply_device_frame(pm: &mut Pixmap, kind: FrameKind, bg_opt: Option<Color>) -> Result<(), String> {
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
            // Subtle macOS window control dots
            let dot_r = (bar_h * 0.16).clamp(3.0, 5.5);
            let dot_y = bar_h * 0.5;
            let dot_colors = [
                Color { r: 239, g: 95, b: 86, a: 220 },
                Color { r: 245, g: 189, b: 68, a: 220 },
                Color { r: 96, g: 196, b: 84, a: 220 },
            ];
            for (i, dc) in dot_colors.iter().enumerate() {
                let cx = 16.0 + i as f32 * (dot_r * 3.1);
                if let Some(dp) = rounded_rect_path(cx - dot_r, dot_y - dot_r, dot_r * 2.0, dot_r * 2.0, dot_r) {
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
            // Fit screenshot cleanly into the viewport below the bar
            let vp_h = (h as f32 - bar_h).round().max(1.0) as u32;
            let content_img = image::imageops::resize(&src, w, vp_h, FilterType::Lanczos3);
            let content_pm = rgba_to_pixmap(&content_img)?;
            framed.draw_pixmap(0, bar_h as i32, content_pm.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
            // Clip outer window rounded corners + crisp 1px rim
            apply_filter(&mut framed, &Filter::Round(radius), Path::new("."))?;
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
            let inner_img = image::imageops::resize(&src, iw, ih, FilterType::Lanczos3);
            let mut inner_pm = rgba_to_pixmap(&inner_img)?;
            apply_filter(&mut inner_pm, &Filter::Round(inner_r), Path::new("."))?;
            framed.draw_pixmap(bezel.round() as i32, bezel.round() as i32, inner_pm.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
            // Subtle top dynamic island pill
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

pub fn pixmap_to_rgba(pm: &Pixmap) -> RgbaImage {
    let mut buf = vec![0u8; (pm.width() * pm.height() * 4) as usize];
    for (i, p) in pm.pixels().iter().enumerate() {
        let a = p.alpha();
        let (r, g, b) = if a == 0 {
            (0, 0, 0)
        } else if a == 255 {
            (p.red(), p.green(), p.blue())
        } else {
            let af = a as f32 / 255.0;
            (
                (p.red() as f32 / af).round().clamp(0.0, 255.0) as u8,
                (p.green() as f32 / af).round().clamp(0.0, 255.0) as u8,
                (p.blue() as f32 / af).round().clamp(0.0, 255.0) as u8,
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

fn rgba_to_pixmap(img: &RgbaImage) -> Result<Pixmap, String> {
    let mut pm = Pixmap::new(img.width(), img.height())
        .ok_or("failed allocating pixmap from image")?;
    for (dst, src) in pm.pixels_mut().iter_mut().zip(img.pixels()) {
        let [r, g, b, a] = src.0;
        let af = a as f32 / 255.0;
        let pr = (r as f32 * af).round().min(a as f32) as u8;
        let pg = (g as f32 * af).round().min(a as f32) as u8;
        let pb = (b as f32 * af).round().min(a as f32) as u8;
        if let Some(p) = PremultipliedColorU8::from_rgba(pr, pg, pb, a) {
            *dst = p;
        }
    }
    Ok(pm)
}

fn to_sk_color(c: Color) -> SkColor {
    SkColor::from_rgba8(c.r, c.g, c.b, c.a)
}

/// Sample median WCAG relative luminance of rendered backdrop inside `rect`,
/// compositing over optional parent canvas when rendering on an offscreen surface.
fn sample_backdrop_luminance(
    pm: &Pixmap,
    rect: RectF,
    fallback_bg: Option<(&Pixmap, RectF)>,
) -> f32 {
    let pw = pm.width() as i32;
    let ph = pm.height() as i32;
    let x0 = (rect.x.floor() as i32).clamp(0, pw);
    let y0 = (rect.y.floor() as i32).clamp(0, ph);
    let x1 = (rect.right().ceil() as i32).clamp(0, pw);
    let y1 = (rect.bottom().ceil() as i32).clamp(0, ph);
    if x1 <= x0 || y1 <= y0 {
        return 0.0;
    }

    let step_x = ((x1 - x0) / 20).max(1);
    let step_y = ((y1 - y0) / 20).max(1);
    let pixels = pm.pixels();
    let mut lums = Vec::with_capacity(400);

    let mut y = y0;
    while y < y1 {
        let mut x = x0;
        while x < x1 {
            let mut p = pixels[(y * pw + x) as usize];
            if p.alpha() < 255 {
                if let Some((bg_pm, bg_rect)) = fallback_bg {
                    let bx = (bg_rect.x.floor() as i32 + (x - x0)).clamp(0, bg_pm.width() as i32 - 1);
                    let by = (bg_rect.y.floor() as i32 + (y - y0)).clamp(0, bg_pm.height() as i32 - 1);
                    let bp = bg_pm.pixels()[(by * bg_pm.width() as i32 + bx) as usize];
                    let inv_a = 1.0 - (p.alpha() as f32 / 255.0);
                    let r = (p.red() as f32 + bp.red() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
                    let g = (p.green() as f32 + bp.green() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
                    let b = (p.blue() as f32 + bp.blue() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
                    let a = (p.alpha() as f32 + bp.alpha() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
                    if let Some(comp) = PremultipliedColorU8::from_rgba(r.min(a), g.min(a), b.min(a), a) {
                        p = comp;
                    }
                }
            }
            let a = p.alpha();
            let (r, g, b) = if a == 0 {
                (0, 0, 0)
            } else {
                let af = a as f32 / 255.0;
                (
                    (p.red() as f32 / af).round().clamp(0.0, 255.0) as u8,
                    (p.green() as f32 / af).round().clamp(0.0, 255.0) as u8,
                    (p.blue() as f32 / af).round().clamp(0.0, 255.0) as u8,
                )
            };
            lums.push(relative_luminance(r, g, b));
            x += step_x;
        }
        y += step_y;
    }

    if lums.is_empty() {
        return 0.0;
    }
    lums.sort_by(|a, b| a.total_cmp(b));
    lums[lums.len() / 2]
}

pub fn contrast_ratio(l1: f32, l2: f32) -> f32 {
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

pub fn pick_auto_text_color(backdrop_lum: f32) -> Color {
    let dark = Color { r: 15, g: 23, b: 42, a: 255 }; // #0f172a
    let white_ratio = contrast_ratio(1.0, backdrop_lum);
    let dark_ratio = contrast_ratio(relative_luminance(dark.r, dark.g, dark.b), backdrop_lum);
    if white_ratio >= dark_ratio {
        Color::WHITE
    } else {
        dark
    }
}

pub fn relative_luminance(r: u8, g: u8, b: u8) -> f32 {
    fn chan(v: u8) -> f32 {
        let s = v as f32 / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * chan(r) + 0.7152 * chan(g) + 0.0722 * chan(b)
}

fn apply_motion_blur(pm: &mut Pixmap, angle_deg: f32, dist: f32) -> Result<(), String> {
    let w = pm.width() as i32;
    let h = pm.height() as i32;
    let src = pm.pixels().to_vec();
    let rad = angle_deg.to_radians();
    let dx = rad.cos();
    let dy = rad.sin();
    let half = (dist * 0.5).clamp(1.0, 60.0);
    let steps = (dist.round() as i32).clamp(3, 31) | 1; // odd count
    let mid = steps / 2;

    for y in 0..h {
        for x in 0..w {
            let mut sr = 0.0f32;
            let mut sg = 0.0f32;
            let mut sb = 0.0f32;
            let mut sa = 0.0f32;
            let mut wsum = 0.0f32;
            for k in -mid..=mid {
                let t = k as f32 / mid.max(1) as f32;
                let wt = 1.0 - 0.45 * t.abs();
                let sx = (x as f32 + dx * t * half).round().clamp(0.0, (w - 1) as f32) as i32;
                let sy = (y as f32 + dy * t * half).round().clamp(0.0, (h - 1) as f32) as i32;
                let p = src[(sy * w + sx) as usize];
                sr += p.red() as f32 * wt;
                sg += p.green() as f32 * wt;
                sb += p.blue() as f32 * wt;
                sa += p.alpha() as f32 * wt;
                wsum += wt;
            }
            let a = (sa / wsum).round().clamp(0.0, 255.0) as u8;
            let r = (sr / wsum).round().clamp(0.0, a as f32) as u8;
            let g = (sg / wsum).round().clamp(0.0, a as f32) as u8;
            let b = (sb / wsum).round().clamp(0.0, a as f32) as u8;
            if let Some(np) = PremultipliedColorU8::from_rgba(r, g, b, a) {
                pm.pixels_mut()[(y * w + x) as usize] = np;
            }
        }
    }
    Ok(())
}

fn apply_chromatic(pm: &mut Pixmap, dx: f32, dy: f32) -> Result<(), String> {
    let w = pm.width() as i32;
    let h = pm.height() as i32;
    let src = pm.pixels().to_vec();
    let ox = dx.round() as i32;
    let oy = dy.round() as i32;

    for y in 0..h {
        for x in 0..w {
            let rx = (x + ox).clamp(0, w - 1);
            let ry = (y + oy).clamp(0, h - 1);
            let bx = (x - ox).clamp(0, w - 1);
            let by = (y - oy).clamp(0, h - 1);
            let pr = src[(ry * w + rx) as usize];
            let pg = src[(y * w + x) as usize];
            let pb = src[(by * w + bx) as usize];
            let a = pg.alpha().max(pr.alpha()).max(pb.alpha());
            let r = pr.red().min(a);
            let g = pg.green().min(a);
            let b = pb.blue().min(a);
            if let Some(np) = PremultipliedColorU8::from_rgba(r, g, b, a) {
                pm.pixels_mut()[(y * w + x) as usize] = np;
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
        let af = a as f32 / 255.0;
        let x = (idx % w) as f32;
        let y = (idx / w) as f32;
        let rx = x * ca + y * sa;
        let ry = -x * sa + y * ca;
        let gx = ((rx.rem_euclid(cell)) - half).abs();
        let gy = ((ry.rem_euclid(cell)) - half).abs();
        let dist = (gx * gx + gy * gy).sqrt();

        let ur = (p.red() as f32 / af).clamp(0.0, 255.0);
        let ug = (p.green() as f32 / af).clamp(0.0, 255.0);
        let ub = (p.blue() as f32 / af).clamp(0.0, 255.0);
        let lum = (0.2126 * ur + 0.7152 * ug + 0.0722 * ub) / 255.0;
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
        let af = a as f32 / 255.0;
        let r = (p.red() as f32 / af / 255.0).clamp(0.0, 1.0);
        let mut g = (p.green() as f32 / af / 255.0).clamp(0.0, 1.0);
        let mut b = (p.blue() as f32 / af / 255.0).clamp(0.0, 1.0);

        let dist = ((r - kr).powi(2) + (g - kg).powi(2) + (b - kb).powi(2)).sqrt() / 1.73205;
        let mut keep = if dist <= tolerance {
            0.0
        } else if dist < tolerance + feather {
            let t = (dist - tolerance) / feather.max(0.001);
            t * t * (3.0 - 2.0 * t)
        } else {
            1.0
        };

        // For green/blue chroma screens, also key shadowed green pixels cleanly and despill edges.
        if is_green_screen {
            let g_excess = g - r.max(b);
            if g_excess > 0.14 && g > 0.22 {
                let k2 = (1.0 - ((g_excess - 0.14) / (feather + 0.12)).clamp(0.0, 1.0)).powf(1.4);
                keep = keep.min(k2);
            }
            // Spill suppression removes green fringe on semi-transparent edges.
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

fn apply_rim_light(
    pm: &mut Pixmap,
    color: Color,
    dir: Option<Direction>,
    width: f32,
    strength: f32,
) -> Result<(), String> {
    let w = pm.width() as i32;
    let h = pm.height() as i32;
    let alpha_buf: Vec<u8> = pm.pixels().iter().map(|p| p.alpha()).collect();
    let max_d = width.ceil().clamp(1.0, 48.0) as i32;
    let dirs: &[(i32, i32)] = match dir {
        Some(Direction::Left) => &[(-1, 0), (-1, -1), (-1, 1)],
        Some(Direction::Right) => &[(1, 0), (1, -1), (1, 1)],
        Some(Direction::Top) => &[(0, -1), (-1, -1), (1, -1)],
        Some(Direction::Bottom) => &[(0, 1), (-1, 1), (1, 1)],
        None => &[(-1, 0), (1, 0), (0, -1), (0, 1), (-1, -1), (1, -1), (-1, 1), (1, 1)],
    };

    let cr = color.r as f32 / 255.0;
    let cg = color.g as f32 / 255.0;
    let cb = color.b as f32 / 255.0;
    let ca = (color.a as f32 / 255.0) * strength;

    for y in 0..h {
        for x in 0..w {
            let idx = (y * w + x) as usize;
            let a = alpha_buf[idx];
            if a < 16 {
                continue;
            }
            let mut min_dist = (max_d + 1) as f32;
            for &(dx, dy) in dirs {
                let step_len = if dx != 0 && dy != 0 { 1.4142f32 } else { 1.0 };
                for k in 1..=max_d {
                    let sx = x + dx * k;
                    let sy = y + dy * k;
                    let outside = sx < 0 || sx >= w || sy < 0 || sy >= h;
                    let transparent = outside || alpha_buf[(sy * w + sx) as usize] < 40;
                    if transparent {
                        min_dist = min_dist.min(k as f32 * step_len);
                        break;
                    }
                }
            }
            if min_dist > width {
                continue;
            }
            let rim = (1.0 - min_dist / width).clamp(0.0, 1.0).powf(1.6) * ca;
            if rim <= 0.005 {
                continue;
            }
            let p = pm.pixels()[idx];
            let af = a as f32 / 255.0;
            let dr = (p.red() as f32 / af / 255.0).clamp(0.0, 1.0);
            let dg = (p.green() as f32 / af / 255.0).clamp(0.0, 1.0);
            let db = (p.blue() as f32 / af / 255.0).clamp(0.0, 1.0);
            // Screen blend rim light onto subject edges.
            let sr = (1.0 - (1.0 - dr) * (1.0 - cr * rim)).clamp(0.0, 1.0);
            let sg = (1.0 - (1.0 - dg) * (1.0 - cg * rim)).clamp(0.0, 1.0);
            let sb = (1.0 - (1.0 - db) * (1.0 - cb * rim)).clamp(0.0, 1.0);
            let nr = (sr * 255.0 * af).round().clamp(0.0, a as f32) as u8;
            let ng = (sg * 255.0 * af).round().clamp(0.0, a as f32) as u8;
            let nb = (sb * 255.0 * af).round().clamp(0.0, a as f32) as u8;
            if let Some(np) = PremultipliedColorU8::from_rgba(nr, ng, nb, a) {
                pm.pixels_mut()[idx] = np;
            }
        }
    }
    Ok(())
}

fn apply_vibrance(pm: &mut Pixmap, amount: f32) {
    for p in pm.pixels_mut() {
        let a = p.alpha();
        if a == 0 {
            continue;
        }
        let af = a as f32 / 255.0;
        let r = (p.red() as f32 / af / 255.0).clamp(0.0, 1.0);
        let g = (p.green() as f32 / af / 255.0).clamp(0.0, 1.0);
        let b = (p.blue() as f32 / af / 255.0).clamp(0.0, 1.0);
        let max_c = r.max(g).max(b);
        let avg = (r + g + b) / 3.0;
        let sat = max_c - r.min(g).min(b);
        // Boost low-saturation pixels more strongly while protecting already-saturated hues.
        let amt = amount * (1.0 - sat);
        let nr = ((r + (r - avg) * amt).clamp(0.0, 1.0) * 255.0 * af).round().clamp(0.0, a as f32) as u8;
        let ng = ((g + (g - avg) * amt).clamp(0.0, 1.0) * 255.0 * af).round().clamp(0.0, a as f32) as u8;
        let nb = ((b + (b - avg) * amt).clamp(0.0, 1.0) * 255.0 * af).round().clamp(0.0, a as f32) as u8;
        if let Some(np) = PremultipliedColorU8::from_rgba(nr, ng, nb, a) {
            *p = np;
        }
    }
}

fn apply_levels(
    pm: &mut Pixmap,
    in_black: f32,
    gamma: f32,
    in_white: f32,
    out_black: f32,
    out_white: f32,
) {
    let inv_span = 1.0 / (in_white - in_black).max(0.01);
    let inv_gamma = 1.0 / gamma.max(0.1);
    let out_span = out_white - out_black;
    let map_c = |v: f32| -> f32 {
        let norm = ((v - in_black) * inv_span).clamp(0.0, 1.0).powf(inv_gamma);
        (out_black + norm * out_span).clamp(0.0, 1.0)
    };
    for p in pm.pixels_mut() {
        let a = p.alpha();
        if a == 0 {
            continue;
        }
        let af = a as f32 / 255.0;
        let r = map_c((p.red() as f32 / af / 255.0).clamp(0.0, 1.0));
        let g = map_c((p.green() as f32 / af / 255.0).clamp(0.0, 1.0));
        let b = map_c((p.blue() as f32 / af / 255.0).clamp(0.0, 1.0));
        let nr = (r * 255.0 * af).round().clamp(0.0, a as f32) as u8;
        let ng = (g * 255.0 * af).round().clamp(0.0, a as f32) as u8;
        let nb = (b * 255.0 * af).round().clamp(0.0, a as f32) as u8;
        if let Some(np) = PremultipliedColorU8::from_rgba(nr, ng, nb, a) {
            *p = np;
        }
    }
}

fn apply_sharpen(pm: &mut Pixmap, amount: f32) {
    let w = pm.width() as i32;
    let h = pm.height() as i32;
    if w < 3 || h < 3 {
        return;
    }
    let src = pm.pixels().to_vec();
    let dst = pm.pixels_mut();
    for y in 1..(h - 1) {
        for x in 1..(w - 1) {
            let idx = (y * w + x) as usize;
            let c = src[idx];
            let a = c.alpha();
            if a == 0 {
                continue;
            }
            let up = src[((y - 1) * w + x) as usize];
            let dn = src[((y + 1) * w + x) as usize];
            let lf = src[(y * w + (x - 1)) as usize];
            let rt = src[(y * w + (x + 1)) as usize];
            let blur_r = (up.red() as f32 + dn.red() as f32 + lf.red() as f32 + rt.red() as f32) * 0.25;
            let blur_g = (up.green() as f32 + dn.green() as f32 + lf.green() as f32 + rt.green() as f32) * 0.25;
            let blur_b = (up.blue() as f32 + dn.blue() as f32 + lf.blue() as f32 + rt.blue() as f32) * 0.25;
            let nr = (c.red() as f32 + (c.red() as f32 - blur_r) * amount).round().clamp(0.0, a as f32) as u8;
            let ng = (c.green() as f32 + (c.green() as f32 - blur_g) * amount).round().clamp(0.0, a as f32) as u8;
            let nb = (c.blue() as f32 + (c.blue() as f32 - blur_b) * amount).round().clamp(0.0, a as f32) as u8;
            if let Some(np) = PremultipliedColorU8::from_rgba(nr, ng, nb, a) {
                dst[idx] = np;
            }
        }
    }
}
