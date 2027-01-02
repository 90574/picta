use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, OnceLock};
use std::time::Instant;

use serde_json::{json, Value};
use tiny_skia::{
    Color as SkColor, FilterQuality, Paint, Pixmap, PixmapPaint, PremultipliedColorU8, Rect,
    Transform,
};

use crate::dsl::{self, Background, Document};
use crate::engine;
use crate::font::FontCtx;
use crate::layout::ResolvedNode;
use crate::oracle::Report;
use crate::render;
use crate::workflow;

// ============================================================================
// 1. Easing Curves & Analytical Spring Physics
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Ease {
    Linear,
    EaseIn,
    EaseOut,
    EaseInOut,
    #[default]
    ExpoOut,
    QuintOut,
    BackOut,
    CubicBezier { x1: f32, y1: f32, x2: f32, y2: f32 },
    Spring { stiffness: f32, damping: f32, mass: f32 },
}

impl Ease {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let s = raw.trim();
        let lower = s.to_ascii_lowercase();
        if let Some(inner) = lower
            .strip_prefix("cubic-bezier(")
            .or_else(|| lower.strip_prefix("bezier("))
            .and_then(|v| v.strip_suffix(')'))
        {
            let nums: Vec<f32> = inner
                .split(',')
                .map(|p| p.trim().parse::<f32>().map_err(|_| format!("invalid cubic-bezier param '{p}'")))
                .collect::<Result<_, _>>()?;
            if nums.len() != 4 {
                return Err(format!("cubic-bezier requires 4 numbers, got '{s}'"));
            }
            return Ok(Self::CubicBezier {
                x1: nums[0].clamp(0.0, 1.0),
                y1: nums[1],
                x2: nums[2].clamp(0.0, 1.0),
                y2: nums[3],
            });
        }
        if let Some(inner) = lower
            .strip_prefix("spring(")
            .and_then(|v| v.strip_suffix(')'))
        {
            let nums: Vec<f32> = inner
                .split(',')
                .map(|p| p.trim().parse::<f32>().map_err(|_| format!("invalid spring param '{p}'")))
                .collect::<Result<_, _>>()?;
            let stiffness = nums.first().copied().unwrap_or(220.0).clamp(10.0, 2000.0);
            let damping = nums.get(1).copied().unwrap_or(20.0).clamp(1.0, 300.0);
            let mass = nums.get(2).copied().unwrap_or(1.0).clamp(0.05, 50.0);
            return Ok(Self::Spring { stiffness, damping, mass });
        }
        match lower.as_str() {
            "linear" => Ok(Self::Linear),
            "ease-in" | "ease_in" | "in" => Ok(Self::EaseIn),
            "ease-out" | "ease_out" | "out" | "ease" => Ok(Self::EaseOut),
            "ease-in-out" | "ease_in_out" | "in-out" => Ok(Self::EaseInOut),
            "expo-out" | "expo_out" | "expo" => Ok(Self::ExpoOut),
            "quint-out" | "quint_out" | "quint" => Ok(Self::QuintOut),
            "back-out" | "back_out" | "back" => Ok(Self::BackOut),
            "spring" => Ok(Self::Spring { stiffness: 220.0, damping: 20.0, mass: 1.0 }),
            _ => Err(format!("unknown ease '{s}'")),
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
            Self::Linear => t,
            Self::EaseIn => t * t * t,
            Self::EaseOut => {
                let u = 1.0 - t;
                1.0 - u * u * u
            }
            Self::EaseInOut => {
                if t < 0.5 {
                    4.0 * t * t * t
                } else {
                    1.0 - (-2.0 * t + 2.0).powi(3) * 0.5
                }
            }
            Self::ExpoOut => {
                let raw = 1.0 - 2.0f32.powf(-10.0 * t);
                let end = 1.0 - 2.0f32.powf(-10.0);
                raw / end
            }
            Self::QuintOut => {
                let u = 1.0 - t;
                1.0 - u * u * u * u * u
            }
            Self::BackOut => {
                let c1 = 1.70158;
                let c3 = c1 + 1.0;
                1.0 + c3 * (t - 1.0).powi(3) + c1 * (t - 1.0).powi(2)
            }
            Self::CubicBezier { x1, y1, x2, y2 } => eval_cubic_bezier(t, x1, y1, x2, y2),
            Self::Spring { stiffness, damping, mass } => eval_spring(t, stiffness, damping, mass),
        }
    }
}

/// Solve cubic Bezier y(x=t) via Newton-Raphson with bisection fallback.
fn eval_cubic_bezier(t: f32, x1: f32, y1: f32, x2: f32, y2: f32) -> f32 {
    let sample_x = |u: f32| -> f32 {
        let inv = 1.0 - u;
        3.0 * inv * inv * u * x1 + 3.0 * inv * u * u * x2 + u * u * u
    };
    let sample_dx = |u: f32| -> f32 {
        let inv = 1.0 - u;
        3.0 * inv * inv * x1 + 6.0 * inv * u * (x2 - x1) + 3.0 * u * u * (1.0 - x2)
    };
    let sample_y = |u: f32| -> f32 {
        let inv = 1.0 - u;
        3.0 * inv * inv * u * y1 + 3.0 * inv * u * u * y2 + u * u * u
    };

    let mut u = t;
    let mut lo = 0.0f32;
    let mut hi = 1.0f32;
    for _ in 0..8 {
        let err = sample_x(u) - t;
        if err.abs() < 1e-6 {
            return sample_y(u);
        }
        if err < 0.0 {
            lo = u;
        } else {
            hi = u;
        }
        let dx = sample_dx(u);
        if dx.abs() > 1e-5 {
            let next = u - err / dx;
            u = if next > lo && next < hi { next } else { 0.5 * (lo + hi) };
        } else {
            u = 0.5 * (lo + hi);
        }
    }
    for _ in 0..8 {
        let err = sample_x(u) - t;
        if err.abs() < 1e-6 {
            break;
        }
        if err < 0.0 {
            lo = u;
        } else {
            hi = u;
        }
        u = 0.5 * (lo + hi);
    }
    sample_y(u)
}

/// Analytical closed-form damped harmonic oscillator x'' + 2*zeta*w0*x' + w0^2*(x - 1) = 0,
/// with x(0) = 0, x'(0) = 0, mapped cleanly onto normalized progress t in [0, 1].
fn eval_spring(t: f32, stiffness: f32, damping: f32, mass: f32) -> f32 {
    let w0 = (stiffness / mass).sqrt();
    let zeta = damping / (2.0 * (stiffness * mass).sqrt());
    // Choose physical horizon where envelope e^(-zeta*w0*T) <= ~0.004 so settle is natural.
    let eff_decay = if zeta < 1.0 {
        (zeta * w0).max(0.5)
    } else {
        (w0 * (zeta - (zeta * zeta - 1.0).max(0.0).sqrt())).max(0.5)
    };
    let horizon = (5.5 / eff_decay).clamp(0.45, 2.8);

    let eval_at = |phys_t: f32| -> f32 {
        if zeta < 0.999 {
            let wd = w0 * (1.0 - zeta * zeta).sqrt();
            let decay = (-zeta * w0 * phys_t).exp();
            1.0 - decay * ((wd * phys_t).cos() + (zeta * w0 / wd) * (wd * phys_t).sin())
        } else if zeta <= 1.001 {
            let decay = (-w0 * phys_t).exp();
            1.0 - decay * (1.0 + w0 * phys_t)
        } else {
            let sq = (zeta * zeta - 1.0).sqrt();
            let r1 = -w0 * (zeta - sq);
            let r2 = -w0 * (zeta + sq);
            1.0 + (r2 * (r1 * phys_t).exp() - r1 * (r2 * phys_t).exp()) / (r1 - r2)
        }
    };

    let val = eval_at(t * horizon);
    let residual = 1.0 - eval_at(horizon);
    val + residual * (t * t * t)
}

// ============================================================================
// 2. Motion Timeline AST & Parser
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionKind {
    Cut,
    Crossfade,
    SlideLeft,
    SlideRight,
    SlideUp,
    SlideDown,
    ZoomIn,
    ZoomOut,
}

