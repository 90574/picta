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

1. *(When composing over an existing photo/screenshot or matching a reference layout)* Run `probe` (or `explore` for a 4-direction 2×2 preview sheet) first without burning vision tokens:
   - CLI: `picta probe photo.jpg [--scaffold[=auto|vertical|cinema]]` or `picta explore photo.jpg --title "..." -o sheet.png`
   - MCP: `probe(path, base_dir?, scaffold?)` or `explore(path, title, output, ...)`
2. Write DSL (2-space indentation, root line must be `canvas WxH|preset [#bg|grad(...)]`; optional top-level `let k = v` and `---` multi-page separators). Prefer `focus=auto`, `@auto*`, `balance`, `color=auto`, `fit`, and `| scrim(auto)` so output passes WCAG, bounds, and aesthetics on Turn 1.
3. Run via CLI or MCP:
   - CLI: `picta render spec.picta -o out.png|.jpg|.webp [--presets ...] [--var k=v] [--scale 2] [--quality 85] [--autofix] [--contact-sheet sheet.png] [--strict]`, `picta tweak spec.picta --set id.prop=val --nudge id=dx,dy [-i] [-o out.png]`, `picta watch spec.picta -o out.png`, `picta studio spec.picta`, `picta batch ...`
   - MCP: `render(...)`, `inspect(...)`, `tweak(dsl, sets?, nudges?, output?)`, `probe(...)`, `explore(...)` (use `tweak` for surgical micro-edits instead of regenerating the entire DSL!)
4. Check returned JSON `status` and `diagnostics`:
   - `"warning"` / `"error"` → apply the quantitative `diagnostics[].fix` (or pass `--autofix` / `tweak`) and re-render. If layout is still unclear, pass `--debug dbg.png` and view it.
   - `"ok"` → **on the final finished render of each round, pass `--open` (CLI) or `open: true` (MCP)** so Picta Studio automatically pops open (or silently live-refreshes the existing Studio tab on `127.0.0.1:7331`) in the user's browser — letting the user fine-tune typography, color, or spacing visually without ever touching a terminal, while saving directly back to both `.picta` and the output image! (Every exported `.png` also embeds its `picta_dsl` metadata chunk so users can drag any Picta PNG back into Studio later.)

## DSL Reference

### Primitives (11)
- `canvas WxH|preset [#hex|grad(#a,#b[,angle])|radial(#c,#e[,cx,cy,r])]` — required root (line 1, column 0). Presets: `og`, `xhs`, `bili`, `square`, `story`, `poster`, `portrait`, `wechat`, `banner`, `a4`. Separate multi-page decks with `---` and declare shared variables with `let k = v` + `{{k|default}}`.
- `col` / `row` / `rect` — Flexbox containers (`rect` stacks vertically like `col` if it has children).
  - Props: `pad`, `gap`, `align`, `justify`, `w`, `h`, `max-w`, `max-h`, `grow[=N]`, `bg=#hex|grad(...)|radial(...)`, `r`, `border`, `clip`, `blend=normal|multiply|screen|overlay|soft-light|darken|lighten|color-dodge|color-burn|hard-light|difference`, `rotate=<deg>`, `skew=<deg>`, `scale-x=<f>`, `decorative`, `clip-prev`, `@anchor`, `margin`, `id`.
- `img "path"` — PNG/JPG/WebP.
  - Props: `fit=cover|contain|fill`, `focus=auto|center|top|bottom|left|right`, `w`, `h`, `blend`, `rotate`, `skew`, `scale-x`, `decorative`, `clip-prev`, `@anchor`, `margin`, `id`.
  - Direct child of `canvas` with no `@anchor`/`w`/`h` fills the canvas as a background layer.
- `text "content"` — auto-wrapping text (`\n`, `**accent/bold**`, `==highlight==`, and automatic Pangu CJK-Latin spacing; pass `raw` to disable Pangu).
  - Props: `size=N`, `fit` / `min-size=N`, `balance`, `vertical`, `color=#hex|grad(...)|auto`, `accent=#hex`, `mark=#hex`, `stroke=#hex[:width]`, `outline[=#hex[:width]]`, `weight=thin|light|regular|medium|semibold|bold|black`, `serif`, `tracking=N|Nem`, `align=left|center|right`, `font="Family or /path.ttf"`, `line-height=1.25`, `blend`, `rotate`, `skew`, `scale-x`, `decorative`, `clip-prev`, `w`, `max-w`, `max-h`, `@anchor`, `margin`, `id`.
- `icon <name>` or `icon path="M..."` — 30 built-in monochrome vector icons (`check`, `x`, `plus`, `minus`, `arrow-right`, `arrow-left`, `arrow-up`, `arrow-down`, `arrow-up-right`, `chevron-right`, `star`, `heart`, `bolt`, `sparkle`, `flame`, `clock`, `calendar`, `chart`, `trending-up`, `code`, `terminal`, `shield`, `lock`, `globe`, `search`, `layers`, `eye`, `info`, `alert`, `award`) + custom 24×24 SVG path escape hatch.
  - Props: `size=24`, `color=#hex|auto`, `stroke=2`, `fill`, `blend`, `rotate`, `@anchor`, `margin`, `id`.
