use std::collections::HashMap;
use std::env;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};

use picta::{
    execute_dsl, execute_dsl_pixmap, execute_single_page_pixmap, execute_tweak, export_timeline,
    is_timeline_dsl, load_data_rows, parse_size_or_preset, preprocess_pages,
    probe_image_with_scaffold, render_timeline_at, render_timeline_storyboard, roll_up_status,
    save_contact_sheet, serve_mcp_stdio, AnimateOptions, FontCtx, RunOptions, TweakOp,
};
use tiny_skia::Pixmap;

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
           picta render <spec.picta|-> -o <out.png|.jpg|.webp|.mp4|.gif> [--presets og,xhs] [--var k=v] [--scale 2] [--quality 85] [--autofix] [--contact-sheet <sheet.png>] [--debug <dbg.png>] [--jobs N] [--strict]\n  \
           picta animate <spec.picta|-> -o <out.mp4|.webm|.gif|.png|dir> [--fps 30] [--at SEC] [--storyboard N] [--shutter 0.5] [--samples 4] [--preset hd] [--scale 1] [--quality 90] [--jobs N] [--var k=v] [--strict]\n  \
           picta inspect <spec.picta|-> [--preset og] [--var k=v] [--scale 2] [--autofix] [--strict]\n  \
           picta probe <image> [--scaffold[=auto|vertical|cinema]]\n  \
           picta tweak <spec.picta|-> [--set node.prop=val ...] [--nudge node=dx,dy ...] [-i|--in-place] [-o <out>] [--preset og] [--scale 1] [--quality 90] [--strict]\n  \
           picta batch <template.picta> --data <rows.jsonl|csv> --out-dir <dir> [--pattern \"{{_index}}.png\"] [--preset og] [--scale 1] [--quality 90] [--autofix] [--contact-sheet <sheet.png>] [--jobs N] [--strict]\n  \
           picta mcp [--root <dir>]\n",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty()
        || args[0] == "-h"
        || args[0] == "--help"
        || args.iter().skip(1).any(|a| a == "-h" || a == "--help")
    {
        print_help();
        return;
    }

    let res: Result<bool, String> = match args[0].as_str() {
        "probe" => run_probe(&args[1..]).map(|_| true),
        cmd => {
            let mut font_ctx = FontCtx::new();
            match cmd {
                "render" => run_render(&args[1..], &mut font_ctx),
                "animate" => run_animate(&args[1..], &mut font_ctx),
                "inspect" => run_inspect(&args[1..], &mut font_ctx),
                "tweak" => run_tweak(&args[1..], &mut font_ctx),
                "batch" => run_batch(&args[1..], &mut font_ctx),
                "mcp" => run_mcp(&args[1..], &mut font_ctx).map(|_| true),
                other => Err(format!(
                    "unknown subcommand '{other}' (expected: render, animate, inspect, probe, tweak, batch, mcp)"
                )),
            }
        }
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
    jobs: usize,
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
            jobs: 0,
            autofix: false,
            strict: false,
        }
    }
}

fn effective_workers(jobs: usize, total: usize) -> usize {
    if total <= 1 {
        return 1;
    }
    let auto = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 8);
    let w = if jobs > 0 { jobs.clamp(1, 16) } else { auto };
    w.min(total)
}

