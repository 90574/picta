use std::collections::HashMap;

use serde::Serialize;
use tiny_skia::Pixmap;

use crate::asset::{contrast_ratio, relative_luminance, TextSample};
use crate::dsl::{Color, Fit, FontWeight, NodeKind};
use crate::font::{FontCtx, TextStyle};
use crate::layout::{RectF, ResolvedNode};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AutofixAction {
    SetTextSize(f32),
    EnableTextFit,
    AddAutoScrim,
    EnableBalance,
}

#[derive(Debug, Clone, Serialize)]
pub struct Diagnostic {
    pub node: String,
    pub rule: &'static str,
    pub severity: &'static str,
    pub detail: String,
    pub fix: String,
    #[serde(skip)]
    pub autofix: Option<AutofixAction>,
}

impl Diagnostic {
    fn new(
        node: impl Into<String>,
        rule: &'static str,
        severity: &'static str,
        detail: impl Into<String>,
        fix: impl Into<String>,
        autofix: Option<AutofixAction>,
    ) -> Self {
        Self {
            node: node.into(),
            rule,
            severity,
            detail: detail.into(),
            fix: fix.into(),
            autofix,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct NodeBox {
    pub id: String,
    pub kind: &'static str,
    pub line: usize,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub status: &'static str,
    pub size: [u32; 2],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub debug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nodes: Option<Vec<NodeBox>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub autofixes: Option<Vec<String>>,
    pub diagnostics: Vec<Diagnostic>,
}

#[allow(clippy::too_many_arguments)]
pub fn inspect(
    pixmap: &Pixmap,
    nodes: &[ResolvedNode],
    text_samples: &[TextSample],
    font_ctx: &mut FontCtx,
    output: Option<String>,
    debug: Option<String>,
    include_nodes: bool,
    strict: bool,
    export_scale: f32,
) -> Report {
    let cw = pixmap.width() as f32;
    let ch = pixmap.height() as f32;
    let canvas_rect = RectF { x: 0.0, y: 0.0, w: cw, h: ch };
    let aesthetic_sev = if strict { "warning" } else { "hint" };
    let inv_export_scale = 1.0 / export_scale.max(0.25);
    let mut flat = Vec::new();
    flatten_nodes(nodes, &mut flat);

    let mut diags = Vec::new();

    // 1. Clipping, 5. Missing glyph, and per-node aesthetic checks (upscale_blur, orphan_line, tight_edge)
    let min_edge_margin = (cw.min(ch) * 0.025).clamp(12.0, 24.0);
    let mut fg_texts: Vec<(f32, FontWeight)> = Vec::new();

    for n in &flat {
        if !n.missing_glyphs.is_empty() {
            let sample: String = n.missing_glyphs.iter().take(6).collect();
            diags.push(Diagnostic::new(
                n.id.clone(),
                "missing_glyph",
                "error",
                format!("{} glyph(s) unresolved: '{}'", n.missing_glyphs.len(), sample),
                "Set font=\"path/to/font.ttf\" or an installed family covering these characters.",
                None,
            ));
        }

        // Aesthetic: upscale_blur normalized by export `--scale` so Retina 2x exports don't false-warn.
        if let (NodeKind::Img { fit, .. }, Some((nw, nh))) = (&n.node.kind, n.natural_img_size) {
            if nw > 0 && nh > 0 {
                let logical_w = n.rect.w * inv_export_scale;
                let logical_h = n.rect.h * inv_export_scale;
                let sx = logical_w / nw as f32;
                let sy = logical_h / nh as f32;
                let scale = match fit {
                    Fit::Cover | Fit::Fill => sx.max(sy),
                    Fit::Contain => sx.min(sy),
                };
                if scale > 1.5 {
                    diags.push(Diagnostic::new(
                        n.id.clone(),
                        "upscale_blur",
                        aesthetic_sev,
                        format!(
                            "Upscaled {:.2}x ({}x{} -> {:.0}x{:.0})",
                            scale, nw, nh, logical_w, logical_h
                        ),
                        format!(
                            "Limit display size to <={:.0}x{:.0} or supply a >={:.0}x{:.0} source image.",
                            nw as f32 * 1.5,
                            nh as f32 * 1.5,
                            logical_w.ceil(),
                            logical_h.ceil()
                        ),
                        None,
                    ));
                }
            }
        }

        if n.is_background {
            continue;
        }

        let r = n.rect;
        let mut overflow = Vec::new();
        if r.x < -1.0 {
            overflow.push(format!("left {:.0}px", -r.x));
        }
        if r.y < -1.0 {
            overflow.push(format!("top {:.0}px", -r.y));
        }
        if r.right() > cw + 1.0 {
            overflow.push(format!("right {:.0}px", r.right() - cw));
        }
        if r.bottom() > ch + 1.0 {
            overflow.push(format!("bottom {:.0}px", r.bottom() - ch));
        }
        let mut clipped = false;
        if !overflow.is_empty() {
            clipped = true;
            let (fix, autofix) = match suggest_clipping_fix(n, canvas_rect, font_ctx) {
                Some((sz, msg)) => (msg, Some(AutofixAction::SetTextSize(sz))),
                None => (
                    "Reduce size/font-size, add max-w, or increase margin.".into(),
                    matches!(n.node.kind, NodeKind::Text { .. }).then_some(AutofixAction::EnableTextFit),
                ),
            };
            diags.push(Diagnostic::new(
                n.id.clone(),
                "clipping",
                "warning",
                format!("Out of canvas bounds ({})", overflow.join(", ")),
                fix,
                autofix,
            ));
        } else if let Some(pb) = n.parent_bounds {
            let mut po = Vec::new();
            if r.x < pb.x - 1.0 {
                po.push(format!("left {:.0}px", pb.x - r.x));
            }
            if r.y < pb.y - 1.0 {
                po.push(format!("top {:.0}px", pb.y - r.y));
            }
            if r.right() > pb.right() + 1.0 {
                po.push(format!("right {:.0}px", r.right() - pb.right()));
            }
            if r.bottom() > pb.bottom() + 1.0 {
                po.push(format!("bottom {:.0}px", r.bottom() - pb.bottom()));
            }
            if !po.is_empty() {
                clipped = true;
                let (fix, autofix) = match suggest_clipping_fix(n, pb, font_ctx) {
                    Some((sz, msg)) => (msg, Some(AutofixAction::SetTextSize(sz))),
                    None => (
                        "Widen parent container, reduce child size, or allow wrapping.".into(),
                        matches!(n.node.kind, NodeKind::Text { .. }).then_some(AutofixAction::EnableTextFit),
                    ),
                };
                diags.push(Diagnostic::new(
                    n.id.clone(),
                    "clipping",
                    "warning",
                    format!("Overflows parent container ({})", po.join(", ")),
                    fix,
                    autofix,
                ));
            }
        }

        if let NodeKind::Text { size, balance, weight, line_height, vertical, .. } = &n.node.kind {
            let logical_size = *size * inv_export_scale;
            fg_texts.push((logical_size, *weight));

            // Aesthetic: orphan_line (headlines >= 24px with autofix, plus body copy >= 16px widows)
            if !balance && !vertical && logical_size >= 16.0 {
                if let Some(m) = &n.text_metrics {
                    if m.line_count >= 2 && m.max_line_w > 1.0 {
                        let ratio = m.last_line_w / m.max_line_w;
                        let trimmed = m.last_line_text.trim();
                        let non_ws = trimmed.chars().filter(|c| !c.is_whitespace()).count();
                        let has_cjk = trimmed
                            .chars()
                            .any(|c| ('\u{2E80}'..='\u{9FFF}').contains(&c) || ('\u{F900}'..='\u{FAFF}').contains(&c));
                        let short_latin = !trimmed.contains(char::is_whitespace) && non_ws <= 4;
                        let max_ratio = if logical_size >= 24.0 { 0.28 } else { 0.22 };
                        if ratio < max_ratio && ((has_cjk && non_ws <= 2) || (!has_cjk && short_latin)) {
                            let (fix, autofix) = if logical_size >= 24.0 {
                                (
                                    "Add 'balance' to this text node to even out line lengths.",
                                    Some(AutofixAction::EnableBalance),
                                )
                            } else {
                                (
                                    "Rephrase slightly, adjust container width, or add 'balance' to avoid a trailing widow.",
                                    None,
                                )
                            };
                            diags.push(Diagnostic::new(
                                n.id.clone(),
                                "orphan_line",
                                aesthetic_sev,
                                format!(
                                    "Last line '{}' is only {:.0}% of max line width",
                                    trimmed,
                                    ratio * 100.0
                                ),
                                fix,
                                autofix,
                            ));
                        }
                    }
                }
            }

            // Aesthetic: cramped_leading (multi-line body copy <= 20px with tight line-height < 1.35)
            if !vertical && logical_size <= 20.0 && *line_height < 1.35 {
                if let Some(m) = &n.text_metrics {
                    if m.line_count >= 2 {
                        diags.push(Diagnostic::new(
                            n.id.clone(),
                            "cramped_leading",
                            aesthetic_sev,
                            format!(
                                "Multi-line body text ({:.0}px) has tight line-height {:.2} (< 1.35)",
                                logical_size, line_height
                            ),
                            "Increase line-height to 1.45–1.65 for comfortable multi-line readability.",
                            None,
                        ));
                    }
                }
            }

            // Aesthetic: tight_edge (foreground text uncomfortably close to canvas edge)
            if !clipped && r.x >= 0.0 && r.y >= 0.0 && r.right() <= cw && r.bottom() <= ch {
                let edges = [
                    (r.x, "left"),
                    (r.y, "top"),
                    (cw - r.right(), "right"),
                    (ch - r.bottom(), "bottom"),
                ];
                if let Some(&(dist, edge)) = edges.iter().min_by(|a, b| a.0.total_cmp(&b.0)) {
                    if dist < min_edge_margin {
                        let delta = (min_edge_margin - dist).ceil().max(1.0);
                        diags.push(Diagnostic::new(
                            n.id.clone(),
                            "tight_edge",
                            aesthetic_sev,
                            format!(
                                "Text is only {:.0}px from {edge} canvas edge (< {:.0}px)",
                                dist, min_edge_margin
                            ),
                            format!(
                                "Increase margin/pad by +{:.0}px (to >={:.0}px from {edge} edge).",
                                delta,
                                min_edge_margin.ceil()
                            ),
                            None,
                        ));
                    }
                }
            }
        }
    }

    // Aesthetic: flat_hierarchy
    if fg_texts.len() >= 2 {
        let min_sz = fg_texts.iter().map(|(s, _)| *s).fold(f32::INFINITY, f32::min);
        let max_sz = fg_texts.iter().map(|(s, _)| *s).fold(0.0f32, f32::max);
        let first_w = fg_texts[0].1;
        let all_same_weight = fg_texts.iter().all(|(_, w)| *w == first_w);
        if min_sz > 0.0 && (max_sz / min_sz) < 1.25 && all_same_weight {
            let suggested = (min_sz * 1.5).round();
            diags.push(Diagnostic::new(
                "canvas",
                "flat_hierarchy",
                aesthetic_sev,
                format!(
                    "All {} text nodes have similar size ({:.0}..{:.0}px) and identical weight",
                    fg_texts.len(),
                    min_sz,
                    max_sz
                ),
                format!(
                    "Differentiate headline vs body (e.g. headline size>={:.0} or add 'bold').",
                    suggested
                ),
                None,
            ));
        }
    }

    // Aesthetic: font_scale_soup (>= 6 distinct type-scale tiers on a single canvas;
    // adjacent sizes within 1px are clustered into one tier so micro-labels like 10px/11px don't false-fire)
    if fg_texts.len() >= 6 {
        let mut sizes: Vec<i32> = fg_texts.iter().map(|(s, _)| s.round() as i32).collect();
        sizes.sort_unstable();
        sizes.dedup();
        let mut tiers: Vec<i32> = Vec::new();
        for sz in &sizes {
            if tiers.last().map(|&prev| *sz - prev > 1).unwrap_or(true) {
                tiers.push(*sz);
            }
        }
        if tiers.len() >= 6 {
            let list = tiers.iter().map(|s| format!("{s}px")).collect::<Vec<_>>().join(", ");
            diags.push(Diagnostic::new(
                "canvas",
                "font_scale_soup",
                aesthetic_sev,
                format!(
                    "{} distinct font size tiers ({list}) weaken typographic hierarchy",
                    tiers.len()
                ),
                "Consolidate to a deliberate 3–4 step type scale (e.g. display, heading, body, caption).",
                None,
            ));
        }
    }

    // Anti-AI-slop aesthetic checks: box_in_box, pill_overload, low_whitespace
    check_anti_slop(nodes, cw, ch, inv_export_scale, aesthetic_sev, &mut diags);

    // 2. Sibling foreground overlap
    // ponytail: O(n^2) within each sibling group; switch to sweep-line if a container has >100 siblings.
    let mut by_group: HashMap<usize, Vec<&ResolvedNode>> = HashMap::new();
    for n in &flat {
        if !n.is_background && n.rect.w > 1.0 && n.rect.h > 1.0 {
            by_group.entry(n.sibling_group).or_default().push(n);
        }
    }
    let mut group_keys: Vec<usize> = by_group.keys().copied().collect();
    group_keys.sort_unstable();
    for gk in group_keys {
        let siblings = &by_group[&gk];
        for i in 0..siblings.len() {
            for j in (i + 1)..siblings.len() {
                let a = siblings[i];
                let b = siblings[j];
                let area = a.rect.intersect_area(&b.rect);
                if area > 4.0 {
                    let sep_x = (a.rect.right() - b.rect.x).min(b.rect.right() - a.rect.x).max(0.0).ceil();
                    let sep_y = (a.rect.bottom() - b.rect.y).min(b.rect.bottom() - a.rect.y).max(0.0).ceil();
                    diags.push(Diagnostic::new(
                        b.id.clone(),
                        "overlap",
                        "warning",
                        format!("Overlaps sibling '{}' by {:.0}px²", a.id, area),
                        format!(
                            "Shift '{}' by +{:.0}px vertically or +{:.0}px horizontally, use @auto, or wrap in col/row with gap.",
                            b.id, sep_y, sep_x
                        ),
                        None,
                    ));
                }
            }
        }
    }

    // 3. WCAG 2.1 text contrast measured on final composited pixels (glyph strokes vs local backdrop)
    for ts in text_samples {
        let logical_size = ts.size * inv_export_scale;
        let is_large = logical_size >= 24.0 || (ts.bold && logical_size >= 18.67);
        let min_ratio = if is_large { 3.0 } else { 4.5 };
        if ts.worst_ratio < min_ratio {
            let mut fix = suggest_contrast_fix(ts.worst_fg_lum, ts.worst_bg_lum, min_ratio);
            let detail = if ts.effective_alpha < 0.98 {
                fix = format!("Raise text opacity/alpha (currently {:.2}) or {}", ts.effective_alpha, fix);
                format!(
                    "Contrast {:.2}:1 < {:.1}:1 (effective alpha {:.2})",
                    ts.worst_ratio, min_ratio, ts.effective_alpha
                )
            } else {
                format!("Contrast {:.2}:1 < {:.1}:1", ts.worst_ratio, min_ratio)
            };
            diags.push(Diagnostic::new(
                ts.node_id.clone(),
                "text_contrast",
                "warning",
                detail,
                fix,
                Some(AutofixAction::AddAutoScrim),
            ));
        }
    }

    // 4. Blank / solid-color / all-transparent check
    check_blank_or_alpha(pixmap, &mut diags);

    let status = if diags.iter().any(|d| d.severity == "error") {
        "error"
    } else if diags.iter().any(|d| d.severity == "warning") {
        "warning"
    } else {
        "ok"
    };

    let node_boxes = if include_nodes {
        Some(
            flat.iter()
                .map(|n| NodeBox {
                    id: n.id.clone(),
                    kind: n.kind_name,
                    line: n.node.line,
                    x: n.rect.x.round() as i32,
                    y: n.rect.y.round() as i32,
                    w: n.rect.w.round() as i32,
                    h: n.rect.h.round() as i32,
                })
                .collect(),
        )
    } else {
        None
    };

    Report {
        status,
        size: [pixmap.width(), pixmap.height()],
        output,
        debug,
        nodes: node_boxes,
        autofixes: None,
        diagnostics: diags,
    }
}

fn suggest_clipping_fix(n: &ResolvedNode, bounds: RectF, font_ctx: &mut FontCtx) -> Option<(f32, String)> {
    let NodeKind::Text {
        content,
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
        ..
    } = &n.node.kind
    else {
        return None;
    };
    if *vertical {
        return None;
    }
    let avail_w = (bounds.right() - n.rect.x.max(bounds.x)).max(20.0);
    let avail_h = (bounds.bottom() - n.rect.y.max(bounds.y)).max(12.0);
    let (fitted, _) = font_ctx
        .fit_size_styled(
            content,
            TextStyle {
                size: *size,
                line_height: *line_height,
                weight: *weight,
                serif: *serif,
                tracking: *tracking,
                align: *align,
                font: font.as_deref(),
                accent: *accent,
                balance: *balance,
                vertical: false,
                pangu: *pangu,
            },
            6.0,
            Some(avail_w),
            Some(avail_h),
        )
        .ok()?;
    if fitted < *size - 0.5 {
        let rounded = fitted.floor().max(6.0);
        Some((rounded, format!("Set size={:.0} (or add 'fit') to stay inside bounds.", fitted)))
    } else {
        None
    }
}

fn suggest_contrast_fix(fg_lum: f32, bg_lum: f32, min_ratio: f32) -> String {
    let scrim_base = if fg_lum > 0.35 {
        Color { r: 15, g: 23, b: 42, a: 255 }
    } else {
        Color { r: 248, g: 250, b: 252, a: 255 }
    };
    let scrim_lum = relative_luminance(scrim_base.r, scrim_base.g, scrim_base.b);
    let mut scrim_alpha = 0.85f32;
    for step in 2..=18 {
        let a = step as f32 * 0.05;
        let blended = bg_lum * (1.0 - a) + scrim_lum * a;
        if contrast_ratio(fg_lum, blended) >= min_ratio + 0.2 {
            scrim_alpha = a;
            break;
        }
    }
    if fg_lum > 0.35 && bg_lum > 0.02 {
        let target_bg = ((fg_lum + 0.05) / (min_ratio + 0.2) - 0.05).max(0.0);
        if target_bg < bg_lum {
            let dim = (1.0 - (target_bg / bg_lum).powf(1.0 / 2.2)).clamp(0.15, 0.90);
            return format!(
                "Add | scrim({scrim_alpha:.2}) on this text, | dim({dim:.2}) on backdrop, or use color=auto."
            );
        }
    }
    format!("Add | scrim({scrim_alpha:.2}) on this text, or use color=auto.")
}

fn flatten_nodes<'a>(nodes: &'a [ResolvedNode], out: &mut Vec<&'a ResolvedNode>) {
    for n in nodes {
        out.push(n);
        flatten_nodes(&n.children, out);
    }
}

fn is_framed_box(n: &ResolvedNode) -> bool {
    if n.is_background || n.rect.w <= 4.0 || n.rect.h <= 4.0 {
        return false;
    }
    match &n.node.kind {
        NodeKind::Col(bp) | NodeKind::Row(bp) | NodeKind::Rect(bp) => {
            bp.bg.is_some() || bp.border.is_some()
        }
        _ => false,
    }
}

fn has_short_badge_content(n: &ResolvedNode) -> bool {
    if n.children.is_empty() || n.children.len() > 2 {
        return false;
    }
    let mut saw_text = false;
    for child in &n.children {
        match &child.node.kind {
            NodeKind::Text { content, .. } => {
                if content.chars().count() > 24 || content.contains('\n') {
                    return false;
                }
                saw_text = true;
            }
            NodeKind::Icon { .. } => {}
            _ => return false,
        }
    }
    saw_text
}

fn is_pill_badge(n: &ResolvedNode, inv_export_scale: f32) -> bool {
    if !is_framed_box(n) {
        return false;
    }
    let lw = n.rect.w * inv_export_scale;
    let lh = n.rect.h * inv_export_scale;
    if lh > 46.0 || lw <= 8.0 || lh <= 8.0 {
        return false;
    }
    match &n.node.kind {
        NodeKind::Col(bp) | NodeKind::Row(bp) | NodeKind::Rect(bp) => {
            let lr = bp.radius * inv_export_scale;
            let is_pill = lr >= 99.0 || lr >= lw.min(lh) * 0.45;
            let is_chip = lr >= 4.0 && lw <= 240.0 && lw >= lh * 1.15 && has_short_badge_content(n);
            is_pill || is_chip
        }
        _ => false,
    }
}

fn count_inner_framed(nodes: &[ResolvedNode]) -> usize {
    let mut c = 0;
    for n in nodes {
        if is_framed_box(n) {
            c += 1;
        }
        c += count_inner_framed(&n.children);
    }
    c
}

fn check_anti_slop(
    nodes: &[ResolvedNode],
    cw: f32,
    ch: f32,
    inv_export_scale: f32,
    sev: &'static str,
    diags: &mut Vec<Diagnostic>,
) {
    let mut pill_count = 0usize;
    let mut box_in_box_nodes: Vec<(String, usize)> = Vec::new();
    let mut occ = [false; 64 * 64];

    #[allow(clippy::too_many_arguments)]
    fn walk(
        nodes: &[ResolvedNode],
        framed_depth: usize,
        cw: f32,
        ch: f32,
        inv_export_scale: f32,
        pill_count: &mut usize,
        box_in_box_nodes: &mut Vec<(String, usize)>,
        occ: &mut [bool; 64 * 64],
    ) {
        for n in nodes {
            if n.is_background {
                continue;
            }
            let framed = is_framed_box(n);
            let next_depth = framed_depth + usize::from(framed);
            if framed {
                let inner_boxes = count_inner_framed(&n.children);
                if (framed_depth == 0 && inner_boxes >= 2) || next_depth >= 3 {
                    box_in_box_nodes.push((n.id.clone(), inner_boxes.max(next_depth)));
                }
            }
            if is_pill_badge(n, inv_export_scale) {
                *pill_count += 1;
            }

            // Mark occupancy for foreground leaves and framed cards (skip full-canvas backdrops).
            let covers_all = n.rect.w >= cw * 0.96 && n.rect.h >= ch * 0.96;
            let is_fg_mass = !covers_all
                && (matches!(
                    n.node.kind,
                    NodeKind::Text { .. }
                        | NodeKind::Img { .. }
                        | NodeKind::Icon { .. }
                        | NodeKind::Sparkline { .. }
                        | NodeKind::Bar { .. }
                        | NodeKind::Qr { .. }
                        | NodeKind::Seal { .. }
                ) || framed);
            if is_fg_mass && cw > 0.0 && ch > 0.0 {
                let x0 = ((n.rect.x / cw).clamp(0.0, 1.0) * 64.0).floor() as usize;
                let y0 = ((n.rect.y / ch).clamp(0.0, 1.0) * 64.0).floor() as usize;
                let x1 = ((n.rect.right() / cw).clamp(0.0, 1.0) * 64.0).ceil().min(64.0) as usize;
                let y1 = ((n.rect.bottom() / ch).clamp(0.0, 1.0) * 64.0).ceil().min(64.0) as usize;
                for y in y0..y1 {
                    for x in x0..x1 {
                        occ[y * 64 + x] = true;
                    }
                }
            }
            walk(
                &n.children,
                next_depth,
                cw,
                ch,
                inv_export_scale,
                pill_count,
                box_in_box_nodes,
                occ,
            );
        }
    }

    walk(
        nodes,
        0,
        cw,
        ch,
        inv_export_scale,
        &mut pill_count,
        &mut box_in_box_nodes,
        &mut occ,
    );

    if let Some((node_id, count)) = box_in_box_nodes.into_iter().next() {
        diags.push(Diagnostic::new(
            node_id,
            "box_in_box",
            sev,
            format!("Nested box-in-box framing ({count} nested/inner framed containers)"),
            "Remove outer card bg/border or inner badge boxes; use open negative space, hairlines, and typography scale instead.",
            None,
        ));
    }

    if pill_count >= 3 {
        diags.push(Diagnostic::new(
            "canvas",
            "pill_overload",
            sev,
            format!("{pill_count} pill/badge chips create template clutter"),
            "Replace pill/badge chips with plain wide-tracked small text (size=10..12 tracking=2.5) and a 1px hairline.",
            None,
        ));
    }

    let filled = occ.iter().filter(|&&b| b).count();
    let coverage = filled as f32 / (64.0 * 64.0);
    if coverage > 0.68 {
        diags.push(Diagnostic::new(
            "canvas",
            "low_whitespace",
            sev,
            format!(
                "Foreground elements cover {:.0}% of canvas (> 68%), leaving little breathing room",
                coverage * 100.0
            ),
            "Remove unnecessary card backgrounds or widen canvas margins to preserve >=32% open negative space.",
            None,
        ));
    }
}

fn check_blank_or_alpha(pm: &Pixmap, diags: &mut Vec<Diagnostic>) {
    let pixels = pm.pixels();
    if pixels.is_empty() {
        return;
    }
    let mut transparent = 0usize;
    let mut min_r = 255u8;
    let mut max_r = 0u8;
    let mut min_g = 255u8;
    let mut max_g = 0u8;
    let mut min_b = 255u8;
    let mut max_b = 0u8;

    for p in pixels {
        if p.alpha() == 0 {
            transparent += 1;
        }
        min_r = min_r.min(p.red());
        max_r = max_r.max(p.red());
        min_g = min_g.min(p.green());
        max_g = max_g.max(p.green());
        min_b = min_b.min(p.blue());
        max_b = max_b.max(p.blue());
    }

    let pct_transparent = transparent as f32 / pixels.len() as f32;
    if pct_transparent > 0.99 {
        diags.push(Diagnostic::new(
            "canvas",
            "blank_or_alpha",
            "error",
            format!("{:.1}% of canvas is fully transparent", pct_transparent * 100.0),
            "Set a canvas #bg color or verify child nodes have non-zero size and opacity.",
            None,
        ));
    } else if (max_r - min_r) < 2 && (max_g - min_g) < 2 && (max_b - min_b) < 2 {
        diags.push(Diagnostic::new(
            "canvas",
            "blank_or_alpha",
            "error",
            "Rendered image is a single solid color (zero visual variance)",
            "Check that foreground nodes are visible and distinct from the canvas background.",
            None,
        ));
    }
}

#[allow(dead_code)]
fn _rect_unused(_: RectF) {}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::engine::{execute_dsl, RunOptions};
    use crate::font::FontCtx;

    #[test]
    fn oracle_catches_micro_badge_chips_cramped_leading_and_font_scale_soup() {
        let dsl = r#"
canvas 1200x630 #0b1120
  col @center w=1040 pad=24 gap=20
    row w=100% gap=12
      rect bg=#0ea5e933 r=8 pad=4,12
        text "01 · DSL" size=15 color=#38bdf8 bold
      rect bg=#10b98133 r=8 pad=4,12
        text "02 · ENGINE" size=15 color=#34d399 bold
      rect bg=#f43f5e33 r=8 pad=4,12
        text "03 · ORACLE" size=15 color=#fda4af bold
    text "Main Headline" size=48 color=#ffffff bold
    text "Subhead" size=32 color=#e2e8f0
    text "Section" size=24 color=#e2e8f0
    text "Lead copy that wraps across multiple lines with intentionally cramped line-height for readability verification in the visual oracle." size=18 max-w=380 line-height=1.15 color=#cbd5e1
    text "Small note" size=12 color=#94a3b8
    text "Micro caption" size=10 color=#94a3b8
"#;
        let mut fc = FontCtx::new();
        let rep = execute_dsl(dsl, Path::new("."), &mut fc, RunOptions::default()).unwrap();
        let rules: Vec<&str> = rep.diagnostics.iter().map(|d| d.rule).collect();
        assert!(rules.contains(&"pill_overload"), "expected micro-badge pill_overload: {rules:?}");
        assert!(rules.contains(&"cramped_leading"), "expected cramped_leading: {rules:?}");
        assert!(rules.contains(&"font_scale_soup"), "expected font_scale_soup: {rules:?}");
        assert_eq!(rep.status, "ok", "hints alone must keep status=ok");
    }
}
