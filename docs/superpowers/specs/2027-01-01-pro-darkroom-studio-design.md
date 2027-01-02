# Picta v0.7 Design — Pro Darkroom, Lightweight Photo Substitutes & Studio Darkroom UI

**Date:** 2027-01-01  
**Status:** Superseded (archived — v0.9 trimmed heavy darkroom and browser Studio to focus on the deterministic AI typography & Oracle core)  
**Scope Size:** Project (single-crate multi-module upgrade, zero new dependencies)

---

## 1. Intent & Why

Picta v0.6 already delivers deterministic typography, Flexbox/anchor layout, 29 basic filters, Visual Oracle diagnostics, PNG-embedded DSL recovery, and an interactive browser Studio in a ~3.8 MB pure-Rust binary. However, when composing or retouching real photographs, its image processing still feels like a basic 8-bit CSS/filter stack rather than a professional photo tool:

- Filters run one-by-one in 8-bit premultiplied sRGB, causing highlight clipping, banding, and muddy color shifts (`warmth` is additive RGB; `contrast` is linear sRGB).
- It lacks the core visual building blocks that give **Lightroom**, **DxO PhotoLab**, and **Pixelmator Pro** their unmistakable "finished print" quality: halo-free shadow/highlight recovery, perceptual white balance, HSL per-color tuning, 3-way/2-way split toning, `.cube` 3D LUTs, atmospheric dehaze/microcontrast, chroma-first denoising, reference color matching, projective mockup warping, and localized non-destructive adjustments.
- `picta studio` currently exposes only typography/layout/transform controls — no histogram, no darkroom sliders, and no Before/After split comparison.

**Goal:** Give Picta professional photographic retouching and poster finishing quality by replacing heavy industry machinery (neural models, lens databases, bitmap brush engines) with **ultra-minimal, mathematically sound pure-Rust substitutes**, while preserving Picta's ~4 MB zero-dependency identity and keeping every new parameter purely numeric so a future **Animation** module can interpolate them without rework.

---

## 2. Goals, Non-Goals & Anti-Goals

### Goals
1. **Linear-f32 fused darkroom pipeline** (`src/darkroom.rs`): consecutive darkroom filters execute in a single floating-point buffer without 8-bit intermediate quantization.
2. **Two tiny shared math primitives** powering the majority of pro effects:
   - **Fast Guided Filter** (O(N) box-filter based, He & Sun 2015): powers halo-free `highlights`/`shadows`, DxO-style `clarity` and `dehaze`, YCbCr `denoise`, and feathered studio `auto_cutout`.
   - **OkLab / OkLCh + Linear sRGB kernel**: powers perceptual `wb` (temp/tint), 8-band `hsl`, `split_tone`, `color_match("ref.jpg")`, and `auto_tone`.
3. **High-leverage standalone primitives**: standard `.cube` 1D/3D LUT loader + 5 built-in zero-asset film/editorial `look(...)` presets, monotone cubic `curve(...)`, parametric Brown-Conrady `lens(...)`, projective homography `perspective(...)` for Pixelmator-style mockups, and parametric local masks (`mask_radial`, `mask_linear`, `mask_luma`, `mask_skin`) on `adjust` layers.
4. **Deterministic AI photo diagnosis in `picta probe`**: expose histogram/exposure/color-cast/haze metrics and a ready-to-use `suggested_adjust` DSL line so AI agents can grade photos accurately with 0 vision tokens.
5. **Interactive Studio Darkroom (`src/studio.rs` + `src/studio.html`)**: add a `Darkroom` tab with live RGB/Luma histogram, `Auto Tone` + `Look` selector, core sliders synced directly to the document's `adjust` DSL line, and a draggable Before/After split comparator.

### Non-Goals (Explicitly Deferred)
- **Animation module**: Deferred to a separate future project. No timeline, keyframe parser, or video encoder scaffolding is added now; all new DSL parameters are plain numeric values so future `f(t)` interpolation works naturally.
- **Camera RAW decoding** (ARW/CR3/NEF/DNG): Out of scope; Picta continues operating on decoded PNG/JPEG/WebP inputs.
- **Neural/ML models** (DeepPRIME-class AI denoise, complex-background hair matting, AI super-resolution): Out of scope for the core binary. Complex cutouts continue using the existing `mask_img("mask.png")` seam.
- **Bitmap paint/brush mask engine**: Replaced by parametric Lightroom-style masks (`mask_radial`, `mask_linear`, `mask_luma`, `mask_skin`).

