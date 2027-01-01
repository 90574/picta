//! Zero-dependency local HTTP studio (`picta studio <spec.picta|out.png>`) built on `std::net::TcpListener`.
//! Supports single-instance handoff (`POST /api/switch`) so consecutive AI renders refresh the
//! existing browser tab instead of spawning duplicate windows, synced `.picta` + output image saves,
//! and ComfyUI-style drag-and-drop recovery of embedded `picta_dsl` chunks from any Picta PNG.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use image::ImageEncoder;
use serde_json::{json, Value};

use crate::darkroom;
use crate::dsl;
use crate::font::FontCtx;
use crate::render;
use crate::timeline;
use crate::workflow::{self, TweakOp};
use crate::{execute_dsl_pixmap, RunOptions};

const STUDIO_HTML: &str = include_str!("studio.html");
pub const STUDIO_DEFAULT_PORT: u16 = 7331;

struct StudioState {
    file_path: PathBuf,
    output_path: Option<PathBuf>,
    base_dir: PathBuf,
    dsl: String,
    revision: u64,
    preview_mp4: Option<PathBuf>,
    preview_rev: u64,
}

impl StudioState {
    fn load(path: &Path, output_path: Option<PathBuf>, dsl_override: Option<String>) -> Result<Self, String> {
        let base_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();

        let (file_path, out_path, dsl) = if let Some(d) = dsl_override {
            (path.to_path_buf(), output_path, d)
        } else if path
            .extension()
            .and_then(|s| s.to_str())
            .map(|e| e.eq_ignore_ascii_case("png"))
            .unwrap_or(false)
        {
            let bytes = std::fs::read(path)
                .map_err(|e| format!("failed reading PNG '{}': {e}", path.display()))?;
            let extracted = render::extract_png_dsl(&bytes)
                .ok_or_else(|| format!("PNG '{}' has no embedded picta_dsl metadata", path.display()))?;
            let sibling_picta = path.with_extension("picta");
            (sibling_picta, output_path.or_else(|| Some(path.to_path_buf())), extracted)
        } else {
            let text = std::fs::read_to_string(path)
                .map_err(|e| format!("failed reading '{}': {e}", path.display()))?;
            (path.to_path_buf(), output_path, text)
        };

        Ok(Self {
            file_path,
            output_path: out_path,
            base_dir,
            dsl,
            revision: 1,
            preview_mp4: None,
            preview_rev: 0,
        })
    }
}

/// Non-blocking handoff called by `picta render --open` / MCP `open: true`.
/// If a Studio instance is already listening on `127.0.0.1:7331`, switches it in-place
/// (the open browser tab auto-refreshes with zero tab spam). Otherwise spawns a detached
/// background Studio process and opens the browser once.
pub fn open_or_notify_studio(
    spec_path: &Path,
    output_path: Option<&Path>,
    dsl_src: Option<&str>,
) -> Result<String, String> {
    let url = format!("http://127.0.0.1:{STUDIO_DEFAULT_PORT}");
    let abs_spec = absolutize(spec_path);
    let abs_out = output_path.map(absolutize);

    if try_switch_running_studio(STUDIO_DEFAULT_PORT, &abs_spec, abs_out.as_deref(), dsl_src) {
        return Ok(url);
    }

    let exe = std::env::current_exe().map_err(|e| format!("cannot locate picta executable: {e}"))?;
    let mut cmd = Command::new(exe);
    cmd.arg("studio")
        .arg(&abs_spec)
        .arg("--port")
        .arg(STUDIO_DEFAULT_PORT.to_string())
        .arg("--idle-minutes")
        .arg("30");
    if let Some(o) = &abs_out {
        cmd.arg("--output").arg(o);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn()
        .map_err(|e| format!("failed launching background Picta Studio: {e}"))?;
    Ok(url)
}

fn absolutize(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(p)
    }
}