impl TransitionKind {
    fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cut" | "none" => Ok(Self::Cut),
            "crossfade" | "fade" | "dissolve" => Ok(Self::Crossfade),
            "slide-left" | "slide_left" | "push-left" | "push_left" => Ok(Self::SlideLeft),
            "slide-right" | "slide_right" | "push-right" | "push_right" => Ok(Self::SlideRight),
            "slide-up" | "slide_up" | "push-up" | "push_up" => Ok(Self::SlideUp),
            "slide-down" | "slide_down" | "push-down" | "push_down" => Ok(Self::SlideDown),
            "zoom-in" | "zoom_in" | "zoom" => Ok(Self::ZoomIn),
            "zoom-out" | "zoom_out" => Ok(Self::ZoomOut),
            other => Err(format!("unknown transition '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CameraMove {
    Zoom { from: f32, to: f32, ease: Ease },
    Pan { x0: f32, y0: f32, x1: f32, y1: f32, ease: Ease },
    KenBurns { from: f32, to: f32, dx: f32, dy: f32, ease: Ease },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnimKind {
    Fade,
    Rise,
    Drop,
    SlideLeft,
    SlideRight,
    Pop,
    Zoom,
    Spin,
    WipeRight,
}

impl AnimKind {
    fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fade" => Ok(Self::Fade),
            "rise" | "slide-up" | "slide_up" => Ok(Self::Rise),
            "drop" | "slide-down" | "slide_down" => Ok(Self::Drop),
            "slide-left" | "slide_left" => Ok(Self::SlideLeft),
            "slide-right" | "slide_right" => Ok(Self::SlideRight),
            "pop" => Ok(Self::Pop),
            "zoom" | "scale" => Ok(Self::Zoom),
            "spin" | "rotate" => Ok(Self::Spin),
            "wipe-right" | "wipe_right" | "reveal-left" | "reveal_left" => Ok(Self::WipeRight),
            other => Err(format!("unknown animation preset '{other}'")),
        }
    }

    fn default_amount(self) -> f32 {
        match self {
            Self::Fade | Self::WipeRight => 1.0,
            Self::Rise | Self::Drop => 36.0,
            Self::SlideLeft | Self::SlideRight => 64.0,
            Self::Pop => 0.80,
            Self::Zoom => 0.90,
            Self::Spin => -18.0,
        }
    }

    fn default_ease(self) -> Ease {
        match self {
            Self::Pop => Ease::Spring { stiffness: 260.0, damping: 18.0, mass: 1.0 },
            Self::Fade => Ease::EaseOut,
            _ => Ease::ExpoOut,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AnimSpec {
    pub kind: AnimKind,
    pub dur: f32,
    pub ease: Ease,
    pub amount: f32,
}

#[derive(Debug, Clone)]
pub struct NodeMotion {
    pub in_t: f32,
    pub out_t: f32,
    pub anim: Option<AnimSpec>,
    pub exit: Option<AnimSpec>,
    pub is_wipe: bool,
}

#[derive(Debug, Clone)]
pub struct SceneSpec {
    pub name: String,
    pub start: f32,
    pub end: f32,
    pub duration: f32,
    pub bg_raw: String,
    pub transition: TransitionKind,
    pub transition_dur: f32,
    pub transition_ease: Ease,
    pub camera: Option<CameraMove>,
    /// Static DSL string (already cleaned of motion attributes; `wipe-right` nodes wrapped in `col clip`).
    pub static_dsl: String,
    /// Motion specs keyed by 1-based line number in `static_dsl`.
    pub motions_by_line: HashMap<usize, NodeMotion>,
}

#[derive(Debug, Clone)]
pub struct TimelineDoc {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub shutter: f32,
    pub samples: u32,
    pub bg_raw: String,
    pub duration: f32,
    pub scenes: Vec<SceneSpec>,
}

#[derive(Debug, Clone)]
pub struct AnimateOptions<'a> {
    pub fps_override: Option<u32>,
    pub shutter_override: Option<f32>,
    pub samples_override: Option<u32>,
    pub size_override: Option<(u32, u32)>,
    pub scale: f32,
    pub quality: u8,
    pub jobs: usize,
    pub strict: bool,
    pub vars: Option<&'a HashMap<String, String>>,
    pub sandbox_root: Option<&'a Path>,
}

impl Default for AnimateOptions<'_> {
    fn default() -> Self {
        Self {
            fps_override: None,
            shutter_override: None,
            samples_override: None,
            size_override: None,
            scale: 1.0,
            quality: 90,
            jobs: 0,
            strict: false,
            vars: None,
            sandbox_root: None,
        }
    }
}

/// Detect whether a `.picta` source document defines a `timeline` rather than a static `canvas`.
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

/// Parse a `timeline` DSL document into `TimelineDoc`, expanding `let` and external `{{vars}}`.
pub fn parse_timeline(
    src: &str,
    external_vars: &HashMap<String, String>,
) -> Result<TimelineDoc, String> {
    let mut vars = HashMap::new();
    let mut body_lines: Vec<String> = Vec::new();
    for raw in src.lines() {
        let trimmed = raw.trim();
        let is_top = !raw.starts_with(' ') && !raw.starts_with('\t');
        if is_top {
            if let Some(rest) = trimmed.strip_prefix("let ") {
                if let Some((k, v)) = rest.split_once('=') {
                    let key = k.trim().to_string();
                    let val = unquote_val(v.trim());
                    if !key.is_empty() {
                        vars.insert(key, val);
                        body_lines.push(String::new()); // preserve line numbers
                        continue;
                    }
                }
            }
        }
        body_lines.push(raw.to_string());
    }
    for (k, v) in external_vars {
        vars.insert(k.clone(), v.clone());
    }
    let expanded = workflow::substitute_vars(&body_lines.join("\n"), &vars)?;

    let mut non_empty: Vec<(usize, usize, &str)> = Vec::new();
    for (idx, raw) in expanded.lines().enumerate() {
        let stripped = strip_line_comment(raw);
        let trimmed = stripped.trim();
        if trimmed.is_empty() {
            continue;
        }
        if raw.starts_with('\t') {
            return Err(format!("line {}: tabs are not allowed, use spaces", idx + 1));
        }
        let indent = raw.chars().take_while(|c| *c == ' ').count();
        non_empty.push((idx + 1, indent, trimmed));
    }
    if non_empty.is_empty() {
        return Err("empty timeline document".into());
    }

    let (hdr_line, hdr_indent, hdr_text) = non_empty[0];
    if hdr_indent != 0 {
        return Err(format!("line {hdr_line}: timeline header must start at column 0"));
    }
    let hdr_tokens = split_tokens(hdr_text);
    if hdr_tokens.first().map(String::as_str) != Some("timeline") {
        return Err(format!("line {hdr_line}: expected 'timeline WxH|preset [fps=30] [shutter=0.5]'"));
    }
    let size_tok = hdr_tokens
        .get(1)
        .ok_or_else(|| format!("line {hdr_line}: missing timeline WxH or preset"))?;
    let (width, height) = dsl::parse_size_or_preset(size_tok).map_err(|e| format!("line {hdr_line}: {e}"))?;

    let mut fps = 30u32;
    let mut shutter = 0.0f32;
    let mut samples = 4u32;
    let mut bg_raw = "#000000".to_string();

    for tok in &hdr_tokens[2..] {
        if let Some(v) = tok.strip_prefix("fps=") {
            fps = v
                .parse::<u32>()
                .map_err(|_| format!("line {hdr_line}: invalid fps '{v}'"))?
                .clamp(1, 120);
        } else if let Some(v) = tok.strip_prefix("shutter=") {
            shutter = v
                .parse::<f32>()
                .map_err(|_| format!("line {hdr_line}: invalid shutter '{v}'"))?
                .clamp(0.0, 1.0);
        } else if let Some(v) = tok.strip_prefix("samples=") {
            samples = v
                .parse::<u32>()
                .map_err(|_| format!("line {hdr_line}: invalid samples '{v}'"))?
                .clamp(1, 16);
        } else if let Some(v) = tok.strip_prefix("bg=") {
            Background::parse(v).map_err(|e| format!("line {hdr_line}: {e}"))?;
            bg_raw = v.to_string();
        } else if tok.starts_with('#') || tok.starts_with("grad(") || tok.starts_with("radial(") {
            Background::parse(tok).map_err(|e| format!("line {hdr_line}: {e}"))?;
            bg_raw = tok.clone();
        } else {
            return Err(format!("line {hdr_line}: unknown timeline attribute '{tok}'"));
        }
    }

    // Collect top-level scenes and optional global `adjust` lines.
    struct RawScene<'a> {
        line_no: usize,
        indent: usize,
        header: &'a str,
        children: Vec<(usize, usize, &'a str)>,
    }

    let mut raw_scenes: Vec<RawScene<'_>> = Vec::new();
    let mut global_adjusts: Vec<String> = Vec::new();

    let mut i = 1usize;
    while i < non_empty.len() {
        let (ln, ind, txt) = non_empty[i];
        if txt.starts_with("scene ") || txt == "scene" {
            let mut children = Vec::new();
            i += 1;
            while i < non_empty.len() && non_empty[i].1 > ind {
                children.push(non_empty[i]);
                i += 1;
            }
            raw_scenes.push(RawScene { line_no: ln, indent: ind, header: txt, children });
        } else if txt.starts_with("adjust ") || txt.starts_with("adjust|") || txt == "adjust" {
            // Validate adjust filters early using `dsl::parse_filter_expr`.
            let (_, pipes) = split_head_and_pipes(txt);
            for seg in split_pipe_segments(pipes) {
                dsl::parse_filter_expr(&seg, ln)?;
            }
            global_adjusts.push(txt.to_string());
            i += 1;
        } else {
            return Err(format!(
                "line {ln}: expected 'scene <dur>s ...' or 'adjust | ...' under timeline, got '{txt}'"
            ));
        }
    }

    if raw_scenes.is_empty() {
        return Err("timeline must contain at least one 'scene' block".into());
    }

    let mut scenes: Vec<SceneSpec> = Vec::with_capacity(raw_scenes.len());
    let mut cursor_t = 0.0f32;

    for (idx, rs) in raw_scenes.into_iter().enumerate() {
        let mut sc = parse_scene_header(rs.header, rs.line_no, idx, &bg_raw)?;
        let overlap = if idx > 0 && sc.transition != TransitionKind::Cut && sc.transition_dur > 1e-4 {
            let prev_dur = scenes[idx - 1].duration;
            sc.transition_dur.min(prev_dur * 0.5).min(sc.duration * 0.5)
        } else {
            0.0
        };
        sc.transition_dur = overlap;
        sc.start = (cursor_t - overlap).max(0.0);
        sc.end = sc.start + sc.duration;
        cursor_t = sc.end;

        let (static_dsl, motions_by_line) = build_static_scene_dsl(
            width,
            height,
            &sc,
            rs.indent,
            &rs.children,
            &global_adjusts,
        )?;
        sc.static_dsl = static_dsl;
        sc.motions_by_line = motions_by_line;
        scenes.push(sc);
    }

    let duration = scenes.last().map(|s| s.end).unwrap_or(0.0);
    Ok(TimelineDoc { width, height, fps, shutter, samples, bg_raw, duration, scenes })
}

fn parse_scene_header(
    line: &str,
    line_no: usize,
    idx: usize,
    default_bg: &str,
) -> Result<SceneSpec, String> {
    let toks = split_tokens(line);
    let mut name = format!("Scene {}", idx + 1);
    let mut duration: Option<f32> = None;
    let mut bg_raw = default_bg.to_string();
    let mut transition = TransitionKind::Cut;
    let mut transition_dur = 0.0f32;
    let mut transition_ease = Ease::EaseInOut;
    let mut camera = None;

    for tok in &toks[1..] {
        if tok.starts_with('"') && tok.ends_with('"') && tok.len() >= 2 {
            name = unquote_val(tok);
        } else if let Some(v) = tok.strip_prefix("transition=") {
            let (tk, td) = parse_transition_spec(v, line_no)?;
            transition = tk;
            transition_dur = td;
        } else if let Some(v) = tok.strip_prefix("transition-dur=") {
            transition_dur = parse_seconds(v, line_no)?.clamp(0.0, 5.0);
        } else if let Some(v) = tok.strip_prefix("ease=") {
            transition_ease = Ease::parse(v).map_err(|e| format!("line {line_no}: {e}"))?;
        } else if let Some(v) = tok.strip_prefix("camera=") {
            camera = Some(parse_camera_spec(v, line_no)?);
        } else if let Some(v) = tok.strip_prefix("bg=") {
            Background::parse(v).map_err(|e| format!("line {line_no}: {e}"))?;
            bg_raw = v.to_string();
        } else if tok.starts_with('#') || tok.starts_with("grad(") || tok.starts_with("radial(") {
            Background::parse(tok).map_err(|e| format!("line {line_no}: {e}"))?;
            bg_raw = tok.clone();
        } else if let Some(v) = tok.strip_prefix("dur=").or_else(|| tok.strip_prefix("duration=")) {
            duration = Some(parse_seconds(v, line_no)?);
        } else if duration.is_none() && looks_like_duration(tok) {
            duration = Some(parse_seconds(tok, line_no)?);
        } else {
            return Err(format!("line {line_no}: unknown scene attribute '{tok}'"));
        }
    }

    let dur = duration.unwrap_or(2.0).clamp(0.05, 600.0);
    Ok(SceneSpec {
        name,
        start: 0.0,
        end: dur,
        duration: dur,
        bg_raw,
        transition,
        transition_dur,
        transition_ease,
        camera,
        static_dsl: String::new(),
        motions_by_line: HashMap::new(),
    })
}

fn parse_transition_spec(raw: &str, line_no: usize) -> Result<(TransitionKind, f32), String> {
    if let Some(open) = raw.find('(') {
        let close = raw
            .rfind(')')
            .ok_or_else(|| format!("line {line_no}: unclosed transition '('"))?;
        let kind = TransitionKind::parse(&raw[..open]).map_err(|e| format!("line {line_no}: {e}"))?;
        let dur_s = raw[open + 1..close].trim();
        let dur = if dur_s.is_empty() { 0.35 } else { parse_seconds(dur_s, line_no)? };
        return Ok((kind, dur.clamp(0.0, 5.0)));
    }
    if let Some((k, d)) = raw.split_once(':') {
        let kind = TransitionKind::parse(k).map_err(|e| format!("line {line_no}: {e}"))?;
        let dur = parse_seconds(d, line_no)?.clamp(0.0, 5.0);
        return Ok((kind, dur));
    }
    let kind = TransitionKind::parse(raw).map_err(|e| format!("line {line_no}: {e}"))?;
    let default_dur = if kind == TransitionKind::Cut { 0.0 } else { 0.35 };
    Ok((kind, default_dur))
}

fn parse_camera_spec(raw: &str, line_no: usize) -> Result<CameraMove, String> {
    let s = raw.trim();
    let lower = s.to_ascii_lowercase();
    if lower == "zoom" {
        return Ok(CameraMove::Zoom { from: 1.0, to: 1.06, ease: Ease::EaseInOut });
    }
    if lower == "pan" {
        return Ok(CameraMove::Pan { x0: 0.0, y0: 0.0, x1: -24.0, y1: 0.0, ease: Ease::EaseInOut });
    }
    if lower == "ken-burns" || lower == "ken_burns" {
        return Ok(CameraMove::KenBurns {
            from: 1.0,
            to: 1.08,
            dx: -18.0,
            dy: -10.0,
            ease: Ease::EaseInOut,
        });
    }
    let open = s
        .find('(')
        .ok_or_else(|| format!("line {line_no}: unknown camera '{s}'"))?;
    let close = s
        .rfind(')')
        .ok_or_else(|| format!("line {line_no}: unclosed camera '('"))?;
    let kind = s[..open].trim().to_ascii_lowercase();
    let args = split_top_commas(&s[open + 1..close]);
    match kind.as_str() {
        "zoom" => {
            let range = args.first().copied().unwrap_or("1.0->1.06");
            let (a, b) = range.split_once("->").unwrap_or(("1.0", range));
            let from = parse_f32(a.trim(), "camera zoom from", line_no)?.clamp(0.2, 4.0);
            let to = parse_f32(b.trim(), "camera zoom to", line_no)?.clamp(0.2, 4.0);
            let ease = match args.get(1).copied() {
                Some(e) => Ease::parse(e).map_err(|err| format!("line {line_no}: {err}"))?,
                None => Ease::EaseInOut,
            };
            Ok(CameraMove::Zoom { from, to, ease })
        }
        "pan" => {
            let first = args.first().copied().unwrap_or("-24");
            if let Some((lhs, rhs)) = first.split_once("->") {
                let p0: Vec<&str> = lhs.split(',').collect();
                let p1: Vec<&str> = rhs.split(',').collect();
                let x0 = parse_f32(p0.first().copied().unwrap_or("0").trim(), "pan x0", line_no)?;
                let y0 = parse_f32(p0.get(1).copied().unwrap_or("0").trim(), "pan y0", line_no)?;
                let x1 = parse_f32(p1.first().copied().unwrap_or("0").trim(), "pan x1", line_no)?;
                let y1 = parse_f32(p1.get(1).copied().unwrap_or("0").trim(), "pan y1", line_no)?;
                let ease = match args.get(1).copied() {
                    Some(e) => Ease::parse(e).map_err(|err| format!("line {line_no}: {err}"))?,
                    None => Ease::EaseInOut,
                };
                Ok(CameraMove::Pan { x0, y0, x1, y1, ease })
            } else {
                let dx = parse_f32(first, "pan dx", line_no)?;
                let dy = match args.get(1).copied() {
                    Some(v) => parse_f32(v, "pan dy", line_no)?,
                    None => 0.0,
                };
                let ease = match args.get(2).copied() {
                    Some(e) => Ease::parse(e).map_err(|err| format!("line {line_no}: {err}"))?,
                    None => Ease::EaseInOut,
                };
                Ok(CameraMove::Pan { x0: 0.0, y0: 0.0, x1: dx, y1: dy, ease })
            }
        }
        "ken-burns" | "ken_burns" => {
            let range = args.first().copied().unwrap_or("1.0->1.08");
            let (a, b) = range.split_once("->").unwrap_or(("1.0", range));
            let from = parse_f32(a.trim(), "ken-burns from", line_no)?.clamp(0.5, 4.0);
            let to = parse_f32(b.trim(), "ken-burns to", line_no)?.clamp(0.5, 4.0);
            let dx = match args.get(1).copied() {
                Some(v) => parse_f32(v, "ken-burns dx", line_no)?,
                None => -18.0,
            };
            let dy = match args.get(2).copied() {
                Some(v) => parse_f32(v, "ken-burns dy", line_no)?,
                None => -10.0,
            };
            let ease = match args.get(3).copied() {
                Some(e) => Ease::parse(e).map_err(|err| format!("line {line_no}: {err}"))?,
                None => Ease::EaseInOut,
            };
            Ok(CameraMove::KenBurns { from, to, dx, dy, ease })
        }
        _ => Err(format!("line {line_no}: unknown camera move '{kind}'")),
    }
}

fn parse_anim_spec(
    raw: &str,
    line_no: usize,
    node_ease_override: Option<Ease>,
) -> Result<AnimSpec, String> {
    let s = raw.trim();
    let (name, args) = if let Some(open) = s.find('(') {
        let close = s
            .rfind(')')
            .ok_or_else(|| format!("line {line_no}: unclosed anim '(' in '{s}'"))?;
        (&s[..open], split_top_commas(&s[open + 1..close]))
    } else {
        (s, Vec::new())
    };
    let kind = AnimKind::parse(name).map_err(|e| format!("line {line_no}: {e}"))?;
    let dur = match args.first().copied() {
        Some(v) if !v.is_empty() => parse_seconds(v, line_no)?.clamp(0.02, 30.0),
        _ => 0.5,
    };
    let ease = match args.get(1).copied() {
        Some(v) if !v.is_empty() => Ease::parse(v).map_err(|e| format!("line {line_no}: {e}"))?,
        _ => node_ease_override.unwrap_or_else(|| kind.default_ease()),
    };
    let amount = match args.get(2).copied() {
        Some(v) if !v.is_empty() => parse_f32(v, "anim amount", line_no)?,
        _ => kind.default_amount(),
    };
    Ok(AnimSpec { kind, dur, ease, amount })
}

/// Convert scene children into a clean static `canvas` DSL string (ready for single `dsl::parse` +
/// `layout::solve`) while recording per-node `NodeMotion` keyed by 1-based line number in that DSL.
fn build_static_scene_dsl(
    width: u32,
    height: u32,
    sc: &SceneSpec,
    scene_indent: usize,
    children: &[(usize, usize, &str)],
    global_adjusts: &[String],
) -> Result<(String, HashMap<usize, NodeMotion>), String> {
    let canvas_bg = if sc.camera.is_some() { "#00000000" } else { sc.bg_raw.as_str() };
    let mut out_lines: Vec<String> = Vec::with_capacity(children.len() + global_adjusts.len() + 2);
    out_lines.push(format!("canvas {width}x{height} {canvas_bg}"));
    let mut motions: HashMap<usize, NodeMotion> = HashMap::new();

    // Parent stack: (orig_indent, base_in_t, stagger_step, child_counter, extra_indent)
    let mut stack: Vec<(usize, f32, f32, usize, usize)> = Vec::new();
    let base_child_indent = children.first().map(|c| c.1).unwrap_or(scene_indent + 2);

    for &(orig_ln, orig_indent, raw_txt) in children {
        while let Some(&(p_ind, _, _, _, _)) = stack.last() {
            if orig_indent <= p_ind {
                stack.pop();
            } else {
                break;
            }
        }

        let (parent_in, stagger_delay, parent_extra_indent) = if let Some(top) = stack.last_mut() {
            let delay = top.2 * top.3 as f32;
            top.3 += 1;
            (top.1, delay, top.4)
        } else {
            (0.0, 0.0, 0)
        };

        let (head, pipes) = split_head_and_pipes(raw_txt);
        let toks = split_tokens(head);
        let mut clean_toks: Vec<String> = Vec::with_capacity(toks.len());

        let mut explicit_in: Option<(f32, f32)> = None;
        let mut anim_raw: Option<String> = None;
        let mut exit_raw: Option<String> = None;
        let mut node_ease: Option<Ease> = None;
        let mut stagger_sec = 0.0f32;

        for tok in toks {
            if let Some(v) = tok.strip_prefix("in=") {
                explicit_in = Some(parse_time_window(v, sc.duration, orig_ln)?);
            } else if let Some(v) = tok.strip_prefix("anim=") {
                anim_raw = Some(v.to_string());
            } else if let Some(v) = tok.strip_prefix("exit=") {
                exit_raw = Some(v.to_string());
            } else if let Some(v) = tok.strip_prefix("ease=") {
                node_ease = Some(Ease::parse(v).map_err(|e| format!("line {orig_ln}: {e}"))?);
            } else if let Some(v) = tok.strip_prefix("stagger=") {
                stagger_sec = parse_seconds(v, orig_ln)?.clamp(0.0, 10.0);
            } else {
                clean_toks.push(tok);
            }
        }

        let anim = match anim_raw {
            Some(ref r) => Some(parse_anim_spec(r, orig_ln, node_ease)?),
            None => None,
        };
        let exit = match exit_raw {
            Some(ref r) => Some(parse_anim_spec(r, orig_ln, node_ease)?),
            None => None,
        };

        let (in_t, out_t) = match explicit_in {
            Some((a, b)) => (a, b),
            None => ((parent_in + stagger_delay).min(sc.duration), sc.duration),
        };
        let is_wipe = anim.map(|a| a.kind == AnimKind::WipeRight).unwrap_or(false)
            || exit.map(|e| e.kind == AnimKind::WipeRight).unwrap_or(false);

        let norm_indent = orig_indent.saturating_sub(base_child_indent) + 2 + parent_extra_indent;
        let tag = clean_toks.first().map(String::as_str).unwrap_or("");
        let is_box = matches!(tag, "col" | "row" | "rect");

        let mut added_extra = 0usize;
        if is_wipe && !is_box {
            // Wrap leaf node (`text`, `img`, `bar`, ...) in a zero-pad `col clip` that inherits
            // its `@anchor`/`margin` so per-frame `rect.w` clipping works with zero layout reflow.
            let mut wrapper_toks = vec!["col".to_string(), "clip".to_string()];
            let mut inner_toks = Vec::with_capacity(clean_toks.len());
            for (ti, t) in clean_toks.into_iter().enumerate() {
                if ti > 0 && (t.starts_with('@') || t.starts_with("margin=")) {
                    wrapper_toks.push(t);
                } else {
                    inner_toks.push(t);
                }
            }
            let wrap_line_no = out_lines.len() + 1;
            out_lines.push(format!("{}{}", " ".repeat(norm_indent), wrapper_toks.join(" ")));
            motions.insert(
                wrap_line_no,
                NodeMotion { in_t, out_t, anim, exit, is_wipe: true },
            );
            let inner_line = format!("{}{}{}", " ".repeat(norm_indent + 2), inner_toks.join(" "), pipes);
            out_lines.push(inner_line);
            added_extra = 2;
        } else {
            if is_wipe && is_box && !clean_toks.iter().any(|t| t == "clip") {
                clean_toks.push("clip".to_string());
            }
            let dsl_line_no = out_lines.len() + 1;
            out_lines.push(format!("{}{}{}", " ".repeat(norm_indent), clean_toks.join(" "), pipes));
            if anim.is_some() || exit.is_some() || in_t > 0.0 || out_t < sc.duration - 1e-4 {
                motions.insert(dsl_line_no, NodeMotion { in_t, out_t, anim, exit, is_wipe });
            }
        }

        if is_box {
            stack.push((orig_indent, in_t, stagger_sec, 0, parent_extra_indent + added_extra));
        }
    }

    for adj in global_adjusts {
        out_lines.push(format!("  {adj}"));
    }

    Ok((out_lines.join("\n"), motions))
}

// ============================================================================
// 3. Layout-Once Scene Preparation & Fast Per-Frame Evaluation
// ============================================================================

struct PreparedScene {
    spec: SceneSpec,
    doc: Document,
    base_resolved: Vec<ResolvedNode>,
    bg_parsed: Background,
}

fn prepare_timeline(
    tl: &TimelineDoc,
    base_dir: &Path,
    eff_scale: f32,
    out_w: u32,
    out_h: u32,
    sandbox_root: Option<&Path>,
    font_ctx: &mut FontCtx,
) -> Result<Vec<PreparedScene>, String> {
    let mut prepared = Vec::with_capacity(tl.scenes.len());
    for sc in &tl.scenes {
        let (mut doc, base_resolved) = engine::prepare_page_layout(
            &sc.static_dsl,
            base_dir,
            font_ctx,
            None,
            eff_scale,
            sandbox_root,
        )?;
        // Align exact even output dims (for H.264/VP9 parity).
        doc.width = out_w;
        doc.height = out_h;
        let bg_parsed = Background::parse(&sc.bg_raw).unwrap_or(Background::Solid(dsl::Color {
            r: 0,
            g: 0,
            b: 0,
            a: 255,
        }));
        prepared.push(PreparedScene { spec: sc.clone(), doc, base_resolved, bg_parsed });
    }
    Ok(prepared)
}

fn mark_subtree_decorative(nodes: &mut [ResolvedNode]) {
    for n in nodes.iter_mut() {
        n.node.common.decorative = true;
        if !n.children.is_empty() {
            mark_subtree_decorative(&mut n.children);
        }
    }
}

fn apply_motions_to_resolved(
    nodes: &mut [ResolvedNode],
    motions: &HashMap<usize, NodeMotion>,
    local_t: f32,
    eff_scale: f32,
    for_oracle: bool,
) {
    for rnode in nodes.iter_mut() {
        if let Some(m) = motions.get(&rnode.node.line) {
            if local_t + 1e-4 < m.in_t || local_t - 1e-4 > m.out_t {
                rnode.node.common.alpha = 0.0;
                if for_oracle {
                    rnode.node.common.decorative = true;
                    mark_subtree_decorative(&mut rnode.children);
                }
                continue;
            }
            let mut mid = false;
            if let Some(anim) = m.anim {
                let elapsed = local_t - m.in_t;
                if elapsed < anim.dur {
                    mid = true;
                    let p = anim.ease.eval((elapsed / anim.dur).clamp(0.0, 1.0));
                    apply_anim_factor(rnode, anim, p, eff_scale, false);
                }
            }
            if let Some(exit) = m.exit {
                let rem = m.out_t - local_t;
                if rem < exit.dur {
                    mid = true;
                    let p = exit.ease.eval((rem / exit.dur).clamp(0.0, 1.0));
                    apply_anim_factor(rnode, exit, p, eff_scale, true);
                }
            }
            if for_oracle && (mid || rnode.node.common.alpha < 0.5) {
                rnode.node.common.decorative = true;
                mark_subtree_decorative(&mut rnode.children);
            }
        }
        if !rnode.children.is_empty() {
            apply_motions_to_resolved(&mut rnode.children, motions, local_t, eff_scale, for_oracle);
        }
    }
}

fn apply_anim_factor(
    rnode: &mut ResolvedNode,
    anim: AnimSpec,
    p: f32,
    eff_scale: f32,
    is_exit: bool,
) {
    let inv = 1.0 - p;
    let c = &mut rnode.node.common;
    match anim.kind {
        AnimKind::Fade => {
            c.alpha *= p.clamp(0.0, 1.0);
        }
        AnimKind::Rise => {
            let dir = if is_exit { -1.0 } else { 1.0 };
            c.ty += dir * anim.amount * eff_scale * inv;
            c.alpha *= p.clamp(0.0, 1.0);
        }
        AnimKind::Drop => {
            let dir = if is_exit { 1.0 } else { -1.0 };
            c.ty += dir * anim.amount * eff_scale * inv;
            c.alpha *= p.clamp(0.0, 1.0);
        }
        AnimKind::SlideLeft => {
            c.tx += anim.amount * eff_scale * inv;
            c.alpha *= p.clamp(0.0, 1.0);
        }
        AnimKind::SlideRight => {
            c.tx -= anim.amount * eff_scale * inv;
            c.alpha *= p.clamp(0.0, 1.0);
        }
        AnimKind::Pop => {
            let s = anim.amount + (1.0 - anim.amount) * p;
            c.scale *= s.max(0.01);
            c.alpha *= (p * 1.4).clamp(0.0, 1.0);
        }
        AnimKind::Zoom => {
            let s = anim.amount + (1.0 - anim.amount) * p;
            c.scale *= s.max(0.01);
            c.alpha *= p.clamp(0.0, 1.0);
        }
        AnimKind::Spin => {
            c.rotate += anim.amount * inv;
            c.scale *= (0.92 + 0.08 * p).max(0.01);
            c.alpha *= p.clamp(0.0, 1.0);
        }
        AnimKind::WipeRight => {
            rnode.rect.w = (rnode.rect.w * p.clamp(0.0, 1.0)).max(0.0);
        }
    }
}

fn eval_prepared_scene(
    ps: &PreparedScene,
    local_t: f32,
    eff_scale: f32,
    base_dir: &Path,
    for_oracle: bool,
    font_ctx: &mut FontCtx,
) -> Result<(Pixmap, Vec<ResolvedNode>, Vec<crate::asset::TextSample>), String> {
    let mut resolved = ps.base_resolved.clone();
    apply_motions_to_resolved(&mut resolved, &ps.spec.motions_by_line, local_t, eff_scale, for_oracle);

    let out_pm = if for_oracle {
        let out = render::render(&ps.doc, &resolved, font_ctx, base_dir)?;
        let pm = if let Some(cam) = ps.spec.camera {
            let norm_t = (local_t / ps.spec.duration.max(1e-4)).clamp(0.0, 1.0);
            apply_camera_over_bg(&out.pixmap, &ps.bg_parsed, cam, norm_t, eff_scale)?
        } else {
            out.pixmap
        };
        return Ok((pm, resolved, out.text_samples));
    } else {
        engine::render_resolved_fast(&ps.doc, &resolved, font_ctx, base_dir)?
    };
    let pm = if let Some(cam) = ps.spec.camera {
        let norm_t = (local_t / ps.spec.duration.max(1e-4)).clamp(0.0, 1.0);
        apply_camera_over_bg(&out_pm, &ps.bg_parsed, cam, norm_t, eff_scale)?
    } else {
        out_pm
    };
    Ok((pm, resolved, Vec::new()))
}

fn apply_camera_over_bg(
    fg: &Pixmap,
    bg: &Background,
    cam: CameraMove,
    norm_t: f32,
    eff_scale: f32,
) -> Result<Pixmap, String> {
    let w = fg.width();
    let h = fg.height();
    let mut base = Pixmap::new(w, h).ok_or("failed allocating camera surface")?;
    let fallback_c = match bg {
        Background::Solid(c) => Some(*c),
        Background::LinearGrad { colors, .. } | Background::RadialGrad { colors, .. } => {
            colors.first().copied()
        }
    };
    if let Some(c) = fallback_c {
        let mut paint = Paint::default();
        paint.set_color(SkColor::from_rgba8(c.r, c.g, c.b, c.a));
        if let Some(r) = Rect::from_xywh(0.0, 0.0, w as f32, h as f32) {
            base.fill_rect(r, &paint, Transform::identity(), None);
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
            Transform::from_translate((x0 + (x1 - x0) * p) * eff_scale, (y0 + (y1 - y0) * p) * eff_scale)
        }
        CameraMove::KenBurns { from, to, dx, dy, ease } => {
            let p = ease.eval(norm_t);
            let s = from + (to - from) * p;
            Transform::from_translate(-cx, -cy)
                .post_scale(s, s)
                .post_translate(cx + dx * p * eff_scale, cy + dy * p * eff_scale)
        }
    };
    let pp = PixmapPaint { quality: FilterQuality::Bilinear, ..PixmapPaint::default() };
    base.draw_pixmap(0, 0, fg.as_ref(), &pp, tf, None);
    Ok(base)
}

fn blend_transition(
    a: &Pixmap,
    b: &Pixmap,
    kind: TransitionKind,
    ease: Ease,
    raw_p: f32,
) -> Result<Pixmap, String> {
    let w = a.width();
    let h = a.height();
    let p = ease.eval(raw_p).clamp(0.0, 1.0);
    let mut out = Pixmap::new(w, h).ok_or("failed allocating transition surface")?;
    let mut pp = PixmapPaint { quality: FilterQuality::Bilinear, ..PixmapPaint::default() };

    match kind {
        TransitionKind::Cut => {
            let src = if p < 0.5 { a } else { b };
            out.draw_pixmap(0, 0, src.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
        }
        TransitionKind::Crossfade => {
            out.draw_pixmap(0, 0, a.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
            pp.opacity = p;
            out.draw_pixmap(0, 0, b.as_ref(), &pp, Transform::identity(), None);
        }
        TransitionKind::SlideLeft => {
            let wf = w as f32;
            out.draw_pixmap(0, 0, a.as_ref(), &pp, Transform::from_translate(-wf * p, 0.0), None);
            out.draw_pixmap(0, 0, b.as_ref(), &pp, Transform::from_translate(wf * (1.0 - p), 0.0), None);
        }
        TransitionKind::SlideRight => {
            let wf = w as f32;
            out.draw_pixmap(0, 0, a.as_ref(), &pp, Transform::from_translate(wf * p, 0.0), None);
            out.draw_pixmap(0, 0, b.as_ref(), &pp, Transform::from_translate(-wf * (1.0 - p), 0.0), None);
        }
        TransitionKind::SlideUp => {
            let hf = h as f32;
            out.draw_pixmap(0, 0, a.as_ref(), &pp, Transform::from_translate(0.0, -hf * p), None);
            out.draw_pixmap(0, 0, b.as_ref(), &pp, Transform::from_translate(0.0, hf * (1.0 - p)), None);
        }
        TransitionKind::SlideDown => {
            let hf = h as f32;
            out.draw_pixmap(0, 0, a.as_ref(), &pp, Transform::from_translate(0.0, hf * p), None);
            out.draw_pixmap(0, 0, b.as_ref(), &pp, Transform::from_translate(0.0, -hf * (1.0 - p)), None);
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

fn eval_timeline_sample(
    scenes: &[PreparedScene],
    total_dur: f32,
    t: f32,
    eff_scale: f32,
    base_dir: &Path,
    for_oracle: bool,
    font_ctx: &mut FontCtx,
) -> Result<(Pixmap, Vec<ResolvedNode>, Vec<crate::asset::TextSample>), String> {
    let t = t.clamp(0.0, (total_dur - 1e-4).max(0.0));
    for i in 1..scenes.len() {
        let sa = &scenes[i - 1];
        let sb = &scenes[i];
        if sb.spec.transition != TransitionKind::Cut
            && sb.spec.transition_dur > 1e-4
            && t >= sb.spec.start
            && t <= sa.spec.end
        {
            let prog = ((t - sb.spec.start) / sb.spec.transition_dur).clamp(0.0, 1.0);
            let (pma, resa, ts_a) = eval_prepared_scene(
                sa,
                (t - sa.spec.start).clamp(0.0, sa.spec.duration),
                eff_scale,
                base_dir,
                for_oracle,
                font_ctx,
            )?;
            let (pmb, resb, ts_b) = eval_prepared_scene(
                sb,
                (t - sb.spec.start).clamp(0.0, sb.spec.duration),
                eff_scale,
                base_dir,
                for_oracle,
                font_ctx,
            )?;
            let blended = blend_transition(&pma, &pmb, sb.spec.transition, sb.spec.transition_ease, prog)?;
            return if prog < 0.5 {
                Ok((blended, resa, ts_a))
            } else {
                Ok((blended, resb, ts_b))
            };
        }
    }

    let ps = scenes
        .iter()
        .rev()
        .find(|s| t >= s.spec.start)
        .unwrap_or(&scenes[0]);
    let local_t = (t - ps.spec.start).clamp(0.0, ps.spec.duration);
    eval_prepared_scene(ps, local_t, eff_scale, base_dir, for_oracle, font_ctx)
}

/// Fast check: does any animation, camera move, or scene transition actually change within `[t0, t1]`?
fn has_active_motion_in_window(scenes: &[PreparedScene], t0: f32, t1: f32) -> bool {
    for i in 1..scenes.len() {
        let sa = &scenes[i - 1].spec;
        let sb = &scenes[i].spec;
        if sb.transition != TransitionKind::Cut && sb.transition_dur > 1e-4 && t1 >= sb.start && t0 <= sa.end {
            return true;
        }
    }
    for ps in scenes {
        let sc = &ps.spec;
        if t1 < sc.start || t0 > sc.end {
            continue;
        }
        if sc.camera.is_some() {
            return true;
        }
        let lt0 = (t0 - sc.start).max(0.0);
        let lt1 = (t1 - sc.start).min(sc.duration);
        for m in sc.motions_by_line.values() {
            if let Some(a) = m.anim {
                if lt1 >= m.in_t && lt0 <= m.in_t + a.dur {
                    return true;
                }
            }
            if let Some(e) = m.exit {
                if lt1 >= m.out_t - e.dur && lt0 <= m.out_t {
                    return true;
                }
            }
        }
    }
    false
}

// ============================================================================
// 4. Centered-Shutter Linear-Light Motion Blur (LUT-Accelerated)
// ============================================================================

fn srgb_to_lin_lut() -> &'static [f32; 256] {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = [0.0f32; 256];
        for (i, slot) in t.iter_mut().enumerate() {
            let s = i as f32 / 255.0;
            *slot = if s <= 0.04045 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) };
        }
        t
    })
}

fn lin_to_srgb_lut() -> &'static [u8; 4096] {
    static LUT: OnceLock<[u8; 4096]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = [0u8; 4096];
        for (i, slot) in t.iter_mut().enumerate() {
            let l = i as f32 / 4095.0;
            let s = if l <= 0.0031308 { 12.92 * l } else { 1.055 * l.powf(1.0 / 2.4) - 0.055 };
            *slot = (s.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
        t
    })
}

#[allow(clippy::too_many_arguments)]
fn render_frame_shutter(
    scenes: &[PreparedScene],
    total_dur: f32,
    t_center: f32,
    fps: u32,
    shutter: f32,
    samples: usize,
    eff_scale: f32,
    base_dir: &Path,
    font_ctx: &mut FontCtx,
) -> Result<Pixmap, String> {
    let dt = shutter / fps.max(1) as f32;
    let t_lo = (t_center - dt * 0.5).max(0.0);
    let t_hi = (t_center + dt * 0.5).min(total_dur);
    if shutter <= 0.001 || samples <= 1 || !has_active_motion_in_window(scenes, t_lo, t_hi) {
        let (pm, _, _) = eval_timeline_sample(scenes, total_dur, t_center, eff_scale, base_dir, false, font_ctx)?;
        return Ok(pm);
    }

    let s2l = srgb_to_lin_lut();
    let l2s = lin_to_srgb_lut();
    let inv = 1.0 / samples as f32;

    let mut acc: Vec<[f32; 4]> = Vec::new();
    let mut w = 0u32;
    let mut h = 0u32;

    for s in 0..samples {
        let frac = (s as f32 + 0.5) / samples as f32 - 0.5; // centered shutter [-0.5, +0.5]
        let st = (t_center + frac * dt).clamp(0.0, (total_dur - 1e-4).max(0.0));
        let (pm, _, _) = eval_timeline_sample(scenes, total_dur, st, eff_scale, base_dir, false, font_ctx)?;
        if acc.is_empty() {
            w = pm.width();
            h = pm.height();
            acc = vec![[0.0f32; 4]; (w * h) as usize];
        }
        for (dst, p) in acc.iter_mut().zip(pm.pixels().iter()) {
            let au = p.alpha();
            if au == 255 {
                dst[0] += s2l[p.red() as usize] * inv;
                dst[1] += s2l[p.green() as usize] * inv;
                dst[2] += s2l[p.blue() as usize] * inv;
                dst[3] += inv;
            } else if au > 0 {
                let af = au as f32 / 255.0;
                let unp = 255.0 / au as f32;
                let r = (p.red() as f32 * unp).round().min(255.0) as usize;
                let g = (p.green() as f32 * unp).round().min(255.0) as usize;
                let b = (p.blue() as f32 * unp).round().min(255.0) as usize;
                dst[0] += s2l[r] * af * inv;
                dst[1] += s2l[g] * af * inv;
                dst[2] += s2l[b] * af * inv;
                dst[3] += af * inv;
            }
        }
    }

    let mut out = Pixmap::new(w, h).ok_or("failed allocating motion-blur frame")?;
    for (dst, px) in out.pixels_mut().iter_mut().zip(acc.iter()) {
        let a = px[3].clamp(0.0, 1.0);
        let au = (a * 255.0).round() as u8;
        if au == 0 {
            *dst = PremultipliedColorU8::TRANSPARENT;
        } else if au == 255 {
            let r = l2s[(px[0].clamp(0.0, 1.0) * 4095.0).round() as usize];
            let g = l2s[(px[1].clamp(0.0, 1.0) * 4095.0).round() as usize];
            let b = l2s[(px[2].clamp(0.0, 1.0) * 4095.0).round() as usize];
            *dst = PremultipliedColorU8::from_rgba(r, g, b, 255).unwrap_or(PremultipliedColorU8::TRANSPARENT);
        } else {
            let inv_a = 1.0 / a;
            let sr = l2s[((px[0] * inv_a).clamp(0.0, 1.0) * 4095.0).round() as usize];
            let sg = l2s[((px[1] * inv_a).clamp(0.0, 1.0) * 4095.0).round() as usize];
            let sb = l2s[((px[2] * inv_a).clamp(0.0, 1.0) * 4095.0).round() as usize];
            let r = (sr as f32 * a).round().min(au as f32) as u8;
            let g = (sg as f32 * a).round().min(au as f32) as u8;
            let b = (sb as f32 * a).round().min(au as f32) as u8;
            *dst = PremultipliedColorU8::from_rgba(r, g, b, au).unwrap_or(PremultipliedColorU8::TRANSPARENT);
        }
    }
    Ok(out)
}

// ============================================================================
// 5. Public Entry Points: --at, --storyboard, & Parallel Export (FFmpeg / PNG)
// ============================================================================

fn resolve_dimensions(tl: &TimelineDoc, opts: &AnimateOptions<'_>) -> (u32, u32, f32) {
    let (base_w, base_h) = opts.size_override.unwrap_or((tl.width, tl.height));
    let scale = opts.scale.clamp(0.25, 4.0);
    // H.264 / VP9 require even dimensions.
    let out_w = (((base_w as f32 * scale).round() as u32).max(2) + 1) & !1;
    let out_h = (((base_h as f32 * scale).round() as u32).max(2) + 1) & !1;
    let eff_scale = out_w as f32 / tl.width.max(1) as f32;
    (out_w, out_h, eff_scale)
}

/// Render a single timestamp `--at <sec>` with Visual Oracle diagnostics.
pub fn render_timeline_at(
    src: &str,
    base_dir: &Path,
    at_sec: f32,
    output: Option<&Path>,
    opts: &AnimateOptions<'_>,
    font_ctx: &mut FontCtx,
) -> Result<(Report, Pixmap), String> {
    let empty = HashMap::new();
    let tl = parse_timeline(src, opts.vars.unwrap_or(&empty))?;
    let (out_w, out_h, eff_scale) = resolve_dimensions(&tl, opts);
    let scenes = prepare_timeline(&tl, base_dir, eff_scale, out_w, out_h, opts.sandbox_root, font_ctx)?;

    let (pm, resolved, text_samples) =
        eval_timeline_sample(&scenes, tl.duration, at_sec, eff_scale, base_dir, true, font_ctx)?;
    let rep = crate::oracle::inspect(
        &pm,
        &resolved,
        &text_samples,
        font_ctx,
        output.map(|p| p.display().to_string()),
        None,
        output.is_none(),
        opts.strict,
        eff_scale,
    );
    if let Some(p) = output {
        render::save_pixmap_with_quality(&pm, p, opts.quality)?;
    }
    Ok((rep, pm))
}

/// Choose `count` clean, scene-aware timestamps that avoid empty `t=0` pre-entrance frames
/// and awkward tail slivers of scene transitions, giving every scene distinct progression tiles.
fn compute_storyboard_timestamps(scenes: &[PreparedScene], total_dur: f32, count: usize) -> Vec<f32> {
    if count == 0 || scenes.is_empty() {
        return Vec::new();
    }
    if count == 1 {
        let mid_sc = &scenes[scenes.len() / 2].spec;
        let t = (mid_sc.start + mid_sc.transition_dur + mid_sc.duration * 0.45)
            .clamp(0.0, (total_dur - 0.02).max(0.0));
        return vec![t];
    }

    // Compute clean interior window [clean_start, clean_end] for each scene (outside transitions).
    let windows: Vec<(f32, f32)> = scenes
        .iter()
        .enumerate()
        .map(|(i, ps)| {
            let sc = &ps.spec;
            let clean_start = (sc.start + sc.transition_dur).min(sc.end);
            let clean_end = scenes
                .get(i + 1)
                .map(|next| next.spec.start)
                .unwrap_or(sc.end)
                .max(clean_start);
            (clean_start, clean_end)
        })
        .collect();

    let n_scenes = scenes.len();
    let mut times = Vec::with_capacity(count);

    if count < n_scenes {
        for i in 0..count {
            let si = (i * (n_scenes - 1)) / (count - 1).max(1);
            let (cs, ce) = windows[si];
            times.push(cs + (ce - cs) * 0.55);
        }
        return times;
    }

    // Allocate `count` tiles across all scenes (every scene gets >= 1, remainder goes to longest).
    let mut alloc = vec![count / n_scenes; n_scenes];
    let rem = count % n_scenes;
    if rem > 0 {
        let mut by_dur: Vec<usize> = (0..n_scenes).collect();
        by_dur.sort_by(|&a, &b| {
            let da = windows[a].1 - windows[a].0;
            let db = windows[b].1 - windows[b].0;
            db.total_cmp(&da)
        });
        for &si in by_dur.iter().take(rem) {
            alloc[si] += 1;
        }
    }

    for (si, &k) in alloc.iter().enumerate() {
        let (cs, ce) = windows[si];
        let span = (ce - cs).max(0.0);
        if k == 1 {
            times.push((cs + span * 0.60).clamp(0.0, (total_dur - 0.02).max(0.0)));
        } else {
            let t_first = cs + span * 0.22;
            let t_last = cs + span * 0.88;
            for j in 0..k {
                let frac = j as f32 / (k - 1) as f32;
                let t = (t_first + (t_last - t_first) * frac).clamp(0.0, (total_dur - 0.02).max(0.0));
                times.push(t);
            }
        }
    }
    times
}

/// Render `count` scene-aware sampled frames into a labeled storyboard contact sheet with per-frame Oracle status.
pub fn render_timeline_storyboard(
    src: &str,
    base_dir: &Path,
    count: usize,
    output: &Path,
    opts: &AnimateOptions<'_>,
    font_ctx: &mut FontCtx,
) -> Result<Value, String> {
    let count = count.clamp(1, 24);
    let empty = HashMap::new();
    let tl = parse_timeline(src, opts.vars.unwrap_or(&empty))?;
    let (out_w, out_h, eff_scale) = resolve_dimensions(&tl, opts);
    let scenes = prepare_timeline(&tl, base_dir, eff_scale, out_w, out_h, opts.sandbox_root, font_ctx)?;

    let timestamps = compute_storyboard_timestamps(&scenes, tl.duration, count);
    let mut tiles: Vec<(String, Pixmap)> = Vec::with_capacity(timestamps.len());
    let mut frames_json = Vec::with_capacity(timestamps.len());
    let mut overall = "ok";

    for at in timestamps {
        let (pm, resolved, text_samples) =
            eval_timeline_sample(&scenes, tl.duration, at, eff_scale, base_dir, true, font_ctx)?;
        let rep = crate::oracle::inspect(
            &pm,
            &resolved,
            &text_samples,
            font_ctx,
            None,
            None,
            false,
            opts.strict,
            eff_scale,
        );
        overall = engine::roll_up_status(overall, rep.status);
        tiles.push((format!("{at:.2}s [{}]", rep.status), pm));
        frames_json.push(json!({
            "at": (at * 1000.0).round() / 1000.0,
            "status": rep.status,
            "diagnostics": rep.diagnostics,
        }));
    }

    let title = format!("Storyboard ({}x{}, {}fps, {:.2}s)", out_w, out_h, tl.fps, tl.duration);
    let sheet_path = engine::save_contact_sheet(&tiles, &title, output, opts.quality, font_ctx)?;
    Ok(json!({
        "status": overall,
        "storyboard": sheet_path,
        "size": [out_w, out_h],
        "duration": (tl.duration * 1000.0).round() / 1000.0,
        "frames": frames_json,
    }))
}

/// Export full animation in parallel via `std::thread::scope` to `.mp4`, `.webm`, `.gif`, or PNG sequence.
pub fn export_timeline(
    src: &str,
    base_dir: &Path,
    output: &Path,
    opts: &AnimateOptions<'_>,
    font_ctx: &mut FontCtx,
) -> Result<Value, String> {
    let t0 = Instant::now();
    let empty = HashMap::new();
    let tl = parse_timeline(src, opts.vars.unwrap_or(&empty))?;
    let fps = opts.fps_override.unwrap_or(tl.fps).clamp(1, 120);
    let shutter = opts.shutter_override.unwrap_or(tl.shutter).clamp(0.0, 1.0);
    let samples = opts.samples_override.unwrap_or(tl.samples).clamp(1, 16) as usize;
    let (out_w, out_h, eff_scale) = resolve_dimensions(&tl, opts);

    let total_frames = ((tl.duration * fps as f32).ceil() as usize).max(1);
    let scenes = prepare_timeline(&tl, base_dir, eff_scale, out_w, out_h, opts.sandbox_root, font_ctx)?;

    let auto_workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 8);
    let workers = if opts.jobs > 0 { opts.jobs.clamp(1, 16) } else { auto_workers }.min(total_frames);