/// Run `total` indexed tasks in parallel using a bounded worker pool (reusing 1 `FontCtx` per worker),
/// preserving deterministic index order in the returned `Vec<T>`.
fn map_parallel<T, F>(
    total: usize,
    jobs: usize,
    main_fc: &mut FontCtx,
    f: F,
) -> Result<Vec<T>, String>
where
    T: Send,
    F: Fn(usize, &mut FontCtx) -> Result<T, String> + Sync,
{
    let workers = effective_workers(jobs, total);
    if workers <= 1 {
        let mut out = Vec::with_capacity(total);
        for idx in 0..total {
            out.push(f(idx, main_fc)?);
        }
        return Ok(out);
    }

    let next_idx = AtomicUsize::new(0);
    let f_ref = &f;
    let next_ref = &next_idx;
    let results: Vec<Vec<(usize, T)>> = std::thread::scope(|s| -> Result<Vec<Vec<(usize, T)>>, String> {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            handles.push(s.spawn(move || -> Result<Vec<(usize, T)>, String> {
                let mut fc = FontCtx::new();
                let mut local = Vec::new();
                loop {
                    let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                    if idx >= total {
                        break;
                    }
                    local.push((idx, f_ref(idx, &mut fc)?));
                }
                Ok(local)
            }));
        }
        let mut chunks = Vec::with_capacity(workers);
        for h in handles {
            chunks.push(h.join().map_err(|_| "worker thread panicked".to_string())??);
        }
        Ok(chunks)
    })?;

    let mut slots: Vec<Option<T>> = (0..total).map(|_| None).collect();
    for chunk in results {
        for (idx, val) in chunk {
            slots[idx] = Some(val);
        }
    }
    Ok(slots.into_iter().map(|v| v.expect("all jobs completed")).collect())
}

impl CommonCli<'_> {
    fn single_size_override(&self) -> Result<Option<(u32, u32)>, String> {
        self.presets.first().map(|p| parse_size_or_preset(p)).transpose()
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
            "--jobs" | "-j" => c.jobs = self.take_parse("--jobs")?,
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
    serve_mcp_stdio(font_ctx, root.as_deref())
}

