# Picta — Design Spec (v0.8)

A zero-dependency, pure-Rust 2D composition & layout engine built for AI agents.

Instead of wrapping ImageMagick or Chromium, Picta compiles a compact indent+pipe DSL directly into pixels via deterministic Flexbox + semantic-anchor layout, then runs a pixel-level Visual Oracle that returns a <200-token diagnostic JSON so agents can self-correct without guessing coordinates.

---

## 1. Design Principles

1. **Zero external runtime**: Single native binary (~4–8 MB), <30 ms cold start, deterministic across macOS/Linux/Windows. No ImageMagick, no headless browser.
2. **Token-minimal DSL**: Indented blocks for `col`/`row` Flexbox containers, inline `|` pipes for filters, `@anchor` for overlays. No manual pixel arithmetic.
3. **Deterministic layout**: Delegates box math to `taffy` (Flexbox) + explicit canvas anchors. The renderer knows exact bounding boxes for every node.
4. **Stateless fast loop**: Sub-100 ms full re-render beats stateful session/transaction machinery. Edit DSL → `render` → read diagnostics → fix.
5. **Never silently fail**: Missing glyphs (e.g. CJK without font), low text contrast, clipping, unintended overlap, and blank/alpha-corrupt outputs are all caught deterministically.

---

## 2. DSL Grammar (v0.1)

Indentation: 2 spaces per level. `#` starts a line comment. Blank lines ignored.

```text
canvas 1200x630 #0f172a
  img "bg.jpg" fit=cover | blur(10) | dim(0.45)
  col @center pad=48 gap=16 max-w=960
    text "AI Synthesis" size=64 color=#fff bold
    row gap=12 align=center
      rect bg=#38bdf8 r=8 pad=6,14
        text "v0.1" size=20 color=#0f172a bold
      text "Zero-dep 2D Engine for AI" size=24 color=#cbd5e1
  img "badge.png" @bottom-right margin=24 w=96 | round(12)
```

### Primitives (11)

| Node | Positional Args | Key Properties |
| :--- | :--- | :--- |
| `canvas` | `WxH\|preset` `[#bg\|grad(...)\|radial(...)]` | Root node (required, line 1). Accepts `WxH` or presets (`og`, `xhs`, `bili`, `square`, `story`, `poster`, `portrait`, `wechat`, `banner`, `a4`). Default bg `#00000000`. Supports linear `grad(#a,#b[,angle])` and radial spotlight `radial(#center,#edge[,cx,cy,r])`. Multiple pages may be separated by `---` or repeated top-level `canvas` lines, sharing top-level `let key = value` variables. |
| `col` / `row` | — | `pad` (`N` or `V,H`), `gap`, `align` (`start\|center\|end`), `justify` (`start\|center\|end\|between`), `w`, `h`, `max-w`, `max-h` (px or `%`), `grow`, `bg` (`#hex`, `grad(...)`, `radial(...)`), `r`, `border` (`#color[:width]`), `clip`, `blend`, `rotate`, `skew`, `scale-x`, `decorative`, `clip-prev`, `@anchor`, `margin`, `id` |
| `rect` | — | Same box/container props as `col` (acts as single-column box container if it has children). |
| `img` | `"path"` | `fit` (`cover\|contain\|fill`), `focus` (`auto\|center\|top\|bottom\|left\|right`), `w`, `h`, `blend`, `rotate`, `skew`, `scale-x`, `decorative`, `clip-prev`, `@anchor`, `margin`, `id`, plus `|` filters. |
| `text` | `"content"` | `size` (default `24`), `fit` / `min-size`, `balance`, `vertical`, `pangu` (default on; opt out with `raw`), `color` (`#hex`, `grad(...)`, or `auto`), `accent`, `mark`, `stroke=#hex[:width]` / `outline[=#hex[:width]]`, `weight`, `serif`, `tracking`, `align`, `font`, `line-height`, `blend`, `rotate`, `skew`, `scale-x`, `decorative`, `clip-prev`, `w`, `max-w`, `max-h`, `@anchor`, `margin`, `id`. |
| `icon` | `<name>` or `path="M..."` | 30 built-in 24×24 Lucide-style monochrome vector icons (plus custom SVG path `M/L/H/V/Q/C/Z`). Props: `size`, `color` (`#hex` or `auto`), `stroke`, `fill`, `blend`, `rotate`, `@anchor`, `margin`, `id`. |
| `sparkline` | `v1,v2,...` | Minimal vector trend chart. Props: `w`, `h`, `color`, `fill`, `stroke`, `smooth`, `dots`, `blend`, `rotate`, `@anchor`, `margin`, `id`. |
| `bar` | `0..1 \| N% \| A/B` | Horizontal progress / comparison bar. Props: `w`, `h`, `color` (`#hex` or `grad(...)`), `track`, `r`, `blend`, `rotate`, `@anchor`, `margin`, `id`. |
| `qr` | `"payload"` | Pure-Rust ISO/IEC 18004 scannable QR Code (Byte mode, EC Level M, V1..V10). Props: `size` (default `120`), `color`, `bg` (`#hex\|none`), `dots`, `quiet` (default `2`), `r`, `blend`, `rotate`, `@anchor`, `margin`, `id`. |
| `seal` | `"印文"` | Traditional square chop stamp (1–4 chars in classic right-to-left vertical order). Props: `size` (default `56`), `color` (default `#b83220eb`), `style=baiwen\|zhuwen` (shorthands `baiwen`/`zhuwen`), `r`, `rough`/`clean`, `blend`, `rotate`, `@anchor`, `margin`, `id`. |
| `adjust` | — | Non-destructive global adjustment layer: applies its `|` filter pipe directly onto all previously composited layers (`levels`, `vibrance`, `contrast`, `warmth`, `sharpen`, `grain`, etc.). |

