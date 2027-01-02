---
name: picta
description: Create 2D graphics, editorial posters, banners, multi-page decks, filtered darkroom composites, and multi-scene motion videos using Picta — a single-binary pure-Rust layout, rendering & motion engine with smart composition (`focus=auto`, `@auto*`), mixed CJK/Latin & Mojikumi typography (`balance`, `vertical`, inline `**accent**`/`==mark==`), Oklab darkroom & 1:1 `fill_img(..., canvas)` clipping, pure-Rust `picta animate` timelines (springs, shutter motion blur, storyboards, MP4/GIF), one-turn constraint guarantees (`color=auto`, `fit`, `scrim(auto)`), and a 14-rule Aesthetic & Visual Oracle. Use when asked to generate or compose 2D images, posters, covers, motion clips, or analyze existing photos via CLI (`picta`) or MCP (`render`/`inspect`/`probe`/`tweak`).
---

# Picta — AI Agent Quick Reference

Picta compiles a compact indent+pipe DSL into PNG/JPG/WebP and returns a `<200`-token Visual Oracle JSON report so you can fix layout, contrast, and glyph issues without guessing coordinates.

## Design Guidance (Starting Points, Not Cages)

Presets, recipes, and aesthetic Oracle `hint`s exist to raise the floor and help you avoid generic "AI SaaS card" (`#0f172a` + neon `#38bdf8`/`#818cf8` glow + bordered glass box-in-box + pill clutter) and "AI PPT slide" (repetitive `ALL CAPS` eyebrows + `32px` colored dashes + fake KPI grids) clichés. **Feel free to break any convention and explore freely whenever the brief or creative vision calls for a different look.**
1. **One focal idea per canvas**: Let a single real photograph or a single primary story own the frame rather than cramming multiple unrelated blocks onto one slide.
2. **Frameless first ("用块不用框")**: On full-bleed photography, place typography directly in the quiet negative space (adding a gentle edge `| fade(...)` only if contrast needs help). Only reach for cards/glass when the layout truly benefits from them.
3. **Harmonize colors from the image**: Use `palette(dominant|accent|dark|light[, alpha])` to stay cohesive with real photography, or choose an intentional palette of your own.
4. **Explore typography freely**: Combine `serif`, `weight=light..bold`, `tracking`, `vertical`, `balance`, and custom `font="/path/to.ttf"` to match the subject's voice.
5. **Clipping & masking craft**: Never trap a recognizable subject (car, person, product) inside narrow text strokes over a blank wall or duplicate the same photograph twice on one canvas. Either fill monumental display type with pure texture/light (stone, mist, shadows), or pair a full-bleed darkroom base with `fill_img("photo.jpg", canvas[, focus])` so the clipped chromatic/tonal aperture stays 1:1 continuous and legible with the full scene.

## Workflow (Always Follow)

1. *(When composing over an existing photo/screenshot or matching a reference layout)* Run `probe` first without burning vision tokens:
   - CLI: `picta probe photo.jpg [--scaffold[=auto|vertical|cinema]]`
   - MCP: `probe(path, base_dir?, scaffold?)`
2. Write DSL (2-space indentation, root line must be `canvas WxH|preset [#bg|grad(...)]`; optional top-level `let k = v` and `---` multi-page separators). Prefer `focus=auto`, `@auto*`, `balance`, `color=auto`, `fit`, and `| scrim(auto)` so output passes WCAG, bounds, and aesthetics on Turn 1.
3. Run via CLI or MCP:
   - CLI: `picta render spec.picta -o out.png|.jpg|.webp [--presets ...] [--var k=v] [--scale 2] [--quality 85] [--autofix] [--contact-sheet sheet.png] [--jobs N] [--strict]`, `picta animate timeline.picta -o out.mp4|.gif|dir [--fps 30] [--at SEC] [--storyboard N] [--shutter 0.5] [--jobs N]`, `picta tweak spec.picta --set id.prop=val --nudge id=dx,dy [-i] [-o out.png]`, `picta batch ...`
   - MCP: `render(...)`, `inspect(...)`, `tweak(dsl, sets?, nudges?, output?)`, `probe(...)` (use `tweak` for surgical micro-edits instead of regenerating the entire DSL!)