### Anti-Goals (Failure Modes to Avoid)
- Adding external crates or runtime dependencies to `Cargo.toml`, or pushing the stripped release binary noticeably above ~4.2 MB.
- Breaking visual backward compatibility on existing v0.6 `.picta` examples or Oracle checks.
- Making Studio Darkroom state diverge from the DSL text (DSL must remain the single source of truth so PNG `picta_dsl` embedding, `save`, `watch`, and `tweak` all stay consistent).
- Introducing sluggish interactive lag (>150 ms per Studio render at typical poster sizes ~1000–1500px).

---

## 3. Constraints

- **Pure Rust, zero new crates**: `Cargo.toml` dependencies stay unchanged (`taffy`, `tiny-skia`, `cosmic-text`, `image`, `serde`, `serde_json`).
- **Deterministic & cross-platform**: Identical pixel output across macOS/Linux/Windows; no GPU/Metal/WebGL/FFI required.
- **Binary footprint**: Keep stripped release binary `<= 4.2 MB` (currently ~3.8 MB).
- **Performance**: Fast Guided Filter uses internal spatial subsampling (factor 2–4x when `max(w, h) > 640` and radius `>= 8`) with bilinear upsampling of linear coefficients `(a, b)` so a full darkroom stack completes in ~15–60 ms on a 1200×1600 image.
- **Ponytail discipline**: Favor small, shared, boring math primitives over per-filter boilerplate; avoid adding HTTP routes or abstractions where existing mechanisms suffice.

---

## 4. Approaches Considered

| Approach | Summary | Trade-offs |
| :--- | :--- | :--- |
| **A: Pure Darkroom Core + Probe Only** | Add `src/darkroom.rs` (linear-f32 fused pipeline, Guided Filter, OkLab, `.cube` LUT, `perspective`, parametric local masks) + `probe` tone diagnosis. Leave `picta studio` unchanged. | Smallest diff and zero frontend work, great for CLI/AI automation, but humans still cannot drag darkroom sliders or visually compare Before/After in Studio. |
| **B: Pure Darkroom Core + Studio Darkroom Panel (Picked)** | Everything in Approach A, plus a lightweight `Darkroom` tab in `src/studio.html` (live RGB/Luma histogram, `Auto Tone`, film `Look`, core sliders synced to the DSL `adjust` line) and a draggable Before/After split view powered by an optional `compare` flag on existing `/api/render`. | Unifies both workflows ("AI auto-grades via `probe`/DSL" and "human refines in 10 seconds with Lightroom/Pixelmator feel") while staying ~4 MB pure Rust, cross-platform, and zero-dep. Only adds modest HTML/JS inside `src/studio.html`. |
| **C: Approach B + macOS Vision Native Cutout Bridge** | Approach B plus an optional platform-specific CLI command invoking macOS Vision for complex foreground hair matting. | Stronger complex-scene cutout out of the box, but introduces OS-specific code paths and external invocation complexity. Unnecessary now because `mask_img` already provides a clean seam for any external mask generator. |

**Decision:** **Approach B** (selected by user). It captures the highest visual and ergonomic return across Lightroom, DxO, and Pixelmator Pro within Picta's lightweight single-binary constraint, while keeping complex AI matting cleanly decoupled via `mask_img`.

---

## 5. Architecture & Design Details

### 5.1 New Module: `src/darkroom.rs`

All photographic color science, local tone algorithms, LUT loading, geometric mockup warping, and photo tone metrics live in `src/darkroom.rs` (keeping `src/render.rs` focused on layout painting and compositing).

