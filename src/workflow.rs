use std::collections::HashMap;
use std::path::Path;

use image::imageops::FilterType;
use tiny_skia::{Color as SkColor, FillRule, Paint, PathBuilder, Pixmap, PixmapPaint, Transform};

use crate::dsl::{Align, Color, Document, Filter, Node, NodeKind};
use crate::font::FontCtx;
use crate::oracle::Report;
use crate::probe;
use crate::render;

/// Extract top-level `let key = value` declarations, split multi-page documents on `---`
/// or repeated top-level `canvas ` lines, and expand `{{key}}` / `{{key|default}}`.
pub fn preprocess_pages(
    src: &str,
    external_vars: &HashMap<String, String>,
) -> Result<Vec<String>, String> {
    let mut vars = HashMap::new();
    let mut pages: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();

    for raw in src.lines() {
        let trimmed = raw.trim();
        let is_top_level = !raw.starts_with(' ') && !raw.starts_with('\t');

        if is_top_level && trimmed == "---" {
            if !current.is_empty() {
                pages.push(std::mem::take(&mut current));
            }
            continue;
        }

        if is_top_level {
            if let Some(rest) = trimmed.strip_prefix("let ") {
                if let Some((k, v)) = rest.split_once('=') {
                    let key = k.trim().to_string();
                    let val = unquote(v.trim());
                    if !key.is_empty() {
                        vars.insert(key, val);
                        continue;
                    }
                }
            }
            if trimmed.starts_with("canvas ") && current.iter().any(|l| l.trim().starts_with("canvas ")) {
                pages.push(std::mem::take(&mut current));
            }
        }

        if !trimmed.is_empty() || !current.is_empty() {
            current.push(raw.to_string());
        }
    }
    if current.iter().any(|l| !l.trim().is_empty()) {
        pages.push(current);
    }

    // External CLI/batch/MCP vars override inline `let` defaults.
    for (k, v) in external_vars {
        vars.insert(k.clone(), v.clone());
    }

    if pages.is_empty() {
        return Err("empty DSL document".into());
    }

    pages
        .into_iter()
        .map(|lines| substitute_vars(&lines.join("\n"), &vars))
        .collect()
}

fn unquote(s: &str) -> String {
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        s[1..s.len() - 1]
            .replace("\\n", "\n")
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
    } else {
        s.to_string()
    }
}

pub fn substitute_vars(input: &str, vars: &HashMap<String, String>) -> Result<String, String> {
    if !input.contains("{{") {
        return Ok(input.to_string());
    }
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while let Some(rel) = input[i..].find("{{") {
        let start = i + rel;
        out.push_str(&input[i..start]);
        let after = start + 2;
        let close_rel = input[after..]
            .find("}}")
            .ok_or_else(|| "unclosed '{{' template placeholder".to_string())?;
        let expr = input[after..after + close_rel].trim();
        let (key, default_val) = match expr.split_once('|') {
            Some((k, d)) => (k.trim(), Some(d.trim())),
            None => (expr, None),
        };
        if let Some(val) = vars.get(key) {
            out.push_str(val);
        } else if let Some(def) = default_val {
            out.push_str(def);
        } else {
            return Err(format!("undefined template variable '{{{{{key}}}}}' (pass --var {key}=... or use {{{{{key}|default}}}})"));
        }
        i = after + close_rel + 2;
    }
    out.push_str(&input[i..]);
    Ok(out)
}

