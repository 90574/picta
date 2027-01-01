use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::dsl;
use crate::font::FontCtx;
use crate::layout::resolve_path;
use crate::probe;
use crate::workflow::{self, TweakOp};
use crate::{execute_dsl, execute_explore, RunOptions};

/// Run synchronous stdio JSON-RPC 2.0 MCP server (5 minimal tools: `render`, `inspect`, `probe`, `explore`, `tweak`).
/// When `root` is provided (`--root <dir>`), all read/write paths are sandboxed inside `root`.
pub fn serve_stdio(font_ctx: &mut FontCtx, root: Option<&Path>) -> Result<(), String> {
    let canon_root = root
        .map(|r| {
            std::fs::canonicalize(r)
                .map_err(|e| format!("invalid --root '{}': {e}", r.display()))
        })
        .transpose()?;
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();

    for line in stdin.lock().lines() {
        let line = line.map_err(|e| format!("stdin read error: {e}"))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                });
                writeln!(out, "{err}").map_err(|e| e.to_string())?;
                out.flush().map_err(|e| e.to_string())?;
                continue;
            }
        };

        if let Some(resp) = handle_request_with_root(&req, font_ctx, canon_root.as_deref()) {
            writeln!(out, "{resp}").map_err(|e| e.to_string())?;
            out.flush().map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub fn handle_request(req: &Value, font_ctx: &mut FontCtx) -> Option<Value> {
    handle_request_with_root(req, font_ctx, None)
}

pub fn handle_request_with_root(
    req: &Value,
    font_ctx: &mut FontCtx,
    root: Option<&Path>,
) -> Option<Value> {
    let id = req.get("id")?.clone(); // Notifications without id get no reply.
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "picta", "version": env!("CARGO_PKG_VERSION") }
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tools_list()),
        "tools/call" => Ok(call_tool(&params, font_ctx, root)),
        _ => Err((-32601, format!("method not found: {method}"))),
    };

    Some(match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
        Err((code, msg)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": msg }
        }),
    })
}

fn guard_path(path: &Path, root: Option<&Path>) -> Result<PathBuf, String> {
    let Some(root_dir) = root else {
        return Ok(path.to_path_buf());
    };
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root_dir.join(path)
    };
    // Canonicalize existing path or its closest existing ancestor to prevent `..` escape.
    let check_target = if resolved.exists() {
        std::fs::canonicalize(&resolved).map_err(|e| format!("path error '{}': {e}", resolved.display()))?
    } else {
        let mut anc = resolved.as_path();
        let mut tail = Vec::new();
        while !anc.exists() {
            if let Some(name) = anc.file_name() {
                tail.push(name.to_os_string());
            }
            anc = anc.parent().ok_or_else(|| format!("invalid path '{}'", resolved.display()))?;
        }
        let mut base = std::fs::canonicalize(anc).map_err(|e| format!("path error: {e}"))?;
        for seg in tail.into_iter().rev() {
            base.push(seg);
        }
        base
    };
    if !check_target.starts_with(root_dir) {
        return Err(format!(
            "path '{}' is outside allowed MCP --root '{}'",
            path.display(),
            root_dir.display()
        ));
    }
    Ok(check_target)
}

