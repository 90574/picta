use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use image::RgbaImage;

use crate::dsl::{Color, Document, Filter, Node, NodeKind};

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

pub fn resolve_path(base_dir: &Path, src: &str) -> PathBuf {
    let p = Path::new(src);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Canonicalize `path` (or its closest existing ancestor) and verify it stays inside `root` when set.
pub fn guard_path(path: &Path, root: Option<&Path>) -> Result<PathBuf, String> {
    let Some(root_dir) = root else {
        return Ok(path.to_path_buf());
    };
    let canon_root = std::fs::canonicalize(root_dir)
        .map_err(|e| format!("invalid sandbox --root '{}': {e}", root_dir.display()))?;
    let resolved = if path.is_absolute() {
        normalize_lexical(path)
    } else {
        normalize_lexical(&canon_root.join(path))
    };
    let check_target = if resolved.exists() {
        std::fs::canonicalize(&resolved)
            .map_err(|e| format!("path error '{}': {e}", resolved.display()))?
    } else {
        let mut anc = resolved.as_path();
        let mut tail = Vec::new();
        while !anc.exists() {
            if let Some(name) = anc.file_name() {
                tail.push(name.to_os_string());
            }
            anc = anc
                .parent()
                .ok_or_else(|| format!("invalid path '{}'", resolved.display()))?;
        }
        let mut base = std::fs::canonicalize(anc).map_err(|e| format!("path error: {e}"))?;
        for seg in tail.into_iter().rev() {
            base.push(seg);
        }
        normalize_lexical(&base)
    };
    if !check_target.starts_with(&canon_root) {
        return Err(format!(
            "path '{}' is outside allowed MCP --root '{}'",
            path.display(),
            canon_root.display()
        ));
    }
    Ok(check_target)
}

pub fn resolve_guarded(base_dir: &Path, src: &str, root: Option<&Path>) -> Result<PathBuf, String> {
    guard_path(&resolve_path(base_dir, src), root)
}

fn looks_like_font_path(spec: &str, base_dir: &Path) -> bool {
    if spec.contains('/') || spec.contains('\\') || spec.starts_with('.') {
        return true;
    }
    let lower = spec.to_ascii_lowercase();
    if lower.ends_with(".ttf")
        || lower.ends_with(".otf")
        || lower.ends_with(".ttc")
        || lower.ends_with(".woff")
        || lower.ends_with(".woff2")
    {
        return true;
    }
    Path::new(spec).exists() || base_dir.join(spec).exists()
}

/// Validate all filesystem resource references (`img`, `font`, `mask_img`, `fill_img`) inside a parsed
/// `Document` against `root` when sandboxing is enabled.
pub fn validate_doc_paths(doc: &mut Document, base_dir: &Path, root: Option<&Path>) -> Result<(), String> {
    if root.is_none() {
        return Ok(());
    }
    validate_nodes(&mut doc.children, base_dir, root)
}

fn validate_nodes(nodes: &mut [Node], base_dir: &Path, root: Option<&Path>) -> Result<(), String> {
    for node in nodes {
        match &mut node.kind {
            NodeKind::Img { src, .. } => {
                resolve_guarded(base_dir, src, root)?;
            }
            NodeKind::Text { font: Some(spec), .. } if looks_like_font_path(spec, base_dir) => {
                let safe = resolve_guarded(base_dir, spec, root)?;
                *spec = safe.to_string_lossy().into_owned();
            }
            _ => {}
        }
        for filter in &node.common.filters {
            if let Filter::MaskImg { path, .. } | Filter::FillImg { path, .. } = filter {
                resolve_guarded(base_dir, path, root)?;
            }
        }
        validate_nodes(&mut node.children, base_dir, root)?;
    }
    Ok(())
}

type RgbaCacheMap = HashMap<(PathBuf, u128), Arc<RgbaImage>>;

/// Process-wide mtime-validated decoded RGBA image cache shared by probe, layout, and render
/// (eliminates repeat JPEG/PNG disk decodes in palette(), @auto energy, batch, and multi-preset runs).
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

pub fn contrast_ratio(l1: f32, l2: f32) -> f32 {
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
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
