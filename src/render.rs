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

use crate::dsl::{
    Align, Background, BlendKind, BoxProps, Color, Direction, Document, Filter, Fit, Focus,
    FontWeight, FrameKind, MaskShape, NodeKind, SealStyle, TextColor,
};
use crate::font::{compute_glyph_offsets, FontCtx, TextStyle};
use crate::layout::{resolve_path, RectF, ResolvedNode};
use crate::oracle::Diagnostic;
use crate::probe;

#[derive(Debug, Clone, Copy)]
pub struct BackdropPoint {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub lum: f32,
}

#[derive(Debug, Clone, Copy)]
pub struct BackdropStats {
    pub low: BackdropPoint,
    pub median: BackdropPoint,
    pub high: BackdropPoint,
}

#[derive(Debug, Clone)]
pub struct TextSample {
    pub node_id: String,
    pub size: f32,
    pub bold: bool,
    pub effective_alpha: f32,
    pub worst_ratio: f32,
    pub worst_fg_lum: f32,
    pub worst_bg_lum: f32,
}

struct TextProbeTile {
    fg: Vec<(f32, f32, u8)>,
    bg: Vec<(f32, f32)>,
}

struct TextProbe {
    node_id: String,
    size: f32,
    bold: bool,
    effective_alpha: f32,
    force_invisible: bool,
    tiles: Vec<TextProbeTile>,
    fallback_bg: Vec<(f32, f32)>,
}

struct GlyphMask {
    ox: i32,
    oy: i32,
    w: usize,
    h: usize,
    data: Vec<u8>,
}

