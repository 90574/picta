use std::collections::HashMap;

use cosmic_text::Color as CtColor;
use tiny_skia::{FillRule, Paint, Pixmap, Stroke, Transform};

use crate::dsl::Color;
use crate::font::FontCtx;
use crate::layout::ResolvedNode;

use super::color::to_sk_color;
use super::shapes::rounded_rect_path;
use super::text::blend_glyph_pixel;

pub fn render_debug_overlay(
    base: &Pixmap,
    nodes: &[ResolvedNode],
    flags: &[(&str, &str)],
    font_ctx: &mut FontCtx,
) -> Pixmap {
    let mut pm = base.clone();
    let mut flagged: HashMap<&str, &str> = HashMap::new();
    for &(node, severity) in flags {
        let entry = flagged.entry(node).or_insert(severity);
        if severity == "error" || (severity == "warning" && *entry == "hint") {
            *entry = severity;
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
        if let Ok(shaped) =
            font_ctx.shape(&n.id, 11.0, 1.1, true, crate::dsl::Align::Start, None, Some(label_w))
        {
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
                    if c.a() == 0 {
                        return;
                    }
                    let white = CtColor::rgba(255, 255, 255, c.a());
                    for py in 0..gh as i32 {
                        for px in 0..gw as i32 {
                            blend_glyph_pixel(pixels, tw, th, ox + gx + px, oy + gy + py, white);
                        }
                    }
                },
            );
        }
        draw_debug_nodes(pm, &n.children, flagged, font_ctx);
    }
}
