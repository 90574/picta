use std::collections::HashMap;
use std::path::Path;

use tiny_skia::Pixmap;

use crate::asset;
use crate::dsl;
use crate::font::FontCtx;
use crate::layout;
use crate::oracle::{self, Report};
use crate::probe;
use crate::render;
use crate::workflow;

pub struct RunOptions<'a> {
    pub output: Option<&'a Path>,
    pub debug: Option<&'a Path>,
    pub include_nodes: bool,
    pub strict: bool,
    pub size_override: Option<(u32, u32)>,
    pub scale: f32,
    pub quality: u8,
    pub autofix: bool,
    pub vars: Option<&'a HashMap<String, String>>,
    pub sandbox_root: Option<&'a Path>,
}

impl Default for RunOptions<'_> {
    fn default() -> Self {
        Self {
            output: None,
            debug: None,
            include_nodes: false,
            strict: false,
            size_override: None,
            scale: 1.0,
            quality: 90,
            autofix: false,
            vars: None,
            sandbox_root: None,
        }
    }
}

pub fn execute_dsl(
    src: &str,
    base_dir: &Path,
    font_ctx: &mut FontCtx,
    opts: RunOptions<'_>,
) -> Result<Report, String> {
    execute_dsl_pixmap(src, base_dir, font_ctx, opts).map(|(r, _)| r)
}

pub fn execute_dsl_pixmap(
    src: &str,
    base_dir: &Path,
    font_ctx: &mut FontCtx,
    opts: RunOptions<'_>,
) -> Result<(Report, Pixmap), String> {
    let empty_vars = HashMap::new();
    let vars = opts.vars.unwrap_or(&empty_vars);
    let pages = workflow::preprocess_pages(src, vars)?;
    let page_src = &pages[0];
    execute_single_page_pixmap(page_src, base_dir, font_ctx, &opts)
}

pub fn execute_single_page_pixmap(
    page_src: &str,
    base_dir: &Path,
    font_ctx: &mut FontCtx,
    opts: &RunOptions<'_>,
) -> Result<(Report, Pixmap), String> {
    let expanded = probe::resolve_palette_tokens_guarded(page_src, base_dir, opts.sandbox_root)?;
    let mut doc = dsl::parse(&expanded)?;
    asset::validate_doc_paths(&mut doc, base_dir, opts.sandbox_root)?;
    if let Some((w, h)) = opts.size_override {
        doc.width = w;
        doc.height = h;
    }
    let scale = opts.scale.clamp(0.25, 4.0);
    doc.scale_by(scale);

    font_ctx.set_sandbox_root(opts.sandbox_root);
    let mut all_fixes: Vec<String> = Vec::new();
    let max_passes = if opts.autofix { 3 } else { 1 };
    let mut resolved = Vec::new();
    let mut out_pm: Option<Pixmap> = None;
    let mut report: Option<Report> = None;

    for pass in 0..max_passes {
        resolved = match layout::solve(&doc, font_ctx, base_dir) {
            Ok(r) => r,
            Err(e) => {
                font_ctx.set_sandbox_root(None);
                return Err(e);
            }
        };
        let out = match render::render(&doc, &resolved, font_ctx, base_dir) {
            Ok(o) => o,
            Err(e) => {
                font_ctx.set_sandbox_root(None);
                return Err(e);
            }
        };
        let rep = oracle::inspect(
            &out.pixmap,
            &resolved,
            &out.text_samples,
            font_ctx,
            opts.output.map(|p| p.display().to_string()),
            opts.debug.map(|p| p.display().to_string()),
            opts.include_nodes,
            opts.strict,
            scale,
        );
        out_pm = Some(out.pixmap);
        if opts.autofix && pass + 1 < max_passes && !rep.diagnostics.is_empty() {
            let fixes = workflow::apply_autofix(&mut doc, &rep);
            if !fixes.is_empty() {
                all_fixes.extend(fixes);
                continue;
            }
        }
        report = Some(rep);
        break;
    }
    font_ctx.set_sandbox_root(None);

    let pixmap = out_pm.expect("render executed at least once");
    let mut report = report.expect("oracle executed at least once");
    if !all_fixes.is_empty() {
        report.autofixes = Some(all_fixes);
    }

    if let Some(p) = opts.output {
        render::save_pixmap_with_quality(&pixmap, p, opts.quality)?;
    }
    if let Some(dp) = opts.debug {
        let flags: Vec<(&str, &str)> = report
            .diagnostics
            .iter()
            .map(|d| (d.node.as_str(), d.severity))
            .collect();
        let dbg_pm = render::render_debug_overlay(&pixmap, &resolved, &flags, font_ctx);
        render::save_pixmap_with_quality(&dbg_pm, dp, opts.quality)?;
    }

    Ok((report, pixmap))
}