impl GlyphMask {
    fn new(ox: i32, oy: i32, w: usize, h: usize) -> Self {
        Self { ox, oy, w: w.max(1), h: h.max(1), data: vec![0u8; w.max(1) * h.max(1)] }
    }
    #[inline]
    fn record(&mut self, px: i32, py: i32, cov: u8) {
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

pub struct RenderOutput {
    pub pixmap: Pixmap,
    pub text_samples: Vec<TextSample>,
}

type RgbaCacheMap = HashMap<(PathBuf, u128), Arc<RgbaImage>>;
type FittedCacheMap = HashMap<(PathBuf, u128, u32, u32, u8, u8), Arc<Pixmap>>;
type FilteredCacheMap = HashMap<(PathBuf, u128, u32, u32, u8, u8, u32, String), Arc<Pixmap>>;

/// Process-wide mtime-validated decoded RGBA image cache (eliminates repeat JPEG/PNG disk decodes in batch/multi-preset runs).
/// ponytail: capped at 16 entries with full clear on overflow; replace with LRU if >16 distinct large images per session matter.
pub fn load_rgba_cached(path: &Path) -> Result<Arc<RgbaImage>, String> {
    static CACHE: OnceLock<Mutex<RgbaCacheMap>> = OnceLock::new();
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

/// Cached fitted & premultiplied Pixmap for static `img` nodes (avoids repeat resize & focus crop across batch/autofix passes).
/// ponytail: capped at 16 entries with full clear on overflow; replace with LRU if >16 distinct fitted sizes per session matter.
fn load_fitted_pixmap_cached(
    path: &Path,
    tw: u32,
    th: u32,
    fit: Fit,
    focus: Focus,
) -> Result<Arc<Pixmap>, String> {
    static FIT_CACHE: OnceLock<Mutex<FittedCacheMap>> = OnceLock::new();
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

/// Cached post-filter `Pixmap` for `img` nodes (eliminates repeat filter passes across autofix/batch renders).
/// ponytail: capped at 16 entries with full clear on overflow; replace with LRU if >16 distinct filtered images per session matter.
#[allow(clippy::too_many_arguments)]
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
    static FILTERED_CACHE: OnceLock<Mutex<FilteredCacheMap>> = OnceLock::new();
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

    let mut text_probes = Vec::new();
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
            let probe_start = text_probes.len();
            paint_node(
                &mut clipped,
                node_ref,
                font_ctx,
                base_dir,
                text_probes,
                Some(backdrop_ref.unwrap_or((target, 0.0, 0.0))),
                ancestor_opacity,
                screen_tf,
                doc_scale,
            )?;
            let mp = PixmapPaint { blend_mode: BlendMode::DestinationIn, ..PixmapPaint::default() };
            clipped.draw_pixmap(0, 0, mask_pm.as_ref(), &mp, Transform::identity(), None);
            prune_erased_probe_points(
                &mut text_probes[probe_start..],
                screen_tf,
                ProbePruneMode::ClipMask(&mask_pm),
            );
            let cp = PixmapPaint {
                blend_mode: to_blend_mode(node_ref.node.common.blend),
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
                node_ref,
                font_ctx,
                base_dir,
                text_probes,
                Some(backdrop_ref.unwrap_or((target, 0.0, 0.0))),
                ancestor_opacity,
                screen_tf,
                doc_scale,
            )?;
            target.draw_pixmap(0, 0, capture.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
            prev_mask = Some(capture);
        } else {
            paint_node(
                target,
                node_ref,
                font_ctx,
                base_dir,
                text_probes,
                backdrop_ref,
                ancestor_opacity,
                screen_tf,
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

fn collect_invisible_text_probes(rnode: &ResolvedNode, text_probes: &mut Vec<TextProbe>) {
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

#[allow(clippy::too_many_arguments)]
fn paint_node(
    target: &mut Pixmap,
    rnode: &ResolvedNode,
    font_ctx: &mut FontCtx,
    base_dir: &Path,
    text_probes: &mut Vec<TextProbe>,
    backdrop_ref: Option<(&Pixmap, f32, f32)>,
    ancestor_opacity: f32,
    screen_tf: Transform,
    doc_scale: f32,
) -> Result<(), String> {
    // Non-destructive adjustment layer: applies its filter pipe onto the composited canvas,
    // optionally scoped by one or more parametric/image local masks (intersected via product).
    if matches!(rnode.node.kind, NodeKind::Adjust) {
        apply_adjust_filters(target, &rnode.node.common.filters, base_dir)?;
        return Ok(());
    }

    let alpha = rnode.node.common.alpha.clamp(0.0, 1.0);
    if alpha <= 0.001 {
        collect_invisible_text_probes(rnode, text_probes);
        return Ok(());
    }
    let rect = rnode.rect;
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
        has_post_filters || has_glow || box_clip.is_some() || has_blend || has_transform;
    if needs_offscreen {
        let lw = rect.w.ceil().max(1.0) as u32;
        let lh = rect.h.ceil().max(1.0) as u32;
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
            paint_node_inner(
                &mut local,
                rnode,
                -rect.x,
                -rect.y,
                font_ctx,
                base_dir,
                text_probes,
                Some(child_bg),
                eff_opacity,
                child_screen_tf,
                true,
                doc_scale,
            )?;
            if let Some(radius) = box_clip {
                apply_filter(&mut local, &Filter::Round(radius), base_dir)?;
            }
            apply_filter_pipe(&mut local, &rnode.node.common.filters, base_dir)?;
            let has_mask_filter = rnode.node.common.filters.iter().any(|f| {
                matches!(
                    f,
                    Filter::Mask(_) | Filter::MaskImg { .. } | Filter::Round(_) | Filter::ChromaKey { .. }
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

        // Paint deferred text scrim onto target AFTER post-filters ran on `local`, using filtered text pixels
        // so text filters (e.g. `tint`/`exposure`) don't corrupt the scrim and auto-scrim picks the right polarity.
        if let NodeKind::Text { size, weight, .. } = &rnode.node.kind {
            if let Some(Filter::Scrim(strength)) = rnode
                .node
                .common
                .filters
                .iter()
                .find(|f| matches!(f, Filter::Scrim(_)))
            {
                let bg_arg = backdrop_ref.map(|(bg, ox, oy)| {
                    (
                        bg,
                        RectF {
                            x: shifted_rect.x + ox,
                            y: shifted_rect.y + oy,
                            w: shifted_rect.w,
                            h: shifted_rect.h,
                        },
                    )
                });
                let backdrop = sample_backdrop_stats(target, shifted_rect, bg_arg);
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
        let eff_opacity = ancestor_opacity * node_self_opacity(rnode);
        paint_node_inner(
            target,
            rnode,
            0.0,
            0.0,
            font_ctx,
            base_dir,
            text_probes,
            backdrop_ref,
            eff_opacity,
            screen_tf,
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
    defer_scrim: bool,
    doc_scale: f32,
) -> Result<(), String> {
    let x = rnode.rect.x + dx;
    let y = rnode.rect.y + dy;
    let w = rnode.rect.w;
    let h = rnode.rect.h;

    match &rnode.node.kind {
        NodeKind::Col(bp) | NodeKind::Row(bp) | NodeKind::Rect(bp) => {
            draw_box(target, x, y, w, h, bp);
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
            // Sample backdrop behind text (used for `color=auto` and inline `| scrim(auto)`).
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

            // Optional `| scrim(auto)` / `| scrim(0.5)` paints a rounded backdrop pill behind text
            // when not deferred to `paint_node` (deferred when post-filters run on offscreen `local`).
            if !defer_scrim {
                if let Some(Filter::Scrim(strength)) = rnode
                    .node
                    .common
                    .filters
                    .iter()
                    .find(|f| matches!(f, Filter::Scrim(_)))
                {
                    let logical_size = *size / doc_scale.max(0.25);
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
                                    let gx = ox + phys.x + px;
                                    let gy = oy + run.line_y as i32 + phys.y + py;
                                    if let Some(gm) = gmask.as_mut() {
                                        gm.record(gx, gy, c.a());
                                    }
                                    let a = ((c.a() as f32) * (cell_col.a() as f32 / 255.0))
                                        .round()
                                        .clamp(0.0, 255.0) as u8;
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
                        *size,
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

            let ox = ox_box;
            let oy = oy_box;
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
                                        let a = ((c.a() as f32) * (gc.a as f32 / 255.0)).round().clamp(0.0, 255.0) as u8;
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
                    *size,
                    weight.is_bold(),
                    effective_alpha,
                    &gm,
                    screen_tf,
                ) {
                    text_probes.push(probe);
                }
            }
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
    mut gmask: Option<&mut GlyphMask>,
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
            if outline_only && ring_a >= 1.0 {
                if let Some(gm) = gmask.as_deref_mut() {
                    gm.record(ox + mx - pad, oy + my - pad, ring_a.round().clamp(0.0, 255.0) as u8);
                }
            } else if !outline_only {
                if let Some(gm) = gmask.as_deref_mut() {
                    if inner >= 1.0 {
                        gm.record(ox + mx - pad, oy + my - pad, inner as u8);
                    } else if ring_a >= 1.0 {
                        // Mark stroke ring as non-background (1..=80) without counting it as fill fg (>=120).
                        gm.record(ox + mx - pad, oy + my - pad, (ring_a * 0.3).round().clamp(1.0, 80.0) as u8);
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
                                let a = ((c.a() as f32) * (gc.a as f32 / 255.0)).round().clamp(0.0, 255.0) as u8;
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
    let blurred_a = gaussian_blur_plane(&alpha, gw_u, gh_u, radius);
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
        let blurred_a = gaussian_blur_plane(&alpha, sw as usize, sh as usize, blur);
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
        blur_pixmap_fast(&crop, blur_radius)?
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

pub fn apply_adjust_filters(
    target: &mut Pixmap,
    filters: &[Filter],
    base_dir: &Path,
) -> Result<(), String> {
    let has_mask = filters.iter().any(|f| matches!(f, Filter::MaskImg { .. }));
    if !has_mask {
        return apply_filter_pipe(target, filters, base_dir);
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
                let mut m = (0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32) / 255.0;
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
        apply_filter_pipe(&mut graded, &grade_filters, base_dir)?;
        for ((d, g), &m) in target.pixels_mut().iter_mut().zip(graded.pixels().iter()).zip(combined.iter()) {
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
    Ok(())
}

fn apply_filter_pipe(pm: &mut Pixmap, filters: &[Filter], base_dir: &Path) -> Result<(), String> {
    for f in filters {
        apply_filter(pm, f, base_dir)?;
    }
    Ok(())
}

fn apply_filter(pm: &mut Pixmap, filter: &Filter, base_dir: &Path) -> Result<(), String> {
    match filter {
        Filter::Blur(radius) => {
            let radius = *radius;
            if radius > 0.1 {
                *pm = blur_pixmap_fast(pm, radius)?;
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
                let mp = PixmapPaint { blend_mode: BlendMode::DestinationIn, ..PixmapPaint::default() };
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
                let mp = PixmapPaint { blend_mode: BlendMode::DestinationIn, ..PixmapPaint::default() };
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
            let mp = PixmapPaint { blend_mode: BlendMode::SourceIn, ..PixmapPaint::default() };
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
        Filter::Exposure(ev) => {
            if ev.abs() > 1e-4 {
                apply_exposure(pm, *ev);
            }
        }
        Filter::Scrim(_) | Filter::Glass(_) | Filter::Shadow { .. } | Filter::Glow { .. } => {}
    }
    Ok(())
}

fn apply_exposure(pm: &mut Pixmap, ev: f32) {
    let gain = 2.0f32.powf(ev);
    let to_lin = |u: f32| if u <= 0.04045 { u / 12.92 } else { ((u + 0.055) / 1.055).powf(2.4) };
    let to_srgb = |l: f32| {
        let l = l.clamp(0.0, 1.0);
        if l <= 0.0031308 { l * 12.92 } else { 1.055 * l.powf(1.0 / 2.4) - 0.055 }
    };
    for p in pm.pixels_mut() {
        let a = p.alpha();
        if a == 0 {
            continue;
        }
        let af = a as f32 / 255.0;
        let r = (to_srgb(to_lin((p.red() as f32 / 255.0 / af).clamp(0.0, 1.0)) * gain) * a as f32)
            .round()
            .clamp(0.0, a as f32) as u8;
        let g = (to_srgb(to_lin((p.green() as f32 / 255.0 / af).clamp(0.0, 1.0)) * gain) * a as f32)
            .round()
            .clamp(0.0, a as f32) as u8;
        let b = (to_srgb(to_lin((p.blue() as f32 / 255.0 / af).clamp(0.0, 1.0)) * gain) * a as f32)
            .round()
            .clamp(0.0, a as f32) as u8;
        if let Some(np) = PremultipliedColorU8::from_rgba(r, g, b, a) {
            *p = np;
        }
    }
}

#[inline]
fn box_mean_1d(src: &[f32], dst: &mut [f32], r: usize, inv_k: f64) {
    let n = src.len();
    let mut sum = src[0] as f64 * (r as f64 + 1.0);
    for x in 1..=r {
        sum += src[x.min(n - 1)] as f64;
    }
    dst[0] = (sum * inv_k) as f32;
    for (x, slot) in dst.iter_mut().enumerate().skip(1) {
        let add_x = (x + r).min(n - 1);
        let sub_x = x.saturating_sub(r + 1);
        sum += src[add_x] as f64 - src[sub_x] as f64;
        *slot = (sum * inv_k) as f32;
    }
}

/// O(N) separable sliding-window box mean with clamp-to-edge boundaries.
fn box_mean(src: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    if w == 0 || h == 0 || r == 0 {
        return src.to_vec();
    }
    let inv_k = 1.0 / (2 * r + 1) as f64;
    let mut tmp = vec![0.0f32; w * h];
    for (dst_row, src_row) in tmp.chunks_mut(w).zip(src.chunks(w)) {
        box_mean_1d(src_row, dst_row, r, inv_k);
    }
    let mut out = vec![0.0f32; w * h];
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
fn gaussian_blur_plane(src: &[f32], w: usize, h: usize, sigma: f32) -> Vec<f32> {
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

fn blur_pixmap_fast(pm: &Pixmap, sigma: f32) -> Result<Pixmap, String> {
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
    for plane in &mut ch {
        *plane = gaussian_blur_plane(plane, w, h, sigma);
    }
    let mut out = Pixmap::new(pm.width(), pm.height()).ok_or("failed allocating blurred pixmap")?;
    for (i, dst) in out.pixels_mut().iter_mut().enumerate() {
        let a = ch[3][i].round().clamp(0.0, 255.0) as u8;
        let r = ch[0][i].round().clamp(0.0, a as f32) as u8;
        let g = ch[1][i].round().clamp(0.0, a as f32) as u8;
        let b = ch[2][i].round().clamp(0.0, a as f32) as u8;
        *dst = PremultipliedColorU8::from_rgba(r, g, b, a).unwrap_or(PremultipliedColorU8::TRANSPARENT);
    }
    Ok(out)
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
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut writer, quality.clamp(1, 100));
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

/// Sample p15/p50/p85 WCAG relative luminance + RGB of rendered backdrop inside `rect`,
/// compositing over optional parent canvas when rendering on an offscreen surface.
fn sample_backdrop_stats(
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

/// Effective WCAG relative luminance of a foreground color (including its alpha & node opacity)
/// alpha-composited over a backdrop sample point.
pub fn composite_fg_lum(fg: Color, node_opacity: f32, bg: BackdropPoint) -> f32 {
    let a = ((fg.a as f32 / 255.0) * node_opacity).clamp(0.0, 1.0);
    if a >= 0.999 {
        return relative_luminance(fg.r, fg.g, fg.b);
    }
    let r = (fg.r as f32 * a + bg.r as f32 * (1.0 - a)).round().clamp(0.0, 255.0) as u8;
    let g = (fg.g as f32 * a + bg.g as f32 * (1.0 - a)).round().clamp(0.0, 255.0) as u8;
    let b = (fg.b as f32 * a + bg.b as f32 * (1.0 - a)).round().clamp(0.0, 255.0) as u8;
    relative_luminance(r, g, b)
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

#[allow(clippy::too_many_arguments)]
fn paint_text_scrim(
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
    let dark_scrim = Color { r: 15, g: 23, b: 42, a: 255 };
    let light_scrim = Color { r: 248, g: 250, b: 252, a: 255 };
    let dark_lum = relative_luminance(dark_scrim.r, dark_scrim.g, dark_scrim.b);
    let light_lum = relative_luminance(light_scrim.r, light_scrim.g, light_scrim.b);
    let scrim_base = if contrast_ratio(rep_fg_lum, dark_lum) >= contrast_ratio(rep_fg_lum, light_lum) {
        dark_scrim
    } else {
        light_scrim
    };

    let blend_pt = |pt: BackdropPoint, a: f32| -> BackdropPoint {
        let r = (pt.r as f32 * (1.0 - a) + scrim_base.r as f32 * a).round().clamp(0.0, 255.0) as u8;
        let g = (pt.g as f32 * (1.0 - a) + scrim_base.g as f32 * a).round().clamp(0.0, 255.0) as u8;
        let b = (pt.b as f32 * (1.0 - a) + scrim_base.b as f32 * a).round().clamp(0.0, 255.0) as u8;
        BackdropPoint { r, g, b, lum: relative_luminance(r, g, b) }
    };

    let chosen_alpha = match strength {
        Some(a) => Some(a),
        None if cur_ratio < min_ratio => {
            let mut found = 0.90f32;
            for cand in [0.25f32, 0.40, 0.55, 0.70, 0.82, 0.90, 0.96] {
                let blended = BackdropStats {
                    low: blend_pt(backdrop.low, cand),
                    median: blend_pt(backdrop.median, cand),
                    high: blend_pt(backdrop.high, cand),
                };
                if worst_ratio(blended) >= min_ratio + 0.2 {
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
        let path = if scrim_tf == Transform::identity() {
            let sx = (rect.x - pad_x).max(0.0);
            let sy = (rect.y - pad_y).max(0.0);
            let sw = (rect.w + pad_x * 2.0).min(target.width() as f32 - sx);
            let sh = (rect.h + pad_y * 2.0).min(target.height() as f32 - sy);
            rounded_rect_path(sx, sy, sw, sh, 10.0)
        } else {
            rounded_rect_path(
                rect.x - pad_x,
                rect.y - pad_y,
                rect.w + pad_x * 2.0,
                rect.h + pad_y * 2.0,
                10.0,
            )
        };
        if let Some(path) = path {
            let mut paint = Paint::default();
            paint.set_color(to_sk_color(Color {
                a: (alpha * 255.0).round().clamp(0.0, 255.0) as u8,
                ..scrim_base
            }));
            paint.anti_alias = true;
            target.fill_path(&path, &paint, FillRule::Winding, scrim_tf, None);
        }
    }
}

fn sample_local_fg_swatch(local: &Pixmap) -> (Vec<Color>, f32) {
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
            let af = a as f32 / 255.0;
            let r = (p.red() as f32 / af).round().clamp(0.0, 255.0) as u8;
            let g = (p.green() as f32 / af).round().clamp(0.0, 255.0) as u8;
            let b = (p.blue() as f32 / af).round().clamp(0.0, 255.0) as u8;
            cols.push((relative_luminance(r, g, b), Color { r, g, b, a: 255 }));
        }
    }
    if cols.is_empty() {
        return (vec![Color::WHITE], max_a as f32 / 255.0);
    }
    cols.sort_by(|a, b| a.0.total_cmp(&b.0));
    let n = cols.len();
    let picks = vec![cols[n * 15 / 100].1, cols[n / 2].1, cols[(n * 85 / 100).min(n - 1)].1];
    (picks, max_a as f32 / 255.0)
}

#[inline]
fn map_screen_pt(tf: Transform, x: f32, y: f32) -> (f32, f32) {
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

fn extract_text_probe(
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

    // Collect overall clean background points in expanded tight glyph bounds.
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
        .map(|(x, y)| map_screen_pt(screen_tf, gm.ox as f32 + x as f32 + 0.5, gm.oy as f32 + y as f32 + 0.5))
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
                    let (sx, sy) =
                        map_screen_pt(screen_tf, gm.ox as f32 + x as f32 + 0.5, gm.oy as f32 + y as f32 + 0.5);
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
                .map(|(x, y)| map_screen_pt(screen_tf, gm.ox as f32 + x as f32 + 0.5, gm.oy as f32 + y as f32 + 0.5))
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

enum ProbePruneMode<'a> {
    Bounds(u32, u32),
    SurfaceMask { surface: &'a Pixmap, clip_bg: bool },
    ClipMask(&'a Pixmap),
}

fn prune_erased_probe_points(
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
    let af = a as f32 / 255.0;
    Some((
        (p.red() as f32 / af).round().clamp(0.0, 255.0) as u8,
        (p.green() as f32 / af).round().clamp(0.0, 255.0) as u8,
        (p.blue() as f32 / af).round().clamp(0.0, 255.0) as u8,
    ))
}

fn evaluate_text_probes(pixmap: &Pixmap, probes: &[TextProbe]) -> Vec<TextSample> {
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
                            ((or as f32 - (1.0 - c) * bg_med.r as f32) / c).round().clamp(0.0, 255.0) as u8,
                            ((og as f32 - (1.0 - c) * bg_med.g as f32) / c).round().clamp(0.0, 255.0) as u8,
                            ((ob as f32 - (1.0 - c) * bg_med.b as f32) / c).round().clamp(0.0, 255.0) as u8,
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
                let step_len = if dx != 0 && dy != 0 { std::f32::consts::SQRT_2 } else { 1.0 };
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
