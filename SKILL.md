---
name: picta
description: Create 2D graphics, OG cards, posters, banners, feature grids, and filtered image composites using Picta — a zero-dependency pure-Rust layout engine with smart composition (`focus=auto`, `@auto*`), typography (`balance`, inline `**accent**`/`==mark==`), visual polish (`grad`, `fade`, `glass`, `shadow`, `grain`), one-turn constraint guarantees (`color=auto`, `fit`, `scrim(auto)`), and a deterministic Aesthetic & Visual Oracle. Use when asked to generate or compose 2D images, cards, covers, thumbnails, or analyze existing photos for safe text placement & palettes via CLI (`picta`) or MCP (`render`/`inspect`/`probe`).
---

# Picta — AI Agent Quick Reference

Picta compiles a compact indent+pipe DSL into PNG/JPG/WebP and returns a `<200`-token Visual Oracle JSON report so you can fix layout, contrast, and glyph issues without guessing coordinates.

## Design Guidance (Starting Points, Not Cages)

Presets, recipes, and aesthetic Oracle `hint`s exist to raise the floor and help you avoid generic "AI SaaS card" (`#0f172a` + neon `#38bdf8`/`#818cf8` glow + bordered glass box-in-box + pill clutter) and "AI PPT slide" (repetitive `ALL CAPS` eyebrows + `32px` colored dashes + fake KPI grids) clichés. **Feel free to break any convention and explore freely whenever the brief or creative vision calls for a different look.**
1. **One focal idea per canvas**: Let a single real photograph or a single primary story own the frame rather than cramming multiple unrelated blocks onto one slide.
2. **Frameless first ("用块不用框")**: On full-bleed photography, place typography directly in the quiet negative space (adding a gentle edge `| fade(...)` only if contrast needs help). Only reach for cards/glass when the layout truly benefits from them.
3. **Harmonize colors from the image**: Use `palette(dominant|accent|dark|light[, alpha])` to stay cohesive with real photography, or choose an intentional palette of your own.
4. **Explore typography freely**: Combine `serif`, `weight=light..bold`, `tracking`, `vertical`, `balance`, and custom `font="/path/to.ttf"` to match the subject's voice.

## Workflow (Always Follow)

1. *(When composing over an existing photo/screenshot or matching a reference layout)* Run `probe` first to get its palette, `best_text_anchor`, quiet 3×3 zones, and optional editable DSL starting point (`--scaffold`, `--scaffold=vertical`, or `--scaffold=cinema`) without burning vision tokens:
   - CLI: `picta probe photo.jpg [--scaffold[=auto|vertical|cinema]]`
   - MCP: `probe(path, base_dir?, scaffold?)`
2. Write DSL (2-space indentation, root line must be `canvas WxH [#bg|grad(...)]`). Prefer `focus=auto`, `@auto*`, `balance`, `color=auto`, `fit`, and `| scrim(auto)` so output passes WCAG, bounds, and aesthetics on Turn 1.
3. Run via CLI or MCP:
   - CLI: `picta render spec.picta -o out.png [--debug dbg.png] [--presets og,xhs,square] [--strict]` (use `-` for stdin) or `picta inspect spec.picta [--preset og] [--strict]`
   - MCP: `render(dsl, output, debug_output?, base_dir?, preset?, strict?)` or `inspect(dsl, base_dir?, preset?, strict?)`
4. Check returned JSON `status` and `diagnostics`:
   - `"ok"` → passes hard checks (review any `"hint"` aesthetic suggestions if you want extra polish, or pass `--strict`).
   - `"warning"` / `"error"` → apply the quantitative `diagnostics[].fix` and re-render. If layout is still unclear, pass `--debug dbg.png` (red = error/warning, amber = hint, cyan = clean) and view it.

## DSL Reference

### Primitives (8)
- `canvas WxH|preset [#hex|grad(#a,#b[,angle])]` — required root (line 1, column 0). Built-in presets: `og` (`1200x630`), `xhs` (`1080x1440`), `bili` (`1920x1080`), `square` (`1080x1080`), `story` (`1080x1920`), `poster` (`900x1200`), `portrait` (`1080x1350`), `wechat` (`900x383`), `banner` (`1500x500`), `a4` (`1240x1754`).
- `col` / `row` / `rect` — Flexbox containers (`rect` stacks vertically like `col` if it has children).
  - Props: `pad=N|V,H|T,R,B,L`, `gap=N`, `align=start|center|end`, `justify=start|center|end|between`, `w=N|N%`, `h=N|N%`, `max-w=N|N%`, `max-h=N|N%`, `grow[=N]`, `bg=#hex|grad(#a,#b[,135deg])`, `r=N`, `border=#hex[:width]`, `clip`, `@anchor`, `margin=N|V,H`, `id=name`.