/// Parse, validate, scale, and lay out a single page ONCE (for reuse across animated frames).
pub fn prepare_page_layout(
    page_src: &str,
    base_dir: &Path,
    font_ctx: &mut FontCtx,
    size_override: Option<(u32, u32)>,
    scale: f32,
    sandbox_root: Option<&Path>,
) -> Result<(dsl::Document, Vec<layout::ResolvedNode>), String> {
    let expanded = probe::resolve_palette_tokens_guarded(page_src, base_dir, sandbox_root)?;
    let mut doc = dsl::parse(&expanded)?;
    asset::validate_doc_paths(&mut doc, base_dir, sandbox_root)?;
    if let Some((w, h)) = size_override {
        doc.width = w;
        doc.height = h;
    }
    let scale = scale.clamp(0.25, 4.0);
    doc.scale_by(scale);

    font_ctx.set_sandbox_root(sandbox_root);
    let resolved = layout::solve(&doc, font_ctx, base_dir);
    font_ctx.set_sandbox_root(None);
    Ok((doc, resolved?))
}

/// Fast-path render of a pre-resolved scene skipping Visual Oracle inspection (ideal for animation frames).
pub fn render_resolved_fast(
    doc: &dsl::Document,
    resolved: &[layout::ResolvedNode],
    font_ctx: &mut FontCtx,
    base_dir: &Path,
) -> Result<Pixmap, String> {
    render::render(doc, resolved, font_ctx, base_dir).map(|o| o.pixmap)
}

/// Render a pre-resolved scene WITH Visual Oracle inspection (used by `--at` / `--storyboard` QA).
#[allow(clippy::too_many_arguments)]
pub fn render_resolved_with_oracle(
    doc: &dsl::Document,
    resolved: &[layout::ResolvedNode],
    font_ctx: &mut FontCtx,
    base_dir: &Path,
    output: Option<String>,
    include_nodes: bool,
    strict: bool,
    scale: f32,
) -> Result<(Report, Pixmap), String> {
    let out = render::render(doc, resolved, font_ctx, base_dir)?;
    let rep = oracle::inspect(
        &out.pixmap,
        resolved,
        &out.text_samples,
        font_ctx,
        output,
        None,
        include_nodes,
        strict,
        scale,
    );
    Ok((rep, out.pixmap))
}

pub fn execute_tweak(
    src: &str,
    ops: &[workflow::TweakOp],
    base_dir: &Path,
    font_ctx: &mut FontCtx,
    opts: RunOptions<'_>,
) -> Result<(String, Vec<String>, Report), String> {
    let (patched, changes) = workflow::apply_tweaks(src, ops)?;
    let report = execute_dsl(&patched, base_dir, font_ctx, opts)?;
    Ok((patched, changes, report))
}

pub fn save_contact_sheet(
    tiles: &[(String, Pixmap)],
    title: &str,
    path: &Path,
    quality: u8,
    font_ctx: &mut FontCtx,
) -> Result<String, String> {
    let sheet = workflow::compose_contact_sheet(tiles, title, font_ctx)?;
    render::save_pixmap_with_quality(&sheet, path, quality)?;
    Ok(path.display().to_string())
}

pub fn roll_up_status(current: &'static str, next: &str) -> &'static str {
    if next == "error" || current == "error" {
        "error"
    } else if next == "warning" || current == "warning" {
        "warning"
    } else {
        "ok"
    }
}