fn tools_list() -> Value {
    json!({
        "tools": [
            {
                "name": "render",
                "description": "Compile Picta indent+pipe DSL to PNG/JPG/WebP and return compact visual diagnostics JSON.",
                "inputSchema": {
                    "type": "object",
                    "required": ["dsl", "output"],
                    "properties": {
                        "dsl": { "type": "string", "description": "Picta DSL script starting with 'canvas WxH [#bg]'." },
                        "output": { "type": "string", "description": "Output image path (.png, .jpg, .webp)." },
                        "debug_output": { "type": "string", "description": "Optional path for annotated bounding-box debug PNG." },
                        "base_dir": { "type": "string", "description": "Optional base directory for relative img paths." },
                        "preset": { "type": "string", "description": "Optional canvas preset or WxH override (og, xhs, bili, square, story, poster, portrait, wechat, banner, a4)." },
                        "vars": { "type": "object", "description": "Optional template variables for {{key}} placeholders." },
                        "scale": { "type": "number", "description": "Optional DPI multiplier (e.g. 2 for crisp 2x Retina export)." },
                        "quality": { "type": "integer", "description": "JPEG quality 1..100 (default 90)." },
                        "autofix": { "type": "boolean", "description": "Automatically apply deterministic safe fixes for clipping, contrast, and orphan lines." },
                        "open": { "type": "boolean", "description": "Non-blocking: automatically open or live-refresh Picta Studio in the user's browser for one-click visual fine-tuning." },
                        "strict": { "type": "boolean", "description": "Promote aesthetic hints to warnings." }
                    }
                }
            },
            {
                "name": "inspect",
                "description": "Dry-run Picta DSL layout and Visual Oracle without writing files; returns node boxes and diagnostics JSON.",
                "inputSchema": {
                    "type": "object",
                    "required": ["dsl"],
                    "properties": {
                        "dsl": { "type": "string", "description": "Picta DSL script." },
                        "base_dir": { "type": "string", "description": "Optional base directory for relative img paths." },
                        "preset": { "type": "string", "description": "Optional canvas preset or WxH override." },
                        "vars": { "type": "object", "description": "Optional template variables for {{key}} placeholders." },
                        "scale": { "type": "number", "description": "Optional DPI multiplier." },
                        "autofix": { "type": "boolean", "description": "Auto-apply deterministic safe fixes." },
                        "strict": { "type": "boolean", "description": "Promote aesthetic hints to warnings." }
                    }
                }
            },
            {
                "name": "probe",
                "description": "Analyze an existing image deterministically without vision tokens: returns dominant/accent palette, 3x3 quietest @anchor zones, recommended text colors, and optional editable Picta DSL scaffold.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": { "type": "string", "description": "Image file path (.png, .jpg, .webp)." },
                        "base_dir": { "type": "string", "description": "Optional base directory for relative path." },
                        "scaffold": { "type": ["boolean", "string"], "description": "Emit an editable Picta DSL starting point: true/'auto', 'vertical' (Eastern vertical CJK), or 'cinema'." }
                    }
                }
            },
            {
                "name": "explore",
                "description": "Generate 4 distinct editorial poster directions (Editorial, Vertical, Cinema, Duotone) from a photo + title, render a numbered 2x2 contact sheet, and return all 4 editable DSL scripts.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path", "title", "output"],
                    "properties": {
                        "path": { "type": "string", "description": "Backdrop image path." },
                        "title": { "type": "string", "description": "Headline text." },
                        "subtitle": { "type": "string", "description": "Optional supporting subtitle." },
                        "output": { "type": "string", "description": "Output path for the 2x2 contact sheet (.png, .jpg, .webp)." },
                        "base_dir": { "type": "string", "description": "Optional base directory for relative paths." },
                        "preset": { "type": "string", "description": "Optional canvas preset or WxH override." },
                        "quality": { "type": "integer", "description": "JPEG quality 1..100 (default 90)." }
                    }
                }
            },
            {
                "name": "tweak",
                "description": "Surgically edit specific node properties (size, color, text, margin, filter, etc.) or nudge positions by node ID without regenerating the whole DSL, optionally re-rendering immediately.",
                "inputSchema": {
                    "type": "object",
                    "required": ["dsl"],
                    "properties": {
                        "dsl": { "type": "string", "description": "Existing Picta DSL script." },
                        "sets": {
                            "type": "array",
                            "description": "Property edits: [{node, prop, value}].",
                            "items": {
                                "type": "object",
                                "required": ["node", "prop", "value"],
                                "properties": {
                                    "node": { "type": "string" },
                                    "prop": { "type": "string" },
                                    "value": { "type": "string" }
                                }
                            }
                        },
                        "nudges": {
                            "type": "array",
                            "description": "Position nudges in pixels: [{node, dx, dy}].",
                            "items": {
                                "type": "object",
                                "required": ["node"],
                                "properties": {
                                    "node": { "type": "string" },
                                    "dx": { "type": "number" },
                                    "dy": { "type": "number" }
                                }
                            }
                        },
                        "output": { "type": "string", "description": "Optional output image path to render immediately." },
                        "base_dir": { "type": "string", "description": "Optional base directory for relative paths." },
                        "preset": { "type": "string", "description": "Optional canvas preset override." },
                        "strict": { "type": "boolean", "description": "Promote aesthetic hints to warnings." }
                    }
                }
            }
        ]
    })
}