4. Check returned JSON `status` and `diagnostics`:
   - `"warning"` / `"error"` → apply the quantitative `diagnostics[].fix` (or pass `--autofix` / `tweak`) and re-render. If layout is still unclear, pass `--debug dbg.png` and view it.
   - `"ok"` → deliver the output image path (CLI exits non-zero automatically if `status` is `"error"`).

## DSL Reference

### Primitives (12)
- `canvas WxH|preset [#hex|grad(#a,#b[,angle])|radial(#c,#e[,cx,cy,r])]` — required root (line 1, column 0). Presets: `og`, `xhs`, `bili`, `square`, `story`, `poster`, `portrait`, `wechat`, `banner`, `a4`. Separate multi-page decks with `---` and declare shared variables with `let k = v` + `{{k|default}}`.
- `col` / `row` / `rect` — Flexbox containers (`rect` stacks vertically like `col` if it has children).
  - Props: `pad`, `gap`, `align`, `justify`, `w`, `h`, `max-w`, `max-h`, `grow[=N]`, `bg=#hex|grad(...)|radial(...)`, `r`, `border`, `clip`, `blend=normal|multiply|screen|overlay|soft-light|darken|lighten|color-dodge|color-burn|hard-light|difference`, `rotate=<deg>`, `skew=<deg>`, `scale-x=<f>`, `decorative`, `clip-prev`, `@anchor`, `margin`, `id`.
- `img "path"` — PNG/JPG/WebP.
  - Props: `fit=cover|contain|fill`, `focus=auto|center|top|bottom|left|right`, `w`, `h`, `blend`, `rotate`, `skew`, `scale-x`, `decorative`, `clip-prev`, `@anchor`, `margin`, `id`.
  - Direct child of `canvas` with no `@anchor`/`w`/`h` fills the canvas as a background layer.
- `text "content"` — auto-wrapping text (`\n`, `**accent/bold**`, `==highlight==`, mixed CJK+Latin script pairing, automatic Pangu spacing + Mojikumi punctuation compression; pass `raw` to opt out).
  - Props: `size=N`, `fit` / `min-size=N`, `balance`, `vertical`, `color=#hex|grad(...)|auto`, `accent=#hex`, `mark=#hex`, `stroke=#hex[:width]`, `outline[=#hex[:width]]`, `weight=thin|light|regular|medium|semibold|bold|black`, `serif`, `tracking=N|Nem`, `align=left|center|right`, `font="Family or /path.ttf"`, `line-height` (optical default: `1.48` `<=18px`, `1.28` `19..47px`, `1.15` `>=48px`), `blend`, `rotate`, `skew`, `scale-x`, `decorative`, `clip-prev`, `w`, `max-w`, `max-h`, `@anchor`, `margin`, `id`.
- `icon <name>` or `icon path="M..."` — 30 built-in monochrome vector icons (`check`, `x`, `plus`, `minus`, `arrow-right`, `arrow-left`, `arrow-up`, `arrow-down`, `arrow-up-right`, `chevron-right`, `star`, `heart`, `bolt`, `sparkle`, `flame`, `clock`, `calendar`, `chart`, `trending-up`, `code`, `terminal`, `shield`, `lock`, `globe`, `search`, `layers`, `eye`, `info`, `alert`, `award`) + custom 24×24 SVG path escape hatch.
  - Props: `size=24`, `color=#hex|auto`, `stroke=2`, `fill`, `blend`, `rotate`, `@anchor`, `margin`, `id`.
