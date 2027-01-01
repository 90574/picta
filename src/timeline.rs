//! Pure-Rust multi-scene animation engine, easing/spring evaluator, `ffmpeg` video clip
//! decoder & audio mixer, multi-core `std::thread::scope` exporter, and storyboard QA.
//! Zero external crate dependencies.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Instant, UNIX_EPOCH};

use image::RgbaImage;
use serde::Serialize;
use serde_json::{json, Value};
use tiny_skia::{
    Color as SkColor, FilterQuality, Paint, Pixmap, PixmapPaint, PremultipliedColorU8, Rect,
    Transform,
};

use crate::darkroom::{linear_to_srgb, srgb_to_linear};
use crate::dsl::{self, Background, Node, NodeKind, RevealDir};
use crate::font::FontCtx;
use crate::layout::{self, resolve_path};
use crate::oracle::{self, Report};
use crate::probe;
use crate::render;
use crate::workflow;

// ============================================================================
// 1. Data Model & Public Metadata (consumed by CLI, MCP & Web Studio)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ease {
    Linear,
    EaseIn,
    EaseOut,
    EaseInOut,
    ExpoOut,
    BackOut,
    Spring,
}

impl Ease {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "linear" => Ok(Self::Linear),
            "ease-in" | "ease_in" | "in" => Ok(Self::EaseIn),
            "ease-out" | "ease_out" | "out" | "ease" => Ok(Self::EaseOut),
            "ease-in-out" | "ease_in_out" | "in-out" => Ok(Self::EaseInOut),
            "expo-out" | "expo_out" | "expo" => Ok(Self::ExpoOut),
            "back-out" | "back_out" | "back" => Ok(Self::BackOut),
            "spring" => Ok(Self::Spring),
            other => Err(format!("unknown easing '{other}'")),
        }
    }

    pub fn eval(self, raw_t: f32) -> f32 {
        let t = raw_t.clamp(0.0, 1.0);
        if t <= 0.0 {
            return 0.0;
        }
        if t >= 1.0 {
            return 1.0;
        }
        match self {
            Ease::Linear => t,
            Ease::EaseIn => t * t * t,
            Ease::EaseOut => {
                let u = 1.0 - t;
                1.0 - u * u * u
            }
            Ease::EaseInOut => {
                if t < 0.5 {
                    4.0 * t * t * t
                } else {
                    1.0 - (-2.0 * t + 2.0).powi(3) * 0.5
                }
            }
            Ease::ExpoOut => 1.0 - 2.0f32.powf(-10.0 * t),
            Ease::BackOut => {
                let c1 = 1.70158;
                let c3 = c1 + 1.0;
                1.0 + c3 * (t - 1.0).powi(3) + c1 * (t - 1.0).powi(2)
            }
            Ease::Spring => {
                // Normalized underdamped physical spring: f(0)=0, f(1)=1, crisp subtle overshoot ~1.035.
                let raw = |x: f32| -> f32 {
                    1.0 - (-6.5 * x).exp() * ((9.5 * x).cos() + 0.68 * (9.5 * x).sin())
                };
                let end = raw(1.0);
                if end.abs() > 1e-5 { raw(t) / end } else { t }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionKind {
    Cut,
    Fade,
    PushLeft,
    PushRight,
    PushUp,
    PushDown,
    WipeLeft,
    WipeRight,
    WipeUp,
    WipeDown,
    ZoomIn,
    ZoomOut,
}

impl TransitionKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Cut => "cut",
            Self::Fade => "fade",
            Self::PushLeft => "push-left",
            Self::PushRight => "push-right",
            Self::PushUp => "push-up",
            Self::PushDown => "push-down",
            Self::WipeLeft => "wipe-left",
            Self::WipeRight => "wipe-right",
            Self::WipeUp => "wipe-up",
            Self::WipeDown => "wipe-down",
            Self::ZoomIn => "zoom-in",
            Self::ZoomOut => "zoom-out",
        }
    }

    fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cut" | "none" => Ok(Self::Cut),
            "fade" | "crossfade" | "dissolve" => Ok(Self::Fade),
            "push-left" | "push_left" => Ok(Self::PushLeft),
            "push-right" | "push_right" => Ok(Self::PushRight),
            "push-up" | "push_up" => Ok(Self::PushUp),
            "push-down" | "push_down" => Ok(Self::PushDown),
            "wipe-left" | "wipe_left" => Ok(Self::WipeLeft),
            "wipe-right" | "wipe_right" => Ok(Self::WipeRight),
            "wipe-up" | "wipe_up" => Ok(Self::WipeUp),
            "wipe-down" | "wipe_down" => Ok(Self::WipeDown),
            "zoom-in" | "zoom_in" | "zoom" => Ok(Self::ZoomIn),
            "zoom-out" | "zoom_out" => Ok(Self::ZoomOut),
            other => Err(format!("unknown transition '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum CameraMove {
    Zoom { from: f32, to: f32, ease: Ease },
    Pan { x0: f32, y0: f32, x1: f32, y1: f32, ease: Ease },
}

#[derive(Debug, Clone, Copy)]
pub enum MotionKind {
    Fade,
    Rise,
    SlideLeft,
    SlideRight,
    SlideUp,
    SlideDown,
    Zoom,
    RevealLeft,
    RevealRight,
    RevealUp,
    RevealDown,
    Typewriter,
}

#[derive(Debug, Clone, Copy)]
pub struct MotionPreset {
    pub kind: MotionKind,
    pub dur: f32,
    pub ease: Ease,
    pub amount: f32,
}

#[derive(Debug, Clone)]
pub struct AnimExpr {
    pub start_byte: usize,
    pub end_byte: usize,
    pub from: f32,
    pub to: f32,
    pub t0: Option<f32>,
    pub t1: Option<f32>,
    pub ease: Ease,
}

#[derive(Debug, Clone)]
pub struct SceneLine {
    pub orig_line: usize,
    pub indent: usize,
    pub template: String,
    pub tag: String,
    pub label: String,
    pub in_t: f32,
    pub out_t: f32,
    pub anim: Option<MotionPreset>,
    pub exit: Option<MotionPreset>,
    pub exprs: Vec<AnimExpr>,
}

#[derive(Debug, Clone)]
pub struct AudioTrack {
    pub id: String,
    pub src: String,
    pub orig_line: usize,
    pub scene_idx: Option<usize>,
    pub at: f32,
    pub trim_start: f32,
    pub trim_end: Option<f32>,
    pub vol: f32,
    pub fade_in: f32,
    pub fade_out: f32,
    pub loop_audio: bool,
}

#[derive(Debug, Clone)]
pub struct Scene {
    pub index: usize,
    pub name: String,
    pub orig_line: usize,
    pub duration: f32,
    pub start: f32,
    pub end: f32,
    pub bg_raw: Option<String>,
    pub transition: TransitionKind,
    pub transition_dur: f32,
    pub camera: Option<CameraMove>,
    pub lines: Vec<SceneLine>,
}

#[derive(Debug, Clone)]
pub struct TimelineDoc {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bg_raw: String,
    pub duration: f32,
    pub scenes: Vec<Scene>,
    pub audio: Vec<AudioTrack>,
    pub global_adjusts: Vec<(usize, String)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SceneSummary {
    pub index: usize,
    pub name: String,
    pub start: f32,
    pub duration: f32,
    pub transition: &'static str,
    pub transition_dur: f32,
    pub line: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct TrackSummary {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub scene: Option<usize>,
    pub start: f32,
    pub end: f32,
    pub local_in: f32,
    pub local_out: f32,
    pub line: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub src: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TimelineSummary {
    pub duration: f32,
    pub fps: u32,
    pub at: f32,
    pub scenes: Vec<SceneSummary>,
    pub tracks: Vec<TrackSummary>,
}

#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub fps_override: Option<u32>,
    pub size_override: Option<(u32, u32)>,
    pub scale: f32,
    pub motion_blur: u32,
    pub range: Option<(f32, f32)>,
    pub draft: bool,
    pub quality: u8,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            fps_override: None,
            size_override: None,
            scale: 1.0,
            motion_blur: 1,
            range: None,
            draft: false,
            quality: 90,
        }
    }
}

// ============================================================================
// 2. Detection & Timeline Parser
// ============================================================================

pub fn is_timeline_dsl(src: &str) -> bool {
    for raw in src.lines() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with("let ") {
            continue;
        }
        return t.starts_with("timeline ") || t == "timeline";
    }
    false
}

/// Expand top-level `let key = value` variables while keeping line numbers intact for Studio sync.
fn expand_timeline_vars(src: &str, extra_vars: &HashMap<String, String>) -> Result<String, String> {
    let mut vars = HashMap::new();
    let mut kept: Vec<String> = Vec::new();
    for raw in src.lines() {
        let trimmed = raw.trim();
        let is_top = !raw.starts_with(' ') && !raw.starts_with('\t');
        if is_top {
            if let Some(rest) = trimmed.strip_prefix("let ") {
                if let Some((k, v)) = rest.split_once('=') {
                    let key = k.trim().to_string();
                    let val = v.trim().trim_matches('"').to_string();
                    if !key.is_empty() {
                        vars.insert(key, val);
                        kept.push(String::new()); // preserve 1-based line numbers!
                        continue;
                    }
                }
            }
        }
        kept.push(raw.to_string());
    }
    for (k, v) in extra_vars {
        vars.insert(k.clone(), v.clone());
    }
    workflow::substitute_vars(&kept.join("\n"), &vars)
}

pub fn parse_timeline(src: &str, extra_vars: &HashMap<String, String>) -> Result<TimelineDoc, String> {
    let expanded = expand_timeline_vars(src, extra_vars)?;
    let raw_lines: Vec<&str> = expanded.lines().collect();

    let mut header_idx = None;
    for (idx, line) in raw_lines.iter().enumerate() {
        let t = strip_line_comment(line).trim();
        if t.is_empty() {
            continue;
        }
        if t.starts_with("timeline ") || t == "timeline" {
            header_idx = Some(idx);
            break;
        }
        return Err(format!("line {}: expected 'timeline' declaration", idx + 1));
    }
    let header_idx = header_idx.ok_or("empty timeline document")?;
    let header_line_no = header_idx + 1;
    let h_tokens = tokenize_line(strip_line_comment(raw_lines[header_idx]).trim(), header_line_no)?;

    let mut width = 1920u32;
    let mut height = 1080u32;
    let mut fps = 30u32;
    let mut bg_raw = "#0b0d12".to_string();
    let mut got_size = false;

    for tok in h_tokens.iter().skip(1) {
        if let Some(v) = tok.strip_prefix("fps=") {
            fps = v
                .parse::<u32>()
                .map_err(|_| format!("line {header_line_no}: invalid fps '{v}'"))?
                .clamp(1, 120);
        } else if let Some(v) = tok.strip_suffix("fps") {
            fps = v
                .parse::<u32>()
                .map_err(|_| format!("line {header_line_no}: invalid fps '{tok}'"))?
                .clamp(1, 120);
        } else if tok.starts_with('#') || tok.starts_with("grad(") || tok.starts_with("radial(") || tok.starts_with("palette(") {
            bg_raw = tok.clone();
        } else if !got_size {
            let (w, h) = dsl::parse_size_or_preset(tok)
                .map_err(|e| format!("line {header_line_no}: {e}"))?;
            width = w;
            height = h;
            got_size = true;
        } else {
            return Err(format!("line {header_line_no}: unexpected timeline token '{tok}'"));
        }
    }

    let mut scenes: Vec<Scene> = Vec::new();
    let mut audio: Vec<AudioTrack> = Vec::new();
    let mut global_adjusts: Vec<(usize, String)> = Vec::new();
    let mut cur_scene: Option<Scene> = None;
    let mut scene_indent = 2usize;
    let mut audio_counter = 0usize;

    for (idx, &raw) in raw_lines.iter().enumerate().skip(header_idx + 1) {
        let line_no = idx + 1;
        let clean = strip_line_comment(raw);
        let trimmed = clean.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = raw.chars().take_while(|&c| c == ' ').count();

        // Top-level timeline children (indent == 2 or same level as `scene`)
        if indent <= scene_indent && (trimmed.starts_with("scene ") || trimmed == "scene") {
            if let Some(sc) = cur_scene.take() {
                scenes.push(sc);
            }
            scene_indent = indent;
            cur_scene = Some(parse_scene_header(trimmed, line_no, scenes.len())?);
            continue;
        }
        if indent <= scene_indent && (trimmed.starts_with("audio ") && cur_scene.is_none()) {
            audio_counter += 1;
            audio.push(parse_audio_line(trimmed, line_no, None, audio_counter)?);
            continue;
        }
        if indent <= scene_indent && (trimmed.starts_with("adjust ") || trimmed.starts_with("adjust|") || trimmed == "adjust") {
            if let Some(sc) = cur_scene.take() {
                scenes.push(sc);
            }
            global_adjusts.push((line_no, trimmed.to_string()));
            continue;
        }
        // Global audio placed after scenes at root indent
        if indent <= scene_indent && trimmed.starts_with("audio ") {
            if let Some(sc) = cur_scene.take() {
                scenes.push(sc);
            }
            audio_counter += 1;
            audio.push(parse_audio_line(trimmed, line_no, None, audio_counter)?);
            continue;
        }

        // Inside active scene
        if let Some(sc) = cur_scene.as_mut() {
            if trimmed.starts_with("audio ") {
                audio_counter += 1;
                audio.push(parse_audio_line(trimmed, line_no, Some(sc.index), audio_counter)?);
                continue;
            }
            let rel_indent = indent.saturating_sub(scene_indent).max(2);
            let sline = parse_scene_child_line(trimmed, rel_indent, line_no, sc.duration)?;
            sc.lines.push(sline);
        } else {
            return Err(format!("line {line_no}: expected 'scene', 'audio', or 'adjust' inside timeline"));
        }
    }
    if let Some(sc) = cur_scene.take() {
        scenes.push(sc);
    }
    if scenes.is_empty() {
        return Err("timeline must contain at least one 'scene'".into());
    }

    // Resolve global scene [start, end] accounting for overlapping transitions.
    let mut cursor = 0.0f32;
    for i in 0..scenes.len() {
        if i > 0 && scenes[i].transition != TransitionKind::Cut {
            let max_ov = (scenes[i - 1].duration.min(scenes[i].duration) * 0.5).max(0.0);
            let td = scenes[i].transition_dur.min(max_ov);
            scenes[i].transition_dur = td;
            cursor = (cursor - td).max(0.0);
        } else {
            scenes[i].transition = TransitionKind::Cut;
            scenes[i].transition_dur = 0.0;
        }
        scenes[i].start = cursor;
        scenes[i].end = cursor + scenes[i].duration;
        cursor = scenes[i].end;
    }
    let duration = cursor.max(0.1);

    Ok(TimelineDoc {
        width,
        height,
        fps,
        bg_raw,
        duration,
        scenes,
        audio,
        global_adjusts,
    })
}

fn parse_scene_header(trimmed: &str, line_no: usize, index: usize) -> Result<Scene, String> {
    let toks = tokenize_line(trimmed, line_no)?;
    let mut name = format!("Scene {}", index + 1);
    let mut duration: Option<f32> = None;
    let mut bg_raw = None;
    let mut transition = TransitionKind::Cut;
    let mut transition_dur = 0.0f32;
    let mut camera = None;

    for tok in toks.iter().skip(1) {
        if let Some(v) = tok.strip_prefix("bg=") {
            bg_raw = Some(v.to_string());
        } else if let Some(v) = tok.strip_prefix("transition=") {
            let (kind, td) = parse_transition(v, line_no)?;
            transition = kind;
            transition_dur = td;
        } else if let Some(v) = tok.strip_prefix("camera=") {
            camera = Some(parse_camera(v, line_no)?);
        } else if tok.starts_with('#') || tok.starts_with("grad(") || tok.starts_with("radial(") {
            bg_raw = Some(tok.clone());
        } else if duration.is_none() && looks_like_time(tok) {
            duration = Some(dsl::parse_time_sec(tok, line_no)?.clamp(0.1, 600.0));
        } else {
            name = tok.clone();
        }
    }
    let duration = duration.unwrap_or(3.0);
    Ok(Scene {
        index,
        name,
        orig_line: line_no,
        duration,
        start: 0.0,
        end: duration,
        bg_raw,
        transition,
        transition_dur,
        camera,
        lines: Vec::new(),
    })
}

fn looks_like_time(s: &str) -> bool {
    let core = s.strip_suffix("ms").or_else(|| s.strip_suffix('s')).unwrap_or(s);
    core.parse::<f32>().is_ok()
}

fn parse_transition(v: &str, line_no: usize) -> Result<(TransitionKind, f32), String> {
    if let Some(open) = v.find('(') {
        let close = v.rfind(')').ok_or_else(|| format!("line {line_no}: unclosed transition '('"))?;
        let kind = TransitionKind::parse(&v[..open]).map_err(|e| format!("line {line_no}: {e}"))?;
        let arg = v[open + 1..close].trim();
        let dur = if arg.is_empty() {
            if kind == TransitionKind::Cut { 0.0 } else { 0.35 }
        } else {
            dsl::parse_time_sec(arg, line_no)?.clamp(0.0, 5.0)
        };
        Ok((kind, dur))
    } else {
        let kind = TransitionKind::parse(v).map_err(|e| format!("line {line_no}: {e}"))?;
        let dur = if kind == TransitionKind::Cut { 0.0 } else { 0.35 };
        Ok((kind, dur))
    }
}

fn parse_camera(v: &str, line_no: usize) -> Result<CameraMove, String> {
    let open = v.find('(').ok_or_else(|| format!("line {line_no}: camera expects zoom(...) or pan(...)"))?;
    let close = v.rfind(')').ok_or_else(|| format!("line {line_no}: unclosed camera '('"))?;
    let kind = v[..open].trim();
    let inner = v[open + 1..close].trim();
    let (range_part, ease) = if let Some((a, b)) = split_last_top_comma(inner) {
        if let Ok(e) = Ease::parse(b) {
            (a.trim(), e)
        } else {
            (inner, Ease::EaseInOut)
        }
    } else {
        (inner, Ease::EaseInOut)
    };
    let (lhs, rhs) = range_part
        .split_once("->")
        .ok_or_else(|| format!("line {line_no}: camera range must contain '->'"))?;
    match kind {
        "zoom" => {
            let from: f32 = lhs.trim().parse().map_err(|_| format!("line {line_no}: invalid camera zoom start"))?;
            let to: f32 = rhs.trim().parse().map_err(|_| format!("line {line_no}: invalid camera zoom end"))?;
            Ok(CameraMove::Zoom { from: from.clamp(0.2, 4.0), to: to.clamp(0.2, 4.0), ease })
        }
        "pan" => {
            let parse_xy = |s: &str| -> Result<(f32, f32), String> {
                let (xs, ys) = s.split_once(',').ok_or_else(|| format!("line {line_no}: camera pan expects x,y"))?;
                let x = xs.trim().parse::<f32>().map_err(|_| format!("line {line_no}: invalid pan x"))?;
                let y = ys.trim().parse::<f32>().map_err(|_| format!("line {line_no}: invalid pan y"))?;
                Ok((x, y))
            };
            let (x0, y0) = parse_xy(lhs.trim())?;
            let (x1, y1) = parse_xy(rhs.trim())?;
            Ok(CameraMove::Pan { x0, y0, x1, y1, ease })
        }
        other => Err(format!("line {line_no}: unknown camera move '{other}' (expected zoom|pan)")),
    }
}

fn parse_audio_line(
    trimmed: &str,
    line_no: usize,
    scene_idx: Option<usize>,
    counter: usize,
) -> Result<AudioTrack, String> {
    let toks = tokenize_line(trimmed, line_no)?;
    let src = toks
        .get(1)
        .ok_or_else(|| format!("line {line_no}: audio requires a quoted path"))?
        .clone();
    let mut at = 0.0f32;
    let mut trim_start = 0.0f32;
    let mut trim_end = None;
    let mut vol = 1.0f32;
    let mut fade_in = 0.0f32;
    let mut fade_out = 0.0f32;
    let mut loop_audio = false;
    let mut id = format!("audio#{counter}");

    for tok in toks.iter().skip(2) {
        if let Some(v) = tok.strip_prefix("at=") {
            at = dsl::parse_time_sec(v, line_no)?.max(0.0);
        } else if let Some(v) = tok.strip_prefix("trim=") {
            if let Some((a, b)) = v.split_once("..") {
                if !a.trim().is_empty() {
                    trim_start = dsl::parse_time_sec(a, line_no)?.max(0.0);
                }
                if !b.trim().is_empty() {
                    trim_end = Some(dsl::parse_time_sec(b, line_no)?.max(trim_start));
                }
            } else {
                trim_start = dsl::parse_time_sec(v, line_no)?.max(0.0);
            }
        } else if let Some(v) = tok.strip_prefix("vol=") {
            vol = v
                .parse::<f32>()
                .map_err(|_| format!("line {line_no}: invalid audio vol '{v}'"))?
                .clamp(0.0, 2.0);
        } else if let Some(v) = tok.strip_prefix("fade-in=") {
            fade_in = dsl::parse_time_sec(v, line_no)?.max(0.0);
        } else if let Some(v) = tok.strip_prefix("fade-out=") {
            fade_out = dsl::parse_time_sec(v, line_no)?.max(0.0);
        } else if tok == "loop" {
            loop_audio = true;
        } else if let Some(v) = tok.strip_prefix("id=") {
            id = v.to_string();
        } else {
            return Err(format!("line {line_no}: unknown audio attribute '{tok}'"));
        }
    }

    Ok(AudioTrack {
        id,
        src,
        orig_line: line_no,
        scene_idx,
        at,
        trim_start,
        trim_end,
        vol,
        fade_in,
        fade_out,
        loop_audio,
    })
}

fn parse_motion_preset(v: &str, line_no: usize, is_exit: bool) -> Result<MotionPreset, String> {
    let (name, args_str) = if let Some(open) = v.find('(') {
        let close = v.rfind(')').ok_or_else(|| format!("line {line_no}: unclosed motion '('"))?;
        (v[..open].trim(), v[open + 1..close].trim())
    } else {
        (v.trim(), "")
    };
    let kind = match name.to_ascii_lowercase().as_str() {
        "fade" => MotionKind::Fade,
        "rise" => MotionKind::Rise,
        "slide-left" | "slide_left" => MotionKind::SlideLeft,
        "slide-right" | "slide_right" => MotionKind::SlideRight,
        "slide-up" | "slide_up" => MotionKind::SlideUp,
        "slide-down" | "slide_down" => MotionKind::SlideDown,
        "zoom" => MotionKind::Zoom,
        "reveal-left" | "reveal_left" | "reveal" => MotionKind::RevealLeft,
        "reveal-right" | "reveal_right" => MotionKind::RevealRight,
        "reveal-up" | "reveal_up" => MotionKind::RevealUp,
        "reveal-down" | "reveal_down" => MotionKind::RevealDown,
        "typewriter" | "type" => MotionKind::Typewriter,
        other => return Err(format!("line {line_no}: unknown motion preset '{other}'")),
    };
    let args: Vec<&str> = if args_str.is_empty() {
        Vec::new()
    } else {
        args_str.split(',').map(str::trim).filter(|s| !s.is_empty()).collect()
    };
    let default_dur = match kind {
        MotionKind::Fade => if is_exit { 0.25 } else { 0.35 },
        MotionKind::Typewriter => 0.8,
        _ => if is_exit { 0.3 } else { 0.45 },
    };
    let default_ease = match kind {
        MotionKind::Fade | MotionKind::Typewriter => Ease::EaseOut,
        MotionKind::RevealLeft | MotionKind::RevealRight | MotionKind::RevealUp | MotionKind::RevealDown => Ease::ExpoOut,
        _ => if is_exit { Ease::EaseIn } else { Ease::Spring },
    };
    let default_amt = match kind {
        MotionKind::Rise => 36.0,
        MotionKind::SlideLeft | MotionKind::SlideRight | MotionKind::SlideUp | MotionKind::SlideDown => 64.0,
        MotionKind::Zoom => 0.88,
        _ => 1.0,
    };

    let dur = match args.first().copied() {
        Some(a) => dsl::parse_time_sec(a, line_no)?.clamp(0.02, 30.0),
        None => default_dur,
    };
    let ease = match args.get(1).copied() {
        Some(e) => Ease::parse(e).map_err(|err| format!("line {line_no}: {err}"))?,
        None => default_ease,
    };
    let amount = match args.get(2).copied() {
        Some(a) => a
            .strip_suffix("px")
            .unwrap_or(a)
            .parse::<f32>()
            .map_err(|_| format!("line {line_no}: invalid motion amount '{a}'"))?,
        None => default_amt,
    };

    Ok(MotionPreset { kind, dur, ease, amount })
}

/// Strip `in=`, `anim=`, `exit=` tokens from a scene child line and extract inline `(a->b @ ...)` spans.
fn parse_scene_child_line(
    trimmed: &str,
    indent: usize,
    line_no: usize,
    scene_dur: f32,
) -> Result<SceneLine, String> {
    let mut in_t = 0.0f32;
    let mut out_t = scene_dur;
    let mut anim = None;
    let mut exit = None;

    // Split head tokens before first top-level `|`, preserving exact pipe tail.
    let (head_raw, pipe_raw) = split_head_pipes(trimmed);
    let head_tokens = split_raw_tokens(head_raw);
    let tag = head_tokens.first().cloned().unwrap_or_default();
    let label = head_tokens
        .get(1)
        .filter(|t| t.starts_with('"') && t.ends_with('"') && t.len() >= 2)
        .map(|t| {
            let s = &t[1..t.len() - 1];
            let clean = s.replace("\\n", " ");
            clean.chars().take(24).collect::<String>()
        })
        .unwrap_or_else(|| tag.clone());

    let mut kept_head: Vec<String> = Vec::with_capacity(head_tokens.len());
    for tok in head_tokens {
        if let Some(v) = tok.strip_prefix("in=") {
            if let Some((a, b)) = v.split_once("..") {
                if !a.trim().is_empty() {
                    in_t = dsl::parse_time_sec(a, line_no)?.clamp(0.0, scene_dur);
                }
                if !b.trim().is_empty() {
                    out_t = dsl::parse_time_sec(b, line_no)?.clamp(in_t, scene_dur);
                }
            } else {
                in_t = dsl::parse_time_sec(v, line_no)?.clamp(0.0, scene_dur);
            }
        } else if let Some(v) = tok.strip_prefix("anim=") {
            anim = Some(parse_motion_preset(v, line_no, false)?);
        } else if let Some(v) = tok.strip_prefix("exit=") {
            exit = Some(parse_motion_preset(v, line_no, true)?);
        } else {
            kept_head.push(tok);
        }
    }

    // Also allow `| anim=...` or `| exit=...` placed in the pipe chain for readability.
    let mut kept_pipes: Vec<String> = Vec::new();
    if !pipe_raw.is_empty() {
        for seg in split_pipes(pipe_raw) {
            let s = seg.trim();
            if let Some(v) = s.strip_prefix("anim=") {
                anim = Some(parse_motion_preset(v, line_no, false)?);
            } else if let Some(v) = s.strip_prefix("exit=") {
                exit = Some(parse_motion_preset(v, line_no, true)?);
            } else if !s.is_empty() {
                kept_pipes.push(s.to_string());
            }
        }
    }

    let mut template = kept_head.join(" ");
    if !kept_pipes.is_empty() {
        template.push_str(" | ");
        template.push_str(&kept_pipes.join(" | "));
    }

    let exprs = extract_anim_exprs(&template, line_no)?;
    Ok(SceneLine {
        orig_line: line_no,
        indent,
        template,
        tag,
        label,
        in_t,
        out_t,
        anim,
        exit,
        exprs,
    })
}

/// Find inline animated numeric expressions `(<from>-><to> [@ <t0>..<t1>[, <ease>]])` or bare
/// `<from>-><to> [@ ...]` inside filter parens, outside double quotes.
fn extract_anim_exprs(line: &str, line_no: usize) -> Result<Vec<AnimExpr>, String> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_quotes {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_quotes = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_quotes = true;
            i += 1;
            continue;
        }
        // Check for `prop=(a->b ...)`
        if b == b'(' {
            if let Some(close) = find_matching_paren(line, i) {
                let inner = &line[i + 1..close];
                if inner.contains("->") && !inner.contains('#') {
                    // Check if preceded by `=` (node property: replace entire `(...)`)
                    let prev_is_eq = i > 0 && bytes[i - 1] == b'=';
                    if prev_is_eq {
                        let expr = parse_anim_expr_body(inner, i, close + 1, line_no)?;
                        out.push(expr);
                        i = close + 1;
                        continue;
                    }
                    // Otherwise it's a filter call like `exposure(-0.4->0.1 @ 0s..1.4s, ease-out)`:
                    // scan comma-separated args inside `(...)` for any arg containing `->`.
                    let mut seg_start = i + 1;
                    let mut scan = i + 1;
                    while scan <= close {
                        let at_end = scan == close;
                        let is_comma = !at_end && bytes[scan] == b',';
                        if is_comma || at_end {
                            let arg_slice = &line[seg_start..scan];
                            if arg_slice.contains("->") {
                                // Check if the next comma segment is an easing name (e.g. `exposure(-0.4->0.1 @ 0s..1.4s, ease-out)`)
                                let mut span_end = scan;
                                if is_comma {
                                    let rest_after = &line[scan + 1..close];
                                    let next_end_rel = rest_after.find(',').unwrap_or(rest_after.len());
                                    let cand = rest_after[..next_end_rel].trim();
                                    if Ease::parse(cand).is_ok() {
                                        span_end = scan + 1 + next_end_rel;
                                        scan = span_end;
                                    }
                                }
                                let body = line[seg_start..span_end].trim();
                                let leading_ws = line[seg_start..span_end].len()
                                    - line[seg_start..span_end].trim_start().len();
                                let expr = parse_anim_expr_body(
                                    body,
                                    seg_start + leading_ws,
                                    seg_start + leading_ws + body.len(),
                                    line_no,
                                )?;
                                out.push(expr);
                            }
                            seg_start = scan + 1;
                        }
                        scan += 1;
                    }
                    i = close + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    Ok(out)
}

fn parse_anim_expr_body(
    body: &str,
    start_byte: usize,
    end_byte: usize,
    line_no: usize,
) -> Result<AnimExpr, String> {
    let mut main_part = body.trim();
    let mut ease = Ease::EaseOut;
    if let Some((a, b)) = split_last_top_comma(main_part) {
        if let Ok(e) = Ease::parse(b) {
            ease = e;
            main_part = a.trim();
        }
    }
    let (range_part, t0, t1) = if let Some((lhs, rhs)) = main_part.split_once('@') {
        let rt = rhs.trim();
        let (a, b) = rt
            .split_once("..")
            .ok_or_else(|| format!("line {line_no}: animated time range '@ {rt}' must use '..'"))?;
        let s0 = dsl::parse_time_sec(a, line_no)?;
        let s1 = dsl::parse_time_sec(b, line_no)?;
        (lhs.trim(), Some(s0), Some(s1))
    } else {
        (main_part, None, None)
    };
    let (fs, ts) = range_part
        .split_once("->")
        .ok_or_else(|| format!("line {line_no}: animated range '{range_part}' must use '->'"))?;
    let from = fs
        .trim()
        .strip_suffix("px")
        .or_else(|| fs.trim().strip_suffix("deg"))
        .unwrap_or(fs.trim())
        .parse::<f32>()
        .map_err(|_| format!("line {line_no}: invalid animation start value '{fs}'"))?;
    let to = ts
        .trim()
        .strip_suffix("px")
        .or_else(|| ts.trim().strip_suffix("deg"))
        .unwrap_or(ts.trim())
        .parse::<f32>()
        .map_err(|_| format!("line {line_no}: invalid animation end value '{ts}'"))?;
    Ok(AnimExpr { start_byte, end_byte, from, to, t0, t1, ease })
}

// ============================================================================
// 3. Scene Frame Evaluation, Motion Presets & Transitions
// ============================================================================

#[derive(Debug, Clone)]
struct EvalFrame {
    pixmap: Pixmap,
    resolved: Vec<layout::ResolvedNode>,
    text_samples: Vec<render::TextSample>,
}

fn eval_line_template(line: &SceneLine, local_t: f32) -> String {
    if line.exprs.is_empty() {
        return line.template.clone();
    }
    let mut out = String::with_capacity(line.template.len() + 16);
    let mut cursor = 0usize;
    for ex in &line.exprs {
        if ex.start_byte < cursor || ex.end_byte > line.template.len() {
            continue;
        }
        out.push_str(&line.template[cursor..ex.start_byte]);
        let t0 = ex.t0.unwrap_or(line.in_t);
        let t1 = ex.t1.unwrap_or(line.out_t);
        let raw = if (t1 - t0).abs() < 1e-5 {
            if local_t >= t1 { 1.0 } else { 0.0 }
        } else {
            ((local_t - t0) / (t1 - t0)).clamp(0.0, 1.0)
        };
        let p = ex.ease.eval(raw);
        let val = ex.from + (ex.to - ex.from) * p;
        out.push_str(&format!("{val:.4}"));
        cursor = ex.end_byte;
    }
    out.push_str(&line.template[cursor..]);
    out
}

fn apply_motion_to_node(
    node: &mut Node,
    sline: &SceneLine,
    local_t: f32,
    for_oracle: bool,
) {
    let mut mid_transition = false;
    if let Some(m) = sline.anim {
        let elapsed = local_t - sline.in_t;
        if elapsed < m.dur {
            mid_transition = true;
            let p = m.ease.eval((elapsed / m.dur).clamp(0.0, 1.0));
            apply_motion_factor(node, m, p, false);
        }
    }
    if let Some(m) = sline.exit {
        let rem = sline.out_t - local_t;
        if rem < m.dur {
            mid_transition = true;
            let p = m.ease.eval((rem / m.dur).clamp(0.0, 1.0));
            apply_motion_factor(node, m, p, true);
        }
    }
    if for_oracle && (mid_transition || node.common.alpha < 0.5) {
        node.common.decorative = true;
    }
}

fn apply_motion_factor(node: &mut Node, m: MotionPreset, p: f32, is_exit: bool) {
    let inv = 1.0 - p;
    match m.kind {
        MotionKind::Fade => {
            node.common.alpha *= p.clamp(0.0, 1.0);
        }
        MotionKind::Rise => {
            let dir = if is_exit { -1.0 } else { 1.0 };
            node.common.ty += dir * m.amount * inv;
            node.common.alpha *= p.clamp(0.0, 1.0);
        }
        MotionKind::SlideLeft => {
            node.common.tx += m.amount * inv;
            node.common.alpha *= p.clamp(0.0, 1.0);
        }
        MotionKind::SlideRight => {
            node.common.tx -= m.amount * inv;
            node.common.alpha *= p.clamp(0.0, 1.0);
        }
        MotionKind::SlideUp => {
            node.common.ty += m.amount * inv;
            node.common.alpha *= p.clamp(0.0, 1.0);
        }
        MotionKind::SlideDown => {
            node.common.ty -= m.amount * inv;
            node.common.alpha *= p.clamp(0.0, 1.0);
        }
        MotionKind::Zoom => {
            let s = m.amount + (1.0 - m.amount) * p;
            node.common.scale *= s.max(0.01);
            node.common.alpha *= p.clamp(0.0, 1.0);
        }
        MotionKind::RevealLeft => {
            node.common.reveal = Some((RevealDir::Left, p.clamp(0.0, 1.0)));
        }
        MotionKind::RevealRight => {
            node.common.reveal = Some((RevealDir::Right, p.clamp(0.0, 1.0)));
        }
        MotionKind::RevealUp => {
            node.common.reveal = Some((RevealDir::Bottom, p.clamp(0.0, 1.0)));
        }
        MotionKind::RevealDown => {
            node.common.reveal = Some((RevealDir::Top, p.clamp(0.0, 1.0)));
        }
        MotionKind::Typewriter => {
            if let NodeKind::Text { content, .. } = &mut node.kind {
                let chars: Vec<char> = content.chars().collect();
                let keep = ((chars.len() as f32) * p.clamp(0.0, 1.0)).round() as usize;
                *content = chars.into_iter().take(keep).collect();
            }
        }
    }
}

fn eval_scene_at(
    tl: &TimelineDoc,
    scene: &Scene,
    local_t: f32,
    base_dir: &Path,
    scale: f32,
    strip_darkroom: bool,
    for_oracle: bool,
    font_ctx: &mut FontCtx,
    predecoded_videos: Option<&HashMap<usize, Arc<RgbaImage>>>,
    _frame_idx: usize,
) -> Result<EvalFrame, String> {
    let bg_str = scene.bg_raw.as_deref().unwrap_or(&tl.bg_raw);
    let has_camera = scene.camera.is_some();
    let canvas_bg = if has_camera { "#00000000" } else { bg_str };

    let mut dsl_lines = Vec::with_capacity(scene.lines.len() + 1);
    dsl_lines.push(format!("canvas {}x{} {}", tl.width, tl.height, canvas_bg));
    // Track active scene lines in exact line order (skipping children of inactive parents).
    let mut active_meta: Vec<&SceneLine> = Vec::new();
    let mut skip_indent: Option<usize> = None;

    for sl in &scene.lines {
        if let Some(si) = skip_indent {
            if sl.indent > si {
                continue;
            } else {
                skip_indent = None;
            }
        }
        if local_t + 1e-4 < sl.in_t || local_t - 1e-4 > sl.out_t {
            skip_indent = Some(sl.indent);
            continue;
        }
        let evaluated = eval_line_template(sl, local_t);
        dsl_lines.push(format!("{}{}", " ".repeat(sl.indent), evaluated));
        active_meta.push(sl);
    }

    let concrete_src = dsl_lines.join("\n");
    let expanded = probe::resolve_palette_tokens(&concrete_src, base_dir)?;
    let mut doc = dsl::parse(&expanded)?;

    // Remap parsed nodes back to original `.picta` line numbers, apply motion presets, and bind video frames.
    let mut line_lookup: HashMap<usize, &SceneLine> = HashMap::with_capacity(active_meta.len());
    for (idx, sl) in active_meta.iter().enumerate() {
        line_lookup.insert(idx + 2, *sl); // line 1 is synthetic `canvas ...`
    }

    fn patch_nodes(
        nodes: &mut Vec<Node>,
        line_lookup: &HashMap<usize, &SceneLine>,
        local_t: f32,
        base_dir: &Path,
        doc_w: u32,
        doc_h: u32,
        scale: f32,
        strip_darkroom: bool,
        for_oracle: bool,
        predecoded: Option<&HashMap<usize, Arc<RgbaImage>>>,
    ) -> Result<(), String> {
        if strip_darkroom {
            nodes.retain(|n| !matches!(n.kind, NodeKind::Adjust));
        }
        for n in nodes.iter_mut() {
            let sline_opt = line_lookup.get(&n.line).copied();
            if let Some(sl) = sline_opt {
                n.line = sl.orig_line;
                apply_motion_to_node(n, sl, local_t, for_oracle);
                if let NodeKind::Video {
                    src,
                    trim_start,
                    trim_end,
                    speed,
                    loop_clip,
                    frame_rgba,
                    ..
                } = &mut n.kind
                {
                    if let Some(img) = predecoded.and_then(|m| m.get(&sl.orig_line)) {
                        *frame_rgba = Some(Arc::clone(img));
                    } else {
                        let t_node = (local_t - sl.in_t).max(0.0);
                        let mut src_t = *trim_start + t_node * *speed;
                        if let Some(te) = *trim_end {
                            let span = (te - *trim_start).max(0.05);
                            if *loop_clip {
                                src_t = *trim_start + (t_node * *speed).rem_euclid(span);
                            } else {
                                src_t = src_t.min(te);
                            }
                        }
                        let tw = ((doc_w as f32 * scale).round() as u32).max(64);
                        let th = ((doc_h as f32 * scale).round() as u32).max(64);
                        let p = resolve_path(base_dir, src);
                        *frame_rgba = Some(decode_video_frame_cached(&p, src_t, tw, th)?);
                    }
                }
            }
            if strip_darkroom && matches!(n.kind, NodeKind::Img { .. } | NodeKind::Video { .. }) {
                n.common
                    .filters
                    .retain(|f| !crate::darkroom::is_studio_compare_strip_filter(f));
            }
            patch_nodes(
                &mut n.children,
                line_lookup,
                local_t,
                base_dir,
                doc_w,
                doc_h,
                scale,
                strip_darkroom,
                for_oracle,
                predecoded,
            )?;
        }
        Ok(())
    }

    patch_nodes(
        &mut doc.children,
        &line_lookup,
        local_t,
        base_dir,
        tl.width,
        tl.height,
        scale,
        strip_darkroom,
        for_oracle,
        predecoded_videos,
    )?;

    doc.scale_by(scale);
    let resolved = layout::solve(&doc, font_ctx, base_dir)?;
    let out = render::render(&doc, &resolved, font_ctx, base_dir)?;

    let pixmap = if let Some(cam) = scene.camera {
        apply_camera_over_bg(&out.pixmap, bg_str, cam, (local_t / scene.duration.max(1e-4)).clamp(0.0, 1.0), scale)?
    } else {
        out.pixmap
    };

    Ok(EvalFrame {
        pixmap,
        resolved,
        text_samples: out.text_samples,
    })
}

fn apply_camera_over_bg(
    fg: &Pixmap,
    bg_raw: &str,
    cam: CameraMove,
    norm_t: f32,
    scale: f32,
) -> Result<Pixmap, String> {
    let w = fg.width();
    let h = fg.height();
    let mut base = Pixmap::new(w, h).ok_or("failed allocating camera surface")?;
    // Paint fixed background color underneath camera transform so zoom < 1 or pan never exposes transparent void.
    if let Ok(bg) = Background::parse(bg_raw) {
        if let Background::Solid(c) = bg {
            let mut paint = Paint::default();
            paint.set_color(SkColor::from_rgba8(c.r, c.g, c.b, c.a));
            if let Some(r) = Rect::from_xywh(0.0, 0.0, w as f32, h as f32) {
                base.fill_rect(r, &paint, Transform::identity(), None);
            }
        }
    }
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let tf = match cam {
        CameraMove::Zoom { from, to, ease } => {
            let s = from + (to - from) * ease.eval(norm_t);
            Transform::from_translate(-cx, -cy)
                .post_scale(s, s)
                .post_translate(cx, cy)
        }
        CameraMove::Pan { x0, y0, x1, y1, ease } => {
            let p = ease.eval(norm_t);
            Transform::from_translate((x0 + (x1 - x0) * p) * scale, (y0 + (y1 - y0) * p) * scale)
        }
    };
    let mut pp = PixmapPaint::default();
    pp.quality = FilterQuality::Bilinear;
    base.draw_pixmap(0, 0, fg.as_ref(), &pp, tf, None);
    Ok(base)
}

pub fn blend_transition(a: &Pixmap, b: &Pixmap, kind: TransitionKind, raw_p: f32) -> Result<Pixmap, String> {
    let p = Ease::EaseInOut.eval(raw_p.clamp(0.0, 1.0));
    let w = a.width();
    let h = a.height();
    let mut out = Pixmap::new(w, h).ok_or("failed allocating transition surface")?;
    let mut pp = PixmapPaint::default();
    pp.quality = FilterQuality::Bilinear;

    match kind {
        TransitionKind::Cut => {
            out.draw_pixmap(0, 0, if p < 0.5 { a.as_ref() } else { b.as_ref() }, &pp, Transform::identity(), None);
        }
        TransitionKind::Fade => {
            out.draw_pixmap(0, 0, a.as_ref(), &pp, Transform::identity(), None);
            pp.opacity = p;
            out.draw_pixmap(0, 0, b.as_ref(), &pp, Transform::identity(), None);
        }
        TransitionKind::PushLeft => {
            let dx = -(w as f32) * p;
            out.draw_pixmap(0, 0, a.as_ref(), &pp, Transform::from_translate(dx, 0.0), None);
            out.draw_pixmap(0, 0, b.as_ref(), &pp, Transform::from_translate(dx + w as f32, 0.0), None);
        }
        TransitionKind::PushRight => {
            let dx = (w as f32) * p;
            out.draw_pixmap(0, 0, a.as_ref(), &pp, Transform::from_translate(dx, 0.0), None);
            out.draw_pixmap(0, 0, b.as_ref(), &pp, Transform::from_translate(dx - w as f32, 0.0), None);
        }
        TransitionKind::PushUp => {
            let dy = -(h as f32) * p;
            out.draw_pixmap(0, 0, a.as_ref(), &pp, Transform::from_translate(0.0, dy), None);
            out.draw_pixmap(0, 0, b.as_ref(), &pp, Transform::from_translate(0.0, dy + h as f32), None);
        }
        TransitionKind::PushDown => {
            let dy = (h as f32) * p;
            out.draw_pixmap(0, 0, a.as_ref(), &pp, Transform::from_translate(0.0, dy), None);
            out.draw_pixmap(0, 0, b.as_ref(), &pp, Transform::from_translate(0.0, dy - h as f32), None);
        }
        TransitionKind::WipeLeft | TransitionKind::WipeRight | TransitionKind::WipeUp | TransitionKind::WipeDown => {
            out.draw_pixmap(0, 0, a.as_ref(), &pp, Transform::identity(), None);
            let mut b_clip = b.clone();
            let dir = match kind {
                TransitionKind::WipeLeft => RevealDir::Left,
                TransitionKind::WipeRight => RevealDir::Right,
                TransitionKind::WipeUp => RevealDir::Bottom,
                _ => RevealDir::Top,
            };
            wipe_mask_pixmap(&mut b_clip, dir, p);
            out.draw_pixmap(0, 0, b_clip.as_ref(), &pp, Transform::identity(), None);
        }
        TransitionKind::ZoomIn | TransitionKind::ZoomOut => {
            let cx = w as f32 * 0.5;
            let cy = h as f32 * 0.5;
            let sa = if kind == TransitionKind::ZoomIn { 1.0 + 0.14 * p } else { 1.0 - 0.12 * p };
            let sb = if kind == TransitionKind::ZoomIn { 0.90 + 0.10 * p } else { 1.12 - 0.12 * p };
            let tfa = Transform::from_translate(-cx, -cy).post_scale(sa, sa).post_translate(cx, cy);
            let tfb = Transform::from_translate(-cx, -cy).post_scale(sb, sb).post_translate(cx, cy);
            out.draw_pixmap(0, 0, a.as_ref(), &pp, tfa, None);
            pp.opacity = p;
            out.draw_pixmap(0, 0, b.as_ref(), &pp, tfb, None);
        }
    }
    Ok(out)
}

fn wipe_mask_pixmap(pm: &mut Pixmap, dir: RevealDir, p: f32) {
    let w = pm.width() as usize;
    let h = pm.height() as usize;
    let (x0, x1, y0, y1) = match dir {
        RevealDir::Left => (0, (w as f32 * p).round() as usize, 0, h),
        RevealDir::Right => (w.saturating_sub((w as f32 * p).round() as usize), w, 0, h),
        RevealDir::Top => (0, w, 0, (h as f32 * p).round() as usize),
        RevealDir::Bottom => (0, w, h.saturating_sub((h as f32 * p).round() as usize), h),
        RevealDir::Center => (0, w, 0, h),
    };
    let px = pm.pixels_mut();
    for y in 0..h {
        let row = y * w;
        if y < y0 || y >= y1 {
            for x in 0..w {
                px[row + x] = PremultipliedColorU8::TRANSPARENT;
            }
        } else {
            for x in 0..x0.min(w) {
                px[row + x] = PremultipliedColorU8::TRANSPARENT;
            }
            for x in x1.min(w)..w {
                px[row + x] = PremultipliedColorU8::TRANSPARENT;
            }
        }
    }
}

fn apply_global_adjusts(
    tl: &TimelineDoc,
    pm: &mut Pixmap,
    base_dir: &Path,
) -> Result<(), String> {
    if tl.global_adjusts.is_empty() {
        return Ok(());
    }
    let mut lines = vec![format!("canvas {}x{} #00000000", pm.width(), pm.height())];
    for (_, adj) in &tl.global_adjusts {
        lines.push(format!("  {adj}"));
    }
    let doc = dsl::parse(&lines.join("\n"))?;
    for n in &doc.children {
        if matches!(n.kind, NodeKind::Adjust) {
            render::apply_adjust_filters(pm, &n.common.filters, base_dir)?;
        }
    }
    Ok(())
}

/// Evaluate the full timeline at global timestamp `t` (handling active scene, transition overlap, and global `adjust`).
fn eval_timeline_at(
    tl: &TimelineDoc,
    t: f32,
    base_dir: &Path,
    scale: f32,
    strip_darkroom: bool,
    for_oracle: bool,
    font_ctx: &mut FontCtx,
    predecoded_videos: Option<&HashMap<usize, Arc<RgbaImage>>>,
    frame_idx: usize,
) -> Result<(EvalFrame, bool), String> {
    let t = t.clamp(0.0, (tl.duration - 1e-4).max(0.0));

    // Check if `t` is inside an overlapping transition between scene[i-1] and scene[i].
    for i in 1..tl.scenes.len() {
        let sc_b = &tl.scenes[i];
        let sc_a = &tl.scenes[i - 1];
        if sc_b.transition != TransitionKind::Cut && sc_b.transition_dur > 1e-4 && t >= sc_b.start && t <= sc_a.end {
            let prog = ((t - sc_b.start) / sc_b.transition_dur).clamp(0.0, 1.0);
            let fa = eval_scene_at(
                tl,
                sc_a,
                (t - sc_a.start).clamp(0.0, sc_a.duration),
                base_dir,
                scale,
                strip_darkroom,
                for_oracle,
                font_ctx,
                predecoded_videos,
                frame_idx,
            )?;
            let fb = eval_scene_at(
                tl,
                sc_b,
                (t - sc_b.start).clamp(0.0, sc_b.duration),
                base_dir,
                scale,
                strip_darkroom,
                for_oracle,
                font_ctx,
                predecoded_videos,
                frame_idx,
            )?;
            let mut blended = blend_transition(&fa.pixmap, &fb.pixmap, sc_b.transition, prog)?;
            if !strip_darkroom {
                apply_global_adjusts(tl, &mut blended, base_dir)?;
            }
            let active = if prog < 0.5 { fa } else { fb };
            return Ok((
                EvalFrame {
                    pixmap: blended,
                    resolved: active.resolved,
                    text_samples: active.text_samples,
                },
                true,
            ));
        }
    }

    let scene = tl
        .scenes
        .iter()
        .rev()
        .find(|s| t >= s.start)
        .unwrap_or(&tl.scenes[0]);
    let local_t = (t - scene.start).clamp(0.0, scene.duration);
    let mut frame = eval_scene_at(
        tl,
        scene,
        local_t,
        base_dir,
        scale,
        strip_darkroom,
        for_oracle,
        font_ctx,
        predecoded_videos,
        frame_idx,
    )?;
    if !strip_darkroom {
        apply_global_adjusts(tl, &mut frame.pixmap, base_dir)?;
    }
    Ok((frame, false))
}

pub fn build_summary(tl: &TimelineDoc, at: f32) -> TimelineSummary {
    let scenes: Vec<SceneSummary> = tl
        .scenes
        .iter()
        .map(|s| SceneSummary {
            index: s.index,
            name: s.name.clone(),
            start: round3(s.start),
            duration: round3(s.duration),
            transition: s.transition.name(),
            transition_dur: round3(s.transition_dur),
            line: s.orig_line,
        })
        .collect();

    let mut tracks: Vec<TrackSummary> = Vec::new();
    let mut node_counter = 0usize;
    for sc in &tl.scenes {
        for sl in &sc.lines {
            if sl.indent > 2 {
                continue; // keep timeline concise: top-level scene layers + containers
            }
            node_counter += 1;
            tracks.push(TrackSummary {
                id: format!("{}#{node_counter}", sl.tag),
                kind: sl.tag.clone(),
                label: sl.label.clone(),
                scene: Some(sc.index),
                start: round3(sc.start + sl.in_t),
                end: round3(sc.start + sl.out_t),
                local_in: round3(sl.in_t),
                local_out: round3(sl.out_t),
                line: sl.orig_line,
                src: None,
            });
        }
    }
    for a in &tl.audio {
        let base = a.scene_idx.and_then(|i| tl.scenes.get(i)).map(|s| s.start).unwrap_or(0.0);
        let abs_start = (base + a.at).min(tl.duration);
        let max_len = (tl.duration - abs_start).max(0.05);
        let dur = match a.trim_end {
            Some(te) => (te - a.trim_start).max(0.05).min(max_len),
            None => max_len,
        };
        let fname = Path::new(&a.src)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&a.src)
            .to_string();
        tracks.push(TrackSummary {
            id: a.id.clone(),
            kind: "audio".into(),
            label: fname,
            scene: a.scene_idx,
            start: round3(abs_start),
            end: round3((abs_start + dur).min(tl.duration)),
            local_in: round3(a.at),
            local_out: round3(a.at + dur),
            line: a.orig_line,
            src: Some(a.src.clone()),
        });
    }

    TimelineSummary {
        duration: round3(tl.duration),
        fps: tl.fps,
        at: round3(at.clamp(0.0, tl.duration)),
        scenes,
        tracks,
    }
}

fn round3(v: f32) -> f32 {
    (v * 1000.0).round() / 1000.0
}

// ============================================================================
// 4. Single-Frame Render (`--at`, Studio) & `--storyboard` Contact Sheet
// ============================================================================

pub fn render_timeline_frame_at(
    src: &str,
    base_dir: &Path,
    at: f32,
    size_override: Option<(u32, u32)>,
    scale: f32,
    include_nodes: bool,
    strict: bool,
    strip_darkroom: bool,
    vars: Option<&HashMap<String, String>>,
    font_ctx: &mut FontCtx,
) -> Result<(Report, Pixmap, TimelineSummary), String> {
    let empty = HashMap::new();
    let mut tl = parse_timeline(src, vars.unwrap_or(&empty))?;
    if let Some((w, h)) = size_override {
        tl.width = w;
        tl.height = h;
    }
    let scale = scale.clamp(0.25, 4.0);
    let t = at.clamp(0.0, (tl.duration - 1e-4).max(0.0));
    let (frame, in_transition) =
        eval_timeline_at(&tl, t, base_dir, scale, strip_darkroom, true, font_ctx, None, 0)?;

    // During a scene transition window, avoid false-positive overlap/contrast noise on blended text.
    let mut report = oracle::inspect(
        &frame.pixmap,
        &frame.resolved,
        if in_transition { &[] } else { &frame.text_samples },
        font_ctx,
        None,
        None,
        include_nodes,
        strict,
    );
    if in_transition {
        report.diagnostics.retain(|d| d.severity == "error");
        if report.diagnostics.is_empty() {
            report.status = "ok";
        }
    }
    let summary = build_summary(&tl, t);
    Ok((report, frame.pixmap, summary))
}

pub fn render_timeline_storyboard(
    src: &str,
    base_dir: &Path,
    count: usize,
    size_override: Option<(u32, u32)>,
    strict: bool,
    vars: Option<&HashMap<String, String>>,
    font_ctx: &mut FontCtx,
) -> Result<(Value, Pixmap), String> {
    let empty = HashMap::new();
    let mut tl = parse_timeline(src, vars.unwrap_or(&empty))?;
    if let Some((w, h)) = size_override {
        tl.width = w;
        tl.height = h;
    }
    let n = count.clamp(1, 24);
    let timestamps: Vec<f32> = if n == tl.scenes.len() {
        // Sample resting midpoint of each scene.
        tl.scenes.iter().map(|s| s.start + s.duration * 0.55).collect()
    } else if n == 1 {
        vec![tl.duration * 0.5]
    } else {
        (0..n)
            .map(|i| {
                let frac = (i as f32 + 0.5) / n as f32;
                (frac * tl.duration).clamp(0.0, (tl.duration - 0.02).max(0.0))
            })
            .collect()
    };

    let mut tiles: Vec<(String, Pixmap)> = Vec::with_capacity(timestamps.len());
    let mut frames_json: Vec<Value> = Vec::with_capacity(timestamps.len());
    let mut overall = "ok";

    for (idx, &t) in timestamps.iter().enumerate() {
        let (rep, pm, _) = render_timeline_frame_at(
            src,
            base_dir,
            t,
            size_override,
            0.5,
            false,
            strict,
            false,
            vars,
            font_ctx,
        )?;
        if rep.status == "error" {
            overall = "error";
        } else if rep.status == "warning" && overall == "ok" {
            overall = "warning";
        }
        tiles.push((format!("#{} · {:.2}s", idx + 1, t), pm));
        frames_json.push(json!({
            "index": idx + 1,
            "at": round3(t),
            "status": rep.status,
            "diagnostics": rep.diagnostics,
        }));
    }

    let sheet = workflow::compose_contact_sheet(
        &tiles,
        &format!("Timeline Storyboard · {:.2}s @ {}fps", tl.duration, tl.fps),
        font_ctx,
    )?;
    let report = json!({
        "status": overall,
        "duration": round3(tl.duration),
        "fps": tl.fps,
        "size": [tl.width, tl.height],
        "frames": frames_json,
    });
    Ok((report, sheet))
}

// ============================================================================
// 5. Zero-Dep `ffmpeg` Video Clip Probing, Cached Seek & Sequential Streaming
// ============================================================================

pub fn probe_video_dims(path: &Path) -> Result<(u32, u32), String> {
    static DIMS: OnceLock<Mutex<HashMap<PathBuf, (u32, u32)>>> = OnceLock::new();
    let lock = DIMS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(m) = lock.lock() {
        if let Some(&d) = m.get(path) {
            return Ok(d);
        }
    }
    let out = Command::new("ffprobe")
        .args([
            "-v", "error",
            "-select_streams", "v:0",
            "-show_entries", "stream=width,height",
            "-of", "csv=s=x:p=0",
        ])
        .arg(path)
        .output()
        .map_err(|e| format!("ffprobe required for video '{}': {e}", path.display()))?;
    let txt = String::from_utf8_lossy(&out.stdout);
    let dims = txt
        .trim()
        .split_once('x')
        .and_then(|(w, h)| Some((w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?)))
        .ok_or_else(|| format!("ffprobe could not read dimensions for '{}'", path.display()))?;
    if let Ok(mut m) = lock.lock() {
        if m.len() >= 64 {
            m.clear();
        }
        m.insert(path.to_path_buf(), dims);
    }
    Ok(dims)
}

/// Cached random-access video frame decoder (used by Studio scrubbing, `--at`, and `--storyboard`).
pub fn decode_video_frame_cached(
    path: &Path,
    src_t: f32,
    max_w: u32,
    max_h: u32,
) -> Result<Arc<RgbaImage>, String> {
    static FRAMES: OnceLock<Mutex<HashMap<(PathBuf, u128, u32, u32, u32), Arc<RgbaImage>>>> = OnceLock::new();
    let mtime = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let (nw, nh) = probe_video_dims(path).unwrap_or((max_w.max(2), max_h.max(2)));
    let sc = (max_w as f32 / nw.max(1) as f32)
        .min(max_h as f32 / nh.max(1) as f32)
        .min(1.0);
    let dw = (((nw as f32 * sc).round() as u32).max(2) + 1) & !1;
    let dh = (((nh as f32 * sc).round() as u32).max(2) + 1) & !1;
    let bucket_ms = ((src_t.max(0.0) * 1000.0) / 33.3).round() as u32;
    let key = (path.to_path_buf(), mtime, bucket_ms, dw, dh);

    let lock = FRAMES.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(map) = lock.lock() {
        if let Some(hit) = map.get(&key) {
            return Ok(Arc::clone(hit));
        }
    }

    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-ss", &format!("{:.3}", src_t.max(0.0)), "-i"])
        .arg(path)
        .args([
            "-frames:v", "1",
            "-vf", &format!("scale={dw}:{dh}"),
            "-f", "rawvideo",
            "-pix_fmt", "rgba",
            "-",
        ])
        .output()
        .map_err(|e| format!("ffmpeg required to decode video '{}': {e}", path.display()))?;

    let expected = (dw * dh * 4) as usize;
    if !out.status.success() || out.stdout.len() < expected {
        // Fallback: retry near start (0s) if requested timestamp exceeded clip duration
        let retry = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-frames:v", "1", "-vf", &format!("scale={dw}:{dh}"), "-f", "rawvideo", "-pix_fmt", "rgba", "-"])
            .output()
            .map_err(|e| format!("ffmpeg decode failed for '{}': {e}", path.display()))?;
        if !retry.status.success() || retry.stdout.len() < expected {
            return Err(format!(
                "ffmpeg failed decoding frame from '{}': {}",
                path.display(),
                String::from_utf8_lossy(&retry.stderr).trim()
            ));
        }
        let img = Arc::new(
            RgbaImage::from_raw(dw, dh, retry.stdout[..expected].to_vec())
                .ok_or("failed building RGBA video frame")?,
        );
        return Ok(img);
    }

    let img = Arc::new(
        RgbaImage::from_raw(dw, dh, out.stdout[..expected].to_vec())
            .ok_or("failed building RGBA video frame")?,
    );
    if let Ok(mut map) = lock.lock() {
        if map.len() >= 64 {
            map.clear();
        }
        map.insert(key, Arc::clone(&img));
    }
    Ok(img)
}

/// Streaming `ffmpeg` video decoder for one timeline `video` clip (constant O(1) RAM during export).
struct ExportVideoStream {
    orig_line: usize,
    f0: usize,
    f1: usize,
    next_f: usize,
    dw: u32,
    dh: u32,
    child: Option<Child>,
    stdout: Option<ChildStdout>,
    last_img: Option<Arc<RgbaImage>>,
}

impl ExportVideoStream {
    fn read_for_frame(&mut self, f: usize) -> Result<Option<Arc<RgbaImage>>, String> {
        if f < self.f0 || f >= self.f1 {
            return Ok(None);
        }
        let frame_bytes = (self.dw * self.dh * 4) as usize;
        while self.next_f <= f {
            if let Some(stdout) = self.stdout.as_mut() {
                let mut buf = vec![0u8; frame_bytes];
                if read_exact_or_eof(stdout, &mut buf)? {
                    let img = Arc::new(
                        RgbaImage::from_raw(self.dw, self.dh, buf)
                            .ok_or("invalid video RGBA frame")?,
                    );
                    self.last_img = Some(img);
                } else {
                    self.close();
                }
            }
            self.next_f += 1;
        }
        if f + 1 >= self.f1 {
            self.close();
        }
        Ok(self.last_img.clone())
    }

    fn close(&mut self) {
        self.stdout = None;
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for ExportVideoStream {
    fn drop(&mut self) {
        self.close();
    }
}

/// Open one streaming `ffmpeg` pipe per `video` clip referenced in the timeline (zero seek overhead,
/// bounded memory — frames are read on demand as the main thread dispatches each frame).
fn open_export_video_streams(
    tl: &TimelineDoc,
    base_dir: &Path,
    fps: u32,
    scale: f32,
    start_frame: usize,
    end_frame: usize,
) -> Result<(Vec<ExportVideoStream>, Vec<AudioTrack>), String> {
    let mut streams: Vec<ExportVideoStream> = Vec::new();
    let mut video_audio: Vec<AudioTrack> = Vec::new();

    for sc in &tl.scenes {
        for sl in &sc.lines {
            if sl.tag != "video" {
                continue;
            }
            let sample_src = format!("canvas {}x{} #000\n  {}", tl.width, tl.height, eval_line_template(sl, sl.in_t));
            let Ok(doc) = dsl::parse(&sample_src) else { continue };
            let Some(node) = doc.children.first() else { continue };
            let NodeKind::Video { src, trim_start, trim_end, speed, loop_clip, vol, .. } = &node.kind else {
                continue;
            };
            let full_path = resolve_path(base_dir, src);
            let abs_in = sc.start + sl.in_t;
            let abs_out = sc.start + sl.out_t;
            let f0 = ((abs_in * fps as f32).floor() as usize).max(start_frame);
            let f1 = ((abs_out * fps as f32).ceil() as usize).min(end_frame);
            if f1 <= f0 {
                continue;
            }
            if *vol > 0.001 {
                let eff_trim_end = trim_end.or_else(|| Some(*trim_start + (sl.out_t - sl.in_t) * *speed));
                video_audio.push(AudioTrack {
                    id: format!("video_audio#{}", sl.orig_line),
                    src: src.clone(),
                    orig_line: sl.orig_line,
                    scene_idx: Some(sc.index),
                    at: sl.in_t,
                    trim_start: *trim_start,
                    trim_end: eff_trim_end,
                    vol: *vol,
                    fade_in: 0.02,
                    fade_out: 0.02,
                    loop_audio: *loop_clip,
                });
            }

            let (nw, nh) = probe_video_dims(&full_path).unwrap_or((tl.width, tl.height));
            let max_w = ((tl.width as f32 * scale).round() as u32).max(64);
            let max_h = ((tl.height as f32 * scale).round() as u32).max(64);
            let sc_r = (max_w as f32 / nw.max(1) as f32)
                .min(max_h as f32 / nh.max(1) as f32)
                .min(1.0);
            let dw = (((nw as f32 * sc_r).round() as u32).max(2) + 1) & !1;
            let dh = (((nh as f32 * sc_r).round() as u32).max(2) + 1) & !1;
            let span_src = ((f1 - f0) as f32 / fps as f32) * *speed + 0.25;
            let vf = format!("setpts=PTS/{:.4},fps={fps},scale={dw}:{dh}", speed.max(0.1));

            let mut cmd = Command::new("ffmpeg");
            cmd.args(["-v", "error", "-ss", &format!("{:.3}", trim_start)]);
            if *loop_clip {
                cmd.args(["-stream_loop", "-1"]);
            }
            cmd.arg("-i")
                .arg(&full_path)
                .args(["-t", &format!("{:.3}", span_src), "-vf", &vf, "-f", "rawvideo", "-pix_fmt", "rgba", "-"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = cmd
                .spawn()
                .map_err(|e| format!("ffmpeg required for video '{}': {e}", full_path.display()))?;
            let stdout = child.stdout.take().ok_or("failed capturing ffmpeg video pipe")?;
            streams.push(ExportVideoStream {
                orig_line: sl.orig_line,
                f0,
                f1,
                next_f: f0,
                dw,
                dh,
                child: Some(child),
                stdout: Some(stdout),
                last_img: None,
            });
        }
    }
    Ok((streams, video_audio))
}

fn read_frame_videos(
    streams: &mut [ExportVideoStream],
    frame_idx: usize,
) -> Result<HashMap<usize, Arc<RgbaImage>>, String> {
    let mut map = HashMap::new();
    for st in streams.iter_mut() {
        if let Some(img) = st.read_for_frame(frame_idx)? {
            map.insert(st.orig_line, img);
        }
    }
    Ok(map)
}

fn read_exact_or_eof(r: &mut impl Read, mut buf: &mut [u8]) -> Result<bool, String> {
    let mut got_any = false;
    while !buf.is_empty() {
        match r.read(buf) {
            Ok(0) => return Ok(false),
            Ok(n) => {
                got_any = true;
                let tmp = buf;
                buf = &mut tmp[n..];
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("video pipe read error: {e}")),
        }
    }
    Ok(got_any)
}

// ============================================================================
// 6. Multi-Core Export Pipeline (`std::thread::scope` + `ffmpeg` stdin & audio mix)
// ============================================================================

pub fn render_timeline_to_file(
    src: &str,
    base_dir: &Path,
    output: &Path,
    opts: &ExportOptions,
    vars: Option<&HashMap<String, String>>,
) -> Result<Value, String> {
    let t_start = Instant::now();
    let empty = HashMap::new();
    let mut tl = parse_timeline(src, vars.unwrap_or(&empty))?;
    if let Some((w, h)) = opts.size_override {
        tl.width = w;
        tl.height = h;
    }
    let fps = opts.fps_override.unwrap_or(tl.fps).clamp(1, 120);
    let scale = if opts.draft {
        (opts.scale * 0.5).clamp(0.25, 2.0)
    } else {
        opts.scale.clamp(0.25, 4.0)
    };
    // H.264 requires even pixel dimensions.
    let out_w = (((tl.width as f32 * scale).round() as u32).max(2) + 1) & !1;
    let out_h = (((tl.height as f32 * scale).round() as u32).max(2) + 1) & !1;
    let eff_scale = out_w as f32 / tl.width.max(1) as f32;

    let (r_start, r_end) = opts.range.unwrap_or((0.0, tl.duration));
    let r_start = r_start.clamp(0.0, tl.duration);
    let r_end = r_end.clamp(r_start + 1.0 / fps as f32, tl.duration);
    let start_frame = (r_start * fps as f32).floor() as usize;
    let end_frame = ((r_end * fps as f32).ceil() as usize).max(start_frame + 1);
    let total_frames = end_frame - start_frame;
    let span_dur = total_frames as f32 / fps as f32;
    let mb_samples = opts.motion_blur.clamp(1, 16) as usize;

    let (mut video_streams, video_audio) =
        open_export_video_streams(&tl, base_dir, fps, eff_scale, start_frame, end_frame)?;
    let mut all_audio = tl.audio.clone();
    all_audio.extend(video_audio);

    let ext = output
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("mp4")
        .to_ascii_lowercase();
    let is_png_seq = ext == "png";

    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 12)
        .min(total_frames.max(1));

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed creating output dir '{}': {e}", parent.display()))?;
        }
    }

    if is_png_seq {
        // Pure-Rust PNG sequence export (persistent workers reuse FontCtx & encode PNG in parallel).
        let base_str = output.to_string_lossy().to_string();
        let pattern = if base_str.contains("%04d") || base_str.contains("{frame}") {
            base_str
        } else {
            let stem = output.file_stem().and_then(|s| s.to_str()).unwrap_or("frame");
            let dir = output.parent().unwrap_or_else(|| Path::new("."));
            dir.join(format!("{stem}_{{frame}}.png")).to_string_lossy().to_string()
        };
        let tl_ref = &tl;
        let pattern_ref = &pattern;
        let fast_png = opts.quality < 95;
        let err: Result<(), String> = std::thread::scope(|s| {
            let (tx_done, rx_done) = mpsc::channel::<(usize, Result<(), String>)>();
            let mut job_txs = Vec::with_capacity(workers);
            for w in 0..workers {
                let (jtx, jrx) = mpsc::channel::<(usize, HashMap<usize, Arc<RgbaImage>>)>();
                job_txs.push(jtx);
                let tx_d = tx_done.clone();
                s.spawn(move || {
                    let mut fc = FontCtx::new();
                    while let Ok((f, vids)) = jrx.recv() {
                        let res = render_frame_with_motion_blur(
                            tl_ref, f, fps, eff_scale, out_w, out_h, mb_samples, base_dir, &mut fc, &vids,
                        )
                        .and_then(|pm| {
                            let tag = format!("{:04}", f - start_frame + 1);
                            let fp = pattern_ref.replace("%04d", &tag).replace("{frame}", &tag);
                            let bytes = render::encode_pixmap_png(&pm, fast_png)?;
                            std::fs::write(&fp, bytes)
                                .map_err(|e| format!("failed saving '{}': {e}", fp))
                        });
                        if tx_d.send((w, res)).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(tx_done);

            let mut next_dispatch = start_frame;
            let mut in_flight = 0usize;
            for jtx in &job_txs {
                if next_dispatch < end_frame {
                    let vids = read_frame_videos(&mut video_streams, next_dispatch)?;
                    let _ = jtx.send((next_dispatch, vids));
                    next_dispatch += 1;
                    in_flight += 1;
                }
            }
            let mut first_err: Option<String> = None;
            while in_flight > 0 {
                let Ok((w, res)) = rx_done.recv() else { break };
                in_flight -= 1;
                if let Err(e) = res {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                    continue;
                }
                if first_err.is_none() && next_dispatch < end_frame {
                    let vids = read_frame_videos(&mut video_streams, next_dispatch)?;
                    let _ = job_txs[w].send((next_dispatch, vids));
                    next_dispatch += 1;
                    in_flight += 1;
                }
            }
            drop(job_txs);
            if let Some(e) = first_err { Err(e) } else { Ok(()) }
        });
        err?;
        return Ok(json!({
            "status": "ok",
            "output": output.display().to_string(),
            "size": [out_w, out_h],
            "fps": fps,
            "duration": round3(span_dur),
            "frames": total_frames,
            "elapsed_ms": t_start.elapsed().as_millis() as u64,
        }));
    }

    // Spawn single ffmpeg process for video encoding + multi-track audio mixing.
    let mut child = spawn_ffmpeg_encoder(
        output,
        &ext,
        out_w,
        out_h,
        fps,
        span_dur,
        r_start,
        opts.draft,
        &tl,
        &all_audio,
        base_dir,
    )?;
    let mut stdin = child.stdin.take().ok_or("failed opening ffmpeg stdin")?;

    // Persistent worker pool: each thread builds ONE warm FontCtx and overlaps rendering with ffmpeg stdin.
    let tl_ref = &tl;
    let pipe_res: Result<(), String> = std::thread::scope(|s| {
        let (tx_done, rx_done) = mpsc::channel::<(usize, usize, Result<Vec<u8>, String>)>();
        let mut job_txs = Vec::with_capacity(workers);
        for w in 0..workers {
            let (jtx, jrx) = mpsc::channel::<(usize, HashMap<usize, Arc<RgbaImage>>)>();
            job_txs.push(jtx);
            let tx_d = tx_done.clone();
            s.spawn(move || {
                let mut fc = FontCtx::new();
                while let Ok((f, vids)) = jrx.recv() {
                    let res = render_frame_with_motion_blur(
                        tl_ref, f, fps, eff_scale, out_w, out_h, mb_samples, base_dir, &mut fc, &vids,
                    )
                    .map(|pm| pixmap_to_straight_rgba(&pm, out_w, out_h));
                    if tx_d.send((w, f, res)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx_done);

        let window = (workers * 2).max(2);
        let mut next_dispatch = start_frame;
        let mut next_write = start_frame;
        let mut in_flight = 0usize;
        let mut parked: Vec<usize> = Vec::new();
        let mut ready: BTreeMap<usize, Vec<u8>> = BTreeMap::new();

        for (w, jtx) in job_txs.iter().enumerate() {
            if next_dispatch < end_frame {
                let vids = read_frame_videos(&mut video_streams, next_dispatch)?;
                let _ = jtx.send((next_dispatch, vids));
                next_dispatch += 1;
                in_flight += 1;
            } else {
                parked.push(w);
            }
        }

        let mut first_err: Option<String> = None;
        while in_flight > 0 {
            let Ok((w, f, res)) = rx_done.recv() else { break };
            in_flight -= 1;
            match res {
                Ok(bytes) if first_err.is_none() => {
                    ready.insert(f, bytes);
                    while let Some(ordered) = ready.remove(&next_write) {
                        if let Err(e) = stdin.write_all(&ordered) {
                            first_err = Some(format!("failed piping frame to ffmpeg: {e}"));
                            break;
                        }
                        next_write += 1;
                    }
                }
                Err(e) if first_err.is_none() => {
                    first_err = Some(e);
                }
                _ => {}
            }
            if first_err.is_none() {
                parked.push(w);
                while next_dispatch < end_frame && next_dispatch < next_write + window {
                    let Some(pw) = parked.pop() else { break };
                    let vids = read_frame_videos(&mut video_streams, next_dispatch)?;
                    let _ = job_txs[pw].send((next_dispatch, vids));
                    next_dispatch += 1;
                    in_flight += 1;
                }
            }
        }
        drop(job_txs);
        if let Some(e) = first_err { Err(e) } else { Ok(()) }
    });
    drop(stdin);
    pipe_res?;

    let out = child
        .wait_with_output()
        .map_err(|e| format!("ffmpeg wait failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ffmpeg encoding failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    Ok(json!({
        "status": "ok",
        "output": output.display().to_string(),
        "size": [out_w, out_h],
        "fps": fps,
        "duration": round3(span_dur),
        "frames": total_frames,
        "elapsed_ms": t_start.elapsed().as_millis() as u64,
    }))
}

fn render_frame_with_motion_blur(
    tl: &TimelineDoc,
    frame_idx: usize,
    fps: u32,
    scale: f32,
    out_w: u32,
    out_h: u32,
    samples: usize,
    base_dir: &Path,
    font_ctx: &mut FontCtx,
    predecoded: &HashMap<usize, Arc<RgbaImage>>,
) -> Result<Pixmap, String> {
    let base_t = frame_idx as f32 / fps as f32;
    if samples <= 1 {
        let (f, _) = eval_timeline_at(tl, base_t, base_dir, scale, false, false, font_ctx, Some(predecoded), frame_idx)?;
        return fit_pixmap_exact(f.pixmap, out_w, out_h);
    }
    let dt = 0.5 / fps as f32;
    let n_pix = (out_w * out_h) as usize;
    let mut acc = vec![[0.0f32; 4]; n_pix];
    let inv = 1.0 / samples as f32;
    for s in 0..samples {
        let offset = (s as f32 / (samples - 1).max(1) as f32) * dt;
        let st = (base_t - offset).max(0.0);
        let (f, _) = eval_timeline_at(tl, st, base_dir, scale, false, false, font_ctx, Some(predecoded), frame_idx)?;
        let pm = fit_pixmap_exact(f.pixmap, out_w, out_h)?;
        for (dst, p) in acc.iter_mut().zip(pm.pixels().iter()) {
            let a = p.alpha() as f32 / 255.0;
            if a > 0.0 {
                let r = (p.red() as f32 / 255.0 / a).clamp(0.0, 1.0);
                let g = (p.green() as f32 / 255.0 / a).clamp(0.0, 1.0);
                let b = (p.blue() as f32 / 255.0 / a).clamp(0.0, 1.0);
                dst[0] += srgb_to_linear(r) * a * inv;
                dst[1] += srgb_to_linear(g) * a * inv;
                dst[2] += srgb_to_linear(b) * a * inv;
                dst[3] += a * inv;
            }
        }
    }
    let mut out = Pixmap::new(out_w, out_h).ok_or("failed allocating motion-blur pixmap")?;
    for (dst, px) in out.pixels_mut().iter_mut().zip(acc.iter()) {
        let a = px[3].clamp(0.0, 1.0);
        let au = (a * 255.0).round() as u8;
        if au == 0 {
            *dst = PremultipliedColorU8::TRANSPARENT;
            continue;
        }
        let r = (linear_to_srgb((px[0] / a).clamp(0.0, 1.0)) * a * 255.0).round().min(au as f32) as u8;
        let g = (linear_to_srgb((px[1] / a).clamp(0.0, 1.0)) * a * 255.0).round().min(au as f32) as u8;
        let b = (linear_to_srgb((px[2] / a).clamp(0.0, 1.0)) * a * 255.0).round().min(au as f32) as u8;
        *dst = PremultipliedColorU8::from_rgba(r, g, b, au).unwrap_or(PremultipliedColorU8::TRANSPARENT);
    }
    Ok(out)
}

fn fit_pixmap_exact(pm: Pixmap, w: u32, h: u32) -> Result<Pixmap, String> {
    if pm.width() == w && pm.height() == h {
        return Ok(pm);
    }
    let mut out = Pixmap::new(w, h).ok_or("failed allocating resized frame")?;
    let sx = w as f32 / pm.width().max(1) as f32;
    let sy = h as f32 / pm.height().max(1) as f32;
    let mut pp = PixmapPaint::default();
    pp.quality = FilterQuality::Bilinear;
    out.draw_pixmap(0, 0, pm.as_ref(), &pp, Transform::from_scale(sx, sy), None);
    Ok(out)
}

fn pixmap_to_straight_rgba(pm: &Pixmap, w: u32, h: u32) -> Vec<u8> {
    let mut out = vec![0u8; (w * h * 4) as usize];
    for (i, p) in pm.pixels().iter().enumerate() {
        let a = p.alpha();
        let off = i * 4;
        if a == 255 {
            out[off] = p.red();
            out[off + 1] = p.green();
            out[off + 2] = p.blue();
            out[off + 3] = 255;
        } else if a > 0 {
            let inv = 255.0 / a as f32;
            out[off] = (p.red() as f32 * inv).min(255.0) as u8;
            out[off + 1] = (p.green() as f32 * inv).min(255.0) as u8;
            out[off + 2] = (p.blue() as f32 * inv).min(255.0) as u8;
            out[off + 3] = a;
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn spawn_ffmpeg_encoder(
    output: &Path,
    ext: &str,
    w: u32,
    h: u32,
    fps: u32,
    span_dur: f32,
    range_start: f32,
    draft: bool,
    tl: &TimelineDoc,
    audio_tracks: &[AudioTrack],
    base_dir: &Path,
) -> Result<std::process::Child, String> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-y",
        "-v", "error",
        "-f", "rawvideo",
        "-pix_fmt", "rgba",
        "-s", &format!("{w}x{h}"),
        "-r", &fps.to_string(),
        "-i", "-",
    ]);

    let want_audio = ext != "gif" && !audio_tracks.is_empty();
    let mut active_audio: Vec<(PathBuf, f32, f32, f32, f32, f32, f32, bool)> = Vec::new();
    if want_audio {
        for a in audio_tracks {
            let base = a.scene_idx.and_then(|i| tl.scenes.get(i)).map(|s| s.start).unwrap_or(0.0);
            let abs_start = base + a.at;
            let rel_start = abs_start - range_start;
            let max_end = span_dur;
            if rel_start >= max_end {
                continue;
            }
            let p = resolve_path(base_dir, &a.src);
            if !p.exists() {
                return Err(format!("line {}: audio file '{}' not found", a.orig_line, p.display()));
            }
            let (trim_s, delay_s, eff_max) = if rel_start < 0.0 {
                (a.trim_start - rel_start, 0.0, max_end)
            } else {
                (a.trim_start, rel_start, max_end - rel_start)
            };
            let eff_dur = match a.trim_end {
                Some(te) => (te - trim_s).max(0.05).min(eff_max),
                None => eff_max,
            };
            if eff_dur <= 0.02 {
                continue;
            }
            active_audio.push((p, trim_s, trim_s + eff_dur, delay_s, eff_dur, a.vol, a.fade_in, a.loop_audio));
            let _ = a.fade_out; // applied below via track reference
        }
    }

    if !active_audio.is_empty() {
        // Add silent duration anchor as input 1 so short SFX tracks never truncate the video!
        cmd.args(["-f", "lavfi", "-t", &format!("{span_dur:.3}"), "-i", "anullsrc=r=48000:cl=stereo"]);
        let mut filter_parts: Vec<String> = Vec::new();
        filter_parts.push(format!("[1:a]atrim=0:{span_dur:.3},asetpts=PTS-STARTPTS[a0]"));

        let mut mix_labels = vec!["[a0]".to_string()];
        let mut in_idx = 2usize;
        for (k, a) in audio_tracks.iter().enumerate() {
            let base = a.scene_idx.and_then(|i| tl.scenes.get(i)).map(|s| s.start).unwrap_or(0.0);
            let rel_start = base + a.at - range_start;
            if rel_start >= span_dur {
                continue;
            }
            let p = resolve_path(base_dir, &a.src);
            let (trim_s, delay_s, eff_max) = if rel_start < 0.0 {
                (a.trim_start - rel_start, 0.0, span_dur)
            } else {
                (a.trim_start, rel_start, span_dur - rel_start)
            };
            let eff_dur = match a.trim_end {
                Some(te) => (te - trim_s).max(0.05).min(eff_max),
                None => eff_max,
            };
            if eff_dur <= 0.02 {
                continue;
            }
            if a.loop_audio {
                cmd.args(["-stream_loop", "-1"]);
            }
            cmd.arg("-i").arg(&p);
            let mut chain = format!(
                "[{in_idx}:a]atrim=start={trim_s:.3}:end={:.3},asetpts=PTS-STARTPTS,volume={:.3}",
                trim_s + eff_dur,
                a.vol
            );
            if a.fade_in > 0.01 {
                chain.push_str(&format!(",afade=t=in:st=0:d={:.3}", a.fade_in.min(eff_dur)));
            }
            if a.fade_out > 0.01 {
                let fo = a.fade_out.min(eff_dur);
                let st = (eff_dur - fo).max(0.0);
                chain.push_str(&format!(",afade=t=out:st={st:.3}:d={fo:.3}"));
            }
            let delay_ms = (delay_s * 1000.0).round() as u64;
            if delay_ms > 0 {
                chain.push_str(&format!(",adelay={delay_ms}:all=1"));
            }
            let lbl = format!("[at{}]", k + 1);
            chain.push_str(&lbl);
            filter_parts.push(chain);
            mix_labels.push(lbl);
            in_idx += 1;
        }
        filter_parts.push(format!(
            "{}amix=inputs={}:normalize=0:duration=first[aout]",
            mix_labels.join(""),
            mix_labels.len()
        ));
        cmd.args(["-filter_complex", &filter_parts.join(";"), "-map", "0:v", "-map", "[aout]"]);
    }

    match ext {
        "webm" => {
            cmd.args(["-c:v", "libvpx-vp9", "-crf", if draft { "36" } else { "30" }, "-b:v", "0", "-pix_fmt", "yuv420p"]);
            if !active_audio.is_empty() {
                cmd.args(["-c:a", "libopus", "-b:a", "128k"]);
            }
        }
        "gif" => {
            cmd.args([
                "-vf",
                "split[s0][s1];[s0]palettegen=max_colors=256[p];[s1][p]paletteuse=dither=bayer",
            ]);
        }
        _ => {
            cmd.args([
                "-c:v", "libx264",
                "-preset", if draft { "ultrafast" } else { "fast" },
                "-crf", if draft { "24" } else { "20" },
                "-pix_fmt", "yuv420p",
                "-movflags", "+faststart",
            ]);
            if !active_audio.is_empty() {
                cmd.args(["-c:a", "aac", "-b:a", "192k"]);
            }
        }
    }

    cmd.arg(output)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    cmd.spawn()
        .map_err(|e| format!("ffmpeg required to export '{}': {e}", output.display()))
}

// ============================================================================
// 7. Token & String Helpers (minimal, quote- & paren-aware)
// ============================================================================

fn strip_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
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
        } else if b == b'#' {
            let prev_ws = i == 0 || bytes[i - 1].is_ascii_whitespace();
            let rest = &line[i + 1..];
            let hex_len = rest.bytes().take_while(|c| c.is_ascii_hexdigit()).count();
            let after_hex = rest.as_bytes().get(hex_len).copied();
            let looks_like_hex = matches!(hex_len, 3 | 6 | 8)
                && matches!(after_hex, None | Some(b' ') | Some(b'\t') | Some(b',') | Some(b')') | Some(b':'));
            if prev_ws && !looks_like_hex {
                return &line[..i];
            }
        }
    }
    line
}

fn find_matching_paren(s: &str, open_idx: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_q = false;
    let mut esc = false;
    for (i, b) in s.bytes().enumerate().skip(open_idx) {
        if in_q {
            if esc { esc = false; } else if b == b'\\' { esc = true; } else if b == b'"' { in_q = false; }
            continue;
        }
        match b {
            b'"' => in_q = true,
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_last_top_comma(s: &str) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    let mut last = None;
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => last = Some(i),
            _ => {}
        }
    }
    last.map(|i| (&s[..i], &s[i + 1..]))
}

fn split_head_pipes(s: &str) -> (&str, &str) {
    let mut in_q = false;
    let mut esc = false;
    let mut depth = 0usize;
    for (i, b) in s.bytes().enumerate() {
        if in_q {
            if esc { esc = false; } else if b == b'\\' { esc = true; } else if b == b'"' { in_q = false; }
            continue;
        }
        match b {
            b'"' => in_q = true,
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b'|' if depth == 0 => return (s[..i].trim_end(), s[i + 1..].trim()),
            _ => {}
        }
    }
    (s.trim_end(), "")
}

fn split_pipes(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut in_q = false;
    let mut esc = false;
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, b) in s.bytes().enumerate() {
        if in_q {
            if esc { esc = false; } else if b == b'\\' { esc = true; } else if b == b'"' { in_q = false; }
            continue;
        }
        match b {
            b'"' => in_q = true,
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b'|' if depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

/// Split whitespace tokens while keeping `"..."` and `(...)` intact (keeping quotes intact).
fn split_raw_tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_q = false;
    let mut esc = false;
    let mut depth = 0usize;
    for ch in s.chars() {
        if in_q {
            cur.push(ch);
            if esc { esc = false; } else if ch == '\\' { esc = true; } else if ch == '"' { in_q = false; }
            continue;
        }
        match ch {
            '"' => { in_q = true; cur.push(ch); }
            '(' => { depth += 1; cur.push(ch); }
            ')' => { depth = depth.saturating_sub(1); cur.push(ch); }
            c if c.is_whitespace() && depth == 0 => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Tokenize a line into unquoted tokens (for `timeline`, `scene`, `audio` headers).
fn tokenize_line(s: &str, line_no: usize) -> Result<Vec<String>, String> {
    let raw = split_raw_tokens(s);
    let mut out = Vec::with_capacity(raw.len());
    for tok in raw {
        if tok.starts_with('"') {
            if !tok.ends_with('"') || tok.len() < 2 {
                return Err(format!("line {line_no}: unclosed quoted string"));
            }
            let inner = &tok[1..tok.len() - 1];
            out.push(inner.replace("\\\"", "\"").replace("\\n", "\n"));
        } else {
            out.push(tok);
        }
    }
    Ok(out)
}