#### Fused Linear-f32 Buffer (`LinearImage`)
- Representation: `struct LinearImage { w: u32, h: u32, rgba: Vec<[f32; 4]> }` storing **unpremultiplied linear RGB** (unclamped `>= 0.0` during intermediate steps to preserve highlight headroom) and straight alpha `[0.0, 1.0]`.
- Exact IEC 61966-2-1 sRGB ↔ Linear transfer (with fast lookup table for `u8 -> f32` decode).
- **Filter-pipe fusion in `src/render.rs`**:
  - `apply_filter_pipe(pm: &mut Pixmap, filters: &[Filter], base_dir: &Path)` scans `filters` left-to-right.
  - Consecutive **darkroom-class filters** are batched into a single `Pixmap -> LinearImage -> [ops...] -> Pixmap` round-trip.
  - Geometric/compositing filters (`round`, `mask`, `mask_img`, `frame`, `perspective`, `lens`, `auto_cutout`, `motion_blur`, `chromatic`, `halftone`, `chroma_key`, `rim_light`, `fill_img`, `blur`, `fade`) flush any active `LinearImage` run first, operate on `Pixmap` (or directly on RGBA buffer), and allow subsequent darkroom filters to start a fresh fused run.
  - **Backward compatibility for existing v0.6 filters**: `contrast`, `saturate`, `warmth`, `vibrance`, `levels`, `vignette`, `grain`, `duotone`, `gradient_map`, `grayscale`, `dim`, `tint`, `opacity` retain their v0.6 visual response curves (avoiding regressions on existing `.picta` examples), while benefiting from f32 precision when fused with other darkroom steps.

#### Shared Primitive 1: Fast Guided Filter
- `guided_filter_gray(guide: &[f32], src: &[f32], w: usize, h: usize, radius: usize, eps: f32) -> Vec<f32>`
- Uses O(N) separable sliding-window box filter (`box_mean_h` + `box_mean_v`).
- When `w.max(h) > 640 && radius >= 8`, downsamples `guide` and `src` by factor `s = 2` (or `4` for `>1600px`), computes linear coefficients `a`, `b` at low resolution, and bilinearly upsamples `a`, `b` to compute `q = a * guide + b` at full resolution.
- Powers 5 features:
  1. **`highlights(amt)` / `shadows(amt)`**: Extract edge-preserving luminance illumination base `L_base = guided_filter(L, L, r ~ 4% of min_dim, eps=0.02)`. Modulate exposure gain smoothly as a function of `L_base` (highlights affect upper tonal band, shadows affect lower tonal band with smooth rolloff so true black stays anchored), preserving detail ratio `L / L_base` so edges never halo.
  2. **`clarity(amt)`**: Extract medium-radius base `L_base` (`r ~ 2.5% of min_dim`, `eps=0.015`). Add midtone-weighted local detail `detail = (L - L_base) * midtone_weight(L)` scaled by `amt`, modulating RGB proportionally to preserve hue.
  3. **`dehaze(amt)`** (DxO ClearView substitute): Compute local dark channel (minimum across RGB in small patch via separable min filter), estimate atmospheric light `A` from top 0.1% brightest dark-channel pixels, compute raw transmission `t_raw = 1 - omega * dark_channel`, refine `t` with Guided Filter (`eps=0.001`), recover `J = (I - A) / max(t, t0) + A` blended by `amt` (negative `amt` adds soft atmospheric haze).
  4. **`denoise(strength, luma)`** (DxO lightweight substitute): Convert sRGB to YCbCr; apply Guided Filter guided by `Y` strongly to `Cb`/`Cr` (`eps` scaled by `strength`, removing color blotches cleanly) and gently to `Y` (`luma`, default `strength * 0.35`, preserving sharp edges).
  5. **`auto_cutout(tolerance, feather)`** (studio/solid-backdrop cutout): Estimate background color from perimeter pixels (median of 4 borders), compute perceptual OkLab color distance + border-seeded flood fill to avoid punching holes inside the subject, then refine the binary foreground mask with Guided Filter guided by image luma for soft, anti-aliased edges + subtle edge despill.