- `sparkline v1,v2,...` — vector trend line / area sparkline. Props: `w`, `h`, `color`, `fill`, `stroke`, `smooth`, `dots`, `blend`, `rotate`, `@anchor`, `margin`, `id`.
- `bar <0..1|N%|A/B>` — horizontal progress / comparison bar. Props: `w`, `h`, `color`, `track`, `r`, `blend`, `rotate`, `@anchor`, `margin`, `id`.
- `qr "payload"` — pure-Rust ISO/IEC 18004 scannable QR code. Props: `size=120`, `color=#18181b`, `bg=#ffffff|none`, `dots`, `quiet=2`, `r=6`, `blend`, `rotate`, `@anchor`, `margin`, `id`.
- `seal "印文"` — traditional Chinese/Japanese square chop stamp (1–4 chars). Props: `size=56`, `color=#b83220eb`, `style=baiwen|zhuwen` (shorthands `baiwen`/`zhuwen`), `r=4`, `rough`/`clean`, `blend`, `rotate`, `@anchor`, `margin`, `id`.
- `adjust | ...` — non-destructive global adjustment layer applying its filter stack across all previously rendered layers.
- `timeline WxH fps=30 [shutter=0.5] [samples=4]` + `scene <dur>s [transition=cut|crossfade|slide-*|zoom-*] [camera=pan|zoom|ken-burns]` — pure-Rust multi-scene motion DSL (per-node `in=t0..t1`, `anim=fade|rise|drop|slide-*|pop|zoom|spin|wipe-right`, `exit=...`, `ease=linear|ease-out|expo-out|quint-out|back-out|cubic-bezier(...)|spring(k,c[,m])`, `stagger=<sec>`). Run with `picta animate` (supports `--storyboard N` and `--at SEC` Oracle checks).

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
Chainable left-to-right on `img`, `rect`, `col`, `row`, or `text`:
- `blur(radius)` — Gaussian blur (px)
- `dim(0..1)` — darken toward black
- `tint(#hex, 0..1)` — blend solid color tint
- `opacity(0..1)` — multiply alpha
- `round(radius)` — rounded corner clip (`round(999)` for circle/pill)
- `grayscale()` — desaturate
- `fade(top|bottom|left|right, span [, #hex])` — IGN-dithered smoothstep edge fade (alpha feather without `#hex`, color scrim gradient with `#hex`)
- `glass([radius])` — frosted glass linear-light blur with backdrop vibrancy, micro-frost texture & 1px top-lit specular rim (default `16`)
- `shadow([dx, dy, blur, #hex])` — physical 2-layer soft drop shadow (contact umbra + ambient penumbra, default `0, 12, 24, #0000005a`)
- `grain([strength])` — luminance-weighted photographic film grain peaking in midtones (default `0.035`)
- `duotone(#dark, #light)` — maps luminance between two ink tones
- `vignette([strength])` — smooth radial lens darkening (default `0.45`)
- `exposure(ev)` / `contrast(factor)` / `saturate(factor)` / `warmth(-1..1)` / `vibrance(-1..1)` / `levels(b, g, w[, ob, ow])` / `sharpen([amount])` — color grading & sharpening
- `fill_img("photo.jpg"[, cover|contain|fill|canvas[, focus]])` — fills any node's alpha silhouette with a photograph/texture clipping mask (`canvas` aligns 1:1 with a full-bleed `fit=cover` background using matching `focus` for seamless chromatic/tonal darkroom apertures)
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
- `scrim(auto|0..1)` — (on `text`) paints soft Gaussian-feathered, backdrop-harmonized atmospheric veil behind text when WCAG contrast is too low

## Visual & Aesthetic Oracle Rules

| Rule | Severity | Meaning & Fix |
| :--- | :--- | :--- |
| `clipping` | `warning` | Exceeds canvas/parent bounds (reports exact shrunk `size=N` for text) |
| `overlap` | `warning` | Sibling foreground nodes intersect (`>4px²`; reports exact `+Npx` shift) |
| `text_contrast` | `warning` | WCAG 2.1 ratio `< 4.5:1` / `< 3.0:1` large (reports exact `scrim`/`dim`) |
| `blank_or_alpha` | `error` | Single solid color or `>99%` transparent |
| `missing_glyph` | `error` | Font lacks glyphs (pass `font="/path/to/cjk.ttf"`) |
| `upscale_blur` | `hint` (`--strict`: `warning`) | Image upscaled `>1.5x` native resolution |
| `orphan_line` | `hint` (`--strict`: `warning`) | Multi-line headline (`>=24px`) or body (`>=16px`) ends with a tiny orphan/widow line (add `balance` or rephrase) |
| `tight_edge` | `hint` (`--strict`: `warning`) | Foreground text too close to canvas edge (add `margin`/`pad`) |
| `flat_hierarchy` | `hint` (`--strict`: `warning`) | All text nodes share similar size & identical weight |
| `cramped_leading` | `hint` (`--strict`: `warning`) | Multi-line body text (`<=20px`) has tight `line-height < 1.35` |
| `font_scale_soup` | `hint` (`--strict`: `warning`) | `>=6` distinct font size tiers on one canvas; consolidate to 3–4 deliberate tiers |
| `box_in_box` | `hint` (`--strict`: `warning`) | Nested box-in-box framing (`>=2` inner boxes or depth `>=3`); remove outer/inner frames |
| `pill_overload` | `hint` (`--strict`: `warning`) | `>=3` pill or micro-badge chips; replace with wide-tracked small text (`tracking=2.8`) |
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

