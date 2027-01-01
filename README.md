# Picta

A **~3.6 MB, zero-dependency, pure-Rust 2D typography, pro darkroom & motion timeline engine** with a deterministic **Visual & Aesthetic Oracle** — built for AI coding agents.

Image generators excel at lighting and texture, but break Chinese/Latin typography and require re-rolling on every text edit. Picta is the deterministic **typography & finishing layer**: pass a real photograph or clean backdrop, compile a compact indent+pipe DSL into PNG/JPG/WebP in milliseconds, and get a `<200`-token diagnostic JSON so agents self-correct without guessing pixel coordinates.

![Picta Editorial Photo Poster](examples/editorial_photo_poster.png)

---

## Why Picta?

| Approach | Footprint | Layout & Typography | AI Self-Correction |
| :--- | :--- | :--- | :--- |
| **ImageMagick CLI** | ~100 MB+ external delegates | Manual pixel math & fragile `-gravity` stack | Silent visual failures |
| **Headless Chromium** | ~300 MB+ browser runtime | Full CSS (heavy cold start) | Requires vision-model screenshots |
| **Raw SVG** | Lightweight | No auto-wrap / no Flexbox (blind `x,y` guessing) | Clipping & overlap unseen |
| **Picta** | **~3.6 MB single binary** | **`taffy` Flexbox + print & kinetic typography (`serif`, `vertical`, `pangu`, `skew`, `color=grad(...)`, `outline`) + 3-layer cutout compositing (`chroma_key`, `mask_img`, `rim_light`, `radial`, `glow`) + `qr` / `seal`** | **Deterministic pixel, WCAG & aesthetic JSON oracle + `--autofix`** |

![Picta v0.8 Motion Timeline Promo Storyboard](examples/v08_picta_promo_storyboard.png)

![Picta v0.7 Pro Darkroom & Perspective Mockup](examples/v07_pro_darkroom.png)

![Picta v0.5 F1 Night Race Champion Poster](examples/v05_f1_champion.png)

![Picta v0.4 Commercial & Print Poster](examples/v04_poster_showcase.png)

![Picta Explore 4 Directions](examples/v04_explore_sheet.png)

---

## Installation Guide / 安装指南

Requires Rust (`rustc` / `cargo`, 1.75+). No ImageMagick, no Node.js, no headless browser.

### Option 1: Install directly from GitHub (Recommended)
```bash
cargo install --git https://github.com/90574/picta
picta --help
```

### Option 2: Build from source
```bash
git clone https://github.com/90574/picta.git
cd picta
cargo build --release
# Binary: target/release/picta (~3.6 MB with subsetted DejaVu Sans fallback)

# Optional: install into ~/.cargo/bin
cargo install --path .

# Optional bare build without embedded fallback font (~3.5 MB):
cargo build --release --no-default-features
```

