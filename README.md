# Foren

A from-scratch web browser written in Rust: its own URL parser, HTTP/1.1 + TLS client, HTML parser, CSS engine, layout engine, and QuickJS-backed JavaScript/DOM integration, with an egui-based browser UI. No Chromium/WebKit, no `reqwest`, no `html5ever`, no `cssparser`.

- The current version is `0.46`.
- **Status:** pre-1.0 engine preview. Version `1.0` is reserved for the release that makes **99% of the web work correctly**.
- The workspace contains three Rust crates: the browser (`crates/foren`), the UI-independent engine (`crates/foren-core`) and the system-tray helper (`crates/foren-tray`). The engine crate is also published on its own at [AxolotOfficialYT/foren-core](https://github.com/AxolotOfficialYT/foren-core).

## What changed in 0.46

- Rebuilt the URL parser and URL JavaScript API to follow the WHATWG URL standard: special/non-special schemes, relative resolution (backslashes, scheme-relative, empty/whitespace inputs), strict invalid-URL rejection, IPv4 (decimal/octal/hex, shorthand, canonical dotted quad), IPv6, default-port elision, percent-encoding sets, IDNA basics (punycode + UTS46-style mapping), correct `origin` semantics (opaque `"null"` origins for non-special schemes, `blob:` inner origins), all URL component setters (with spec no-op behaviour), anchor (`<a>`/`<area>`) URL reflection, and `URLSearchParams`/`application/x-www-form-urlencoded` parsing and serialization. Against web-platform-tests `url/` this moved from 8 to 23 passing test files (1254 → 7198 passing subtests).
- Reworked `fetch`/`Request`/`Response`/`Headers`/`XMLHttpRequest`/`FormData` in the page runtime: constructor validation and `TypeError`s, forbidden request headers, response `Set-Cookie` filtering, relative URL resolution, `Referer`/redirect/referrer-policy handling, response types/status 0 opaque responses, `Response.json`/`redirect`/`error`/`clone`, streaming `ReadableStream` bodies (`getReader`, `cancel`, `tee`), request/response bodies for strings/URLSearchParams/FormData/Blob/ArrayBuffer/views, XHR readyState/events/`XMLHttpRequestUpload`/response types/`getAllResponseHeaders`/`responseURL`/abort/timeout, and FormData construction. Against web-platform-tests `fetch/api` + `xhr` this moved from 22 to 110 passing test files (461 → 1359 passing subtests).
- Added `scripts/wpt.py`, an opt-in web-platform-tests harness with a bundled local test server (`.sub.` substitutions, two HTTP ports, `.any.js`/`.window.js` wrappers, Range requests), plus the ignored `web::tests::wpt_batch_driver` test used to drive pages without a display.
- The page script watchdog now exposes `RuntimeConfig::with_script_timeout` (default remains 10s per top-level script/event/timer task) and keeps fetch wait time out of the deadline.
- Version/manifest cleanup: `repository` inherited from the workspace, warning-free workspace build.

## What changed in 0.45

- Page scripts now follow the same-origin policy. `fetch` and `XMLHttpRequest` check `Access-Control-Allow-Origin` (and `Access-Control-Allow-Credentials` when credentials are included), honour `credentials: 'omit' | 'same-origin' | 'include'` and `withCredentials`, and no longer send the cookie jar cross-origin by default. Explicit `SameSite=Strict/Lax/None` cookies are enforced for script requests using an approximate eTLD+1 site key.
- A per-task script watchdog interrupts runaway JavaScript (infinite loops in scripts, event handlers or timers) after 10 seconds, and immediately when a tab is closed. The page worker stays responsive and blocking network time is credited back to the JS budget.
- Deeply nested or overly long CSS is bounded instead of overflowing the stack: selector `:is()`/`:not()`/`:has()` nesting, long selector chains, `:has()` on very deep DOM trees, `@supports`/`@media` conditions, and nested `clamp()`/`color-mix()`/`calc()` values.
- Settings, cookies and Web Storage are written atomically through a unique temporary file with owner-only permissions (`0600`); new config directories use `0700`. Session cookies stay in memory and are no longer persisted to `cookies.txt`.
- Removed the placeholder Downloads page, menu entry, settings row and stored list: Foren does not download files yet, and the UI no longer pretends otherwise.
- The tray helper finds Foren via `FOREN_LAUNCH`, next to its executable, in `~/.local/bin` / `~/.local/opt/foren`, or on `PATH`, instead of a hard-coded source path.
- Dead-code cleanup and a warning-free workspace build.

## What changed in 0.44

- Click a `<summary>` or press Enter or Space to expand and collapse a `<details>` section. Closing a section preserves nested sections and form values. Sections with the same nonempty `name` open one at a time.
- Links into closed sections reveal the destination before scrolling. The page can highlight that destination with `:target`.
- Pages can style keyboard focus, active controls and open sections with `:focus`, `:focus-within`, `:focus-visible`, `:active` and `:open`. Scripts can query those states and listen for `toggle`.
- Tab and Shift+Tab move between links even on static pages. Foren scrolls the focused link into view and follows it on Enter.

## What changed in 0.43

- Each tab handles its own navigation and form submissions. Jumping to a section on the same page preserves the running scripts and edited fields.
- Forms work without a `<script>` tag. Click a field label or use Tab and Shift+Tab to move between controls. Dropdowns skip disabled choices, distinguish identical labels and allow multiple selections.
- Clicking in a filled field places the caret where you clicked. The editor keeps the page’s padding and scrolls long notes inside the field. Double-click to select a word or drag to select a passage.
- Scripts receive pointer, mouse, wheel and keyboard events. Page handlers can cancel ordinary link clicks, Enter submissions and keyboard scrolling. Typing in the address bar or Find stays in the browser UI.
- Click-to-copy works in the active tab. After a click or keyboard activation, a site can ask to read clipboard text once. Press Escape, choose Block or switch tabs to decline. Requests expire after 30 seconds.
- Pages can request vertical scrolling through `scrollTo`, `scrollBy`, `scrollTop` and `scrollIntoView`. Fixed and transformed links follow their painted positions.
- Pointer movement and canvas updates reuse the last HTML snapshot when the DOM is unchanged. Foren checks active CSS selectors before rebuilding the layout for a hover change.

## Workspace layout

| Path | What it is |
| --- | --- |
| `crates/foren-core` | Engine, UI-independent: `url.rs`, `net.rs`, `html.rs`, `css.rs`, `layout.rs` |
| `crates/foren` | The browser application: `app.rs` (state/actions), `chrome.rs` (egui UI), `web.rs` (per-tab page worker), `js.rs`/`jsdom.rs` (QuickJS + DOM bridge), `pages/` (web view + internal pages), `images.rs`, `config.rs`, `theme.rs` |
| `crates/foren-tray` | System tray helper |
| `scripts/` | `foren-launch`, `foren-tray` |

### How a page renders

1. A page worker fetches the document, resolves relative URLs, loads linked stylesheets and probes image sizes. Linked CSS stays separate from the HTML snapshot.
2. `foren-core::html` parses the document. Pages with scripts, inline event handlers, native form controls or collapsible sections keep a QuickJS worker for DOM events and updates. Static pages can release their worker after loading.
3. `foren-core::css` resolves the cascade and active media rules. `foren-core::layout` produces the display list, form controls and hit regions.
4. `crates/foren/src/pages/web.rs` paints the page with egui. `page_input.rs` translates pointer and keyboard input for the active tab. The worker sends navigation, focus, scroll, DOM and canvas updates back to that tab.

## Building and running

Requires a stable Rust toolchain and Linux (Wayland or X11).

```bash
cargo build --workspace        # debug build -> target/debug/foren
cargo test --workspace         # unit + integration tests
./scripts/foren-launch --version  # checks the selected binary without opening a window
./scripts/foren-launch            # launches the most recently built binary
```

`scripts/foren-launch` picks the newest of `target/debug/foren` and `target/release/foren` by modification time, so a normal `cargo build` is enough. For smoother animation performance:

```bash
cargo build --release --workspace
```

The launcher writes diagnostics to `$XDG_CACHE_HOME/foren/foren.log`, normally `~/.cache/foren/foren.log`. It can start without a writable cache.

Run `cargo test -p foren -- web::tests::interaction` to exercise the page view, QuickJS and input handling with in-memory pages. These tests run without a display or network. The full workspace suite also includes tests that start temporary HTTP servers on `127.0.0.1`.

### Web Platform Tests (opt-in)

A lightweight harness can run [web-platform-tests](https://github.com/web-platform-tests/wpt) pages through Foren's real fetch/JS/DOM pipeline without a display. Check out the directories you want to test (sparse checkout is plenty):

```bash
git clone --depth 1 --filter=blob:none --sparse https://github.com/web-platform-tests/wpt.git ~/Projects/wpt
cd ~/Projects/wpt && git sparse-checkout set resources common dom html/dom url fetch/api xhr console encoding
cd ~/Projects/foren && python3 scripts/wpt.py dom html/dom --timeout 1000 --label dom
# narrower: python3 scripts/wpt.py url --label url
```

`scripts/wpt.py` serves the tests locally, collects results through the ignored `web::tests::wpt_batch_driver` test, and prints/records pass/fail counts (`--wpt-root` / `WPT_ROOT` override the checkout path; results go to `$TMPDIR/foren-wpt/`). The built-in server implements `.sub.` host/port substitutions (mapped to loopback `127.0.0.x`), `.any.js`/`.window.js` wrappers, and Range requests, but not wptserve's Python handlers (`.py`), HTTPS origins, or `?pipe=`. Tests that depend on those, iframes, or workers will report failures/timeouts that reflect harness limitations rather than Foren.

Settings, history, bookmarks, cookies, and persistent origin-scoped Web Storage live under `~/.config/foren/` (`settings.json`, `cookies.txt`, `storage.json`).

## What works today

- **Networking:** HTTP/1.1 over rustls, chunked/Content-Length bodies, redirects, gzip/deflate/br decompression, charset decoding (header/meta/BOM/encoding_rs), cookies with persistence (session cookies stay in memory), `<base href>`, meta-refresh; same-origin policy and CORS for page `fetch`/XHR, `Referer`/referrer-policy and redirect-mode handling, plus explicit `SameSite` filtering for script requests; bounded in-memory HTTP cache with `Cache-Control`/`Expires` freshness, `Vary` keys, `ETag`/`Last-Modified` revalidation (`304`), and unsafe-method invalidation; linked stylesheets fetched in parallel (up to 16 hrefs, 8 MiB each), resolved against the final redirect URL, and kept out of JS/HTML snapshots while preserving original link order, `media`, and base URL.
- **HTML/CSS:** entities, raw text elements, tables/foster parenting; selectors (combinators, attributes, `:nth-*`, `:not/:is/:where`), cross-sheet cascade/specificity/`!important` (rules keep true document order across style/link elements), `<style media>`/link media filtering, custom properties, units/`calc()`/`min/max/clamp`, `color-mix()`, `@media`, `@keyframes` animations, full 2D transforms (`translate`/`scale`/`rotate`/`skew`/`matrix` with `transform-origin` and nested composition) applied across boxes, text, images, vectors and canvas, practical z-index stacking contexts, opacity, backgrounds (multiple layers, linear/radial/repeating gradients, tiling), overflow clipping, box-shadow/text-shadow/drop-shadow.
- **Layout:** block/inline/inline-block flow, flexbox row/column/wrap, CSS grid with explicit line placement, negative lines, spans, `grid-template-areas`/`grid-area`, gap/alignment (`justify/align-items/self/content`), floats/clear, tables, absolute/fixed positioning, margin collapsing, min/max sizing, intrinsic widths.
- **Media:** images (PNG/JPEG/GIF/WebP/SVG, `data:` URLs, `<picture>`/`srcset`/lazy `data-src`, intrinsic dimension probing), CSS background images; Canvas 2D recording/rendering with paths/shapes/gradients/shadows, affine transforms (`save`/`restore`/`translate`/`rotate`/`scale`/`transform`/`setTransform`), partial `clearRect`, `fillText`/`strokeText`/`measureText`, and `drawImage`; inline SVG paths/circles/ellipses/rects/polygons with strokes, fills, dashes, and animated dash offset/radius/opacity; SVG `<text>`, local `<use>` references, linear/radial gradient paints, and `fill-rule` hole handling.
- **JavaScript:** QuickJS (`rquickjs`) runtime with DOM/events/bubbling, timers/rAF, selectors, mutation APIs, `fetch`/`Request`/`XMLHttpRequest` with real methods, request bodies and headers via the sync worker bridge (POST/PUT/PATCH/DELETE, JSON/form/urlencoded bodies), `Blob`/`File`/`FileReader`, `URL.createObjectURL`/`revokeObjectURL` (blob URLs work with `fetch` and `Response.blob()`), `crypto.getRandomValues`/`randomUUID`, `location`/history navigation, dynamic scripts, lifecycle events, Intl fallback shim; **ES modules** via QuickJS native module loading (`<script type="module">` inline/external, static imports/exports/re-exports/cycles, dynamic `import()`, `import.meta.url`/`resolve`, `data:` modules, module CORS); UI→JS scroll, resize, keyboard, mouse, pointer, wheel, focus, input and submit events; canvas frame streaming. **Lazy WebAssembly** (`wasmi`) initialized per page only when used: validate/compile/instantiate, exported functions/memories/globals/tables, `Memory` snapshots synced with cached JS typed-array views, `compile`/`instantiate`/streaming thenables, binary `fetch().arrayBuffer()`. Function/memory/global imports (incl. i64 BigInt, reentrant JS callbacks, externref values/tables/grow) supported; `Module.exports/imports` metadata supported; table imports, shared memory, `customSections`, and zero-copy memory sharing not yet.
- **Web platform / Web Components:** compatibility shims for modern sites — `CharacterData`, `MessageChannel`, `NodeFilter`/`TreeWalker`, `Audio`, `<template>` content fragments, anchor URL decomposition properties, `Document.prototype` methods with proper inheritance, custom-element attribute fallbacks, `MutationObserver` document targets, `CSSStyleSheet`/`adoptedStyleSheets` (injected as adopted page CSS), ShadyDOM wrapper property proxies and fallback connected-callback delivery for Polymer/Wiz-style elements, `Scroll`→`IntersectionObserver` updates; works with the `webcomponents`/ShadyDOM polyfill in `noPatch` mode for templates, `customElements.define`, `attachShadow`/slotting, and `shadyUpgradeFragment` stamping. Per-page `DocumentStyles` are passed straight into layout instead of being re-parsed from serialized HTML.
- **Forms:** visible/native-styled inputs, textareas, selects, checkboxes, radios, buttons and submit/reset; in-place egui editors for text fields and textareas (input/change events + DOM value sync); checkbox/radio click default actions; keyboard-accessible single and multiple selection popups; Enter submits single-line inputs; GET and POST form submission with full control serialization (URL-encoded, multipart, and text/plain POST bodies) + submit events + `preventDefault`; constraint validation (`required`, `pattern`, lengths, numeric/date ranges, `step`, email/url/number types, `validity`, `checkValidity`/`reportValidity`/`setCustomValidity`, `invalid` events, `:valid`/`:invalid`/`:in-range`/`:out-of-range`/`:required` pseudo-classes, `novalidate`/`formnovalidate`); `<select multiple>` value/serialization support; reset buttons restore captured defaults. Dialog forms fire `submit` without navigating.
- **UI:** tabs (drag reorder, middle-click close, favicons incl. SVG/PNG/ICO), address bar, bookmarks, history, internal pages, themes, zoom (Ctrl+wheel), keyboard scrolling, link hover URL/copy/new-tab shortcuts, find-in-page (Ctrl+F/F3 with highlights + scroll-to-match), drag text selection (double-click word, triple-click item, Shift+click extend, Ctrl+A select all, Ctrl+C copy), CSS cursor shapes, session restore, tray.
- **Interactivity:** DOM click/mouseover/mouseout/mouseenter/mouseleave/resize/scroll/pointermove events from the browser UI, CSS `:hover`, click-to-copy/JS buttons, CSS animations with per-element birth clocks (dynamic sparks, hover/scale/rotate text and geometry), Canvas 2D shapes/paths/ellipses/rects/fills/shadows/linear+radial gradient fills, SVG paths/curves/fills/dashes.
- **Storage:** origin-scoped `localStorage` persisted to `~/.config/foren/storage.json` (private atomic writes, ~5 MiB per-origin cap, corrupt-file recovery) and in-memory origin-scoped `sessionStorage`; opaque origins stay in memory.

### Known gaps / limitations

- File inputs, binary uploads and file downloads are still missing: Foren cannot save a file or open a save dialog yet. Multipart POST supports text fields. FormData/Blob uploads are serialized as text. `fetch` runs synchronously on the worker, without streaming or abort cancellation. Blob/FileReader operate on in-memory UTF-8.
- Same-origin/CORS checks cover page `fetch`/XHR only; stylesheets, images, fonts and scripts load as page subresources without a separate CORS check. The `SameSite` site key is a simple eTLD+1 approximation (no Public Suffix List), explicit `SameSite` attributes are enforced for script requests, and top-level navigations are not yet cross-site filtered. There is no process sandboxing, site isolation or per-tab storage partitioning.
- The 10-second script watchdog applies per top-level script/event/timer task; blocking native calls other than `fetch` are not paused, and a timed-out timer or interval is dropped rather than retried.
- The editor lacks full IME and rich text support. Wheel scrolling and native text edits can still proceed when JavaScript cancels the event. Programmatic page scrolling is vertical and instant. Multiple selection uses a popup. CSS hover transitions still snap, and custom validation messages affect the validity APIs only.
- CSS grid/flex coverage is partial (no named template lines or dense `grid-auto-flow`, limited alignment; no `conic-gradient`). Non-similarity text transforms (skew/non-uniform scale) approximate glyphs; transformed blur shadows and rotated pixel canvases fall back to approximations.
- Canvas 2D `drawImage` supports `<img>` (data/http URLs) and URL/shape objects, not `<canvas>`/`<video>`/`ImageBitmap`; rotated canvases do not render text/image ops; transformed gradients and true stroked glyph outlines are approximated; partial clears clip shapes but keep partially intersected text/images.
- SVG gradient paints are approximated with banded vectors, and `<text>` styling is per-element (no per-`tspan` positioning); `<use>` only resolves local fragments.
- ES modules: no bare specifiers/import maps/package resolution, import attributes, JSON/CSS modules, or `blob:` modules; cross-origin module CORS is basic (ACAO check, no preflight) and top-level await waiting on timers is best-effort.
- The DOM is not exposed to accessibility APIs. Page text selection and copying are available in the browser UI.
- z-index sorts positioned stacking contexts and lifts z-index descendants out of non-stacking wrappers; named stacking contexts/static flex-item z-index and full descendant z-index trees inside transformed/opacity contexts are partial; fixed elements paint above in-flow content.
- No Web Workers/service workers or Storage events/quota exceptions; IndexedDB/Cache Storage are not implemented. Web Components support is compatibility-oriented: full Shadow DOM event retargeting/slot distribution and some modern styled-component/Wiz renderers remain partial.

## Versioning

Foren versions are deliberately **slow** before `1.0`.

> **`1.0` is reserved for the release where 99% of the web works correctly.** Until then, stay below 1.0.

The display version lives in `crates/foren/src/main.rs` as `FOREN_VERSION` and is shown in the status bar, the window title, and the User-Agent (`Foren/<version>`). Keep the Cargo workspace version (`Cargo.toml`, semver-compatible numeric base) and the User-Agent strings in `crates/foren/src/js.rs` and `crates/foren-core/src/net.rs` in sync.

Progress versions depending on the size of the change:

1. **Feature / medium wave** → bump the numeric minor part:
   `0.11` → `0.12` → `0.13` …
2. **Small update / fix** → append a letter **at the very end only**:
   `0.12A`, `0.12B`, `0.12C`, …
3. **Finer still, digits only:**
   `0.121`, `0.122`, or deeper experiments like `0.11231562`.

Rules:

- **Letters are only allowed at the end of the version string.** Never put a letter in the middle (`0.11A1` is invalid) and never append anything after a letter; to keep going after `0.11C`, move to the next numeric version (`0.12`) or use a digits-only extension of the numeric base.
- More fractional digits = smaller change (`0.11` → `0.111` → `0.112` is finer than a 0.11 → 0.12 jump).
- Bump the version on **every** shipped change so the user can see at a glance that a build is new.
- Do not jump to `1.0` early; numeric minor bumps (`0.12`, `0.13`, …) are the normal progression until the 99% web milestone.

## License

Foren is source-available under the [PolyForm Noncommercial License 1.0.0](https://polyformproject.org/licenses/noncommercial/1.0.0/). You may use, modify and share it for any noncommercial purpose; commercial use requires separate permission from the copyright holder. This is not an OSI-approved open-source license.

Copyright (c) 2026 Frisk.
