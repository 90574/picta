use std::collections::HashSet;
use std::path::{Path, PathBuf};

use cosmic_text::{
    Align as CtAlign, Attrs, Buffer, Color as CtColor, Family, FontSystem, Metrics, Shaping,
    SwashCache, Weight, Wrap,
};

use crate::asset;
use crate::dsl::{Align, Color, FontWeight};

pub struct FontCtx {
    pub font_system: FontSystem,
    pub swash_cache: SwashCache,
    cjk_sans_family: Option<String>,
    cjk_serif_family: Option<String>,
    loaded_files: HashSet<String>,
    sandbox_root: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy)]
pub struct TextStyle<'a> {
    pub size: f32,
    pub line_height: f32,
    pub weight: FontWeight,
    pub serif: bool,
    pub tracking: f32,
    pub align: Align,
    pub font: Option<&'a str>,
    pub accent: Option<Color>,
    pub balance: bool,
    pub vertical: bool,
    pub pangu: bool,
}

#[derive(Debug, Clone)]
pub struct VerticalCell {
    pub ch: char,
    pub x: f32,
    pub y: f32,
    pub col_w: f32,
    pub cell_h: f32,
    pub bold: bool,
    pub accent: Option<Color>,
    pub mark: bool,
}

pub struct ShapedVertical {
    pub cells: Vec<VerticalCell>,
    pub width: f32,
    pub height: f32,
    pub missing_glyphs: Vec<char>,
}

#[derive(Debug, Clone)]
pub struct TextMetrics {
    pub line_count: usize,
    pub max_line_w: f32,
    pub last_line_w: f32,
    pub last_line_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineSpan<'a> {
    pub text: &'a str,
    pub bold: bool,
    pub accent: bool,
    pub mark: bool,
}

/// Parse minimal inline Markdown (`**accent+bold**` and `==highlight==`).
/// Unpaired delimiters or whitespace-padded markers (`a == b`) remain literal.
pub fn parse_inline_spans(input: &str) -> Vec<InlineSpan<'_>> {
    if !input.contains("**") && !input.contains("==") {
        return vec![InlineSpan { text: input, bold: false, accent: false, mark: false }];
    }
    let mut out = Vec::new();
    parse_spans_rec(input, false, false, false, &mut out);
    if out.is_empty() {
        out.push(InlineSpan { text: input, bold: false, accent: false, mark: false });
    }
    out
}

fn parse_spans_rec<'a>(
    s: &'a str,
    bold: bool,
    accent: bool,
    mark: bool,
    out: &mut Vec<InlineSpan<'a>>,
) {
    let mut pos = 0usize;
    let bytes = s.as_bytes();
    while pos < bytes.len() {
        let mut next_match: Option<(usize, usize, bool)> = None; // (start, end_inner, is_bold)
        let mut scan = pos;
        while scan + 1 < bytes.len() {
            let delim = if &bytes[scan..scan + 2] == b"**" {
                Some(("**", true))
            } else if &bytes[scan..scan + 2] == b"==" {
                Some(("==", false))
            } else {
                None
            };
            if let Some((pat, is_bold)) = delim {
                let inner_start = scan + 2;
                let starts_valid = s[inner_start..]
                    .chars()
                    .next()
                    .map(|c| !c.is_whitespace())
                    .unwrap_or(false);
                if starts_valid {
                    if let Some(rel_end) = find_closing_delim(&s[inner_start..], pat) {
                        if rel_end > 0 {
                            next_match = Some((scan, inner_start + rel_end, is_bold));
                            break;
                        }
                    }
                }
            }
            scan += s[scan..].chars().next().map(char::len_utf8).unwrap_or(1);
        }

        if let Some((start, inner_end, is_bold)) = next_match {
            if start > pos {
                out.push(InlineSpan { text: &s[pos..start], bold, accent, mark });
            }
            let inner = &s[start + 2..inner_end];
            let nb = bold || is_bold;
            let na = accent || is_bold;
            let nm = mark || !is_bold;
            if (!is_bold && inner.contains("**")) || (is_bold && inner.contains("==")) {
                parse_spans_rec(inner, nb, na, nm, out);
            } else {
                out.push(InlineSpan { text: inner, bold: nb, accent: na, mark: nm });
            }
            pos = inner_end + 2;
        } else {
            out.push(InlineSpan { text: &s[pos..], bold, accent, mark });
            break;
        }
    }
}

