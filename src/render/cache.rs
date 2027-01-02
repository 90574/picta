use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use image::{imageops::FilterType, Rgba, RgbaImage};
use tiny_skia::Pixmap;

use crate::asset::load_rgba_cached;
use crate::dsl::{Filter, Fit, Focus};
use crate::probe;

use super::color::rgba_to_pixmap;
use super::filters::{apply_filter, apply_filter_pipe, FilterCtx};

const MAX_CACHE_ENTRIES: usize = 32;
static ACCESS_TICK: AtomicU64 = AtomicU64::new(1);

type FittedKey = (PathBuf, u128, u32, u32, u8, u8);
type FilteredKey = (PathBuf, u128, u32, u32, u8, u8, u32, String);
type FittedCacheMap = HashMap<FittedKey, (u64, Arc<Pixmap>)>;
type FilteredCacheMap = HashMap<FilteredKey, (u64, Arc<Pixmap>)>;

#[inline]
fn next_tick() -> u64 {
    ACCESS_TICK.fetch_add(1, Ordering::Relaxed)
}

fn evict_oldest_half<K: Eq + std::hash::Hash + Clone, V>(map: &mut HashMap<K, (u64, V)>) {
    if map.len() < MAX_CACHE_ENTRIES {
        return;
    }
    let mut entries: Vec<(u64, K)> = map.iter().map(|(k, (t, _))| (*t, k.clone())).collect();
    entries.sort_unstable_by_key(|(t, _)| *t);
    let drop_n = entries.len() / 2;
    for (_, k) in entries.into_iter().take(drop_n) {
        map.remove(&k);
    }
}

#[inline]
fn file_mtime_nanos(path: &Path) -> u128 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

#[inline]
fn fit_tag(fit: Fit) -> u8 {
    match fit {
        Fit::Fill => 0,
        Fit::Cover => 1,
        Fit::Contain => 2,
    }
}

#[inline]
fn focus_tag(focus: Focus) -> u8 {
    match focus {
        Focus::Center => 0,
        Focus::Top => 1,
        Focus::Bottom => 2,
        Focus::Left => 3,
        Focus::Right => 4,
        Focus::Auto => 5,
    }
}

/// Premultiplied-alpha safe Lanczos3 resize: avoids dark edge halos on transparent PNGs
/// while keeping a zero-overhead fast path for fully opaque photographs.
pub(crate) fn resize_rgba_premul_safe(src: &RgbaImage, tw: u32, th: u32) -> RgbaImage {
    if src.width() == tw && src.height() == th {
        return src.clone();
    }
    let has_transparency = src.pixels().any(|p| p[3] < 255);
    if !has_transparency {
        return image::imageops::resize(src, tw, th, FilterType::Lanczos3);
    }
    let mut premul = RgbaImage::new(src.width(), src.height());
    for (dst, p) in premul.pixels_mut().zip(src.pixels()) {
        let [r, g, b, a] = p.0;
        if a == 255 {
            *dst = *p;
        } else if a == 0 {
            *dst = Rgba([0, 0, 0, 0]);
        } else {
            let af = a as f32 / 255.0;
            *dst = Rgba([
                (r as f32 * af).round().min(a as f32) as u8,
                (g as f32 * af).round().min(a as f32) as u8,
                (b as f32 * af).round().min(a as f32) as u8,
                a,
            ]);
        }
    }
    let mut resized = image::imageops::resize(&premul, tw, th, FilterType::Lanczos3);
    for p in resized.pixels_mut() {
        let [r, g, b, a] = p.0;
        if a == 0 {
            *p = Rgba([0, 0, 0, 0]);
        } else if a < 255 {
            let inv = 255.0 / a as f32;
            *p = Rgba([
                (r.min(a) as f32 * inv).round().clamp(0.0, 255.0) as u8,
                (g.min(a) as f32 * inv).round().clamp(0.0, 255.0) as u8,
                (b.min(a) as f32 * inv).round().clamp(0.0, 255.0) as u8,
                a,
            ]);
        }
    }
    resized
}