fn try_switch_running_studio(
    port: u16,
    spec_path: &Path,
    output_path: Option<&Path>,
    dsl_src: Option<&str>,
) -> bool {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(180)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(600)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(600)));
    let payload = json!({
        "file": spec_path.display().to_string(),
        "output": output_path.map(|p| p.display().to_string()),
        "dsl": dsl_src,
    })
    .to_string();
    let req = format!(
        "POST /api/switch HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut resp = String::new();
    let _ = stream.read_to_string(&mut resp);
    resp.starts_with("HTTP/1.1 200")
}

pub fn serve_studio(
    file_path: &Path,
    output_path: Option<&Path>,
    port: u16,
    auto_open: bool,
    idle_minutes: Option<u64>,
    font_ctx: &mut FontCtx,
) -> Result<(), String> {
    if !file_path.exists() {
        return Err(format!("file '{}' does not exist", file_path.display()));
    }
    let mut state = StudioState::load(file_path, output_path.map(Path::to_path_buf), None)?;

    let bind_port = if port == 0 { STUDIO_DEFAULT_PORT } else { port };
    let listener = TcpListener::bind(("127.0.0.1", bind_port))
        .or_else(|_| TcpListener::bind(("127.0.0.1", 0)))
        .map_err(|e| format!("failed binding studio server: {e}"))?;
    let actual_port = listener
        .local_addr()
        .map_err(|e| format!("failed reading local port: {e}"))?
        .port();
    let url = format!("http://127.0.0.1:{actual_port}");
    eprintln!("Picta Studio running at {url} (editing {}) — Ctrl+C to stop", state.file_path.display());

    if auto_open {
        open_browser(&url);
    }

    if idle_minutes.is_some() {
        let _ = listener.set_nonblocking(true);
    }
    let mut last_activity = Instant::now();
    let idle_limit = idle_minutes.map(|m| Duration::from_secs(m.max(1) * 60));

    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                last_activity = Instant::now();
                let should_quit = handle_connection(stream, &mut state, font_ctx).unwrap_or(false);
                if should_quit {
                    break;
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if let Some(lim) = idle_limit {
                    if last_activity.elapsed() >= lim {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(80));
            }
        }
    }
    Ok(())
}

fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg(url).spawn();
    #[cfg(target_os = "linux")]
    let _ = Command::new("xdg-open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let _ = Command::new("cmd").args(["/C", "start", url]).spawn();
}