fn run_tweak(args: &[String], font_ctx: &mut FontCtx) -> Result<bool, String> {
    let mut cur = ArgCursor::new(args);
    let mut c = CommonCli::default();
    let mut in_place = false;
    let mut ops: Vec<TweakOp> = Vec::new();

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
                ops.push(TweakOp::Set {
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
                ops.push(TweakOp::Nudge {
                    node_id: node.trim().to_string(),
                    dx,
                    dy,
                });
            }
            "-i" | "--in-place" => in_place = true,
            _ if cur.parse_common(
                arg,
                &mut c,
                CliCaps {
                    output: true,
                    contact_sheet: false,
                    presets_multi: false,
                    vars: false,
                    quality: true,
                    autofix: false,
                    stdin: true,
                },
            )? => {}
            s => return Err(format!("unknown tweak flag '{s}'")),
        }
    }

    let input_path = c.input.ok_or("missing input .picta file (or '-' for stdin)")?;
    let (src, base_dir) = read_input(input_path)?;
    let size_override = c.single_size_override()?;
    let (patched, changes, report) = execute_tweak(
        &src,
        &ops,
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
    if in_place && input_path != "-" {
        std::fs::write(input_path, &patched)
            .map_err(|e| format!("failed writing '{input_path}': {e}"))?;
    }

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

fn run_animate(args: &[String], font_ctx: &mut FontCtx) -> Result<bool, String> {
    let mut cur = ArgCursor::new(args);
    let mut c = CommonCli::default();
    let mut fps: Option<u32> = None;
    let mut at_sec: Option<f32> = None;
    let mut storyboard: Option<usize> = None;
    let mut shutter: Option<f32> = None;
    let mut samples: Option<u32> = None;

    while let Some(arg) = cur.next() {
        match arg {
            "--fps" => fps = Some(cur.take_parse("--fps")?),
            "--at" => {
                let raw = cur.take("missing seconds after --at")?;
                let v: f32 = raw
                    .trim()
                    .strip_suffix('s')
                    .unwrap_or(raw.trim())
                    .parse()
                    .map_err(|_| format!("invalid --at '{raw}'"))?;
                at_sec = Some(v.max(0.0));
            }
            "--storyboard" => storyboard = Some(cur.take_parse("--storyboard")?),
            "--shutter" => shutter = Some(cur.take_parse("--shutter")?),
            "--samples" => samples = Some(cur.take_parse("--samples")?),
            _ if cur.parse_common(
                arg,
                &mut c,
                CliCaps {
                    output: true,
                    contact_sheet: false,
                    presets_multi: false,
                    vars: true,
                    quality: true,
                    autofix: false,
                    stdin: true,
                },
            )? => {}
            s => return Err(format!("unknown animate flag '{s}'")),
        }
    }

    let input_path = c.input.ok_or("missing input .picta timeline file (or '-' for stdin)")?;
    let (src, base_dir) = read_input(input_path)?;
    let size_override = c.single_size_override()?;
    let opts = AnimateOptions {
        fps_override: fps,
        shutter_override: shutter,
        samples_override: samples,
        size_override,
        scale: c.scale,
        quality: c.quality,
        jobs: c.jobs,
        strict: c.strict,
        vars: Some(&c.vars),
        sandbox_root: None,
    };

    if let Some(count) = storyboard {
        let out_path = c.output.ok_or("missing required -o <storyboard.png> path")?;
        let val = render_timeline_storyboard(&src, &base_dir, count, &out_path, &opts, font_ctx)?;
        let ok = val["status"].as_str() != Some("error");
        println!("{}", serde_json::to_string_pretty(&val).unwrap());
        return Ok(ok);
    }

    if let Some(sec) = at_sec {
        let (rep, _) = render_timeline_at(&src, &base_dir, sec, c.output.as_deref(), &opts, font_ctx)?;
        let ok = rep.status != "error";
        println!("{}", serde_json::to_string_pretty(&rep).unwrap());
        return Ok(ok);
    }

    let out_path = c.output.ok_or("missing required -o <out.mp4|.webm|.gif|.png|dir> path")?;
    let val = export_timeline(&src, &base_dir, &out_path, &opts, font_ctx)?;
    println!("{}", serde_json::to_string_pretty(&val).unwrap());
    Ok(true)
}

fn run_render(args: &[String], font_ctx: &mut FontCtx) -> Result<bool, String> {
    let mut cur = ArgCursor::new(args);
    let mut c = CommonCli::default();
    let mut debug: Option<PathBuf> = None;
    let mut fps: Option<u32> = None;
    let mut at_sec: Option<f32> = None;
    let mut storyboard: Option<usize> = None;
    let mut shutter: Option<f32> = None;
    let mut samples: Option<u32> = None;

    while let Some(arg) = cur.next() {
        match arg {
            "--debug" => debug = Some(PathBuf::from(cur.take("missing path after --debug")?)),
            "--fps" => fps = Some(cur.take_parse("--fps")?),
            "--at" => {
                let raw = cur.take("missing seconds after --at")?;
                let v: f32 = raw
                    .trim()
                    .strip_suffix('s')
                    .unwrap_or(raw.trim())
                    .parse()
                    .map_err(|_| format!("invalid --at '{raw}'"))?;
                at_sec = Some(v.max(0.0));
            }
            "--storyboard" => storyboard = Some(cur.take_parse("--storyboard")?),
            "--shutter" => shutter = Some(cur.take_parse("--shutter")?),
            "--samples" => samples = Some(cur.take_parse("--samples")?),
            _ if cur.parse_common(
                arg,
                &mut c,
                CliCaps {
                    output: true,
                    contact_sheet: true,
                    presets_multi: true,
                    vars: true,
                    quality: true,
                    autofix: true,
                    stdin: true,
                },
            )? => {}
            s => return Err(format!("unknown flag '{s}'")),
        }
    }

    let input_path = c.input.ok_or("missing input DSL file (or '-' for stdin)")?;
    let (src, base_dir) = read_input(input_path)?;

    // Auto-dispatch `timeline` documents to the motion engine.
    if is_timeline_dsl(&src) {
        let size_override = c.single_size_override()?;
        let opts = AnimateOptions {
            fps_override: fps,
            shutter_override: shutter,
            samples_override: samples,
            size_override,
            scale: c.scale,
            quality: c.quality,
            jobs: c.jobs,
            strict: c.strict,
            vars: Some(&c.vars),
            sandbox_root: None,
        };
        if let Some(count) = storyboard {
            let out_path = c.output.ok_or("missing required -o <storyboard.png> path")?;
            let val = render_timeline_storyboard(&src, &base_dir, count, &out_path, &opts, font_ctx)?;
            let ok = val["status"].as_str() != Some("error");
            println!("{}", serde_json::to_string_pretty(&val).unwrap());
            return Ok(ok);
        }
        if let Some(sec) = at_sec {
            let (rep, _) = render_timeline_at(&src, &base_dir, sec, c.output.as_deref(), &opts, font_ctx)?;
            let ok = rep.status != "error";
            println!("{}", serde_json::to_string_pretty(&rep).unwrap());
            return Ok(ok);
        }
        let out_path = c.output.ok_or("missing required -o <output> path")?;
        let val = export_timeline(&src, &base_dir, &out_path, &opts, font_ctx)?;
        println!("{}", serde_json::to_string_pretty(&val).unwrap());
        return Ok(true);
    }

    let out_path = c.output.take().ok_or("missing required -o <output> path")?;
    let pages = preprocess_pages(&src, &c.vars)?;

    // Multi-page carousel / deck document (parallelized; only retain Pixmaps when --contact-sheet is set).
    if pages.len() > 1 {
        let size_override = c.single_size_override()?;
        let want_sheet = c.contact_sheet.is_some();
        let pages_ref = &pages;
        let out_ref = &out_path;
        let dbg_ref = debug.as_deref();
        let base_ref = &base_dir;
        let vars_ref = &c.vars;

        let items = map_parallel(pages.len(), c.jobs, font_ctx, |idx, fc| {
            let tag = format!("{:02}", idx + 1);
            let p_out = expand_indexed_path(out_ref, "{page}", &tag);
            let p_dbg = dbg_ref.map(|d| expand_indexed_path(d, "{page}", &tag));
            let opts = RunOptions {
                output: Some(&p_out),
                debug: p_dbg.as_deref(),
                include_nodes: false,
                strict: c.strict,
                size_override,
                scale: c.scale,
                quality: c.quality,
                autofix: c.autofix,
                vars: Some(vars_ref),
                sandbox_root: None,
            };
            let (rep, pm) = execute_single_page_pixmap(&pages_ref[idx], base_ref, fc, &opts)?;
            let tile = if want_sheet { Some((format!("Page {tag}"), pm)) } else { None };
            Ok((idx + 1, rep, tile))
        })?;

        let mut page_reports = Vec::with_capacity(items.len());
        let mut tiles: Vec<(String, Pixmap)> = Vec::new();
        let mut overall = "ok";
        for (page_num, rep, tile) in items {
            overall = roll_up_status(overall, rep.status);
            if let Some(t) = tile {
                tiles.push(t);
            }
            page_reports.push(serde_json::json!({ "page": page_num, "report": rep }));
        }
        let mut resp = serde_json::json!({
            "status": overall,
            "pages": page_reports,
        });
        if let Some(sp) = &c.contact_sheet {
            let sheet_str = save_contact_sheet(&tiles, "Contact Sheet", sp, c.quality, font_ctx)?;
            resp["contact_sheet"] = serde_json::Value::String(sheet_str);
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
                sandbox_root: None,
            },
        )?;
        let ok = report.status != "error";
        if let Some(sp) = &c.contact_sheet {
            let label = c
                .presets
                .first()
                .map(|p| format!("{p} ({}x{})", report.size[0], report.size[1]))
                .unwrap_or_else(|| format!("Page 1 ({}x{})", report.size[0], report.size[1]));
            let sheet_str = save_contact_sheet(&[(label, pm)], "Contact Sheet", sp, c.quality, font_ctx)?;
            let mut val = serde_json::to_value(&report).unwrap();
            val["contact_sheet"] = serde_json::Value::String(sheet_str);
            println!("{}", serde_json::to_string_pretty(&val).unwrap());
        } else {
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
        }
        return Ok(ok);
    }

    let parsed_presets: Vec<(String, (u32, u32))> = c
        .presets
        .iter()
        .map(|p| Ok((p.clone(), parse_size_or_preset(p)?)))
        .collect::<Result<_, String>>()?;
    let want_sheet = c.contact_sheet.is_some();
    let page0 = &pages[0];
    let out_ref = &out_path;
    let dbg_ref = debug.as_deref();
    let base_ref = &base_dir;
    let vars_ref = &c.vars;
    let presets_ref = &parsed_presets;

    let items = map_parallel(parsed_presets.len(), c.jobs, font_ctx, |idx, fc| {
        let (ref preset, dims) = presets_ref[idx];
        let p_out = expand_preset_path(out_ref, preset);
        let p_dbg = dbg_ref.map(|d| expand_preset_path(d, preset));
        let (report, pm) = execute_single_page_pixmap(
            page0,
            base_ref,
            fc,
            &RunOptions {
                output: Some(&p_out),
                debug: p_dbg.as_deref(),
                include_nodes: false,
                strict: c.strict,
                size_override: Some(dims),
                scale: c.scale,
                quality: c.quality,
                autofix: c.autofix,
                vars: Some(vars_ref),
                sandbox_root: None,
            },
        )?;
        let tile = if want_sheet {
            Some((format!("{preset} ({}x{})", dims.0, dims.1), pm))
        } else {
            None
        };
        Ok((preset.clone(), report, tile))
    })?;

    let mut exports = Vec::with_capacity(items.len());
    let mut tiles: Vec<(String, Pixmap)> = Vec::new();
    let mut overall = "ok";
    for (preset, report, tile) in items {
        overall = roll_up_status(overall, report.status);
        if let Some(t) = tile {
            tiles.push(t);
        }
        exports.push(serde_json::json!({
            "preset": preset,
            "report": report,
        }));
    }
    let mut resp = serde_json::json!({
        "status": overall,
        "exports": exports,
    });
    if let Some(sp) = &c.contact_sheet {
        let sheet_str = save_contact_sheet(&tiles, "Multi-Preset Contact Sheet", sp, c.quality, font_ctx)?;
        resp["contact_sheet"] = serde_json::Value::String(sheet_str);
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
            CliCaps {
                output: false,
                contact_sheet: false,
                presets_multi: false,
                vars: true,
                quality: false,
                autofix: true,
                stdin: true,
            },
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
            sandbox_root: None,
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
                CliCaps {
                    output: false,
                    contact_sheet: true,
                    presets_multi: false,
                    vars: false,
                    quality: true,
                    autofix: true,
                    stdin: false,
                },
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
    let mut rows = load_data_rows(&data)?;
    let size_override = c.single_size_override()?;
    let want_sheet = c.contact_sheet.is_some();

    let prepared_rows: Vec<(String, PathBuf, HashMap<String, String>)> = rows
        .drain(..)
        .enumerate()
        .map(|(idx, mut row)| {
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
            (index_str, out_file, row)
        })
        .collect();

    let src_ref = &src;
    let base_ref = &base_dir;
    let rows_ref = &prepared_rows;

    let items = map_parallel(prepared_rows.len(), c.jobs, font_ctx, |idx, fc| {
        let (ref index_str, ref out_file, ref row) = rows_ref[idx];
        let (rep, pm) = execute_dsl_pixmap(
            src_ref,
            base_ref,
            fc,
            RunOptions {
                output: Some(out_file),
                debug: None,
                include_nodes: false,
                strict: c.strict,
                size_override,
                scale: c.scale,
                quality: c.quality,
                autofix: c.autofix,
                vars: Some(row),
                sandbox_root: None,
            },
        )?;
        let tile = if want_sheet { Some((format!("#{index_str}"), pm)) } else { None };
        Ok((idx + 1, out_file.display().to_string(), rep, tile))
    })?;

    let mut results = Vec::with_capacity(items.len());
    let mut tiles: Vec<(String, Pixmap)> = Vec::new();
    let mut overall = "ok";
    for (index, out_str, rep, tile) in items {
        overall = roll_up_status(overall, rep.status);
        if let Some(t) = tile {
            tiles.push(t);
        }
        results.push(serde_json::json!({
            "index": index,
            "output": out_str,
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
            let sheet_str = save_contact_sheet(&tiles, "Batch Contact Sheet", sp, c.quality, font_ctx)?;
            resp["contact_sheet"] = serde_json::Value::String(sheet_str);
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
    let report = probe_image_with_scaffold(Path::new(img_path), scaffold_style)?;
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    Ok(())
}