#### Shared Primitive 2: OkLab / OkLCh Color Kernel
- Standard Björn Ottosson `linear_srgb_to_oklab`, `oklab_to_linear_srgb`, and polar `OkLCh` `(L, C, h_deg)` helpers.
- Powers 5 features:
  1. **`wb(temp, tint)`**: Shifts OkLab `b` (blue↔yellow, `temp ∈ [-1, 1]`) and `a` (green↔magenta, `tint ∈ [-1, 1]`) weighted by luminance rolloff at pure black/white so specular whites and deep blacks stay clean.
  2. **`hsl(band, dh, ds, dl)`**: Smooth raised-cosine angular weight centered on 8 standard hue bands (`red=25°`, `orange=55°`, `yellow=95°`, `green=142°`, `aqua=195°`, `blue=255°`, `purple=305°`, `magenta=345°` in OkLCh) — or numeric hue center in degrees — adjusting `h += dh`, `C *= (1 + ds)`, `L += dl * 0.25 * weight` with chroma-safe gamut clamp.
  3. **`split_tone(#shadow, #highlight[, balance[, strength]])`**: Computes smooth shadow weight `w_s` and highlight weight `w_h` shifted by `balance ∈ [-1, 1]`, and adds the target colors' OkLab `(a, b)` chroma components scaled by `strength` while preserving luminance `L` (preventing muddy blacks or tinted whites).
  4. **`color_match("ref.jpg"[, strength])`** (Pixelmator ML Match Colors substitute): Computes per-channel mean & standard deviation of `(L, a, b)` in OkLab on both source (opaque pixels) and reference image (downsampled to `<=256px` for speed), applies clamped Reinhard transfer `c' = (c - μ_s) * clamp(σ_r / σ_s, 0.4, 2.5) + μ_r`, and blends by `strength` (default `0.75`).
  5. **`auto_tone([strength])`** (Pixelmator ML Enhance substitute): Uses the shared `analyze_tone` function (same logic as `probe`) to derive target exposure EV, black/white stretch, white-balance neutralization, shadow lift, and mild clarity/dehaze, then applies them scaled by `strength` (default `0.75`).

#### Standalone High-Leverage Primitives
1. **`.cube` LUT Loader (`lut("path.cube"[, strength])`)**:
   - Parses standard Adobe/DaVinci `.cube` files (`TITLE`, `DOMAIN_MIN`, `DOMAIN_MAX`, `LUT_1D_SIZE`, `LUT_3D_SIZE`, RGB triples, `#` comments).
   - Evaluates 3D LUTs using **tetrahedral interpolation** (smoother gradients than trilinear, ~25 lines of math) in sRGB domain, blended by `strength ∈ [0, 1]`.
2. **Built-in Zero-Asset Film / Editorial Looks (`look(name[, strength])`)**:
   - 5 procedural presets composed from the darkroom primitives above (zero binary asset bloat):
     - `portra` — warm golden skin/orange bias, lifted matte black point (`0.03`), soft highlight rolloff, mild warm split-tone, fine micro-grain.
     - `chrome` — Fuji Classic Chrome feel: desaturated cool greens/blues, rich neutral shadows, crisp midtone contrast, subtle warm highlights.
     - `cinestill` — cool cyan/teal shadows, warm amber highlights, subtle contrast punch.
     - `noir` — high-clarity monochrome with red-channel skin luminance weight, deep S-curve, subtle vignette & grain.
     - `clean` — crisp commercial neutral: balanced microcontrast, mild dehaze, subtle vibrance, neutral whites.
3. **Tone Curve (`curve([channel,] x0:y0, x1:y1, ...)`)**:
   - Optional leading channel (`rgb`, `r`, `g`, `b`; default `rgb`), followed by 2–16 control points in `0..1`.
   - Builds a 256-entry (or evaluated-in-f32) **Fritsch-Carlson monotone cubic Hermite spline** (never overshoots/oscillates like naive cubic splines).
4. **Parametric Lens Correction (`lens(k1[, ca])`)**:
   - Brown-Conrady single-term radial distortion `r_src = r * (1 + k1 * r²)` with auto-zoom scale factor so corners never reveal empty black wedges, bilinear sampled.
   - Optional `ca` (`-2.0..2.0` px): scales R and B sampling radii slightly relative to G to cancel lateral chromatic aberration fringes.
5. **Projective Homography Mockup Warp (`perspective(x0,y0, x1,y1, x2,y2, x3,y3)`)**:
   - Solves the 8×8 linear system mapping unit/pixel quad `(TL, TR, BR, BL)` to destination quad inside the node's bounding box (coordinates `0..1` if all `<= 1.0`, otherwise pixels).
   - Inverse-maps destination pixels with bilinear filtering + 1px edge anti-aliasing alpha ramp so posters/UI screenshots drop seamlessly onto angled laptop screens, books, billboards, or frames.

---

### 5.2 Parametric Local Masks (Non-Destructive Local Retouching)

Instead of a bitmap brush engine, Picta supports **Lightroom-style parametric masks** as filters on `adjust` layers (and combinable via intersection):