fn find_closing_delim(s: &str, pat: &str) -> Option<usize> {
    let mut offset = 0usize;
    while let Some(idx) = s[offset..].find(pat) {
        let abs = offset + idx;
        let ends_valid = s[..abs]
            .chars()
            .next_back()
            .map(|c| !c.is_whitespace())
            .unwrap_or(false);
        if abs > 0 && ends_valid {
            return Some(abs);
        }
        offset = abs + pat.len();
    }
    None
}

pub struct ShapedText {
    pub buffer: Buffer,
    pub width: f32,
    pub height: f32,
    pub size: f32,
    pub tracking: f32,
    pub pangu: bool,
    pub align: Align,
    pub missing_glyphs: Vec<char>,
    pub metrics: TextMetrics,
}

fn is_cjk_char(c: char) -> bool {
    ('\u{2E80}'..='\u{9FFF}').contains(&c) || ('\u{F900}'..='\u{FAFF}').contains(&c)
}

fn is_latin_or_digit(c: char) -> bool {
    c.is_ascii_alphanumeric()
}

/// Compute cumulative per-glyph horizontal offset combining `tracking` and Pangu CJK-Latin
/// micro-spacing (`0.18em` between CJK and ASCII alphanumeric glyphs), returning `(offsets, total_extra)`.
pub fn compute_glyph_offsets(
    run: &cosmic_text::LayoutRun<'_>,
    tracking: f32,
    size: f32,
    pangu: bool,
) -> (Vec<f32>, f32) {
    let n = run.glyphs.len();
    let mut offsets = Vec::with_capacity(n);
    let mut acc = 0.0f32;
    let pangu_gap = if pangu { size * 0.18 } else { 0.0 };
    let mut prev_last: Option<char> = None;

    for (gi, g) in run.glyphs.iter().enumerate() {
        let slice = run.text.get(g.start..g.end).unwrap_or("");
        let first_ch = slice.chars().next();
        if gi > 0 {
            acc += tracking;
            if pangu_gap > 0.0 {
                if let (Some(p), Some(c)) = (prev_last, first_ch) {
                    if (is_cjk_char(p) && is_latin_or_digit(c))
                        || (is_latin_or_digit(p) && is_cjk_char(c))
                    {
                        acc += pangu_gap;
                    }
                }
            }
        }
        offsets.push(acc);
        if let Some(last_ch) = slice.chars().next_back() {
            prev_last = Some(last_ch);
        }
    }
    (offsets, acc)
}

impl FontCtx {
    pub fn new() -> Self {
        #[allow(unused_mut)]
        let mut font_system = FontSystem::new();
        // Load embedded fallback font when bundled in assets/fallback.ttf.
        #[cfg(feature = "bundled-fallback-font")]
        font_system
            .db_mut()
            .load_font_data(include_bytes!("../assets/fallback.ttf").to_vec());

        // Prefer clean proportional sans-serif when available on the host OS.
        for candidate in [
            "Helvetica Neue",
            "SF Pro Text",
            "PingFang SC",
            "Inter",
            "Noto Sans",
            "DejaVu Sans",
            "Arial",
        ] {
            if has_family(&font_system, candidate) {
                font_system.db_mut().set_sans_serif_family(candidate);
                break;
            }
        }

        // Prefer clean editorial serif when available on the host OS.
        for candidate in [
            "Georgia",
            "Baskerville",
            "PT Serif",
            "Noto Serif",
            "DejaVu Serif",
            "Times New Roman",
        ] {
            if has_family(&font_system, candidate) {
                font_system.db_mut().set_serif_family(candidate);
                break;
            }
        }

        let cjk_sans_family = [
            "PingFang SC",
            "Noto Sans CJK SC",
            "Hiragino Sans GB",
            "Microsoft YaHei",
            "Source Han Sans SC",
        ]
        .into_iter()
        .find(|c| has_family(&font_system, c))
        .map(str::to_string);

        let cjk_serif_family = [
            "Songti SC",
            "STSong",
            "Noto Serif CJK SC",
            "Source Han Serif SC",
            "SimSun",
        ]
        .into_iter()
        .find(|c| has_family(&font_system, c))
        .map(str::to_string);

        Self {
            font_system,
            swash_cache: SwashCache::new(),
            cjk_sans_family,
            cjk_serif_family,
            loaded_files: HashSet::new(),
            sandbox_root: None,
        }
    }

