use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use serde::Serialize;
use taffy::prelude::*;

use crate::asset::{load_rgba_cached, resolve_path};
use crate::dsl::{Align, Anchor, BoxProps, Dim, Document, Edges, Fit, Justify, Node, NodeKind};
use crate::font::{FontCtx, ShapedText, ShapedVertical, TextMetrics, TextStyle};
use crate::probe::EnergyMap;

#[derive(Debug, Clone, Copy, Serialize)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectF {
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn intersect_area(&self, other: &RectF) -> f32 {
        let ix = (self.right().min(other.right()) - self.x.max(other.x)).max(0.0);
        let iy = (self.bottom().min(other.bottom()) - self.y.max(other.y)).max(0.0);
        ix * iy
    }
}

#[derive(Clone)]
pub struct ResolvedNode {
    pub id: String,
    pub kind_name: &'static str,
    pub rect: RectF,
    pub parent_bounds: Option<RectF>,
    pub sibling_group: usize,
    pub is_background: bool,
    pub missing_glyphs: Vec<char>,
    pub natural_img_size: Option<(u32, u32)>,
    pub text_metrics: Option<TextMetrics>,
    pub shaped_text: Option<Arc<ShapedText>>,
    pub shaped_vertical: Option<Arc<ShapedVertical>>,
    pub node: Node,
    pub children: Vec<ResolvedNode>,
}

type CachedHorizontalText = (Option<f32>, Option<f32>, f32, Arc<ShapedText>);

enum LeafData<'a> {
    Text {
        content: &'a str,
        style: TextStyle<'a>,
        min_size: f32,
        fit: bool,
        max_w: Option<f32>,
        max_h: Option<f32>,
        /// Cached horizontal shape from `measure_leaf`: `(cap_w, avail_h, fitted_size, shaped)`.
        cached_h: Option<CachedHorizontalText>,
        /// Cached vertical shape from `measure_leaf`: `(avail_h, shaped)`.
        cached_v: Option<(Option<f32>, Arc<ShapedVertical>)>,
    },
    Img {
        nat_w: f32,
        nat_h: f32,
    },
    Fixed {
        w: f32,
        h: f32,
    },
}

pub fn solve(doc: &Document, font_ctx: &mut FontCtx, base_dir: &Path) -> Result<Vec<ResolvedNode>, String> {
    let canvas_rect = RectF {
        x: 0.0,
        y: 0.0,
        w: doc.width as f32,
        h: doc.height as f32,
    };

    let mut img_dims: HashMap<String, (u32, u32)> = HashMap::new();
    preload_img_dims(&doc.children, base_dir, &mut img_dims)?;

    let mut group_counter = 1usize;
    let mut resolved: Vec<(usize, ResolvedNode)> = Vec::new();

    // Direct children of canvas are background fill images, explicit-anchor overlays,
    // @auto* overlays (resolved after static siblings so they avoid overlaps), or flow items.
    let mut flow_nodes = Vec::new();
    let mut explicit_anchored = Vec::new();
    let mut auto_anchored = Vec::new();

    for (idx, child) in doc.children.iter().enumerate() {
        let is_bg_img = matches!(child.kind, NodeKind::Img { .. })
            && child.common.anchor.is_none()
            && child.common.w.is_none()
            && child.common.h.is_none();
        let is_adjust = matches!(child.kind, NodeKind::Adjust);

        if is_bg_img || is_adjust {
            let mut r = resolve_single_node(
                child,
                canvas_rect,
                Some(canvas_rect),
                0,
                true,
                font_ctx,
                &img_dims,
                &mut group_counter,
            )?;
            r.rect = canvas_rect;
            resolved.push((idx, r));
        } else if let Some(anchor) = child.common.anchor {
            if anchor.is_auto() {
                auto_anchored.push((idx, child));
            } else {
                explicit_anchored.push((idx, child));
            }
        } else {
            flow_nodes.push((idx, child));
        }
    }

    if !flow_nodes.is_empty() {
        let flow_refs: Vec<&Node> = flow_nodes.iter().map(|(_, n)| *n).collect();
        let flow_resolved = resolve_flex_children(
            &flow_refs,
            FlexDirection::Column,
            &BoxProps::default(),
            canvas_rect,
            Some(canvas_rect),
            0,
            font_ctx,
            &img_dims,
            base_dir,
            &mut group_counter,
        )?;
        for ((idx, _), r) in flow_nodes.into_iter().zip(flow_resolved) {
            resolved.push((idx, r));
        }
    }

    for (idx, child) in explicit_anchored {
        let r = resolve_anchored(
            child,
            canvas_rect,
            0,
            font_ctx,
            &img_dims,
            base_dir,
            &mut group_counter,
            &[],
            None,
        )?;
        resolved.push((idx, r));
    }

    if !auto_anchored.is_empty() {
        let energy = build_backdrop_energy(&doc.children, canvas_rect, true, base_dir);
        let mut placed_fg: Vec<RectF> = resolved
            .iter()
            .filter(|(_, r)| !r.is_background && r.rect.w > 1.0 && r.rect.h > 1.0)
            .map(|(_, r)| r.rect)
            .collect();
        for (idx, child) in auto_anchored {
            let r = resolve_anchored(
                child,
                canvas_rect,
                0,
                font_ctx,
                &img_dims,
                base_dir,
                &mut group_counter,
                &placed_fg,
                energy.as_ref(),
            )?;
            placed_fg.push(r.rect);
            resolved.push((idx, r));
        }
    }

    resolved.sort_by_key(|(idx, _)| *idx);
    Ok(resolved.into_iter().map(|(_, r)| r).collect())
}