### Darkroom Chromatic Aperture (1:1 Canvas Clipping)
```text
canvas 1200x675 #0c0d10
  img "photo.jpg" fit=cover focus=auto | grayscale() | exposure(-0.24) | contrast(1.18) | vignette(0.30)
  rect @center w=388 h=540 bg=#ffffff | fill_img("photo.jpg", canvas, auto) | exposure(0.24) | saturate(1.48) | contrast(1.14) | sharpen(0.42)
  rect @center w=388 h=540 border=#ffffff4a:1 decorative
  col @top-left margin=88,52 w=310 gap=14
    text "暗房\n显影窗" size=48 serif weight=light tracking=2.5 line-height=1.2 color=#f5f3ee
    text "1:1 画布对齐剪贴蒙版，在银盐黑白底片上直接裁出一道彩色显影光窗。" size=14 weight=light line-height=1.65 color=#d4d4d8
  adjust | levels(0.01, 1.0, 0.99) | grain(0.015)
```

### Multi-Scene Motion Timeline (`picta animate`)
```text
timeline 1280x720 fps=30 shutter=0.5 samples=4
  scene 1.8s camera=ken-burns(1.00->1.06, -12, 0)
    img "assets/arch_light.jpg" fit=cover | fade(left, 0.56, #14121099)
    col @left margin=64 w=520 gap=14 stagger=0.12
      rect w=36 h=2 bg=#d6b888 in=0.10..1.80 anim=wipe-right ease=expo-out
      text "光影成诗\nMotion in Rust" size=52 serif weight=light color=#f8f6f2 in=0.22..1.80 anim=rise ease=spring(240,18)
  scene 1.8s transition=slide-left(0.35s) camera=zoom(1.00->1.05)
    img "assets/f1_night_rain.jpg" fit=cover focus=bottom | fade(top, 0.44, #090d14a8)
    col @top-left margin=48,64 gap=8 stagger=0.10
      text "PURE-RUST ENGINE" size=11 weight=medium tracking=3 color=#ef4444 in=0.15..1.80 anim=fade
      text "338 KM/H\nZERO BROWSER" size=48 bold line-height=1.06 color=#f8fafc in=0.25..1.80 anim=rise ease=spring(280,22)
```

### Editorial Feature Grid (Anti-Slop Print Layout)
```text
canvas 1200x675 grad(#f6f3ec, #ebe5d8, 160)
  col @fill pad=56,64 justify=between
    col gap=12 max-w=780
      text "PICTA · COMPOSITION ENGINE" size=11 weight=medium tracking=3 color=#6b6459
      text "Deterministic layout, verified in pixels." size=48 serif weight=light line-height=1.15 color=#181614
    rect w=100% h=1 bg=#18161422 decorative
    row w=100% gap=44 align=start
      col grow gap=10
        text "01 · FLEXBOX" size=12 weight=medium tracking=2.4 color=#8c4a2f
        text "Single-binary Rust layout without a headless browser." size=16 weight=light line-height=1.55 color=#3b3630
      col grow gap=10
        text "02 · OKLAB" size=12 weight=medium tracking=2.4 color=#8c4a2f
        text "Perceptual gradients, filmic grading, and 1:1 canvas clipping." size=16 weight=light line-height=1.55 color=#3b3630
      col grow gap=10
        text "03 · ORACLE" size=12 weight=medium tracking=2.4 color=#8c4a2f
        text "Fourteen deterministic pixel, WCAG, and hierarchy checks." size=16 weight=light line-height=1.55 color=#3b3630
```
