# Picta v0.8 Design — Animation Engine, Video Clips, Multi-Track Audio & Studio Timeline

**Date:** 2027-01-01  
**Status:** Superseded (archived — timeline/video/ffmpeg removed to preserve Picta's pure-Rust static 2D core; belongs in a separate project)  
**Scope Size:** Project (multi-module feature addition, zero new Rust dependencies)

---

## 1. Intent & Why

Picta v0.7 already compiles compact DSL into high-craft typography, layouts, and Linear-f32 pro darkroom stills in a ~4.2 MB pure-Rust binary. Rendering video/motion via Headless Chromium (Remotion / Puppeteer) incurs heavy browser cold starts, slow DOM/CSS frame capture, and verbose React boilerplate that LLMs frequently break.

Because Picta's renderer is already a stateless, deterministic pure-Rust function (`DSL -> layout -> tiny-skia Pixmap`) with cached image decoding, evaluating a timeline across `std::thread::scope` worker threads and piping raw RGBA frames directly to `ffmpeg` unlocks **10–30× faster video rendering** with zero new Rust crate dependencies.

**Target workflow:**
1. **AI authors compact motion DSL** (~20–40 lines for a complete multi-scene promo video) combining still assets, kinetic typography, v0.7 darkroom grading, trimmed `.mp4/.mov` video clips, transitions, and multi-track audio/SFX.
2. **Human refines pacing visually in Web Studio**: scrub the playhead, drag scene/layer/audio bars on a multi-track timeline to adjust start times and durations (with full `⌘Z` undo/redo), preview full-FPS video+audio playback, and export MP4/WebM/GIF.
3. **AI self-corrects deterministically** via `--storyboard N`, which renders sampled scene frames into a labeled contact sheet PNG and runs Picta's Visual Oracle across timestamps.

---

## 2. Goals, Non-Goals & Anti-Goals

### Goals
1. **Declarative multi-scene `timeline` DSL** (100% backward-compatible with existing static `canvas` files):
   - Sequential `scene ["Name"] <dur> [transition=...] [camera=...]` blocks.
   - Layer visibility windows (`in=t0..t1`), zero-reflow sub-pixel transforms (`tx`, `ty`, `scale`, `alpha`, `reveal`), concise motion presets (`anim=...`, `exit=...`), and generic property interpolation (`prop=(a->b @ t0..t1, ease|spring)`).
   - Native `video "clip.mp4"` nodes (`trim`, `speed`, `loop`, `vol`) supporting all existing `img` layout/frame/perspective/darkroom filters.
   - Global and scene-relative `audio "track.mp3"` nodes (`at`, `trim`, `vol`, `fade-in`, `fade-out`, `loop`).
2. **Fast multi-core pure-Rust rendering + `ffmpeg` pipe (`src/timeline.rs`)**:
   - Parallel frame evaluation via stdlib `std::thread::scope` piping raw RGBA frames directly to `ffmpeg` stdin (no temp PNG spam) to produce H.264 `.mp4`, VP9 `.webm`, or palette-optimized `.gif` (or PNG frame sequences when `ffmpeg` is absent).
   - Multi-track audio mixing via `ffmpeg -filter_complex` (`atrim`, `volume`, `afade`, `adelay`, `amix`).
   - Video clip decoding via `ffmpeg`: cached random-access frame seek for Studio scrubbing, and sequential raw RGBA pipe streaming during full export.
   - Optional `--motion-blur <samples>` (180° shutter subframe accumulation).
3. **Deterministic AI QA (`--storyboard N` & `--at <time>`)**:
   - Render any single frame (`--at 1.5s`) or an `N`-tile storyboard contact sheet with per-frame Oracle diagnostics.
4. **Web Studio Multi-Track Timeline (`src/studio.rs` + `src/studio.html`)**:
   - Auto-expands a bottom multi-track timeline dock for `timeline` documents: time ruler, draggable playhead, scene/layer/video/audio bars draggable to shift start time or trim edges (writing directly back to DSL + existing `⌘Z` undo stack), fast draft frame scrubbing, one-click draft Preview MP4 playback with synced audio inside the stage, and full-quality MP4 export.
5. **Flagship Showcase**: `examples/v08_picta_promo.picta` — a ~10s multi-scene Picta promo built from existing workspace assets.

### Non-Goals (Explicitly Out of Scope for v0.8)
- **Browser-side WebCodecs / Canvas duplicate renderer**: All pixel rendering stays exclusively in Rust so Studio previews and exported MP4s are bit-consistent.
- **AE-style expandable per-property Bezier graph editor**: Easing/spring presets and inline `prop=(a->b @ t0..t1, ease)` ranges cover 95% of launch-video motion cleanly.
- **Bundling FFmpeg C libraries (`ffmpeg-next`) or audio DSP crates**: Delegate codec/container/audio-mixing duties cleanly to the host `ffmpeg` binary via `std::process::Command` pipes.
- **Interactive waveform drawing or live microphone recording**.

### Anti-Goals
- Adding any new crates to `Cargo.toml` or bloating the stripped release binary noticeably beyond ~4.4 MB.
- Triggering Flexbox layout reflow per frame for pure motion animations (`tx`, `ty`, `scale`, `alpha`, `reveal` must run post-layout).
- Breaking any existing static `canvas` `.picta` files, CLI flags, MCP tools, or Studio workflows.

---

## 3. Constraints

- **Zero new dependencies**: `Cargo.toml` stays unchanged; use `std::thread::scope` and `std::process::Command("ffmpeg")`.
- **Graceful `ffmpeg` handling**: Missing `ffmpeg` returns a clear actionable error only when decoding `video` clips or encoding `.mp4`/`.webm`/`.gif`; static rendering, `--at <t>` PNG frames, `--storyboard`, and PNG sequence export work without `ffmpeg`.
- **Security / Path Sandboxing**: Studio's asset endpoint (`GET /api/asset?path=...`) must canonicalize and enforce containment inside `state.base_dir` (rejecting `..` traversal, matching MCP `--root` guardrails).
- **Single source of truth**: Every Studio timeline drag (moving a bar or trimming scene/layer/audio duration) edits the DSL text directly and integrates with the existing client Undo/Redo stack.

---

## 4. Approaches Considered

| Approach | Summary | Trade-offs |
| :--- | :--- | :--- |
| **A: Expression-Only Single Canvas (`t` variable + Scrubber)** | Keep single `canvas`, add math expressions over global time `t`, plus a playhead slider in Studio. | Smallest parser diff, fine for math plots, but painful for multi-scene promo editing (AI must hand-compute absolute timestamps for every shot; Studio cannot drag clip bars). |
| **B: Declarative Multi-Scene Timeline DSL + Web Multi-Track Timeline (Picked)** | Add `timeline` root with `scene`, `video`, `audio`, `in=t0..t1`, concise `anim=`/`exit=` presets, `prop=(a->b @ t0..t1, ease)`, `std::thread::scope` + `ffmpeg` pipe, and a draggable multi-track timeline dock in Studio with draft MP4 `<video>` playback. | Cleanest balance for AI-authored promo videos + visual timeline editing; zero new Rust crates; single pure-Rust rendering truth; fast draft scrubbing + full-FPS synced audio preview via `<video>`. |
| **C: Approach B + AE Keyframe Graph Editor & Browser WebCodecs Compositor** | Add expandable per-property Bezier curves and a JS WebCodecs compositor for live 60fps browser playback. | Closest to desktop NLEs, but duplicates the renderer in JS (risking visual drift from Rust) and triples complexity. |

**Decision:** **Approach B** (selected by user).

---

## 5. Architecture & Design Details

### 5.1 DSL Grammar Extension (`src/dsl.rs` + `src/timeline.rs`)

Time literals accept seconds (`1.5s`, `0.35s`) or milliseconds (`350ms`); bare numbers in time slots default to seconds.

```text
timeline 1920x1080 fps=30 #0b0d12
  audio "assets/bgm.mp3" at=0s vol=0.55 fade-in=0.4s fade-out=1.2s

  scene "Hook" 2.4s camera=zoom(1.0->1.06)
    img "assets/f1_night_rain.jpg" fit=cover | exposure=(-0.4->0.1 @ 0s..1.4s, ease-out) | look(cinestill, 0.8)
    text "PICTA" @center size=168 bold in=0.15s..2.4s anim=rise(0.5s, spring, 42) exit=fade(0.25s)
    text "PURE-RUST MOTION & DARKROOM" @bottom-center margin=88 size=20 tracking=4 in=0.55s..2.4s anim=reveal-left(0.45s, expo-out)

  scene "Live Demo" 3.2s transition=push-left(0.35s)
    audio "assets/whoosh.wav" at=0s vol=0.8
    video "assets/demo.mp4" @center w=1280 h=720 trim=1.0s..4.2s speed=1.0 | frame(mac) | anim=zoom(0.5s, spring, 0.92)
```

#### Top-Level & Scene Primitives
- **`timeline <WxH|preset> [fps=<N>] [#bg|grad(...)|radial(...)]`**:
  - `fps`: `1..120`, default `30`.
  - Shares top-level `let key = value` variable preprocessing (`workflow::preprocess_pages` preserves `timeline` docs intact without splitting `scene`s into static pages).
  - Supports top-level **`adjust | ...`** (global color grade applied after scene compositing and transitions across the entire timeline, matching Studio's Darkroom tab single-source-of-truth).
- **`scene ["Name"] <dur> [transition=<kind>[(<tdur>)]] [bg=...] [camera=<zoom|pan>(...)]`**:
  - Transitions: `cut` (default, 0s overlap), `fade` / `crossfade`, `push-left`, `push-right`, `push-up`, `push-down`, `wipe-left`, `wipe-right`, `wipe-up`, `wipe-down`, `zoom-in`, `zoom-out`. Default transition duration when omitted: `0.35s` (clamped to `<= 0.5 * min(prev_dur, cur_dur)`).
  - Overlapping transitions follow standard NLE timing: `scene[i].start = scene[i-1].end - tdur`.
  - `camera=zoom(s0->s1)` or `camera=pan(x0,y0->x1,y1)` (content translation in canvas pixels, matching `tx`/`ty`; zooms around canvas center) transforms the scene's rendered content layer over the fixed scene/timeline background fill so any exposed edge cleanly shows `bg` rather than transparent voids.
- **`video "path"`**:
  - Supports all `img` layout/anchor/transform/filter properties (`fit`, `focus`, `w`, `h`, `@anchor`, `margin`, `blend`, `rotate`, `skew`, `scale`, `|` filters).
  - Additional properties: `trim=<start>..[<end>]` (default `0s..`), `speed=<0.25..4.0>` (default `1.0`), `loop` flag, `vol=<0..2.0>` (default `0.0` = muted so B-roll/screen recordings never leak mic noise unless explicitly enabled).
  - Source timestamp mapping at scene-local time `t_node = t_scene - node_in`: `src_t = trim_start + t_node * speed` (wrapped modulo `trim_len` if `loop`, clamped to `trim_end` otherwise).
- **`audio "path"`** (valid at `timeline` root OR inside a `scene`):
  - Props: `at=<time>` (relative to timeline start if top-level, or relative to scene start if inside a `scene`; default `0s`), `trim=<start>..[<end>]`, `vol=<0..2.0>` (default `1.0`), `fade-in=<dur>`, `fade-out=<dur>`, `loop` flag, `id=...`.
  - **Duration & ring-out semantics** *(design call)*: When `trim=` omits an end time, the track runs until `timeline_duration` (clamped at `timeline_duration - abs_start`), so `fade-out` always triggers cleanly at the end of the timeline (or at `trim_end` when specified). Scene-scoped `audio` (e.g. SFX) is allowed to ring out past `scene.end` up to `timeline_duration` unless explicitly trimmed.

#### Per-Node Post-Layout Transform, Timing & Animation Props (Any Node)
- **Zero-reflow compositing props** (added to `CommonProps` in `src/dsl.rs` and applied in `src/render.rs`):
  - `tx=<px>`, `ty=<px>` — sub-pixel translation added to node transform matrix.
  - `scale=<factor>` — uniform center-pivot scale (`0.01..10.0`, default `1.0`, composes with `scale-x`, `skew`, `rotate`).
  - `alpha=<0..1>` — compositing opacity via `PixmapPaint.opacity` (default `1.0`).
  - `reveal=<left|right|top|bottom|center>:<0..1>` — crisp directional clip mask applied to the node's offscreen surface before compositing.
- **Timing & Motion props** (evaluated per frame in `src/timeline.rs` before layout/render):
  - `in=<t0>[..<t1>]` — scene-local active window (`t1` defaults to scene duration). Outside `[t0, t1]`, the node is omitted from rendering.
  - `anim=<preset>([dur[, ease[, amount]]])` — plays over `[t0, t0 + dur]`:
    - `fade(dur=0.35s, ease=ease-out)` -> `alpha: 0 -> 1`
    - `rise(dur=0.45s, ease=spring, dist=36)` -> `ty: +dist -> 0`, `alpha: 0 -> 1`
    - `slide-left|slide-right|slide-up|slide-down(dur=0.45s, ease=spring, dist=64)` -> `tx/ty` + `alpha`
    - `zoom(dur=0.45s, ease=spring, from=0.88)` -> `scale: from -> 1.0`, `alpha: 0 -> 1`
    - `reveal-left|reveal-right|reveal-up|reveal-down(dur=0.45s, ease=expo-out)` -> `reveal: dir:0 -> 1`
    - `typewriter(dur=0.8s)` -> slices `text` content by UTF-8 character count cleanly (CJK-safe).
  - `exit=<preset>([dur[, ease[, amount]]])` — mirrors entrance over `[t1 - dur, t1]` (`fade`, `rise`, `slide-*`, `zoom`, `reveal-*`).
  - **Generic animated values**: `prop=(a->b [@ t0..t1[, ease]])` — supported on any numeric node property (`tx`, `ty`, `scale`, `scale-x`, `rotate`, `skew`, `alpha`, `size`, `tracking`, `w`, `h`) AND numeric filter arguments (`blur`, `exposure`, `highlights`, `shadows`, `clarity`, `dehaze`, `dim`, `opacity`, `vignette`, `grain`, `contrast`, `saturate`).
    - **Coordinate convention** *(design call)*: Explicit `@ t0..t1` timestamps are **scene-local** (matching `in=t0..t1` on the same line); omitting `@ ...` defaults to the node's `in..out` window. When Studio drags a layer bar by `dt`, any explicit `@ t0..t1` tokens on that line shift by `+dt` automatically.
    - Easing names: `linear`, `ease-in`, `ease-out`, `ease-in-out`, `expo-out`, `back-out`, `spring` (critically/lightly underdamped analytic spring response `1 - e^(-6.5t) * (cos(10t) + 0.65*sin(10t))` normalized so `f(0)=0, f(1)=1`).

---

### 5.2 Frame Evaluation, Parallel Rendering & `ffmpeg` Pipeline (`src/timeline.rs`)

#### Frame Evaluator (`evaluate_scene_at`)
- Given `(scene, local_t, base_dir, scale)`:
  1. Filters active nodes (`in <= local_t <= out`).
  2. Evaluates each node's `anim`, `exit`, and inline `(a->b @ ...)` expressions into concrete static `Node` values (combining `anim` offsets additively with explicit `tx/ty` and multiplicatively with `scale/alpha`).
  3. Resolves any `NodeKind::Video` node into its decoded `Arc<RgbaImage>` frame for `src_t` (using either the streaming decoder during full export or the cached seek decoder during Studio/single-frame renders).
  4. Runs standard `layout::solve` + `render::render` (reusing 100% of Picta's typography, Flexbox, darkroom, masks, and `load_rgba_cached`).
  5. Applies optional `scene.camera` transform (`zoom`/`pan`) on the rendered `Pixmap`.
- **Transitions**: When global timestamp `t` falls inside an overlap window `[scene[i].start, scene[i-1].end]`, both `scene[i-1]` and `scene[i]` are evaluated and composited via `blend_transition(&pm_a, &pm_b, kind, progress)` (`fade`, `push-*`, `wipe-*`, `zoom-*`).

#### Video Clip Decoding Strategy (Zero Rust Codec Crates)
1. **Random-Access Cached Seek** (Studio scrubbing, `--at`, `--storyboard`):
   - Spawns `ffmpeg -v error -ss <src_t:.3> -i <path> -frames:v 1 -vf scale=<tw>:<th_even> -f rawvideo -pix_fmt rgba -`.
   - Caches decoded `Arc<RgbaImage>` keyed by `(canonical_path, mtime, frame_bucket_ms, tw, th)` (capped at 64 entries) so scrubbing back and forth hits memory in `<1 ms`.
   - Probing video clip native dimensions (`ffprobe` or `ffmpeg -i`) is cached once per path so `layout.rs` knows aspect ratio accurately.
2. **Sequential Export Pre-Decode / Streaming** (Full MP4/WebM/GIF export):
   - For each `video` node appearing in a scene, opens a single sequential `ffmpeg` reader (`-ss <trim_start> -t <need_dur> -i <path> -vf setpts=PTS/<speed>,fps=<fps>,scale=... -f rawvideo -pix_fmt rgba -`) that reads frames sequentially with zero seek cost, feeding frames into the worker pool by frame index.

#### Multi-Core Export & Shutter Motion Blur
- **Parallel Rendering (`std::thread::scope`)**:
  - Splits frame range `[start_frame..end_frame]` into ordered chunks of size `W = std::thread::available_parallelism().clamp(1, 12)`.
  - Each worker thread initializes its own `FontCtx` once and renders frames in parallel, returning RGBA byte buffers (unpremultiplied straight RGBA for `ffmpeg`).
  - Main thread writes frames in strict order into `ffmpeg`'s stdin pipe as each chunk finishes (bounded RAM: at most `W` frames in flight!).
- **Shutter Motion Blur (`--motion-blur <K>`, default `1`)**:
  - When `K > 1` (e.g. `4`), evaluates `K` subframes across `[t - 0.5/fps, t]` and averages RGB linearly in f32 before output.
- **Audio Mixing + Encoding in One `ffmpeg` Process**:
  - Video input 0: `-f rawvideo -pix_fmt rgba -s WxH -r FPS -i -`
  - When **zero** active audio tracks exist *(design call)*: omit audio streams/codec completely and output clean video-only `.mp4` / `.webm`.
  - When `M >= 1` active audio tracks exist (global `audio`, scene-relative `audio`, or `video` with `vol > 0`): generate a silent duration anchor (`anullsrc=r=48000:cl=stereo,atrim=0:<timeline_dur>`) as input 0 of `amix=inputs=M+1:normalize=0:duration=first` so short SFX tracks never truncate the video; each track applies `atrim=start=<trim_s>:end=<trim_e>`, `asetpts=PTS-STARTPTS`, `volume`, `afade=t=in` / `afade=t=out:st=<max(0, eff_dur - fade_out)>`, and `adelay=<abs_start_ms>:all=1`.
  - Encoders by output extension:
    - `.mp4`: `-c:v libx264 -preset <fast|ultrafast> -crf <18|24> -pix_fmt yuv420p -movflags +faststart -c:a aac -b:a 192k -shortest`
    - `.webm`: `-c:v libvpx-vp9 -crf 30 -b:v 0 -pix_fmt yuv420p -c:a libopus`
    - `.gif`: `-vf split[s0][s1];[s0]palettegen[p];[s1][p]paletteuse` (no audio)
    - Directory / `frame_%04d.png` pattern: saves PNG frames directly via `render::save_pixmap_with_quality` (zero `ffmpeg` required).

---

### 5.3 CLI & MCP Integration (`src/main.rs`, `src/mcp.rs`)

- **`picta render` auto-detects `timeline` vs `canvas`**:
  - `picta render promo.picta -o promo.mp4 [--fps 30] [--scale 1] [--motion-blur 1] [--range 0s..5s] [--draft] [--open]`
    - Returns compact JSON: `{ "status": "ok", "output": "promo.mp4", "size": [1920, 1080], "fps": 30, "duration": 10.5, "frames": 315, "elapsed_ms": 1420 }`.
  - `picta render promo.picta --at 1.5s -o frame.png [--strict]` — renders single frame + runs Visual Oracle at `t = 1.5s`.
  - `picta render promo.picta --storyboard 8 -o board.png [--strict]` — defaults to sampling resting midpoints across scenes (or `N` evenly spaced frames) into a labeled contact sheet PNG (`workflow::compose_contact_sheet`) and returns per-timestamp Oracle diagnostics so AI agents can audit an entire video in 1 turn.
  - **Oracle semantics on animated frames** *(design call)*: `ResolvedNode.rect` reflects resting layout + static `tx`/`ty`/`scale`; nodes currently mid-`anim`, mid-`exit`, inside a scene `transition`, or with evaluated `alpha < 0.5` are skipped for `text_contrast`/`clipping`/`tight_edge`/`overlap` to prevent false-positive warnings during fade-ins and slides.
- **`picta inspect promo.picta [--at 1.5s]`** — inspects frame layout + Oracle at `at` (default `0s`) AND returns `timeline` scene/track summary.
- **MCP `render` tool**: accepts optional `at`, `storyboard`, `fps`, `motion_blur`, `draft` fields on the existing `render` tool (zero new MCP tools).

---

### 5.4 Web Studio Multi-Track Timeline (`src/studio.rs` + `src/studio.html`)

#### Backend (`src/studio.rs`)
- **Zero breakage for static `canvas` files**: when `dsl` starts with `canvas`, Studio behaves identically to v0.7.
- When `dsl` starts with `timeline`:
  - `POST /api/render` & `GET /api/state` accept `at: f32` (default `0.0`), render the frame at `at` (honoring `draft: true` 0.5× fast JPEG for silky scrubbing!), and include `"timeline": { duration, fps, at, scenes, tracks }` in the JSON response.
  - `GET /api/asset?path=<rel>`: serves local audio/media files strictly inside `state.base_dir` (canonicalized containment check) with MIME type and HTTP `Range` support.
  - `POST /api/render-video`: exports a fast draft preview MP4 (`scale=0.5`, `fps=24`, `preset=ultrafast`, with mixed audio) into a session temp file and returns `{ "url": "/api/preview.mp4?v=<rev>", "elapsed_ms": ... }`; `GET /api/preview.mp4` streams it with HTTP `Range` (`206 Partial Content`) so `<video>` seeks cleanly.
  - `POST /api/export` with `format: "mp4" | "webm" | "gif"` exports full-resolution video download directly!
  - **`Save` & Darkroom behavior on `timeline`** *(design call)*: `POST /api/save` writes the `.picta` file immediately and skips synchronous video re-encoding when `output_path` is `.mp4`/`.webm`/`.gif` (preventing Studio freezes; users click `Export MP4` when ready). Studio's Darkroom tab reads/writes the `timeline`-root `adjust | ...` line (grading the whole video uniformly and keeping Before/After Compare consistent).

#### Frontend (`src/studio.html`)
- **Auto-Shown Bottom Timeline Dock** (only visible when `res.timeline` is present):
  - **Transport Row**:
    - `▶ Preview` button (compiles/plays full-FPS `<video>` overlay with synced mixed audio right over the stage; Spacebar toggles play/pause; clicking any timeline bar or canvas automatically exits video overlay back to interactive frame editing).
    - `⏮` jump to `0.00s`, live timecode `01.20s / 10.50s · 30fps`, `Export MP4` button.
  - **Interactive Time Ruler + Red Playhead**:
    - Click or drag anywhere on the ruler -> moves playhead smoothly at 60 FPS and calls existing coalesced `scheduleDraftThenCrisp` at `at=<t>` (zero request pile-up, locked preview box!).
  - **Draggable Multi-Track Bars**:
    - **Scenes Track**: labeled colored segments (`Hook 2.4s`, `Live Demo 3.2s`); click jumps playhead to scene midpoint; drag right edge to resize scene duration directly in DSL!
    - **Visual / Video Tracks**: one row per layer in the active scene (or across all scenes positioned on global time); drag bar body to shift `in=t0..t1`, drag left/right handles to trim `in` or `out`; clicking a bar selects that layer in the Inspector and canvas overlay!
    - **Audio Tracks**: teal/emerald bars for global & scene audio; drag bar body to shift `at=`, drag right edge to trim duration!
    - Every committed bar drag rewrites the exact DSL line (`scene ... <dur>s`, `in=<t0>s..<t1>s`, `at=<t>s`), pushes to the existing **`⌘Z` Undo/Redo stack**, invalidates cached preview MP4, and re-renders the current frame!

---

## 6. Verification & Self-Check Plan

1. **Deterministic Rust unit & integration tests (`cargo test`)**:
   - Parsing `timeline`, `scene` (with `transition` & `camera`), `video`, `audio`, `in=t0..t1`, `anim=`, `exit=`, and inline `(a->b @ t0..t1, ease|spring)`.
   - Easing & spring math boundary checks (`f(0)==0`, `f(1)==1`, monotone for linear/ease-in/ease-out/ease-in-out/expo-out, overshoot check for `back-out`/`spring`).
   - Scene transition timing & pixel blending check (`fade`, `push-left`, `wipe-left`, `zoom-in` at `progress = 0.0, 0.5, 1.0`).
   - Zero-reflow `tx`/`ty`/`scale`/`alpha`/`reveal` + `typewriter` CJK char-slicing checks (verifying no multi-byte UTF-8 panic!).
   - End-to-end `ffmpeg` integration test (guarded cleanly if `ffmpeg` exists): generate a tiny 1s synthetic `.mp4` clip + 1s synthetic `.wav` audio via `ffmpeg`, render a 2-scene `timeline` referencing both into an output `.mp4`, and verify the output `.mp4` has valid video + audio streams via `ffprobe` / `ffmpeg`!
   - `--storyboard 4` contact-sheet render & `--at` single-frame Oracle check.
   - Studio `/api/asset` path traversal rejection check (`../` blocked).
2. **Visual & Performance Verification**:
   - Render `examples/v08_picta_promo.picta` to `examples/v08_picta_promo_storyboard.png` (`--storyboard 6 --strict`) and inspect visually, plus benchmark full 1080p 30fps MP4 export time and stripped release binary size (`<= 4.4 MB`).

---

## 7. Left to the Builder

- Exact color coding and pixel height of the Studio Timeline tracks and zoom slider (if helpful).
- Exact spring damping constants (`ζ`, `ω`) and transition easing curves (tune visually against `examples/v08_picta_promo.picta`).
- Whether `video` frames in `timeline.rs` are pre-decoded per scene or streamed concurrently via per-clip pipe (pick whichever is simplest and cleanest under `std::thread::scope` without deadlocks).
- Updating `README.md`, `DESIGN.md`, and `SKILL.md` with the `timeline` grammar and CLI flags once implementation passes tests.
