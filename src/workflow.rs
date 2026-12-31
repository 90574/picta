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