### Layer Blending, Transforms, Clipping & Depth Layers (Any Node)
- `blend=normal|multiply|screen|overlay|soft-light|darken|lighten|color-dodge|color-burn|hard-light|difference` — 11 native `tiny-skia` compositing modes.
- `rotate=<deg>` / `skew=<deg>` / `scale-x=<factor>` — center-pivot bilinear rotation, kinetic slant (`skew=-10`), and condensed/extended display scaling (`scale-x=0.85`).
- `clip-prev` — clips this node to the alpha silhouette of the immediately preceding sibling (Photoshop `Alt+Click` clipping mask).
- `decorative` — marks intentional edge-bleeding background typography, lighting blobs, or cutout depth layers so the Visual Oracle excludes them from foreground `clipping`/`overlap`/`tight_edge`/`low_whitespace` checks.

### Templates & Multi-Page Documents
- Top-level `let key = value` declares defaults; `{{key}}` and `{{key|default}}` expand before `palette(...)` resolution, overridable by `--var key=value`, batch rows, or MCP `vars`.
- Separate multiple pages with `---` (or repeated top-level `canvas ...` lines); pass `--contact-sheet sheet.png` to generate a numbered overview grid.

### Semantic Anchors (`@anchor`)

Absolute overlay positioning relative to parent (or canvas):
`@top-left`, `@top-center`, `@top-right`, `@left`, `@center`, `@right`, `@bottom-left`, `@bottom-center`, `@bottom-right`, `@fill` (full-bleed background/scrim excluded from sibling overlap), plus smart auto-placement anchors **`@auto`**, **`@auto-top`**, **`@auto-bottom`**, **`@auto-left`**, **`@auto-right`** (pick the quietest non-overlapping anchor using an O(1) integral energy map of the cropped backdrop).
Combined with `margin=N` (or `margin=V,H`). Children without `@anchor` participate in parent Flexbox flow (`taffy`); `img` directly under `canvas` without `@anchor`/`w`/`h` fills the canvas as background.

- `palette(dominant|accent|dark|light[, alpha])` — image-derived color tokens usable anywhere `#hex` is accepted (`canvas`, `bg`, `color`, `accent`, `mark`, `grad`, `fade`, `tint`, `border`), automatically harmonized to the document's first `img`.

### Pipe Filters (`| filter(...)`)