/// Apply deterministic safe AST fixes based on Visual Oracle diagnostics.
/// Returns human-readable descriptions of every applied mutation.
pub fn apply_autofix(doc: &mut Document, report: &Report) -> Vec<String> {
    let mut applied = Vec::new();
    for d in &report.diagnostics {
        match d.rule {
            "clipping" => {
                let suggested = parse_suggested_size(&d.fix);
                if let Some(node) = find_node_mut(&mut doc.children, &d.node) {
                    if let NodeKind::Text { size, fit, .. } = &mut node.kind {
                        if let Some(sz) = suggested {
                            if sz < *size - 0.5 {
                                *size = sz;
                                applied.push(format!("{}: size={:.0}", d.node, sz));
                                continue;
                            }
                        }
                        if !*fit {
                            *fit = true;
                            applied.push(format!("{}: +fit", d.node));
                        }
                    }
                }
            }
            "text_contrast" => {
                if let Some(node) = find_node_mut(&mut doc.children, &d.node) {
                    let has_scrim = node
                        .common
                        .filters
                        .iter()
                        .any(|f| matches!(f, Filter::Scrim(_)));
                    if !has_scrim {
                        node.common.filters.push(Filter::Scrim(None));
                        applied.push(format!("{}: +scrim(auto)", d.node));
                    }
                }
            }
            "orphan_line" => {
                if let Some(node) = find_node_mut(&mut doc.children, &d.node) {
                    if let NodeKind::Text { balance, .. } = &mut node.kind {
                        if !*balance {
                            *balance = true;
                            applied.push(format!("{}: +balance", d.node));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    applied
}

fn parse_suggested_size(fix: &str) -> Option<f32> {
    let idx = fix.find("size=")?;
    let rest = &fix[idx + 5..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    digits.parse::<f32>().ok().filter(|&v| v >= 6.0)
}

fn find_node_mut<'a>(nodes: &'a mut [Node], id: &str) -> Option<&'a mut Node> {
    for n in nodes {
        if n.id == id {
            return Some(n);
        }
        if let Some(found) = find_node_mut(&mut n.children, id) {
            return Some(found);
        }
    }
    None
}

/// Parse batch rows from `.jsonl` or `.csv` file.
pub fn load_data_rows(path: &Path) -> Result<Vec<HashMap<String, String>>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed reading batch data '{}': {e}", path.display()))?;
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "csv" {
        parse_csv_rows(&raw)
    } else {
        parse_jsonl_rows(&raw)
    }
}

fn parse_jsonl_rows(raw: &str) -> Result<Vec<HashMap<String, String>>, String> {
    let mut rows = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: serde_json::Value = serde_json::from_str(trimmed)
            .map_err(|e| format!("batch JSONL line {}: {e}", idx + 1))?;
        let obj = val
            .as_object()
            .ok_or_else(|| format!("batch JSONL line {}: expected JSON object", idx + 1))?;
        let mut map = HashMap::new();
        for (k, v) in obj {
            let s = match v {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Null => String::new(),
                other => other.to_string(),
            };
            map.insert(k.clone(), s);
        }
        rows.push(map);
    }
    Ok(rows)
}

fn parse_csv_rows(raw: &str) -> Result<Vec<HashMap<String, String>>, String> {
    let mut records = parse_csv_records(raw);
    if records.is_empty() {
        return Ok(Vec::new());
    }
    let headers: Vec<String> = records
        .remove(0)
        .into_iter()
        .map(|h| h.trim().trim_start_matches('\u{feff}').to_string())
        .collect();
    let mut rows = Vec::new();
    for rec in records {
        if rec.iter().all(|c| c.trim().is_empty()) {
            continue;
        }
        let mut map = HashMap::new();
        for (i, h) in headers.iter().enumerate() {
            if !h.is_empty() {
                map.insert(h.clone(), rec.get(i).cloned().unwrap_or_default());
            }
        }
        rows.push(map);
    }
    Ok(rows)
}

fn parse_csv_records(raw: &str) -> Vec<Vec<String>> {
    let mut records = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut chars = raw.chars().peekable();
    let mut in_quotes = false;

    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
        } else {
            match c {
                '"' if field.is_empty() => in_quotes = true,
                ',' => {
                    row.push(std::mem::take(&mut field));
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    row.push(std::mem::take(&mut field));
                    records.push(std::mem::take(&mut row));
                }
                '\n' => {
                    row.push(std::mem::take(&mut field));
                    records.push(std::mem::take(&mut row));
                }
                _ => field.push(c),
            }
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        records.push(row);
    }
    records
}

/// Assemble multiple rendered canvases into a numbered visual contact sheet.
pub fn compose_contact_sheet(
    items: &[(String, Pixmap)],
    heading: &str,
    font_ctx: &mut FontCtx,
) -> Result<Pixmap, String> {
    if items.is_empty() {
        return Err("cannot compose contact sheet with zero images".into());
    }
    let cols = match items.len() {
        1 => 1usize,
        2..=4 => 2,
        5..=9 => 3,
        _ => 4,
    };
    let rows = (items.len() + cols - 1) / cols;
    let max_tile_w = 560u32;
    let max_tile_h = 440u32;
    let gap = 28u32;
    let pad = 40u32;
    let header_h = if heading.is_empty() { 0u32 } else { 46u32 };
    let label_h = 28u32;

    // Fit each item inside max_tile_w x max_tile_h preserving aspect ratio.
    let mut cell_w = 0u32;
    let mut cell_h = 0u32;
    let mut thumbs: Vec<(String, image::RgbaImage)> = Vec::with_capacity(items.len());
    for (label, pm) in items {
        let rgba = render::pixmap_to_rgba(pm);
        let sw = rgba.width().max(1) as f32;
        let sh = rgba.height().max(1) as f32;
        let sc = (max_tile_w as f32 / sw).min(max_tile_h as f32 / sh).min(1.0);
        let tw = (sw * sc).round().max(1.0) as u32;
        let th = (sh * sc).round().max(1.0) as u32;
        let resized = if tw != rgba.width() || th != rgba.height() {
            image::imageops::resize(&rgba, tw, th, FilterType::Lanczos3)
        } else {
            rgba
        };
        cell_w = cell_w.max(tw);
        cell_h = cell_h.max(th);
        thumbs.push((label.clone(), resized));
    }

    let total_w = pad * 2 + cols as u32 * cell_w + (cols as u32 - 1) * gap;
    let total_h = pad * 2 + header_h + rows as u32 * (cell_h + label_h) + (rows as u32 - 1) * gap;
    let mut sheet = Pixmap::new(total_w, total_h).ok_or("failed allocating contact sheet")?;
    sheet.fill(SkColor::from_rgba8(235, 232, 225, 255)); // warm gallery paper #ebe8e1

    if !heading.is_empty() {
        draw_simple_label(
            &mut sheet,
            heading,
            pad as f32,
            pad as f32,
            22.0,
            Color { r: 24, g: 24, b: 27, a: 255 },
            true,
            font_ctx,
        );
    }

    for (idx, (label, thumb)) in thumbs.iter().enumerate() {
        let col = (idx % cols) as u32;
        let row = (idx / cols) as u32;
        let cx = pad + col * (cell_w + gap);
        let cy = pad + header_h + row * (cell_h + label_h + gap);
        let tx = cx + (cell_w - thumb.width()) / 2;
        let ty = cy + (cell_h - thumb.height()) / 2;

        // Subtle shadow mat behind each tile
        let mut pb = PathBuilder::new();
        if let Some(r) = tiny_skia::Rect::from_xywh(
            tx as f32 + 2.0,
            ty as f32 + 4.0,
            thumb.width() as f32,
            thumb.height() as f32,
        ) {
            pb.push_rect(r);
            if let Some(p) = pb.finish() {
                let mut paint = Paint::default();
                paint.set_color(SkColor::from_rgba8(0, 0, 0, 28));
                sheet.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
            }
        }

        // Blit thumbnail
        let mut tpm = Pixmap::new(thumb.width(), thumb.height()).ok_or("thumb alloc failed")?;
        for (dst, src) in tpm.pixels_mut().iter_mut().zip(thumb.pixels()) {
            let [r, g, b, a] = src.0;
            let af = a as f32 / 255.0;
            if let Some(p) = tiny_skia::PremultipliedColorU8::from_rgba(
                (r as f32 * af).round().min(a as f32) as u8,
                (g as f32 * af).round().min(a as f32) as u8,
                (b as f32 * af).round().min(a as f32) as u8,
                a,
            ) {
                *dst = p;
            }
        }
        sheet.draw_pixmap(
            tx as i32,
            ty as i32,
            tpm.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            None,
        );

        draw_simple_label(
            &mut sheet,
            label,
            cx as f32,
            (cy + cell_h + 7) as f32,
            13.0,
            Color { r: 68, g: 64, b: 60, a: 255 },
            false,
            font_ctx,
        );
    }

    Ok(sheet)
}

#[allow(clippy::too_many_arguments)]
fn draw_simple_label(
    pm: &mut Pixmap,
    text: &str,
    x: f32,
    y: f32,
    size: f32,
    color: Color,
    bold: bool,
    font_ctx: &mut FontCtx,
) {
    if let Ok(shaped) = font_ctx.shape(text, size, 1.2, bold, Align::Start, None, None) {
        let tw = pm.width() as i32;
        let th = pm.height() as i32;
        let pixels = pm.pixels_mut();
        let ox = x.round() as i32;
        let oy = y.round() as i32;
        let ct = cosmic_text::Color::rgba(color.r, color.g, color.b, color.a);
        for run in shaped.buffer.layout_runs() {
            for g in run.glyphs.iter() {
                let phys = g.physical((0.0, 0.0), 1.0);
                font_ctx.swash_cache.with_pixels(&mut font_ctx.font_system, phys.cache_key, ct, |px, py, c| {
                    let a = c.a();
                    if a == 0 {
                        return;
                    }
                    let tx = ox + phys.x + px;
                    let ty = oy + run.line_y as i32 + phys.y + py;
                    if tx < 0 || tx >= tw || ty < 0 || ty >= th {
                        return;
                    }
                    let src_a = a as f32 / 255.0;
                    let inv_a = 1.0 - src_a;
                    let idx = (ty * tw + tx) as usize;
                    let dst = pixels[idx];
                    let r = (c.r() as f32 * src_a + dst.red() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
                    let g = (c.g() as f32 * src_a + dst.green() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
                    let b = (c.b() as f32 * src_a + dst.blue() as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
                    if let Some(np) = tiny_skia::PremultipliedColorU8::from_rgba(r, g, b, 255) {
                        pixels[idx] = np;
                    }
                });
            }
        }
    }
}

/// Generate 4 distinct typographic directions for `picta explore` from a single photo + title.
pub fn build_explore_variants(
    img_path: &Path,
    title: &str,
    subtitle: &str,
    size_override: Option<(u32, u32)>,
) -> Result<Vec<(String, String)>, String> {
    let rep = probe::probe_image(img_path)?;
    let (cw, ch) = size_override.unwrap_or_else(|| {
        let max_side = rep.size[0].max(rep.size[1]).max(1) as f32;
        let sc = if max_side > 1200.0 { 1200.0 / max_side } else { 1.0 };
        (
            ((rep.size[0] as f32 * sc).round() as u32).clamp(600, 1200),
            ((rep.size[1] as f32 * sc).round() as u32).clamp(480, 1200),
        )
    });
    let safe_img = img_path.display().to_string().replace('"', "\\\"");
    let safe_title = title.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
    let safe_sub = subtitle.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
    let pad_x = (cw as f32 * 0.06).round().clamp(32.0, 68.0) as u32;
    let pad_y = (ch as f32 * 0.06).round().clamp(28.0, 60.0) as u32;
    let head_sz = (cw.min(ch) as f32 * 0.082).round().clamp(34.0, 64.0) as u32;
    let sub_sz = (head_sz as f32 * 0.30).round().clamp(14.0, 20.0) as u32;
    let col_w = (cw as f32 * 0.44).round().clamp(240.0, 480.0) as u32;
    let inner_w = cw.saturating_sub(pad_x * 2);

    let z = |name: &str| rep.zones.get(name).map(|v| v.busy).unwrap_or(0.5);
    let left_busy = z("top-left") + z("left") + z("bottom-left");
    let right_busy = z("top-right") + z("right") + z("bottom-right");
    let (ed_fade, ed_anchor, ed_align) = if left_busy <= right_busy {
        ("left", "@left", "left")
    } else {
        ("right", "@right", "right")
    };
    let ed_col_align = if ed_align == "right" { " align=end" } else { "" };

    let v1 = [
        format!("canvas {cw}x{ch} palette(dark)"),
        format!("  img \"{safe_img}\" fit=cover focus=auto | fade({ed_fade}, 0.50, palette(dark, 0.55))"),
        format!("  col {ed_anchor} margin={pad_y},{pad_x} w={col_w} gap=14{ed_col_align}"),
        format!("    text \"{safe_title}\" size={head_sz} serif light tracking=1.5 align={ed_align} balance color=#f7f4ee"),
        if !safe_sub.is_empty() {
            format!("    text \"{safe_sub}\" size={sub_sz} weight=light align={ed_align} line-height=1.6 color=#e7e2d8dd")
        } else {
            String::new()
        },
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join("\n");

    let v_anchor = if z("top-left") <= z("top-right") { "@top-left" } else { "@top-right" };
    let v_col = rep
        .zones
        .get(v_anchor.trim_start_matches('@'))
        .map(|v| v.text_color)
        .unwrap_or("#f7f4ee");
    let v2 = [
        format!("canvas {cw}x{ch} palette(dark)"),
        format!("  img \"{safe_img}\" fit=cover focus=auto | fade(bottom, 0.25, palette(dark, 0.55))"),
        format!("  text \"{safe_title}\" {v_anchor} margin={pad_y},{pad_x} size={head_sz} serif light vertical tracking=8 line-height=1.5 color={v_col}"),
        if !safe_sub.is_empty() {
            format!("  text \"{safe_sub}\" @bottom-left margin={pad_y},{pad_x} size={sub_sz} weight=light tracking=1.2 color=auto")
        } else {
            String::new()
        },
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join("\n");

    let v3 = [
        format!("canvas {cw}x{ch} palette(dark)"),
        format!("  img \"{safe_img}\" fit=cover focus=auto | vignette(0.45) | fade(bottom, 0.48, palette(dark, 0.82))"),
        format!("  col @bottom-center margin={pad_y},{pad_x} w={inner_w} gap=10 align=center"),
        format!("    text \"{safe_title}\" size={head_sz} serif light tracking=5 align=center balance color=#f7f4ee"),
        if !safe_sub.is_empty() {
            format!("    text \"{safe_sub}\" size={sub_sz} weight=light tracking=2 align=center color=#e7e2d8dd")
        } else {
            String::new()
        },
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join("\n");

    let v4 = [
        format!("canvas {cw}x{ch} #141923"),
        format!("  img \"{safe_img}\" fit=cover focus=auto | duotone(#141923, #e6dccb) | contrast(1.12) | fade(bottom, 0.45, #141923d0)"),
        format!("  col @bottom-left margin={pad_y},{pad_x} w={inner_w} gap=12"),
        format!("    text \"{safe_title}\" size={head_sz} bold tracking=1 balance color=#f5f0e6"),
        if !safe_sub.is_empty() {
            format!("    text \"{safe_sub}\" size={sub_sz} weight=light color=#d9d1c3")
        } else {
            String::new()
        },
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join("\n");

    Ok(vec![
        ("01 · Editorial".into(), v1),
        ("02 · Vertical".into(), v2),
        ("03 · Cinema".into(), v3),
        ("04 · Duotone".into(), v4),
    ])
}

#[derive(Debug, Clone)]
pub enum TweakOp {
    Set {
        node_id: String,
        prop: String,
        value: String,
    },
    Nudge {
        node_id: String,
        dx: f32,
        dy: f32,
    },
}

/// Surgically patch a Picta DSL source string by node ID (preserving formatting, comments,
/// and all untouched lines). Shared by `picta tweak` CLI, MCP `tweak`, and `picta studio`.
pub fn apply_tweaks(src: &str, ops: &[TweakOp]) -> Result<(String, Vec<String>), String> {
    if ops.is_empty() {
        return Ok((src.to_string(), Vec::new()));
    }
    let mut lines: Vec<String> = src.lines().map(str::to_string).collect();
    let had_trailing_nl = src.ends_with('\n');
    let mut changes = Vec::new();

    for op in ops {
        let cur_src = lines.join("\n");
        let doc = crate::dsl::parse(&cur_src)?;
        match op {
            TweakOp::Set { node_id, prop, value } => {
                let node = find_node_ref(&doc.children, node_id)
                    .ok_or_else(|| format!("tweak: node '{node_id}' not found"))?;
                let idx = node.line.saturating_sub(1);
                if idx >= lines.len() {
                    return Err(format!("tweak: invalid line {} for '{node_id}'", node.line));
                }
                lines[idx] = patch_dsl_line(&lines[idx], prop, value)?;
                changes.push(format!("{node_id}.{prop}={value}"));
            }
            TweakOp::Nudge { node_id, dx, dy } => {
                let node = find_node_ref(&doc.children, node_id)
                    .ok_or_else(|| format!("tweak: node '{node_id}' not found"))?;
                let idx = node.line.saturating_sub(1);
                if idx >= lines.len() {
                    return Err(format!("tweak: invalid line {} for '{node_id}'", node.line));
                }
                let mut m = node.common.margin;
                match node.common.anchor {
                    Some(crate::dsl::Anchor::TopRight | crate::dsl::Anchor::Right | crate::dsl::Anchor::BottomRight) => {
                        m.right = (m.right - dx).round();
                    }
                    _ => {
                        m.left = (m.left + dx).round();
                    }
                }
                match node.common.anchor {
                    Some(crate::dsl::Anchor::BottomLeft | crate::dsl::Anchor::BottomCenter | crate::dsl::Anchor::BottomRight) => {
                        m.bottom = (m.bottom - dy).round();
                    }
                    _ => {
                        m.top = (m.top + dy).round();
                    }
                }
                let val = format!("{},{},{},{}", fmt_num(m.top), fmt_num(m.right), fmt_num(m.bottom), fmt_num(m.left));
                lines[idx] = patch_dsl_line(&lines[idx], "margin", &val)?;
                changes.push(format!("{node_id}: nudge({},{}) -> margin={val}", fmt_num(*dx), fmt_num(*dy)));
            }
        }
    }

    let mut out = lines.join("\n");
    if had_trailing_nl {
        out.push('\n');
    }
    Ok((out, changes))
}

/// Patch a specific 1-based DSL line directly (used by Studio for `timeline` scenes where `dsl::parse` is scene-scoped).
pub fn patch_dsl_line_at(src: &str, line_no: usize, prop: &str, value: &str) -> Result<String, String> {
    let mut lines: Vec<String> = src.lines().map(str::to_string).collect();
    let had_nl = src.ends_with('\n');
    let idx = line_no.saturating_sub(1);
    if idx >= lines.len() {
        return Err(format!("line {line_no} out of range"));
    }
    lines[idx] = patch_dsl_line(&lines[idx], prop, value)?;
    let mut out = lines.join("\n");
    if had_nl {
        out.push('\n');
    }
    Ok(out)
}

pub fn nudge_dsl_line_at(src: &str, line_no: usize, dx: f32, dy: f32) -> Result<String, String> {
    let mut lines: Vec<String> = src.lines().map(str::to_string).collect();
    let had_nl = src.ends_with('\n');
    let idx = line_no.saturating_sub(1);
    if idx >= lines.len() {
        return Err(format!("line {line_no} out of range"));
    }
    let line = &lines[idx];
    let mut m = crate::dsl::Edges::default();
    let mut anchor: Option<crate::dsl::Anchor> = None;
    for tok in line.split_whitespace() {
        if let Some(a) = tok.strip_prefix('@') {
            anchor = crate::dsl::Anchor::parse(a).ok();
        } else if let Some(v) = tok.strip_prefix("margin=") {
            if let Ok(e) = crate::dsl::Edges::parse(v) {
                m = e;
            }
        }
    }
    match anchor {
        Some(crate::dsl::Anchor::TopRight | crate::dsl::Anchor::Right | crate::dsl::Anchor::BottomRight) => {
            m.right = (m.right - dx).round();
        }
        _ => {
            m.left = (m.left + dx).round();
        }
    }
    match anchor {
        Some(crate::dsl::Anchor::BottomLeft | crate::dsl::Anchor::BottomCenter | crate::dsl::Anchor::BottomRight) => {
            m.bottom = (m.bottom - dy).round();
        }
        _ => {
            m.top = (m.top + dy).round();
        }
    }
    let val = format!("{},{},{},{}", fmt_num(m.top), fmt_num(m.right), fmt_num(m.bottom), fmt_num(m.left));
    lines[idx] = patch_dsl_line(line, "margin", &val)?;
    let mut out = lines.join("\n");
    if had_nl {
        out.push('\n');
    }
    Ok(out)
}

fn fmt_num(v: f32) -> String {
    if (v - v.round()).abs() < 0.01 {
        format!("{}", v.round() as i32)
    } else {
        format!("{v:.2}")
    }
}

fn find_node_ref<'a>(nodes: &'a [Node], id: &str) -> Option<&'a Node> {
    for n in nodes {
        if n.id == id {
            return Some(n);
        }
        if let Some(found) = find_node_ref(&n.children, id) {
            return Some(found);
        }
    }
    None
}

fn patch_dsl_line(line: &str, prop: &str, value: &str) -> Result<String, String> {
    let indent_len = line.chars().take_while(|c| *c == ' ').count();
    let indent = &line[..indent_len];
    let rest = &line[indent_len..];

    // Split head from pipe filters outside quotes.
    let (head, tail_pipes) = split_head_and_pipes(rest);
    let head = head.trim_end();

    if prop == "text" || prop == "content" || prop == "src" {
        let escaped = value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n");
        let new_head = replace_first_quoted(head, &escaped)
            .ok_or_else(|| format!("node line has no quoted literal to update for '{prop}'"))?;
        return Ok(format!("{indent}{new_head}{tail_pipes}"));
    }

    if prop == "filter" {
        let f_trim = value.trim();
        if f_trim.is_empty() {
            return Ok(format!("{indent}{head}"));
        }
        let fname = f_trim.split('(').next().unwrap_or(f_trim).trim();
        let mut pipes: Vec<String> = split_pipe_segments(tail_pipes)
            .into_iter()
            .filter(|seg| seg.split('(').next().unwrap_or("").trim() != fname)
            .collect();
        if !f_trim.starts_with('-') {
            pipes.push(f_trim.to_string());
        }
        let joined = if pipes.is_empty() {
            String::new()
        } else {
            format!(" | {}", pipes.join(" | "))
        };
        return Ok(format!("{indent}{head}{joined}"));
    }

    if prop == "anchor" {
        let target_tok = if value.starts_with('@') {
            value.to_string()
        } else {
            format!("@{value}")
        };
        let new_head = upsert_token(head, |t| t.starts_with('@'), if value.is_empty() { None } else { Some(target_tok) });
        return Ok(format!("{indent}{new_head}{tail_pipes}"));
    }

    // Boolean toggle flags (e.g. serif=true / serif=false / bold=true)
    if matches!(prop, "serif" | "bold" | "light" | "vertical" | "balance" | "fit" | "decorative" | "clip" | "raw" | "clip-prev") {
        let enable = matches!(value.to_ascii_lowercase().as_str(), "true" | "1" | "on" | "yes" | "");
        let new_head = upsert_token(head, |t| t == prop, if enable { Some(prop.to_string()) } else { None });
        return Ok(format!("{indent}{new_head}{tail_pipes}"));
    }

    let prefix = format!("{prop}=");
    let replacement = if value.is_empty() || value == "none" && !matches!(prop, "bg") {
        None
    } else if value.contains(' ') && !value.starts_with('"') && !value.contains('(') {
        Some(format!("{prop}=\"{value}\""))
    } else {
        Some(format!("{prop}={value}"))
    };
    let new_head = upsert_token(head, |t| t.starts_with(&prefix), replacement);
    Ok(format!("{indent}{new_head}{tail_pipes}"))
}

fn split_head_and_pipes(s: &str) -> (&str, &str) {
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, b) in s.bytes().enumerate() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_quotes = false;
            }
            continue;
        }
        if b == b'"' {
            in_quotes = true;
        } else if b == b'|' {
            let cut = s[..i].trim_end().len();
            return (&s[..cut], &s[cut..]);
        }
    }
    (s, "")
}

fn split_pipe_segments(tail: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, b) in tail.bytes().enumerate() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_quotes = false;
            }
            continue;
        }
        if b == b'"' {
            in_quotes = true;
        } else if b == b'|' {
            let seg = tail[start..i].trim();
            if !seg.is_empty() {
                out.push(seg.to_string());
            }
            start = i + 1;
        }
    }
    let last = tail[start..].trim();
    if !last.is_empty() {
        out.push(last.to_string());
    }
    out
}

