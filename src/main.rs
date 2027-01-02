mod dsl;
mod font;
mod icon;
mod layout;
mod mcp;
mod oracle;
mod probe;
mod qr;
mod render;
mod workflow;

use std::collections::HashMap;
use std::env;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process;

use font::FontCtx;
use oracle::Report;
use tiny_skia::Pixmap;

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
    let expanded = probe::resolve_palette_tokens(page_src, base_dir)?;
    let mut doc = dsl::parse(&expanded)?;
    if let Some((w, h)) = opts.size_override {
        doc.width = w;
        doc.height = h;
    }
    let scale = opts.scale.clamp(0.25, 4.0);
    doc.scale_by(scale);

    let mut all_fixes: Vec<String> = Vec::new();
    let max_passes = if opts.autofix { 3 } else { 1 };
    let mut resolved = Vec::new();
    let mut out_pm: Option<Pixmap> = None;
    let mut report: Option<Report> = None;

    for pass in 0..max_passes {
        resolved = layout::solve(&doc, font_ctx, base_dir)?;
        let out = render::render(&doc, &resolved, font_ctx, base_dir)?;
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

    let pixmap = out_pm.expect("render executed at least once");
    let mut report = report.expect("oracle executed at least once");
    if !all_fixes.is_empty() {
        report.autofixes = Some(all_fixes);
    }

    if let Some(p) = opts.output {
        render::save_pixmap_with_quality(&pixmap, p, opts.quality)?;
    }
    if let Some(dp) = opts.debug {
        let dbg_pm = render::render_debug_overlay(&pixmap, &resolved, &report.diagnostics, font_ctx);
        render::save_pixmap_with_quality(&dbg_pm, dp, opts.quality)?;
    }

    Ok((report, pixmap))
}

fn read_input(path: &str) -> Result<(String, PathBuf), String> {
    if path == "-" {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("failed reading stdin: {e}"))?;
        let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Ok((buf, cwd))
    } else {
        let p = PathBuf::from(path);
        let text = std::fs::read_to_string(&p)
            .map_err(|e| format!("failed reading '{}': {e}", p.display()))?;
        let base = p
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        Ok((text, base))
    }
}

fn print_help() {
    eprintln!(
        "picta {} — pure-Rust single-binary 2D typography & composition engine for AI agents\n\n\
         USAGE:\n  \
           picta render <spec.picta|-> -o <out.png|.jpg|.webp> [--presets og,xhs] [--var k=v] [--scale 2] [--quality 85] [--autofix] [--contact-sheet <sheet.png>] [--debug <dbg.png>] [--strict]\n  \
           picta inspect <spec.picta|-> [--preset og] [--var k=v] [--scale 2] [--autofix] [--strict]\n  \
           picta probe <image> [--scaffold[=auto|vertical|cinema]]\n  \
           picta tweak <spec.picta|-> [--set node.prop=val ...] [--nudge node=dx,dy ...] [-i|--in-place] [-o <out>] [--preset og] [--scale 1] [--quality 90] [--strict]\n  \
           picta batch <template.picta> --data <rows.jsonl|csv> --out-dir <dir> [--pattern \"{{_index}}.png\"] [--preset og] [--scale 1] [--quality 90] [--autofix] [--contact-sheet <sheet.png>] [--strict]\n  \
           picta mcp [--root <dir>]\n",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" || args.iter().skip(1).any(|a| a == "-h" || a == "--help") {
        print_help();
        return;
    }

    let mut font_ctx = FontCtx::new();
    let res: Result<bool, String> = match args[0].as_str() {
        "render" => run_render(&args[1..], &mut font_ctx),
        "inspect" => run_inspect(&args[1..], &mut font_ctx),
        "probe" => run_probe(&args[1..]).map(|_| true),
        "tweak" => run_tweak(&args[1..], &mut font_ctx),
        "batch" => run_batch(&args[1..], &mut font_ctx),
        "mcp" => run_mcp(&args[1..], &mut font_ctx).map(|_| true),
        other => Err(format!(
            "unknown subcommand '{other}' (expected: render, inspect, probe, tweak, batch, mcp)"
        )),
    };

    match res {
        Ok(true) => {}
        Ok(false) => process::exit(1),
        Err(e) => {
            eprintln!("error: {e}");
            process::exit(1);
        }
    }
}

struct CommonCli<'a> {
    input: Option<&'a str>,
    output: Option<PathBuf>,
    contact_sheet: Option<PathBuf>,
    presets: Vec<String>,
    vars: HashMap<String, String>,
    scale: f32,
    quality: u8,
    autofix: bool,
    strict: bool,
}

impl Default for CommonCli<'_> {
    fn default() -> Self {
        Self {
            input: None,
            output: None,
            contact_sheet: None,
            presets: Vec::new(),
            vars: HashMap::new(),
            scale: 1.0,
            quality: 90,
            autofix: false,
            strict: false,
        }
    }
}

impl CommonCli<'_> {
    fn single_size_override(&self) -> Result<Option<(u32, u32)>, String> {
        self.presets.first().map(|p| dsl::parse_size_or_preset(p)).transpose()
    }
}

struct ArgCursor<'a> {
    args: &'a [String],
    i: usize,
}

#[derive(Clone, Copy)]
struct CliCaps {
    output: bool,
    contact_sheet: bool,
    presets_multi: bool,
    vars: bool,
    quality: bool,
    autofix: bool,
    stdin: bool,
}

impl<'a> ArgCursor<'a> {
    fn new(args: &'a [String]) -> Self {
        Self { args, i: 0 }
    }