Applied left-to-right to the node's rasterized bitmap (`img`, `rect`, `col`/`row`):
- `blur(radius)` — Gaussian blur (px)
- `dim(0..1)` — darken toward black by factor
- `tint(#hex, 0..1)` — blend solid color tint
- `opacity(0..1)` — multiply alpha
- `round(radius)` — clip corners to rounded rect (px)
- `grayscale()` — luminance desaturation
- `fade(dir, span [, #hex])` — smoothstep edge fade (`top|bottom|left|right`, `0.05..1.0`; transparent feathering without `#hex`, smooth color scrim with `#hex`)
- `glass([radius])` — frosted glass blur of underlying rendered pixels clipped to node's rounded rect (default `16`)
- `shadow([dx, dy, blur, #hex])` — soft drop shadow behind node (default `0, 12, 24, #0000005a`)
- `grain([strength])` — deterministic subtle film grain (default `0.035`)
- `duotone(#dark, #light)` — maps luminance between two ink tones
- `vignette([strength])` — smooth radial lens darkening (default `0.45`)
- `contrast(factor)` / `saturate(factor)` / `warmth(-1..1)` / `vibrance(-1..1)` / `levels(black, gamma, white[, out_b, out_w])` / `sharpen([amount])` — photographic darkroom color grading & USM sharpening
- `fill_img("photo.jpg"[, cover|contain|fill])` — fills any node's alpha silhouette (e.g. giant display text) with a photograph/texture clipping mask
- `mask(circle|arch|pill)` — geometric alpha masking
- `mask_img("mask.png"[, invert])` — modulates alpha using an external grayscale/alpha depth or cutout mask
- `chroma_key(#hex[, tolerance[, feather]])` — edge-feathered chroma-key subject extraction with spill suppression
- `rim_light(#hex[, left|right|top|bottom|all[, width[, strength]]])` — directional silhouette rim lighting (Screen blended) to seat cutouts into backdrop light
- `motion_blur(angle, dist)` — directional linear speed blur
- `chromatic([dx[, dy]])` — RGB chromatic aberration lens shift
- `halftone([cell[, angle]])` — graphic print halftone dot screen
- `gradient_map(#dark, #mid, #light)` — multi-stop luminance color grading
- `glow([radius[, #hex]])` — silhouette-accurate additive outer glow (Screen blended behind text or cutouts)
- `frame(mac|browser|phone[, #bg])` — restrained device/window bezel framing for screenshots
- `scrim(auto|0..1)` — paints minimum contrasting rounded pill behind `text` when WCAG contrast falls short
- **v0.7 Fused Linear-f32 Darkroom & Substitutes**:
  - `exposure(ev)` / `highlights(-1..1)` / `shadows(-1..1)` / `whites(-1..1)` / `blacks(-1..1)` — linear-light EV + Fast Guided Filter halo-free tone recovery
  - `wb(temp[, tint])` / `hsl(band, dh[, ds[, dl]])` / `split_tone(#sh, #hi[, bal[, str]])` / `curve([rgb|r|g|b,] x0:y0, ...)` — OkLab/OkLCh color grading & Fritsch-Carlson monotone cubic curve
  - `clarity(-1..1)` / `dehaze(-1..1)` / `denoise(str[, luma])` / `lens(k1[, ca])` — DxO-class microcontrast, Dark Channel + Guided Filter dehaze, YCbCr chroma-first denoise, Brown-Conrady lens correction
  - `lut("path.cube"[, str])` / `look(portra|chrome|cinestill|noir|clean[, str])` / `color_match("ref.jpg"[, str])` / `auto_tone([str])` — standard `.cube` 1D/3D tetrahedral LUTs, zero-asset film looks, OkLab Reinhard color transfer & deterministic auto-enhance
  - `perspective(x0,y0, x1,y1, x2,y2, x3,y3)` / `auto_cutout([tol[, feather]])` — projective homography mockup warping & studio-backdrop Guided Filter cutout
  - `mask_radial(cx,cy,rx,ry[,feather[,invert]])` / `mask_linear(x0,y0,x1,y1)` / `mask_luma(lo,hi[,feather])` / `mask_skin([feather])` — Lightroom-style parametric local masks (intersected via product on `adjust`, alpha mask on nodes)

