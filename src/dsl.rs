use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const TRANSPARENT: Self = Self { r: 0, g: 0, b: 0, a: 0 };
    pub const WHITE: Self = Self { r: 255, g: 255, b: 255, a: 255 };

    pub fn parse(s: &str) -> Result<Self, String> {
        let hex = s.strip_prefix('#').ok_or_else(|| format!("invalid color '{s}', expected #hex"))?;
        let (r, g, b, a) = match hex.len() {
            3 => (
                u8::from_str_radix(&hex[0..1], 16).map_err(|_| format!("bad hex '{s}'"))? * 17,
                u8::from_str_radix(&hex[1..2], 16).map_err(|_| format!("bad hex '{s}'"))? * 17,
                u8::from_str_radix(&hex[2..3], 16).map_err(|_| format!("bad hex '{s}'"))? * 17,
                255,
            ),
            6 => (
                u8::from_str_radix(&hex[0..2], 16).map_err(|_| format!("bad hex '{s}'"))?,
                u8::from_str_radix(&hex[2..4], 16).map_err(|_| format!("bad hex '{s}'"))?,
                u8::from_str_radix(&hex[4..6], 16).map_err(|_| format!("bad hex '{s}'"))?,
                255,
            ),
            8 => (
                u8::from_str_radix(&hex[0..2], 16).map_err(|_| format!("bad hex '{s}'"))?,
                u8::from_str_radix(&hex[2..4], 16).map_err(|_| format!("bad hex '{s}'"))?,
                u8::from_str_radix(&hex[4..6], 16).map_err(|_| format!("bad hex '{s}'"))?,
                u8::from_str_radix(&hex[6..8], 16).map_err(|_| format!("bad hex '{s}'"))?,
            ),
            _ => return Err(format!("invalid hex color '{s}' (use #rgb, #rrggbb, or #rrggbbaa)")),
        };
        Ok(Self { r, g, b, a })
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Edges {
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub left: f32,
}

impl Edges {
    pub fn parse(s: &str) -> Result<Self, String> {
        let parts: Vec<f32> = s
            .split(',')
            .map(|p| p.trim().parse::<f32>().map_err(|_| format!("invalid edge value '{s}'")))
            .collect::<Result<_, _>>()?;
        match parts.as_slice() {
            [a] => Ok(Self { top: *a, right: *a, bottom: *a, left: *a }),
            [v, h] => Ok(Self { top: *v, right: *h, bottom: *v, left: *h }),
            [t, r, b, l] => Ok(Self { top: *t, right: *r, bottom: *b, left: *l }),
            _ => Err(format!("invalid edges '{s}' (expected 1, 2, or 4 numbers)")),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Background {
    Solid(Color),
    LinearGrad {
        colors: Vec<Color>,
        angle_deg: f32,
    },
}

impl Background {
    pub fn parse(s: &str) -> Result<Self, String> {
        let trimmed = s.trim();
        if let Some(inner) = trimmed.strip_prefix("grad(").and_then(|v| v.strip_suffix(')')) {
            let normalized = inner.replace("->", ",");
            let parts: Vec<&str> = normalized
                .split(',')
                .map(|p| p.trim())
                .filter(|p| !p.is_empty())
                .collect();
            if parts.len() < 2 {
                return Err(format!("invalid gradient '{s}', need at least 2 colors"));
            }
            let mut angle_deg = 135.0f32;
            let color_parts = if let Some(last) = parts.last() {
                if !last.starts_with('#') {
                    let deg_str = last.strip_suffix("deg").unwrap_or(last).trim();
                    angle_deg = deg_str
                        .parse::<f32>()
                        .map_err(|_| format!("invalid gradient angle '{last}'"))?;
                    &parts[..parts.len() - 1]
                } else {
                    &parts[..]
                }
            } else {
                &parts[..]
            };
            if color_parts.len() < 2 {
                return Err(format!("invalid gradient '{s}', need at least 2 colors"));
            }
            let colors: Vec<Color> = color_parts
                .iter()
                .map(|c| Color::parse(c))
                .collect::<Result<_, _>>()?;
            return Ok(Self::LinearGrad { colors, angle_deg });
        }
        Color::parse(trimmed).map(Self::Solid)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Anchor {
    TopLeft,
    TopCenter,
    TopRight,
    Left,
    Center,
    Right,
    BottomLeft,
    BottomCenter,
    BottomRight,
    Fill,
    Auto,
    AutoTop,
    AutoBottom,
    AutoLeft,
    AutoRight,
}

impl Anchor {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "top-left" | "top_left" => Ok(Self::TopLeft),
            "top-center" | "top_center" | "top" => Ok(Self::TopCenter),
            "top-right" | "top_right" => Ok(Self::TopRight),
            "left" | "center-left" => Ok(Self::Left),
            "center" => Ok(Self::Center),
            "right" | "center-right" => Ok(Self::Right),
            "bottom-left" | "bottom_left" => Ok(Self::BottomLeft),
            "bottom-center" | "bottom_center" | "bottom" => Ok(Self::BottomCenter),
            "bottom-right" | "bottom_right" => Ok(Self::BottomRight),
            "fill" => Ok(Self::Fill),
            "auto" => Ok(Self::Auto),
            "auto-top" | "auto_top" => Ok(Self::AutoTop),
            "auto-bottom" | "auto_bottom" => Ok(Self::AutoBottom),
            "auto-left" | "auto_left" => Ok(Self::AutoLeft),
            "auto-right" | "auto_right" => Ok(Self::AutoRight),
            _ => Err(format!("unknown anchor '@{s}'")),
        }
    }

    pub fn is_auto(self) -> bool {
        matches!(
            self,
            Self::Auto | Self::AutoTop | Self::AutoBottom | Self::AutoLeft | Self::AutoRight
        )
    }

    pub fn auto_candidates(self) -> &'static [Anchor] {
        const ALL: &[Anchor] = &[
            Anchor::TopLeft,
            Anchor::TopCenter,
            Anchor::TopRight,
            Anchor::Left,
            Anchor::Center,
            Anchor::Right,
            Anchor::BottomLeft,
            Anchor::BottomCenter,
            Anchor::BottomRight,
        ];
        const TOP: &[Anchor] = &[Anchor::TopLeft, Anchor::TopCenter, Anchor::TopRight];
        const BOTTOM: &[Anchor] = &[Anchor::BottomLeft, Anchor::BottomCenter, Anchor::BottomRight];
        const LEFT: &[Anchor] = &[Anchor::TopLeft, Anchor::Left, Anchor::BottomLeft];
        const RIGHT: &[Anchor] = &[Anchor::TopRight, Anchor::Right, Anchor::BottomRight];
        match self {
            Self::Auto => ALL,
            Self::AutoTop => TOP,
            Self::AutoBottom => BOTTOM,
            Self::AutoLeft => LEFT,
            Self::AutoRight => RIGHT,
            _ => &[],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Auto,
    Center,
    Top,
    Bottom,
    Left,
    Right,
}

impl Focus {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(Self::Auto),
            "center" => Ok(Self::Center),
            "top" => Ok(Self::Top),
            "bottom" => Ok(Self::Bottom),
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            _ => Err(format!("unknown focus '{s}' (expected auto|center|top|bottom|left|right)")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Top,
    Bottom,
    Left,
    Right,
}

impl Direction {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "top" => Ok(Self::Top),
            "bottom" => Ok(Self::Bottom),
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            _ => Err(format!("unknown direction '{s}' (expected top|bottom|left|right)")),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Dim {
    Px(f32),
    Pct(f32),
}

impl Dim {
    pub fn parse(v: &str, name: &str, line_no: usize) -> Result<Self, String> {
        if let Some(p) = v.strip_suffix('%') {
            let n = parse_f32(p, name, line_no)?;
            Ok(Self::Pct(n / 100.0))
        } else {
            Ok(Self::Px(parse_f32(v, name, line_no)?))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Start,
    Center,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Justify {
    Start,
    Center,
    End,
    Between,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    Cover,
    Contain,
    Fill,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextColor {
    Fixed(Color),
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontWeight {
    Thin,
    Light,
    Regular,
    Medium,
    Semibold,
    Bold,
    Black,
}

impl FontWeight {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "thin" | "100" | "200" => Ok(Self::Thin),
            "light" | "300" => Ok(Self::Light),
            "regular" | "normal" | "400" => Ok(Self::Regular),
            "medium" | "500" => Ok(Self::Medium),
            "semibold" | "semi-bold" | "600" => Ok(Self::Semibold),
            "bold" | "700" => Ok(Self::Bold),
            "black" | "heavy" | "800" | "900" => Ok(Self::Black),
            _ => Err(format!(
                "unknown weight '{s}' (expected thin|light|regular|medium|semibold|bold|black)"
            )),
        }
    }

    pub fn to_u16(self) -> u16 {
        match self {
            Self::Thin => 200,
            Self::Light => 300,
            Self::Regular => 400,
            Self::Medium => 500,
            Self::Semibold => 600,
            Self::Bold => 700,
            Self::Black => 900,
        }
    }

    pub fn is_bold(self) -> bool {
        self.to_u16() >= 600
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlendKind {
    Normal,
    Multiply,
    Screen,
    Overlay,
    SoftLight,
}

impl BlendKind {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "normal" => Ok(Self::Normal),
            "multiply" => Ok(Self::Multiply),
            "screen" => Ok(Self::Screen),
            "overlay" => Ok(Self::Overlay),
            "soft-light" | "soft_light" | "softlight" => Ok(Self::SoftLight),
            _ => Err(format!(
                "unknown blend '{s}' (expected normal|multiply|screen|overlay|soft-light)"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaskShape {
    Circle,
    Arch,
    Pill,
}

impl MaskShape {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "circle" => Ok(Self::Circle),
            "arch" => Ok(Self::Arch),
            "pill" => Ok(Self::Pill),
            _ => Err(format!("unknown mask '{s}' (expected circle|arch|pill)")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    Mac,
    Browser,
    Phone,
}

impl FrameKind {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "mac" | "window" => Ok(Self::Mac),
            "browser" | "web" => Ok(Self::Browser),
            "phone" | "mobile" => Ok(Self::Phone),
            _ => Err(format!("unknown frame '{s}' (expected mac|browser|phone)")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealStyle {
    Baiwen,
    Zhuwen,
}

impl SealStyle {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "baiwen" | "solid" | "filled" => Ok(Self::Baiwen),
            "zhuwen" | "outline" | "hollow" => Ok(Self::Zhuwen),
            _ => Err(format!("unknown seal style '{s}' (expected baiwen|zhuwen)")),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Filter {
    Blur(f32),
    Dim(f32),
    Tint(Color, f32),
    Opacity(f32),
    Round(f32),
    Grayscale,
    Scrim(Option<f32>),
    Fade {
        dir: Direction,
        span: f32,
        color: Option<Color>,
    },
    Glass(f32),
    Shadow {
        dx: f32,
        dy: f32,
        blur: f32,
        color: Color,
    },
    Grain(f32),
    Duotone(Color, Color),
    Vignette(f32),
    Contrast(f32),
    Saturate(f32),
    Warmth(f32),
    Mask(MaskShape),
    Frame {
        kind: FrameKind,
        bg: Option<Color>,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct Border {
    pub color: Color,
    pub width: f32,
}

#[derive(Debug, Clone)]
pub struct CommonProps {
    pub w: Option<Dim>,
    pub h: Option<Dim>,
    pub max_w: Option<Dim>,
    pub max_h: Option<Dim>,
    pub grow: f32,
    pub anchor: Option<Anchor>,
    pub margin: Edges,
    pub blend: BlendKind,
    pub rotate: f32,
    pub filters: Vec<Filter>,
}

impl Default for CommonProps {
    fn default() -> Self {
        Self {
            w: None,
            h: None,
            max_w: None,
            max_h: None,
            grow: 0.0,
            anchor: None,
            margin: Edges::default(),
            blend: BlendKind::Normal,
            rotate: 0.0,
            filters: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BoxProps {
    pub pad: Edges,
    pub gap: f32,
    pub align: Align,
    pub justify: Justify,
    pub bg: Option<Background>,
    pub radius: f32,
    pub border: Option<Border>,
    pub clip: bool,
}

impl Default for BoxProps {
    fn default() -> Self {
        Self {
            pad: Edges::default(),
            gap: 0.0,
            align: Align::Start,
            justify: Justify::Start,
            bg: None,
            radius: 0.0,
            border: None,
            clip: false,
        }
    }
}

#[derive(Debug, Clone)]
pub enum NodeKind {
    Col(BoxProps),
    Row(BoxProps),
    Rect(BoxProps),
    Img {
        src: String,
        fit: Fit,
        focus: Focus,
    },
    Text {
        content: String,
        size: f32,
        min_size: f32,
        fit: bool,
        balance: bool,
        vertical: bool,
        pangu: bool,
        color: TextColor,
        accent: Option<Color>,
        mark: Option<Color>,
        stroke: Option<(Color, f32)>,
        outline_only: bool,
        weight: FontWeight,
        serif: bool,
        tracking: f32,
        align: Align,
        font: Option<String>,
        line_height: f32,
    },
    Icon {
        path: String,
        size: f32,
        color: TextColor,
        stroke: f32,
        fill: bool,
    },
    Sparkline {
        values: Vec<f32>,
        color: Color,
        fill: Option<Color>,
        stroke: f32,
        dots: bool,
        smooth: bool,
    },
    Bar {
        value: f32,
        color: Background,
        track: Color,
        radius: f32,
    },
    Qr {
        content: String,
        size: f32,
        color: Color,
        bg: Option<Color>,
        dots: bool,
        quiet: u32,
        radius: f32,
    },
    Seal {
        content: String,
        size: f32,
        color: Color,
        style: SealStyle,
        radius: f32,
        rough: bool,
    },
}

#[derive(Debug, Clone)]
pub struct Node {
    pub id: String,
    pub line: usize,
    pub kind: NodeKind,
    pub common: CommonProps,
    pub children: Vec<Node>,
}

#[derive(Debug, Clone)]
pub struct Document {
    pub width: u32,
    pub height: u32,
    pub background: Background,
    pub children: Vec<Node>,
}

impl Document {
    /// Uniformly scale every pixel dimension, font size, radius, margin, and filter radius
    /// for crisp Retina (`--scale 2`) / high-DPI rendering with identical proportions.
    pub fn scale_by(&mut self, s: f32) {
        if (s - 1.0).abs() < 1e-4 || s <= 0.0 {
            return;
        }
        self.width = ((self.width as f32 * s).round() as u32).clamp(1, 8192);
        self.height = ((self.height as f32 * s).round() as u32).clamp(1, 8192);
        for c in &mut self.children {
            scale_node(c, s);
        }
    }
}

fn scale_dim(d: &mut Option<Dim>, s: f32) {
    if let Some(Dim::Px(v)) = d {
        *v *= s;
    }
}

fn scale_edges(e: &mut Edges, s: f32) {
    e.top *= s;
    e.right *= s;
    e.bottom *= s;
    e.left *= s;
}

fn scale_box(bp: &mut BoxProps, s: f32) {
    scale_edges(&mut bp.pad, s);
    bp.gap *= s;
    if bp.radius < 900.0 {
        bp.radius *= s;
    }
    if let Some(b) = &mut bp.border {
        b.width *= s;
    }
}

fn scale_node(n: &mut Node, s: f32) {
    scale_dim(&mut n.common.w, s);
    scale_dim(&mut n.common.h, s);
    scale_dim(&mut n.common.max_w, s);
    scale_dim(&mut n.common.max_h, s);
    scale_edges(&mut n.common.margin, s);
    for f in &mut n.common.filters {
        match f {
            Filter::Blur(r) | Filter::Glass(r) => *r *= s,
            Filter::Round(r) if *r < 900.0 => *r *= s,
            Filter::Shadow { dx, dy, blur, .. } => {
                *dx *= s;
                *dy *= s;
                *blur *= s;
            }
            _ => {}
        }
    }
    match &mut n.kind {
        NodeKind::Col(bp) | NodeKind::Row(bp) | NodeKind::Rect(bp) => scale_box(bp, s),
        NodeKind::Img { .. } => {}
        NodeKind::Text { size, min_size, tracking, stroke, .. } => {
            *size *= s;
            *min_size *= s;
            *tracking *= s;
            if let Some((_, sw)) = stroke {
                *sw *= s;
            }
        }
        NodeKind::Icon { size, .. } => *size *= s,
        NodeKind::Sparkline { stroke, .. } => *stroke *= s,
        NodeKind::Bar { radius, .. } => {
            if *radius < 900.0 {
                *radius *= s;
            }
        }
        NodeKind::Qr { size, radius, .. } => {
            *size *= s;
            if *radius < 900.0 {
                *radius *= s;
            }
        }
        NodeKind::Seal { size, radius, .. } => {
            *size *= s;
            if *radius < 900.0 {
                *radius *= s;
            }
        }
    }
    for c in &mut n.children {
        scale_node(c, s);
    }
}

pub fn parse(input: &str) -> Result<Document, String> {
    let mut lines: Vec<(usize, usize, &str)> = Vec::new();
    for (idx, raw) in input.lines().enumerate() {
        let stripped = strip_comment(raw);
        let trimmed = stripped.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = raw.chars().take_while(|c| *c == ' ').count();
        if raw.starts_with('\t') {
            return Err(format!("line {}: tabs are not allowed, use spaces for indentation", idx + 1));
        }
        lines.push((idx + 1, indent, trimmed));
    }

    if lines.is_empty() {
        return Err("empty DSL document".into());
    }

    let (line_no, root_indent, root_line) = lines[0];
    if root_indent != 0 {
        return Err(format!("line {line_no}: canvas must start at column 0"));
    }
    let (width, height, background) = parse_canvas_line(root_line, line_no)?;

    let mut counters: HashMap<&'static str, usize> = HashMap::new();
    let mut cursor = 1usize;
    let children = parse_block(&lines, &mut cursor, 0, &mut counters)?;
    if cursor < lines.len() {
        return Err(format!(
            "line {}: unexpected top-level line (indent children under canvas)",
            lines[cursor].0
        ));
    }

    Ok(Document { width, height, background, children })
}

pub fn parse_size_or_preset(tok: &str) -> Result<(u32, u32), String> {
    match tok.to_ascii_lowercase().as_str() {
        "og" => Ok((1200, 630)),
        "xhs" => Ok((1080, 1440)),
        "bili" | "hd" | "16:9" => Ok((1920, 1080)),
        "square" | "ig" | "1:1" => Ok((1080, 1080)),
        "story" | "reels" | "9:16" => Ok((1080, 1920)),
        "poster" | "3:4" => Ok((900, 1200)),
        "portrait" | "4:5" => Ok((1080, 1350)),
        "wechat" => Ok((900, 383)),
        "banner" => Ok((1500, 500)),
        "a4" => Ok((1240, 1754)),
        _ => {
            let (ws, hs) = tok
                .split_once('x')
                .or_else(|| tok.split_once('X'))
                .ok_or_else(|| {
                    format!(
                        "invalid canvas size/preset '{tok}' (expected WxH or og|xhs|bili|square|story|poster|portrait|wechat|banner|a4)"
                    )
                })?;
            let w: u32 = ws.parse().map_err(|_| format!("invalid width '{ws}'"))?;
            let h: u32 = hs.parse().map_err(|_| format!("invalid height '{hs}'"))?;
            if w == 0 || h == 0 || w > 8192 || h > 8192 {
                return Err("canvas dimensions must be within 1..=8192".into());
            }
            Ok((w, h))
        }
    }
}

fn parse_canvas_line(line: &str, line_no: usize) -> Result<(u32, u32, Background), String> {
    let tokens = tokenize(line, line_no)?;
    if tokens.first().map(|s| s.as_str()) != Some("canvas") {
        return Err(format!("line {line_no}: document must begin with 'canvas WxH|preset [#bg|grad(...)]'"));
    }
    let size_tok = tokens.get(1).ok_or_else(|| format!("line {line_no}: missing canvas WxH or preset"))?;
    let (w, h) = parse_size_or_preset(size_tok).map_err(|e| format!("line {line_no}: {e}"))?;
    let mut bg = Background::Solid(Color::TRANSPARENT);
    for tok in &tokens[2..] {
        if tok.starts_with('#') || tok.starts_with("grad(") {
            bg = Background::parse(tok).map_err(|e| format!("line {line_no}: {e}"))?;
        } else if let Some(val) = tok.strip_prefix("bg=") {
            bg = Background::parse(val).map_err(|e| format!("line {line_no}: {e}"))?;
        } else {
            return Err(format!("line {line_no}: unexpected canvas token '{tok}'"));
        }
    }
    Ok((w, h, bg))
}

fn parse_block(
    lines: &[(usize, usize, &str)],
    cursor: &mut usize,
    parent_indent: usize,
    counters: &mut HashMap<&'static str, usize>,
) -> Result<Vec<Node>, String> {
    let mut out = Vec::new();
    let mut block_indent: Option<usize> = None;

    while *cursor < lines.len() {
        let (line_no, indent, text) = lines[*cursor];
        if indent <= parent_indent {
            break;
        }
        let expected = *block_indent.get_or_insert(indent);
        if indent != expected {
            return Err(format!(
                "line {line_no}: inconsistent indentation (got {indent}, expected {expected})"
            ));
        }

        let mut node = parse_node_line(text, line_no, counters)?;
        *cursor += 1;

        if *cursor < lines.len() && lines[*cursor].1 > indent {
            match node.kind {
                NodeKind::Col(_) | NodeKind::Row(_) | NodeKind::Rect(_) => {
                    node.children = parse_block(lines, cursor, indent, counters)?;
                }
                _ => {
                    return Err(format!(
                        "line {}: '{}' cannot have child nodes",
                        lines[*cursor].0, node.id
                    ));
                }
            }
        }
        out.push(node);
    }

    Ok(out)
}

fn parse_node_line(
    line: &str,
    line_no: usize,
    counters: &mut HashMap<&'static str, usize>,
) -> Result<Node, String> {
    let segments = split_pipes(line);
    let head = segments[0].trim();
    let tokens = tokenize(head, line_no)?;
    if tokens.is_empty() {
        return Err(format!("line {line_no}: empty statement"));
    }

    let tag = tokens[0].as_str();
    let mut common = CommonProps::default();
    let mut custom_id: Option<String> = None;

    for seg in &segments[1..] {
        common.filters.push(parse_filter(seg.trim(), line_no)?);
    }

    let kind = match tag {
        "col" | "row" | "rect" => {
            let mut bp = BoxProps::default();
            for tok in &tokens[1..] {
                parse_box_or_common(tok, line_no, &mut common, &mut bp, &mut custom_id)?;
            }
            match tag {
                "col" => NodeKind::Col(bp),
                "row" => NodeKind::Row(bp),
                _ => NodeKind::Rect(bp),
            }
        }
        "img" => {
            let src = tokens
                .get(1)
                .ok_or_else(|| format!("line {line_no}: img requires a quoted path"))?
                .clone();
            let mut fit = Fit::Cover;
            let mut focus = Focus::Center;
            for tok in &tokens[2..] {
                if let Some(v) = tok.strip_prefix("fit=") {
                    fit = match v {
                        "cover" => Fit::Cover,
                        "contain" => Fit::Contain,
                        "fill" => Fit::Fill,
                        _ => return Err(format!("line {line_no}: unknown fit '{v}'")),
                    };
                } else if let Some(v) = tok.strip_prefix("focus=") {
                    focus = Focus::parse(v).map_err(|e| format!("line {line_no}: {e}"))?;
                } else {
                    parse_common(tok, line_no, &mut common, &mut custom_id)?;
                }
            }
            NodeKind::Img { src, fit, focus }
        }
        "text" => {
            let content = tokens
                .get(1)
                .ok_or_else(|| format!("line {line_no}: text requires a quoted string"))?
                .clone();
            let mut size = 24.0f32;
            let mut min_size = 12.0f32;
            let mut fit = false;
            let mut balance = false;
            let mut vertical = false;
            let mut pangu = true;
            let mut color = TextColor::Fixed(Color::WHITE);
            let mut accent = None;
            let mut mark = None;
            let mut stroke: Option<(Color, f32)> = None;
            let mut outline_only = false;
            let mut weight = FontWeight::Regular;
            let mut serif = false;
            let mut tracking_px = 0.0f32;
            let mut tracking_em: Option<f32> = None;
            let mut align = Align::Start;
            let mut font = None;
            let mut line_height = 1.25f32;
            for tok in &tokens[2..] {
                if tok == "bold" {
                    weight = FontWeight::Bold;
                } else if tok == "light" {
                    weight = FontWeight::Light;
                } else if tok == "serif" {
                    serif = true;
                } else if tok == "vertical" {
                    vertical = true;
                } else if tok == "raw" || tok == "no-pangu" {
                    pangu = false;
                } else if tok == "pangu" {
                    pangu = true;
                } else if tok == "outline" {
                    outline_only = true;
                    if stroke.is_none() {
                        stroke = Some((Color::WHITE, 2.0));
                    }
                } else if let Some(v) = tok.strip_prefix("outline=") {
                    outline_only = true;
                    let (cs, ws) = v.split_once(':').unwrap_or((v, "2"));
                    let sc = Color::parse(cs).map_err(|e| format!("line {line_no}: {e}"))?;
                    let sw = parse_f32(ws, "outline width", line_no)?.max(0.5);
                    stroke = Some((sc, sw));
                } else if let Some(v) = tok.strip_prefix("stroke=") {
                    let (cs, ws) = v.split_once(':').unwrap_or((v, "2"));
                    let sc = Color::parse(cs).map_err(|e| format!("line {line_no}: {e}"))?;
                    let sw = parse_f32(ws, "stroke width", line_no)?.max(0.5);
                    stroke = Some((sc, sw));
                } else if tok == "fit" {
                    fit = true;
                } else if tok == "balance" {
                    balance = true;
                } else if let Some(v) = tok.strip_prefix("weight=") {
                    weight = FontWeight::parse(v).map_err(|e| format!("line {line_no}: {e}"))?;
                } else if let Some(v) = tok.strip_prefix("tracking=") {
                    if let Some(em) = v.strip_suffix("em") {
                        tracking_em = Some(parse_f32(em, "tracking", line_no)?);
                    } else {
                        let px_str = v.strip_suffix("px").unwrap_or(v);
                        tracking_px = parse_f32(px_str, "tracking", line_no)?;
                        tracking_em = None;
                    }
                } else if let Some(v) = tok.strip_prefix("size=") {
                    size = parse_f32(v, "size", line_no)?;
                } else if let Some(v) = tok.strip_prefix("min-size=") {
                    min_size = parse_f32(v, "min-size", line_no)?.max(6.0);
                    fit = true;
                } else if let Some(v) = tok.strip_prefix("color=") {
                    color = if v == "auto" {
                        TextColor::Auto
                    } else {
                        TextColor::Fixed(Color::parse(v).map_err(|e| format!("line {line_no}: {e}"))?)
                    };
                } else if let Some(v) = tok.strip_prefix("accent=") {
                    accent = Some(Color::parse(v).map_err(|e| format!("line {line_no}: {e}"))?);
                } else if let Some(v) = tok.strip_prefix("mark=") {
                    mark = Some(Color::parse(v).map_err(|e| format!("line {line_no}: {e}"))?);
                } else if let Some(v) = tok.strip_prefix("align=") {
                    align = parse_align(v, line_no)?;
                } else if let Some(v) = tok.strip_prefix("font=") {
                    font = Some(v.to_string());
                } else if let Some(v) = tok.strip_prefix("line-height=") {
                    line_height = parse_f32(v, "line-height", line_no)?;
                } else {
                    parse_common(tok, line_no, &mut common, &mut custom_id)?;
                }
            }
            if outline_only {
                if let TextColor::Fixed(c) = color {
                    if let Some((sc, sw)) = stroke {
                        if sc == Color::WHITE && c != Color::WHITE {
                            stroke = Some((c, sw));
                        }
                    }
                }
            }
            let tracking = tracking_em.map(|e| e * size).unwrap_or(tracking_px);
            NodeKind::Text {
                content,
                size,
                min_size,
                fit,
                balance,
                vertical,
                pangu,
                color,
                accent,
                mark,
                stroke,
                outline_only,
                weight,
                serif,
                tracking,
                align,
                font,
                line_height,
            }
        }
        "icon" => {
            let mut path_str: Option<String> = None;
            let mut start_idx = 1usize;
            if let Some(first) = tokens.get(1) {
                if !first.contains('=') && !first.starts_with('@') && first != "fill" {
                    path_str = Some(
                        crate::icon::builtin_path(first)
                            .ok_or_else(|| {
                                format!(
                                    "line {line_no}: unknown built-in icon '{first}' (use path=\"M...\" for custom SVG)"
                                )
                            })?
                            .to_string(),
                    );
                    start_idx = 2;
                }
            }
            let mut size = 24.0f32;
            let mut color = TextColor::Fixed(Color::WHITE);
            let mut stroke = 2.0f32;
            let mut fill = false;
            for tok in &tokens[start_idx..] {
                if tok == "fill" {
                    fill = true;
                } else if let Some(v) = tok.strip_prefix("path=") {
                    path_str = Some(v.to_string());
                } else if let Some(v) = tok.strip_prefix("size=") {
                    size = parse_f32(v, "icon size", line_no)?.max(4.0);
                } else if let Some(v) = tok.strip_prefix("stroke=") {
                    stroke = parse_f32(v, "icon stroke", line_no)?.max(0.2);
                } else if let Some(v) = tok.strip_prefix("color=") {
                    color = if v == "auto" {
                        TextColor::Auto
                    } else {
                        TextColor::Fixed(Color::parse(v).map_err(|e| format!("line {line_no}: {e}"))?)
                    };
                } else {
                    parse_common(tok, line_no, &mut common, &mut custom_id)?;
                }
            }
            let path = path_str.ok_or_else(|| format!("line {line_no}: icon requires a built-in name or path=\"M...\""))?;
            NodeKind::Icon { path, size, color, stroke, fill }
        }
        "sparkline" => {
            let raw_vals = tokens
                .get(1)
                .ok_or_else(|| format!("line {line_no}: sparkline requires comma-separated numbers (e.g. 12,18,15,29)"))?;
            let values: Vec<f32> = raw_vals
                .split(',')
                .filter(|s| !s.trim().is_empty())
                .map(|s| parse_f32(s.trim(), "sparkline value", line_no))
                .collect::<Result<_, _>>()?;
            if values.len() < 2 {
                return Err(format!("line {line_no}: sparkline requires at least 2 numeric values"));
            }
            let mut color = Color { r: 56, g: 189, b: 248, a: 255 };
            let mut fill = None;
            let mut stroke = 2.5f32;
            let mut dots = false;
            let mut smooth = false;
            for tok in &tokens[2..] {
                if tok == "dots" {
                    dots = true;
                } else if tok == "smooth" {
                    smooth = true;
                } else if let Some(v) = tok.strip_prefix("color=") {
                    color = Color::parse(v).map_err(|e| format!("line {line_no}: {e}"))?;
                } else if let Some(v) = tok.strip_prefix("fill=") {
                    fill = Some(Color::parse(v).map_err(|e| format!("line {line_no}: {e}"))?);
                } else if let Some(v) = tok.strip_prefix("stroke=") {
                    stroke = parse_f32(v, "sparkline stroke", line_no)?.max(0.5);
                } else {
                    parse_common(tok, line_no, &mut common, &mut custom_id)?;
                }
            }
            NodeKind::Sparkline { values, color, fill, stroke, dots, smooth }
        }
        "bar" => {
            let raw_val = tokens
                .get(1)
                .ok_or_else(|| format!("line {line_no}: bar requires a value (0..1, N%, or A/B)"))?;
            let value = parse_bar_value(raw_val, line_no)?;
            let mut color = Background::Solid(Color { r: 56, g: 189, b: 248, a: 255 });
            let mut track = Color { r: 255, g: 255, b: 255, a: 36 };
            let mut radius = 999.0f32;
            for tok in &tokens[2..] {
                if let Some(v) = tok.strip_prefix("color=") {
                    color = Background::parse(v).map_err(|e| format!("line {line_no}: {e}"))?;
                } else if let Some(v) = tok.strip_prefix("track=") {
                    track = Color::parse(v).map_err(|e| format!("line {line_no}: {e}"))?;
                } else if let Some(v) = tok.strip_prefix("r=") {
                    radius = parse_f32(v, "bar radius", line_no)?.max(0.0);
                } else {
                    parse_common(tok, line_no, &mut common, &mut custom_id)?;
                }
            }
            NodeKind::Bar { value, color, track, radius }
        }
        "qr" => {
            let content = tokens
                .get(1)
                .ok_or_else(|| format!("line {line_no}: qr requires a quoted string or URL"))?
                .clone();
            let mut size = 120.0f32;
            let mut color = Color { r: 24, g: 24, b: 27, a: 255 };
            let mut bg = Some(Color::WHITE);
            let mut dots = false;
            let mut quiet = 2u32;
            let mut radius = 6.0f32;
            for tok in &tokens[2..] {
                if tok == "dots" {
                    dots = true;
                } else if let Some(v) = tok.strip_prefix("size=") {
                    size = parse_f32(v, "qr size", line_no)?.max(32.0);
                } else if let Some(v) = tok.strip_prefix("color=") {
                    color = Color::parse(v).map_err(|e| format!("line {line_no}: {e}"))?;
                } else if let Some(v) = tok.strip_prefix("bg=") {
                    bg = if v == "none" || v == "transparent" {
                        None
                    } else {
                        Some(Color::parse(v).map_err(|e| format!("line {line_no}: {e}"))?)
                    };
                } else if let Some(v) = tok.strip_prefix("quiet=") {
                    quiet = v
                        .parse::<u32>()
                        .map_err(|_| format!("line {line_no}: invalid qr quiet '{v}'"))?
                        .min(8);
                } else if let Some(v) = tok.strip_prefix("r=") {
                    radius = parse_f32(v, "qr radius", line_no)?.max(0.0);
                } else {
                    parse_common(tok, line_no, &mut common, &mut custom_id)?;
                }
            }
            NodeKind::Qr { content, size, color, bg, dots, quiet, radius }
        }
        "seal" => {
            let content = tokens
                .get(1)
                .ok_or_else(|| format!("line {line_no}: seal requires quoted stamp characters (1..=4 chars)"))?
                .clone();
            let mut size = 56.0f32;
            let mut color = Color { r: 184, g: 50, b: 32, a: 235 }; // traditional vermilion seal ink
            let mut style = SealStyle::Baiwen;
            let mut radius = 4.0f32;
            let mut rough = true;
            for tok in &tokens[2..] {
                if tok == "zhuwen" {
                    style = SealStyle::Zhuwen;
                } else if tok == "baiwen" {
                    style = SealStyle::Baiwen;
                } else if tok == "clean" {
                    rough = false;
                } else if tok == "rough" {
                    rough = true;
                } else if let Some(v) = tok.strip_prefix("style=") {
                    style = SealStyle::parse(v).map_err(|e| format!("line {line_no}: {e}"))?;
                } else if let Some(v) = tok.strip_prefix("size=") {
                    size = parse_f32(v, "seal size", line_no)?.max(20.0);
                } else if let Some(v) = tok.strip_prefix("color=") {
                    color = Color::parse(v).map_err(|e| format!("line {line_no}: {e}"))?;
                } else if let Some(v) = tok.strip_prefix("r=") {
                    radius = parse_f32(v, "seal radius", line_no)?.max(0.0);
                } else {
                    parse_common(tok, line_no, &mut common, &mut custom_id)?;
                }
            }
            NodeKind::Seal { content, size, color, style, radius, rough }
        }
        other => return Err(format!("line {line_no}: unknown node type '{other}'")),
    };

    let tag_static: &'static str = match tag {
        "col" => "col",
        "row" => "row",
        "rect" => "rect",
        "img" => "img",
        "text" => "text",
        "icon" => "icon",
        "sparkline" => "sparkline",
        "bar" => "bar",
        "qr" => "qr",
        "seal" => "seal",
        _ => unreachable!(),
    };
    let count = counters.entry(tag_static).or_insert(0);
    *count += 1;
    let id = custom_id.unwrap_or_else(|| format!("{tag_static}#{count}"));

    Ok(Node { id, line: line_no, kind, common, children: Vec::new() })
}

fn parse_box_or_common(
    tok: &str,
    line_no: usize,
    common: &mut CommonProps,
    bp: &mut BoxProps,
    custom_id: &mut Option<String>,
) -> Result<(), String> {
    if let Some(v) = tok.strip_prefix("pad=") {
        bp.pad = Edges::parse(v).map_err(|e| format!("line {line_no}: {e}"))?;
    } else if let Some(v) = tok.strip_prefix("gap=") {
        bp.gap = parse_f32(v, "gap", line_no)?;
    } else if let Some(v) = tok.strip_prefix("align=") {
        bp.align = parse_align(v, line_no)?;
    } else if let Some(v) = tok.strip_prefix("justify=") {
        bp.justify = match v {
            "start" => Justify::Start,
            "center" => Justify::Center,
            "end" => Justify::End,
            "between" | "space-between" => Justify::Between,
            _ => return Err(format!("line {line_no}: unknown justify '{v}'")),
        };
    } else if let Some(v) = tok.strip_prefix("bg=") {
        bp.bg = Some(Background::parse(v).map_err(|e| format!("line {line_no}: {e}"))?);
    } else if let Some(v) = tok.strip_prefix("r=") {
        bp.radius = parse_f32(v, "r", line_no)?;
    } else if tok == "clip" {
        bp.clip = true;
    } else if let Some(v) = tok.strip_prefix("border=") {
        let (cs, ws) = v.split_once(':').unwrap_or((v, "1"));
        let color = Color::parse(cs).map_err(|e| format!("line {line_no}: {e}"))?;
        let width = parse_f32(ws, "border width", line_no)?;
        bp.border = Some(Border { color, width });
    } else {
        parse_common(tok, line_no, common, custom_id)?;
    }
    Ok(())
}

fn parse_common(
    tok: &str,
    line_no: usize,
    common: &mut CommonProps,
    custom_id: &mut Option<String>,
) -> Result<(), String> {
    if let Some(a) = tok.strip_prefix('@') {
        common.anchor = Some(Anchor::parse(a).map_err(|e| format!("line {line_no}: {e}"))?);
    } else if let Some(v) = tok.strip_prefix("w=") {
        common.w = Some(Dim::parse(v, "w", line_no)?);
    } else if let Some(v) = tok.strip_prefix("h=") {
        common.h = Some(Dim::parse(v, "h", line_no)?);
    } else if let Some(v) = tok.strip_prefix("max-w=") {
        common.max_w = Some(Dim::parse(v, "max-w", line_no)?);
    } else if let Some(v) = tok.strip_prefix("max-h=") {
        common.max_h = Some(Dim::parse(v, "max-h", line_no)?);
    } else if tok == "grow" {
        common.grow = 1.0;
    } else if let Some(v) = tok.strip_prefix("grow=") {
        common.grow = parse_f32(v, "grow", line_no)?.max(0.0);
    } else if let Some(v) = tok.strip_prefix("margin=") {
        common.margin = Edges::parse(v).map_err(|e| format!("line {line_no}: {e}"))?;
    } else if let Some(v) = tok.strip_prefix("blend=") {
        common.blend = BlendKind::parse(v).map_err(|e| format!("line {line_no}: {e}"))?;
    } else if let Some(v) = tok.strip_prefix("rotate=") {
        let deg_str = v.strip_suffix("deg").unwrap_or(v);
        common.rotate = parse_f32(deg_str, "rotate", line_no)?;
    } else if let Some(v) = tok.strip_prefix("id=") {
        *custom_id = Some(v.to_string());
    } else {
        return Err(format!("line {line_no}: unknown attribute '{tok}'"));
    }
    Ok(())
}

fn parse_align(v: &str, line_no: usize) -> Result<Align, String> {
    match v {
        "start" | "left" => Ok(Align::Start),
        "center" => Ok(Align::Center),
        "end" | "right" => Ok(Align::End),
        _ => Err(format!("line {line_no}: unknown align '{v}'")),
    }
}

fn parse_f32(v: &str, name: &str, line_no: usize) -> Result<f32, String> {
    v.parse::<f32>().map_err(|_| format!("line {line_no}: invalid {name} '{v}'"))
}

fn parse_bar_value(v: &str, line_no: usize) -> Result<f32, String> {
    if let Some(p) = v.strip_suffix('%') {
        return Ok((parse_f32(p, "bar percentage", line_no)? / 100.0).clamp(0.0, 1.0));
    }
    if let Some((a, b)) = v.split_once('/') {
        let num = parse_f32(a.trim(), "bar numerator", line_no)?;
        let den = parse_f32(b.trim(), "bar denominator", line_no)?;
        if den <= 0.0 {
            return Err(format!("line {line_no}: bar denominator must be > 0"));
        }
        return Ok((num / den).clamp(0.0, 1.0));
    }
    Ok(parse_f32(v, "bar value", line_no)?.clamp(0.0, 1.0))
}

fn parse_filter(seg: &str, line_no: usize) -> Result<Filter, String> {
    let (name, args_str) = if let Some(open) = seg.find('(') {
        let close = seg
            .rfind(')')
            .ok_or_else(|| format!("line {line_no}: unclosed '(' in filter '{seg}'"))?;
        (&seg[..open], seg[open + 1..close].trim())
    } else {
        (seg, "")
    };
    let args: Vec<&str> = if args_str.is_empty() {
        Vec::new()
    } else {
        args_str.split(',').map(|s| s.trim()).collect()
    };

    match name.trim() {
        "blur" => {
            let r = parse_f32(
                args.first().ok_or_else(|| format!("line {line_no}: blur(radius) requires 1 arg"))?,
                "blur radius",
                line_no,
            )?;
            Ok(Filter::Blur(r.max(0.0)))
        }
        "dim" => {
            let f = parse_f32(
                args.first().ok_or_else(|| format!("line {line_no}: dim(0..1) requires 1 arg"))?,
                "dim factor",
                line_no,
            )?;
            Ok(Filter::Dim(f.clamp(0.0, 1.0)))
        }
        "tint" => {
            if args.len() != 2 {
                return Err(format!("line {line_no}: tint(#hex, 0..1) requires 2 args"));
            }
            let c = Color::parse(args[0]).map_err(|e| format!("line {line_no}: {e}"))?;
            let f = parse_f32(args[1], "tint factor", line_no)?;
            Ok(Filter::Tint(c, f.clamp(0.0, 1.0)))
        }
        "opacity" => {
            let f = parse_f32(
                args.first().ok_or_else(|| format!("line {line_no}: opacity(0..1) requires 1 arg"))?,
                "opacity",
                line_no,
            )?;
            Ok(Filter::Opacity(f.clamp(0.0, 1.0)))
        }
        "round" => {
            let r = parse_f32(
                args.first().ok_or_else(|| format!("line {line_no}: round(radius) requires 1 arg"))?,
                "round radius",
                line_no,
            )?;
            Ok(Filter::Round(r.max(0.0)))
        }
        "grayscale" => Ok(Filter::Grayscale),
        "scrim" => match args.first().copied() {
            None | Some("auto") => Ok(Filter::Scrim(None)),
            Some(v) => Ok(Filter::Scrim(Some(parse_f32(v, "scrim opacity", line_no)?.clamp(0.0, 1.0)))),
        },
        "fade" => {
            let dir = match args.first().copied() {
                Some(d) => Direction::parse(d).map_err(|e| format!("line {line_no}: {e}"))?,
                None => Direction::Bottom,
            };
            let span = match args.get(1).copied() {
                Some(v) => parse_f32(v, "fade span", line_no)?.clamp(0.05, 1.0),
                None => 0.55,
            };
            let color = match args.get(2).copied() {
                Some(c) => Some(Color::parse(c).map_err(|e| format!("line {line_no}: {e}"))?),
                None => None,
            };
            Ok(Filter::Fade { dir, span, color })
        }
        "glass" => {
            let r = match args.first().copied() {
                Some(v) => parse_f32(v, "glass blur radius", line_no)?.max(0.0),
                None => 16.0,
            };
            Ok(Filter::Glass(r))
        }
        "shadow" => {
            let mut dx = 0.0f32;
            let mut dy = 12.0f32;
            let mut blur = 24.0f32;
            let mut color = Color { r: 0, g: 0, b: 0, a: 90 };
            if !args.is_empty() {
                dx = parse_f32(args[0], "shadow dx", line_no)?;
            }
            if args.len() >= 2 {
                dy = parse_f32(args[1], "shadow dy", line_no)?;
            }
            if args.len() >= 3 {
                blur = parse_f32(args[2], "shadow blur", line_no)?.max(0.0);
            }
            if args.len() >= 4 {
                color = Color::parse(args[3]).map_err(|e| format!("line {line_no}: {e}"))?;
            }
            Ok(Filter::Shadow { dx, dy, blur, color })
        }
        "grain" => {
            let s = match args.first().copied() {
                Some(v) => parse_f32(v, "grain strength", line_no)?.clamp(0.0, 0.5),
                None => 0.035,
            };
            Ok(Filter::Grain(s))
        }
        "duotone" => {
            if args.len() != 2 {
                return Err(format!("line {line_no}: duotone(#dark, #light) requires 2 colors"));
            }
            let dark = Color::parse(args[0]).map_err(|e| format!("line {line_no}: {e}"))?;
            let light = Color::parse(args[1]).map_err(|e| format!("line {line_no}: {e}"))?;
            Ok(Filter::Duotone(dark, light))
        }
        "vignette" => {
            let s = match args.first().copied() {
                Some(v) => parse_f32(v, "vignette strength", line_no)?.clamp(0.0, 1.0),
                None => 0.45,
            };
            Ok(Filter::Vignette(s))
        }
        "contrast" => {
            let f = parse_f32(
                args.first().ok_or_else(|| format!("line {line_no}: contrast(factor) requires 1 arg"))?,
                "contrast factor",
                line_no,
            )?;
            Ok(Filter::Contrast(f.clamp(0.0, 3.0)))
        }
        "saturate" => {
            let f = parse_f32(
                args.first().ok_or_else(|| format!("line {line_no}: saturate(factor) requires 1 arg"))?,
                "saturate factor",
                line_no,
            )?;
            Ok(Filter::Saturate(f.clamp(0.0, 3.0)))
        }
        "warmth" => {
            let w = parse_f32(
                args.first().ok_or_else(|| format!("line {line_no}: warmth(-1..1) requires 1 arg"))?,
                "warmth",
                line_no,
            )?;
            Ok(Filter::Warmth(w.clamp(-1.0, 1.0)))
        }
        "mask" => {
            let shape = args
                .first()
                .ok_or_else(|| format!("line {line_no}: mask(circle|arch|pill) requires 1 arg"))?;
            Ok(Filter::Mask(MaskShape::parse(shape).map_err(|e| format!("line {line_no}: {e}"))?))
        }
        "frame" => {
            let kind = match args.first().copied() {
                Some(k) => FrameKind::parse(k).map_err(|e| format!("line {line_no}: {e}"))?,
                None => FrameKind::Mac,
            };
            let bg = match args.get(1).copied() {
                Some(c) => Some(Color::parse(c).map_err(|e| format!("line {line_no}: {e}"))?),
                None => None,
            };
            Ok(Filter::Frame { kind, bg })
        }
        other => Err(format!("line {line_no}: unknown filter '{other}'")),
    }
}

/// Strip `#` comments outside double quotes and hex colors (`#rgb`/`#rrggbb`).
fn strip_comment(line: &str) -> &str {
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
            // Treat `#` as comment only at start of line or after whitespace when not followed by hex color.
            let prev_ws = i == 0 || bytes[i - 1].is_ascii_whitespace();
            let rest = &line[i + 1..];
            let hex_len = rest.bytes().take_while(|c| c.is_ascii_hexdigit()).count();
            let after_hex = rest.as_bytes().get(hex_len).copied();
            let looks_like_hex = matches!(hex_len, 3 | 6 | 8)
                && matches!(
                    after_hex,
                    None | Some(b' ') | Some(b'\t') | Some(b',') | Some(b')') | Some(b':') | Some(b'-')
                );
            if prev_ws && !looks_like_hex {
                return &line[..i];
            }
        }
    }
    line
}

/// Split on `|` outside quoted strings.
fn split_pipes(line: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, b) in line.bytes().enumerate() {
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
        match b {
            b'"' => in_quotes = true,
            b'|' => {
                parts.push(&line[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&line[start..]);
    parts
}

/// Tokenize whitespace-separated tokens, supporting `"quoted strings"`, `key="quoted value"`,
/// and parenthesized expressions like `bg=grad(#0f172a, #1e1b4b, 135deg)`.
fn tokenize(s: &str, line_no: usize) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut chars = s.chars().peekable();

    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        let mut tok = String::new();
        let mut paren_depth = 0usize;
        while let Some(&ch) = chars.peek() {
            if ch.is_whitespace() && paren_depth == 0 {
                break;
            }
            if ch == '"' {
                chars.next();
                let mut closed = false;
                while let Some(qc) = chars.next() {
                    if qc == '\\' {
                        match chars.next() {
                            Some('n') => tok.push('\n'),
                            Some('t') => tok.push('\t'),
                            Some('"') => tok.push('"'),
                            Some('\\') => tok.push('\\'),
                            Some(other) => {
                                tok.push('\\');
                                tok.push(other);
                            }
                            None => return Err(format!("line {line_no}: trailing backslash in string")),
                        }
                    } else if qc == '"' {
                        closed = true;
                        break;
                    } else {
                        tok.push(qc);
                    }
                }
                if !closed {
                    return Err(format!("line {line_no}: unclosed string literal"));
                }
            } else {
                if ch == '(' {
                    paren_depth += 1;
                } else if ch == ')' && paren_depth > 0 {
                    paren_depth -= 1;
                }
                tok.push(ch);
                chars.next();
            }
        }
        if paren_depth != 0 {
            return Err(format!("line {line_no}: unclosed '(' in token '{tok}'"));
        }
        tokens.push(tok);
    }
    Ok(tokens)
}