/// Returns `Ok(true)` if client requested clean shutdown (`/api/quit`).
fn handle_connection(
    mut stream: TcpStream,
    state: &mut StudioState,
    font_ctx: &mut FontCtx,
) -> Result<bool, String> {
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).map_err(|e| e.to_string())? == 0 {
        return Ok(false);
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Ok(false);
    }
    let method = parts[0];
    let path = parts[1];

    let mut content_len = 0usize;
    let mut range_header: Option<String> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("range") {
                range_header = Some(v.trim().to_string());
            }
        }
    }

    let mut body_bytes = vec![0u8; content_len.min(16 * 1024 * 1024)];
    if !body_bytes.is_empty() {
        reader.read_exact(&mut body_bytes).map_err(|e| e.to_string())?;
    }

    let (route_path, query) = path.split_once('?').unwrap_or((path, ""));
    match (method, route_path) {
        ("GET", "/") | ("GET", "/index.html") => {
            write_response(&mut stream, "200 OK", "text/html; charset=utf-8", STUDIO_HTML.as_bytes())?;
        }
        ("GET", "/api/rev") => {
            send_json(&mut stream, Ok(json!({ "revision": state.revision })))?;
        }
        ("GET", "/api/preview.mp4") => {
            if let Some(p) = &state.preview_mp4 {
                if let Ok(bytes) = std::fs::read(p) {
                    write_range_response(&mut stream, "video/mp4", &bytes, range_header.as_deref())?;
                } else {
                    write_response(&mut stream, "404 Not Found", "text/plain", b"no preview rendered yet")?;
                }
            } else {
                write_response(&mut stream, "404 Not Found", "text/plain", b"no preview rendered yet")?;
            }
        }
        ("GET", "/api/asset") => {
            let rel = extract_query_param(query, "path").unwrap_or_default();
            match resolve_safe_asset(&state.base_dir, &rel) {
                Ok(full) => match std::fs::read(&full) {
                    Ok(bytes) => {
                        let mime = guess_mime(&full);
                        write_range_response(&mut stream, mime, &bytes, range_header.as_deref())?;
                    }
                    Err(e) => write_response(&mut stream, "404 Not Found", "text/plain", e.to_string().as_bytes())?,
                },
                Err(e) => write_response(&mut stream, "403 Forbidden", "text/plain", e.as_bytes())?,
            }
        }
        ("GET", "/api/state") => {
            if state.file_path.exists() {
                if let Ok(fresh) = std::fs::read_to_string(&state.file_path) {
                    state.dsl = fresh;
                }
            }
            let resp = render_json_payload(state, None, false, false, false, false, 0.0, font_ctx);
            send_json(&mut stream, resp)?;
        }
        ("POST", "/api/switch") => {
            let payload: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            let file_s = payload.get("file").and_then(|v| v.as_str()).unwrap_or("");
            let out_p = payload
                .get("output")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            let dsl_ov = payload
                .get("dsl")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let res = StudioState::load(Path::new(file_s), out_p, dsl_ov).map(|mut next| {
                next.revision = state.revision + 1;
                *state = next;
                json!({ "status": "ok", "revision": state.revision })
            });
            send_json(&mut stream, res)?;
        }
        ("POST", "/api/render") => {
            let payload: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            if let Some(d) = payload.get("dsl").and_then(|v| v.as_str()) {
                state.dsl = d.to_string();
            }
            let preset = payload.get("preset").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
            let strict = payload.get("strict").and_then(|v| v.as_bool()).unwrap_or(false);
            let autofix = payload.get("autofix").and_then(|v| v.as_bool()).unwrap_or(false);
            let compare = payload.get("compare").and_then(|v| v.as_bool()).unwrap_or(false);
            let draft = payload.get("draft").and_then(|v| v.as_bool()).unwrap_or(false);
            let at = payload.get("at").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
            let resp = render_json_payload(state, preset, strict, autofix, compare, draft, at, font_ctx);
            send_json(&mut stream, resp)?;
        }
        ("POST", "/api/render-video") => {
            let payload: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            if let Some(d) = payload.get("dsl").and_then(|v| v.as_str()) {
                state.dsl = d.to_string();
            }
            let preset = payload.get("preset").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
            let draft = payload.get("draft").and_then(|v| v.as_bool()).unwrap_or(true);
            let size_override = preset.map(dsl::parse_size_or_preset).transpose();
            let res = size_override.and_then(|so| {
                let tmp_mp4 = std::env::temp_dir().join(format!("picta_studio_preview_{}.mp4", std::process::id()));
                let exp = timeline::render_timeline_to_file(
                    &state.dsl,
                    &state.base_dir,
                    &tmp_mp4,
                    &timeline::ExportOptions {
                        fps_override: if draft { Some(24) } else { None },
                        size_override: so,
                        scale: 1.0,
                        motion_blur: 1,
                        range: None,
                        draft,
                        quality: 85,
                    },
                    None,
                )?;
                state.preview_mp4 = Some(tmp_mp4);
                state.preview_rev += 1;
                Ok(json!({
                    "status": "ok",
                    "url": format!("/api/preview.mp4?v={}", state.preview_rev),
                    "elapsed_ms": exp["elapsed_ms"],
                    "frames": exp["frames"],
                }))
            });
            send_json(&mut stream, res)?;
        }
        ("POST", "/api/tweak") => {
            let payload: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            let dsl_src = payload
                .get("dsl")
                .and_then(|v| v.as_str())
                .unwrap_or(&state.dsl)
                .to_string();
            let preset = payload.get("preset").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
            let strict = payload.get("strict").and_then(|v| v.as_bool()).unwrap_or(false);
            let compare = payload.get("compare").and_then(|v| v.as_bool()).unwrap_or(false);
            let draft = payload.get("draft").and_then(|v| v.as_bool()).unwrap_or(false);
            let at = payload.get("at").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
            let is_tl = timeline::is_timeline_dsl(&dsl_src);
            let resp = if is_tl {
                // Timeline nodes carry their exact 1-based line number from Studio.
                let mut cur = dsl_src;
                let mut err: Option<String> = None;
                let items: Vec<Value> = if let Some(arr) = payload.get("ops").and_then(|v| v.as_array()) {
                    arr.clone()
                } else {
                    vec![payload.clone()]
                };
                for item in items {
                    let line_no = item
                        .get("line")
                        .and_then(|v| v.as_u64())
                        .or_else(|| payload.get("line").and_then(|v| v.as_u64()))
                        .unwrap_or(0) as usize;
                    if line_no == 0 {
                        err = Some("timeline tweak requires node line number".into());
                        break;
                    }
                    let next = if let (Some(prop), Some(val)) = (
                        item.get("prop").and_then(|v| v.as_str()),
                        item.get("value").and_then(|v| v.as_str()),
                    ) {
                        workflow::patch_dsl_line_at(&cur, line_no, prop, val)
                    } else {
                        let dx = item.get("dx").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                        let dy = item.get("dy").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                        workflow::nudge_dsl_line_at(&cur, line_no, dx, dy)
                    };
                    match next {
                        Ok(patched) => cur = patched,
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                }
                match err {
                    Some(e) => Err(e),
                    None => {
                        state.dsl = cur;
                        render_json_payload(state, preset, strict, false, compare, draft, at, font_ctx)
                    }
                }
            } else {
                let mut ops: Vec<TweakOp> = Vec::new();
                if let Some(arr) = payload.get("ops").and_then(|v| v.as_array()) {
                    for item in arr {
                        let nid = item.get("node").and_then(|v| v.as_str()).unwrap_or("");
                        if let (Some(prop), Some(val)) = (
                            item.get("prop").and_then(|v| v.as_str()),
                            item.get("value").and_then(|v| v.as_str()),
                        ) {
                            ops.push(TweakOp::Set {
                                node_id: nid.to_string(),
                                prop: prop.to_string(),
                                value: val.to_string(),
                            });
                        } else {
                            let dx = item.get("dx").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                            let dy = item.get("dy").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                            if dx.abs() > 0.01 || dy.abs() > 0.01 {
                                ops.push(TweakOp::Nudge { node_id: nid.to_string(), dx, dy });
                            }
                        }
                    }
                } else {
                    let node = payload.get("node").and_then(|v| v.as_str()).unwrap_or("");
                    if let (Some(prop), Some(val)) = (
                        payload.get("prop").and_then(|v| v.as_str()),
                        payload.get("value").and_then(|v| v.as_str()),
                    ) {
                        ops.push(TweakOp::Set {
                            node_id: node.to_string(),
                            prop: prop.to_string(),
                            value: val.to_string(),
                        });
                    } else {
                        let dx = payload.get("dx").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                        let dy = payload.get("dy").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                        ops.push(TweakOp::Nudge { node_id: node.to_string(), dx, dy });
                    }
                }
                workflow::apply_tweaks(&dsl_src, &ops).and_then(|(patched, _)| {
                    state.dsl = patched;
                    render_json_payload(state, preset, strict, false, compare, draft, at, font_ctx)
                })
            };
            send_json(&mut stream, resp)?;
        }
        ("POST", "/api/load-png") => {
            let resp = render::extract_png_dsl(&body_bytes)
                .ok_or_else(|| "This PNG has no embedded Picta DSL metadata.".to_string())
                .and_then(|dsl| {
                    state.dsl = dsl;
                    state.revision += 1;
                    render_json_payload(state, None, false, false, false, false, 0.0, font_ctx)
                });
            send_json(&mut stream, resp)?;
        }
        ("POST", "/api/save") => {
            let payload: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            if let Some(d) = payload.get("dsl").and_then(|v| v.as_str()) {
                state.dsl = d.to_string();
            }
            let preset = payload.get("preset").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
            let save_res = std::fs::write(&state.file_path, &state.dsl)
                .map_err(|e| format!("failed saving '{}': {e}", state.file_path.display()))
                .and_then(|_| {
                    let mut synced_out = None;
                    if let Some(out_p) = &state.output_path {
                        let ext = out_p.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
                        let is_video_out = matches!(ext.as_str(), "mp4" | "webm" | "gif");
                        if !timeline::is_timeline_dsl(&state.dsl) && !is_video_out {
                            let size_override = preset.map(dsl::parse_size_or_preset).transpose()?;
                            execute_dsl_pixmap(
                                &state.dsl,
                                &state.base_dir,
                                font_ctx,
                                RunOptions {
                                    output: Some(out_p),
                                    size_override,
                                    ..RunOptions::default()
                                },
                            )?;
                            synced_out = Some(out_p.display().to_string());
                        }
                    }
                    Ok(json!({
                        "status": "ok",
                        "file": state.file_path.display().to_string(),
                        "output": synced_out,
                    }))
                });
            send_json(&mut stream, save_res)?;
        }
        ("POST", "/api/export") => {
            let payload: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            let dsl_src = payload.get("dsl").and_then(|v| v.as_str()).unwrap_or(&state.dsl);
            let preset = payload.get("preset").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
            let format = payload.get("format").and_then(|v| v.as_str()).unwrap_or("png");
            let scale = payload.get("scale").and_then(|v| v.as_f64()).unwrap_or(1.0) as f32;
            let quality = payload.get("quality").and_then(|v| v.as_u64()).unwrap_or(90).clamp(1, 100) as u8;
            let at = payload.get("at").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
            let size_override = preset.map(dsl::parse_size_or_preset).transpose();
            let fmt_lc = format.to_ascii_lowercase();
            if matches!(fmt_lc.as_str(), "mp4" | "webm" | "gif") && timeline::is_timeline_dsl(dsl_src) {
                let exp_res = size_override.and_then(|so| {
                    let tmp = std::env::temp_dir().join(format!("picta_export_{}.{}", std::process::id(), fmt_lc));
                    timeline::render_timeline_to_file(
                        dsl_src,
                        &state.base_dir,
                        &tmp,
                        &timeline::ExportOptions {
                            fps_override: None,
                            size_override: so,
                            scale,
                            motion_blur: 1,
                            range: None,
                            draft: false,
                            quality,
                        },
                        None,
                    )?;
                    let bytes = std::fs::read(&tmp).map_err(|e| e.to_string())?;
                    let _ = std::fs::remove_file(&tmp);
                    let mime = match fmt_lc.as_str() {
                        "webm" => "video/webm",
                        "gif" => "image/gif",
                        _ => "video/mp4",
                    };
                    Ok((mime, bytes))
                });
                match exp_res {
                    Ok((mime, bytes)) => write_response(&mut stream, "200 OK", mime, &bytes)?,
                    Err(e) => send_json(&mut stream, Err(e))?,
                }
            } else {
                let img_res = size_override.and_then(|so| {
                    if timeline::is_timeline_dsl(dsl_src) {
                        timeline::render_timeline_frame_at(
                            dsl_src, &state.base_dir, at, so, scale, false, false, false, None, font_ctx,
                        )
                        .map(|(_, pm, _)| pm)
                    } else {
                        execute_dsl_pixmap(
                            dsl_src,
                            &state.base_dir,
                            font_ctx,
                            RunOptions { scale, quality, size_override: so, ..RunOptions::default() },
                        )
                        .map(|(_, pm)| pm)
                    }
                });
                match img_res {
                    Ok(pm) => {
                        let (mime, bytes) = encode_pixmap_bytes(&pm, format, quality, Some(dsl_src))?;
                        write_response(&mut stream, "200 OK", mime, &bytes)?;
                    }
                    Err(e) => send_json(&mut stream, Err(e))?,
                }
            }
        }
        ("POST", "/api/quit") => {
            send_json(&mut stream, Ok(json!({ "status": "bye" })))?;
            return Ok(true);
        }
        _ => write_response(&mut stream, "404 Not Found", "text/plain", b"not found")?,
    }
    Ok(false)
}