---

## 3. Architecture & Crate Stack

```text
DSL text ──▶ parser (AST) ──▶ layout (taffy + cosmic-text measurement)
                                  │
                                  ▼
                            render (tiny-skia + image + filters)
                                  │
                                  ▼
                            oracle (clipping / overlap / WCAG / blank / glyph)
                                  │
                     ┌────────────┴────────────┐
                     ▼                         ▼
             out.png (+ debug.png)     <200-token JSON
```

| Responsibility | Crate | Notes |
| :--- | :--- | :--- |
| Flexbox layout | `taffy` | Battle-tested CSS Flexbox solver |
| 2D raster & compositing | `tiny-skia` | Pure Rust AA shapes, rounded rects, alpha blend |
| Text shaping & wrapping | `cosmic-text` | System font discovery, CJK wrapping, missing-glyph detection |
| Embedded fallback font | `include_bytes!` | Tiny bundled sans-serif TTF (~100 KB) for bare containers |
| Image I/O & filters | `image` | PNG, JPEG, WebP only (minimal features) |
| Serialization | `serde` + `serde_json` | Diagnostic JSON + MCP stdio JSON-RPC |

Single crate, flat `src/` layout:
- `src/darkroom.rs` — fused Linear-f32 & OkLab color kernel, Fast Guided Filter, `.cube` 3D LUTs, built-in film looks, `perspective` homography, parametric local masks, `analyze_tone`, and 64-bin Studio histogram
- `src/dsl.rs` — AST + indent/pipe parser
- `src/icon.rs` — 30 built-in 24×24 vector icons + compact SVG path parser
- `src/font.rs` — `cosmic-text` font system init + embedded fallback + text measurement
- `src/layout.rs` — AST → `taffy` tree + `@anchor`/`@auto*` overlay solver → resolved `Rect`s
- `src/probe.rs` — palette extraction, `palette()` resolver, saliency crop, energy map, `--scaffold`
- `src/qr.rs` — pure-Rust ISO/IEC 18004 QR Code encoder (Byte mode, EC Level M, V1..V10)
- `src/studio.rs` + `src/studio.html` — zero-dep `std::net::TcpListener` local HTTP server + embedded interactive browser studio (8-handle drag-resize, Undo/Redo, Darkroom tab + Before/After split, and Multi-Track Timeline dock with draft MP4 `<video>` preview)
- `src/timeline.rs` — declarative multi-scene `timeline` parser, easing/spring evaluator, cached `ffmpeg` video clip decoder, multi-core `std::thread::scope` exporter + `ffmpeg` audio mixer, and `--storyboard` QA
- `src/workflow.rs` — template variables, multi-page splitting, batch CSV/JSONL, contact sheets, `explore`, `--autofix`, surgical `tweak`
- `src/render.rs` — `tiny-skia` painter + darkroom/mask/frame pipe filters + QR/seal/infographic primitives + debug overlay
- `src/oracle.rs` — 12 deterministic Visual & Aesthetic checks + quantitative fix report
- `src/mcp.rs` — synchronous stdio JSON-RPC 2.0 MCP server (`render`, `inspect`, `probe`, `explore`, `tweak`) with optional `--root` directory sandbox
- `src/main.rs` — CLI entrypoint (`render`, `inspect`, `probe`, `tweak`, `watch`, `studio`, `batch`, `explore`, `mcp`)

---

## 4. Visual Oracle Rules

Returns compact JSON (`status`: `"ok" | "warning" | "error"`):

```json
{
  "status": "warning",
  "size": [1200, 630],
  "output": "out.png",
  "diagnostics": [
    {
      "node": "text#1",
      "rule": "text_contrast",
      "detail": "Contrast 2.8:1 < 4.5:1",
      "fix": "Add dim(0.45) to backdrop or darken text background."
    }
  ]
}
```

