# Picta

A **pure-Rust single-binary 2D typography, composition & motion engine** (no ImageMagick or headless browser; optional `ffmpeg` for video export) with a deterministic **Visual & Aesthetic Oracle** — built for AI coding agents.

Image generators excel at lighting and texture, but break Chinese/Latin typography and require re-rolling on every text edit. Picta is the deterministic **typography & finishing layer**: pass a real photograph or clean backdrop, compile a compact indent+pipe DSL into PNG/JPG/WebP in milliseconds, and get a `<200`-token diagnostic JSON so agents self-correct without guessing pixel coordinates.

![Picta Editorial Photo Poster](examples/editorial_photo_poster.jpg)

---

## Why Picta?

| Approach | Footprint | Layout & Typography | AI Self-Correction |
| :--- | :--- | :--- | :--- |
| **ImageMagick CLI** | ~100 MB+ external delegates | Manual pixel math & fragile `-gravity` stack | Silent visual failures |
| **Headless Chromium** | ~300 MB+ browser runtime | Full CSS (heavy cold start) | Requires vision-model screenshots |
| **Raw SVG** | Lightweight | No auto-wrap / no Flexbox (blind `x,y` guessing) | Clipping & overlap unseen |
| **Picta** | **~3.3 MiB single binary** | **`taffy` Flexbox + mixed CJK/Latin & Mojikumi typography (`serif`, `vertical`, `pangu`, `balance`, `color=grad(...)`, O(W·H) `outline`) + Oklab darkroom & 1:1 `fill_img(..., canvas)` clipping + pure-Rust `picta animate` motion engine** | **14-rule deterministic pixel, WCAG & aesthetic JSON oracle + `--autofix`** |

![Picta F1 Night Race Champion Poster](examples/v05_f1_champion.jpg)

![Picta Darkroom Chromatic Aperture](examples/v06_clipping_darkroom.jpg)

![Picta Pure-Rust Motion Storyboard](examples/v09_motion_storyboard.jpg)

---

## Installation Guide / 安装指南

No ImageMagick, no Node.js, no headless browser (`ffmpeg` is optional and only needed for `picta animate` MP4/WebM/GIF export; pass explicit `font="/path/to.ttf"` for cross-OS pixel determinism and headless Linux CJK).