### Quick CLI Check
```bash
# Render a multi-scene promo video (with video clips, transitions & multi-track audio) to MP4 — or audit all scenes in 1 storyboard PNG!
picta render examples/v08_picta_promo.picta --storyboard 4 -o storyboard.png --strict
picta render examples/v08_picta_promo.picta -o promo.mp4 --fps 30 --open

# Render and auto-open (or live-refresh) Picta Studio in your browser — zero terminal tweaking needed!
picta render examples/v05_f1_champion.picta -o out.png --strict --open

# Or drag ANY Picta-exported .png back into Picta Studio to recover all editable layers (embedded picta_dsl metadata)
picta studio out.png

# Surgical CLI micro-edits without opening a browser or rewriting the whole file
picta tweak examples/v05_f1_champion.picta --set text#4.size=96 --nudge text#4=0,12 -i -o out.png --strict

# Live file-save hot-reload loop for editor split-screen workflows
picta watch examples/v05_f1_champion.picta -o out.png --strict

# Render a poster at 2x Retina JPEG with --autofix and --strict Oracle
picta render examples/v04_poster_showcase.picta -o out.jpg --scale 2 --quality 85 --autofix --strict

# Export one vertical-CJK poster across multiple platform aspect ratios at once (+ contact sheet)
picta render examples/showcase_vertical_poster.picta -o out.png --presets poster,og,square --contact-sheet sheet.png --strict

# Explore 4 distinct editorial directions from a single photo + title in ~100 ms
picta explore examples/assets/arch_light.jpg --title "静光与器物" --subtitle "2026秋季器物展 · 京都" -o explore.png

# Data-driven batch rendering from CSV or JSONL template variables ({{title}}, {{ep}})
picta batch cover.picta --data episodes.jsonl --out-dir out/ --pattern "{_index}.jpg" --quality 85 --contact-sheet sheet.png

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
Picta exposes **5 minimal tools** (`render`, `inspect`, `probe`, `explore`, `tweak`) over synchronous stdio JSON-RPC 2.0 (pass `--root /path/to/workspace` to enforce a directory sandbox):
```json
{
  "mcpServers": {
    "picta": {
      "command": "picta",
      "args": ["mcp"]
    }
  }
}
```
*(If `picta` is not on your `PATH`, replace `"picta"` with the absolute path to `target/release/picta`.)*

MCP tool signatures:
- `probe({ path, base_dir?, scaffold?: true | "auto" | "vertical" | "cinema" })` — deterministic palette + 3×3 quiet zones + optional editable DSL scaffold (0 vision tokens).
- `explore({ path, title, subtitle?, output, base_dir?, preset?, quality? })` — renders 4 distinct directions into a 2×2 numbered contact sheet and returns all 4 editable DSLs.
- `inspect({ dsl, base_dir?, preset?, vars?, scale?, autofix?, strict? })` — layout boxes (with source line numbers) + Oracle diagnostics in memory.
- `tweak({ dsl, sets?, nudges?, output?, base_dir?, preset?, strict? })` — surgically patch node properties or nudge positions by node ID without regenerating the full DSL.
- `render({ dsl, output, debug_output?, base_dir?, preset?, vars?, scale?, quality?, autofix?, open?, strict? })` — renders PNG/JPG/WebP (embedding `picta_dsl` metadata inside PNGs) + returns diagnostic JSON; pass `open: true` on the final render to pop open or live-refresh Picta Studio automatically without blocking.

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

![Picta AI Slop vs Print Typography](examples/v02_human_vs_ai.png)

- **11 Primitives**: `canvas`, `col`, `row`, `rect`, `img`, `text`, **`icon`** (30 built-in 24×24 icons + custom SVG `path="M..."`), **`sparkline`**, **`bar`**, pure-Rust scannable **`qr`**, traditional vermilion **`seal`**, and global non-destructive **`adjust`** layers
- **Multi-Scene Motion Timeline, Video Clips & Audio (`timeline`)**: declarative `scene ["Name"] <dur> [transition=fade|push-*|wipe-*|zoom-*] [camera=zoom|pan]`, `video "clip.mp4" trim=.. speed=..`, `audio "bgm.mp3" at=.. fade-in=.. fade-out=..`, `in=t0..t1`, `anim=rise|fade|slide-*|zoom|reveal-*|typewriter` (analytic `spring`, `expo-out`, `back-out`), generic property/filter animation `prop=(a->b @ t0..t1, ease)`, `std::thread::scope` multi-core rendering piped straight to `ffmpeg` (`.mp4`/`.webm`/`.gif`) + optional `--motion-blur` + `--storyboard N` AI QA + Web Studio **Multi-Track Timeline Editor** (draggable scene/layer/audio bars, `⌘Z` undo/redo, draft MP4 `<video>` preview with synced audio)
- **Zero-External-App & Zero-Terminal Fine-Tuning**: **`picta render --open`** (or MCP `open: true` / `PICTA_OPEN=1`) non-blockingly opens or live-refreshes a single-instance **`picta studio`** tab (`127.0.0.1:7331`, synced `.picta` + output image saves, **Darkroom tab with live RGB/Luma histogram, film looks, sliders & draggable Before/After split comparator**, 30-min idle auto-exit), every exported PNG embeds its **`picta_dsl` `iTXt` metadata** for ComfyUI-style drag-and-drop layer recovery, plus **`picta tweak`** and **`picta watch`**
- **10 Canvas Presets & Production Export**: `og`, `xhs`, `bili`, `square`, `story`, `poster`, `portrait`, `wechat`, `banner`, `a4` — plus one-command `--presets`, Retina `--scale 2`, JPEG `--quality`, PNG/JPG/WebP auto-encoding, multi-page `---` decks + `--contact-sheet`, `{{var}}` templates, `picta batch` (CSV/JSONL), `picta explore` (2×2 4-direction sheet), and `--autofix`
- **Smart Composition**: `taffy` Flexbox + 10 explicit anchors + 5 smart auto-avoidance anchors (`@auto`, `@auto-top/bottom/left/right`) + saliency-aware `img focus=auto` cover cropping
- **Image-Harmonized Palette**: `palette(dominant|accent|dark|light[, alpha])` pulls cohesive surface & accent tokens directly from the photograph into any color slot
- **Print, Kinetic & Display Typography**: automatic **Pangu CJK-Latin micro-spacing** (opt-out `raw`), `vertical` right-to-left CJK columns, `serif`, multi-level `weight`, `tracking`, `balance`, metallic/gradient text `color=grad(...)`, photo-filled clipping mask `fill_img(...)`, sibling `clip-prev`, hollow/stroked `outline` / `stroke`, 11 blend modes (`multiply`, `screen`, `overlay`, `soft-light`, `difference`, `color-dodge`, etc.), `rotate`, `skew`, `scale-x`, `decorative` edge-bleeding depth layers, inline `**accent**` & `==highlight==`, `color=auto`, `fit`, and `| scrim(auto)`
- **Pro Darkroom, Compositor & Mockup Filters (50+ filters, Fused Linear-f32 Pipeline)**:
  - **Lightroom-class Tone & Color**: `exposure(ev)`, halo-free Guided-Filter `highlights` / `shadows`, `whites` / `blacks`, OkLab `wb(temp, tint)`, monotone cubic `curve(...)`, 8-band OkLCh `hsl(band, dh, ds, dl)`, `split_tone(#sh, #hi, bal, str)`, standard `.cube` 1D/3D **`lut("film.cube")`** (tetrahedral interpolation), and 5 zero-asset **`look(portra|chrome|cinestill|noir|clean)`** presets
  - **DxO-class Clarity & Optical**: Dark-Channel + Guided-Filter `dehaze`, local microcontrast `clarity`, YCbCr chroma-first `denoise`, parametric Brown-Conrady `lens(k1, ca)`
  - **Pixelmator-class Matching, Cutout & Mockups**: OkLab Reinhard **`color_match("ref.jpg")`**, deterministic **`auto_tone`**, studio **`auto_cutout`**, and projective homography **`perspective(x0,y0, x1,y1, x2,y2, x3,y3)`**
  - **Parametric Local Masks** (on `adjust` for non-destructive local retouching, or on nodes for alpha masking): `mask_radial`, `mask_linear`, `mask_luma`, `mask_skin`, `mask_img`
  - **Classic Compositor**: `grad(...)`, `radial(...)`, `blur`, `dim`, `tint`, `opacity`, `round`, `grayscale`, `fade`, `glass`, `shadow`, `grain`, `duotone`, `vignette`, `contrast`, `saturate`, `warmth`, `vibrance`, `levels`, `sharpen`, `fill_img`, `mask`, `chroma_key`, `rim_light`, `motion_blur`, `chromatic`, `halftone`, `gradient_map`, `glow`, `frame`, `scrim`
- **Reference Scaffold & Tone Diagnosis (`probe --scaffold`)**: deterministically infers palette, quiet zones, photographic `tone` issues (`underexposed`, `hazy`, `cool_cast`, `flat_contrast`) + `suggested_adjust`, and editable Picta DSL skeletons (`auto`, `vertical`, `cinema`)
- **Performance & Footprint**: **~3.6 MB** stripped binary (`panic=abort`, subsetted fallback font, minimal `taffy`/`tiny-skia` features); multi-core `rayon` Linear-f32 darkroom, fast vectorized OkLab `cbrt`, O(N) Kovesi 3-pass blur/shadow, ROI-cropped local masks, cached fitted & filtered layers, automatic `Rgb8` opaque PNGs, and persistent multi-core timeline workers with O(1)-RAM streaming video decode (**~50 ms** typographic cards, **~280 ms** 1200×800 full darkroom+perspective, **~1.6 s** 4K 3600×2400, **30+ fps** real-time 720p30 MP4 export on Apple Silicon)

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
7. **`orphan_line`** — multi-line headline ends with a tiny orphan line (suggests `balance`).
8. **`tight_edge`** — foreground text sits too close to canvas edges.
9. **`flat_hierarchy`** — multiple text blocks share nearly identical size and weight.
10. **`box_in_box`** — nested box-in-box card/badge framing.
11. **`pill_overload`** — `>=3` rounded pill badges cluttering the canvas.
12. **`low_whitespace`** — foreground mass occupies `>68%` of canvas area.

---

## Architecture & Spec

See [DESIGN.md](DESIGN.md) for grammar and architecture details, and [SKILL.md](SKILL.md) for the AI agent quick reference.

## License

MIT — see [LICENSE](LICENSE). The bundled fallback font (`assets/fallback.ttf`, DejaVu Sans) is distributed under the Bitstream Vera / DejaVu permissive license — see [assets/LICENSE-DejaVu.txt](assets/LICENSE-DejaVu.txt).