| Rule | Trigger | Severity |
| :--- | :--- | :--- |
| `clipping` | Node bounding box extends outside canvas or overflows explicit parent bounds (>1px); computes exact `size=N` for text | `warning` |
| `overlap` | Two sibling foreground nodes intersect (>4px²); computes exact horizontal/vertical shift `+Npx` | `warning` |
| `text_contrast` | WCAG 2.1 luminance ratio < 4.5:1 (or < 3.0:1 large text); computes exact `scrim(0.xx)` / `dim(0.xx)` | `warning` |
| `blank_or_alpha` | Output image is single-color (zero variance) or >99% fully transparent | `error` |
| `missing_glyph` | Any non-whitespace character resolved to unrasterizable glyph / `.notdef` | `error` |
| `upscale_blur` | Image rendered at `>1.5x` native resolution | `hint` (`warning` with `--strict`) |
| `orphan_line` | Multi-line text (`size>=24`, without `balance`) ends with a short orphan line (`<28%` max line width) | `hint` (`warning` with `--strict`) |
| `tight_edge` | Foreground text sits `<2.5%` of short canvas side (`12–24px`) from canvas boundary | `hint` (`warning` with `--strict`) |
| `flat_hierarchy` | ≥2 foreground text nodes with `max_size/min_size < 1.25` and identical weight | `hint` (`warning` with `--strict`) |
| `box_in_box` | Nested box-in-box framing (`>=2` inner framed boxes or framing depth `>=3`) | `hint` (`warning` with `--strict`) |
| `pill_overload` | `>=3` rounded pill badges on the canvas | `hint` (`warning` with `--strict`) |
| `low_whitespace` | Foreground mass covers `>68%` of canvas area | `hint` (`warning` with `--strict`) |

`--debug <path>` draws semi-transparent bounding boxes + node IDs (red for errors/warnings, amber for aesthetic hints, cyan for clean nodes) over the rendered image.

---

## 5. CLI & MCP Surface

### CLI
```bash
picta render spec.picta -o out.png [--open] [--debug dbg.png] [--presets og,xhs,square] [--var k=v] [--scale 2] [--quality 85] [--autofix] [--contact-sheet sheet.png] [--strict]
picta inspect spec.picta [--preset og] [--var k=v] [--scale 2] [--autofix] [--strict]
picta probe photo.jpg [--scaffold[=auto|vertical|cinema]]
picta tweak spec.picta --set text#4.size=96 --nudge text#4=0,16 [-i] [-o out.png] [--strict]
picta watch spec.picta -o out.png [--preset og] [--scale 1] [--strict]
picta studio spec.picta|out.png [--port 7331] [--output out.png] [--idle-minutes 30] [--no-open]
picta batch template.picta --data rows.jsonl --out-dir out/ [--pattern "{_index}.jpg"] [--scale 2] [--quality 85] [--autofix] [--contact-sheet sheet.png]
picta explore photo.jpg --title "Headline" [--subtitle "..."] -o sheet.png [--preset poster]
picta mcp [--root <dir>]
```
Passing `-` reads DSL from stdin.

### MCP Tools (5 tools, minimal schema)
- `render`: `{ dsl, output, debug_output?, base_dir?, preset?, vars?, scale?, quality?, autofix?, strict? }` → renders PNG/JPG/WebP, returns diagnostic JSON.
- `inspect`: `{ dsl, base_dir?, preset?, vars?, scale?, autofix?, strict? }` → validates DSL, computes layout & runs oracle in-memory.
- `probe`: `{ path, base_dir?, scaffold? }` → analyzes an existing image deterministically without vision tokens.
- `explore`: `{ path, title, subtitle?, output, base_dir?, preset?, quality? }` → renders 4 distinct poster directions into a numbered 2×2 contact sheet and returns all 4 editable DSLs.
- `tweak`: `{ dsl, sets?, nudges?, output?, base_dir?, preset?, strict? }` → surgically updates properties or nudges positions by node ID without regenerating the full DSL.

---

## 6. Deferred (Ponytail Scope Cut)

Explicitly omitted to keep Picta focused and tiny:
- Stateful sessions / `tx` partial-patch rollback (re-rendering takes <50 ms).
- Bundling multi-MB CJK font blobs inside the binary (system fonts + `missing_glyph` catch it).
- Full SVG DOM/CSS engine, animations, or async runtime (`tokio`).