- `sparkline v1,v2,...` — vector trend line / area sparkline. Props: `w`, `h`, `color`, `fill`, `stroke`, `smooth`, `dots`, `blend`, `rotate`, `@anchor`, `margin`, `id`.
- `bar <0..1|N%|A/B>` — horizontal progress / comparison bar. Props: `w`, `h`, `color`, `track`, `r`, `blend`, `rotate`, `@anchor`, `margin`, `id`.
- `qr "payload"` — pure-Rust ISO/IEC 18004 scannable QR code. Props: `size=120`, `color=#18181b`, `bg=#ffffff|none`, `dots`, `quiet=2`, `r=6`, `blend`, `rotate`, `@anchor`, `margin`, `id`.
- `seal "印文"` — traditional Chinese/Japanese square chop stamp (1–4 chars). Props: `size=56`, `color=#b83220eb`, `style=baiwen|zhuwen` (shorthands `baiwen`/`zhuwen`), `r=4`, `rough`/`clean`, `blend`, `rotate`, `@anchor`, `margin`, `id`.
- `adjust | ...` — non-destructive global adjustment layer applying its filter stack across all previously rendered layers.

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
- `duotone(#dark, #light)` — maps luminance between two ink tones
- `vignette([strength])` — smooth radial lens darkening (default `0.45`)
- `contrast(factor)` / `saturate(factor)` / `warmth(-1..1)` / `vibrance(-1..1)` / `levels(b, g, w[, ob, ow])` / `sharpen([amount])` — darkroom color grading & sharpening
- `fill_img("photo.jpg"[, cover|contain|fill])` — fills any node's alpha silhouette (e.g. display text) with a photograph/texture clipping mask
- `mask(circle|arch|pill)` — geometric alpha masking
- `mask_img("mask.png"[, invert])` — external depth/cutout mask for 3-layer subject-over-text sandwiches
- `chroma_key(#hex[, tol[, feather]])` — edge-feathered solid-backdrop keying with spill suppression
- `rim_light(#hex[, left|right|top|bottom|all[, width[, strength]]])` — directional rim lighting around cutout silhouettes
- `motion_blur(angle, dist)` — directional speed blur
- `chromatic([dx[, dy]])` — RGB chromatic aberration shift
- `halftone([cell[, angle]])` — graphic halftone dot screen
- `gradient_map(#dark, #mid, #light)` — multi-stop luminance color grading
- `glow([radius[, #hex]])` — silhouette-accurate outer glow (Screen blended behind text or cutouts)
- `frame(mac|browser|phone[, #bg])` — restrained device/window framing for screenshots
- `scrim(auto|0..1)` — (on `text`) paints minimum dark/light rounded scrim behind text when WCAG contrast is too low
- **Pro Darkroom (fused Linear-f32 & OkLab)**: `exposure(ev)`, `highlights(-1..1)`, `shadows(-1..1)`, `whites(-1..1)`, `blacks(-1..1)`, `wb(temp[, tint])`, `curve([rgb|r|g|b,] x0:y0, ...)`, `hsl(red|orange|yellow|green|aqua|blue|purple|magenta, dh[, ds[, dl]])`, `split_tone(#sh, #hi[, bal[, str]])`, `clarity(-1..1)`, `dehaze(-1..1)`, `denoise(str[, luma])`, `lut("file.cube"[, str])`, `look(portra|chrome|cinestill|noir|clean[, str])`, `color_match("ref.jpg"[, str])`, `auto_tone([str])`, `lens(k1[, ca])`, `auto_cutout([tol[, feather]])`, `perspective(x0,y0, x1,y1, x2,y2, x3,y3)`
- **Parametric Local Masks** (on `adjust` for non-destructive local grading, multiple masks intersect; on nodes for alpha masking): `mask_radial(cx,cy,rx,ry[,feather[,invert]])`, `mask_linear(x0,y0,x1,y1)`, `mask_luma(lo,hi[,feather])`, `mask_skin([feather])`

## Motion Timeline (`timeline` — Video, Transitions & Audio)

Replace root `canvas` with `timeline <WxH|preset> fps=30 [#bg]` to author multi-scene promo videos (rendered multi-core to `.mp4`/`.webm`/`.gif` via `ffmpeg`, or audited in 1 turn via `--storyboard N --strict`):
- `scene ["Name"] <dur> [transition=fade|push-left|push-right|push-up|push-down|wipe-*|zoom-in|zoom-out(0.35s)] [camera=zoom(1.0->1.08)|pan(x0,y0->x1,y1)] [bg=...]`
- `video "clip.mp4" [trim=t0..t1] [speed=1.0] [loop] [vol=0..2]` — supports all `img` layout, `frame(...)`, `perspective(...)` & darkroom filters
- `audio "bgm.mp3" [at=0s] [trim=t0..t1] [vol=0.6] [fade-in=0.4s] [fade-out=1.2s] [loop]` (at `timeline` root or scene-relative inside `scene`)
- Per-layer motion: `in=t0..t1`, `tx=`, `ty=`, `scale=`, `alpha=`, `reveal=left|right|top|bottom|center:0..1`, `anim=rise|fade|slide-*|zoom|reveal-*|typewriter(dur, ease|spring)`, `exit=...`, and inline `prop=(a->b @ t0..t1, ease|spring)` on any numeric property or filter arg.
- Root `adjust | ...` applies a unified color grade across the whole timeline.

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