fn render_json_payload(
    state: &StudioState,
    preset: Option<&str>,
    strict: bool,
    autofix: bool,
    compare: bool,
    draft: bool,
    at: f32,
    font_ctx: &mut FontCtx,
) -> Result<Value, String> {
    let size_override = preset.map(dsl::parse_size_or_preset).transpose()?;
    // Interactive draft mode renders at 0.5x scale (~4x faster) and rescales reported node coords to 1x.
    let render_scale = if draft && !autofix { 0.5 } else { 1.0 };
    let is_tl = timeline::is_timeline_dsl(&state.dsl);
    let (mut report, pm, tl_summary) = if is_tl {
        let (rep, pm, sum) = timeline::render_timeline_frame_at(
            &state.dsl,
            &state.base_dir,
            at,
            size_override,
            render_scale,
            true,
            strict,
            false,
            None,
            font_ctx,
        )?;
        (rep, pm, Some(sum))
    } else {
        let (rep, pm) = execute_dsl_pixmap(
            &state.dsl,
            &state.base_dir,
            font_ctx,
            RunOptions {
                include_nodes: true,
                strict,
                autofix,
                scale: render_scale,
                size_override,
                ..RunOptions::default()
            },
        )?;
        (rep, pm, None)
    };
    if render_scale < 0.99 {
        let inv = 1.0 / render_scale;
        report.size = [
            (report.size[0] as f32 * inv).round() as u32,
            (report.size[1] as f32 * inv).round() as u32,
        ];
        if let Some(nodes) = &mut report.nodes {
            for n in nodes.iter_mut() {
                n.x = (n.x as f32 * inv).round() as i32;
                n.y = (n.y as f32 * inv).round() as i32;
                n.w = (n.w as f32 * inv).round() as i32;
                n.h = (n.h as f32 * inv).round() as i32;
            }
        }
    }
    let histogram = darkroom::compute_histogram(&pm);
    // Use fast JPEG wire encoding when opaque (~15x faster than lossless PNG); keep PNG when alpha is present.
    let has_alpha = pm.pixels().iter().step_by(7).any(|p| p.alpha() < 250);
    let (wire_fmt, wire_q) = if has_alpha {
        ("png", 90)
    } else if draft {
        ("jpg", 78)
    } else {
        ("jpg", 92)
    };
    let (img_mime, img_bytes) = encode_pixmap_bytes(&pm, wire_fmt, wire_q, None)?;
    let before_b64 = if compare {
        let before_pm = if is_tl {
            timeline::render_timeline_frame_at(
                &state.dsl,
                &state.base_dir,
                at,
                size_override,
                render_scale,
                false,
                false,
                true,
                None,
                font_ctx,
            )?
            .1
        } else {
            execute_dsl_pixmap(
                &state.dsl,
                &state.base_dir,
                font_ctx,
                RunOptions {
                    include_nodes: false,
                    strict: false,
                    autofix: false,
                    scale: render_scale,
                    strip_darkroom: true,
                    size_override,
                    ..RunOptions::default()
                },
            )?
            .1
        };
        let (_, b_bytes) = encode_pixmap_bytes(&before_pm, wire_fmt, wire_q, None)?;
        Some(base64_encode(&b_bytes))
    } else {
        None
    };
    let img_b64 = base64_encode(&img_bytes);
    Ok(json!({
        "file": state.file_path.file_name().and_then(|s| s.to_str()).unwrap_or("spec.picta"),
        "output": state.output_path.as_ref().and_then(|p| p.file_name()).and_then(|s| s.to_str()),
        "revision": state.revision,
        "dsl": state.dsl,
        "draft": draft,
        "img_mime": img_mime,
        "png_b64": img_b64,
        "before_png_b64": before_b64,
        "histogram": histogram,
        "timeline": tl_summary,
        "report": report,
    }))
}