    let ext = output
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_png_seq = ext == "png" || ext.is_empty() || output.is_dir();

    if is_png_seq {
        let pattern = resolve_png_seq_pattern(output)?;
        export_png_sequence(
            &scenes,
            tl.duration,
            total_frames,
            fps,
            shutter,
            samples,
            eff_scale,
            opts.quality,
            base_dir,
            &pattern,
            workers,
            font_ctx,
        )?;
    } else {
        if let Some(parent) = output.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("failed creating output dir '{}': {e}", parent.display()))?;
            }
        }
        export_via_ffmpeg(
            &scenes,
            tl.duration,
            total_frames,
            out_w,
            out_h,
            fps,
            shutter,
            samples,
            eff_scale,
            base_dir,
            output,
            &ext,
            workers,
            font_ctx,
        )?;
    }

    let elapsed_ms = t0.elapsed().as_millis() as u64;
    let render_fps = if elapsed_ms > 0 {
        ((total_frames as f64 * 1000.0 / elapsed_ms as f64) * 10.0).round() / 10.0
    } else {
        0.0
    };
    Ok(json!({
        "status": "ok",
        "output": output.display().to_string(),
        "size": [out_w, out_h],
        "fps": fps,
        "duration": (tl.duration * 1000.0).round() / 1000.0,
        "frames": total_frames,
        "workers": workers,
        "elapsed_ms": elapsed_ms,
        "render_fps": render_fps,
    }))
}