### Option 1: Prebuilt binary (No Rust required)
Download the single native binary for macOS (`aarch64` / `x86_64`), Linux, or Windows from [GitHub Releases](https://github.com/90574/picta/releases), unpack, and place `picta` on your `PATH`.

### Option 2: Install via Cargo (Rust 1.75+)
```bash
cargo install --git https://github.com/90574/picta
picta --help
```

### Option 3: Build from source
```bash
git clone https://github.com/90574/picta.git
cd picta
cargo build --release
# Binary: target/release/picta (~3.3 MiB with subsetted DejaVu Sans fallback)

# Optional: install into ~/.cargo/bin
cargo install --path .

# Optional bare build without embedded fallback font (~3.2 MiB; requires system fonts or explicit font="/path/to.ttf"):
cargo build --release --no-default-features
```

### Quick CLI Check
```bash
# Surgical CLI micro-edits without rewriting the whole file
picta tweak examples/v05_f1_champion.picta --set text#4.size=96 --nudge text#4=0,12 -i -o out.png --strict

# Render a poster at 2x Retina JPEG with --autofix and --strict Oracle
picta render examples/v04_poster_showcase.picta -o out.jpg --scale 2 --quality 85 --autofix --strict

# Export one vertical-CJK poster across multiple platform aspect ratios at once (+ contact sheet)
picta render examples/showcase_vertical_poster.picta -o out.png --presets poster,og,square --contact-sheet sheet.png --strict

# Data-driven batch rendering from CSV or JSONL template variables ({{title}}, {{ep}}) across parallel workers
picta batch cover.picta --data episodes.jsonl --out-dir out/ --pattern "{_index}.jpg" --quality 85 --contact-sheet sheet.png --jobs auto

# Render a multi-scene pure-Rust motion timeline to MP4/GIF or inspect a 6-frame storyboard
picta animate examples/v09_motion_showcase.picta -o out.mp4 --fps 30 --shutter 0.5 --storyboard sheet.png

# Probe a photo for palette, quietest 3x3 @anchor zones, and an editable DSL scaffold
picta probe examples/assets/arch_light.jpg --scaffold
picta probe examples/assets/misty_sea.jpg --scaffold=vertical
```

---

## Guide for AI Agents / 给 AI 的说明书

Picta ships with **three integration modes** so any coding agent (Claude Code, Codex, Cursor, Antigravity, DSH, OpenCode, etc.) can write valid, legible 2D graphics on Turn 1.

### 1. Install as an Agent Skill (Recommended)
Copy [SKILL.md](SKILL.md) into your agent's skills directory — it contains the full compact DSL reference, workflow, and open-ended design starting points:
```bash
# Universal (~/.agents/skills — Antigravity, Codex, OpenCode, etc.)
mkdir -p ~/.agents/skills/picta
cp SKILL.md ~/.agents/skills/picta/SKILL.md

# Claude Code
mkdir -p ~/.claude/skills/picta
cp SKILL.md ~/.claude/skills/picta/SKILL.md
```

### 2. Connect as an MCP Server (Zero-Install Protocol)
Picta exposes **4 minimal tools** (`render`, `inspect`, `probe`, `tweak`) over synchronous stdio JSON-RPC 2.0 (pass `--root /path/to/workspace` to enforce a directory sandbox):
```json
{
  "mcpServers": {
    "picta": {
      "command": "picta",
      "args": ["mcp", "--root", "/path/to/workspace"]
    }
  }
}
```
*(If `picta` is not on your `PATH`, replace `"picta"` with the absolute path to `target/release/picta`.)*

MCP tool signatures:
- `probe({ path, base_dir?, scaffold?: true | "auto" | "vertical" | "cinema" })` — deterministic palette + 3×3 quiet zones + optional editable DSL scaffold (0 vision tokens).
- `inspect({ dsl, base_dir?, preset?, vars?, scale?, autofix?, strict? })` — layout boxes (with source line numbers) + Oracle diagnostics in memory.
- `tweak({ dsl, sets?, nudges?, output?, base_dir?, preset?, strict? })` — surgically patch node properties or nudge positions by node ID without regenerating the full DSL.
- `render({ dsl, output, debug_output?, base_dir?, preset?, vars?, scale?, quality?, autofix?, strict? })` — renders PNG/JPG/WebP + returns diagnostic JSON (`--autofix` auto-repairs `clipping`, `text_contrast`, and `orphan_line`; CLI exits non-zero on `status: "error"`).

### 3. Copy-Paste Instructions for Any AI / 给 AI 直接复制的说明词
If your agent does not support Skills or MCP, paste this block into your prompt or project `AGENTS.md` / `CLAUDE.md`:

```markdown
When creating or composing 2D posters, covers, banners, OG images, or annotated graphics, use the `picta` CLI (see `SKILL.md` for full grammar):
1. If composing over an existing photo/backdrop, run `picta probe <photo> --scaffold` (or `--scaffold=vertical` / `--scaffold=cinema`) first to inspect its palette, quietest 3×3 zones, and get a clean editable DSL starting point without spending vision tokens.
2. Write compact 2-space indented Picta DSL (pipe via stdin with `picta render - -o out.png --strict`, or export multiple aspect ratios with `--presets poster,og,xhs,square,wechat,banner`).
3. Prefer frameless typography directly in the image's quiet negative space (`serif`, `weight=light..bold`, `tracking`, `vertical`, `balance`, `palette(dark|accent|light)`, `color=auto`, `fit`) instead of stacking generic neon glass cards and pill badges — while feeling free to explore any layout that fits the brief.
4. Read the returned JSON diagnostics: if `status` is `"warning"` or `"error"`, apply the quantitative `diagnostics[].fix` values (exact `size=N`, `scrim(0.xx)`, `+Npx` shift) and re-render until `status` is `"ok"`. Pass `--debug dbg.png` whenever you want bounding boxes annotated visually.
```

---

## DSL at a Glance

```text
canvas poster #d8dce0
  img "assets/misty_sea.jpg" fit=cover focus=auto | fade(bottom, 0.26, #1b232888)
  text "雾海与孤礁\n「冬日清晨」" @top-left margin=64,68 size=64 serif light vertical tracking=8 line-height=1.55 color=#1d2327
  text "WINTER  RECITAL" @top-right margin=72,64 size=11 weight=medium tracking=3.5 color=#333c42
  col @bottom-left margin=48,68 gap=4
    text "2026.12.19  19:30" size=14 weight=medium tracking=2 color=#f4f6f7
    text "小樽运河旧仓库 · 第三厅" size=14 serif weight=light tracking=1.2 color=#eef2f4
```

![Picta AI Slop vs Print Typography](examples/v02_human_vs_ai.jpg)

- **12 Primitives**: `canvas`, `col`, `row`, `rect`, `img`, `text`, **`icon`** (30 built-in 24×24 icons + custom SVG `path="M..."`), **`sparkline`**, **`bar`**, pure-Rust scannable **`qr`**, traditional vermilion **`seal`**, and global non-destructive **`adjust`** layers
- **Agent Micro-Edit Loop**: **`picta tweak`** patches individual node properties or nudges coordinates without regenerating full DSL
- **10 Canvas Presets & Production Export**: `og`, `xhs`, `bili`, `square`, `story`, `poster`, `portrait`, `wechat`, `banner`, `a4` — plus one-command `--presets`, Retina `--scale 2`, JPEG `--quality`, PNG/JPG/WebP auto-encoding, multi-page `---` decks + `--contact-sheet`, `{{var}}` templates, `picta batch` (CSV/JSONL), and `--autofix` (auto-applies `clipping`, `text_contrast`, and `orphan_line` fixes)
- **Smart Composition**: `taffy` Flexbox + 10 explicit anchors + 5 smart auto-avoidance anchors (`@auto`, `@auto-top/bottom/left/right`) + saliency-aware `img focus=auto` cover cropping
- **Image-Harmonized Oklab Palette**: `palette(dominant|accent|dark|light[, alpha])` extracts cohesive tones in perceptual Oklab space directly from the photograph into any color slot
- **Print, Kinetic & Display Typography**: mixed **CJK+Latin script pairing**, automatic **Pangu spacing** & **Mojikumi punctuation compression** (opt-out `raw`), optical size-aware default `line-height`, `vertical` right-to-left CJK columns with optical bbox centering, `serif`, multi-level `weight`, `tracking`, `balance`, Oklab gradient text `color=grad(...)`, photo-filled & 1:1 canvas-aligned clipping mask `fill_img("photo.jpg"[, cover|contain|fill|canvas[, focus]])`, sibling `clip-prev`, O(W·H) EDT `outline`/`stroke`, 11 blend modes, `rotate`, `skew`, `scale-x`, `decorative` depth layers, inline `**accent**` & `==highlight==`, `color=auto`, `fit`, and soft Gaussian-feathered `| scrim(auto)` *(for cross-OS pixel determinism or CJK on headless Linux without system CJK fonts, pass explicit `font="/path/to/font.ttf"`)*
- **Oklab Compositor & Darkroom Pipeline**: modular `src/render/` engine with Oklab perceptual gradients + IGN 1-LSB dithering, LUT-fused darkroom grading (`exposure` with filmic highlight rolloff, `levels`, filmic `contrast`, `saturate`, `warmth`, `vibrance`, `duotone`, `gradient_map`), luminance-weighted photographic `grain`, physical 2-layer `shadow`, vibrant specular `glass`, pixel-snapped 1px hairlines, alpha-safe `sharpen`/`chromatic`, O(W·H) `rim_light`, bilinear linear-light `motion_blur`, `chroma_key`, `mask`/`mask_img`, `glow`, `frame`, `vignette`, `halftone`
- **Lean Pure-Rust Motion Engine (`picta animate`)**: multi-scene `timeline` / `scene` DSL with layout-once per scene fast path, analytical damped `spring(k,c[,m])` & `cubic-bezier(...)` easing, `stagger`, Ken Burns camera, centered-shutter linear-light motion blur, scene-aware `--storyboard N` & `--at` Oracle QA, and optional `ffmpeg` stdin piping (`.mp4`/`.webm`/`.gif`; PNG sequences & storyboards need no `ffmpeg`)
- **Reference Scaffold (`probe --scaffold`)**: deterministically infers palette, quiet zones, and editable Picta DSL skeletons (`auto`, `vertical`, `cinema`) with 0 vision tokens
- **Performance & Footprint**: compact stripped single binary (~3.3 MiB, 6 direct Rust crates, no ImageMagick or browser runtime, `panic=abort`, subsetted fallback font, linear-light reusable-buffer Gaussian blur, cached decoded/fitted/filtered/probe/energy layers, parallel `--jobs` batch & motion rendering, automatic `Rgb8` opaque PNGs)

### Measured Release Performance (Apple Silicon)

| Workload | Throughput / Latency | Notes |
| :--- | :--- | :--- |
| Cold single-frame CLI (`demo` / `v06` / `v05`) | **35 – 95 ms** | Includes startup, font init, layout, render & Oracle |
| `stroke=8` / `exposure` / `rim_light` / 8-op darkroom | **2.6× – 8.7× faster** | O(W·H) 2-pass EDT + LUT-fused single-pass color pipe |
| `picta batch` 30× 1280×720 PNG (`palette` + `@auto` + `balance`) | **287 ms (104.5 fps)** | Cached probes/energy maps + `--jobs auto` parallel workers |
| `picta animate` 1280×720 MP4 (multi-scene + Ken Burns + spring) | **34 – 55 fps (1.1–1.8× real-time)** | Layout-once per scene + parallel `ffmpeg` stdin pipe |
| `picta animate --shutter 0.5 --samples 4` (150f = 600 sub-frames) | **6.94 s (21.6 fps)** | Linear-light centered-shutter temporal motion blur |

---

## Deterministic Visual & Aesthetic Oracle

Every `render` / `inspect` call returns compact JSON:
```json
{
  "status": "warning",
  "size": [1200, 630],
  "output": "out.png",
  "diagnostics": [
    {
      "node": "text#10",
      "rule": "text_contrast",
      "severity": "warning",
      "detail": "Contrast 3.45:1 < 4.5:1",
      "fix": "Add | scrim(0.35) on this text, | dim(0.16) on backdrop, or use color=auto."
    }
  ]
}
```

Hard checks (with quantitative `fix` values):
1. **`clipping`** — overflows canvas or explicit parent bounds (computes exact shrunk `size=N`).
2. **`overlap`** — sibling foreground nodes intersect (`>4px²`; computes exact `+Npx` separation).
3. **`text_contrast`** — WCAG 2.1 luminance ratio sampled directly against rendered pixels (computes exact `scrim(0.xx)` / `dim(0.xx)`).
4. **`blank_or_alpha`** — catches solid-color blank outputs or `>99%` transparent canvases.
5. **`missing_glyph`** — catches missing or unrasterizable glyphs instead of drawing boxes (`□□□`).

Advisory aesthetic checks (`severity: "hint"` by default; promoted to `"warning"` via `--strict` / MCP `strict: true`):
6. **`upscale_blur`** — image rendered at `>1.5x` native resolution.
7. **`orphan_line`** — multi-line headline (`>=24px`) or body copy (`>=16px`) ends with a tiny orphan/widow line (suggests `balance`).
8. **`tight_edge`** — foreground text sits too close to canvas edges.
9. **`flat_hierarchy`** — multiple text blocks share nearly identical size and weight.
10. **`cramped_leading`** — multi-line body text (`<=20px`) has tight `line-height < 1.35`.
11. **`font_scale_soup`** — `>=6` distinct font size tiers on a single canvas weaken typographic hierarchy.
12. **`box_in_box`** — nested box-in-box card/badge framing.
13. **`pill_overload`** — `>=3` pill or micro-badge chips cluttering the canvas.
14. **`low_whitespace`** — foreground mass occupies `>68%` of canvas area.

---

## Architecture & Spec

See [DESIGN.md](DESIGN.md) for grammar and architecture details, and [SKILL.md](SKILL.md) for the AI agent quick reference.

## License

MIT — see [LICENSE](LICENSE). The bundled fallback font (`assets/fallback.ttf`, DejaVu Sans) is distributed under the Bitstream Vera / DejaVu permissive license — see [assets/LICENSE-DejaVu.txt](assets/LICENSE-DejaVu.txt).