- `mask_radial(cx, cy, rx, ry[, feather[, invert]])` — normalized `0..1` center `(cx, cy)` and radii `(rx, ry)`, smoothstep feather (default `0.35`), optional `invert` flag.
- `mask_linear(x0, y0, x1, y1)` — normalized `0..1` gradient line (`1.0` on the `(x0, y0)` side, smoothstep to `0.0` at `(x1, y1)`).
- `mask_luma(low, high[, feather])` — selects pixels whose luminance falls in `[low, high]` with smoothstep feather (default `0.12`).
- `mask_skin([feather])` — selects human skin tones via smooth OkLCh hue (`25°..65°`), chroma (`0.03..0.18`), and luminance (`0.2..0.88`) window.

**Execution semantics:**
- On `NodeKind::Adjust`: when an `adjust` node contains one or more local mask filters (`mask_radial`, `mask_linear`, `mask_luma`, `mask_skin`, or existing `mask_img`), `paint_node`:
  1. Computes the combined mask `m(x, y) ∈ [0, 1]` from the **pre-adjustment** canvas (multiplying multiple masks together).
  2. Runs the remaining non-mask filters on a cloned buffer (or fused `LinearImage`) to produce `graded`.
  3. Blends per pixel: `out = lerp(original, graded, m(x, y))`.
- When an `adjust` node has no mask filters, it operates in-place on `target` with zero extra allocation (preserving v0.6 fast path).
- On regular nodes (`img`, `rect`, `col`, `row`, `text`): `mask_radial`, `mask_linear`, `mask_luma`, and `mask_skin` modulate the node's own alpha channel (`alpha *= m(x, y)`), matching existing `mask(...)` and `mask_img(...)`.

Example DSL using the new darkroom + local mask + mockup primitives:
```text
canvas poster #0f1115
  img "assets/portrait.jpg" fit=cover focus=auto | auto_tone(0.6) | shadows(0.3) | highlights(-0.4) | clarity(0.2) | look(portra, 0.7)
  # Local sky darkening without touching the subject
  adjust | mask_linear(0.5, 0.0, 0.5, 0.45) | exposure(-0.45) | dehaze(0.25)
  # Subtle skin-only softening
  adjust | mask_skin() | denoise(0.35, 0.35)
  text "静物与光" @bottom-left margin=64 size=68 serif light color=#f5f3ef
```

---

### 5.3 Photographic Tone Diagnosis in `picta probe` (`src/probe.rs`)

Extend `ProbeReport` with a compact deterministic `tone: ToneReport` field (computed on the existing 180px analysis thumbnail — `<1 ms` overhead, 0 vision tokens):

```json
"tone": {
  "mean_luma": 0.31,
  "p02_luma": 0.06,
  "p98_luma": 0.84,
  "shadow_clip_pct": 0.4,
  "highlight_clip_pct": 1.2,
  "cast_temp": -0.14,
  "cast_tint": 0.02,
  "haze_score": 0.24,
  "issues": ["underexposed", "cool_cast", "hazy"],
  "suggested_adjust": "adjust | exposure(0.35) | shadows(0.22) | wb(0.14, 0.0) | dehaze(0.25)"
}
```

- `analyze_tone` lives in `src/darkroom.rs` and is shared by both `probe` and the `auto_tone` filter so AI diagnosis and one-click auto-enhancement always agree.
- `probe --scaffold` does **not** forcibly alter already well-exposed photos; when `issues` is non-empty, it includes the suggested `adjust | ...` line as a commented or active starting point so agents can apply or tune it directly.

---

### 5.4 Studio Darkroom Panel & Before/After Split (`src/studio.rs` + `src/studio.html`)

#### Backend (`src/studio.rs`) — Zero New HTTP Routes
- Reuse existing `POST /api/render`, `GET /api/state`, and `POST /api/tweak`.
- Add `histogram: { r: [u16; 64], g: [u16; 64], b: [u16; 64], l: [u16; 64] }` to `render_json_payload` (computed in one fast pass over the rendered `Pixmap`, normalized `0..1000`).
- Accept optional `compare: bool` in `POST /api/render`:
  - When `compare: true`, render a second in-memory pass with a helper `strip_darkroom_for_before(&doc)` that drops `NodeKind::Adjust` nodes and darkroom-class filters on `img` nodes (preserving layout, crops, typography, and geometric masks), returning `before_png_b64` alongside `png_b64`.
  - When `compare: false` (default), skip the second pass completely (zero latency cost during normal editing).