- `img "path"` — PNG/JPG/WebP.
  - Props: `fit=cover|contain|fill`, `focus=auto|center|top|bottom|left|right` (`auto` aligns cover crop to saliency centroid), `w`, `h`, `@anchor`, `margin`, `id`.
  - Direct child of `canvas` with no `@anchor`/`w`/`h` fills the canvas as a background layer.
- `text "content"` — auto-wrapping text (`\n`, `**accent/bold**`, and `==highlight==` supported).
  - Props: `size=N` (default `24`), `fit` / `min-size=N` (auto-shrink to fit `max-w`/`max-h`), `balance` (even line widths to avoid orphan lines), `vertical` (traditional right-to-left vertical CJK columns with vertical punctuation), `color=#hex|auto`, `accent=#hex` (color for `**...**`), `mark=#hex` (pill background for `==...==`), `weight=thin|light|regular|medium|semibold|bold|black` (shorthands `light`, `bold`), `serif` (OS serif / Songti CJK), `tracking=N|Nem` (letter-spacing in px or em), `align=left|center|right`, `font="Family or /path.ttf"`, `line-height=1.25`, `w`, `max-w`, `max-h`, `@anchor`, `margin`, `id`.
- `icon <name>` or `icon path="M..."` — 30 built-in monochrome vector icons (`check`, `x`, `plus`, `minus`, `arrow-right`, `arrow-left`, `arrow-up`, `arrow-down`, `arrow-up-right`, `chevron-right`, `star`, `heart`, `bolt`, `sparkle`, `flame`, `clock`, `calendar`, `chart`, `trending-up`, `code`, `terminal`, `shield`, `lock`, `globe`, `search`, `layers`, `eye`, `info`, `alert`, `award`) + custom 24×24 SVG path escape hatch (prefer over Emoji to avoid `missing_glyph`).
  - Props: `size=24`, `color=#hex|auto`, `stroke=2`, `fill`, `@anchor`, `margin`, `id`.
- `sparkline v1,v2,...` — vector trend line / area sparkline.
  - Props: `w=200`, `h=56`, `color=#hex`, `fill=#hex` (vertical fade under curve), `stroke=2.5`, `smooth`, `dots`, `@anchor`, `margin`, `id`.
- `bar <0..1|N%|A/B>` — horizontal progress / comparison bar.
  - Props: `w=200|N%`, `h=10`, `color=#hex|grad(...)`, `track=#hex`, `r=999`, `@anchor`, `margin`, `id`.

### Semantic Anchors (`@anchor`)
Overlay relative to parent (excluded from sibling flex flow):
- Explicit: `@top-left`, `@top-center`, `@top-right`, `@left`, `@center`, `@right`, `@bottom-left`, `@bottom-center`, `@bottom-right`, `@fill` (full-bleed background/scrim excluded from overlap checks).
- Smart auto-avoidance: `@auto` (quietest non-overlapping of all 9 anchors), `@auto-top`, `@auto-bottom`, `@auto-left`, `@auto-right` (quietest in the named half/edge band).

### Image-Derived Palette Tokens (`palette(...)`)
Anywhere a `#hex` color is accepted (`canvas`, `bg`, `color`, `accent`, `mark`, `border`, `grad`, `fade`, `tint`), reference the first `img`'s deterministic palette:
- `palette(dominant)` — dominant hue of the image
- `palette(accent)` — most vivid natural accent in the image
- `palette(dark)` / `palette(dark, 0.5)` — desaturated deep tone harmonized with the image (optional `0..1` alpha)
- `palette(light)` / `palette(light, 0.9)` — soft warm paper tone harmonized with the image

### Pipe Filters (`| filter(...)`)
Chainable left-to-right on `img`, `rect`, `col`, or `row`:
- `blur(radius)` — Gaussian blur (px)
- `dim(0..1)` — darken toward black
- `tint(#hex, 0..1)` — blend solid color tint
- `opacity(0..1)` — multiply alpha
- `round(radius)` — rounded corner clip (`round(999)` for circle/pill)
- `grayscale()` — desaturate
- `fade(top|bottom|left|right, span [, #hex])` — smoothstep edge fade (alpha feather without `#hex`, color scrim gradient with `#hex`)
- `glass([radius])` — frosted glass blur of pixels beneath node (default `16`)
- `shadow([dx, dy, blur, #hex])` — soft drop shadow behind node (default `0, 12, 24, #0000005a`)
- `grain([strength])` — subtle deterministic film grain (default `0.035`)
- `scrim(auto|0..1)` — (on `text`) paints minimum dark/light rounded scrim behind text when WCAG contrast is too low

