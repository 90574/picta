use tiny_skia::{Path as SkPath, PathBuilder, Transform};

/// Built-in 24x24 Lucide-style monochrome stroke icons (eliminates Emoji missing_glyph issues).
pub fn builtin_path(name: &str) -> Option<&'static str> {
    match name {
        "check" => Some("M4 12 L9 17 L20 6"),
        "x" | "close" => Some("M6 6 L18 18 M18 6 L6 18"),
        "plus" => Some("M12 5 L12 19 M5 12 L19 12"),
        "minus" => Some("M5 12 L19 12"),
        "arrow-right" => Some("M5 12 L19 12 M13 6 L19 12 L13 18"),
        "arrow-left" => Some("M19 12 L5 12 M11 6 L5 12 L11 18"),
        "arrow-up" => Some("M12 19 L12 5 M6 11 L12 5 L18 11"),
        "arrow-down" => Some("M12 5 L12 19 M6 13 L12 19 L18 13"),
        "arrow-up-right" => Some("M7 17 L17 7 M8 7 L17 7 L17 16"),
        "chevron-right" => Some("M9 6 L15 12 L9 18"),
        "star" => Some("M12 2 L15.1 8.3 L22 9.3 L17 14.1 L18.2 21 L12 17.8 L5.8 21 L7 14.1 L2 9.3 L8.9 8.3 Z"),
        "heart" => Some("M12 20 C12 20 3 14.5 3 8.5 C3 5.4 5.4 3 8.2 3 C10 3 11.4 4 12 5.3 C12.6 4 14 3 15.8 3 C18.6 3 21 5.4 21 8.5 C21 14.5 12 20 12 20 Z"),
        "bolt" | "zap" => Some("M13 2 L4 14 L11 14 L10 22 L20 10 L13 10 Z"),
        "sparkle" => Some("M12 2 Q13 11 22 12 Q13 13 12 22 Q11 13 2 12 Q11 11 12 2 Z"),
        "flame" => Some("M12 2 C15 6 19 9 19 14 C19 18 15.9 21 12 21 C8.1 21 5 18 5 14 C5 10.8 7 8.5 8.5 7 C8.2 9.2 9.6 10.5 10.5 10.5 C9.5 7.5 10.5 4.5 12 2 Z"),
        "clock" => Some("M12 2 C17.5 2 22 6.5 22 12 C22 17.5 17.5 22 12 22 C6.5 22 2 17.5 2 12 C2 6.5 6.5 2 12 2 Z M12 6 L12 12 L16 14"),
        "calendar" => Some("M4 6 L20 6 L20 20 L4 20 Z M8 3 L8 7 M16 3 L16 7 M4 11 L20 11"),
        "chart" | "bar-chart" => Some("M4 20 L20 20 M7 20 L7 13 M12 20 L12 6 M17 20 L17 10"),
        "trending-up" => Some("M3 17 L9 11 L13 15 L21 7 M15 7 L21 7 L21 13"),
        "code" => Some("M8 8 L3 12 L8 16 M16 8 L21 12 L16 16 M14 5 L10 19"),
        "terminal" => Some("M4 17 L10 11 L4 5 M12 19 L20 19"),
        "shield" => Some("M12 2 L20 5.5 L20 12 C20 17 16.5 20.5 12 22 C7.5 20.5 4 17 4 12 L4 5.5 Z"),
        "lock" => Some("M5 11 L19 11 L19 21 L5 21 Z M8 11 L8 7 C8 4.8 9.8 3 12 3 C14.2 3 16 4.8 16 7 L16 11"),
        "globe" => Some("M12 2 C17.5 2 22 6.5 22 12 C22 17.5 17.5 22 12 22 C6.5 22 2 17.5 2 12 C2 6.5 6.5 2 12 2 Z M2 12 L22 12 M12 2 C15 6 15 18 12 22 M12 2 C9 6 9 18 12 22"),
        "search" => Some("M10.5 3 C14.6 3 18 6.4 18 10.5 C18 14.6 14.6 18 10.5 18 C6.4 18 3 14.6 3 10.5 C3 6.4 6.4 3 10.5 3 Z M16 16 L21 21"),
        "layers" => Some("M12 3 L21 8 L12 13 L3 8 Z M3 13 L12 18 L21 13 M3 17 L12 22 L21 17"),
        "eye" => Some("M2 12 C5 6.5 8.5 5 12 5 C15.5 5 19 6.5 22 12 C19 17.5 15.5 19 12 19 C8.5 19 5 17.5 2 12 Z M12 9 C13.7 9 15 10.3 15 12 C15 13.7 13.7 15 12 15 C10.3 15 9 13.7 9 12 C9 10.3 10.3 9 12 9 Z"),
        "info" => Some("M12 2 C17.5 2 22 6.5 22 12 C22 17.5 17.5 22 12 22 C6.5 22 2 17.5 2 12 C2 6.5 6.5 2 12 2 Z M12 11 L12 16 M12 8 L12 8.1"),
        "alert" => Some("M12 3 L22 20 L2 20 Z M12 10 L12 14 M12 17 L12 17.1"),
        "award" => Some("M12 3 C15.3 3 18 5.7 18 9 C18 12.3 15.3 15 12 15 C8.7 15 6 12.3 6 9 C6 5.7 8.7 3 12 3 Z M8.5 14 L7 21 L12 18.5 L17 21 L15.5 14"),
        _ => None,
    }
}