fn replace_first_quoted(s: &str, escaped_inner: &str) -> Option<String> {
    let start = s.find('"')?;
    let mut i = start + 1;
    let bytes = s.as_bytes();
    let mut esc = false;
    while i < bytes.len() {
        let b = bytes[i];
        if esc {
            esc = false;
        } else if b == b'\\' {
            esc = true;
        } else if b == b'"' {
            return Some(format!("{}\"{}\"{}", &s[..start], escaped_inner, &s[i + 1..]));
        }
        i += 1;
    }
    None
}

fn split_head_tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut paren = 0usize;
    for ch in s.chars() {
        if in_quotes {
            cur.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
            continue;
        }
        if ch.is_whitespace() && paren == 0 {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if ch == '"' {
            in_quotes = true;
        } else if ch == '(' {
            paren += 1;
        } else if ch == ')' && paren > 0 {
            paren -= 1;
        }
        cur.push(ch);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn upsert_token<F>(head: &str, matches: F, replacement: Option<String>) -> String
where
    F: Fn(&str) -> bool,
{
    let mut toks = split_head_tokens(head);
    let mut replaced = false;
    let mut i = 1usize; // preserve node tag at index 0
    while i < toks.len() {
        if matches(&toks[i]) {
            if let Some(ref rep) = replacement {
                if !replaced {
                    toks[i] = rep.clone();
                    replaced = true;
                    i += 1;
                } else {
                    toks.remove(i);
                }
            } else {
                toks.remove(i);
            }
        } else {
            i += 1;
        }
    }
    if !replaced {
        if let Some(rep) = replacement {
            toks.push(rep);
        }
    }
    toks.join(" ")
}