pub fn resolve_safe_asset(base_dir: &Path, rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() {
        return Err("missing asset path".into());
    }
    let root = std::fs::canonicalize(base_dir).map_err(|e| format!("invalid base_dir: {e}"))?;
    let cand = if Path::new(rel).is_absolute() {
        PathBuf::from(rel)
    } else {
        root.join(rel)
    };
    let canon = std::fs::canonicalize(&cand).map_err(|e| format!("asset not found: {e}"))?;
    if !canon.starts_with(&root) {
        return Err(format!("asset path '{}' escapes workspace base_dir", rel));
    }
    Ok(canon)
}

fn extract_query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(url_decode(v));
            }
        }
    }
    None
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn guess_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" | "aac" => "audio/mp4",
        "ogg" => "audio/ogg",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        _ => "application/octet-stream",
    }
}

fn write_range_response(
    stream: &mut TcpStream,
    content_type: &str,
    body: &[u8],
    range_hdr: Option<&str>,
) -> Result<(), String> {
    let total = body.len();
    if let Some(rh) = range_hdr.and_then(|r| r.strip_prefix("bytes=")) {
        if let Some((a, b)) = rh.split_once('-') {
            let start = a.trim().parse::<usize>().unwrap_or(0).min(total.saturating_sub(1));
            let end = if b.trim().is_empty() {
                total.saturating_sub(1)
            } else {
                b.trim().parse::<usize>().unwrap_or(total.saturating_sub(1)).min(total.saturating_sub(1))
            };
            if start <= end && total > 0 {
                let slice = &body[start..=end];
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Type: {content_type}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
                    slice.len()
                );
                stream.write_all(head.as_bytes()).map_err(|e| e.to_string())?;
                stream.write_all(slice).map_err(|e| e.to_string())?;
                return stream.flush().map_err(|e| e.to_string());
            }
        }
    }
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nAccept-Ranges: bytes\r\nContent-Length: {total}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).map_err(|e| e.to_string())?;
    stream.write_all(body).map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())
}