fn resolve_png_seq_pattern(output: &Path) -> Result<String, String> {
    let raw = output.to_string_lossy();
    if raw.contains("{frame}") || raw.contains("%04d") {
        if let Some(parent) = output.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("failed creating '{}': {e}", parent.display()))?;
            }
        }
        return Ok(raw.into_owned());
    }
    if output.extension().is_none() || output.is_dir() {
        std::fs::create_dir_all(output)
            .map_err(|e| format!("failed creating '{}': {e}", output.display()))?;
        return Ok(output.join("frame_{frame}.png").to_string_lossy().into_owned());
    }
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed creating '{}': {e}", parent.display()))?;
        }
    }
    let stem = output.file_stem().and_then(|s| s.to_str()).unwrap_or("frame");
    let dir = output.parent().unwrap_or_else(|| Path::new("."));
    Ok(dir.join(format!("{stem}_{{frame}}.png")).to_string_lossy().into_owned())
}

#[allow(clippy::too_many_arguments)]
fn export_png_sequence(
    scenes: &[PreparedScene],
    total_dur: f32,
    total_frames: usize,
    fps: u32,
    shutter: f32,
    samples: usize,
    eff_scale: f32,
    quality: u8,
    base_dir: &Path,
    pattern: &str,
    workers: usize,
    main_fc: &mut FontCtx,
) -> Result<(), String> {
    if workers <= 1 {
        for f in 0..total_frames {
            let t = f as f32 / fps as f32;
            let pm = render_frame_shutter(scenes, total_dur, t, fps, shutter, samples, eff_scale, base_dir, main_fc)?;
            let tag = format!("{:04}", f + 1);
            let fp = PathBuf::from(pattern.replace("{frame}", &tag).replace("%04d", &tag));
            render::save_pixmap_with_quality(&pm, &fp, quality)?;
        }
        return Ok(());
    }

    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    let next_ref = &next_idx;
    std::thread::scope(|s| -> Result<(), String> {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            handles.push(s.spawn(move || -> Result<(), String> {
                let mut fc = FontCtx::new();
                loop {
                    let f = next_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if f >= total_frames {
                        break;
                    }
                    let t = f as f32 / fps as f32;
                    let pm = render_frame_shutter(
                        scenes, total_dur, t, fps, shutter, samples, eff_scale, base_dir, &mut fc,
                    )?;
                    let tag = format!("{:04}", f + 1);
                    let fp = PathBuf::from(pattern.replace("{frame}", &tag).replace("%04d", &tag));
                    render::save_pixmap_with_quality(&pm, &fp, quality)?;
                }
                Ok(())
            }));
        }
        for h in handles {
            h.join().map_err(|_| "render worker panicked".to_string())??;
        }
        Ok(())
    })
}