fn build_backdrop_energy(
    siblings: &[Node],
    container_rect: RectF,
    is_canvas: bool,
    base_dir: &Path,
) -> Option<EnergyMap> {
    let mut bg_img = None;
    for child in siblings {
        if let NodeKind::Img { src, fit, focus } = &child.kind {
            let is_canvas_bg = is_canvas
                && child.common.anchor.is_none()
                && child.common.w.is_none()
                && child.common.h.is_none();
            let is_fill_bg = child.common.anchor == Some(Anchor::Fill);
            if (is_canvas_bg || is_fill_bg) && *fit == Fit::Cover {
                bg_img = Some((src.as_str(), *focus));
            }
        }
    }
    let (src, focus) = bg_img?;
    let path = resolve_path(base_dir, src);
    let img = load_rgba_cached(&path).ok()?;
    Some(EnergyMap::from_image_cover(
        &img,
        container_rect.w.round().max(1.0) as u32,
        container_rect.h.round().max(1.0) as u32,
        focus,
    ))
}

fn preload_img_dims(
    nodes: &[Node],
    base_dir: &Path,
    out: &mut HashMap<String, (u32, u32)>,
) -> Result<(), String> {
    for n in nodes {
        if let NodeKind::Img { src, .. } = &n.kind {
            if !out.contains_key(src) {
                let p = resolve_path(base_dir, src);
                let img = load_rgba_cached(&p)
                    .map_err(|e| format!("line {}: cannot read image '{}': {e}", n.line, p.display()))?;
                out.insert(src.clone(), img.dimensions());
            }
        }
        preload_img_dims(&n.children, base_dir, out)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn resolve_anchored(
    node: &Node,
    parent_rect: RectF,
    sibling_group: usize,
    font_ctx: &mut FontCtx,
    img_dims: &HashMap<String, (u32, u32)>,
    base_dir: &Path,
    group_counter: &mut usize,
    placed_fg: &[RectF],
    energy: Option<&EnergyMap>,
) -> Result<ResolvedNode, String> {
    let m = node.common.margin;
    let avail_w = (parent_rect.w - m.left - m.right).max(1.0);
    let avail_h = (parent_rect.h - m.top - m.bottom).max(1.0);

    let anchor = node.common.anchor.unwrap_or(Anchor::TopLeft);
    if anchor == Anchor::Fill {
        let fill_rect = RectF {
            x: parent_rect.x + m.left,
            y: parent_rect.y + m.top,
            w: avail_w,
            h: avail_h,
        };
        if node.children.is_empty() {
            return resolve_single_node(
                node,
                fill_rect,
                Some(parent_rect),
                sibling_group,
                true,
                font_ctx,
                img_dims,
                group_counter,
            );
        }
        let mut sized = node.clone();
        sized.common.w = Some(Dim::Px(avail_w));
        sized.common.h = Some(Dim::Px(avail_h));
        let (_, _, mut resolved) = measure_and_resolve_subtree(
            &sized,
            avail_w,
            avail_h,
            None,
            sibling_group,
            font_ctx,
            img_dims,
            base_dir,
            group_counter,
        )?;
        resolved.is_background = true;
        let dx = fill_rect.x - resolved.rect.x;
        let dy = fill_rect.y - resolved.rect.y;
        shift_tree(&mut resolved, dx, dy);
        fill_missing_parent_bounds(&mut resolved, parent_rect);
        return Ok(resolved);
    }

    let (w, h, mut resolved) = measure_and_resolve_subtree(
        node,
        avail_w,
        avail_h,
        None,
        sibling_group,
        font_ctx,
        img_dims,
        base_dir,
        group_counter,
    )?;

    let chosen_anchor = if anchor.is_auto() {
        pick_best_auto_anchor(anchor.auto_candidates(), parent_rect, m, w, h, placed_fg, energy)
    } else {
        anchor
    };

    let (x, y) = anchor_position(chosen_anchor, parent_rect, m, w, h);
    let dx = x - resolved.rect.x;
    let dy = y - resolved.rect.y;
    shift_tree(&mut resolved, dx, dy);
    fill_missing_parent_bounds(&mut resolved, parent_rect);
    Ok(resolved)
}

fn fill_missing_parent_bounds(node: &mut ResolvedNode, bounds: RectF) {
    if node.parent_bounds.is_none() {
        node.parent_bounds = Some(bounds);
    }
    for c in &mut node.children {
        fill_missing_parent_bounds(c, bounds);
    }
}

fn anchor_position(anchor: Anchor, parent_rect: RectF, m: Edges, w: f32, h: f32) -> (f32, f32) {
    let x = match anchor {
        Anchor::TopLeft | Anchor::Left | Anchor::BottomLeft | Anchor::Fill => parent_rect.x + m.left,
        Anchor::TopCenter | Anchor::Center | Anchor::BottomCenter => {
            parent_rect.x + (parent_rect.w - w) * 0.5 + (m.left - m.right)
        }
        Anchor::TopRight | Anchor::Right | Anchor::BottomRight => {
            parent_rect.x + parent_rect.w - m.right - w
        }
        _ => parent_rect.x + m.left,
    };
    let y = match anchor {
        Anchor::TopLeft | Anchor::TopCenter | Anchor::TopRight | Anchor::Fill => parent_rect.y + m.top,
        Anchor::Left | Anchor::Center | Anchor::Right => {
            parent_rect.y + (parent_rect.h - h) * 0.5 + (m.top - m.bottom)
        }
        Anchor::BottomLeft | Anchor::BottomCenter | Anchor::BottomRight => {
            parent_rect.y + parent_rect.h - m.bottom - h
        }
        _ => parent_rect.y + m.top,
    };
    (x, y)
}

fn pick_best_auto_anchor(
    candidates: &[Anchor],
    parent_rect: RectF,
    m: Edges,
    w: f32,
    h: f32,
    placed_fg: &[RectF],
    energy: Option<&EnergyMap>,
) -> Anchor {
    let mut best_anchor = candidates.first().copied().unwrap_or(Anchor::TopLeft);
    let mut best_score = (true, true, f32::INFINITY, f32::INFINITY);

    for &cand in candidates {
        let (x, y) = anchor_position(cand, parent_rect, m, w, h);
        let rect = RectF { x, y, w, h };
        let oob = rect.x < parent_rect.x - 1.0
            || rect.y < parent_rect.y - 1.0
            || rect.right() > parent_rect.right() + 1.0
            || rect.bottom() > parent_rect.bottom() + 1.0;
        let overlap: f32 = placed_fg.iter().map(|p| rect.intersect_area(p)).sum();
        let has_overlap = overlap > 4.0;
        let busy = if let Some(em) = energy {
            let pw = parent_rect.w.max(1.0);
            let ph = parent_rect.h.max(1.0);
            em.rect_busy(
                (rect.x - parent_rect.x) / pw,
                (rect.y - parent_rect.y) / ph,
                (rect.right() - parent_rect.x) / pw,
                (rect.bottom() - parent_rect.y) / ph,
            )
        } else {
            0.0
        };
        let score = (oob, has_overlap, overlap, busy);
        if (!score.0 && best_score.0)
            || (score.0 == best_score.0 && !score.1 && best_score.1)
            || (score.0 == best_score.0 && score.1 == best_score.1 && score.2 < best_score.2 - 1e-3)
            || (score.0 == best_score.0
                && score.1 == best_score.1
                && (score.2 - best_score.2).abs() <= 1e-3
                && score.3 < best_score.3)
        {
            best_score = score;
            best_anchor = cand;
        }
    }
    best_anchor
}

fn shift_tree(node: &mut ResolvedNode, dx: f32, dy: f32) {
    node.rect.x += dx;
    node.rect.y += dy;
    for c in &mut node.children {
        if let Some(pb) = &mut c.parent_bounds {
            pb.x += dx;
            pb.y += dy;
        }
        shift_tree(c, dx, dy);
    }
}

#[allow(clippy::too_many_arguments)]
fn measure_and_resolve_subtree(
    node: &Node,
    avail_w: f32,
    avail_h: f32,
    parent_bounds: Option<RectF>,
    sibling_group: usize,
    font_ctx: &mut FontCtx,
    img_dims: &HashMap<String, (u32, u32)>,
    base_dir: &Path,
    group_counter: &mut usize,
) -> Result<(f32, f32, ResolvedNode), String> {
    let mut tree: TaffyTree<LeafData<'_>> = TaffyTree::new();
    let mut id_map: HashMap<usize, NodeId> = HashMap::new();
    let mut next_key = 0usize;

    let root_id = build_taffy_node(node, &mut tree, img_dims, &mut id_map, &mut next_key)?;

    let avail = Size {
        width: AvailableSpace::Definite(avail_w),
        height: AvailableSpace::Definite(avail_h),
    };

    tree.compute_layout_with_measure(
        root_id,
        avail,
        |known, available, _nid, ctx, _style| measure_leaf(known, available, ctx, font_ctx),
    )
    .map_err(|e| format!("layout error on '{}': {e:?}", node.id))?;

    let mut read_key = 0usize;
    let resolved = extract_resolved(
        node,
        &tree,
        &id_map,
        &mut read_key,
        0.0,
        0.0,
        parent_bounds,
        sibling_group,
        false,
        font_ctx,
        img_dims,
        base_dir,
        group_counter,
    )?;
    Ok((resolved.rect.w, resolved.rect.h, resolved))
}

#[allow(clippy::too_many_arguments)]
fn resolve_flex_children(
    nodes: &[&Node],
    direction: FlexDirection,
    bp: &BoxProps,
    container_rect: RectF,
    parent_bounds: Option<RectF>,
    sibling_group: usize,
    font_ctx: &mut FontCtx,
    img_dims: &HashMap<String, (u32, u32)>,
    base_dir: &Path,
    group_counter: &mut usize,
) -> Result<Vec<ResolvedNode>, String> {
    let mut tree: TaffyTree<LeafData<'_>> = TaffyTree::new();
    let mut id_map: HashMap<usize, NodeId> = HashMap::new();
    let mut next_key = 0usize;

    let mut child_ids = Vec::with_capacity(nodes.len());
    for n in nodes {
        child_ids.push(build_taffy_node(n, &mut tree, img_dims, &mut id_map, &mut next_key)?);
    }

    let root_style = Style {
        display: Display::Flex,
        flex_direction: direction,
        size: Size {
            width: length(container_rect.w),
            height: length(container_rect.h),
        },
        padding: edges_to_rect(bp.pad),
        gap: Size { width: length(bp.gap), height: length(bp.gap) },
        align_items: Some(to_align_items(bp.align)),
        justify_content: Some(to_justify(bp.justify)),
        ..Default::default()
    };
    let root_id = tree
        .new_with_children(root_style, &child_ids)
        .map_err(|e| format!("taffy error: {e:?}"))?;

    tree.compute_layout_with_measure(
        root_id,
        Size {
            width: AvailableSpace::Definite(container_rect.w),
            height: AvailableSpace::Definite(container_rect.h),
        },
        |known, available, _nid, ctx, _style| measure_leaf(known, available, ctx, font_ctx),
    )
    .map_err(|e| format!("layout compute error: {e:?}"))?;

    let mut read_key = 0usize;
    let mut out = Vec::with_capacity(nodes.len());
    for n in nodes {
        out.push(extract_resolved(
            n,
            &tree,
            &id_map,
            &mut read_key,
            container_rect.x,
            container_rect.y,
            parent_bounds,
            sibling_group,
            false,
            font_ctx,
            img_dims,
            base_dir,
            group_counter,
        )?);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn resolve_single_node(
    node: &Node,
    rect: RectF,
    parent_bounds: Option<RectF>,
    sibling_group: usize,
    is_bg: bool,
    _font_ctx: &mut FontCtx,
    img_dims: &HashMap<String, (u32, u32)>,
    _group_counter: &mut usize,
) -> Result<ResolvedNode, String> {
    let natural_img_size = match &node.kind {
        NodeKind::Img { src, .. } => img_dims.get(src).copied(),
        _ => None,
    };
    Ok(ResolvedNode {
        id: node.id.clone(),
        kind_name: kind_name(&node.kind),
        rect,
        parent_bounds,
        sibling_group,
        is_background: is_bg || node.common.decorative,
        missing_glyphs: Vec::new(),
        natural_img_size,
        text_metrics: None,
        shaped_text: None,
        shaped_vertical: None,
        node: Node {
            id: node.id.clone(),
            line: node.line,
            kind: node.kind.clone(),
            common: node.common.clone(),
            children: Vec::new(),
        },
        children: Vec::new(),
    })
}

fn build_taffy_node<'a>(
    node: &'a Node,
    tree: &mut TaffyTree<LeafData<'a>>,
    img_dims: &HashMap<String, (u32, u32)>,
    id_map: &mut HashMap<usize, NodeId>,
    next_key: &mut usize,
) -> Result<NodeId, String> {
    let key = *next_key;
    *next_key += 1;

    let mut style = Style {
        margin: edges_to_lpa(node.common.margin),
        flex_grow: node.common.grow,
        size: Size {
            width: dim_to_taffy(node.common.w),
            height: dim_to_taffy(node.common.h),
        },
        max_size: Size {
            width: dim_to_taffy(node.common.max_w),
            height: dim_to_taffy(node.common.max_h),
        },
        ..Default::default()
    };

    let nid = match &node.kind {
        NodeKind::Col(bp) | NodeKind::Row(bp) | NodeKind::Rect(bp) => {
            style.display = Display::Flex;
            style.flex_direction = match node.kind {
                NodeKind::Row(_) => FlexDirection::Row,
                _ => FlexDirection::Column,
            };
            if node.common.grow > 0.0 {
                style.min_size.width = length(0.0_f32);
            }
            style.padding = edges_to_rect(bp.pad);
            style.gap = Size { width: length(bp.gap), height: length(bp.gap) };
            style.align_items = Some(to_align_items(bp.align));
            style.justify_content = Some(to_justify(bp.justify));

            let mut flow_kids = Vec::new();
            for c in &node.children {
                if c.common.anchor.is_none() {
                    flow_kids.push(build_taffy_node(c, tree, img_dims, id_map, next_key)?);
                }
            }
            tree.new_with_children(style, &flow_kids)
                .map_err(|e| format!("taffy error on '{}': {e:?}", node.id))?
        }
        NodeKind::Text {
            content,
            size,
            min_size,
            fit,
            balance,
            vertical,
            pangu,
            accent,
            weight,
            serif,
            tracking,
            align,
            font,
            line_height,
            ..
        } => {
            style.flex_shrink = 1.0;
            let px_max_w = match node.common.max_w {
                Some(Dim::Px(v)) => Some(v),
                _ => None,
            };
            let px_max_h = match node.common.max_h.or(node.common.h) {
                Some(Dim::Px(v)) => Some(v),
                _ => None,
            };
            tree.new_leaf_with_context(
                style,
                LeafData::Text {
                    content,
                    style: TextStyle {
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
                    },
                    min_size: *min_size,
                    fit: *fit,
                    max_w: px_max_w,
                    max_h: px_max_h,
                    cached_h: None,
                    cached_v: None,
                },
            )
            .map_err(|e| format!("taffy error on '{}': {e:?}", node.id))?
        }
        NodeKind::Img { src, .. } => {
            let (nw, nh) = img_dims.get(src).copied().unwrap_or((100, 100));
            tree.new_leaf_with_context(
                style,
                LeafData::Img { nat_w: nw as f32, nat_h: nh as f32 },
            )
            .map_err(|e| format!("taffy error on '{}': {e:?}", node.id))?
        }
        NodeKind::Icon { size, .. } | NodeKind::Qr { size, .. } | NodeKind::Seal { size, .. } => tree
            .new_leaf_with_context(style, LeafData::Fixed { w: *size, h: *size })
            .map_err(|e| format!("taffy error on '{}': {e:?}", node.id))?,
        NodeKind::Sparkline { .. } => tree
            .new_leaf_with_context(style, LeafData::Fixed { w: 200.0, h: 56.0 })
            .map_err(|e| format!("taffy error on '{}': {e:?}", node.id))?,
        NodeKind::Bar { .. } => tree
            .new_leaf_with_context(style, LeafData::Fixed { w: 200.0, h: 10.0 })
            .map_err(|e| format!("taffy error on '{}': {e:?}", node.id))?,
        NodeKind::Adjust => tree
            .new_leaf_with_context(style, LeafData::Fixed { w: 0.0, h: 0.0 })
            .map_err(|e| format!("taffy error on '{}': {e:?}", node.id))?,
    };

    id_map.insert(key, nid);
    Ok(nid)
}

fn measure_leaf(
    known: Size<Option<f32>>,
    available: Size<AvailableSpace>,
    ctx: Option<&mut LeafData<'_>>,
    font_ctx: &mut FontCtx,
) -> Size<f32> {
    match ctx {
        Some(LeafData::Text {
            content,
            style,
            min_size,
            fit,
            max_w,
            max_h,
            cached_h,
            cached_v,
        }) => {
            let avail_h = match (known.height, *max_h) {
                (Some(h), Some(m)) => Some(h.min(m)),
                (Some(h), None) => Some(h),
                (None, Some(m)) => Some(m),
                (None, None) => None,
            };
            if style.vertical {
                if let Some((ch_cap, ref arc)) = *cached_v {
                    if ch_cap == avail_h {
                        return Size {
                            width: known.width.unwrap_or(arc.width),
                            height: known.height.unwrap_or(arc.height),
                        };
                    }
                }
                return match font_ctx.shape_vertical(content, *style, avail_h) {
                    Ok(v) => {
                        let w = v.width;
                        let h = v.height;
                        *cached_v = Some((avail_h, Arc::new(v)));
                        Size {
                            width: known.width.unwrap_or(w),
                            height: known.height.unwrap_or(h),
                        }
                    }
                    Err(_) => Size::ZERO,
                };
            }
            let avail_w = match (known.width, available.width) {
                (Some(w), _) => Some(w),
                (None, AvailableSpace::Definite(w)) => Some(w),
                (None, AvailableSpace::MinContent) | (None, AvailableSpace::MaxContent) => None,
            };
            let cap_w = match (avail_w, *max_w) {
                (Some(a), Some(m)) => Some(a.min(m)),
                (Some(a), None) => Some(a),
                (None, Some(m)) => Some(m),
                (None, None) => None,
            };
            if let Some((cw, ch_cap, _, ref arc)) = *cached_h {
                if cw == cap_w && ch_cap == avail_h {
                    return Size {
                        width: known.width.unwrap_or(arc.width),
                        height: known.height.unwrap_or(arc.height),
                    };
                }
            }
            let shaped_res = if *fit {
                font_ctx.fit_size_styled(content, *style, *min_size, cap_w, avail_h)
            } else {
                font_ctx.shape_styled(content, *style, cap_w).map(|s| (style.size, s))
            };
            match shaped_res {
                Ok((fitted_sz, shaped)) => {
                    let w = shaped.width;
                    let h = shaped.height;
                    *cached_h = Some((cap_w, avail_h, fitted_sz, Arc::new(shaped)));
                    Size {
                        width: known.width.unwrap_or(w),
                        height: known.height.unwrap_or(h),
                    }
                }
                Err(_) => Size::ZERO,
            }
        }
        Some(LeafData::Img { nat_w, nat_h }) => {
            let ratio = if *nat_h > 0.0 { *nat_w / *nat_h } else { 1.0 };
            match (known.width, known.height) {
                (Some(w), Some(h)) => Size { width: w, height: h },
                (Some(w), None) => Size { width: w, height: (w / ratio).round() },
                (None, Some(h)) => Size { width: (h * ratio).round(), height: h },
                (None, None) => Size { width: *nat_w, height: *nat_h },
            }
        }
        Some(LeafData::Fixed { w, h }) => Size {
            width: known.width.unwrap_or(*w),
            height: known.height.unwrap_or(*h),
        },
        None => Size::ZERO,
    }
}

#[allow(clippy::too_many_arguments)]
fn extract_resolved(
    node: &Node,
    tree: &TaffyTree<LeafData<'_>>,
    id_map: &HashMap<usize, NodeId>,
    read_key: &mut usize,
    offset_x: f32,
    offset_y: f32,
    parent_bounds: Option<RectF>,
    sibling_group: usize,
    is_bg: bool,
    font_ctx: &mut FontCtx,
    img_dims: &HashMap<String, (u32, u32)>,
    base_dir: &Path,
    group_counter: &mut usize,
) -> Result<ResolvedNode, String> {
    let key = *read_key;
    *read_key += 1;
    let nid = id_map[&key];
    let l = tree
        .layout(nid)
        .map_err(|e| format!("failed reading layout for '{}': {e:?}", node.id))?;

    let rect = RectF {
        x: offset_x + l.location.x,
        y: offset_y + l.location.y,
        w: l.size.width,
        h: l.size.height,
    };

    let natural_img_size = match &node.kind {
        NodeKind::Img { src, .. } => img_dims.get(src).copied(),
        _ => None,
    };

    let mut node_clone = Node {
        id: node.id.clone(),
        line: node.line,
        kind: node.kind.clone(),
        common: node.common.clone(),
        children: Vec::new(),
    };
    let (missing_glyphs, text_metrics, shaped_text, shaped_vertical) = if let NodeKind::Text {
        content,
        size,
        min_size,
        fit,
        balance,
        vertical,
        pangu,
        accent,
        weight,
        serif,
        tracking,
        align,
        font,
        line_height,
        ..
    } = &mut node_clone.kind
    {
        let cap_h = match node.common.max_h.or(node.common.h) {
            Some(Dim::Px(v)) => Some(v),
            _ => None,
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
        let target_w = rect.w.max(1.0);
        if *vertical {
            let target_h = cap_h.or(Some(rect.h.max(1.0)));
            let reused_v = match tree.get_node_context(nid) {
                Some(LeafData::Text { cached_v: Some((ch_cap, arc)), .. }) => {
                    let ok = match (ch_cap, target_h) {
                        (Some(a), Some(b)) => (a - b).abs() <= 1.0,
                        (None, Some(b)) => arc.height <= b + 1.0,
                        (None, None) => true,
                        _ => false,
                    };
                    if ok { Some(Arc::clone(arc)) } else { None }
                }
                _ => None,
            };
            if let Some(arc) = reused_v {
                (arc.missing_glyphs.clone(), None, None, Some(arc))
            } else {
                match font_ctx.shape_vertical(content, ts, target_h) {
                    Ok(v) => (v.missing_glyphs.clone(), None, None, Some(Arc::new(v))),
                    Err(_) => (Vec::new(), None, None, None),
                }
            }
        } else {
            let reused_h = match tree.get_node_context(nid) {
                Some(LeafData::Text { cached_h: Some((cw, ch_cap, fitted_sz, arc)), .. }) => {
                    let h_ok = *ch_cap == cap_h;
                    let w_ok = match cw {
                        Some(w) => (*w - target_w).abs() <= 1.0,
                        None => {
                            if *align == Align::Start {
                                arc.width <= target_w + 1.0
                            } else {
                                arc.metrics.line_count <= 1 && (arc.width - target_w).abs() <= 1.0
                            }
                        }
                    };
                    if h_ok && w_ok {
                        Some((*fitted_sz, Arc::clone(arc)))
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some((fitted_sz, arc)) = reused_h {
                if *fit {
                    *size = fitted_sz;
                }
                (
                    arc.missing_glyphs.clone(),
                    Some(arc.metrics.clone()),
                    Some(arc),
                    None,
                )
            } else if *fit {
                match font_ctx.fit_size_styled(content, ts, *min_size, Some(target_w), cap_h) {
                    Ok((fitted_sz, shaped)) => {
                        *size = fitted_sz;
                        (
                            shaped.missing_glyphs.clone(),
                            Some(shaped.metrics.clone()),
                            Some(Arc::new(shaped)),
                            None,
                        )
                    }
                    Err(_) => (Vec::new(), None, None, None),
                }
            } else {
                match font_ctx.shape_styled(content, ts, Some(target_w)) {
                    Ok(s) => (
                        s.missing_glyphs.clone(),
                        Some(s.metrics.clone()),
                        Some(Arc::new(s)),
                        None,
                    ),
                    Err(_) => (Vec::new(), None, None, None),
                }
            }
        }
    } else {
        (Vec::new(), None, None, None)
    };

    let child_group = *group_counter;
    *group_counter += 1;
    let explicit_parent = if node.common.w.is_some()
        || node.common.h.is_some()
        || node.common.max_w.is_some()
        || node.common.max_h.is_some()
    {
        Some(rect)
    } else {
        parent_bounds
    };

    let mut indexed_children: Vec<(usize, ResolvedNode)> = Vec::new();
    let mut auto_children: Vec<(usize, &Node)> = Vec::new();

    for (idx, c) in node.children.iter().enumerate() {
        if c.common.anchor.is_none() {
            indexed_children.push((
                idx,
                extract_resolved(
                    c,
                    tree,
                    id_map,
                    read_key,
                    rect.x,
                    rect.y,
                    explicit_parent,
                    child_group,
                    false,
                    font_ctx,
                    img_dims,
                    base_dir,
                    group_counter,
                )?,
            ));
        } else if c.common.anchor.map(|a| a.is_auto()).unwrap_or(false) {
            auto_children.push((idx, c));
        } else {
            indexed_children.push((
                idx,
                resolve_anchored(
                    c,
                    rect,
                    child_group,
                    font_ctx,
                    img_dims,
                    base_dir,
                    group_counter,
                    &[],
                    None,
                )?,
            ));
        }
    }

    if !auto_children.is_empty() {
        let energy = build_backdrop_energy(&node.children, rect, false, base_dir);
        let mut placed_fg: Vec<RectF> = indexed_children
            .iter()
            .filter(|(_, r)| !r.is_background && r.rect.w > 1.0 && r.rect.h > 1.0)
            .map(|(_, r)| r.rect)
            .collect();
        for (idx, c) in auto_children {
            let r = resolve_anchored(
                c,
                rect,
                child_group,
                font_ctx,
                img_dims,
                base_dir,
                group_counter,
                &placed_fg,
                energy.as_ref(),
            )?;
            placed_fg.push(r.rect);
            indexed_children.push((idx, r));
        }
    }

    indexed_children.sort_by_key(|(idx, _)| *idx);
    let children = indexed_children.into_iter().map(|(_, r)| r).collect();

    Ok(ResolvedNode {
        id: node.id.clone(),
        kind_name: kind_name(&node.kind),
        rect,
        parent_bounds,
        sibling_group,
        is_background: is_bg || node.common.decorative,
        missing_glyphs,
        natural_img_size,
        text_metrics,
        shaped_text,
        shaped_vertical,
        node: node_clone,
        children,
    })
}

fn dim_to_taffy(d: Option<Dim>) -> Dimension {
    match d {
        Some(Dim::Px(v)) => length(v),
        Some(Dim::Pct(p)) => percent(p),
        None => auto(),
    }
}

fn edges_to_rect(e: Edges) -> Rect<LengthPercentage> {
    Rect {
        top: length(e.top),
        right: length(e.right),
        bottom: length(e.bottom),
        left: length(e.left),
    }
}

fn edges_to_lpa(e: Edges) -> Rect<LengthPercentageAuto> {
    Rect {
        top: length(e.top),
        right: length(e.right),
        bottom: length(e.bottom),
        left: length(e.left),
    }
}

fn to_align_items(a: Align) -> AlignItems {
    match a {
        Align::Start => AlignItems::FlexStart,
        Align::Center => AlignItems::Center,
        Align::End => AlignItems::FlexEnd,
    }
}

fn to_justify(j: Justify) -> JustifyContent {
    match j {
        Justify::Start => JustifyContent::FlexStart,
        Justify::Center => JustifyContent::Center,
        Justify::End => JustifyContent::FlexEnd,
        Justify::Between => JustifyContent::SpaceBetween,
    }
}

fn kind_name(k: &NodeKind) -> &'static str {
    match k {
        NodeKind::Col(_) => "col",
        NodeKind::Row(_) => "row",
        NodeKind::Rect(_) => "rect",
        NodeKind::Img { .. } => "img",
        NodeKind::Text { .. } => "text",
        NodeKind::Icon { .. } => "icon",
        NodeKind::Sparkline { .. } => "sparkline",
        NodeKind::Bar { .. } => "bar",
        NodeKind::Qr { .. } => "qr",
        NodeKind::Seal { .. } => "seal",
        NodeKind::Adjust => "adjust",
    }
}