## Visual & Aesthetic Oracle Rules

| Rule | Severity | Meaning & Fix |
| :--- | :--- | :--- |
| `clipping` | `warning` | Exceeds canvas/parent bounds (reports exact shrunk `size=N` for text) |
| `overlap` | `warning` | Sibling foreground nodes intersect (`>4px²`; reports exact `+Npx` shift) |
| `text_contrast` | `warning` | WCAG 2.1 ratio `< 4.5:1` / `< 3.0:1` large (reports exact `scrim`/`dim`) |
| `blank_or_alpha` | `error` | Single solid color or `>99%` transparent |
| `missing_glyph` | `error` | Font lacks glyphs (pass `font="/path/to/cjk.ttf"`) |
| `upscale_blur` | `hint` (`--strict`: `warning`) | Image upscaled `>1.5x` native resolution |
| `orphan_line` | `hint` (`--strict`: `warning`) | Multi-line headline ends with a tiny orphan line (add `balance`) |
| `tight_edge` | `hint` (`--strict`: `warning`) | Foreground text too close to canvas edge (add `margin`/`pad`) |
| `flat_hierarchy` | `hint` (`--strict`: `warning`) | All text nodes share similar size & identical weight |
| `box_in_box` | `hint` (`--strict`: `warning`) | Nested box-in-box framing (`>=2` inner boxes or depth `>=3`); remove outer/inner frames |
| `pill_overload` | `hint` (`--strict`: `warning`) | `>=3` rounded pill badges; replace with wide-tracked small text (`tracking=2.8`) |
| `low_whitespace` | `hint` (`--strict`: `warning`) | Foreground elements cover `>68%` of canvas; open up negative space |

## Recipes

### Full-Bleed Editorial Photo Poster (Recommended Default)
```text
canvas 1200x675 palette(dark)
  img "photo.jpg" fit=cover | fade(left, 0.48, palette(dark, 0.45))
  col @left margin=56 w=440 gap=18
    text "留白之处\n器物自生" size=64 serif weight=light tracking=2.5 line-height=1.24 color=#f7f4ee
    text "不套框、不堆装饰，\n让自然光影成为主体，\n字距与比例自行说话。" size=15 weight=light tracking=0.6 line-height=1.85 color=#e7e2d8dd
  text "AUTUMN / 2026" @bottom-left margin=36,56 size=11 weight=medium tracking=3 color=#e7e2d8cc
```

### Eastern Vertical CJK Poster (Multi-Aspect Ready)
```text
canvas poster palette(light)
  img "photo.jpg" fit=cover focus=auto | fade(bottom, 0.24, palette(dark, 0.55))
  text "雾海与孤礁\n「冬日清晨」" @top-left margin=64,68 size=64 serif light vertical tracking=8 line-height=1.55 color=auto
  text "2026.12.19 · 小樽" @bottom-left margin=48,68 size=14 weight=light tracking=1.6 color=#f4f6f7
```

### OG / Feature Card
```text
canvas 1200x630 #0b1120
  col @center w=1060 pad=24 gap=24
    row w=100% justify=between align=center
      text "Release v1.0" size=48 color=#ffffff bold
      rect bg=#38bdf8 r=999 pad=6,16
        text "NEW" size=18 color=#0f172a bold
    row w=100% gap=20
      col grow bg=#1e293b r=16 pad=24 gap=10 border=#334155:1
        text "Fast" size=26 color=#38bdf8 bold
        text "Single native binary, zero external runtime." size=18 color=#cbd5e1
      col grow bg=#1e293b r=16 pad=24 gap=10 border=#334155:1
        text "Verified" size=26 color=#34d399 bold
        text "Deterministic WCAG, clipping, and overlap oracle." size=18 color=#cbd5e1
```

### Blurred Photo Backdrop Poster
```text
canvas 1200x630 #0f172a
  img "bg.jpg" fit=cover | blur(10) | dim(0.5)
  col @center w=920 pad=40 gap=16 align=center bg=#0f172acc r=24 border=#ffffff22:1
    text "Headline Title" size=60 color=#ffffff bold align=center
    text "Readable subtitle with guaranteed contrast." size=24 color=#cbd5e1 align=center
  img "logo.png" @bottom-right margin=24 w=96 | round(16)
```
