use std::io::{self, BufRead, Write};
use std::path::Path;

use serde_json::{json, Value};

use crate::dsl;
use crate::font::FontCtx;
use crate::layout::resolve_path;
use crate::probe;
use crate::{execute_dsl, RunOptions};

/// Run synchronous stdio JSON-RPC 2.0 MCP server (2 minimal tools: `render`, `inspect`).
pub fn serve_stdio(font_ctx: &mut FontCtx) -> Result<(), String> {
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

        if let Some(resp) = handle_request(&req, font_ctx) {
            writeln!(out, "{resp}").map_err(|e| e.to_string())?;
            out.flush().map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

pub fn handle_request(req: &Value, font_ctx: &mut FontCtx) -> Option<Value> {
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
        "tools/call" => Ok(call_tool(&params, font_ctx)),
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
                        "strict": { "type": "boolean", "description": "Promote aesthetic hints (upscale_blur, orphan_line, tight_edge, flat_hierarchy, box_in_box, pill_overload, low_whitespace) to warnings." }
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
            }
        ]
    })
}

fn call_tool(params: &Value, font_ctx: &mut FontCtx) -> Value {
    let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);

    let res = match name {
        "render" => {
            let dsl_src = args.get("dsl").and_then(|v| v.as_str()).ok_or("missing 'dsl'");
            let output = args.get("output").and_then(|v| v.as_str()).ok_or("missing 'output'");
            let debug = args.get("debug_output").and_then(|v| v.as_str());
            let base = args.get("base_dir").and_then(|v| v.as_str()).unwrap_or(".");
            let strict = args.get("strict").and_then(|v| v.as_bool()).unwrap_or(false);
            let preset = args
                .get("preset")
                .and_then(|v| v.as_str())
                .map(dsl::parse_size_or_preset)
                .transpose();
            match (dsl_src, output, preset) {
                (Ok(dsl_src), Ok(output), Ok(size_override)) => execute_dsl(
                    dsl_src,
                    Path::new(base),
                    font_ctx,
                    RunOptions {
                        output: Some(Path::new(output)),
                        debug: debug.map(Path::new),
                        include_nodes: false,
                        strict,
                        size_override,
                    },
                )
                .map(|r| serde_json::to_string(&r).unwrap_or_else(|_| "{}".into())),
                (Err(e), _, _) | (_, Err(e), _) => Err(e.to_string()),
                (_, _, Err(e)) => Err(e),
            }
        }
        "inspect" => {
            let dsl_src = args.get("dsl").and_then(|v| v.as_str()).ok_or("missing 'dsl'");
            let base = args.get("base_dir").and_then(|v| v.as_str()).unwrap_or(".");
            let strict = args.get("strict").and_then(|v| v.as_bool()).unwrap_or(false);
            let preset = args
                .get("preset")
                .and_then(|v| v.as_str())
                .map(dsl::parse_size_or_preset)
                .transpose();
            match (dsl_src, preset) {
                (Ok(dsl_src), Ok(size_override)) => execute_dsl(
                    dsl_src,
                    Path::new(base),
                    font_ctx,
                    RunOptions {
                        output: None,
                        debug: None,
                        include_nodes: true,
                        strict,
                        size_override,
                    },
                )
                .map(|r| serde_json::to_string(&r).unwrap_or_else(|_| "{}".into())),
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
                    probe::probe_image_with_scaffold(&full, scaffold_style)
                        .map(|r| serde_json::to_string(&r).unwrap_or_else(|_| "{}".into()))
                }
                Err(e) => Err(e.to_string()),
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