#[allow(clippy::too_many_arguments)]
fn export_via_ffmpeg(
    scenes: &[PreparedScene],
    total_dur: f32,
    total_frames: usize,
    w: u32,
    h: u32,
    fps: u32,
    shutter: f32,
    samples: usize,
    eff_scale: f32,
    base_dir: &Path,
    output: &Path,
    ext: &str,
    workers: usize,
    main_fc: &mut FontCtx,
) -> Result<(), String> {
    let mut child = spawn_ffmpeg(output, ext, w, h, fps)?;
    let mut stdin = child.stdin.take().ok_or("failed opening ffmpeg stdin")?;
    let frame_bytes = (w * h * 4) as usize;

    let pipe_res: Result<(), String> = if workers <= 1 {
        let mut buf = vec![0u8; frame_bytes];
        for f in 0..total_frames {
            let t = f as f32 / fps as f32;
            let pm = render_frame_shutter(scenes, total_dur, t, fps, shutter, samples, eff_scale, base_dir, main_fc)?;
            pack_pixmap_rgba_into(&pm, &mut buf);
            stdin
                .write_all(&buf)
                .map_err(|e| format!("failed piping frame {f} to ffmpeg: {e}"))?;
        }
        Ok(())
    } else {
        std::thread::scope(|s| -> Result<(), String> {
            let (tx_done, rx_done) = mpsc::channel::<(usize, usize, Result<Vec<u8>, String>)>();
            let mut job_txs = Vec::with_capacity(workers);
            for wid in 0..workers {
                let (jtx, jrx) = mpsc::channel::<(usize, Vec<u8>)>();
                job_txs.push(jtx);
                let tx_d = tx_done.clone();
                s.spawn(move || {
                    let mut fc = FontCtx::new();
                    while let Ok((f, mut buf)) = jrx.recv() {
                        let t = f as f32 / fps as f32;
                        let res = render_frame_shutter(
                            scenes, total_dur, t, fps, shutter, samples, eff_scale, base_dir, &mut fc,
                        )
                        .map(|pm| {
                            pack_pixmap_rgba_into(&pm, &mut buf);
                            buf
                        });
                        if tx_d.send((wid, f, res)).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(tx_done);

            let window = (workers * 2).max(2);
            let mut free_bufs: Vec<Vec<u8>> = (0..window + workers).map(|_| vec![0u8; frame_bytes]).collect();
            let mut next_dispatch = 0usize;
            let mut next_write = 0usize;
            let mut in_flight = 0usize;
            let mut parked: Vec<usize> = Vec::new();
            let mut ready: BTreeMap<usize, Vec<u8>> = BTreeMap::new();

            for (wid, jtx) in job_txs.iter().enumerate() {
                if next_dispatch < total_frames {
                    let buf = free_bufs.pop().unwrap_or_else(|| vec![0u8; frame_bytes]);
                    let _ = jtx.send((next_dispatch, buf));
                    next_dispatch += 1;
                    in_flight += 1;
                } else {
                    parked.push(wid);
                }
            }

            let mut first_err: Option<String> = None;
            while in_flight > 0 {
                let Ok((wid, f, res)) = rx_done.recv() else { break };
                in_flight -= 1;
                match res {
                    Ok(buf) if first_err.is_none() => {
                        ready.insert(f, buf);
                        while let Some(ordered) = ready.remove(&next_write) {
                            if let Err(e) = stdin.write_all(&ordered) {
                                first_err = Some(format!("failed piping frame to ffmpeg: {e}"));
                                break;
                            }
                            free_bufs.push(ordered);
                            next_write += 1;
                        }
                    }
                    Err(e) if first_err.is_none() => first_err = Some(e),
                    _ => {}
                }
                if first_err.is_none() {
                    parked.push(wid);
                    while next_dispatch < total_frames && next_dispatch < next_write + window {
                        let Some(pw) = parked.pop() else { break };
                        let buf = free_bufs.pop().unwrap_or_else(|| vec![0u8; frame_bytes]);
                        let _ = job_txs[pw].send((next_dispatch, buf));
                        next_dispatch += 1;
                        in_flight += 1;
                    }
                }
            }
            drop(job_txs);
            if let Some(e) = first_err { Err(e) } else { Ok(()) }
        })
    };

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
    Ok(())
}

/// Pack premultiplied `Pixmap` into a pre-allocated straight-RGBA buffer (zero heap alloc per frame).
fn pack_pixmap_rgba_into(pm: &Pixmap, dst: &mut [u8]) {
    for (chunk, p) in dst.as_chunks_mut::<4>().0.iter_mut().zip(pm.pixels().iter()) {
        let a = p.alpha();
        if a == 255 {
            chunk[0] = p.red();
            chunk[1] = p.green();
            chunk[2] = p.blue();
            chunk[3] = 255;
        } else if a == 0 {
            chunk[0] = 0;
            chunk[1] = 0;
            chunk[2] = 0;
            chunk[3] = 0;
        } else {
            let inv = 255.0 / a as f32;
            chunk[0] = (p.red() as f32 * inv).min(255.0) as u8;
            chunk[1] = (p.green() as f32 * inv).min(255.0) as u8;
            chunk[2] = (p.blue() as f32 * inv).min(255.0) as u8;
            chunk[3] = a;
        }
    }
}

fn spawn_ffmpeg(output: &Path, ext: &str, w: u32, h: u32, fps: u32) -> Result<std::process::Child, String> {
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
    match ext {
        "mp4" | "mov" => {
            cmd.args([
                "-c:v", "libx264",
                "-pix_fmt", "yuv420p",
                "-preset", "medium",
                "-crf", "18",
                "-movflags", "+faststart",
            ]);
        }
        "webm" => {
            cmd.args(["-c:v", "libvpx-vp9", "-pix_fmt", "yuv420p", "-b:v", "0", "-crf", "30"]);
        }
        "gif" => {
            cmd.args([
                "-vf",
                "split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=sierra2_4a",
            ]);
        }
        other => {
            return Err(format!(
                "unsupported animation output '.{other}' (expected .mp4, .webm, .gif, .png, or directory)"
            ));
        }
    }
    cmd.arg(output)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    cmd.spawn().map_err(|e| {
        format!("failed spawning ffmpeg (install ffmpeg or export PNG sequence): {e}")
    })
}

// ============================================================================
// 6. Lightweight Token & Time Parsing Helpers
// ============================================================================

fn unquote_val(s: &str) -> String {
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        s[1..s.len() - 1]
            .replace("\\n", "\n")
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
    } else {
        s.to_string()
    }
}

fn looks_like_duration(tok: &str) -> bool {
    let s = tok.strip_suffix("ms").or_else(|| tok.strip_suffix('s')).unwrap_or(tok);
    !s.is_empty() && s.parse::<f32>().is_ok()
}

fn parse_seconds(raw: &str, line_no: usize) -> Result<f32, String> {
    let s = raw.trim();
    if let Some(ms) = s.strip_suffix("ms") {
        let v = ms.parse::<f32>().map_err(|_| format!("line {line_no}: invalid time '{raw}'"))?;
        Ok(v / 1000.0)
    } else {
        let sec = s.strip_suffix('s').unwrap_or(s);
        sec.parse::<f32>().map_err(|_| format!("line {line_no}: invalid time '{raw}'"))
    }
}

fn parse_time_window(raw: &str, scene_dur: f32, line_no: usize) -> Result<(f32, f32), String> {
    if let Some((a, b)) = raw.split_once("..") {
        let t0 = if a.trim().is_empty() { 0.0 } else { parse_seconds(a, line_no)? };
        let t1 = if b.trim().is_empty() { scene_dur } else { parse_seconds(b, line_no)? };
        Ok((t0.max(0.0), t1.max(t0)))
    } else {
        let t0 = parse_seconds(raw, line_no)?.max(0.0);
        Ok((t0, scene_dur))
    }
}

fn parse_f32(v: &str, name: &str, line_no: usize) -> Result<f32, String> {
    v.trim()
        .parse::<f32>()
        .map_err(|_| format!("line {line_no}: invalid {name} '{v}'"))
}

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
            let after = rest.as_bytes().get(hex_len).copied();
            let is_hex = matches!(hex_len, 3 | 6 | 8)
                && matches!(
                    after,
                    None | Some(b' ') | Some(b'\t') | Some(b',') | Some(b')') | Some(b':') | Some(b'-')
                );
            if prev_ws && !is_hex {
                return &line[..i];
            }
        }
    }
    line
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

fn split_tokens(s: &str) -> Vec<String> {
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

fn split_top_commas(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut paren = 0usize;
    for (i, ch) in s.char_indices() {
        match ch {
            '(' => paren += 1,
            ')' if paren > 0 => paren -= 1,
            ',' if paren == 0 => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    let last = s[start..].trim();
    if !last.is_empty() {
        out.push(last);
    }
    out
}

// ============================================================================
// 7. Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_physics_converges_and_overshoots() {
        let underdamped = Ease::Spring { stiffness: 220.0, damping: 16.0, mass: 1.0 };
        assert_eq!(underdamped.eval(0.0), 0.0);
        assert_eq!(underdamped.eval(1.0), 1.0);
        let peak = (1..100).map(|i| underdamped.eval(i as f32 / 100.0)).fold(0.0f32, f32::max);
        assert!(peak > 1.02 && peak < 1.35, "expected realistic spring overshoot, got {peak}");

        let critical = Ease::Spring { stiffness: 100.0, damping: 20.0, mass: 1.0 };
        assert_eq!(critical.eval(0.0), 0.0);
        assert_eq!(critical.eval(1.0), 1.0);
        let mut prev = 0.0f32;
        for i in 1..=100 {
            let v = critical.eval(i as f32 / 100.0);
            assert!(v >= prev - 1e-4 && v <= 1.001, "critically damped should be monotone: {prev} -> {v}");
            prev = v;
        }
    }

    #[test]
    fn cubic_bezier_solver_matches_endpoints_and_curves() {
        let linear = Ease::parse("cubic-bezier(0,0,1,1)").unwrap();
        for i in 0..=10 {
            let t = i as f32 / 10.0;
            assert!((linear.eval(t) - t).abs() < 1e-4);
        }
        let ease_out = Ease::parse("cubic-bezier(0.16, 1, 0.3, 1)").unwrap();
        assert_eq!(ease_out.eval(0.0), 0.0);
        assert_eq!(ease_out.eval(1.0), 1.0);
        assert!(ease_out.eval(0.3) > 0.65, "fast ease-out should pass 0.65 by t=0.3");

        let overshoot = Ease::parse("cubic-bezier(0.34, 1.56, 0.64, 1)").unwrap();
        let max_v = (1..100).map(|i| overshoot.eval(i as f32 / 100.0)).fold(0.0f32, f32::max);
        assert!(max_v > 1.05, "overshoot bezier should exceed 1.0, got {max_v}");
    }

    #[test]
    fn parse_timeline_with_scenes_stagger_camera_and_wipe() {
        let dsl = r#"
let brand = "PICTA"
timeline 640x360 fps=24 shutter=0.5 #0b0d12
  scene "Intro" 1.5s camera=ken-burns(1.0->1.06, -12, -6)
    col @center gap=12 align=center stagger=0.15s
      text "{{brand}}" size=48 bold color=#f8fafc anim=rise(0.4s, spring(240,18), 30)
      text "Pure-Rust Motion" size=18 color=#cbd5e1 anim=wipe-right(0.4s, expo-out)
  scene "Outro" 1.2s transition=crossfade(0.3s) ease=quint-out
    text "Done" @center size=40 color=#38bdf8 anim=pop(0.35s) exit=fade(0.2s)
"#;
        assert!(is_timeline_dsl(dsl));
        let tl = parse_timeline(dsl, &HashMap::new()).expect("parse timeline");
        assert_eq!((tl.width, tl.height, tl.fps), (640, 360, 24));
        assert!((tl.shutter - 0.5).abs() < 1e-4);
        assert_eq!(tl.scenes.len(), 2);
        // Second scene overlaps first by 0.3s: total = 1.5 + 1.2 - 0.3 = 2.4s
        assert!((tl.duration - 2.4).abs() < 1e-3, "got duration {}", tl.duration);
        assert!(tl.scenes[0].static_dsl.contains("PICTA"));
        assert!(tl.scenes[0].static_dsl.contains("col clip"));
        // Stagger delayed second child by 0.15s
        let mut ins: Vec<f32> = tl.scenes[0].motions_by_line.values().map(|m| m.in_t).collect();
        ins.sort_by(|a, b| a.total_cmp(b));
        assert!(ins.iter().any(|&v| (v - 0.15).abs() < 1e-3), "expected 0.15s stagger in {ins:?}");
    }

    #[test]
    fn layout_once_render_and_storyboard_work() {
        let dsl = r#"
timeline 320x180 fps=15 shutter=0.5 #0f172a
  scene "A" 0.8s camera=zoom(1.0->1.05)
    col @center gap=8 align=center stagger=0.1s
      text "Hello Motion" size=28 bold color=#f8fafc anim=rise(0.3s, spring)
      text "Fast Layout-Once" size=14 color=#94a3b8 anim=wipe-right(0.3s)
  scene "B" 0.8s transition=slide-left(0.25s)
    text "Scene Two" @center size=30 bold color=#38bdf8 anim=pop(0.3s)
"#;
        let mut fc = FontCtx::new_fallback_only();
        let opts = AnimateOptions { jobs: 2, ..AnimateOptions::default() };

        // Single timestamp --at
        let (rep, pm0) = render_timeline_at(dsl, Path::new("."), 0.4, None, &opts, &mut fc).unwrap();
        assert_eq!(pm0.width(), 320);
        assert_eq!(pm0.height(), 180);
        assert_ne!(rep.status, "error");

        // Verify animation actually changes pixels across time (t=0.05 vs t=0.45)
        let (_, pm_early) = render_timeline_at(dsl, Path::new("."), 0.05, None, &opts, &mut fc).unwrap();
        let (_, pm_mid) = render_timeline_at(dsl, Path::new("."), 0.45, None, &opts, &mut fc).unwrap();
        assert_ne!(pm_early.data(), pm_mid.data(), "animated frames should differ");

        // Verify shutter supersampling & storyboard generation into temp dir
        let tmp = std::env::temp_dir().join(format!("picta_motion_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let sb_path = tmp.join("storyboard.png");
        let sb_val = render_timeline_storyboard(dsl, Path::new("."), 4, &sb_path, &opts, &mut fc).unwrap();
        assert!(sb_path.exists());
        assert_eq!(sb_val["frames"].as_array().unwrap().len(), 4);

        // Parallel PNG sequence export
        let seq_dir = tmp.join("seq");
        let seq_val = export_timeline(dsl, Path::new("."), &seq_dir, &opts, &mut fc).unwrap();
        assert_eq!(seq_val["status"], "ok");
        assert!(seq_dir.join("frame_0001.png").exists());

        // End-to-end ffmpeg MP4 & GIF export when ffmpeg is available
        if Command::new("ffmpeg").arg("-version").output().map(|o| o.status.success()).unwrap_or(false) {
            let mp4 = tmp.join("out.mp4");
            let mp4_val = export_timeline(dsl, Path::new("."), &mp4, &opts, &mut fc).unwrap();
            assert_eq!(mp4_val["status"], "ok");
            assert!(std::fs::metadata(&mp4).map(|m| m.len() > 1000).unwrap_or(false));

            let gif = tmp.join("out.gif");
            let gif_val = export_timeline(dsl, Path::new("."), &gif, &opts, &mut fc).unwrap();
            assert_eq!(gif_val["status"], "ok");
            assert!(std::fs::metadata(&gif).map(|m| m.len() > 500).unwrap_or(false));
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn centered_shutter_motion_blur_differs_from_crisp_frame() {
        let dsl = r#"
timeline 240x120 fps=24 shutter=0.8 samples=5 #0b0d12
  scene "Slide" 1.0s
    rect @center w=60 h=40 bg=#38bdf8 r=6 anim=slide-left(0.5s, linear, 120)
"#;
        let mut fc = FontCtx::new_fallback_only();
        let tl = parse_timeline(dsl, &HashMap::new()).unwrap();
        let scenes = prepare_timeline(&tl, Path::new("."), 1.0, 240, 120, None, &mut fc).unwrap();
        let crisp = render_frame_shutter(&scenes, tl.duration, 0.25, 24, 0.0, 1, 1.0, Path::new("."), &mut fc).unwrap();
        let blurred = render_frame_shutter(&scenes, tl.duration, 0.25, 24, 0.8, 5, 1.0, Path::new("."), &mut fc).unwrap();
        assert_ne!(crisp.data(), blurred.data(), "centered shutter should temporally blur moving rect");
    }

    #[test]
    fn storyboard_timestamps_avoid_transition_slivers_and_empty_zero() {
        let dsl = r#"
timeline 320x180 fps=30 #0a0c10
  scene "S1" 1.8s
    text "One" @center size=24 color=#fff anim=rise(0.4s)
  scene "S2" 1.8s transition=slide-left(0.35s)
    text "Two" @center size=24 color=#fff anim=rise(0.4s)
  scene "S3" 1.8s transition=crossfade(0.35s)
    text "Three" @center size=24 color=#fff anim=rise(0.4s)
"#;
        let mut fc = FontCtx::new_fallback_only();
        let tl = parse_timeline(dsl, &HashMap::new()).unwrap();
        let scenes = prepare_timeline(&tl, Path::new("."), 1.0, 320, 180, None, &mut fc).unwrap();
        let ts = compute_storyboard_timestamps(&scenes, tl.duration, 6);
        assert_eq!(ts.len(), 6);
        assert!(ts[0] > 0.1, "first storyboard tile should skip empty t=0 frame, got {}", ts[0]);
        for &t in &ts {
            for i in 1..scenes.len() {
                let sa = &scenes[i - 1].spec;
                let sb = &scenes[i].spec;
                assert!(
                    t < sb.start || t > sa.end,
                    "storyboard timestamp {t} landed inside transition [{}, {}]",
                    sb.start,
                    sa.end
                );
            }
        }
    }
}
