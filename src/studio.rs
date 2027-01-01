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

use crate::dsl;
use crate::font::FontCtx;
use crate::render;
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
            }
        }
    }

    let mut body_bytes = vec![0u8; content_len.min(16 * 1024 * 1024)];
    if !body_bytes.is_empty() {
        reader.read_exact(&mut body_bytes).map_err(|e| e.to_string())?;
    }

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            write_response(&mut stream, "200 OK", "text/html; charset=utf-8", STUDIO_HTML.as_bytes())?;
        }
        ("GET", "/api/rev") => {
            send_json(&mut stream, Ok(json!({ "revision": state.revision })))?;
        }
        ("GET", "/api/state") => {
            if state.file_path.exists() {
                if let Ok(fresh) = std::fs::read_to_string(&state.file_path) {
                    state.dsl = fresh;
                }
            }
            let resp = render_json_payload(state, None, false, false, font_ctx);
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
            let resp = render_json_payload(state, preset, strict, autofix, font_ctx);
            send_json(&mut stream, resp)?;
        }
        ("POST", "/api/tweak") => {
            let payload: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            let dsl_src = payload
                .get("dsl")
                .and_then(|v| v.as_str())
                .unwrap_or(&state.dsl)
                .to_string();
            let node = payload.get("node").and_then(|v| v.as_str()).unwrap_or("");
            let preset = payload.get("preset").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
            let strict = payload.get("strict").and_then(|v| v.as_bool()).unwrap_or(false);
            let op = if let (Some(prop), Some(val)) = (
                payload.get("prop").and_then(|v| v.as_str()),
                payload.get("value").and_then(|v| v.as_str()),
            ) {
                TweakOp::Set {
                    node_id: node.to_string(),
                    prop: prop.to_string(),
                    value: val.to_string(),
                }
            } else {
                let dx = payload.get("dx").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                let dy = payload.get("dy").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                TweakOp::Nudge { node_id: node.to_string(), dx, dy }
            };
            let resp = workflow::apply_tweaks(&dsl_src, &[op]).and_then(|(patched, _)| {
                state.dsl = patched;
                render_json_payload(state, preset, strict, false, font_ctx)
            });
            send_json(&mut stream, resp)?;
        }
        ("POST", "/api/load-png") => {
            let resp = render::extract_png_dsl(&body_bytes)
                .ok_or_else(|| "This PNG has no embedded Picta DSL metadata.".to_string())
                .and_then(|dsl| {
                    state.dsl = dsl;
                    state.revision += 1;
                    render_json_payload(state, None, false, false, font_ctx)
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
            let size_override = preset.map(dsl::parse_size_or_preset).transpose();
            match size_override.and_then(|so| {
                execute_dsl_pixmap(
                    dsl_src,
                    &state.base_dir,
                    font_ctx,
                    RunOptions { scale, quality, size_override: so, ..RunOptions::default() },
                )
            }) {
                Ok((_, pm)) => {
                    let (mime, bytes) = encode_pixmap_bytes(&pm, format, quality, Some(dsl_src))?;
                    write_response(&mut stream, "200 OK", mime, &bytes)?;
                }
                Err(e) => send_json(&mut stream, Err(e))?,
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
    font_ctx: &mut FontCtx,
) -> Result<Value, String> {
    let size_override = preset.map(dsl::parse_size_or_preset).transpose()?;
    let (report, pm) = execute_dsl_pixmap(
        &state.dsl,
        &state.base_dir,
        font_ctx,
        RunOptions {
            include_nodes: true,
            strict,
            autofix,
            size_override,
            ..RunOptions::default()
        },
    )?;
    let (_, png_bytes) = encode_pixmap_bytes(&pm, "png", 90, None)?;
    Ok(json!({
        "file": state.file_path.file_name().and_then(|s| s.to_str()).unwrap_or("spec.picta"),
        "output": state.output_path.as_ref().and_then(|p| p.file_name()).and_then(|s| s.to_str()),
        "revision": state.revision,
        "dsl": state.dsl,
        "png_b64": base64_encode(&png_bytes),
        "report": report,
    }))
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