    pub fn new_fallback_only() -> Self {
        let mut db = cosmic_text::fontdb::Database::new();
        #[cfg(feature = "bundled-fallback-font")]
        db.load_font_data(include_bytes!("../assets/fallback.ttf").to_vec());
        db.set_sans_serif_family("DejaVu Sans");
        db.set_serif_family("DejaVu Sans");
        let font_system = FontSystem::new_with_locale_and_db("en-US".into(), db);
        Self {
            font_system,
            swash_cache: SwashCache::new(),
            cjk_sans_family: None,
            cjk_serif_family: None,
            loaded_files: HashSet::new(),
            sandbox_root: None,
        }
    }

    pub fn set_sandbox_root(&mut self, root: Option<&Path>) {
        self.sandbox_root = root.map(Path::to_path_buf);
    }

    fn nearest_weight(&self, family: &str, target: u16) -> Weight {
        let best = self
            .font_system
            .db()
            .faces()
            .filter(|f| f.families.iter().any(|(n, _)| n == family))
            .map(|f| f.weight.0)
            .min_by_key(|&w| (w as i32 - target as i32).abs());
        Weight(best.unwrap_or(target))
    }

    pub fn load_font_file_if_path(&mut self, font_spec: &str) -> Result<Option<String>, String> {
        let p = Path::new(font_spec);
        if p.exists() && p.is_file() {
            let safe = asset::guard_path(p, self.sandbox_root.as_deref())?;
            let key = safe.to_string_lossy().into_owned();
            if !self.loaded_files.contains(&key) {
                let bytes = std::fs::read(&safe)
                    .map_err(|e| format!("failed to read font '{font_spec}': {e}"))?;
                self.font_system.db_mut().load_font_data(bytes);
                self.loaded_files.insert(key);
            }
            // Return the family name of the most recently loaded face if available.
            let family = self
                .font_system
                .db()
                .faces()
                .last()
                .and_then(|f| f.families.first().map(|(n, _)| n.clone()));
            return Ok(family);
        }
        Ok(Some(font_spec.to_string()))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn shape(
        &mut self,
        content: &str,
        size: f32,
        line_height_ratio: f32,
        bold: bool,
        align: Align,
        font_spec: Option<&str>,
        max_width: Option<f32>,
    ) -> Result<ShapedText, String> {
        self.shape_styled(
            content,
            TextStyle {
                size,
                line_height: line_height_ratio,
                weight: if bold { FontWeight::Bold } else { FontWeight::Regular },
                serif: false,
                tracking: 0.0,
                align,
                font: font_spec,
                accent: None,
                balance: false,
                vertical: false,
                pangu: true,
            },
            max_width,
        )
    }

    pub fn shape_styled(
        &mut self,
        content: &str,
        style: TextStyle<'_>,
        max_width: Option<f32>,
    ) -> Result<ShapedText, String> {
        let initial = self.shape_spans(content, style, max_width)?;
        if !style.balance || max_width.is_none() || initial.metrics.line_count < 2 {
            return Ok(initial);
        }

        let target_lines = initial.metrics.line_count;
        let mut lo = (initial.metrics.max_line_w / target_lines as f32).max(style.size);
        let mut hi = initial.metrics.max_line_w;
        let mut best = initial;

        for _ in 0..8 {
            if (hi - lo) < 2.0 {
                break;
            }
            let mid = (lo + hi) * 0.5;
            let cand = self.shape_spans(content, style, Some(mid))?;
            if cand.metrics.line_count <= target_lines {
                best = cand;
                hi = mid;
            } else {
                lo = mid;
            }
        }
        Ok(best)
    }

    fn shape_spans(
        &mut self,
        content: &str,
        style: TextStyle<'_>,
        max_width: Option<f32>,
    ) -> Result<ShapedText, String> {
        // First shape at `wrap_w`; widen wrap budget slightly for negative tracking so tight
        // display text doesn't prematurely wrap when re-shaped at its own measured `rect.w`,
        // and tighten only if positive tracking / Pangu pushes a line past `max_width`.
        let init_wrap = if style.tracking < 0.0 {
            max_width.map(|mw| {
                let est_chars = (mw / (style.size * 0.5).max(1.0)).ceil().max(1.0);
                mw + (-style.tracking) * est_chars
            })
        } else {
            max_width
        };
        let first = self.shape_spans_at(content, style, init_wrap, max_width)?;
        if style.tracking > 0.0 || style.pangu {
            if let Some(mw) = max_width {
                if first.metrics.max_line_w > mw + 0.5 {
                    let shrunk = (mw - (first.metrics.max_line_w - mw)).max(style.size);
                    return self.shape_spans_at(content, style, Some(shrunk), max_width);
                }
            }
        }
        Ok(first)
    }

    fn shape_spans_at(
        &mut self,
        content: &str,
        style: TextStyle<'_>,
        wrap_w: Option<f32>,
        max_width: Option<f32>,
    ) -> Result<ShapedText, String> {
        let family_name = match style.font {
            Some(spec) => self.load_font_file_if_path(spec)?,
            None => None,
        };

        let size = style.size;
        let line_height = (size * style.line_height).max(size);
        let spans = parse_inline_spans(content);

        let has_cjk = content
            .chars()
            .any(|c| ('\u{2E80}'..='\u{9FFF}').contains(&c) || ('\u{F900}'..='\u{FAFF}').contains(&c));

        let chosen_cjk = if style.serif {
            self.cjk_serif_family.as_deref().or(self.cjk_sans_family.as_deref())
        } else {
            self.cjk_sans_family.as_deref()
        };

        let target_w = style.weight.to_u16();
        let (attrs_family, base_weight, bold_w) = match family_name.as_deref() {
            Some(name) => (
                Family::Name(name),
                self.nearest_weight(name, target_w),
                self.nearest_weight(name, 700),
            ),
            None if has_cjk => match chosen_cjk {
                Some(cjk) => (
                    Family::Name(cjk),
                    self.nearest_weight(cjk, target_w),
                    self.nearest_weight(cjk, 700),
                ),
                None => (
                    if style.serif { Family::Serif } else { Family::SansSerif },
                    Weight(target_w),
                    Weight::BOLD,
                ),
            },
            None => (
                if style.serif { Family::Serif } else { Family::SansSerif },
                Weight(target_w),
                Weight::BOLD,
            ),
        };
        let default_attrs = Attrs::new().family(attrs_family).weight(base_weight);

        let ct_align = match style.align {
            Align::Start => CtAlign::Left,
            Align::Center => CtAlign::Center,
            Align::End => CtAlign::Right,
        };
        let accent_ct = style.accent.map(|c| CtColor::rgba(c.r, c.g, c.b, c.a));

        // Self-heal broken OS font faces that claim Unicode coverage (glyph_id != 0)
        // but produce no rasterizable outline in swash (e.g. corrupt third-party bold fonts).
        let mut buffer = Buffer::new(&mut self.font_system, Metrics::new(size, line_height));
        for _attempt in 0..4 {
            buffer = Buffer::new(&mut self.font_system, Metrics::new(size, line_height));
            buffer.set_wrap(&mut self.font_system, Wrap::WordOrGlyph);
            buffer.set_size(&mut self.font_system, wrap_w, None);
            let rich: Vec<(&str, Attrs)> = spans
                .iter()
                .map(|sp| {
                    let mut a = default_attrs;
                    if sp.bold {
                        a = a.weight(bold_w);
                    }
                    if sp.accent {
                        if let Some(ac) = accent_ct {
                            a = a.color(ac);
                        }
                    }
                    if sp.mark {
                        a = a.metadata(1);
                    }
                    (sp.text, a)
                })
                .collect();
            buffer.set_rich_text(&mut self.font_system, rich, default_attrs, Shaping::Advanced);
            for line in buffer.lines.iter_mut() {
                line.set_align(Some(ct_align));
            }
            buffer.shape_until_scroll(&mut self.font_system, false);

            let mut broken_faces = Vec::new();
            for run in buffer.layout_runs() {
                for g in run.glyphs.iter() {
                    if g.glyph_id == 0 {
                        continue;
                    }
                    let is_ws = run
                        .text
                        .get(g.start..g.end)
                        .map(|s| s.chars().all(|c| c.is_whitespace() || c.is_control()))
                        .unwrap_or(true);
                    if is_ws {
                        continue;
                    }
                    let phys = g.physical((0.0, 0.0), 1.0);
                    let rasterizable = self
                        .swash_cache
                        .get_image(&mut self.font_system, phys.cache_key)
                        .as_ref()
                        .map(|img| img.placement.width > 0 && img.placement.height > 0)
                        .unwrap_or(false);
                    if !rasterizable && !broken_faces.contains(&g.font_id) {
                        broken_faces.push(g.font_id);
                    }
                }
            }
            if broken_faces.is_empty() {
                break;
            }
            for fid in broken_faces {
                self.font_system.db_mut().remove_face(fid);
            }
        }

        let mut measured_w = 0.0f32;
        let mut line_count = 0usize;
        let mut last_line_w = 0.0f32;
        let mut last_line_text = String::new();
        let mut missing = Vec::new();
        let mut seen_missing = HashSet::new();

        for run in buffer.layout_runs() {
            line_count += 1;
            let (_, extra_total) = compute_glyph_offsets(&run, style.tracking, size, style.pangu);
            let tracked_w = (run.line_w + extra_total).max(1.0);
            measured_w = measured_w.max(tracked_w);
            last_line_w = tracked_w;
            last_line_text.clear();
            for g in run.glyphs.iter() {
                let slice = run.text.get(g.start..g.end).unwrap_or("");
                last_line_text.push_str(slice);
                let is_ws = slice.chars().all(|c| c.is_whitespace() || c.is_control());
                if is_ws {
                    continue;
                }
                let unrendered = g.glyph_id == 0 || {
                    let phys = g.physical((0.0, 0.0), 1.0);
                    !self
                        .swash_cache
                        .get_image(&mut self.font_system, phys.cache_key)
                        .as_ref()
                        .map(|img| img.placement.width > 0 && img.placement.height > 0)
                        .unwrap_or(false)
                };
                if unrendered {
                    for ch in slice.chars() {
                        if !ch.is_whitespace() && !ch.is_control() && seen_missing.insert(ch) {
                            missing.push(ch);
                        }
                    }
                }
            }
        }

        let measured_h = if line_count == 0 {
            line_height
        } else {
            line_count as f32 * line_height
        };
        let final_w = match max_width {
            Some(mw) => measured_w.min(mw).ceil(),
            None => measured_w.ceil(),
        };

        Ok(ShapedText {
            buffer,
            width: final_w.max(1.0),
            height: measured_h.ceil().max(1.0),
            size,
            tracking: style.tracking,
            pangu: style.pangu,
            align: style.align,
            missing_glyphs: missing,
            metrics: TextMetrics {
                line_count,
                max_line_w: measured_w,
                last_line_w,
                last_line_text,
            },
        })
    }

    /// Binary-search largest font size in `[min_size, max_size]` that fits target width/height.
    pub fn fit_size_styled(
        &mut self,
        content: &str,
        style: TextStyle<'_>,
        min_size: f32,
        max_width: Option<f32>,
        max_height: Option<f32>,
    ) -> Result<(f32, ShapedText), String> {
        let max_size = style.size;
        let min_s = min_size.min(max_size).max(6.0);
        let fits = |this: &mut Self, sz: f32| -> Result<(bool, ShapedText), String> {
            let st = TextStyle { size: sz, balance: false, ..style };
            match max_height {
                Some(mh) => {
                    let s = this.shape_styled(content, st, max_width)?;
                    Ok((s.height <= mh + 0.5 && max_width.map(|mw| s.width <= mw + 0.5).unwrap_or(true), s))
                }
                None => {
                    let s_unwrapped = this.shape_styled(content, st, None)?;
                    let ok = max_width.map(|mw| s_unwrapped.width <= mw + 0.5).unwrap_or(true);
                    Ok((ok, s_unwrapped))
                }
            }
        };

        let (top_ok, top_shaped) = fits(self, max_size)?;
        if top_ok || (max_size - min_s) < 0.5 {
            let final_shaped = if style.balance && max_height.is_some() {
                self.shape_styled(content, style, max_width)?
            } else {
                top_shaped
            };
            return Ok((max_size, final_shaped));
        }

        let mut lo = min_s;
        let mut hi = max_size;
        let mut best_sz = min_s;
        let mut best_shaped = self.shape_styled(
            content,
            TextStyle { size: min_s, balance: false, ..style },
            max_width,
        )?;

        for _ in 0..8 {
            let mid = (lo + hi) * 0.5;
            let (ok, shaped) = fits(self, mid)?;
            if ok {
                best_sz = mid;
                best_shaped = shaped;
                lo = mid;
            } else {
                hi = mid;
            }
        }

        let final_sz = best_sz.floor().max(min_s);
        let final_shaped = if max_height.is_some() || style.balance {
            self.shape_styled(content, TextStyle { size: final_sz, ..style }, max_width)?
        } else {
            best_shaped
        };
        Ok((final_sz, final_shaped))
    }

    /// Shape vertical CJK text (traditional right-to-left columns, top-to-bottom glyphs,
    /// automatic vertical punctuation substitution and `max_height` column wrapping).
    pub fn shape_vertical(
        &mut self,
        content: &str,
        style: TextStyle<'_>,
        max_height: Option<f32>,
    ) -> Result<ShapedVertical, String> {
        let size = style.size;
        let col_step = (size * style.line_height.max(1.25)).max(size);
        let char_step = (size + style.tracking).max(size * 0.6);
        let max_per_col = max_height
            .map(|mh| ((mh + style.tracking.max(0.0)) / char_step).floor().max(1.0) as usize)
            .unwrap_or(usize::MAX);

        type VerticalGlyphCell = (char, bool, Option<Color>, bool);
        let spans = parse_inline_spans(content);
        let mut columns: Vec<Vec<VerticalGlyphCell>> = vec![Vec::new()];

        for sp in spans {
            let acc = if sp.accent { style.accent } else { None };
            for raw_ch in sp.text.chars() {
                if raw_ch == '\r' {
                    continue;
                }
                if raw_ch == '\n' {
                    columns.push(Vec::new());
                    continue;
                }
                if columns.last().unwrap().len() >= max_per_col {
                    columns.push(Vec::new());
                }
                let mapped = map_vertical_punct(raw_ch);
                columns.last_mut().unwrap().push((mapped, sp.bold, acc, sp.mark));
            }
        }
        while columns.len() > 1 && columns.last().map(|c| c.is_empty()).unwrap_or(false) {
            columns.pop();
        }

        let col_count = columns.len().max(1);
        let max_rows = columns.iter().map(|c| c.len()).max().unwrap_or(1).max(1);
        let total_w = ((col_count - 1) as f32 * col_step + size).ceil().max(1.0);
        let total_h = ((max_rows - 1) as f32 * char_step + size).ceil().max(1.0);

        let mut cells = Vec::new();
        let mut missing = Vec::new();
        let mut seen_missing = HashSet::new();

        // Traditional right-to-left column order: column 0 is rightmost.
        for (ci, col) in columns.iter().enumerate() {
            let col_x = (col_count - 1 - ci) as f32 * col_step;
            let col_h = if col.is_empty() {
                size
            } else {
                (col.len() - 1) as f32 * char_step + size
            };
            let start_y = match style.align {
                Align::Start => 0.0,
                Align::Center => ((total_h - col_h) * 0.5).max(0.0),
                Align::End => (total_h - col_h).max(0.0),
            };
            for (ri, &(ch, bold, accent, mark)) in col.iter().enumerate() {
                let cy = start_y + ri as f32 * char_step;
                if !ch.is_whitespace() && !ch.is_control() {
                    let mut buf_s = [0u8; 4];
                    let s = ch.encode_utf8(&mut buf_s);
                    let cell_style = TextStyle {
                        weight: if bold { FontWeight::Bold } else { style.weight },
                        tracking: 0.0,
                        align: Align::Start,
                        balance: false,
                        vertical: false,
                        pangu: false,
                        accent: None,
                        ..style
                    };
                    if let Ok(shaped) = self.shape_spans_at(s, cell_style, None, None) {
                        for m in shaped.missing_glyphs {
                            if seen_missing.insert(m) {
                                missing.push(m);
                            }
                        }
                    }
                }
                cells.push(VerticalCell {
                    ch,
                    x: col_x,
                    y: cy,
                    col_w: size,
                    cell_h: size,
                    bold,
                    accent,
                    mark,
                });
            }
        }

        Ok(ShapedVertical { cells, width: total_w, height: total_h, missing_glyphs: missing })
    }
}

impl Default for FontCtx {
    fn default() -> Self {
        Self::new()
    }
}

fn map_vertical_punct(c: char) -> char {
    match c {
        '—' | '─' => '︱',
        '（' | '(' => '︵',
        '）' | ')' => '︶',
        '「' => '﹁',
        '」' => '﹂',
        '『' => '﹃',
        '』' => '﹄',
        '《' => '︽',
        '》' => '︾',
        '〈' => '︿',
        '〉' => '﹀',
        '【' => '︻',
        '】' => '︼',
        '…' => '⋮',
        other => other,
    }
}

fn has_family(font_system: &FontSystem, name: &str) -> bool {
    font_system
        .db()
        .faces()
        .any(|f| f.families.iter().any(|(n, _)| n == name))
}