    fn next(&mut self) -> Option<&'a str> {
        let s = self.args.get(self.i)?.as_str();
        self.i += 1;
        Some(s)
    }

    fn take(&mut self, msg: &str) -> Result<&'a str, String> {
        self.next().ok_or_else(|| msg.to_string())
    }

    fn take_parse<T: std::str::FromStr>(&mut self, flag: &str) -> Result<T, String> {
        let v = self.take(&format!("missing value after {flag}"))?;
        v.parse::<T>().map_err(|_| format!("invalid {flag} '{v}'"))
    }

    fn parse_common(&mut self, tok: &'a str, c: &mut CommonCli<'a>, caps: CliCaps) -> Result<bool, String> {
        match tok {
            "-o" | "--output" if caps.output => c.output = Some(PathBuf::from(self.take("missing path after -o")?)),
            "--contact-sheet" if caps.contact_sheet => {
                c.contact_sheet = Some(PathBuf::from(self.take("missing path after --contact-sheet")?));
            }
            "--preset" => c.presets.push(self.take("missing preset after --preset")?.to_string()),
            "--presets" if caps.presets_multi => {
                let raw = self.take("missing preset list after --presets")?;
                for p in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    c.presets.push(p.to_string());
                }
            }
            "--var" if caps.vars => {
                let (k, v) = parse_var_kv(self.take("missing key=value after --var")?)?;
                c.vars.insert(k, v);
            }
            "--scale" => c.scale = self.take_parse("--scale")?,
            "--quality" if caps.quality => c.quality = self.take_parse("--quality")?,
            "--autofix" if caps.autofix => c.autofix = true,
            "--strict" => c.strict = true,
            s if !s.starts_with('-') || (caps.stdin && s == "-") => {
                if c.input.is_some() {
                    return Err(format!("unexpected argument '{s}'"));
                }
                c.input = Some(s);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

fn run_mcp(args: &[String], font_ctx: &mut FontCtx) -> Result<(), String> {
    let mut cur = ArgCursor::new(args);
    let mut root: Option<PathBuf> = None;
    while let Some(arg) = cur.next() {
        match arg {
            "--root" => root = Some(PathBuf::from(cur.take("missing dir after --root")?)),
            s => return Err(format!("unknown mcp flag '{s}'")),
        }
    }
    mcp::serve_stdio(font_ctx, root.as_deref())
}

fn run_tweak(args: &[String], font_ctx: &mut FontCtx) -> Result<bool, String> {
    let mut cur = ArgCursor::new(args);
    let mut c = CommonCli::default();
    let mut in_place = false;
    let mut ops: Vec<workflow::TweakOp> = Vec::new();

    while let Some(arg) = cur.next() {
        match arg {
            "--set" | "-s" => {
                let raw = cur.take("missing node.prop=value after --set")?;
                let (lhs, val) = raw
                    .split_once('=')
                    .ok_or_else(|| format!("invalid --set '{raw}' (expected node.prop=value)"))?;
                let (node, prop) = lhs
                    .split_once('.')
                    .ok_or_else(|| format!("invalid --set '{raw}' (expected node.prop=value)"))?;
                ops.push(workflow::TweakOp::Set {
                    node_id: node.trim().to_string(),
                    prop: prop.trim().to_string(),
                    value: val.to_string(),
                });
            }
            "--nudge" => {
                let raw = cur.take("missing node=dx,dy after --nudge")?;
                let (node, coords) = raw
                    .split_once('=')
                    .ok_or_else(|| format!("invalid --nudge '{raw}' (expected node=dx,dy)"))?;
                let (xs, ys) = coords
                    .split_once(',')
                    .ok_or_else(|| format!("invalid --nudge '{raw}' (expected dx,dy)"))?;
                let dx: f32 = xs.trim().parse().map_err(|_| format!("invalid dx '{xs}'"))?;
                let dy: f32 = ys.trim().parse().map_err(|_| format!("invalid dy '{ys}'"))?;
                ops.push(workflow::TweakOp::Nudge {
                    node_id: node.trim().to_string(),
                    dx,
                    dy,
                });
            }
            "-i" | "--in-place" => in_place = true,
            _ if cur.parse_common(
                arg,
                &mut c,
                CliCaps { output: true, contact_sheet: false, presets_multi: false, vars: false, quality: true, autofix: false, stdin: true },
            )? => {}
            s => return Err(format!("unknown tweak flag '{s}'")),
        }
    }

    let input_path = c.input.ok_or("missing input .picta file (or '-' for stdin)")?;
    let (src, base_dir) = read_input(input_path)?;
    let (patched, changes) = workflow::apply_tweaks(&src, &ops)?;
    if in_place && input_path != "-" {
        std::fs::write(input_path, &patched)
            .map_err(|e| format!("failed writing '{input_path}': {e}"))?;
    }
    let size_override = c.single_size_override()?;
    let report = execute_dsl(
        &patched,
        &base_dir,
        font_ctx,
        RunOptions {
            output: c.output.as_deref(),
            include_nodes: c.output.is_none(),
            strict: c.strict,
            size_override,
            scale: c.scale,
            quality: c.quality,
            ..RunOptions::default()
        },
    )?;

    let ok = report.status != "error";
    let mut resp = serde_json::json!({
        "changes": changes,
        "report": report,
    });
    if !in_place {
        resp["dsl"] = serde_json::Value::String(patched);
    }
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
    Ok(ok)
}

fn parse_var_kv(raw: &str) -> Result<(String, String), String> {
    let (k, v) = raw
        .split_once('=')
        .ok_or_else(|| format!("invalid --var '{raw}' (expected key=value)"))?;
    let key = k.trim();
    if key.is_empty() {
        return Err("empty variable name in --var".into());
    }
    Ok((key.to_string(), v.to_string()))
}

fn run_render(args: &[String], font_ctx: &mut FontCtx) -> Result<bool, String> {
    let mut cur = ArgCursor::new(args);
    let mut c = CommonCli::default();
    let mut debug: Option<PathBuf> = None;

    while let Some(arg) = cur.next() {
        match arg {
            "--debug" => debug = Some(PathBuf::from(cur.take("missing path after --debug")?)),
            _ if cur.parse_common(
                arg,
                &mut c,
                CliCaps { output: true, contact_sheet: true, presets_multi: true, vars: true, quality: true, autofix: true, stdin: true },
            )? => {}
            s => return Err(format!("unknown flag '{s}'")),
        }
    }

    let input_path = c.input.ok_or("missing input DSL file (or '-' for stdin)")?;
    let out_path = c.output.take().ok_or("missing required -o <output> path")?;
    let (src, base_dir) = read_input(input_path)?;

    let pages = workflow::preprocess_pages(&src, &c.vars)?;

    // Multi-page carousel / deck document
    if pages.len() > 1 {
        let size_override = c.single_size_override()?;
        let mut page_reports = Vec::with_capacity(pages.len());
        let mut tiles: Vec<(String, Pixmap)> = Vec::with_capacity(pages.len());
        let mut overall = "ok";
        for (idx, page_src) in pages.iter().enumerate() {
            let tag = format!("{:02}", idx + 1);
            let p_out = expand_indexed_path(&out_path, "{page}", &tag);
            let p_dbg = debug.as_ref().map(|d| expand_indexed_path(d, "{page}", &tag));
            let opts = RunOptions {
                output: Some(&p_out),
                debug: p_dbg.as_deref(),
                include_nodes: false,
                strict: c.strict,
                size_override,
                scale: c.scale,
                quality: c.quality,
                autofix: c.autofix,
                vars: Some(&c.vars),
            };
            let (rep, pm) = execute_single_page_pixmap(page_src, &base_dir, font_ctx, &opts)?;
            if rep.status == "error" {
                overall = "error";
            } else if rep.status == "warning" && overall == "ok" {
                overall = "warning";
            }
            tiles.push((format!("Page {tag}"), pm));
            page_reports.push(serde_json::json!({ "page": idx + 1, "report": rep }));
        }
        let sheet_str = if let Some(sp) = &c.contact_sheet {
            let sheet = workflow::compose_contact_sheet(&tiles, "Contact Sheet", font_ctx)?;
            render::save_pixmap_with_quality(&sheet, sp, c.quality)?;
            Some(sp.display().to_string())
        } else {
            None
        };
        let mut resp = serde_json::json!({
            "status": overall,
            "pages": page_reports,
        });
        if let Some(s) = sheet_str {
            resp["contact_sheet"] = serde_json::Value::String(s);
        }
        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        return Ok(overall != "error");
    }

    if c.presets.len() <= 1 {
        let size_override = c.single_size_override()?;
        let (report, pm) = execute_single_page_pixmap(
            &pages[0],
            &base_dir,
            font_ctx,
            &RunOptions {
                output: Some(&out_path),
                debug: debug.as_deref(),
                include_nodes: false,
                strict: c.strict,
                size_override,
                scale: c.scale,
                quality: c.quality,
                autofix: c.autofix,
                vars: Some(&c.vars),
            },
        )?;
        let ok = report.status != "error";
        if let Some(sp) = &c.contact_sheet {
            let label = c
                .presets
                .first()
                .map(|p| format!("{p} ({}x{})", report.size[0], report.size[1]))
                .unwrap_or_else(|| format!("Page 1 ({}x{})", report.size[0], report.size[1]));
            let sheet = workflow::compose_contact_sheet(&[(label, pm)], "Contact Sheet", font_ctx)?;
            render::save_pixmap_with_quality(&sheet, sp, c.quality)?;
            let mut val = serde_json::to_value(&report).unwrap();
            val["contact_sheet"] = serde_json::Value::String(sp.display().to_string());
            println!("{}", serde_json::to_string_pretty(&val).unwrap());
        } else {
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
        }
        return Ok(ok);
    }

    let mut exports = Vec::with_capacity(c.presets.len());
    let mut tiles: Vec<(String, Pixmap)> = Vec::with_capacity(c.presets.len());
    let mut overall = "ok";
    for preset in &c.presets {
        let dims = dsl::parse_size_or_preset(preset)?;
        let p_out = expand_preset_path(&out_path, preset);
        let p_dbg = debug.as_ref().map(|d| expand_preset_path(d, preset));
        let (report, pm) = execute_single_page_pixmap(
            &pages[0],
            &base_dir,
            font_ctx,
            &RunOptions {
                output: Some(&p_out),
                debug: p_dbg.as_deref(),
                include_nodes: false,
                strict: c.strict,
                size_override: Some(dims),
                scale: c.scale,
                quality: c.quality,
                autofix: c.autofix,
                vars: Some(&c.vars),
            },
        )?;
        if report.status == "error" {
            overall = "error";
        } else if report.status == "warning" && overall == "ok" {
            overall = "warning";
        }
        tiles.push((format!("{preset} ({}x{})", dims.0, dims.1), pm));
        exports.push(serde_json::json!({
            "preset": preset,
            "report": report,
        }));
    }
    let sheet_str = if let Some(sp) = &c.contact_sheet {
        let sheet = workflow::compose_contact_sheet(&tiles, "Multi-Preset Contact Sheet", font_ctx)?;
        render::save_pixmap_with_quality(&sheet, sp, c.quality)?;
        Some(sp.display().to_string())
    } else {
        None
    };
    let mut resp = serde_json::json!({
        "status": overall,
        "exports": exports,
    });
    if let Some(s) = sheet_str {
        resp["contact_sheet"] = serde_json::Value::String(s);
    }
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
    Ok(overall != "error")
}

fn expand_indexed_path(base: &Path, token: &str, value: &str) -> PathBuf {
    let raw = base.to_string_lossy();
    if raw.contains(token) {
        return PathBuf::from(raw.replace(token, value));
    }
    let stem = base.file_stem().and_then(|s| s.to_str()).unwrap_or("out");
    let ext = base.extension().and_then(|s| s.to_str()).unwrap_or("png");
    let file_name = format!("{stem}_{value}.{ext}");
    match base.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(file_name),
        _ => PathBuf::from(file_name),
    }
}

fn expand_preset_path(base: &Path, preset: &str) -> PathBuf {
    let safe = preset.replace([':', '/'], "x");
    expand_indexed_path(base, "{preset}", &safe)
}

fn run_inspect(args: &[String], font_ctx: &mut FontCtx) -> Result<bool, String> {
    let mut cur = ArgCursor::new(args);
    let mut c = CommonCli::default();
    while let Some(arg) = cur.next() {
        if !cur.parse_common(
            arg,
            &mut c,
            CliCaps { output: false, contact_sheet: false, presets_multi: false, vars: true, quality: false, autofix: true, stdin: true },
        )? {
            return Err(format!("unknown flag '{arg}'"));
        }
    }
    let input_path = c.input.ok_or("missing input DSL file (or '-' for stdin)")?;
    let (src, base_dir) = read_input(input_path)?;
    let size_override = c.single_size_override()?;

    let report = execute_dsl(
        &src,
        &base_dir,
        font_ctx,
        RunOptions {
            output: None,
            debug: None,
            include_nodes: true,
            strict: c.strict,
            size_override,
            scale: c.scale,
            quality: 90,
            autofix: c.autofix,
            vars: Some(&c.vars),
        },
    )?;

    let ok = report.status != "error";
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    Ok(ok)
}

fn run_batch(args: &[String], font_ctx: &mut FontCtx) -> Result<bool, String> {
    let mut cur = ArgCursor::new(args);
    let mut c = CommonCli::default();
    let mut data_path: Option<PathBuf> = None;
    let mut pattern = "{_index}.png".to_string();

    while let Some(arg) = cur.next() {
        match arg {
            "--data" => data_path = Some(PathBuf::from(cur.take("missing path after --data")?)),
            "--out-dir" => c.output = Some(PathBuf::from(cur.take("missing dir after --out-dir")?)),
            "--pattern" => pattern = cur.take("missing pattern after --pattern")?.to_string(),
            _ if cur.parse_common(
                arg,
                &mut c,
                CliCaps { output: false, contact_sheet: true, presets_multi: false, vars: false, quality: true, autofix: true, stdin: false },
            )? => {}
            s => return Err(format!("unknown flag '{s}'")),
        }
    }

    let tpl = c.input.ok_or("missing template .picta path for batch")?;
    let data = data_path.ok_or("missing --data <rows.jsonl|csv> for batch")?;
    let out_dir = c.output.take().ok_or("missing --out-dir <dir> for batch")?;
    std::fs::create_dir_all(&out_dir)
        .map_err(|e| format!("failed creating out-dir '{}': {e}", out_dir.display()))?;

    let (src, base_dir) = read_input(tpl)?;
    let rows = workflow::load_data_rows(&data)?;
    let size_override = c.single_size_override()?;

    let mut results = Vec::with_capacity(rows.len());
    let mut tiles: Vec<(String, Pixmap)> = Vec::new();
    let mut overall = "ok";

    for (idx, mut row) in rows.into_iter().enumerate() {
        let index_str = format!("{:02}", idx + 1);
        row.entry("_index".into()).or_insert_with(|| index_str.clone());
        row.entry("_row".into()).or_insert_with(|| (idx + 1).to_string());

        let mut fname = pattern.clone();
        for (k, v) in &row {
            let safe: String = v
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                .take(40)
                .collect();
            fname = fname.replace(&format!("{{{k}}}"), &safe);
        }
        let out_file = out_dir.join(fname);
        let (rep, pm) = execute_dsl_pixmap(
            &src,
            &base_dir,
            font_ctx,
            RunOptions {
                output: Some(&out_file),
                debug: None,
                include_nodes: false,
                strict: c.strict,
                size_override,
                scale: c.scale,
                quality: c.quality,
                autofix: c.autofix,
                vars: Some(&row),
            },
        )?;
        if rep.status == "error" {
            overall = "error";
        } else if rep.status == "warning" && overall == "ok" {
            overall = "warning";
        }
        if c.contact_sheet.is_some() {
            tiles.push((format!("#{index_str}"), pm));
        }
        results.push(serde_json::json!({
            "index": idx + 1,
            "output": out_file.display().to_string(),
            "status": rep.status,
            "diagnostics": rep.diagnostics,
        }));
    }

    let mut resp = serde_json::json!({
        "status": overall,
        "count": results.len(),
        "items": results,
    });
    if let Some(sp) = &c.contact_sheet {
        if !tiles.is_empty() {
            let sheet = workflow::compose_contact_sheet(&tiles, "Batch Contact Sheet", font_ctx)?;
            render::save_pixmap_with_quality(&sheet, sp, c.quality)?;
            resp["contact_sheet"] = serde_json::Value::String(sp.display().to_string());
        }
    }
    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
    Ok(overall != "error")
}

fn run_probe(args: &[String]) -> Result<(), String> {
    let mut path: Option<&str> = None;
    let mut scaffold_style: Option<&str> = None;
    for arg in args {
        if arg == "--scaffold" {
            scaffold_style = Some("auto");
        } else if let Some(st) = arg.strip_prefix("--scaffold=") {
            scaffold_style = Some(st);
        } else if arg.starts_with('-') {
            return Err(format!("unknown flag '{arg}'"));
        } else {
            if path.is_some() {
                return Err(format!("unexpected argument '{arg}'"));
            }
            path = Some(arg);
        }
    }
    let img_path = path.ok_or("missing image path for probe")?;
    let report = probe::probe_image_with_scaffold(Path::new(img_path), scaffold_style)?;
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn clean_card_passes_oracle() {
        let dsl = r#"
canvas 800x420 #0f172a
  col @center pad=32 gap=14 max-w=680 align=center
    text "Picta v0.1" size=48 color=#ffffff bold align=center
    row gap=12 align=center
      rect bg=#38bdf8 r=8 pad=6,14
        text "PURE RUST" size=18 color=#0f172a bold
      text "Zero-dep 2D Engine for AI" size=22 color=#e2e8f0
"#;
        let mut fc = FontCtx::new();
        let rep = execute_dsl(
            dsl,
            Path::new("."),
            &mut fc,
            RunOptions { include_nodes: true, ..RunOptions::default() },
        )
        .expect("render ok");
        assert_eq!(rep.status, "ok", "unexpected diagnostics: {:?}", rep.diagnostics);
        assert!(rep.nodes.unwrap().len() >= 5);
    }

    #[test]
    fn oracle_flags_low_contrast_and_clipping_and_overlap() {
        let dsl = r#"
canvas 300x160 #f8fafc
  text "Low contrast white on near-white" @center size=20 color=#ffffff max-w=260
  rect id=a @top-left margin=10 w=120 h=60 bg=#3b82f6
  rect id=b @top-left margin=30 w=120 h=60 bg=#ef4444
  rect id=oob @bottom-right margin=-20 w=80 h=40 bg=#10b981
"#;
        let mut fc = FontCtx::new();
        let rep = execute_dsl(
            dsl,
            Path::new("."),
            &mut fc,
            RunOptions::default(),
        )
        .expect("render ok");
        let rules: Vec<&str> = rep.diagnostics.iter().map(|d| d.rule).collect();
        assert!(rules.contains(&"text_contrast"), "missing text_contrast in {rules:?}");
        assert!(rules.contains(&"overlap"), "missing overlap in {rules:?}");
        assert!(rules.contains(&"clipping"), "missing clipping in {rules:?}");
    }

    #[test]
    fn oracle_flags_blank_canvas() {
        let dsl = "canvas 200x100 #111111\n";
        let mut fc = FontCtx::new();
        let rep = execute_dsl(
            dsl,
            Path::new("."),
            &mut fc,
            RunOptions::default(),
        )
        .expect("render ok");
        assert_eq!(rep.status, "error");
        assert!(rep.diagnostics.iter().any(|d| d.rule == "blank_or_alpha"));
    }

    #[test]
    fn mcp_roundtrip_initialize_list_inspect() {
        let mut fc = FontCtx::new();
        let init = mcp::handle_request(&json!({"jsonrpc":"2.0","id":1,"method":"initialize"}), &mut fc)
            .expect("init response");
        assert_eq!(init["result"]["serverInfo"]["name"], "picta");

        let list = mcp::handle_request(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}), &mut fc)
            .expect("list response");
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 4);

        let call = mcp::handle_request(
            &json!({
                "jsonrpc":"2.0",
                "id":3,
                "method":"tools/call",
                "params": {
                    "name": "inspect",
                    "arguments": {
                        "dsl": "canvas 400x200 #0f172a\n  text \"Hello MCP\" @center size=32 color=#ffffff bold\n"
                    }
                }
            }),
            &mut fc,
        )
        .expect("call response");
        assert_eq!(call["result"]["isError"], false);
        let txt = call["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(txt).unwrap();
        assert_eq!(parsed["status"], "ok");
    }

    #[test]
    fn img_and_pipe_filters_render_cleanly() {
        let tmp = env::temp_dir().join(format!("{}_{}", std::process::id(), "picta_test_fixture.png"));
        let mut img = image::RgbaImage::new(160, 100);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgba([(x % 255) as u8, (y % 255) as u8, 200, 255]);
        }
        img.save(&tmp).expect("save fixture");

        let dsl = format!(
            "canvas 600x320 #0f172a\n  img \"{p}\" fit=cover | blur(3) | dim(0.5) | tint(#0f172a, 0.2) | grayscale()\n  col @center pad=16 gap=8\n    text \"Filtered Backdrop\" size=32 color=#ffffff bold\n  img \"{p}\" @bottom-right margin=12 w=64 | round(12) | opacity(0.9)\n",
            p = tmp.display()
        );
        let mut fc = FontCtx::new();
        let rep = execute_dsl(
            &dsl,
            Path::new("."),
            &mut fc,
            RunOptions::default(),
        )
        .expect("render with img & filters");
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(rep.status, "ok", "unexpected diagnostics: {:?}", rep.diagnostics);
    }

    #[test]
    fn fallback_font_works_and_catches_missing_glyph() {
        let mut fc = FontCtx::new_fallback_only();
        let ok_dsl = "canvas 400x160 #0f172a\n  text \"Bare Container OK\" @center size=28 color=#ffffff bold\n";
        let ok_rep = execute_dsl(
            ok_dsl,
            Path::new("."),
            &mut fc,
            RunOptions::default(),
        )
        .expect("fallback render ok");
        assert_eq!(ok_rep.status, "ok", "unexpected: {:?}", ok_rep.diagnostics);

        let cjk_dsl = "canvas 400x160 #0f172a\n  text \"中文缺字测试\" @center size=28 color=#ffffff\n";
        let bad_rep = execute_dsl(
            cjk_dsl,
            Path::new("."),
            &mut fc,
            RunOptions::default(),
        )
        .expect("missing glyph check ok");
        assert_eq!(bad_rep.status, "error");
        assert!(bad_rep.diagnostics.iter().any(|d| d.rule == "missing_glyph"));
    }

    #[test]
    fn flex_grow_pct_clip_and_fill_anchor() {
        let dsl = r#"
canvas 900x400 #0f172a
  col @center w=820 pad=24 gap=20
    text "Three-Column Layout" size=36 color=#ffffff bold
    row w=100% gap=16
      col grow bg=#1e293b r=16 pad=20 gap=8 clip
        rect @fill bg=#0f172a33
        text "Fast" size=24 color=#38bdf8 bold
        text "Sub-50ms cold start in pure Rust." size=16 color=#cbd5e1
      col grow bg=#1e293b r=16 pad=20 gap=8
        text "Safe" size=24 color=#34d399 bold
        text "Deterministic WCAG & overlap checks." size=16 color=#cbd5e1
      col grow bg=#1e293b r=16 pad=20 gap=8
        text "Tiny" size=24 color=#f472b6 bold
        text "Single 3.5MB native binary, zero deps." size=16 color=#cbd5e1
"#;
        let mut fc = FontCtx::new();
        let rep = execute_dsl(
            dsl,
            Path::new("."),
            &mut fc,
            RunOptions { include_nodes: true, ..RunOptions::default() },
        )
        .expect("grid render ok");
        assert_eq!(rep.status, "ok", "unexpected diagnostics: {:?}", rep.diagnostics);
    }

    #[test]
    fn bold_cjk_glyphs_rasterize_cleanly() {
        let mut fc = FontCtx::new();
        for bold in [false, true] {
            let shaped = fc
                .shape("缩进块+A", 26.0, 1.25, bold, dsl::Align::Start, None, Some(400.0))
                .unwrap();
            assert!(shaped.missing_glyphs.is_empty(), "bold={bold} missing: {:?}", shaped.missing_glyphs);
            let mut rendered = 0usize;
            for run in shaped.buffer.layout_runs() {
                for g in run.glyphs.iter() {
                    let phys = g.physical((0.0, 0.0), 1.0);
                    if let Some(img) = fc.swash_cache.get_image(&mut fc.font_system, phys.cache_key) {
                        if img.placement.width > 0 && img.placement.height > 0 {
                            rendered += 1;
                        }
                    }
                }
            }
            assert_eq!(rendered, 5, "bold={bold} expected all 5 glyphs rasterized");
        }
    }

    #[test]
    fn auto_color_text_fit_and_auto_scrim_guarantee_pass() {
        let dsl = r#"
canvas 600x360 #f8fafc
  col @center w=480 pad=20 gap=16
    text "Auto dark text on light canvas stays crisp and passes WCAG" size=36 color=auto max-w=440 fit bold
    rect bg=#0f172a r=12 pad=16 w=100%
      text "Auto white text on dark card" size=24 color=auto bold
    text "White text forced on white canvas healed by auto scrim" size=20 color=#ffffff max-w=440 | scrim(auto)
"#;
        let mut fc = FontCtx::new();
        let rep = execute_dsl(
            dsl,
            Path::new("."),
            &mut fc,
            RunOptions { include_nodes: true, ..RunOptions::default() },
        )
        .expect("constraint guarantees render ok");
        assert_eq!(rep.status, "ok", "unexpected diagnostics: {:?}", rep.diagnostics);
    }

    #[test]
    fn probe_detects_palette_and_quietest_anchor() {
        // Synthetic 300x300 image: calm dark navy everywhere EXCEPT noisy checkerboard in center & bottom-right.
        let mut img = image::RgbaImage::from_pixel(300, 300, image::Rgba([15, 23, 42, 255]));
        for y in 100..200 {
            for x in 100..200 {
                let v = if (x / 4 + y / 4) % 2 == 0 { 250 } else { 20 };
                img.put_pixel(x, y, image::Rgba([v, v, v, 255]));
            }
        }
        // Small vibrant cyan accent block in bottom-right.
        for y in 230..280 {
            for x in 230..280 {
                img.put_pixel(x, y, image::Rgba([56, 189, 248, 255]));
            }
        }
        let rep = probe::analyze_rgba(&img);
        assert_eq!(rep.size, [300, 300]);
        assert_eq!(rep.palette.dominant, "#0f172a");
        assert_eq!(rep.palette.text_on_dominant, "#ffffff");
        assert!(rep.busy_anchors.contains(&"@center".to_string()), "busy={:?}", rep.busy_anchors);
        assert!(!rep.quiet_anchors.contains(&"@center".to_string()), "quiet={:?}", rep.quiet_anchors);
        assert_ne!(rep.best_text_anchor, "@center");
    }

    #[test]
    fn focus_auto_and_auto_anchors_avoid_busy_zones_and_siblings() {
        // 400x200 image: bright high-contrast busy subject on the FAR RIGHT (x=280..390),
        // completely calm dark navy on the LEFT & TOP-LEFT.
        let tmp = env::temp_dir().join(format!("{}_{}", std::process::id(), "picta_test_focus_auto.png"));
        let mut img = image::RgbaImage::from_pixel(400, 200, image::Rgba([15, 23, 42, 255]));
        for y in 20..180 {
            for x in 280..390 {
                let v = if (x / 4 + y / 4) % 2 == 0 { 250 } else { 30 };
                img.put_pixel(x, y, image::Rgba([v, 180, 240, 255]));
            }
        }
        img.save(&tmp).expect("save focus fixture");

        // 1) focus=auto focal point should lean strongly right (fx > 0.7)
        let (fx, _fy) = probe::focal_point(&img, dsl::Focus::Auto);
        assert!(fx > 0.7, "expected focal x > 0.7 for right-side subject, got {fx}");

        // 2) Square crop of 400x200 with focus=auto should keep the right-side subject (sx > 120)
        let (sx, _sy, cw, ch) = probe::compute_cover_crop(&img, 200, 200, dsl::Focus::Auto);
        assert_eq!((cw, ch), (200, 200));
        assert!(sx > 120, "expected cover crop shifted right, got sx={sx}");

        // 3) @auto-bottom and second @auto should avoid busy right side and avoid overlapping each other
        let dsl = format!(
            "canvas 400x200 #0f172a\n  img \"{p}\" fit=cover\n  rect id=first @auto-bottom margin=16 w=120 h=40 bg=#0f172acc r=8\n    text \"Quiet\" size=18 color=#ffffff bold\n  rect id=second @auto-bottom margin=16 w=120 h=40 bg=#1e293bcc r=8\n    text \"Avoid\" size=18 color=#ffffff\n",
            p = tmp.display()
        );
        let mut fc = FontCtx::new();
        let rep = execute_dsl(
            &dsl,
            Path::new("."),
            &mut fc,
            RunOptions { include_nodes: true, ..RunOptions::default() },
        )
        .expect("auto anchor render ok");
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(rep.status, "ok", "diags: {:?}", rep.diagnostics);
        let nodes = rep.nodes.unwrap();
        let first = nodes.iter().find(|n| n.id == "first").unwrap();
        let second = nodes.iter().find(|n| n.id == "second").unwrap();
        // Both placed in bottom band (y > 100) and NOT overlapping each other
        assert!(first.y > 100, "first should be in bottom band: {first:?}");
        assert!(second.y > 100, "second should be in bottom band: {second:?}");
        assert_ne!(first.x, second.x, "second @auto-bottom must avoid first");
        // First should prefer calm left side over busy right side
        assert!(first.x < 180, "first should avoid busy right edge: {first:?}");
    }

    #[test]
    fn inline_rich_text_and_balance_fix_orphan_lines() {
        // Verify inline parser preserves code-like `a == b` and parses paired `**` / `==`
        let code_spans = font::parse_inline_spans("if a == b && c == d");
        assert_eq!(code_spans.len(), 1);
        assert!(!code_spans[0].mark);

        let rich_spans = font::parse_inline_spans("让 **AI** 看懂 ==自己画的图==");
        assert_eq!(rich_spans.len(), 4);
        assert!(rich_spans[1].bold && rich_spans[1].accent && rich_spans[1].text == "AI");
        assert!(rich_spans[3].mark && rich_spans[3].text == "自己画的图");

        // Headline that produces a 1-char orphan on line 2 at max-w=410 without balance
        let unbalanced = r#"
canvas 600x260 #0f172a
  col @center w=520 pad=24 gap=12
    text "零外部依赖纯血引擎构图" size=40 max-w=410 color=#ffffff bold
    text "Subtitle with distinct size" size=20 color=#cbd5e1
"#;
        let balanced = r#"
canvas 600x260 #0f172a
  col @center w=520 pad=24 gap=12
    text "零外部依赖纯血引擎构图" size=40 max-w=410 balance color=#ffffff bold
    text "Subtitle with distinct size" size=20 color=#cbd5e1
"#;
        let mut fc = FontCtx::new();
        let rep_u = execute_dsl(
            unbalanced,
            Path::new("."),
            &mut fc,
            RunOptions { include_nodes: true, ..RunOptions::default() },
        )
        .unwrap();
        let rep_b = execute_dsl(
            balanced,
            Path::new("."),
            &mut fc,
            RunOptions { include_nodes: true, ..RunOptions::default() },
        )
        .unwrap();

        assert!(
            rep_u.diagnostics.iter().any(|d| d.rule == "orphan_line" && d.severity == "hint"),
            "expected orphan_line hint, got {:?}",
            rep_u.diagnostics
        );
        assert_eq!(rep_u.status, "ok", "hints alone must keep status=ok");
        assert!(
            !rep_b.diagnostics.iter().any(|d| d.rule == "orphan_line"),
            "balance should eliminate orphan_line: {:?}",
            rep_b.diagnostics
        );
    }

    #[test]
    fn aesthetic_oracle_strict_mode_and_quantitative_fixes() {
        let tmp = env::temp_dir().join(format!("{}_{}", std::process::id(), "picta_test_tiny_img.png"));
        let img = image::RgbaImage::from_pixel(40, 40, image::Rgba([56, 189, 248, 255]));
        img.save(&tmp).expect("save tiny fixture");

        // Triggers upscale_blur (40x40 -> 160x160 = 4x), tight_edge (margin=4), flat_hierarchy (both 20px)
        let dsl = format!(
            "canvas 600x300 #0f172a\n  img \"{p}\" @top-right margin=24 w=160 h=160 fit=cover\n  text \"Too close to edge\" @top-left margin=4 size=20 color=#ffffff\n  text \"Same size second text\" @bottom-left margin=32 size=20 color=#e2e8f0\n",
            p = tmp.display()
        );
        let mut fc = FontCtx::new();
        let normal = execute_dsl(
            &dsl,
            Path::new("."),
            &mut fc,
            RunOptions::default(),
        )
        .unwrap();
        let strict = execute_dsl(
            &dsl,
            Path::new("."),
            &mut fc,
            RunOptions { strict: true, ..RunOptions::default() },
        )
        .unwrap();
        let _ = std::fs::remove_file(&tmp);

        let rules: Vec<&str> = normal.diagnostics.iter().map(|d| d.rule).collect();
        assert!(rules.contains(&"upscale_blur"), "missing upscale_blur: {rules:?}");
        assert!(rules.contains(&"tight_edge"), "missing tight_edge: {rules:?}");
        assert!(rules.contains(&"flat_hierarchy"), "missing flat_hierarchy: {rules:?}");
        assert_eq!(normal.status, "ok", "normal mode hints must not fail status");
        assert_eq!(strict.status, "warning", "strict mode must promote hints to warning");

        // Verify quantitative fix values for contrast & overlap
        let quant_dsl = r#"
canvas 320x180 #f8fafc
  text "White on white" @center size=22 color=#ffffff max-w=260
  rect id=a @top-left margin=12 w=100 h=50 bg=#3b82f6
  rect id=b @top-left margin=32 w=100 h=50 bg=#ef4444
"#;
        let qrep = execute_dsl(
            quant_dsl,
            Path::new("."),
            &mut fc,
            RunOptions::default(),
        )
        .unwrap();
        let contrast = qrep.diagnostics.iter().find(|d| d.rule == "text_contrast").unwrap();
        assert!(contrast.fix.contains("scrim(0."), "expected numeric scrim fix, got: {}", contrast.fix);
        let overlap = qrep.diagnostics.iter().find(|d| d.rule == "overlap").unwrap();
        assert!(overlap.fix.contains("px vertically"), "expected numeric shift fix, got: {}", overlap.fix);
    }

    #[test]
    fn visual_polish_grad_fade_glass_shadow_grain_render_cleanly() {
        let dsl = r#"
canvas 800x460 grad(#0f172a, #1e1b4b, 135deg)
  rect @fill bg=grad(#38bdf844 -> #a855f744, 45deg) | fade(bottom, 0.7, #0f172a) | grain(0.03)
  col @center w=640 pad=32 gap=14 bg=#ffffff1a r=20 border=#ffffff44:1 | glass(14) | shadow(0, 14, 28, #00000066)
    text "Picta **v0.2** ==Magazine Polish==" size=40 bold balance color=#ffffff accent=#38bdf8 mark=#38bdf844
    text "Linear gradients, smooth fades, frosted glass, soft shadows, and subtle film grain." size=18 color=#e2e8f0
"#;
        let mut fc = FontCtx::new();
        let rep = execute_dsl(
            dsl,
            Path::new("."),
            &mut fc,
            RunOptions { include_nodes: true, strict: true, ..RunOptions::default() },
        )
        .expect("polish render ok");
        assert_eq!(rep.status, "ok", "expected strict pass, got: {:?}", rep.diagnostics);
    }

    #[test]
    fn nested_anchored_child_parent_bounds_not_double_shifted() {
        let dsl = r#"
canvas 800x400 #0f172a
  row @center w=700 h=300 gap=24 align=center
    col grow gap=10
      text "Nested Anchor Test" size=32 color=#ffffff bold
      text "Verifies parent_bounds stays accurate inside anchored containers." size=16 color=#cbd5e1
    rect w=300 h=260 bg=#1e293b r=16
      rect @auto-bottom margin=16 bg=#0f172a r=8 pad=8,14
        text "No False Clipping" size=15 color=#ffffff bold
"#;
        let mut fc = FontCtx::new();
        let rep = execute_dsl(
            dsl,
            Path::new("."),
            &mut fc,
            RunOptions { strict: true, ..RunOptions::default() },
        )
        .unwrap();
        assert_eq!(rep.status, "ok", "unexpected false clipping: {:?}", rep.diagnostics);
    }

    #[test]
    fn nested_row_labels_do_not_inflate_column_height() {
        let dsl = r#"
canvas 1000x500 #0f172a
  col @center w=900 gap=20 align=center
    row w=100% gap=32 justify=center align=start
      col id=panel w=400 gap=12
        row w=100% justify=between align=center
          row gap=8 align=center
            rect bg=#38bdf8 r=999 pad=4,10
              text "TAG" size=14 color=#0f172a bold
            text "Longer descriptive label inside nested row" size=14 color=#e2e8f0
          text "OK" size=14 color=#34d399
        rect w=400 h=300 bg=#1e293b r=12
      col w=400 gap=12
        rect w=400 h=300 bg=#1e293b r=12
"#;
        let mut fc = FontCtx::new();
        let rep = execute_dsl(
            dsl,
            Path::new("."),
            &mut fc,
            RunOptions { include_nodes: true, ..RunOptions::default() },
        )
        .unwrap();
        assert_eq!(rep.status, "ok", "diags: {:?}", rep.diagnostics);
        let panel = rep.nodes.unwrap().into_iter().find(|n| n.id == "panel").unwrap();
        assert!(panel.h < 360, "nested row text must not inflate col height, got h={}", panel.h);
    }

    #[test]
    fn print_typography_tracking_weights_and_serif() {
        let dsl = r#"
canvas 800x400 #1c1917
  col @center w=640 gap=16
    text "EXHIBITION" id=tight size=14 weight=medium color=#f5f2eb
    text "EXHIBITION" id=wide size=14 weight=medium tracking=4 color=#f5f2eb
    text "留白之处，器物自生" id=headline size=52 serif light tracking=2 balance color=#f7f4ee
    text "以自然光影为底，让字距与比例自行说话。" id=body size=16 weight=light color=#d6d3cd
"#;
        let mut fc = FontCtx::new();
        let rep = execute_dsl(
            dsl,
            Path::new("."),
            &mut fc,
            RunOptions { include_nodes: true, strict: true, ..RunOptions::default() },
        )
        .unwrap();
        assert_eq!(rep.status, "ok", "diags: {:?}", rep.diagnostics);
        let nodes = rep.nodes.unwrap();
        let tight = nodes.iter().find(|n| n.id == "tight").unwrap();
        let wide = nodes.iter().find(|n| n.id == "wide").unwrap();
        assert!(wide.w > tight.w + 25, "tracking=4 should widen text: tight={} wide={}", tight.w, wide.w);

        // Verify re-shaping tracked text at its own measured width stays idempotent (no extra wrap).
        let st = font::TextStyle {
            size: 64.0,
            line_height: 1.24,
            weight: dsl::FontWeight::Light,
            serif: true,
            tracking: 3.0,
            align: dsl::Align::Start,
            font: None,
            accent: None,
            balance: false,
            vertical: false,
            pangu: true,
        };
        let s1 = fc.shape_styled("留白之处\n器物自生", st, Some(440.0)).unwrap();
        let s2 = fc.shape_styled("留白之处\n器物自生", st, Some(s1.width)).unwrap();
        assert_eq!(s1.metrics.line_count, 2);
        assert_eq!(s2.metrics.line_count, 2, "re-shaping tracked text at its own width must not wrap");
    }

    #[test]
    fn palette_tokens_resolve_and_preserve_quoted_strings() {
        let tmp = env::temp_dir().join(format!("{}_{}", std::process::id(), "picta_test_palette_src.png"));
        let mut img = image::RgbaImage::from_pixel(120, 120, image::Rgba([200, 185, 165, 255]));
        for y in 20..50 {
            for x in 20..50 {
                img.put_pixel(x, y, image::Rgba([210, 80, 45, 255]));
            }
        }
        img.save(&tmp).expect("save palette fixture");

        let dsl = format!(
            "canvas 600x360 palette(dark)\n  img \"{p}\" fit=cover | dim(0.35) | fade(left, 0.85, palette(dark, 0.95))\n  col @left margin=36 w=320 gap=12\n    text \"Literal palette(accent) stays text\" size=32 serif weight=light color=#ffffff accent=palette(accent)\n    text \"Harmonized accent & dark surface\" size=16 color=palette(light)\n",
            p = tmp.display()
        );
        let expanded = probe::resolve_palette_tokens(&dsl, Path::new(".")).expect("palette expand ok");
        assert!(expanded.contains("\"Literal palette(accent) stays text\""));
        assert!(!expanded.contains("fade(left, 0.5, palette("));

        let mut fc = FontCtx::new();
        let rep = execute_dsl(
            &dsl,
            Path::new("."),
            &mut fc,
            RunOptions::default(),
        )
        .expect("render with palette ok");
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(rep.status, "ok", "diags: {:?}", rep.diagnostics);
    }

    #[test]
    fn anti_slop_oracle_catches_box_in_box_pills_and_low_whitespace() {
        let sloppy = r#"
canvas 500x300 #0f172a
  col @center w=460 h=260 pad=16 gap=10 bg=#1e293b r=20 border=#ffffff33:1
    rect bg=#38bdf8 r=999 pad=4,12
      text "BADGE 1" size=12 color=#0f172a bold
    text "Cramped Box-In-Box Card" size=28 color=#ffffff bold
    row gap=8
      rect bg=#334155 r=999 pad=4,10
        text "Tag A" size=12 color=#e2e8f0
      rect bg=#334155 r=999 pad=4,10
        text "Tag B" size=12 color=#e2e8f0
      rect bg=#334155 r=999 pad=4,10
        text "Tag C" size=12 color=#e2e8f0
"#;
        let mut fc = FontCtx::new();
        let normal = execute_dsl(
            sloppy,
            Path::new("."),
            &mut fc,
            RunOptions::default(),
        )
        .unwrap();
        let strict = execute_dsl(
            sloppy,
            Path::new("."),
            &mut fc,
            RunOptions { strict: true, ..RunOptions::default() },
        )
        .unwrap();

        let rules: Vec<&str> = normal.diagnostics.iter().map(|d| d.rule).collect();
        assert!(rules.contains(&"box_in_box"), "missing box_in_box: {rules:?}");
        assert!(rules.contains(&"pill_overload"), "missing pill_overload: {rules:?}");
        assert!(rules.contains(&"low_whitespace"), "missing low_whitespace: {rules:?}");
        assert_eq!(normal.status, "ok", "anti-slop hints must keep normal status=ok");
        assert_eq!(strict.status, "warning", "strict mode must promote anti-slop hints to warning");
    }

    #[test]
    fn infographic_primitives_icon_sparkline_bar_render_cleanly() {
        let dsl = r#"
canvas 900x480 #f4f1ea
  col @center w=780 gap=24
    row w=100% justify=between align=center
      row gap=10 align=center
        icon trending-up size=22 color=#b83220 stroke=2.2
        text "Q4 PERFORMANCE BRIEF" size=12 weight=medium tracking=3 color=#18181b
      icon path="M12 2 L22 12 L12 22 L2 12 Z" size=18 color=auto fill
    rect w=100% h=1 bg=#18181b24
    row w=100% gap=48 align=center
      col grow gap=14
        text "纯 Rust 渲染管线" size=42 serif weight=light color=#18181b
        text "Built-in vector icons, smooth sparklines, and comparison bars with zero new crates." size=15 weight=light color=#57534e line-height=1.6
      col w=320 gap=14
        row w=100% justify=between align=center
          text "LATENCY TREND" size=11 weight=medium tracking=2.5 color=#57534e
          icon check size=16 color=#15803d
        sparkline 48,42,39,34,29,24,18 w=320 h=72 color=#b83220 fill=#b8322033 stroke=2.5 smooth dots
        row w=100% justify=between align=center
          text "Pass Rate" size=13 color=#18181b weight=medium
          text "94%" size=13 color=#b83220 weight=bold
        bar 94% w=100% h=8 color=grad(#b83220, #ea580c, 90deg) track=#18181b1a r=2
        bar 3/4 w=100% h=8 color=#18181b track=#18181b1a r=2
"#;
        let mut fc = FontCtx::new();
        let rep = execute_dsl(
            dsl,
            Path::new("."),
            &mut fc,
            RunOptions { include_nodes: true, strict: true, ..RunOptions::default() },
        )
        .expect("infographic render ok");
        assert_eq!(rep.status, "ok", "diags: {:?}", rep.diagnostics);
        let kinds: Vec<&str> = rep.nodes.unwrap().into_iter().map(|n| n.kind).collect();
        assert!(kinds.contains(&"icon"));
        assert!(kinds.contains(&"sparkline"));
        assert!(kinds.contains(&"bar"));
    }

    #[test]
    fn probe_scaffold_generates_valid_renderable_dsl() {
        let mut fc = FontCtx::new();

        // 1) Busy-right photographic-like image -> photo-editorial-left scaffold
        let tmp_photo = env::temp_dir().join(format!("{}_{}", std::process::id(), "picta_test_scaffold_photo.png"));
        let mut photo = image::RgbaImage::from_pixel(600, 400, image::Rgba([45, 42, 38, 255]));
        for y in 40..360 {
            for x in 320..560 {
                let v = if (x / 5 + y / 5) % 2 == 0 { 235 } else { 40 };
                photo.put_pixel(x, y, image::Rgba([v, 150, 90, 255]));
            }
        }
        photo.save(&tmp_photo).expect("save photo fixture");

        let p_rep = probe::probe_image_with_scaffold(&tmp_photo, Some("auto")).expect("probe photo ok");
        assert_eq!(p_rep.archetype, Some("photo-editorial-left"));
        let p_dsl = p_rep.scaffold.expect("expected scaffold DSL");
        let p_exec = execute_dsl(
            &p_dsl,
            Path::new("."),
            &mut fc,
            RunOptions::default(),
        )
        .expect("photo scaffold must compile and render");
        let _ = std::fs::remove_file(&tmp_photo);
        assert_eq!(p_exec.status, "ok", "photo scaffold diags: {:?}", p_exec.diagnostics);

        // 2) Clean graphic reference -> graphic scaffold
        let tmp_gfx = env::temp_dir().join(format!("{}_{}", std::process::id(), "picta_test_scaffold_gfx.png"));
        let gfx = image::RgbaImage::from_pixel(640, 400, image::Rgba([244, 241, 234, 255]));
        gfx.save(&tmp_gfx).expect("save graphic fixture");

        let g_rep = probe::probe_image_with_scaffold(&tmp_gfx, Some("auto")).expect("probe gfx ok");
        assert!(
            matches!(g_rep.archetype, Some("graphic-header-grid" | "graphic-editorial-split")),
            "got {:?}",
            g_rep.archetype
        );
        let g_dsl = g_rep.scaffold.expect("expected graphic scaffold DSL");
        let g_exec = execute_dsl(
            &g_dsl,
            Path::new("."),
            &mut fc,
            RunOptions::default(),
        )
        .expect("graphic scaffold must compile and render");
        let _ = std::fs::remove_file(&tmp_gfx);
        assert_eq!(g_exec.status, "ok", "graphic scaffold diags: {:?}", g_exec.diagnostics);
    }

    #[test]
    fn vertical_cjk_text_and_canvas_presets_render_cleanly() {
        let dsl = r#"
canvas poster #d8dce0
  text "「雾海与孤礁」\n冬日清晨" id=vtitle @top-left margin=64 size=52 serif light vertical tracking=6 line-height=1.5 color=#1d2327
  text "WINTER  RECITAL" @bottom-left margin=48 size=12 weight=medium tracking=3 color=#333c42
"#;
        let mut fc = FontCtx::new();
        let rep = execute_dsl(
            dsl,
            Path::new("."),
            &mut fc,
            RunOptions { include_nodes: true, strict: true, ..RunOptions::default() },
        )
        .expect("vertical render ok");
        assert_eq!(rep.size, [900, 1200]);
        assert_eq!(rep.status, "ok", "diags: {:?}", rep.diagnostics);
        let vt = rep.nodes.unwrap().into_iter().find(|n| n.id == "vtitle").unwrap();
        assert!(vt.h > vt.w, "vertical text should be taller than wide: {vt:?}");

        // Verify preset size_override works for og and square
        for (preset, expected) in [("og", [1200, 630]), ("square", [1080, 1080]), ("xhs", [1080, 1440])] {
            let dims = dsl::parse_size_or_preset(preset).unwrap();
            let r = execute_dsl(
                dsl,
                Path::new("."),
                &mut fc,
                RunOptions {
                    size_override: Some(dims),
                    ..RunOptions::default()
                },
            )
            .expect("preset override ok");
            assert_eq!(r.size, expected);
            assert_eq!(r.status, "ok", "preset={preset} diags: {:?}", r.diagnostics);
        }

        // Verify additional platform presets and styled scaffolds
        assert_eq!(dsl::parse_size_or_preset("wechat").unwrap(), (900, 383));
        assert_eq!(dsl::parse_size_or_preset("banner").unwrap(), (1500, 500));
        assert_eq!(dsl::parse_size_or_preset("portrait").unwrap(), (1080, 1350));
        assert_eq!(dsl::parse_size_or_preset("a4").unwrap(), (1240, 1754));

        let tmp = env::temp_dir().join(format!("{}_{}", std::process::id(), "picta_test_vertical_scaffold.png"));
        let img = image::RgbaImage::from_pixel(600, 800, image::Rgba([210, 215, 220, 255]));
        img.save(&tmp).expect("save fixture");
        for style in ["vertical", "cinema"] {
            let rep = probe::probe_image_with_scaffold(&tmp, Some(style)).unwrap();
            let dsl_out = rep.scaffold.expect("scaffold present");
            let exec = execute_dsl(
                &dsl_out,
                Path::new("."),
                &mut fc,
                RunOptions::default(),
            )
            .expect("styled scaffold must compile and render");
            assert_eq!(exec.status, "ok", "style={style} diags: {:?}", exec.diagnostics);
        }
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn qr_encoder_and_seal_render_cleanly() {
        let m = qr::encode("https://github.com/90574/picta").expect("qr encode ok");
        assert!(m.size >= 25 && (m.size - 17) % 4 == 0);
        // Top-left finder outer 7x7 corner & center must be dark
        assert!(m.get(0, 0) && m.get(6, 0) && m.get(0, 6) && m.get(3, 3));
        assert!(!m.get(1, 1) && !m.get(5, 5));
        // Alternating timing pattern on row 6
        assert!(m.get(8, 6) && !m.get(9, 6) && m.get(10, 6));

        let dsl = r#"
canvas 800x480 #f4f1ea
  col @left margin=48 w=420 gap=14
    text "静光器物展" size=52 serif light color=#18181b
    text "扫码查看展览导览与预约信息" size=16 weight=light color=#57534e
  row @bottom-right margin=48 gap=20 align=end
    seal "静光器物" size=52 baiwen
    seal "甲辰" size=44 zhuwen color=#9a3412
    qr "https://github.com/90574/picta" size=120 color=#18181b bg=#ffffff r=8 dots quiet=2
"#;
        let mut fc = FontCtx::new();
        let rep = execute_dsl(dsl, Path::new("."), &mut fc, RunOptions { include_nodes: true, strict: true, ..RunOptions::default() })
            .expect("qr + seal render ok");
        assert_eq!(rep.status, "ok", "diags: {:?}", rep.diagnostics);
        let kinds: Vec<&str> = rep.nodes.unwrap().into_iter().map(|n| n.kind).collect();
        assert!(kinds.contains(&"qr"));
        assert!(kinds.contains(&"seal"));
    }

    #[test]
    fn pangu_spacing_outline_blend_rotate_and_darkroom_filters() {
        let tmp = env::temp_dir().join(format!("{}_{}", std::process::id(), "picta_test_v04_darkroom.png"));
        let mut img = image::RgbaImage::new(240, 160);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgba([((x * 2) % 255) as u8, ((y * 2) % 255) as u8, 160, 255]);
        }
        img.save(&tmp).expect("save fixture");

        let dsl = format!(
            r#"
canvas 900x520 #141923
  img "{p}" fit=cover | duotone(#141923, #e6dccb) | contrast(1.1) | saturate(1.1) | warmth(0.15) | vignette(0.45) | dim(0.45)
  text "中文2026测试" id=pangu_on @top-left margin=36 size=32 color=#f7f4ee
  text "中文2026测试" id=pangu_off @top-left margin=92,36 size=32 raw color=#f7f4ee
  text "HOLLOW" @center size=84 bold outline=#f7f4ee:2 blend=screen
  text "SIDE  LABEL" @right margin=32 size=12 weight=medium tracking=3 rotate=90 color=auto
  img "{p}" @bottom-left margin=32 w=110 h=140 fit=cover | mask(arch)
  img "{p}" @bottom-right margin=32 w=200 h=130 fit=cover | frame(mac)
"#,
            p = tmp.display()
        );
        let mut fc = FontCtx::new();
        let rep = execute_dsl(&dsl, Path::new("."), &mut fc, RunOptions { include_nodes: true, ..RunOptions::default() })
            .expect("v0.4 filters render ok");
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(rep.status, "ok", "diags: {:?}", rep.diagnostics);
        let nodes = rep.nodes.unwrap();
        let on = nodes.iter().find(|n| n.id == "pangu_on").unwrap();
        let off = nodes.iter().find(|n| n.id == "pangu_off").unwrap();
        assert!(on.w > off.w + 6, "Pangu spacing should widen mixed CJK+digit text: on={} off={}", on.w, off.w);
    }

    #[test]
    fn scale_and_multiformat_export_jpg_webp() {
        let dsl = "canvas 400x240 #1c1917\n  text \"Retina 2x Export\" @center size=28 serif light color=#f7f4ee\n";
        let mut fc = FontCtx::new();
        let jpg_path = env::temp_dir().join(format!("{}_{}", std::process::id(), "picta_test_out_2x.jpg"));
        let webp_path = env::temp_dir().join(format!("{}_{}", std::process::id(), "picta_test_out_1x.webp"));

        let rep_2x = execute_dsl(
            dsl,
            Path::new("."),
            &mut fc,
            RunOptions {
                output: Some(&jpg_path),
                scale: 2.0,
                quality: 82,
                ..RunOptions::default()
            },
        )
        .expect("2x jpg export ok");
        assert_eq!(rep_2x.size, [800, 480]);
        assert_eq!(image::image_dimensions(&jpg_path).unwrap(), (800, 480));

        let rep_webp = execute_dsl(
            dsl,
            Path::new("."),
            &mut fc,
            RunOptions {
                output: Some(&webp_path),
                ..RunOptions::default()
            },
        )
        .expect("webp export ok");
        assert_eq!(rep_webp.size, [400, 240]);
        assert_eq!(image::image_dimensions(&webp_path).unwrap(), (400, 240));

        let _ = std::fs::remove_file(&jpg_path);
        let _ = std::fs::remove_file(&webp_path);
    }

    #[test]
    fn templates_multipage_autofix_and_batch() {
        // 1) Templates + multi-page splitting
        let multi = r#"
let bg = #18181b
canvas 500x300 {{bg}}
  text "{{title}} · {{tag|DEFAULT}}" @center size=32 color=#ffffff bold
---
canvas 500x300 {{bg}}
  text "Page 2: {{title}}" @center size=32 color=#ffffff bold
"#;
        let mut vars = HashMap::new();
        vars.insert("title".into(), "Ep01".into());
        let pages = workflow::preprocess_pages(multi, &vars).expect("preprocess ok");
        assert_eq!(pages.len(), 2);
        assert!(pages[0].contains("Ep01 · DEFAULT"));
        assert!(pages[1].contains("Page 2: Ep01"));

        // 2) Autofix heals low contrast + orphan line deterministically
        let broken = r#"
canvas 520x240 #f8fafc
  col @center w=440 gap=12
    text "零外部依赖纯血引擎构图" size=38 max-w=390 color=#ffffff bold
    text "Sub" size=18 color=#0f172a
"#;
        let mut fc = FontCtx::new();
        let before = execute_dsl(broken, Path::new("."), &mut fc, RunOptions { strict: true, ..RunOptions::default() }).unwrap();
        assert_eq!(before.status, "warning");
        let after = execute_dsl(broken, Path::new("."), &mut fc, RunOptions { strict: true, autofix: true, ..RunOptions::default() }).unwrap();
        assert_eq!(after.status, "ok", "autofix should heal warnings: {:?}", after.diagnostics);
        assert!(after.autofixes.as_ref().map(|v| !v.is_empty()).unwrap_or(false));

        // 3) CSV & JSONL batch data loader
        let pid = std::process::id();
        let csv_p = env::temp_dir().join(format!("picta_test_batch_{pid}.csv"));
        let jsonl_p = env::temp_dir().join(format!("picta_test_batch_{pid}.jsonl"));
        std::fs::write(&csv_p, "ep,title\n01,\"First, Episode\"\n02,Second\n").unwrap();
        std::fs::write(&jsonl_p, "{\"ep\":\"01\",\"title\":\"Alpha\"}\n{\"ep\":\"02\",\"title\":\"Beta\"}\n").unwrap();
        let csv_rows = workflow::load_data_rows(&csv_p).unwrap();
        let jsonl_rows = workflow::load_data_rows(&jsonl_p).unwrap();
        assert_eq!(csv_rows.len(), 2);
        assert_eq!(csv_rows[0]["title"], "First, Episode");
        assert_eq!(jsonl_rows.len(), 2);
        assert_eq!(jsonl_rows[1]["title"], "Beta");
        let _ = std::fs::remove_file(&csv_p);
        let _ = std::fs::remove_file(&jsonl_p);
    }

    #[test]
    fn ps_compositor_skew_radial_grad_text_darkroom_and_cutout_render_cleanly() {
        let tmp_key = env::temp_dir().join(format!("{}_{}", std::process::id(), "picta_test_chroma_key.png"));
        let tmp_mask = env::temp_dir().join(format!("{}_{}", std::process::id(), "picta_test_mask_img.png"));

        // Red circle on solid #00ff00 green screen
        let mut key_img = image::RgbaImage::from_pixel(120, 120, image::Rgba([0, 255, 0, 255]));
        for y in 30..90 {
            for x in 30..90 {
                key_img.put_pixel(x, y, image::Rgba([210, 30, 35, 255]));
            }
        }
        key_img.save(&tmp_key).unwrap();

        // Grayscale center mask
        let mut mask_img = image::RgbaImage::from_pixel(120, 120, image::Rgba([0, 0, 0, 255]));
        for y in 20..100 {
            for x in 20..100 {
                mask_img.put_pixel(x, y, image::Rgba([255, 255, 255, 255]));
            }
        }
        mask_img.save(&tmp_mask).unwrap();

        let dsl = format!(
            r#"
canvas 600x400 radial(#1e293b, #07090d, 0.5, 0.5, 0.85)
  rect @fill bg=radial(#dc262655, #00000000, 0.5, 0.55, 0.6) blend=screen
  text "01" @center size=220 weight=black skew=-10 scale-x=0.85 color=grad(#ffffff, #94a3b8, 180deg) decorative | glow(16, #ef444466) | chromatic(3, 0)
  img "{k}" @center w=120 h=120 fit=contain decorative | chroma_key(#00ff00, 0.34, 0.14) | rim_light(#fef08a, top, 8, 0.9)
  img "{k}" @bottom-left margin=24 w=80 h=80 fit=cover decorative | mask_img("{m}") | motion_blur(15, 10) | halftone(5, 45) | gradient_map(#09090b, #dc2626, #fef3c7)
  text "CHAMPION" @top-center margin=24 size=36 weight=black skew=-8 color=grad(#ffffff, #cbd5e1, 180deg)
"#,
            k = tmp_key.display(),
            m = tmp_mask.display()
        );
        let mut fc = FontCtx::new();
        let rep = execute_dsl(&dsl, Path::new("."), &mut fc, RunOptions { strict: true, ..RunOptions::default() })
            .expect("v0.5 compositor render ok");
        let _ = std::fs::remove_file(&tmp_key);
        let _ = std::fs::remove_file(&tmp_mask);
        assert_eq!(rep.status, "ok", "diags: {:?}", rep.diagnostics);
    }

    #[test]
    fn adjust_clipping_masks_darkroom_tweak_and_mcp_guardrail() {
        // 1) Global adjust layer + fill_img text clipping mask + clip-prev + levels/vibrance/sharpen + blend=difference
        let tmp_img = env::temp_dir().join(format!("{}_{}", std::process::id(), "picta_test_v06_tex.png"));
        let mut img = image::RgbaImage::new(200, 120);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgba([(140 + (x / 2)) as u8, (150 + (y / 2)) as u8, 240, 255]);
        }
        img.save(&tmp_img).unwrap();

        let dsl = format!(
            r#"
canvas 700x400 #0e1116
  text "PICTA" id=hero @center size=140 font="Helvetica Neue" bold | fill_img("{p}", cover)
  rect @top-left margin=24 w=60 h=60 r=30 bg=#ffffff decorative
  img "{p}" @top-left margin=24 w=60 h=60 fit=cover clip-prev decorative
  text "DIFFERENCE" @bottom-left margin=28 size=16 weight=bold tracking=3 blend=difference color=#f8fafc
  adjust | vibrance(0.2) | levels(0.02, 1.0, 0.98, 0.03, 0.97) | sharpen(0.5) | grain(0.012)
"#,
            p = tmp_img.display()
        );
        let mut fc = FontCtx::new();
        let rep = execute_dsl(&dsl, Path::new("."), &mut fc, RunOptions { strict: true, ..RunOptions::default() })
            .expect("v0.6 darkroom & clipping render ok");
        let _ = std::fs::remove_file(&tmp_img);
        assert_eq!(rep.status, "ok", "diags: {:?}", rep.diagnostics);

        // 2) Surgical tweak preserves comments and patches exact node line
        let src = "# Keep this comment\ncanvas 600x320 #111111\n  text \"Old\" id=title @top-left margin=20,30 size=32 color=#ffffff\n";
        let (patched, changes) = workflow::apply_tweaks(
            src,
            &[
                workflow::TweakOp::Set { node_id: "title".into(), prop: "text".into(), value: "New Title".into() },
                workflow::TweakOp::Set { node_id: "title".into(), prop: "size".into(), value: "48".into() },
                workflow::TweakOp::Set { node_id: "title".into(), prop: "serif".into(), value: "true".into() },
                workflow::TweakOp::Nudge { node_id: "title".into(), dx: 12.0, dy: -4.0 },
            ],
        )
        .expect("tweak ok");
        assert!(patched.starts_with("# Keep this comment\n"));
        assert!(patched.contains("\"New Title\""));
        assert!(patched.contains("size=48"));
        assert!(patched.contains("serif"));
        assert!(patched.contains("margin=16,30,20,42"));
        assert_eq!(changes.len(), 4);

        // 3) MCP tweak tool & --root guardrail
        let mcp_tweak = mcp::handle_request(
            &json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": {
                    "name": "tweak",
                    "arguments": {
                        "dsl": src,
                        "sets": [{"node": "title", "prop": "size", "value": "44"}],
                        "nudges": [{"node": "title", "dx": 10, "dy": 5}]
                    }
                }
            }),
            &mut fc,
        )
        .expect("mcp tweak resp");
        assert_eq!(mcp_tweak["result"]["isError"], false);

        let root_dir = std::fs::canonicalize(env::temp_dir()).unwrap();
        let blocked = mcp::handle_request_with_root(
            &json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "probe",
                    "arguments": { "path": "/etc/hosts" }
                }
            }),
            &mut fc,
            Some(&root_dir),
        )
        .expect("mcp guardrail resp");
        assert_eq!(blocked["result"]["isError"], true);
        assert!(blocked["result"]["content"][0]["text"].as_str().unwrap().contains("outside allowed MCP --root"));
    }

    #[test]
    fn oracle_p0_alpha_gradient_split_backdrop_scale_and_exit_code() {
        let mut fc = FontCtx::new();

        // 1) Translucent text (#ffffff40 on #0f172a -> effective ~2.1:1 < 3.0) must fail text_contrast
        let alpha_dsl = "canvas 600x200 #0f172a\n  text \"FADED ALPHA\" @center size=40 color=#ffffff40\n";
        let rep = execute_dsl(alpha_dsl, Path::new("."), &mut fc, RunOptions::default()).unwrap();
        assert!(
            rep.diagnostics.iter().any(|d| d.rule == "text_contrast" && d.detail.contains("effective alpha")),
            "expected alpha contrast warning, got: {:?}",
            rep.diagnostics
        );

        // 2) Node-level | opacity(0.25) on text must also fail text_contrast
        let op_dsl = "canvas 600x200 #0f172a\n  text \"OPACITY FILTER\" @center size=40 color=#ffffff | opacity(0.25)\n";
        let rep = execute_dsl(op_dsl, Path::new("."), &mut fc, RunOptions::default()).unwrap();
        assert!(
            rep.diagnostics.iter().any(|d| d.rule == "text_contrast"),
            "expected opacity contrast warning, got: {:?}",
            rep.diagnostics
        );

        // 3) Gradient text grad(#000000, #ffffff, 90) on white must fail text_contrast on worst stop
        let grad_dsl = "canvas 600x200 #ffffff\n  text \"GRADIENT TEXT\" @center size=40 color=grad(#000000, #ffffff, 90)\n";
        let rep = execute_dsl(grad_dsl, Path::new("."), &mut fc, RunOptions::default()).unwrap();
        assert!(
            rep.diagnostics.iter().any(|d| d.rule == "text_contrast"),
            "expected gradient worst-stop contrast warning, got: {:?}",
            rep.diagnostics
        );

        // 4) Split light/dark backdrop (left dark, right bright white) with white text must fail via p85 quantile
        let split_dsl = "\
canvas 600x200 #0f172a
  rect @right w=300 h=200 bg=#ffffff decorative
  text \"HALF INVISIBLE HEADLINE\" @center size=36 bold color=#ffffff
";
        let rep = execute_dsl(split_dsl, Path::new("."), &mut fc, RunOptions::default()).unwrap();
        assert!(
            rep.diagnostics.iter().any(|d| d.rule == "text_contrast"),
            "expected split-backdrop contrast warning, got: {:?}",
            rep.diagnostics
        );

        // 5) --scale 2 Retina export must NOT falsely trigger upscale_blur on a crisp 1x image,
        //    while genuinely upscaled low-res image at 1x still triggers upscale_blur.
        let tmp_dir = env::temp_dir();
        let crisp_png = tmp_dir.join(format!("picta_p0_crisp_{}.png", std::process::id()));
        let mut img = image::RgbaImage::new(600, 300);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgba([20, ((x / 4) % 40) as u8, ((y / 4) % 60) as u8, 255]);
        }
        img.save(&crisp_png).unwrap();
        let crisp_dsl = format!(
            "canvas 600x300 #0f172a\n  img \"{}\" fit=cover\n  text \"RETINA\" @center size=44 bold color=#ffffff\n",
            crisp_png.display()
        );
        let rep2x = execute_dsl(
            &crisp_dsl,
            Path::new("."),
            &mut fc,
            RunOptions { scale: 2.0, strict: true, ..RunOptions::default() },
        )
        .unwrap();
        assert!(
            !rep2x.diagnostics.iter().any(|d| d.rule == "upscale_blur"),
            "2x Retina export must not false-warn upscale_blur: {:?}",
            rep2x.diagnostics
        );
        let _ = std::fs::remove_file(&crisp_png);

        // 6) CLI exit code reflects status == "error" (returns Ok(false) -> exit(1))
        let blank_file = tmp_dir.join(format!("picta_p0_blank_{}.picta", std::process::id()));
        std::fs::write(&blank_file, "canvas 200x100 #111111\n").unwrap();
        let ok = run_inspect(&[blank_file.display().to_string()], &mut fc).unwrap();
        assert!(!ok, "blank canvas error report must signal non-zero exit");

        // 7) Container-level | opacity() / alpha= must propagate to child text contrast:
        //    (a) white text in col | opacity(0.4) over white canvas must fail (no false negative)
        let cont_fn = "\
canvas 600x200 #ffffff
  rect @top-left margin=8 w=20 h=20 bg=#2563eb decorative
  col @center | opacity(0.4)
    text \"INVISIBLE WHITE\" size=40 bold color=#ffffff
";
        let rep = execute_dsl(cont_fn, Path::new("."), &mut fc, RunOptions::default()).unwrap();
        assert!(
            rep.diagnostics.iter().any(|d| d.rule == "text_contrast"),
            "container opacity(0.4) white-on-white must fail text_contrast: {:?}",
            rep.diagnostics
        );

        //    (b) black text in col | opacity(0.6) and col alpha=0.6 over white canvas (~5.7:1) must pass (no false positive)
        for cont_fp in [
            "canvas 600x200 #ffffff\n  col @center | opacity(0.6)\n    text \"READABLE BLACK\" size=36 bold color=#000000\n",
            "canvas 600x200 #ffffff\n  col @center alpha=0.6\n    text \"READABLE ALPHA\" size=36 bold color=#000000\n",
        ] {
            let rep = execute_dsl(cont_fp, Path::new("."), &mut fc, RunOptions::default()).unwrap();
            assert!(
                !rep.diagnostics.iter().any(|d| d.rule == "text_contrast"),
                "container 0.6 black-on-white must pass text_contrast: {:?}",
                rep.diagnostics
            );
        }

        // 8) Post-filter color shift on text (e.g. | exposure(4) washing dark gray into white) must fail text_contrast
        let exp_dsl = "canvas 600x200 #ffffff\n  text \"WASHED OUT\" @center size=40 bold color=#333333 | exposure(4)\n";
        let rep = execute_dsl(exp_dsl, Path::new("."), &mut fc, RunOptions::default()).unwrap();
        assert!(
            rep.diagnostics.iter().any(|d| d.rule == "text_contrast"),
            "exposure(4) washed-out text must fail text_contrast: {:?}",
            rep.diagnostics
        );

        // 9) Subcommand CLI flags must reject unsupported flags (e.g., inspect -o) instead of silently dropping them
        let err = run_inspect(
            &[blank_file.display().to_string(), "-o".into(), "/tmp/should_reject.png".into()],
            &mut fc,
        );
        assert!(err.is_err(), "inspect must reject unsupported -o flag");
        let _ = std::fs::remove_file(&blank_file);

        // 10) Opaque-bg container + opacity/alpha/scrim (P1-1): real final pixel contrast
        for dsl in [
            "canvas 600x300 #ffffff\n  col @center pad=20 bg=#000000 | opacity(0.5)\n    text \"White on black\" size=20 color=#ffffff\n",
            "canvas 600x300 #ffffff\n  col @center pad=20 bg=#000000 alpha=0.5\n    text \"White on black\" size=20 color=#ffffff\n",
            "canvas 600x300 #ffffff\n  col @center pad=20 bg=#000000 | opacity(0.4)\n    text \"Large White\" size=28 bold color=#ffffff\n",
            "canvas 600x300 #ffffff\n  col @center | opacity(0.5)\n    text \"Scrim Faded\" size=28 bold color=#ffffff | scrim(auto)\n",
        ] {
            let rep = execute_dsl(dsl, Path::new("."), &mut fc, RunOptions::default()).unwrap();
            assert!(
                rep.diagnostics.iter().any(|d| d.rule == "text_contrast"),
                "expected opaque-bg/scrim opacity contrast warning for:\n{dsl}\ngot: {:?}",
                rep.diagnostics
            );
        }

        // 11) All post-filters on text (levels/contrast/fade/gradient_map/duotone/grayscale Rec.709)
        for dsl in [
            "canvas 600x200 #ffffff\n  text \"Levels\" @center size=24 color=#000000 | levels(0, 1.0, 1.0, 0.6, 1.0)\n",
            "canvas 600x200 #ffffff\n  text \"Contrast0\" @center size=20 color=#000000 | contrast(0)\n",
            "canvas 600x200 #ffffff\n  text \"Faded\" @center size=24 color=#000000 | fade(bottom, 1.0, #ffffff)\n",
            "canvas 600x200 #ffffff\n  rect @top-left margin=8 w=20 h=20 bg=#2563eb decorative\n  text \"Blanked\" @center size=28 bold color=#000000 | gradient_map(#ffffff, #ffffff)\n",
            "canvas 600x200 #ffffff\n  rect @top-left margin=8 w=20 h=20 bg=#2563eb decorative\n  text \"Duotone\" @center size=28 bold color=#000000 | duotone(#ffffff, #ffffff)\n",
        ] {
            let rep = execute_dsl(dsl, Path::new("."), &mut fc, RunOptions::default()).unwrap();
            assert!(
                rep.diagnostics.iter().any(|d| d.rule == "text_contrast"),
                "expected post-filter text_contrast warning for:\n{dsl}\ngot: {:?}",
                rep.diagnostics
            );
        }
        // Grayscale uses Rec.709 (#00ff00 -> #b6b6b6 on #303030 = 6.51:1 >= 4.5, must NOT false-warn)
        let gray_ok = "canvas 600x200 #303030\n  text \"GREEN GRAY\" @center size=20 color=#00ff00 | grayscale\n";
        let rep = execute_dsl(gray_ok, Path::new("."), &mut fc, RunOptions::default()).unwrap();
        assert!(
            !rep.diagnostics.iter().any(|d| d.rule == "text_contrast"),
            "Rec.709 grayscale green on #303030 must pass: {:?}",
            rep.diagnostics
        );

        // 12) Transform-shifted container (tx=320 moves white text off black half onto white half -> must fail)
        let shifted = "\
canvas 600x300 #ffffff
  rect @top-left margin=0 w=300 h=300 bg=#000000 decorative
  col @top-left margin=20 w=200 h=80 tx=320
    text \"MOVED WHITE\" size=28 color=#ffffff bold
";
        let rep = execute_dsl(shifted, Path::new("."), &mut fc, RunOptions::default()).unwrap();
        assert!(
            rep.diagnostics.iter().any(|d| d.rule == "text_contrast"),
            "tx-shifted white text over white half must fail text_contrast: {:?}",
            rep.diagnostics
        );

        // 13) Text color filter + scrim(auto) must pick dark scrim for lightened text & keep scrim untinted -> ok
        let tinted_scrim = "canvas 600x200 #ffffff\n  text \"Tinted\" @center size=20 color=#000000 | tint(#a0a0a0, 1.0) | scrim(auto)\n";
        let rep = execute_dsl(tinted_scrim, Path::new("."), &mut fc, RunOptions::default()).unwrap();
        assert!(
            !rep.diagnostics.iter().any(|d| d.rule == "text_contrast"),
            "tinted text with deferred scrim(auto) must pass: {:?}",
            rep.diagnostics
        );

        // 14) fill_img with white image on white canvas must fail text_contrast
        let white_png = tmp_dir.join(format!("picta_p1_white_{}.png", std::process::id()));
        image::RgbaImage::from_pixel(64, 64, image::Rgba([255, 255, 255, 255]))
            .save(&white_png)
            .unwrap();
        let fill_white = format!(
            "canvas 600x200 #ffffff\n  rect @top-left margin=8 w=20 h=20 bg=#2563eb decorative\n  text \"INVISIBLE FILL\" @center size=36 bold color=#000000 | fill_img(\"{}\", cover)\n",
            white_png.display()
        );
        let rep = execute_dsl(&fill_white, Path::new("."), &mut fc, RunOptions::default()).unwrap();
        let _ = std::fs::remove_file(&white_png);
        assert!(
            rep.diagnostics.iter().any(|d| d.rule == "text_contrast"),
            "fill_img(white) on white canvas must fail text_contrast: {:?}",
            rep.diagnostics
        );

        // 15) --scale 2 and --scale 0.5 must preserve logical WCAG large-text threshold (no Retina false negative/positive)
        let small_low = "canvas 600x300 #ffffff\n  col @center pad=20 bg=#000000 | opacity(0.5)\n    text \"White on black\" size=20 color=#ffffff\n";
        let rep2x = execute_dsl(small_low, Path::new("."), &mut fc, RunOptions { scale: 2.0, ..RunOptions::default() }).unwrap();
        assert!(
            rep2x.diagnostics.iter().any(|d| d.rule == "text_contrast"),
            "--scale 2 must still fail 20px text at 4.00:1 < 4.5: {:?}",
            rep2x.diagnostics
        );
        let large_ok = "canvas 600x200 #777777\n  text \"LARGE\" @center size=24 color=#ffffff\n";
        let rep05x = execute_dsl(large_ok, Path::new("."), &mut fc, RunOptions { scale: 0.5, ..RunOptions::default() }).unwrap();
        assert!(
            !rep05x.diagnostics.iter().any(|d| d.rule == "text_contrast"),
            "--scale 0.5 must still pass 24px large text at 4.48:1 >= 3.0: {:?}",
            rep05x.diagnostics
        );

        // 16) Non-outline_only stroke= must not treat stroke ring as background
        for dsl in [
            "canvas 600x200 #000000\n  text \"STROKED\" @center size=40 color=#ffffff stroke=#ffffff:2\n",
            "canvas 600x200 #000000\n  text \"STROKED\" @center size=20 color=#ffffff stroke=#888888:2\n",
        ] {
            let rep = execute_dsl(dsl, Path::new("."), &mut fc, RunOptions::default()).unwrap();
            assert!(
                !rep.diagnostics.iter().any(|d| d.rule == "text_contrast"),
                "stroked white text on black must pass: {:?}",
                rep.diagnostics
            );
        }

        // 17) Masked / clipped / clip-prev text must only evaluate visible glyph pixels (no bogus 1.00:1)
        for dsl in [
            "canvas 600x300 #000000\n  text \"MASKED WHITE TEXT\" @center size=40 color=#ffffff | mask(circle)\n",
            "canvas 600x300 #ffffff\n  col @center pad=0 w=140 h=50 bg=#000000 clip\n    text \"CLIPPED LONG WHITE TEXT\" size=24 color=#ffffff\n",
            "canvas 600x300 #000000\n  rect @center w=200 h=50 bg=#ffffff decorative\n  text \"CLIPPED BY PREV MASK\" @center size=28 color=#000000 clip-prev\n",
        ] {
            let rep = execute_dsl(dsl, Path::new("."), &mut fc, RunOptions::default()).unwrap();
            assert!(
                !rep.diagnostics.iter().any(|d| d.rule == "text_contrast"),
                "masked/clipped visible text must not false-warn text_contrast for:\n{dsl}\ngot: {:?}",
                rep.diagnostics
            );
        }

        // 18) alpha=0 text must warn text_contrast consistently with opacity(0), and rotate+scrim(auto) must pass
        let alpha0 = "canvas 600x200 #000000\n  rect @top-left margin=8 w=20 h=20 bg=#2563eb decorative\n  text \"INVISIBLE\" @center size=28 color=#ffffff alpha=0\n";
        let rep = execute_dsl(alpha0, Path::new("."), &mut fc, RunOptions::default()).unwrap();
        assert!(
            rep.diagnostics.iter().any(|d| d.rule == "text_contrast"),
            "alpha=0 text must warn text_contrast: {:?}",
            rep.diagnostics
        );
        let rot_scrim = "canvas 600x300 #ffffff\n  text \"SCRIM\" @center size=28 color=#ffffff rotate=30 | scrim(auto)\n";
        let rep = execute_dsl(rot_scrim, Path::new("."), &mut fc, RunOptions::default()).unwrap();
        assert!(
            !rep.diagnostics.iter().any(|d| d.rule == "text_contrast"),
            "rotated text with scrim(auto) must pass: {:?}",
            rep.diagnostics
        );

        // 19) Low-opacity + blur() must never silently drop text probes (v5 regression check)
        for dsl in [
            "canvas 600x200 #000000\n  text \"LOWALPHA\" @center size=28 color=#ffffff | opacity(0.06) | blur(5)\n",
            "canvas 600x200 #000000\n  col @center | opacity(0.06) | blur(5)\n    text \"LOWALPHA\" size=28 color=#ffffff\n",
            "canvas 600x200 #000000\n  col @center w=300 h=80 clip\n    text \"LOWALPHA\" size=28 color=#ffffff | opacity(0.06) | blur(5)\n",
            "canvas 600x200 #ffffff\n  text \"LOWALPHA\" @center size=28 color=#000000 | opacity(0.20) | blur(20)\n",
        ] {
            let rep = execute_dsl(dsl, Path::new("."), &mut fc, RunOptions::default()).unwrap();
            assert!(
                rep.diagnostics.iter().any(|d| d.rule == "text_contrast"),
                "low-opacity blurred text must still fail text_contrast for:\n{dsl}\ngot: {:?}",
                rep.diagnostics
            );
        }
    }
}