/// Parse a compact SVG path (`M/m L/l H/h V/v Q/q C/c Z/z`) in 24x24 viewBox coordinates
/// and transform it cleanly to `(x, y, w, h)`.
pub fn parse_svg_path(d: &str, x: f32, y: f32, w: f32, h: f32) -> Result<SkPath, String> {
    let mut pb = PathBuilder::new();
    let bytes = d.as_bytes();
    let mut i = 0usize;
    let mut cmd = b' ';
    let mut cx = 0.0f32;
    let mut cy = 0.0f32;
    let mut sx = 0.0f32;
    let mut sy = 0.0f32;

    while i < bytes.len() {
        skip_ws_comma(bytes, &mut i);
        if i >= bytes.len() {
            break;
        }
        let b = bytes[i];
        if b.is_ascii_alphabetic() {
            cmd = b;
            i += 1;
        } else if cmd == b' ' {
            return Err(format!("invalid SVG path near '{}'", &d[i..d.len().min(i + 12)]));
        }

        match cmd {
            b'M' | b'm' => {
                let (nx, ny) = (read_num(d, &mut i)?, read_num(d, &mut i)?);
                if cmd == b'm' {
                    cx += nx;
                    cy += ny;
                    cmd = b'l';
                } else {
                    cx = nx;
                    cy = ny;
                    cmd = b'L';
                }
                sx = cx;
                sy = cy;
                pb.move_to(cx, cy);
            }
            b'L' | b'l' => {
                let (nx, ny) = (read_num(d, &mut i)?, read_num(d, &mut i)?);
                if cmd == b'l' {
                    cx += nx;
                    cy += ny;
                } else {
                    cx = nx;
                    cy = ny;
                }
                pb.line_to(cx, cy);
            }
            b'H' | b'h' => {
                let nx = read_num(d, &mut i)?;
                cx = if cmd == b'h' { cx + nx } else { nx };
                pb.line_to(cx, cy);
            }
            b'V' | b'v' => {
                let ny = read_num(d, &mut i)?;
                cy = if cmd == b'v' { cy + ny } else { ny };
                pb.line_to(cx, cy);
            }
            b'Q' | b'q' => {
                let (x1, y1, nx, ny) = (
                    read_num(d, &mut i)?,
                    read_num(d, &mut i)?,
                    read_num(d, &mut i)?,
                    read_num(d, &mut i)?,
                );
                let (ax1, ay1, ax, ay) = if cmd == b'q' {
                    (cx + x1, cy + y1, cx + nx, cy + ny)
                } else {
                    (x1, y1, nx, ny)
                };
                pb.quad_to(ax1, ay1, ax, ay);
                cx = ax;
                cy = ay;
            }
            b'C' | b'c' => {
                let (x1, y1, x2, y2, nx, ny) = (
                    read_num(d, &mut i)?,
                    read_num(d, &mut i)?,
                    read_num(d, &mut i)?,
                    read_num(d, &mut i)?,
                    read_num(d, &mut i)?,
                    read_num(d, &mut i)?,
                );
                let (ax1, ay1, ax2, ay2, ax, ay) = if cmd == b'c' {
                    (cx + x1, cy + y1, cx + x2, cy + y2, cx + nx, cy + ny)
                } else {
                    (x1, y1, x2, y2, nx, ny)
                };
                pb.cubic_to(ax1, ay1, ax2, ay2, ax, ay);
                cx = ax;
                cy = ay;
            }
            b'Z' | b'z' => {
                pb.close();
                cx = sx;
                cy = sy;
                cmd = b' ';
            }
            other => {
                return Err(format!(
                    "unsupported SVG path command '{}' (supported: M L H V Q C Z)",
                    other as char
                ));
            }
        }
    }

    let raw = pb.finish().ok_or_else(|| "empty SVG path".to_string())?;
    let sx_scale = w / 24.0;
    let sy_scale = h / 24.0;
    let ts = Transform::from_row(sx_scale, 0.0, 0.0, sy_scale, x, y);
    raw.transform(ts).ok_or_else(|| "failed transforming icon path".to_string())
}

fn skip_ws_comma(bytes: &[u8], i: &mut usize) {
    while *i < bytes.len() && (bytes[*i].is_ascii_whitespace() || bytes[*i] == b',') {
        *i += 1;
    }
}

fn read_num(s: &str, i: &mut usize) -> Result<f32, String> {
    let bytes = s.as_bytes();
    skip_ws_comma(bytes, i);
    let start = *i;
    if *i < bytes.len() && (bytes[*i] == b'-' || bytes[*i] == b'+') {
        *i += 1;
    }
    let mut saw_dot = false;
    while *i < bytes.len() {
        let b = bytes[*i];
        if b.is_ascii_digit() {
            *i += 1;
        } else if b == b'.' && !saw_dot {
            saw_dot = true;
            *i += 1;
        } else {
            break;
        }
    }
    if *i == start {
        return Err(format!("expected number in SVG path near '{}'", &s[start..s.len().min(start + 12)]));
    }
    s[start..*i]
        .parse::<f32>()
        .map_err(|_| format!("invalid number '{}' in SVG path", &s[start..*i]))
}