fn encode_pixmap_bytes(
    pm: &tiny_skia::Pixmap,
    format: &str,
    quality: u8,
    dsl_meta: Option<&str>,
) -> Result<(&'static str, Vec<u8>), String> {
    let rgba = render::pixmap_to_rgba(pm);
    let mut buf = Vec::new();
    match format.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => {
            let rgb = image::DynamicImage::ImageRgba8(rgba).to_rgb8();
            let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
            rgb.write_with_encoder(enc).map_err(|e| e.to_string())?;
            Ok(("image/jpeg", buf))
        }
        _ => {
            let enc = image::codecs::png::PngEncoder::new(&mut buf);
            enc.write_image(&rgba, rgba.width(), rgba.height(), image::ExtendedColorType::Rgba8)
                .map_err(|e| e.to_string())?;
            if let Some(d) = dsl_meta {
                buf = render::inject_png_itxt(&buf, "picta_dsl", d);
            }
            Ok(("image/png", buf))
        }
    }
}

fn send_json(stream: &mut TcpStream, res: Result<Value, String>) -> Result<(), String> {
    match res {
        Ok(val) => {
            let body = serde_json::to_vec(&val).unwrap_or_else(|_| b"{}".to_vec());
            write_response(stream, "200 OK", "application/json", &body)
        }
        Err(msg) => {
            let body = serde_json::to_vec(&json!({ "error": msg })).unwrap_or_else(|_| b"{}".to_vec());
            write_response(stream, "400 Bad Request", "application/json", &body)
        }
    }
}

fn write_response(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) -> Result<(), String> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).map_err(|e| e.to_string())?;
    stream.write_all(body).map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())
}

pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(((input.len() + 2) / 3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}