pub(crate) fn fit_image(src: &RgbaImage, tw: u32, th: u32, fit: Fit, focus: Focus) -> RgbaImage {
    let (sw, sh) = src.dimensions();
    if sw == 0 || sh == 0 || tw == 0 || th == 0 {
        return RgbaImage::new(tw.max(1), th.max(1));
    }
    match fit {
        Fit::Fill => resize_rgba_premul_safe(src, tw, th),
        Fit::Cover => {
            let (sx, sy, cw, ch) = probe::compute_cover_crop(src, tw, th, focus);
            let cropped = image::imageops::crop_imm(src, sx, sy, cw, ch).to_image();
            resize_rgba_premul_safe(&cropped, tw, th)
        }
        Fit::Contain => {
            let scale = (tw as f32 / sw as f32).min(th as f32 / sh as f32);
            let rw = (sw as f32 * scale).round().max(1.0) as u32;
            let rh = (sh as f32 * scale).round().max(1.0) as u32;
            let resized = resize_rgba_premul_safe(src, rw, rh);
            let mut canvas = RgbaImage::from_pixel(tw, th, Rgba([0, 0, 0, 0]));
            let ox = ((tw - rw) / 2) as i64;
            let oy = ((th - rh) / 2) as i64;
            image::imageops::overlay(&mut canvas, &resized, ox, oy);
            canvas
        }
    }
}

/// Cached fitted & premultiplied Pixmap for static `img` nodes (avoids repeat resize & focus crop across batch/autofix/animation passes).
pub(crate) fn load_fitted_pixmap_cached(
    path: &Path,
    tw: u32,
    th: u32,
    fit: Fit,
    focus: Focus,
) -> Result<Arc<Pixmap>, String> {
    static FIT_CACHE: OnceLock<Mutex<FittedCacheMap>> = OnceLock::new();
    let mtime = file_mtime_nanos(path);
    let key = (path.to_path_buf(), mtime, tw, th, fit_tag(fit), focus_tag(focus));
    let lock = FIT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut map) = lock.lock() {
        if let Some((tick, hit)) = map.get_mut(&key) {
            *tick = next_tick();
            return Ok(Arc::clone(hit));
        }
    }
    let img = load_rgba_cached(path)?;
    let fitted = fit_image(&img, tw, th, fit, focus);
    let pm = Arc::new(rgba_to_pixmap(&fitted)?);
    if let Ok(mut map) = lock.lock() {
        evict_oldest_half(&mut map);
        map.insert(key, (next_tick(), Arc::clone(&pm)));
    }
    Ok(pm)
}

/// Cached post-filter `Pixmap` for `img` nodes (eliminates repeat filter passes across autofix/batch/animation renders).
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_filtered_img_cached(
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
    let mtime = file_mtime_nanos(path);
    let clip_bits = box_clip.map(f32::to_bits).unwrap_or(u32::MAX);
    let post_filters: Vec<&Filter> = filters
        .iter()
        .filter(|f| {
            !matches!(
                f,
                Filter::Scrim(_) | Filter::Glass(_) | Filter::Shadow { .. } | Filter::Glow { .. }
            )
        })
        .collect();
    let sig = format!("{post_filters:?}");
    let key = (
        path.to_path_buf(),
        mtime,
        lw,
        lh,
        fit_tag(fit),
        focus_tag(focus),
        clip_bits,
        sig,
    );
    let lock = FILTERED_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut map) = lock.lock() {
        if let Some((tick, hit)) = map.get_mut(&key) {
            *tick = next_tick();
            return Ok(Arc::clone(hit));
        }
    }
    let img_pm = load_fitted_pixmap_cached(path, lw, lh, fit, focus)?;
    let mut local = (*img_pm).clone();
    let fctx = FilterCtx::local_only(base_dir, lw, lh);
    if let Some(radius) = box_clip {
        apply_filter(&mut local, &Filter::Round(radius), fctx)?;
    }
    apply_filter_pipe(&mut local, filters, fctx)?;
    let arc = Arc::new(local);
    if let Ok(mut map) = lock.lock() {
        evict_oldest_half(&mut map);
        map.insert(key, (next_tick(), Arc::clone(&arc)));
    }
    Ok(arc)
}
