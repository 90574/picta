use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use image::{imageops::FilterType, RgbaImage};
use serde::Serialize;

use crate::asset::{contrast_ratio, load_rgba_cached, relative_luminance, resolve_guarded};
use crate::dsl::Focus;

#[derive(Debug, Clone, Serialize)]
pub struct PaletteInfo {
    pub dominant: String,
    pub accent: String,
    pub text_on_dominant: &'static str,
    pub colors: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ZoneInfo {
    pub busy: f32,
    pub lum: f32,
    pub text_color: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeReport {
    pub size: [u32; 2],
    pub aspect: String,
    pub palette: PaletteInfo,
    pub best_text_anchor: String,
    pub quiet_anchors: Vec<String>,
    pub busy_anchors: Vec<String>,
    pub zones: HashMap<&'static str, ZoneInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archetype: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scaffold: Option<String>,
}

const ANCHOR_GRID: [[&str; 3]; 3] = [
    ["top-left", "top-center", "top-right"],
    ["left", "center", "right"],
    ["bottom-left", "bottom-center", "bottom-right"],
];

const PROBE_CACHE_CAP: usize = 32;
const ENERGY_CACHE_CAP: usize = 32;

type ProbeCacheEntry = (u64, ProbeReport);
type ProbeCacheState = (u64, HashMap<(PathBuf, u128), ProbeCacheEntry>);

type EnergyCacheKey = (u32, u32, u32, u32, u8, u64);
type EnergyCacheEntry = (u64, EnergyMap);
type EnergyCacheState = (u64, HashMap<EnergyCacheKey, EnergyCacheEntry>);

fn evict_oldest_half<K: Eq + std::hash::Hash + Clone, V>(map: &mut HashMap<K, (u64, V)>) {
    let remove_n = map.len() / 2;
    if remove_n == 0 {
        return;
    }
    let mut keys: Vec<(u64, K)> = map.iter().map(|(k, (ts, _))| (*ts, k.clone())).collect();
    keys.sort_unstable_by_key(|(ts, _)| *ts);
    for (_, k) in keys.into_iter().take(remove_n) {
        map.remove(&k);
    }
}

fn path_mtime_nanos(path: &Path) -> u128 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn focus_tag(focus: Focus) -> u8 {
    match focus {
        Focus::Auto => 0,
        Focus::Center => 1,
        Focus::Top => 2,
        Focus::Bottom => 3,
        Focus::Left => 4,
        Focus::Right => 5,
    }
}

/// Fast deterministic 64-sample FNV-1a fingerprint of an `RgbaImage` for cache keying.
fn rgba_fingerprint(img: &RgbaImage) -> u64 {
    let raw = img.as_raw();
    let (w, h) = img.dimensions();
    let mut hash = 0xcbf29ce484222325u64;
    for v in [w as u64, h as u64, raw.len() as u64] {
        hash ^= v;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    if raw.len() >= 4 {
        let px_count = raw.len() / 4;
        let samples = 64usize.min(px_count);
        for i in 0..samples {
            let idx = (i * px_count / samples) * 4;
            let word = u32::from_le_bytes([raw[idx], raw[idx + 1], raw[idx + 2], raw[idx + 3]]) as u64;
            hash ^= word;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    hash
}

pub fn probe_image(path: &Path) -> Result<ProbeReport, String> {
    static PROBE_CACHE: OnceLock<Mutex<ProbeCacheState>> = OnceLock::new();
    let key = (path.to_path_buf(), path_mtime_nanos(path));
    let lock = PROBE_CACHE.get_or_init(|| Mutex::new((0, HashMap::new())));
    if let Ok(mut guard) = lock.lock() {
        let (tick, map) = &mut *guard;
        if let Some((ts, rep)) = map.get_mut(&key) {
            *tick += 1;
            *ts = *tick;
            return Ok(rep.clone());
        }
    }
    let img = load_rgba_cached(path)?;
    let rep = analyze_rgba(&img);
    if let Ok(mut guard) = lock.lock() {
        let (tick, map) = &mut *guard;
        if map.len() >= PROBE_CACHE_CAP {
            evict_oldest_half(map);
        }
        *tick += 1;
        map.insert(key, (*tick, rep.clone()));
    }
    Ok(rep)
}

pub fn probe_image_with_scaffold(path: &Path, scaffold_style: Option<&str>) -> Result<ProbeReport, String> {
    let mut rep = probe_image(path)?;
    if let Some(style) = scaffold_style {
        let img = load_rgba_cached(path)?;
        let img_ref = path.display().to_string();
        let (arch, dsl) = build_scaffold_styled(&img, &rep, &img_ref, style)?;
        rep.archetype = Some(arch);
        rep.scaffold = Some(dsl);
    }
    Ok(rep)
}

pub fn analyze_rgba(img: &RgbaImage) -> ProbeReport {
    let (w, h) = img.dimensions();
    let aspect = if h > 0 {
        format!("{:.2}:1", w as f32 / h as f32)
    } else {
        "0:1".into()
    };

    // Downsample to <=180px max dimension for millisecond deterministic analysis.
    let max_dim = w.max(h).max(1);
    let thumb = if max_dim > 180 {
        let scale = 180.0 / max_dim as f32;
        let tw = ((w as f32 * scale).round() as u32).max(9);
        let th = ((h as f32 * scale).round() as u32).max(9);
        image::imageops::resize(img, tw, th, FilterType::Triangle)
    } else {
        img.clone()
    };

    let palette = extract_palette(&thumb);
    let (zones, best_text_anchor, quiet_anchors, busy_anchors) = analyze_zones(&thumb);

    ProbeReport {
        size: [w, h],
        aspect,
        palette,
        best_text_anchor,
        quiet_anchors,
        busy_anchors,
        zones,
        archetype: None,
        scaffold: None,
    }
}

/// Generate a valid, editorial-grade Picta DSL skeleton inferred deterministically
/// from a reference image's palette, background type, and 3x3 visual busyness profile.
/// Optional `style` may be `"auto"`, `"vertical"`, or `"cinema"`.
pub fn build_scaffold_styled(
    img: &RgbaImage,
    rep: &ProbeReport,
    img_ref: &str,
    style: &str,
) -> Result<(&'static str, String), String> {
    let (sw, sh) = img.dimensions();
    let max_side = sw.max(sh).max(1) as f32;
    let scale = if max_side > 1280.0 {
        1280.0 / max_side
    } else if max_side < 480.0 {
        640.0 / max_side
    } else {
        1.0
    };
    let cw = ((sw as f32 * scale).round() as u32).clamp(360, 1280);
    let ch = ((sh as f32 * scale).round() as u32).clamp(320, 1280);
    let pad_x = (cw as f32 * 0.06).round().clamp(32.0, 72.0) as u32;
    let pad_y = (ch as f32 * 0.06).round().clamp(28.0, 64.0) as u32;
    let head_sz = (cw.min(ch) as f32 * 0.078).round().clamp(36.0, 68.0) as u32;
    let dom = parse_hex_rgb(&rep.palette.dominant).unwrap_or([24, 24, 27]);
    let dark_hex = hex(harmonize_tone(dom, 0.11, 0.28));
    let safe_ref = img_ref.replace('"', "\\\"");

    match style.to_ascii_lowercase().as_str() {
        "auto" | "" => Ok(build_scaffold(img, rep, img_ref)),
        "vertical" => {
            let z = |name: &str| rep.zones.get(name).map(|v| v.busy).unwrap_or(0.5);
            let anchor = if z("top-left") <= z("top-right") { "@top-left" } else { "@top-right" };
            let title_col = rep
                .zones
                .get(anchor.trim_start_matches('@'))
                .map(|v| v.text_color)
                .unwrap_or("#ffffff");
            let bottom_light = rep
                .zones
                .get("bottom-left")
                .map(|v| v.text_color == "#111111")
                .unwrap_or(false);
            let img_line = if bottom_light {
                format!("  img \"{safe_ref}\" fit=cover focus=auto")
            } else {
                format!("  img \"{safe_ref}\" fit=cover focus=auto | fade(bottom, 0.24, {dark_hex}88)")
            };
            let dsl = [
                "# Scaffold inferred by `picta probe --scaffold=vertical` (editable starting point)".to_string(),
                format!("canvas {cw}x{ch} {dark_hex}"),
                img_line,
                format!("  text \"竖排标题\\n「副题」\" {anchor} margin={pad_y},{pad_x} size={head_sz} serif light vertical tracking=8 line-height=1.55 color={title_col}"),
                format!("  text \"2026 · 地点或落款\" @bottom-left margin={pad_y},{pad_x} size=14 weight=light tracking=1.8 color=auto"),
            ]
            .join("\n");
            Ok(("photo-vertical", dsl))
        }
        "cinema" => {
            let inner_w = cw.saturating_sub(pad_x * 2);
            let dsl = [
                "# Scaffold inferred by `picta probe --scaffold=cinema` (editable starting point)".to_string(),
                format!("canvas {cw}x{ch} {dark_hex}"),
                format!("  img \"{safe_ref}\" fit=cover focus=auto | fade(bottom, 0.45, {dark_hex}d8)"),
                format!("  col @bottom-center margin={pad_y},{pad_x} w={inner_w} gap=10 align=center"),
                format!("    text \"CINEMA TITLE\" size={head_sz} serif weight=light tracking=6 align=center color=#f7f4ee"),
                "    text \"A QUIET FILM BY ...\" size=12 weight=medium tracking=3.5 align=center color=#e7e2d8cc".to_string(),
            ]
            .join("\n");
            Ok(("photo-cinema", dsl))
        }
        other => Err(format!(
            "unknown scaffold preset '{other}' (expected auto|vertical|cinema)"
        )),
    }
}

pub fn build_scaffold(img: &RgbaImage, rep: &ProbeReport, img_ref: &str) -> (&'static str, String) {
    let (sw, sh) = img.dimensions();
    // Scale reference dimensions to a crisp working canvas (max side <= 1280px, min >= 480px).
    let max_side = sw.max(sh).max(1) as f32;
    let scale = if max_side > 1280.0 {
        1280.0 / max_side
    } else if max_side < 480.0 {
        640.0 / max_side
    } else {
        1.0
    };
    let cw = ((sw as f32 * scale).round() as u32).clamp(360, 1280);
    let ch = ((sh as f32 * scale).round() as u32).clamp(320, 1280);
    let aspect = cw as f32 / ch.max(1) as f32;

    let z = |name: &str| rep.zones.get(name).map(|v| v.busy).unwrap_or(0.5);
    let left_busy = (z("top-left") + z("left") + z("bottom-left")) / 3.0;
    let right_busy = (z("top-right") + z("right") + z("bottom-right")) / 3.0;
    let top_busy = (z("top-left") + z("top-center") + z("top-right")) / 3.0;
    let bottom_busy = (z("bottom-left") + z("bottom-center") + z("bottom-right")) / 3.0;
    let mean_busy: f32 = rep.zones.values().map(|v| v.busy).sum::<f32>() / rep.zones.len().max(1) as f32;

    // Sample 4 corners to classify solid / gradient / photographic backdrop.
    let corner = |cx: u32, cy: u32| -> [u8; 3] {
        let p = img.get_pixel(cx.min(sw.saturating_sub(1)), cy.min(sh.saturating_sub(1)));
        [p[0], p[1], p[2]]
    };
    let c_tl = corner(sw / 20, sh / 20);
    let c_tr = corner(sw.saturating_sub(sw / 20 + 1), sh / 20);
    let c_bl = corner(sw / 20, sh.saturating_sub(sh / 20 + 1));
    let c_br = corner(sw.saturating_sub(sw / 20 + 1), sh.saturating_sub(sh / 20 + 1));
    let corner_spread = rgb_dist(c_tl, c_br).max(rgb_dist(c_tr, c_bl));

    let dom = parse_hex_rgb(&rep.palette.dominant).unwrap_or([24, 24, 27]);
    let dark_hex = hex(harmonize_tone(dom, 0.11, 0.28));
    let text_on_dom = rep.palette.text_on_dominant;
    let dom_lum = relative_luminance(dom[0], dom[1], dom[2]);
    let raw_acc = parse_hex_rgb(&rep.palette.accent).unwrap_or(dom);
    let raw_acc_lum = relative_luminance(raw_acc[0], raw_acc[1], raw_acc[2]);
    let acc_hex = if contrast_ratio(raw_acc_lum, dom_lum) >= 4.5 {
        rep.palette.accent.clone()
    } else if text_on_dom == "#ffffff" {
        "#38bdf8".to_string()
    } else {
        "#b83220".to_string()
    };
    let muted_on_dom = if text_on_dom == "#ffffff" { "#cbd5e1" } else { "#57534e" };
    let rule_on_dom = if text_on_dom == "#ffffff" { "#ffffff33" } else { "#18181b28" };
    let pad_x = (cw as f32 * 0.055).round().clamp(28.0, 64.0) as u32;
    let pad_y = (ch as f32 * 0.055).round().clamp(24.0, 48.0) as u32;
    let head_sz = (cw.min(ch) as f32 * 0.082).round().clamp(34.0, 62.0) as u32;
    let body_sz = (head_sz as f32 * 0.30).round().clamp(14.0, 20.0) as u32;

    // Clean graphic reference (low visual busyness & smooth/solid corners) -> pure typographic/grid scaffold.
    let is_graphic = mean_busy < 0.16 && corner_spread < 90.0;
    if is_graphic {
        let canvas_bg = if corner_spread < 18.0 {
            rep.palette.dominant.clone()
        } else {
            format!("grad({}, {}, 135deg)", hex(c_tl), hex(c_br))
        };
        let inner_w = cw.saturating_sub(pad_x * 2);
        if aspect >= 1.25 && (left_busy - right_busy).abs() > 0.04 {
            let left_w = (inner_w as f32 * 0.48).round() as u32;
            let dsl = [
                "# Scaffold inferred by `picta probe --scaffold` (archetype: graphic-editorial-split)".to_string(),
                format!("canvas {cw}x{ch} {canvas_bg}"),
                format!("  row @center w={inner_w} gap=48 align=center"),
                format!("    col w={left_w} gap=16"),
                format!("      text \"Main Headline\" size={head_sz} serif weight=light balance color={text_on_dom}"),
                format!("      text \"Concise supporting line.\" size={body_sz} weight=light line-height=1.6 color={muted_on_dom}"),
                "    col grow gap=12".to_string(),
                format!("      sparkline 14,22,19,31,28,42 w=280 h=84 color={acc_hex} smooth dots"),
            ]
            .join("\n");
            return ("graphic-editorial-split", dsl);
        }

        let dsl = [
            "# Scaffold inferred by `picta probe --scaffold` (archetype: graphic-header-grid)".to_string(),
            format!("canvas {cw}x{ch} {canvas_bg}"),
            format!("  col @center w={inner_w} gap=24"),
            format!("    text \"Primary Headline\" size={head_sz} serif weight=light balance color={text_on_dom}"),
            format!("    rect w=100% h=1 bg={rule_on_dom}"),
            "    row w=100% gap=36".to_string(),
            "      col grow gap=6".to_string(),
            format!("        text \"First supporting point.\" size={body_sz} weight=light line-height=1.6 color={muted_on_dom}"),
            "      col grow gap=6".to_string(),
            format!("        text \"Second supporting point.\" size={body_sz} weight=light line-height=1.6 color={muted_on_dom}"),
        ]
        .join("\n");
        return ("graphic-header-grid", dsl);
    }

    // Photographic / rich visual reference -> full-bleed frameless poster scaffold (single focus, no slide eyebrows).
    let safe_ref = img_ref.replace('"', "\\\"");
    let inner_w = cw.saturating_sub(pad_x * 2);
    if aspect >= 1.15 && left_busy < right_busy * 0.92 {
        let col_w = (cw as f32 * 0.40).round().clamp(240.0, 480.0) as u32;
        let dsl = [
            "# Scaffold inferred by `picta probe --scaffold` (archetype: photo-editorial-left)".to_string(),
            format!("canvas {cw}x{ch} {dark_hex}"),
            format!("  img \"{safe_ref}\" fit=cover | fade(left, 0.48, {dark_hex}99)"),
            format!("  col @left margin={pad_x} w={col_w} gap=16"),
            format!("    text \"Headline in\\nQuiet Space\" size={head_sz} serif weight=light tracking=1.5 line-height=1.24 color=#f7f4ee"),
            format!("    text \"Short supporting subtitle placed directly on the calm negative space.\" size={body_sz} weight=light line-height=1.7 color=#e7e2d8dd"),
        ]
        .join("\n");
        return ("photo-editorial-left", dsl);
    }

    if aspect >= 1.15 && right_busy < left_busy * 0.92 {
        let col_w = (cw as f32 * 0.40).round().clamp(240.0, 480.0) as u32;
        let dsl = [
            "# Scaffold inferred by `picta probe --scaffold` (archetype: photo-editorial-right)".to_string(),
            format!("canvas {cw}x{ch} {dark_hex}"),
            format!("  img \"{safe_ref}\" fit=cover | fade(right, 0.48, {dark_hex}99)"),
            format!("  col @right margin={pad_x} w={col_w} gap=16 align=end"),
            format!("    text \"Headline in\\nQuiet Space\" size={head_sz} serif weight=light tracking=1.5 align=right line-height=1.24 color=#f7f4ee"),
            format!("    text \"Short supporting subtitle placed directly on the calm negative space.\" size={body_sz} weight=light align=right line-height=1.7 color=#e7e2d8dd"),
        ]
        .join("\n");
        return ("photo-editorial-right", dsl);
    }

    let (fade_dir, anchor) = if top_busy < bottom_busy * 0.85 {
        ("top", "@top-center")
    } else {
        ("bottom", "@bottom-center")
    };
    let arch = if fade_dir == "top" {
        "photo-editorial-top"
    } else {
        "photo-editorial-bottom"
    };
    let dsl = [
        format!("# Scaffold inferred by `picta probe --scaffold` (archetype: {arch})"),
        format!("canvas {cw}x{ch} {dark_hex}"),
        format!("  img \"{safe_ref}\" fit=cover focus=auto | fade({fade_dir}, 0.55, {dark_hex}e6)"),
        format!("  col {anchor} margin={pad_y},{pad_x} w={inner_w} gap=14"),
        format!("    text \"Poster Headline\" size={head_sz} serif weight=light balance tracking=1.5 color=#f7f4ee"),
        format!("    text \"Frameless subtitle anchored in the quietest band.\" size={body_sz} weight=light line-height=1.6 color=#e7e2d8dd"),
    ]
    .join("\n");
    (arch, dsl)
}

pub fn pick_auto_text_hex(backdrop_lum: f32) -> &'static str {
    let white_ratio = (1.0 + 0.05) / (backdrop_lum + 0.05);
    let dark_lum = relative_luminance(15, 23, 42); // #0f172a
    let (hi, lo) = if backdrop_lum >= dark_lum {
        (backdrop_lum, dark_lum)
    } else {
        (dark_lum, backdrop_lum)
    };
    let dark_ratio = (hi + 0.05) / (lo + 0.05);
    if white_ratio >= dark_ratio { "#ffffff" } else { "#0f172a" }
}

fn extract_palette(img: &RgbaImage) -> PaletteInfo {
    // 4-bit per channel quantized color histogram (4096 buckets).
    let mut buckets: HashMap<u16, (u64, u64, u64, u64)> = HashMap::new();
    let mut total = 0u64;
    for p in img.pixels() {
        if p[3] < 32 {
            continue;
        }
        let key = (((p[0] as u16) >> 4) << 8) | (((p[1] as u16) >> 4) << 4) | ((p[2] as u16) >> 4);
        let e = buckets.entry(key).or_insert((0, 0, 0, 0));
        e.0 += p[0] as u64;
        e.1 += p[1] as u64;
        e.2 += p[2] as u64;
        e.3 += 1;
        total += 1;
    }

    if total == 0 {
        return PaletteInfo {
            dominant: "#000000".into(),
            accent: "#38bdf8".into(),
            text_on_dominant: "#ffffff",
            colors: vec!["#000000".into()],
        };
    }

    let mut ranked: Vec<([u8; 3], u64)> = buckets
        .into_values()
        .map(|(sr, sg, sb, c)| ([(sr / c) as u8, (sg / c) as u8, (sb / c) as u8], c))
        .collect();
    ranked.sort_by_key(|b| std::cmp::Reverse(b.1));

    let dominant_rgb = ranked[0].0;
    let mut distinct: Vec<[u8; 3]> = Vec::new();
    for (rgb, _) in &ranked {
        if distinct.iter().all(|d| rgb_dist(*d, *rgb) >= 48.0) {
            distinct.push(*rgb);
            if distinct.len() >= 5 {
                break;
            }
        }
    }
    if distinct.is_empty() {
        distinct.push(dominant_rgb);
    }

    // Accent: highest-chroma bucket representing at least 0.3% of opaque pixels.
    let min_share = (total / 333).max(1);
    let accent_rgb = ranked
        .iter()
        .filter(|(_, c)| *c >= min_share)
        .max_by(|(a, _), (b, _)| chroma(*a).total_cmp(&chroma(*b)))
        .map(|(rgb, _)| *rgb)
        .unwrap_or(dominant_rgb);

    let dom_lum = relative_luminance(dominant_rgb[0], dominant_rgb[1], dominant_rgb[2]);
    PaletteInfo {
        dominant: hex(dominant_rgb),
        accent: hex(accent_rgb),
        text_on_dominant: pick_auto_text_hex(dom_lum),
        colors: distinct.into_iter().map(hex).collect(),
    }
}

fn analyze_zones(
    img: &RgbaImage,
) -> (HashMap<&'static str, ZoneInfo>, String, Vec<String>, Vec<String>) {
    let (w, h) = img.dimensions();
    let wi = w as i32;
    let hi = h as i32;

    // Precompute perceived brightness (0..1) per pixel.
    let mut luma = vec![0.0f32; (w * h) as usize];
    for y in 0..h {
        for x in 0..w {
            let p = img.get_pixel(x, y);
            let a = p[3] as f32 / 255.0;
            let r = p[0] as f32 / 255.0 * a;
            let g = p[1] as f32 / 255.0 * a;
            let b = p[2] as f32 / 255.0 * a;
            luma[(y * w + x) as usize] = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        }
    }

    let mut zones = HashMap::new();
    let mut scored: Vec<(&'static str, f32)> = Vec::with_capacity(9);

    for (gy, row_names) in ANCHOR_GRID.iter().enumerate() {
        let y0 = (gy as u32 * h) / 3;
        let y1 = (((gy as u32 + 1) * h) / 3).max(y0 + 1).min(h);
        for (gx, &name) in row_names.iter().enumerate() {
            let x0 = (gx as u32 * w) / 3;
            let x1 = (((gx as u32 + 1) * w) / 3).max(x0 + 1).min(w);

            let mut edge_sum = 0.0f32;
            let mut lum_sum = 0.0f32;
            let mut rel_lum_sum = 0.0f32;
            let mut lum_sq = 0.0f32;
            let mut count = 0u32;

            for y in y0..y1 {
                for x in x0..x1 {
                    let v = luma[(y * w + x) as usize];
                    lum_sum += v;
                    lum_sq += v * v;

                    let p = img.get_pixel(x, y);
                    rel_lum_sum += relative_luminance(p[0], p[1], p[2]);

                    let xl = (x as i32 - 1).clamp(0, wi - 1) as u32;
                    let xr = (x as i32 + 1).clamp(0, wi - 1) as u32;
                    let yu = (y as i32 - 1).clamp(0, hi - 1) as u32;
                    let yd = (y as i32 + 1).clamp(0, hi - 1) as u32;
                    let gx_e = (luma[(y * w + xr) as usize] - luma[(y * w + xl) as usize]).abs();
                    let gy_e = (luma[(yd * w + x) as usize] - luma[(yu * w + x) as usize]).abs();
                    edge_sum += gx_e + gy_e;
                    count += 1;
                }
            }

            let n = count.max(1) as f32;
            let mean_l = lum_sum / n;
            let var = (lum_sq / n - mean_l * mean_l).max(0.0);
            let std_l = var.sqrt();
            let mean_edge = edge_sum / n;
            let busy = ((mean_edge * 2.5 + std_l * 1.5).clamp(0.0, 1.0) * 100.0).round() / 100.0;
            let rel_lum = ((rel_lum_sum / n) * 100.0).round() / 100.0;

            zones.insert(
                name,
                ZoneInfo {
                    busy,
                    lum: rel_lum,
                    text_color: pick_auto_text_hex(rel_lum),
                },
            );
            scored.push((name, busy));
        }
    }

    scored.sort_by(|a, b| a.1.total_cmp(&b.1));
    let best = format!("@{}", scored[0].0);
    let quiet = scored.iter().take(3).map(|(n, _)| format!("@{n}")).collect();
    let busy = scored.iter().rev().take(2).map(|(n, _)| format!("@{n}")).collect();

    (zones, best, quiet, busy)
}

fn hex(rgb: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2])
}

fn rgb_dist(a: [u8; 3], b: [u8; 3]) -> f32 {
    let dr = a[0] as f32 - b[0] as f32;
    let dg = a[1] as f32 - b[1] as f32;
    let db = a[2] as f32 - b[2] as f32;
    (dr * dr + dg * dg + db * db).sqrt()
}

fn chroma(rgb: [u8; 3]) -> f32 {
    let r = rgb[0] as f32 / 255.0;
    let g = rgb[1] as f32 / 255.0;
    let b = rgb[2] as f32 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    // Slight preference for mid-bright vivid colors over near-black hues.
    delta * (0.4 + 0.6 * max)
}

/// Normalized focal point `(fx, fy)` in `[0.0..1.0]` for `fit=cover` cropping.
pub fn focal_point(img: &RgbaImage, focus: Focus) -> (f32, f32) {
    match focus {
        Focus::Center => (0.5, 0.5),
        Focus::Top => (0.5, 0.18),
        Focus::Bottom => (0.5, 0.82),
        Focus::Left => (0.18, 0.5),
        Focus::Right => (0.82, 0.5),
        Focus::Auto => auto_saliency_centroid(img),
    }
}

fn auto_saliency_centroid(img: &RgbaImage) -> (f32, f32) {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return (0.5, 0.5);
    }
    let max_dim = w.max(h);
    let thumb = if max_dim > 160 {
        let scale = 160.0 / max_dim as f32;
        let tw = ((w as f32 * scale).round() as u32).max(4);
        let th = ((h as f32 * scale).round() as u32).max(4);
        image::imageops::resize(img, tw, th, FilterType::Triangle)
    } else {
        img.clone()
    };

    let (tw, th) = thumb.dimensions();
    let wi = tw as i32;
    let hi = th as i32;
    let mut luma = vec![0.0f32; (tw * th) as usize];
    for y in 0..th {
        for x in 0..tw {
            let p = thumb.get_pixel(x, y);
            let a = p[3] as f32 / 255.0;
            luma[(y * tw + x) as usize] =
                (0.2126 * p[0] as f32 + 0.7152 * p[1] as f32 + 0.0722 * p[2] as f32) / 255.0 * a;
        }
    }

    let mut sum_w = 0.0f64;
    let mut sum_x = 0.0f64;
    let mut sum_y = 0.0f64;
    for y in 0..th {
        for x in 0..tw {
            let p = thumb.get_pixel(x, y);
            if p[3] < 32 {
                continue;
            }
            let xl = (x as i32 - 1).clamp(0, wi - 1) as u32;
            let xr = (x as i32 + 1).clamp(0, wi - 1) as u32;
            let yu = (y as i32 - 1).clamp(0, hi - 1) as u32;
            let yd = (y as i32 + 1).clamp(0, hi - 1) as u32;
            let gx = (luma[(y * tw + xr) as usize] - luma[(y * tw + xl) as usize]).abs();
            let gy = (luma[(yd * tw + x) as usize] - luma[(yu * tw + x) as usize]).abs();
            let edge = gx + gy;
            let sat = chroma([p[0], p[1], p[2]]);
            let weight = (edge * 2.5 + sat * 0.7) as f64;
            // Suppress flat background noise so subject energy dominates centroid.
            let w_sq = weight * weight;
            sum_w += w_sq;
            sum_x += w_sq * ((x as f64 + 0.5) / tw as f64);
            sum_y += w_sq * ((y as f64 + 0.5) / th as f64);
        }
    }

    if sum_w < 1e-6 {
        (0.5, 0.5)
    } else {
        (
            (sum_x / sum_w).clamp(0.0, 1.0) as f32,
            (sum_y / sum_w).clamp(0.0, 1.0) as f32,
        )
    }
}

/// Shared source-space crop rectangle `(sx, sy, cw, ch)` for `Fit::Cover` with focus alignment.
pub fn compute_cover_crop(img: &RgbaImage, tw: u32, th: u32, focus: Focus) -> (u32, u32, u32, u32) {
    let (sw, sh) = img.dimensions();
    if sw == 0 || sh == 0 || tw == 0 || th == 0 {
        return (0, 0, sw.max(1), sh.max(1));
    }
    let scale = (tw as f32 / sw as f32).max(th as f32 / sh as f32);
    let cw_f = (tw as f32 / scale).min(sw as f32);
    let ch_f = (th as f32 / scale).min(sh as f32);
    let (fx, fy) = focal_point(img, focus);
    let sx_f = (fx * sw as f32 - cw_f * 0.5).clamp(0.0, (sw as f32 - cw_f).max(0.0));
    let sy_f = (fy * sh as f32 - ch_f * 0.5).clamp(0.0, (sh as f32 - ch_f).max(0.0));

    let cw = (cw_f.round() as u32).clamp(1, sw);
    let ch = (ch_f.round() as u32).clamp(1, sh);
    let sx = (sx_f.round() as u32).min(sw - cw);
    let sy = (sy_f.round() as u32).min(sh - ch);
    (sx, sy, cw, ch)
}

/// O(1) integral-image visual busyness map for deterministic `@auto*` placement.
#[derive(Debug, Clone)]
pub struct EnergyMap {
    w: usize,
    h: usize,
    sat: Arc<Vec<f64>>,
}

impl EnergyMap {
    pub fn from_image_cover(img: &RgbaImage, target_w: u32, target_h: u32, focus: Focus) -> Self {
        static ENERGY_CACHE: OnceLock<Mutex<EnergyCacheState>> = OnceLock::new();
        let (sw, sh) = img.dimensions();
        let key = (sw, sh, target_w, target_h, focus_tag(focus), rgba_fingerprint(img));
        let lock = ENERGY_CACHE.get_or_init(|| Mutex::new((0, HashMap::new())));
        if let Ok(mut guard) = lock.lock() {
            let (tick, map) = &mut *guard;
            if let Some((ts, cached)) = map.get_mut(&key) {
                *tick += 1;
                *ts = *tick;
                return cached.clone();
            }
        }

        let (sx, sy, cw, ch) = compute_cover_crop(img, target_w, target_h, focus);
        let cropped = image::imageops::crop_imm(img, sx, sy, cw, ch).to_image();
        let max_dim = target_w.max(target_h).max(1);
        let scale = (180.0 / max_dim as f32).min(1.0);
        let tw = ((target_w as f32 * scale).round() as u32).max(9);
        let th = ((target_h as f32 * scale).round() as u32).max(9);
        let thumb = image::imageops::resize(&cropped, tw, th, FilterType::Triangle);

        let w = tw as usize;
        let h = th as usize;
        let wi = tw as i32;
        let hi = th as i32;
        let mut luma = vec![0.0f32; w * h];
        for y in 0..h {
            for x in 0..w {
                let p = thumb.get_pixel(x as u32, y as u32);
                let a = p[3] as f32 / 255.0;
                luma[y * w + x] =
                    (0.2126 * p[0] as f32 + 0.7152 * p[1] as f32 + 0.0722 * p[2] as f32) / 255.0 * a;
            }
        }

        let stride = w + 1;
        let mut sat = vec![0.0f64; (h + 1) * stride];
        for y in 0..h {
            let mut row_acc = 0.0f64;
            for x in 0..w {
                let xl = (x as i32 - 1).clamp(0, wi - 1) as usize;
                let xr = (x as i32 + 1).clamp(0, wi - 1) as usize;
                let yu = (y as i32 - 1).clamp(0, hi - 1) as usize;
                let yd = (y as i32 + 1).clamp(0, hi - 1) as usize;
                let gx = (luma[y * w + xr] - luma[y * w + xl]).abs();
                let gy = (luma[yd * w + x] - luma[yu * w + x]).abs();
                let p = thumb.get_pixel(x as u32, y as u32);
                let energy = ((gx + gy) * 2.5 + chroma([p[0], p[1], p[2]]) * 0.35) as f64;
                row_acc += energy;
                sat[(y + 1) * stride + (x + 1)] = sat[y * stride + (x + 1)] + row_acc;
            }
        }

        let built = Self { w, h, sat: Arc::new(sat) };
        if let Ok(mut guard) = lock.lock() {
            let (tick, map) = &mut *guard;
            if map.len() >= ENERGY_CACHE_CAP {
                evict_oldest_half(map);
            }
            *tick += 1;
            map.insert(key, (*tick, built.clone()));
        }
        built
    }

    /// Mean busyness inside normalized rectangle `[x0..x1] x [y0..y1]` in `[0.0..1.0]`.
    pub fn rect_busy(&self, x0_norm: f32, y0_norm: f32, x1_norm: f32, y1_norm: f32) -> f32 {
        let x0 = ((x0_norm.clamp(0.0, 1.0) * self.w as f32).floor() as usize).min(self.w.saturating_sub(1));
        let y0 = ((y0_norm.clamp(0.0, 1.0) * self.h as f32).floor() as usize).min(self.h.saturating_sub(1));
        let x1 = ((x1_norm.clamp(0.0, 1.0) * self.w as f32).ceil() as usize).clamp(x0 + 1, self.w);
        let y1 = ((y1_norm.clamp(0.0, 1.0) * self.h as f32).ceil() as usize).clamp(y0 + 1, self.h);

        let s = self.w + 1;
        let sum = self.sat[y1 * s + x1] - self.sat[y0 * s + x1] - self.sat[y1 * s + x0] + self.sat[y0 * s + x0];
        let area = ((x1 - x0) * (y1 - y0)).max(1) as f64;
        (sum / area) as f32
    }
}

/// Resolve `palette(dominant|accent|dark|light[, alpha])` color tokens in raw DSL
/// using the first `img "..."` found in the document (zero AST churn, works in all color slots).
pub fn resolve_palette_tokens(src: &str, base_dir: &Path) -> Result<String, String> {
    resolve_palette_tokens_guarded(src, base_dir, None)
}

pub fn resolve_palette_tokens_guarded(
    src: &str,
    base_dir: &Path,
    sandbox_root: Option<&Path>,
) -> Result<String, String> {
    if !src.contains("palette(") {
        return Ok(src.to_string());
    }

    let img_src = find_first_img_path(src)
        .ok_or_else(|| "palette(...) requires at least one img \"path\" in the document".to_string())?;
    let safe_path = resolve_guarded(base_dir, &img_src, sandbox_root)?;
    let report = probe_image(&safe_path)?;
    let dom = parse_hex_rgb(&report.palette.dominant).unwrap_or([24, 24, 27]);
    let acc = parse_hex_rgb(&report.palette.accent).unwrap_or([184, 50, 32]);
    // Low-saturation deep surface harmonized with the photo's dominant hue.
    let dark = harmonize_tone(dom, 0.11, 0.28);
    // Warm soft paper surface harmonized with the photo's dominant hue.
    let light = harmonize_tone(dom, 0.94, 0.20);

    let mut out = String::with_capacity(src.len());
    for line in src.split_inclusive('\n') {
        let mut i = 0usize;
        let bytes = line.as_bytes();
        let mut in_quotes = false;
        let mut escaped = false;
        while i < bytes.len() {
            let b = bytes[i];
            if in_quotes {
                out.push(line[i..].chars().next().unwrap());
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_quotes = false;
                }
                i += line[i..].chars().next().unwrap().len_utf8();
                continue;
            }
            if b == b'"' {
                in_quotes = true;
                out.push('"');
                i += 1;
                continue;
            }
            if b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
                let rest = &line[i + 1..];
                let hex_len = rest.bytes().take_while(|c| c.is_ascii_hexdigit()).count();
                let after = rest.as_bytes().get(hex_len).copied();
                let is_hex = matches!(hex_len, 3 | 6 | 8)
                    && matches!(
                        after,
                        None | Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r') | Some(b',') | Some(b')') | Some(b':') | Some(b'-')
                    );
                if !is_hex {
                    out.push_str(&line[i..]);
                    break;
                }
            }
            if line[i..].starts_with("palette(") {
                let rest = &line[i + 8..];
                let close = rest
                    .find(')')
                    .ok_or_else(|| "unclosed palette(...) expression".to_string())?;
                let inner = &rest[..close];
                let parts: Vec<&str> = inner.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
                let slot = parts
                    .first()
                    .copied()
                    .ok_or_else(|| "empty palette() expression".to_string())?;
                let rgb = match slot {
                    "dominant" => dom,
                    "accent" => acc,
                    "dark" => dark,
                    "light" => light,
                    other => {
                        return Err(format!(
                            "unknown palette token '{other}' (expected dominant|accent|dark|light)"
                        ))
                    }
                };
                if let Some(a_str) = parts.get(1) {
                    let a_f: f32 = a_str
                        .parse()
                        .map_err(|_| format!("invalid palette alpha '{a_str}'"))?;
                    let a = (a_f.clamp(0.0, 1.0) * 255.0).round() as u8;
                    out.push_str(&format!("#{:02x}{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2], a));
                } else {
                    out.push_str(&hex(rgb));
                }
                i += 8 + close + 1;
                continue;
            }
            let ch = line[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Ok(out)
}

fn find_first_img_path(src: &str) -> Option<String> {
    for raw in src.lines() {
        let trimmed = raw.trim();
        if let Some(rest) = trimmed.strip_prefix("img ") {
            let r = rest.trim_start();
            if let Some(after_q) = r.strip_prefix('"') {
                if let Some(end_q) = after_q.find('"') {
                    return Some(after_q[..end_q].to_string());
                }
            }
        }
    }
    None
}

fn parse_hex_rgb(s: &str) -> Option<[u8; 3]> {
    let h = s.strip_prefix('#')?;
    if h.len() < 6 {
        return None;
    }
    Some([
        u8::from_str_radix(&h[0..2], 16).ok()?,
        u8::from_str_radix(&h[2..4], 16).ok()?,
        u8::from_str_radix(&h[4..6], 16).ok()?,
    ])
}

#[inline]
fn srgb_to_linear(u: f32) -> f32 {
    if u <= 0.04045 {
        u / 12.92
    } else {
        ((u + 0.055) / 1.055).powf(2.4)
    }
}

#[inline]
fn linear_to_srgb(l: f32) -> f32 {
    let l = l.clamp(0.0, 1.0);
    if l <= 0.0031308 {
        l * 12.92
    } else {
        1.055 * l.powf(1.0 / 2.4) - 0.055
    }
}

#[allow(clippy::excessive_precision)]
fn srgb_to_oklab(rgb: [u8; 3]) -> (f32, f32, f32) {
    let r = srgb_to_linear(rgb[0] as f32 / 255.0);
    let g = srgb_to_linear(rgb[1] as f32 / 255.0);
    let b = srgb_to_linear(rgb[2] as f32 / 255.0);
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).max(0.0).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).max(0.0).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).max(0.0).cbrt();
    (
        0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
        1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
        0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s,
    )
}

#[allow(clippy::excessive_precision)]
fn oklab_to_linear_rgb(l_ok: f32, a: f32, b: f32) -> (f32, f32, f32) {
    let l_ = l_ok + 0.3963377774 * a + 0.2158037573 * b;
    let m_ = l_ok - 0.1055613458 * a - 0.0638541728 * b;
    let s_ = l_ok - 0.0894841775 * a - 1.2914855480 * b;
    let l = l_ * l_ * l_;
    let m = m_ * m_ * m_;
    let s = s_ * s_ * s_;
    (
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
    )
}

/// Harmonize `rgb` to target sRGB brightness `target_l` in `0..1` while preserving its
/// perceptual Oklab hue angle and keeping chroma cleanly inside the sRGB gamut.
fn harmonize_tone(rgb: [u8; 3], target_l: f32, chroma_keep: f32) -> [u8; 3] {
    let (_, a, b) = srgb_to_oklab(rgb);
    let target_ok_l = srgb_to_linear(target_l.clamp(0.0, 1.0)).cbrt();
    let base_a = a * chroma_keep;
    let base_b = b * chroma_keep;

    let in_gamut = |scale: f32| {
        let (r, g, b_) = oklab_to_linear_rgb(target_ok_l, base_a * scale, base_b * scale);
        r >= 0.0 && g >= 0.0 && b_ >= 0.0 && r <= 1.0 && g <= 1.0 && b_ <= 1.0
    };

    let scale = if in_gamut(1.0) {
        1.0
    } else {
        let mut lo = 0.0f32;
        let mut hi = 1.0f32;
        for _ in 0..8 {
            let mid = (lo + hi) * 0.5;
            if in_gamut(mid) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        lo
    };

    let (lr, lg, lb) = oklab_to_linear_rgb(target_ok_l, base_a * scale, base_b * scale);
    [
        (linear_to_srgb(lr) * 255.0).round().clamp(0.0, 255.0) as u8,
        (linear_to_srgb(lg) * 255.0).round().clamp(0.0, 255.0) as u8,
        (linear_to_srgb(lb) * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oklab_harmonize_tone_preserves_warm_hue_in_darks_and_lights() {
        let sandstone = [181u8, 154, 122];
        let dark = harmonize_tone(sandstone, 0.11, 0.28);
        let light = harmonize_tone(sandstone, 0.94, 0.20);
        // Warm red > green > blue channel ordering should be preserved in both dark and light tones.
        assert!(dark[0] >= dark[1] && dark[1] >= dark[2], "dark lost warm hue: {dark:?}");
        assert!(dark[0] < 48 && dark[2] < 40, "dark should stay deep: {dark:?}");
        assert!(light[0] >= light[1] && light[1] >= light[2], "light lost warm hue: {light:?}");
        assert!(light[0] > 230 && light[2] > 220, "light should stay bright paper: {light:?}");
    }

    #[test]
    fn energy_map_cache_returns_identical_results() {
        let mut img = RgbaImage::new(64, 64);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgba([(x * 4) as u8, (y * 4) as u8, 128, 255]);
        }
        let m1 = EnergyMap::from_image_cover(&img, 120, 80, Focus::Center);
        let m2 = EnergyMap::from_image_cover(&img, 120, 80, Focus::Center);
        assert!(Arc::ptr_eq(&m1.sat, &m2.sat), "second call should hit EnergyMap cache");
        assert!((m1.rect_busy(0.0, 0.0, 0.5, 0.5) - m2.rect_busy(0.0, 0.0, 0.5, 0.5)).abs() < 1e-6);
    }
}