fn parse_vars(val: Option<&Value>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(obj) = val.and_then(|v| v.as_object()) {
        for (k, v) in obj {
            let s = match v {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            out.insert(k.clone(), s);
        }
    }
    out
}

fn call_tool(params: &Value, font_ctx: &mut FontCtx, root: Option<&Path>) -> Value {
    let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);

    let res = match name {
        "render" => {
            let dsl_src = args.get("dsl").and_then(|v| v.as_str()).ok_or("missing 'dsl'");
            let output = args.get("output").and_then(|v| v.as_str()).ok_or("missing 'output'");
            let debug = args.get("debug_output").and_then(|v| v.as_str());
            let base = args.get("base_dir").and_then(|v| v.as_str()).unwrap_or(".");
            let strict = args.get("strict").and_then(|v| v.as_bool()).unwrap_or(false);
            let autofix = args.get("autofix").and_then(|v| v.as_bool()).unwrap_or(false);
            let open_studio = args.get("open").and_then(|v| v.as_bool()).unwrap_or(false);
            let scale = args.get("scale").and_then(|v| v.as_f64()).unwrap_or(1.0) as f32;
            let quality = args.get("quality").and_then(|v| v.as_u64()).unwrap_or(90).clamp(1, 100) as u8;
            let at_time = args.get("at").and_then(|v| v.as_f64()).map(|v| v as f32);
            let storyboard = args.get("storyboard").and_then(|v| v.as_u64()).map(|v| v as usize);
            let fps_override = args.get("fps").and_then(|v| v.as_u64()).map(|v| v as u32);
            let motion_blur = args.get("motion_blur").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
            let draft = args.get("draft").and_then(|v| v.as_bool()).unwrap_or(false);
            let vars = parse_vars(args.get("vars"));
            let preset = args
                .get("preset")
                .and_then(|v| v.as_str())
                .map(dsl::parse_size_or_preset)
                .transpose();
            match (dsl_src, output, preset) {
                (Ok(dsl_src), Ok(output), Ok(size_override)) => {
                    let safe_base = guard_path(Path::new(base), root);
                    let safe_out = guard_path(Path::new(output), root);
                    let safe_dbg = debug.map(|d| guard_path(Path::new(d), root)).transpose();
                    match (safe_base, safe_out, safe_dbg) {
                        (Ok(b), Ok(o), Ok(d)) if crate::timeline::is_timeline_dsl(dsl_src) => {
                            let _ = d;
                            if let Some(n) = storyboard {
                                crate::timeline::render_timeline_storyboard(
                                    dsl_src, &b, n, size_override, strict, Some(&vars), font_ctx,
                                )
                                .and_then(|(mut rep, sheet)| {
                                    crate::render::save_pixmap_with_quality(&sheet, &o, quality)?;
                                    rep["output"] = Value::String(o.display().to_string());
                                    Ok(serde_json::to_string(&rep).unwrap_or_else(|_| "{}".into()))
                                })
                            } else if let Some(t) = at_time {
                                crate::timeline::render_timeline_frame_at(
                                    dsl_src, &b, t, size_override, scale, false, strict, false, Some(&vars), font_ctx,
                                )
                                .and_then(|(mut rep, pm, summary)| {
                                    crate::render::save_pixmap_with_meta(&pm, &o, quality, Some(dsl_src))?;
                                    rep.output = Some(o.display().to_string());
                                    Ok(serde_json::to_string(&json!({ "report": rep, "timeline": summary })).unwrap_or_else(|_| "{}".into()))
                                })
                            } else {
                                crate::timeline::render_timeline_to_file(
                                    dsl_src,
                                    &b,
                                    &o,
                                    &crate::timeline::ExportOptions {
                                        fps_override,
                                        size_override,
                                        scale,
                                        motion_blur,
                                        range: None,
                                        draft,
                                        quality,
                                    },
                                    Some(&vars),
                                )
                                .map(|r| serde_json::to_string(&r).unwrap_or_else(|_| "{}".into()))
                            }
                        }
                        (Ok(b), Ok(o), Ok(d)) => execute_dsl(
                            dsl_src,
                            &b,
                            font_ctx,
                            RunOptions {
                                output: Some(&o),
                                debug: d.as_deref(),
                                include_nodes: false,
                                strict,
                                size_override,
                                scale,
                                quality,
                                autofix,
                                strip_darkroom: false,
                                vars: Some(&vars),
                            },
                        )
                        .map(|mut r| {
                            if open_studio && r.status != "error" {
                                let sib = o.with_extension("picta");
                                let _ = std::fs::write(&sib, dsl_src);
                                if let Ok(url) = crate::studio::open_or_notify_studio(&sib, Some(&o), Some(dsl_src)) {
                                    r.studio_url = Some(url);
                                }
                            }
                            serde_json::to_string(&r).unwrap_or_else(|_| "{}".into())
                        }),
                        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => Err(e),
                    }
                }
                (Err(e), _, _) | (_, Err(e), _) => Err(e.to_string()),
                (_, _, Err(e)) => Err(e),
            }
        }
        "inspect" => {
            let dsl_src = args.get("dsl").and_then(|v| v.as_str()).ok_or("missing 'dsl'");
            let base = args.get("base_dir").and_then(|v| v.as_str()).unwrap_or(".");
            let strict = args.get("strict").and_then(|v| v.as_bool()).unwrap_or(false);
            let autofix = args.get("autofix").and_then(|v| v.as_bool()).unwrap_or(false);
            let scale = args.get("scale").and_then(|v| v.as_f64()).unwrap_or(1.0) as f32;
            let vars = parse_vars(args.get("vars"));
            let preset = args
                .get("preset")
                .and_then(|v| v.as_str())
                .map(dsl::parse_size_or_preset)
                .transpose();
            match (dsl_src, preset) {
                (Ok(dsl_src), Ok(size_override)) => match guard_path(Path::new(base), root) {
                    Ok(b) => execute_dsl(
                        dsl_src,
                        &b,
                        font_ctx,
                        RunOptions {
                            output: None,
                            debug: None,
                            include_nodes: true,
                            strict,
                            size_override,
                            scale,
                            quality: 90,
                            autofix,
                            strip_darkroom: false,
                            vars: Some(&vars),
                        },
                    )
                    .map(|r| serde_json::to_string(&r).unwrap_or_else(|_| "{}".into())),
                    Err(e) => Err(e),
                },
                (Err(e), _) => Err(e.to_string()),
                (_, Err(e)) => Err(e),
            }
        }
        "probe" => {
            let path = args.get("path").and_then(|v| v.as_str()).ok_or("missing 'path'");
            let base = args.get("base_dir").and_then(|v| v.as_str()).unwrap_or(".");
            let scaffold_style = match args.get("scaffold") {
                Some(Value::Bool(true)) => Some("auto"),
                Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
                _ => None,
            };
            match path {
                Ok(p) => {
                    let full = resolve_path(Path::new(base), p);
                    match guard_path(&full, root) {
                        Ok(safe) => probe::probe_image_with_scaffold(&safe, scaffold_style)
                            .map(|r| serde_json::to_string(&r).unwrap_or_else(|_| "{}".into())),
                        Err(e) => Err(e),
                    }
                }
                Err(e) => Err(e.to_string()),
            }
        }
        "explore" => {
            let path = args.get("path").and_then(|v| v.as_str()).ok_or("missing 'path'");
            let title = args.get("title").and_then(|v| v.as_str()).ok_or("missing 'title'");
            let subtitle = args.get("subtitle").and_then(|v| v.as_str()).unwrap_or("");
            let output = args.get("output").and_then(|v| v.as_str()).ok_or("missing 'output'");
            let base = args.get("base_dir").and_then(|v| v.as_str()).unwrap_or(".");
            let quality = args.get("quality").and_then(|v| v.as_u64()).unwrap_or(90).clamp(1, 100) as u8;
            let preset = args
                .get("preset")
                .and_then(|v| v.as_str())
                .map(dsl::parse_size_or_preset)
                .transpose();
            match (path, title, output, preset) {
                (Ok(p), Ok(t), Ok(o), Ok(size_override)) => {
                    let full = resolve_path(Path::new(base), p);
                    match (guard_path(&full, root), guard_path(Path::new(o), root)) {
                        (Ok(sp), Ok(so)) => {
                            execute_explore(&sp, t, subtitle, &so, size_override, quality, font_ctx)
                                .map(|v| serde_json::to_string(&v).unwrap_or_else(|_| "{}".into()))
                        }
                        (Err(e), _) | (_, Err(e)) => Err(e),
                    }
                }
                (Err(e), _, _, _) | (_, Err(e), _, _) | (_, _, Err(e), _) => Err(e.to_string()),
                (_, _, _, Err(e)) => Err(e),
            }
        }
        "tweak" => {
            let dsl_src = args.get("dsl").and_then(|v| v.as_str()).ok_or("missing 'dsl'");
            let base = args.get("base_dir").and_then(|v| v.as_str()).unwrap_or(".");
            let output = args.get("output").and_then(|v| v.as_str());
            let strict = args.get("strict").and_then(|v| v.as_bool()).unwrap_or(false);
            let preset = args
                .get("preset")
                .and_then(|v| v.as_str())
                .map(dsl::parse_size_or_preset)
                .transpose();
            let mut ops = Vec::new();
            if let Some(arr) = args.get("sets").and_then(|v| v.as_array()) {
                for item in arr {
                    if let (Some(n), Some(p), Some(v)) = (
                        item.get("node").and_then(|x| x.as_str()),
                        item.get("prop").and_then(|x| x.as_str()),
                        item.get("value").and_then(|x| x.as_str()),
                    ) {
                        ops.push(TweakOp::Set {
                            node_id: n.into(),
                            prop: p.into(),
                            value: v.into(),
                        });
                    }
                }
            }
            if let Some(arr) = args.get("nudges").and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(n) = item.get("node").and_then(|x| x.as_str()) {
                        let dx = item.get("dx").and_then(|x| x.as_f64()).unwrap_or(0.0) as f32;
                        let dy = item.get("dy").and_then(|x| x.as_f64()).unwrap_or(0.0) as f32;
                        ops.push(TweakOp::Nudge { node_id: n.into(), dx, dy });
                    }
                }
            }
            match (dsl_src, preset) {
                (Ok(src), Ok(size_override)) => {
                    let safe_base = guard_path(Path::new(base), root);
                    let safe_out = output.map(|o| guard_path(Path::new(o), root)).transpose();
                    match (safe_base, safe_out) {
                        (Ok(b), Ok(o)) => workflow::apply_tweaks(src, &ops).and_then(|(patched, changes)| {
                            let rep = execute_dsl(
                                &patched,
                                &b,
                                font_ctx,
                                RunOptions {
                                    output: o.as_deref(),
                                    include_nodes: true,
                                    strict,
                                    size_override,
                                    ..RunOptions::default()
                                },
                            )?;
                            Ok(json!({
                                "dsl": patched,
                                "changes": changes,
                                "report": rep,
                            })
                            .to_string())
                        }),
                        (Err(e), _) | (_, Err(e)) => Err(e),
                    }
                }
                (Err(e), _) => Err(e.to_string()),
                (_, Err(e)) => Err(e),
            }
        }
        other => Err(format!("unknown tool '{other}'")),
    };

    match res {
        Ok(text) => json!({
            "content": [{ "type": "text", "text": text }],
            "isError": false
        }),
        Err(msg) => json!({
            "content": [{ "type": "text", "text": msg }],
            "isError": true
        }),
    }
}
