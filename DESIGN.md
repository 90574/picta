# Picta — Design Spec (v0.3)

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

### Primitives (8)

| Node | Positional Args | Key Properties |
| :--- | :--- | :--- |
| `canvas` | `WxH\|preset` `[#bg\|grad(...)]` | Root node (required, line 1). Accepts `WxH` or presets (`og`, `xhs`, `bili`, `square`, `story`, `poster`, `portrait`, `wechat`, `banner`, `a4`). Default bg `#00000000`. Supports linear gradient `grad(#a,#b[,angle])`. |
| `col` / `row` | — | `pad` (`N` or `V,H`), `gap`, `align` (`start\|center\|end`), `justify` (`start\|center\|end\|between`), `w`, `h`, `max-w`, `max-h` (px or `%`), `grow`, `bg` (`#hex` or `grad(...)`), `r`, `border` (`#color[:width]`), `clip`, `@anchor`, `margin`, `id` |
| `rect` | — | Same box/container props as `col` (acts as single-column box container if it has children). |
| `img` | `"path"` | `fit` (`cover\|contain\|fill`), `focus` (`auto\|center\|top\|bottom\|left\|right`), `w`, `h`, `@anchor`, `margin`, `id`, plus `|` filters. |
| `text` | `"content"` | `size` (default `24`), `fit` / `min-size` (auto-shrink to fit `max-w`/`max-h`), `balance` (even line widths, prevents orphan lines), `vertical` (traditional right-to-left vertical CJK columns with vertical punctuation), `color` (`#hex` or `auto`), `accent` (`#hex` for `**重点**`), `mark` (`#hex` for `==高亮==`), `weight` (`thin\|light\|regular\|medium\|semibold\|bold\|black`, shorthands `light`/`bold`), `serif` (auto-selects OS serif / CJK Songti), `tracking` (letter-spacing in `px` or `em`), `align` (`left\|center\|right`), `font` (`"name-or-path"`), `line-height` (default `1.25`), `w`, `max-w`, `max-h`, `@anchor`, `margin`, `id`. |
| `icon` | `<name>` or `path="M..."` | 30 built-in 24×24 Lucide-style monochrome vector icons (plus custom SVG path `M/L/H/V/Q/C/Z`). Props: `size` (default `24`), `color` (`#hex` or `auto`), `stroke` (default `2.0`), `fill`, `@anchor`, `margin`, `id`. |
| `sparkline` | `v1,v2,...` | Minimal vector trend chart. Props: `w` (default `200`), `h` (default `56`), `color`, `fill` (soft vertical gradient area fill), `stroke` (default `2.5`), `smooth`, `dots`, `@anchor`, `margin`, `id`. |
| `bar` | `0..1 \| N% \| A/B` | Horizontal progress / comparison bar. Props: `w` (default `200` or `%`), `h` (default `10`), `color` (`#hex` or `grad(...)`), `track` (default `#ffffff24`), `r` (default `999`), `@anchor`, `margin`, `id`. |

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
- `scrim(auto|0..1)` — paints minimum contrasting rounded pill behind `text` when WCAG contrast falls short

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
- `src/dsl.rs` — AST + indent/pipe parser
- `src/icon.rs` — 30 built-in 24×24 vector icons + compact SVG path parser
- `src/font.rs` — `cosmic-text` font system init + embedded fallback + text measurement
- `src/layout.rs` — AST → `taffy` tree + `@anchor`/`@auto*` overlay solver → resolved `Rect`s
- `src/probe.rs` — palette extraction, `palette()` resolver, saliency crop, energy map, `--scaffold`
- `src/render.rs` — `tiny-skia` painter + pipe filters + infographic primitives + debug overlay
- `src/oracle.rs` — 12 deterministic Visual & Aesthetic checks + quantitative fix report
- `src/mcp.rs` — synchronous stdio JSON-RPC 2.0 MCP server (`render`, `inspect`, `probe`)
- `src/main.rs` — CLI entrypoint (`render`, `inspect`, `probe`, `mcp`)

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
picta render spec.picta -o out.png [--debug dbg.png] [--presets og,xhs,square] [--strict]
picta inspect spec.picta [--preset og] [--strict] # layout + oracle without writing image
picta probe photo.jpg [--scaffold]                # palette + 3x3 quietest @anchor zones + optional DSL scaffold
picta mcp                                         # stdio JSON-RPC MCP server
```
Passing `-` reads DSL from stdin.

### MCP Tools (3 tools, minimal schema)
- `render`: `{ dsl: string, output: string, debug_output?: string, base_dir?: string, preset?: string, strict?: boolean }` → renders image(s), returns diagnostic JSON.
- `inspect`: `{ dsl: string, base_dir?: string, preset?: string, strict?: boolean }` → validates DSL, computes layout & runs oracle in-memory, returns node boxes + diagnostic JSON.
- `probe`: `{ path: string, base_dir?: string, scaffold?: boolean }` → analyzes an existing image deterministically (palette, accent, 3×3 quietest/busiest `@anchor` zones, recommended text colors, and optional editable Picta DSL scaffold) without vision tokens.

---

## 6. Deferred (Ponytail Scope Cut)

Explicitly omitted to keep Picta focused and tiny:
- Stateful sessions / `tx` partial-patch rollback (re-rendering takes <50 ms).
- Bundling multi-MB CJK font blobs inside the binary (system fonts + `missing_glyph` catch it).
- Full SVG DOM/CSS engine, animations, or async runtime (`tokio`).