#### Frontend (`src/studio.html`)
1. **New 3rd Right-Sidebar Tab: `Darkroom`** (alongside `Inspector` and `DSL Source`):
   - **Live RGB + Luma Histogram** (`<canvas>` 316×76px, dark translucent channel curves).
   - **Quick Controls**:
     - `Auto Tone` toggle button (adds/removes `auto_tone(0.75)`).
     - `Look` `<select>` (`None`, `Portra`, `Chrome`, `CineStill`, `Noir`, `Clean`) + `Strength` slider.
     - `Reset Darkroom` button.
   - **Core Darkroom Sliders** (grouped into *Light*, *Color*, *Detail*):
     - Light: `Exposure` (`-2..2`), `Highlights` (`-1..1`), `Shadows` (`-1..1`), `Whites` (`-1..1`), `Blacks` (`-1..1`)
     - Color: `Temp` (`-1..1`), `Tint` (`-1..1`), `Vibrance` (`-1..1`), `Saturate` (`0..2`)
     - Detail: `Clarity` (`-1..1`), `Dehaze` (`-1..1`), `Denoise` (`0..1`), `Sharpen` (`0..1.5`), `Grain` (`0..0.1`)
   - **DSL Single-Source-of-Truth Sync**:
     - Darkroom sliders read from and write back to the document's **bottom-most unmasked global `adjust | ...` line** on page 1 (before any `---` page break; creating one at the end of page 1 if absent, removing it cleanly if all values return to default, and preserving any extra manual filters like `curve(...)`, `hsl(...)`, or `lut(...)` on that line).
     - Slider `input` events debounce render calls (~60 ms) for smooth visual feedback; `change` commits immediately.
2. **Before / After Split Comparator**:
   - Top toolbar `Compare` toggle button (hotkey `\`).
   - When active, requests `compare: true` and overlays `before_png_b64` inside `.canvas-box` clipped by a draggable vertical divider (`0%..100%`, default `50%`) with subtle `BEFORE` / `AFTER` corner pills. Dragging the split handle disables layer hit-testing while active so the two interactions never collide.

---

## 6. Verification & Self-Check Plan

Because non-trivial pixel math can silently clip, invert, or cause NaNs, implementation must include deterministic runnable checks (`cargo test`):
1. **Color round-trip & identity checks**: sRGB ↔ Linear ↔ OkLab ↔ OkLCh round-trip error `< 1e-4`; neutral parameters (`exposure(0)`, `highlights(0)`, `shadows(0)`, `clarity(0)`, `dehaze(0)`, `wb(0,0)`, `hsl(red,0,0,0)`, `curve(0:0,1:1)`, `lens(0)`, `perspective(0,0,1,0,1,1,0,1)`) preserve pixels within `±1` LSB.
2. **Directional math checks**: `exposure(+1)` brightens mid-gray predictably; `shadows(+0.6)` lifts dark region while keeping bright sky stable; `dehaze(+0.5)` increases contrast on a synthetic hazy gradient; `denoise(0.8)` reduces synthetic chroma noise variance while preserving a sharp step edge; `.cube` 3D LUT parser handles identity and channel-swap LUTs; `color_match` shifts source mean OkLab toward reference; `perspective` maps quad corners accurately; `mask_linear`/`mask_radial` leave masked-out half untouched.
3. **Backward-compatibility & performance checks**: All existing `examples/*.picta` render cleanly with zero regressions; `probe` returns valid `tone` JSON; release binary stays `<= 4.2 MB`.
4. **Visual showcase verification**: Add a new `examples/v07_pro_darkroom.picta` showcasing darkroom grading, local sky mask, film look, and perspective mockup, inspected visually.

---

## 7. Left to the Builder

The following details are intentionally left to the implementation plan / builder's judgment:
- Exact internal epsilon / radius scaling constants for `guided_filter`, `dehaze` dark-channel patch size, and the 5 built-in `look(...)` recipe curves (tune visually against real photos in `examples/assets/`).
- Whether `dsl.rs` parses `wb(temp, tint)` with optional second arg or also accepts aliases `temp(v)` / `tint_wb(v)` (recommend keeping `wb(temp[, tint])` as primary canonical form to stay minimal; Studio emits `wb(temp, tint)`).
- Exact Studio CSS styling of the histogram canvas, slider density, and Before/After divider handle.
- Updating `README.md`, `DESIGN.md`, and `SKILL.md` to document the new v0.7 darkroom filters and `probe` `tone` output once implementation passes tests.
