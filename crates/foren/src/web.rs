use std::collections::HashMap;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use foren_core::css;
use foren_core::css::Color;
use foren_core::html::{self, Element, Node};
use foren_core::layout::PageLayout;
use foren_core::net;
use foren_core::url::Url;

pub(crate) mod find;

const MAIN_TIMEOUT: Duration = Duration::from_secs(6);
const SUBRESOURCE_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_PARALLEL_FETCHES: usize = 4;
const MAX_IMAGE_PROBES: usize = 24;
const MAX_IMAGE_PROBE_WORKERS: usize = 6;

/// Request payload for a navigation that is not a plain GET (currently form POST).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestData {
    pub method: String,
    pub body: Vec<u8>,
    pub content_type: Option<String>,
}

impl RequestData {
    #[cfg(test)]
    pub fn post(body: Vec<u8>, content_type: Option<String>) -> Self {
        Self {
            method: "POST".to_string(),
            body,
            content_type,
        }
    }
}

pub struct LoadedFont {
    pub family: String,
    pub bold: bool,
    pub bytes: Vec<u8>,
}

pub struct LoadedPage {
    pub final_url: String,
    pub base_url: String,
    pub title: Option<String>,
    pub html: String,
    pub styles: css::DocumentStyles,
    pub fonts: Vec<LoadedFont>,
    pub needs_js: bool,
    pub scripts_pending: bool,
    pub favicon_url: Option<String>,
}

pub enum SessionState {
    Loading,
    Ready(LoadedPage),
    Failed(String),
}

pub struct PageUpdate {
    pub html: String,
    pub title: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextSelection {
    pub anchor_item: usize,
    pub anchor_char: usize,
    pub focus_item: usize,
    pub focus_char: usize,
}

pub use foren_core::layout::NodeBox as LayoutBox;

pub enum ClipboardRequest {
    Read,
    Write(String),
}

#[derive(Clone, Debug)]
pub enum ClipboardReply {
    Denied,
    Copied,
    Text(String),
}

#[derive(Clone, Debug)]
pub enum UiEvent {
    Clipboard(ClipboardReply),
    Fragment(String),
    Scroll {
        y: f32,
        max: f32,
        client_width: f32,
        client_height: f32,
        scroll_height: f32,
    },
    Pointer {
        phase: crate::page_input::PointerPhase,
        node_id: Option<u32>,
        x: f32,
        y: f32,
        button: i32,
        buttons: u32,
        modifiers: egui::Modifiers,
    },
    Wheel {
        node_id: Option<u32>,
        x: f32,
        y: f32,
        delta_x: f32,
        delta_y: f32,
        delta_mode: u32,
        modifiers: egui::Modifiers,
    },
    Key {
        pressed: bool,
        key: String,
        code: String,
        key_code: u32,
        modifiers: egui::Modifiers,
        repeat: bool,
        editing: bool,
    },
    Resize {
        width: f32,
        height: f32,
    },
    Click {
        node_id: u32,
        x: f32,
        y: f32,
    },
    Hover {
        node_id: Option<u32>,
        x: f32,
        y: f32,
    },
    InputValue {
        node_id: u32,
        value: String,
        commit: bool,
    },
    FinishEditing {
        node_id: u32,
    },
    SelectOption {
        node_id: u32,
        option_id: u32,
    },
    SubmitForm {
        node_id: u32,
    },
    LayoutBoxes {
        boxes: Vec<LayoutBox>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct CanvasGradientStop {
    pub offset: f32,
    pub color: Color,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CanvasGradient {
    pub radial: bool,
    // linear: x0,y0 -> x1,y1; radial: inner circle (x0,y0,r0) -> outer (x1,y1,r1)
    pub x0: f32,
    pub y0: f32,
    pub r0: f32,
    pub x1: f32,
    pub y1: f32,
    pub r1: f32,
    pub stops: Vec<CanvasGradientStop>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanvasTextAlign {
    Start,
    End,
    Left,
    Right,
    Center,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanvasTextBaseline {
    Top,
    Hanging,
    Middle,
    Alphabetic,
    Ideographic,
    Bottom,
}

#[derive(Clone, Debug)]
pub enum CanvasOp {
    Circle {
        x: f32,
        y: f32,
        r: f32,
        color: Color,
        shadow_blur: f32,
        shadow_color: Option<Color>,
        gradient: Option<CanvasGradient>,
    },
    Line { x1: f32, y1: f32, x2: f32, y2: f32, width: f32, color: Color },
    Rect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        color: Color,
        gradient: Option<CanvasGradient>,
    },
    Polygon {
        points: Vec<(f32, f32)>,
        color: Color,
        gradient: Option<CanvasGradient>,
    },
    /// Canvas text in canvas (device) coordinates. `rotation` is clockwise in
    /// radians and `font_size`/`max_width`/`stroke_width` are already scaled by
    /// the canvas transform at record time.
    Text {
        x: f32,
        y: f32,
        text: String,
        font_size: f32,
        color: Color,
        bold: bool,
        mono: bool,
        family: Option<String>,
        align: CanvasTextAlign,
        baseline: CanvasTextBaseline,
        rotation: f32,
        max_width: f32,
        stroke: bool,
        stroke_width: f32,
    },
    /// `drawImage`: destination rect and source crop are kept in user-space
    /// units plus the affine matrix captured at draw time, so the renderer can
    /// resolve natural image dimensions for the 3-argument form.
    Image {
        src: String,
        sx: f32,
        sy: f32,
        sw: f32,
        sh: f32,
        dx: f32,
        dy: f32,
        dw: f32,
        dh: f32,
        natural_w: f32,
        natural_h: f32,
        a: f32,
        b: f32,
        c: f32,
        d: f32,
        e: f32,
        f: f32,
    },
    /// A partial `clearRect`; `points` is the transformed convex quad (empty
    /// when only the axis-aligned `x/y/w/h` bounds are needed).
    Clear {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        points: Vec<(f32, f32)>,
    },
}

#[derive(Clone, Debug)]
pub struct CanvasFrame {
    pub index: usize,
    pub width: f32,
    pub height: f32,
    pub ops: Vec<CanvasOp>,
    /// RGBA8 pixels in top-left origin (a WebGL-rendered frame). `None` for
    /// ordinary 2D canvas frames, which are drawn from `ops` instead.
    pub pixels: Option<(u32, u32, Vec<u8>)>,
    /// Monotonically increasing sequence number for this canvas frame; the
    /// renderer uses it to avoid re-uploading an unchanged texture.
    pub seq: u64,
}

pub enum PageMsg {
    Clipboard(ClipboardRequest),
    ScrollTo(f32),
    ScrollToFragment(String),
    Focus(Option<u32>),
    Navigate(crate::js::PendingNavigation),
    Loaded(Box<LoadedPage>),
    Update(Box<PageUpdate>),
    Canvas(Box<CanvasFrame>),
    Failed(String),
}

pub struct CachedLayout {
    pub interaction: foren_core::interaction::InteractionState,
    pub find_matches: find::PageMatches,
    pub width: f32,
    pub height: f32,
    pub zoom: f32,
    pub layout: PageLayout,
    /// When CSS animations for this page started; layout is recomputed as time advances.
    pub anim_start: std::time::Instant,
    /// Elapsed animation time (ms) used for the cached layout.
    pub anim_time_ms: f32,
}

pub struct WebSession {
    pub url: String,
    pub state: SessionState,
    pub layout_cache: Option<CachedLayout>,
    pub scroll_offset: f32,
    /// Most recent vertical scroll request, in CSS px until layout knows the zoom.
    pub requested_scroll: Option<f32>,
    pub clipboard_request: Option<(ClipboardRequest, Instant)>,
    pub requested_fragment: Option<String>,
    /// Stable target for CSS and for scrolling after a disclosure opens.
    pub target_node: Option<u32>,
    pub canvas_frames: Vec<Option<CanvasFrame>>,
    /// Last UI event values sent to the page worker (throttles duplicate events).
    pub last_scroll_sent: Option<(f32, f32, f32)>,
    pub last_viewport_sent: Option<(f32, f32)>,
    pub input: crate::page_input::PageInput,
    /// Birth time (animation-time ms) per stable DOM node id; populated by the
    /// web page view and preserved across same-page updates.
    pub node_births: HashMap<u32, f32>,
    /// Stable DOM node id currently hovered, if any; updated by the web page
    /// view and reset on a new page load.
    pub hovered_node: Option<u32>,
    /// Active text selection in the current page layout; preserved across
    /// same-page DOM updates, cleared on a new page load.
    pub selection: Option<TextSelection>,
    /// Favicon URL for the loaded page, shown in the tab strip once fetched.
    pub favicon_url: Option<String>,
    /// Page focus may be on a button, link or control without a native editor.
    pub dom_focus: Option<u32>,
    pub focus_changed: bool,
    /// Stable node id of the control using the native text editor.
    pub focused_control: Option<u32>,
    /// Stable node id and pending text buffer for the focused form control.
    pub input_buffer: Option<(u32, String)>,
    /// Last hash of layout boxes sent to the page worker (throttles duplicate sends).
    pub last_boxes_hash: u64,
    /// Start time for page CSS animations; preserved across same-page DOM updates.
    pub anim_start: std::time::Instant,
    rx: Option<Receiver<PageMsg>>,
    event_tx: Option<Sender<UiEvent>>,
    alive: Arc<AtomicBool>,
    pending_updated: bool,
}

pub enum Poll {
    Navigate(crate::js::PendingNavigation),
    None,
    Loaded {
        title: Option<String>,
        fonts: Vec<LoadedFont>,
        favicon_url: Option<String>,
        final_url: String,
    },
    Updated {
        title: Option<String>,
    },
    Canvas,
    Failed,
}

impl WebSession {
    pub fn start(url: &str, ctx: &egui::Context) -> Self {
        Self::start_with_request(url, None, ctx)
    }

    /// Start a page session with an optional non-GET request payload (form POST).
    pub fn start_with_request(
        url: &str,
        request: Option<RequestData>,
        ctx: &egui::Context,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let url_owned = url.to_string();
        let worker_alive = Arc::clone(&alive);
        let repaint_ctx = ctx.clone();
        // Leave headroom for nested markup and script callbacks.
        let spawned = thread::Builder::new()
            .name("foren-page".into())
            .stack_size(32 * 1024 * 1024)
            .spawn(move || {
                page_worker(
                    url_owned,
                    request,
                    tx,
                    worker_alive,
                    repaint_ctx,
                    Some(event_rx),
                );
            });
        match spawned {
            Ok(_) => Self {
                url: url.to_string(),
                state: SessionState::Loading,
                layout_cache: None,
                scroll_offset: 0.0,
                requested_scroll: None,
                clipboard_request: None,
                requested_fragment: None,
                target_node: None,
                canvas_frames: Vec::new(),
                last_scroll_sent: None,
                last_viewport_sent: None,
                input: Default::default(),
                node_births: HashMap::new(),
                hovered_node: None,
                selection: None,
                favicon_url: None,
                dom_focus: None,
                focus_changed: false,
                focused_control: None,
                input_buffer: None,
                last_boxes_hash: 0,
                anim_start: std::time::Instant::now(),
                rx: Some(rx),
                event_tx: Some(event_tx),
                alive,
                pending_updated: false,
            },
            Err(err) => Self {
                url: url.to_string(),
                state: SessionState::Failed(format!("Could not start the page worker: {err}")),
                layout_cache: None,
                scroll_offset: 0.0,
                requested_scroll: None,
                clipboard_request: None,
                requested_fragment: None,
                target_node: None,
                canvas_frames: Vec::new(),
                last_scroll_sent: None,
                last_viewport_sent: None,
                input: Default::default(),
                node_births: HashMap::new(),
                hovered_node: None,
                selection: None,
                favicon_url: None,
                dom_focus: None,
                focus_changed: false,
                focused_control: None,
                input_buffer: None,
                last_boxes_hash: 0,
                anim_start: std::time::Instant::now(),
                rx: None,
                event_tx: None,
                alive,
                pending_updated: false,
            },
        }
    }

    /// Change the fragment without discarding the live document or its form state.
    pub fn jump_to_fragment(&mut self, url: &str) -> bool {
        let SessionState::Ready(page) = &mut self.state else {
            return false;
        };
        let (old, old_hash) = self.url.split_once('#').unwrap_or((&self.url, ""));
        let (new, hash) = url.split_once('#').unwrap_or((url, ""));
        if old != new || (!url.contains('#') && old_hash.is_empty()) {
            return false;
        }
        self.target_node = fragment_node(&page.html, hash);
        self.requested_fragment = Some(hash.to_owned());
        self.requested_scroll = None;
        if self.url != url {
            if page.base_url == page.final_url {
                page.base_url = url.to_owned();
            }
            page.final_url = url.to_owned();
            self.url = url.to_owned();
        }
        // Re-following a link can reveal content collapsed since the last jump.
        if let Some(tx) = &self.event_tx {
            let _ = tx.send(UiEvent::Fragment(url.to_owned()));
        }
        true
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.state, SessionState::Loading)
    }

    pub fn event_sender(&self) -> Option<Sender<UiEvent>> {
        self.event_tx.clone()
    }

    /// Only the active view may supply clipboard data. Take the request before
    /// using either callback so a later frame cannot grant the same request twice.
    pub fn resolve_clipboard(
        &mut self,
        allow: bool,
        read: impl FnOnce() -> Option<String>,
        write: impl FnOnce(String),
    ) {
        let (Some((request, _)), Some(tx)) = (self.clipboard_request.take(), &self.event_tx) else {
            return;
        };
        let reply = match request {
            _ if !allow => ClipboardReply::Denied,
            ClipboardRequest::Read => read().map_or(ClipboardReply::Denied, ClipboardReply::Text),
            ClipboardRequest::Write(text) => {
                write(text);
                ClipboardReply::Copied
            }
        };
        let _ = tx.send(UiEvent::Clipboard(reply));
    }

    pub fn deny_clipboard(&mut self) {
        self.resolve_clipboard(false, || None, |_| {});
    }

    pub fn deactivate_input(&mut self) {
        self.deny_clipboard();
        self.input.deactivate(&mut |event| {
            if let Some(tx) = &self.event_tx {
                let _ = tx.send(event);
            }
        });
    }

    pub fn poll(&mut self) -> Poll {
        // Drain new messages even when a canvas frame deferred a title update.
        // Another repaint is not guaranteed after this poll.
        let pending = std::mem::take(&mut self.pending_updated);
        let mut updated_title = match &self.state {
            SessionState::Ready(page) if pending => Some(page.title.clone()),
            _ => None,
        };
        let mut canvas_seen = false;
        loop {
            let message = match &self.rx {
                Some(rx) => match rx.try_recv() {
                    Ok(msg) => Some(msg),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        self.rx = None;
                        self.event_tx = None;
                        self.clipboard_request = None;
                        if matches!(self.state, SessionState::Loading) {
                            self.state =
                                SessionState::Failed("The page worker exited unexpectedly.".into());
                            self.layout_cache = None;
                            self.scroll_offset = 0.0;
                            self.canvas_frames.clear();
                            self.pending_updated = false;
                            return Poll::Failed;
                        }
                        break;
                    }
                },
                None => break,
            };
            match message {
                Some(PageMsg::Clipboard(request)) => {
                    if matches!(self.state, SessionState::Ready(_)) {
                        self.clipboard_request = Some((request, Instant::now()));
                    }
                }
                Some(PageMsg::Focus(id)) => {
                    self.dom_focus = id;
                    self.focus_changed = true;
                }
                Some(PageMsg::ScrollTo(y)) => {
                    if y.is_finite() {
                        self.requested_scroll = Some(y);
                    }
                }
                Some(PageMsg::ScrollToFragment(url)) => {
                    // Ignore late requests from a fragment already left behind.
                    if url == self.url {
                        if let (SessionState::Ready(page), Some((_, hash))) =
                            (&self.state, url.split_once('#'))
                        {
                            self.target_node = fragment_node(&page.html, hash);
                            self.requested_fragment = Some(hash.to_owned());
                        }
                    }
                }
                Some(PageMsg::Navigate(nav)) => {
                    self.deny_clipboard();
                    self.pending_updated = updated_title.is_some();
                    return Poll::Navigate(nav);
                }
                Some(PageMsg::Loaded(page)) => {
                    self.clipboard_request = None;
                    let mut page = *page;
                    if !page.scripts_pending {
                        self.event_tx = None;
                    }
                    let title = page.title.clone();
                    let fonts = std::mem::take(&mut page.fonts);
                    let favicon_url = page.favicon_url.clone();
                    let final_url = page.final_url.clone();
                    self.target_node = final_url.split_once('#').and_then(|(_, h)| fragment_node(&page.html, h));
                    self.state = SessionState::Ready(page);
                    self.layout_cache = None;
                    self.scroll_offset = 0.0;
                    self.canvas_frames.clear();
                    self.requested_scroll = None;
                    self.requested_fragment =
                        final_url.split_once('#').map(|(_, hash)| hash.to_owned());
                    self.node_births.clear();
                    self.hovered_node = None;
                    self.input = Default::default();
                    self.last_viewport_sent = None;
                    self.last_scroll_sent = None;
                    self.selection = None;
                    self.favicon_url = favicon_url.clone();
                    self.dom_focus = None;
                    self.focus_changed = false;
                    self.focused_control = None;
                    self.input_buffer = None;
                    self.last_boxes_hash = 0;
                    self.pending_updated = false;
                    self.anim_start = std::time::Instant::now();
                    return Poll::Loaded {
                        title,
                        fonts,
                        favicon_url,
                        final_url,
                    };
                }
                Some(PageMsg::Canvas(frame)) => {
                    let frame = *frame;
                    let index = frame.index;
                    if self.canvas_frames.len() <= index {
                        self.canvas_frames.resize(index + 1, None);
                    }
                    self.canvas_frames[index] = Some(frame);
                    canvas_seen = true;
                }
                Some(PageMsg::Update(update)) => {
                    let update = *update;
                    if let SessionState::Ready(page) = &mut self.state {
                        let mut changed = false;
                        if page.scripts_pending {
                            page.scripts_pending = false;
                            changed = true;
                        }
                        if page.html != update.html {
                            page.html = update.html;
                            if let Some(hash) = self.requested_fragment.as_deref() {
                                self.target_node = fragment_node(&page.html, hash);
                            }
                            page.needs_js = false;
                            self.layout_cache = None;
                            changed = true;
                        }
                        if let Some(t) = &update.title {
                            if !t.trim().is_empty() && page.title.as_deref() != Some(t.as_str()) {
                                page.title = Some(t.clone());
                                changed = true;
                            }
                        }
                        if changed {
                            updated_title = Some(page.title.clone());
                        }
                    }
                }
                Some(PageMsg::Failed(err)) => {
                    self.clipboard_request = None;
                    self.state = SessionState::Failed(err);
                    self.layout_cache = None;
                    self.scroll_offset = 0.0;
                    self.canvas_frames.clear();
                    self.pending_updated = false;
                    return Poll::Failed;
                }
                None => break,
            }
        }
        if canvas_seen && !pending {
            self.pending_updated = updated_title.is_some();
            return Poll::Canvas;
        }
        match updated_title {
            Some(title) => Poll::Updated { title },
            None => Poll::None,
        }
    }
}

impl Drop for WebSession {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
    }
}

fn page_worker(
    url: String,
    request: Option<RequestData>,
    tx: Sender<PageMsg>,
    alive: Arc<AtomicBool>,
    ctx: egui::Context,
    events: Option<Receiver<UiEvent>>,
) {
    let page = match fetch_page_with_request(&url, request.as_ref(), &alive) {
        Ok(page) => page,
        Err(err) => {
            let _ = tx.send(PageMsg::Failed(err));
            ctx.request_repaint();
            return;
        }
    };
    run_loaded_page(page, tx, alive, ctx, events);
}

fn run_loaded_page(
    page: LoadedPage,
    tx: Sender<PageMsg>,
    alive: Arc<AtomicBool>,
    ctx: egui::Context,
    events: Option<Receiver<UiEvent>>,
) {
    let document_url = Url::parse(&page.final_url).ok();
    let html_for_js = page.scripts_pending.then(|| page.html.clone());
    if tx.send(PageMsg::Loaded(Box::new(page))).is_err() {
        return;
    }
    ctx.request_repaint();
    if let Some(html_for_js) = html_for_js {
        let repaint_ctx = ctx.clone();
        let repaint = move || repaint_ctx.request_repaint();
        crate::js::run_page_scripts_with_events(
            html_for_js,
            document_url,
            &tx,
            &alive,
            repaint,
            events,
        );
    }
}

#[cfg(test)]
fn fetch_page(url_str: &str, alive: &AtomicBool) -> Result<LoadedPage, String> {
    fetch_page_with_request(url_str, None, alive)
}

fn fetch_page_with_request(
    url_str: &str,
    request: Option<&RequestData>,
    alive: &AtomicBool,
) -> Result<LoadedPage, String> {
    let mut current = url_str.to_string();
    let mut pending_request = request.cloned();
    for _ in 0..4 {
        let page = fetch_page_once(&current, pending_request.as_ref(), alive)?;
        if let Some(next) = meta_refresh_target(&page.html, &page.base_url, 2.0) {
            if next != page.final_url {
                current = next;
                // A meta refresh is a fresh GET, never a re-submission.
                pending_request = None;
                continue;
            }
        }
        return Ok(page);
    }
    Err("too many meta refresh redirects".to_string())
}

fn meta_refresh_target(html_text: &str, base: &str, max_delay: f32) -> Option<String> {
    let doc = html::parse(html_text);
    let meta = doc.find("meta")?;
    let http_equiv = meta.attr("http-equiv")?.trim();
    if !http_equiv.eq_ignore_ascii_case("refresh") {
        return None;
    }
    let content = meta.attr("content")?;
    let (delay_part, rest) = match content.split_once(';') {
        Some((d, r)) => (d.trim(), r),
        None => (content.trim(), ""),
    };
    let delay: f32 = delay_part.parse().ok()?;
    if !delay.is_finite() || delay < 0.0 || delay > max_delay {
        return None;
    }
    let lower = rest.to_ascii_lowercase();
    let idx = lower.find("url=")?;
    let mut target = rest[idx + 4..].trim();
    if target.starts_with('\'') || target.starts_with('"') {
        let quote = target.chars().next()?;
        target = target[1..].strip_suffix(quote).unwrap_or(&target[1..]);
    }
    let target = target.trim();
    if target.is_empty() {
        return None;
    }
    let base_url = Url::parse(base).ok()?;
    let resolved = base_url.join(target).ok()?;
    if matches!(resolved.scheme.as_str(), "http" | "https") {
        Some(resolved.to_string())
    } else {
        None
    }
}

fn fetch_page_once(
    url_str: &str,
    request: Option<&RequestData>,
    alive: &AtomicBool,
) -> Result<LoadedPage, String> {
    let url = Url::parse(url_str).map_err(|e| e.to_string())?;
    let response = match request {
        None => {
            net::fetch_cancellable(&url, MAIN_TIMEOUT, alive).map_err(|e| e.to_string())?
        }
        Some(data) => {
            let method = if data.method.trim().is_empty() {
                "POST"
            } else {
                data.method.trim()
            };
            let mut req = net::HttpRequest::new(url.clone(), method);
            req.body = data.body.clone();
            if let Some(ct) = &data.content_type {
                req.headers.push(("Content-Type".to_string(), ct.clone()));
            }
            req.timeout = MAIN_TIMEOUT;
            net::fetch_request(&req, Some(alive)).map_err(|e| e.to_string())?
        }
    };
    let content_type_opt = response.header("content-type").map(|s| s.to_string());
    let final_url = response.final_url.to_string();
    let (body_text, _charset) = net::decode_body(&response.body, content_type_opt.as_deref());

    if response.status >= 400 && body_text.trim().is_empty() {
        return Err(format!("HTTP {} {}", response.status, response.reason));
    }

    let content_type = content_type_opt.unwrap_or_default();
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let sniff_html = text_looks_like_html(&body_text);
    let is_html = mime.is_empty()
        || mime.contains("html")
        || mime.contains("xml")
        || (mime == "application/octet-stream" && sniff_html);
    let is_text = mime.starts_with("text/")
        || matches!(
            mime.as_str(),
            "application/json"
                | "application/javascript"
                | "application/x-javascript"
                | "application/ecmascript"
                | "application/x-ecmascript"
        )
        || mime.ends_with("+json");

    let (html, title, styles, fonts, needs_js, has_scripts, base_url, favicon_url) = if is_html {
        let mut doc = html::parse(&body_text);
        let title = css::document_title(&doc);
        let base_url = document_base_url(&doc, &final_url);
        let favicon_url = favicon_url_from_doc(&doc, &base_url, &final_url);
        let base = Url::parse(&base_url).ok();
        // Resolve <picture>/<source>, srcset/sizes and lazy data-* attributes
        // into each <img src> before probing, serialization and JS see them.
        html::resolve_responsive_images(&mut doc);
        inject_image_dimensions(&mut doc, base.as_ref(), alive);
        let mut styles = load_linked_stylesheets(&doc, base.as_ref(), |url| fetch_stylesheet(url, alive));
        let has_scripts = needs_dom_worker(&doc);
        let html = serialize_page(&mut doc, has_scripts);
        let sheets = styles.for_viewport(
            &doc,
            css::Viewport {
                width: 1280.0,
                height: 800.0,
            },
        );
        let faces: Vec<css::FontFace> = sheets
            .iter()
            .flat_map(|sheet| sheet.font_faces.iter().cloned())
            .collect();
        let fonts = fetch_fonts(&faces, base.as_ref(), alive);
        let noscript_text = doc
            .find("noscript")
            .map(|n| n.text_content().to_ascii_lowercase())
            .unwrap_or_default();
        let needs_js = noscript_text.contains("javascript");
        (
            html,
            title,
            styles,
            fonts,
            needs_js,
            has_scripts,
            base_url,
            favicon_url,
        )
    } else if is_text {
        let escaped = escape_html(&body_text);
        let wrapped = format!(
            "<html><body style=\"margin:16px\"><pre style=\"white-space:pre-wrap; font-family:monospace; font-size:13px\">{escaped}</pre></body></html>"
        );
        (
            wrapped,
            None,
            css::DocumentStyles::default(),
            Vec::new(),
            false,
            false,
            final_url.clone(),
            fallback_favicon_url(&final_url),
        )
    } else {
        let label = if mime.starts_with("image/") {
            format!("{content_type} (image content cannot be shown as a page)")
        } else if content_type.trim().is_empty() {
            "application/octet-stream".to_string()
        } else {
            content_type.clone()
        };
        return Err(format!(
            "Unsupported content type: {label}. Foren can display HTML and plain text for now."
        ));
    };

    Ok(LoadedPage {
        final_url,
        base_url,
        title,
        html,
        styles,
        fonts,
        needs_js,
        scripts_pending: has_scripts,
        favicon_url,
    })
}

// Static pages have no JS worker to tag their elements. Give styled pages
// stable hover targets and retain destination boxes for fragment links.
fn serialize_page(doc: &mut Element, has_worker: bool) -> String {
    if !has_worker {
        let styled = doc.find("style").is_some() || doc.find("link").is_some();
        let mut stack = vec![(&mut *doc, false)];
        let mut id = 0u32;
        while let Some((el, inside_link)) = stack.pop() {
            el.attrs.retain(|(key, _)| key != "data-foren-node-id");
            // A link may have no direct text, e.g. <a><strong>Next</strong></a>.
            // Its inline children provide the geometry used to focus it.
            let inside_link = inside_link || el.name == "a" || el.attr("tabindex").is_some();
            if el.name != "#document"
                && (styled || inside_link || el.attr("id").is_some() || el.attr("style").is_some())
            {
                id += 1;
                el.attrs
                    .push(("data-foren-node-id".into(), Some(id.to_string())));
            }
            stack.extend(
                el.children
                    .iter_mut()
                    .rev()
                    .filter_map(|child| match child {
                        Node::Element(el) => Some((el, inside_link)),
                        Node::Text(_) => None,
                    }),
            );
        }
    }
    html::serialize_document(doc)
}

/// Resolve against the current snapshot only when jumping. No per-frame
/// anchor index is needed, and a script may have changed an id since load.
fn fragment_node(html: &str, hash: &str) -> Option<u32> {
    if hash.is_empty() {
        return None;
    }
    let name = foren_core::url::percent_decode_lossy(hash);
    let mut legacy = None;
    for token in html::Tokenizer::new(html) {
        let html::Token::StartTag(tag) = token else {
            continue;
        };
        let attr = |key| {
            tag.attrs
                .iter()
                .find(|(k, _)| k == key)
                .and_then(|(_, v)| v.as_deref())
        };
        let target = attr("id") == Some(name.as_str());
        if !target && (legacy.is_some() || tag.name != "a" || attr("name") != Some(name.as_str())) {
            continue;
        }
        let Some(id) = attr("data-foren-node-id").and_then(|v| v.parse::<u32>().ok()) else {
            continue;
        };
        if target {
            return Some(id);
        }
        legacy = Some(id);
    }
    legacy
}

// Even without a script tag, interactive controls need stable node ids,
// validation and default actions. Static documents can skip QuickJS entirely.
fn needs_dom_worker(doc: &Element) -> bool {
    let mut stack = vec![doc];
    while let Some(el) = stack.pop() {
        if matches!(
            el.name.as_str(),
            "script" | "input" | "textarea" | "select" | "button" | "details"
        ) || el.attrs.iter().any(|(name, value)| {
            name.starts_with("on")
                && name.len() > 2
                && value.as_ref().is_some_and(|code| !code.trim().is_empty())
        }) {
            return true;
        }
        if !matches!(el.name.as_str(), "template" | "noscript") {
            stack.extend(el.children.iter().filter_map(|child| match child {
                Node::Element(el) => Some(el),
                Node::Text(_) => None,
            }));
        }
    }
    false
}

fn document_base_url(doc: &html::Element, final_url: &str) -> String {
    let mut hrefs: Vec<String> = Vec::new();
    collect_base_hrefs(doc, &mut hrefs);
    Url::parse(final_url)
        .ok()
        .and_then(|page| hrefs.iter().find_map(|href| resolve_base_href(&page, href)))
        .map_or_else(|| final_url.to_string(), |base| base.to_string())
}

pub(crate) fn resolve_base_href(page: &Url, href: &str) -> Option<Url> {
    let href = href.trim();
    if href.is_empty() {
        return None;
    }
    page.join(href)
        .ok()
        .filter(|url| matches!(url.scheme.as_str(), "http" | "https"))
}

fn collect_base_hrefs(el: &html::Element, out: &mut Vec<String>) {
    for child in &el.children {
        if let html::Node::Element(e) = child {
            if e.name == "base" {
                if let Some(href) = e.attr("href") {
                    out.push(href.to_string());
                }
            }
            collect_base_hrefs(e, out);
        }
    }
}

fn text_looks_like_html(text: &str) -> bool {
    let trimmed = text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let prefix: String = trimmed.chars().take(64).collect();
    let prefix = prefix.to_ascii_lowercase();
    prefix.starts_with("<!doctype") || prefix.starts_with("<html")
}

/// Priority for a `<link rel=...>` favicon candidate: 0 for `rel=icon`,
/// 1 for `rel="shortcut icon"` (or other multi-token icon rels), 2 for
/// apple-touch-icon variants.
fn favicon_rel_priority(rel: &str) -> Option<u8> {
    let mut has_icon = false;
    let mut has_shortcut = false;
    let mut apple = false;
    for token in rel.split_whitespace() {
        let token = token.to_ascii_lowercase();
        if token == "icon" {
            has_icon = true;
        } else if token == "shortcut" {
            has_shortcut = true;
        } else if token == "apple-touch-icon" || token == "apple-touch-icon-precomposed" {
            apple = true;
        }
    }
    if has_icon {
        Some(if has_shortcut { 1 } else { 0 })
    } else {
        apple.then_some(2)
    }
}

fn collect_favicon_hrefs(el: &html::Element, out: &mut Vec<(u8, String)>) {
    if el.name.eq_ignore_ascii_case("link") {
        if let Some(priority) = el.attr("rel").and_then(favicon_rel_priority) {
            if let Some(href) = el.attr("href") {
                let href = href.trim();
                if !href.is_empty() {
                    out.push((priority, href.to_string()));
                }
            }
        }
    }
    for child in &el.children {
        if let html::Node::Element(child) = child {
            collect_favicon_hrefs(child, out);
        }
    }
}

fn resolve_favicon_href(href: &str, base_url: &str) -> Option<String> {
    let href = href.trim();
    if href.is_empty() {
        return None;
    }
    if href
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
    {
        let rest = &href[5..];
        let is_image = rest
            .get(..6)
            .is_some_and(|kind| kind.eq_ignore_ascii_case("image/"));
        if is_image && href.contains(',') {
            return Some(href.to_string());
        }
        return None;
    }
    let base = Url::parse(base_url).ok();
    let resolved = resolve_http_url(href, base.as_ref())?;
    if resolved.host.is_empty() {
        return None;
    }
    Some(resolved.to_string())
}

/// Origin root `/favicon.ico` fallback for http/https pages only.
fn fallback_favicon_url(final_url: &str) -> Option<String> {
    let url = Url::parse(final_url).ok()?;
    if !matches!(url.scheme.as_str(), "http" | "https") || url.host.is_empty() {
        return None;
    }
    Some(format!(
        "{}://{}/favicon.ico",
        url.scheme,
        url.host_header()
    ))
}

/// Pick a favicon URL from a parsed document, preferring `rel=icon` /
/// `rel="shortcut icon"` over `apple-touch-icon`, then fall back to
/// `<origin>/favicon.ico` for http/https pages.
fn favicon_url_from_doc(doc: &html::Element, base_url: &str, final_url: &str) -> Option<String> {
    let mut candidates = Vec::new();
    collect_favicon_hrefs(doc, &mut candidates);
    candidates.sort_by_key(|(priority, _)| *priority);
    for (_, href) in candidates {
        if let Some(url) = resolve_favicon_href(&href, base_url) {
            return Some(url);
        }
    }
    fallback_favicon_url(final_url)
}

fn resolve_http_url(href: &str, base: Option<&Url>) -> Option<Url> {
    let url = if let Some(base) = base {
        base.join(href).ok()?
    } else {
        Url::parse(href).ok()?
    };
    if matches!(url.scheme.as_str(), "http" | "https") {
        Some(url)
    } else {
        None
    }
}

struct FontTask {
    family: String,
    bold: bool,
    url: Url,
}

fn collect_font_tasks(faces: &[css::FontFace], base: Option<&Url>) -> Vec<FontTask> {
    use std::collections::BTreeMap;
    let mut groups: BTreeMap<String, Vec<&css::FontFace>> = BTreeMap::new();
    for face in faces {
        if face.italic {
            continue;
        }
        groups
            .entry(face.family.trim().to_ascii_lowercase())
            .or_default()
            .push(face);
    }
    let mut tasks = Vec::new();
    for (family, list) in groups.into_iter().take(6) {
        for want_bold in [false, true] {
            if tasks.len() >= 12 {
                break;
            }
            let candidates: Vec<&css::FontFace> = list
                .iter()
                .copied()
                .filter(|f| (f.weight >= 600) == want_bold)
                .collect();
            if candidates.is_empty() {
                continue;
            }
            let target = if want_bold { 700i64 } else { 400i64 };
            let Some(face) = candidates
                .into_iter()
                .min_by_key(|f| (f.weight as i64 - target).abs())
            else {
                continue;
            };
            let Some(url) = resolve_http_url(&face.url, base) else {
                continue;
            };
            tasks.push(FontTask {
                family: family.clone(),
                bold: want_bold,
                url,
            });
        }
        if tasks.len() >= 12 {
            break;
        }
    }
    tasks
}

fn fetch_font(font_url: &Url, alive: &AtomicBool) -> Option<Vec<u8>> {
    let response = net::fetch_cancellable(font_url, SUBRESOURCE_TIMEOUT, alive).ok()?;
    if !(200..300).contains(&response.status)
        || response.body.len() < 12
        || response.body.len() > 4_000_000
    {
        return None;
    }
    // Validate TTF/OTF magic so we never feed HTML error pages into the font parser.
    let magic = &response.body[..4];
    let valid = matches!(magic, [0, 1, 0, 0] | b"OTTO" | b"true" | b"ttcf");
    if !valid {
        return None;
    }
    Some(response.body)
}

fn fetch_fonts(faces: &[css::FontFace], base: Option<&Url>, alive: &AtomicBool) -> Vec<LoadedFont> {
    let tasks = collect_font_tasks(faces, base);
    let fetched = parallel_map(&tasks, MAX_PARALLEL_FETCHES, |task| {
        fetch_font(&task.url, alive)
    });
    let mut out = Vec::new();
    for (task, result) in tasks.iter().zip(fetched.into_iter()) {
        if let Some(bytes) = result {
            out.push(LoadedFont {
                family: task.family.clone(),
                bold: task.bold,
                bytes,
            });
        }
    }
    out
}

fn fetch_stylesheet(url: &Url, alive: &AtomicBool) -> Option<(Url, String)> {
    let response = net::fetch_cancellable(url, SUBRESOURCE_TIMEOUT, alive).ok()?;
    if !(200..300).contains(&response.status) || response.body.len() > 8 * 1024 * 1024 {
        return None;
    }
    let (css_text, _) = net::decode_body(&response.body, response.header("content-type"));
    if css_text.trim().is_empty() {
        return None;
    }
    Some((response.final_url, css_text))
}

fn load_linked_stylesheets(
    doc: &Element,
    base: Option<&Url>,
    fetch: impl Fn(&Url) -> Option<(Url, String)> + Sync,
) -> css::DocumentStyles {
    // Fetch each href once, independently of media. A resize or DOM change
    // can activate a different set of links without repeating the request.
    let mut tasks = Vec::new();
    let mut stack = vec![doc];
    while let Some(el) = stack.pop() {
        if let Some(href) = css::stylesheet_href(el) {
            if !tasks.iter().any(|(key, _)| *key == href) {
                if let Some(url) = resolve_http_url(href, base) {
                    tasks.push((href, url));
                    if tasks.len() == 16 {
                        break;
                    }
                }
            }
        }
        for child in el.children.iter().rev() {
            if let Node::Element(child) = child {
                stack.push(child);
            }
        }
    }

    let results = parallel_map(&tasks, MAX_PARALLEL_FETCHES, |(href, url)| {
        let (final_url, text) = fetch(url)?;
        Some((href.to_string(), css::resolve_stylesheet_urls(&text, &final_url)))
    });
    css::DocumentStyles::new(results.into_iter().flatten())
}

/// Bounded parallel map preserving input order. Worker panics are contained and
/// yield `None` for that item rather than crashing the caller.
fn parallel_map<T, R, F>(items: &[T], max_workers: usize, f: F) -> Vec<Option<R>>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> Option<R> + Sync,
{
    if items.is_empty() {
        return Vec::new();
    }
    let worker_count = max_workers.max(1).min(items.len());
    let next_index = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<R>>> =
        Mutex::new((0..items.len()).map(|_| None).collect());
    thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            handles.push(scope.spawn(|| loop {
                let index = next_index.fetch_add(1, Ordering::Relaxed);
                if index >= items.len() {
                    break;
                }
                let outcome = panic::catch_unwind(AssertUnwindSafe(|| f(&items[index])));
                if let Ok(value) = outcome {
                    let mut guard = results
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard[index] = value;
                }
            }));
        }
        for handle in handles {
            // A panicking worker must not abort the whole page load.
            let _ = handle.join();
        }
    });
    results
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Intrinsic image dimensions
// ---------------------------------------------------------------------------

fn valid_dims(width: u32, height: u32) -> Option<(f32, f32)> {
    if width > 0 && height > 0 {
        Some((width as f32, height as f32))
    } else {
        None
    }
}

fn png_dimensions(bytes: &[u8]) -> Option<(f32, f32)> {
    if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    valid_dims(width, height)
}

fn gif_dimensions(bytes: &[u8]) -> Option<(f32, f32)> {
    if bytes.len() < 10 || !(bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return None;
    }
    let width = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
    let height = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
    valid_dims(width, height)
}

fn jpeg_dimensions(bytes: &[u8]) -> Option<(f32, f32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF {
        return None;
    }
    let mut i = if bytes[1] == 0xD8 { 2 } else { 0 };
    while i + 1 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0x00 {
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) || marker == 0xD8 {
            continue;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 {
            break;
        }
        let seg_end = i + seg_len;
        if seg_end > bytes.len() {
            break;
        }
        // SOF markers carry frame dimensions; skip DHT (C4), JPG (C8), DAC (CC).
        if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            if seg_len < 7 {
                return None;
            }
            let height = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let width = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            return valid_dims(width, height);
        }
        i = seg_end;
    }
    None
}

fn webp_dimensions(bytes: &[u8]) -> Option<(f32, f32)> {
    if bytes.len() < 20 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    match &bytes[12..16] {
        b"VP8 " => {
            if bytes.len() < 30 || &bytes[23..26] != b"\x9d\x01\x2a" {
                return None;
            }
            let raw_w = u16::from_le_bytes([bytes[26], bytes[27]]);
            let raw_h = u16::from_le_bytes([bytes[28], bytes[29]]);
            valid_dims((raw_w & 0x3FFF) as u32, (raw_h & 0x3FFF) as u32)
        }
        b"VP8L" => {
            if bytes.len() < 25 || bytes[20] != 0x2F {
                return None;
            }
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let width = (bits & 0x3FFF) + 1;
            let height = ((bits >> 14) & 0x3FFF) + 1;
            valid_dims(width, height)
        }
        b"VP8X" => {
            if bytes.len() < 30 {
                return None;
            }
            let width = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]) + 1;
            let height = u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]) + 1;
            valid_dims(width, height)
        }
        _ => None,
    }
}

fn raster_dimensions(bytes: &[u8]) -> Option<(f32, f32)> {
    png_dimensions(bytes)
        .or_else(|| gif_dimensions(bytes))
        .or_else(|| jpeg_dimensions(bytes))
        .or_else(|| webp_dimensions(bytes))
}

fn parse_svg_attributes(tag: &str) -> Vec<(String, String)> {
    let bytes = tag.as_bytes();
    let len = bytes.len();
    let mut attrs = Vec::new();
    let mut i = 0;
    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
            && bytes[i] != b'>'
        {
            i += 1;
        }
        if i == name_start {
            i += 1;
            continue;
        }
        let name = tag
            .get(name_start..i)
            .unwrap_or("")
            .to_ascii_lowercase();
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let value_start = i;
                while i < len && bytes[i] != quote {
                    i += 1;
                }
                value = tag.get(value_start..i).unwrap_or("").to_string();
                if i < len {
                    i += 1;
                }
            } else {
                let value_start = i;
                while i < len
                    && !bytes[i].is_ascii_whitespace()
                    && bytes[i] != b'/'
                    && bytes[i] != b'>'
                {
                    i += 1;
                }
                value = tag.get(value_start..i).unwrap_or("").to_string();
            }
        }
        attrs.push((name, value));
    }
    attrs
}

/// Parse a positive finite CSS/SVG length, accepting only unitless numbers or
/// a `px` suffix. Percentages, `em`, etc. are rejected.
fn parse_positive_px(value: &str) -> Option<f32> {
    let v = value.trim();
    let bytes = v.as_bytes();
    let v = if bytes.len() >= 2 && bytes[bytes.len() - 2..].eq_ignore_ascii_case(b"px") {
        v[..v.len() - 2].trim()
    } else {
        v
    };
    let n: f32 = v.parse().ok()?;
    if n.is_finite() && n > 0.0 {
        Some(n)
    } else {
        None
    }
}

fn parse_svg_viewbox(value: &str) -> Option<(f32, f32)> {
    let numbers: Option<Vec<f32>> = value
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<f32>().ok())
        .collect();
    let numbers = numbers?;
    if numbers.len() != 4 || numbers.iter().any(|n| !n.is_finite()) {
        return None;
    }
    let width = numbers[2];
    let height = numbers[3];
    if width > 0.0 && height > 0.0 {
        Some((width, height))
    } else {
        None
    }
}

fn svg_dimensions(bytes: &[u8]) -> Option<(f32, f32)> {
    let limit = bytes.len().min(256 * 1024);
    let text = String::from_utf8_lossy(&bytes[..limit]);
    let mut s = text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    loop {
        if let Some(rest) = s.strip_prefix("<?") {
            let end = rest.find("?>")?;
            s = rest[end + 2..].trim_start();
        } else if let Some(rest) = s.strip_prefix("<!--") {
            let end = rest.find("-->")?;
            s = rest[end + 3..].trim_start();
        } else if let Some(rest) = s.strip_prefix("<!") {
            let end = rest.find('>')?;
            s = rest[end + 1..].trim_start();
        } else {
            break;
        }
    }
    if !s
        .get(..4)
        .map_or(false, |prefix| prefix.eq_ignore_ascii_case("<svg"))
    {
        return None;
    }
    match s.as_bytes().get(4) {
        Some(b) if b.is_ascii_whitespace() || *b == b'>' || *b == b'/' => {}
        _ => return None,
    }

    let bytes = s.as_bytes();
    let mut i = 4;
    let mut quote: Option<u8> = None;
    let mut tag_end = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            tag_end = Some(i);
            break;
        }
        i += 1;
    }
    let tag_end = tag_end?;
    let attrs = parse_svg_attributes(s.get(4..tag_end)?);
    let find = |name: &str| {
        attrs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let width = find("width").and_then(parse_positive_px);
    let height = find("height").and_then(parse_positive_px);
    if let (Some(width), Some(height)) = (width, height) {
        return Some((width, height));
    }
    if let Some(view_box) = find("viewbox") {
        return parse_svg_viewbox(view_box);
    }
    None
}

fn looks_like_svg_markup(bytes: &[u8]) -> bool {
    let limit = bytes.len().min(4096);
    let text = String::from_utf8_lossy(&bytes[..limit]);
    let trimmed = text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let prefix: String = trimmed.chars().take(16).collect();
    let lower = prefix.to_ascii_lowercase();
    lower.starts_with("<svg") || lower.starts_with("<?xml")
}

/// Best-effort extraction of intrinsic image dimensions from raw response
/// bytes. Supports SVG (width/height or viewBox), PNG, GIF, JPEG and WebP.
/// Never panics on truncated or malformed input.
pub(crate) fn intrinsic_dimensions(bytes: &[u8], content_type: &str) -> Option<(f32, f32)> {
    if let Some(dims) = raster_dimensions(bytes) {
        return Some(dims);
    }
    let ct = content_type.to_ascii_lowercase();
    if ct.contains("svg") || looks_like_svg_markup(bytes) {
        return svg_dimensions(bytes);
    }
    None
}

fn compute_injected_dims(
    _width_attr: Option<&str>,
    _height_attr: Option<&str>,
    intrinsic_width: f32,
    intrinsic_height: f32,
) -> (Option<String>, Option<String>) {
    if !intrinsic_width.is_finite()
        || !intrinsic_height.is_finite()
        || intrinsic_width <= 0.0
        || intrinsic_height <= 0.0
    {
        return (None, None);
    }
    let (mut width, mut height) = (intrinsic_width as f64, intrinsic_height as f64);
    let max_dim = width.max(height);
    if max_dim > 4096.0 {
        let scale = 4096.0 / max_dim;
        width *= scale;
        height *= scale;
    }
    let format_capped = |v: f64| -> Option<String> {
        if !v.is_finite() || v <= 0.0 {
            return None;
        }
        let rounded = v.round().clamp(1.0, 4096.0);
        Some(format!("{}", rounded as u64))
    };
    (format_capped(width), format_capped(height))
}

fn set_element_attr(el: &mut Element, name: &str, value: String) {
    if let Some((_, slot)) = el
        .attrs
        .iter_mut()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
    {
        *slot = Some(value);
    } else {
        el.attrs.push((name.to_string(), Some(value)));
    }
}

fn apply_injected_dims(el: &mut Element, width: Option<String>, height: Option<String>) {
    if width.is_some() {
        set_element_attr(el, "data-foren-iw", width.unwrap());
    }
    if height.is_some() {
        set_element_attr(el, "data-foren-ih", height.unwrap());
    }
}

fn fetch_image_dimensions(url: &Url, alive: &AtomicBool) -> Option<(f32, f32)> {
    if !alive.load(Ordering::Relaxed) {
        return None;
    }
    let response = net::fetch_cancellable(url, SUBRESOURCE_TIMEOUT, alive).ok()?;
    if !(200..300).contains(&response.status) {
        return None;
    }
    let content_type = response.header("content-type").unwrap_or("");
    intrinsic_dimensions(&response.body, content_type)
}

fn inject_image_dimensions(doc: &mut Element, base: Option<&Url>, alive: &AtomicBool) {
    let mut images: Vec<&mut Element> = Vec::new();
    let mut stack: Vec<&mut Element> = vec![doc];
    while let Some(el) = stack.pop() {
        if el.name.eq_ignore_ascii_case("img") {
            images.push(el);
            continue;
        }
        for child in el.children.iter_mut().rev() {
            if let Node::Element(child_el) = child {
                stack.push(child_el);
            }
        }
    }

    let mut probe_indices = Vec::new();
    let mut tasks = Vec::new();
    for (idx, el) in images.iter().enumerate() {
        if tasks.len() >= MAX_IMAGE_PROBES {
            break;
        }
        let has_width = el.attr("data-foren-iw").and_then(parse_positive_px).is_some();
        let has_height = el.attr("data-foren-ih").and_then(parse_positive_px).is_some();
        if has_width && has_height {
            continue;
        }
        let Some(src) = el.attr("src") else {
            continue;
        };
        let src = src.trim();
        if src.is_empty() || src.get(..5).map_or(false, |p| p.eq_ignore_ascii_case("data:")) {
            continue;
        }
        let Some(url) = resolve_http_url(src, base) else {
            continue;
        };
        probe_indices.push(idx);
        tasks.push(url);
    }

    let results = parallel_map(&tasks, MAX_IMAGE_PROBE_WORKERS, |url| {
        fetch_image_dimensions(url, alive)
    });
    for (idx, result) in probe_indices.into_iter().zip(results.into_iter()) {
        let Some((intrinsic_width, intrinsic_height)) = result else {
            continue;
        };
        let el = &mut *images[idx];
        let (width, height) = compute_injected_dims(
            el.attr("width"),
            el.attr("height"),
            intrinsic_width,
            intrinsic_height,
        );
        apply_injected_dims(el, width, height);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_session(rx: Receiver<PageMsg>) -> WebSession {
        WebSession {
            url: "https://example.test/".to_string(),
            state: SessionState::Loading,
            layout_cache: None,
            scroll_offset: 0.0,
            requested_scroll: None,
            clipboard_request: None,
            requested_fragment: None,
            target_node: None,
            canvas_frames: Vec::new(),
            last_scroll_sent: None,
            last_viewport_sent: None,
            input: Default::default(),
            node_births: HashMap::new(),
            hovered_node: None,
            selection: None,
            favicon_url: None,
            dom_focus: None,
            focus_changed: false,
            focused_control: None,
            input_buffer: None,
            last_boxes_hash: 0,
            anim_start: std::time::Instant::now(),
            rx: Some(rx),
            event_tx: None,
            alive: Arc::new(AtomicBool::new(false)),
            pending_updated: false,
        }
    }

    mod interaction;

    #[test]
    fn forms_and_inline_handlers_get_a_worker_without_script_tags() {
        for markup in [
            "<form><input name=q></form>",
            "<textarea></textarea>",
            "<details>Content</details>",
            "<select></select>",
            "<button>Go</button>",
            "<body onload='start()'></body>",
            "<div OnClick='return false'>Go</div>",
            "<script>run()</script>",
        ] {
            assert!(needs_dom_worker(&html::parse(markup)), "{markup}");
        }
        for markup in [
            "<p>Plain text</p>",
            "<pre>&lt;script&gt;</pre>",
            "<a href='/'>Home</a>",
            "<template><input></template>",
            "<p onclick='  '>x</p>",
        ] {
            assert!(!needs_dom_worker(&html::parse(markup)), "{markup}");
        }
    }

    #[test]
    fn poll_stores_coalesces_and_resets_canvas_frames() {
        let (tx, rx) = mpsc::channel();
        let mut session = test_session(rx);
        let page = LoadedPage {
            final_url: "https://example.test/".into(),
            base_url: "https://example.test/".into(),
            title: Some("Old".into()),
            html: "<canvas data-foren-canvas-index=\"0\"></canvas>".into(),
            styles: css::DocumentStyles::default(),
            fonts: Vec::new(),
            needs_js: true,
            scripts_pending: false,
            favicon_url: None,
        };
        tx.send(PageMsg::Loaded(Box::new(page))).unwrap();
        assert!(matches!(session.poll(), Poll::Loaded { .. }));
        assert!(session.canvas_frames.is_empty());

        tx.send(PageMsg::Canvas(Box::new(CanvasFrame {
            index: 1,
            width: 20.0,
            height: 10.0,
            ops: vec![CanvasOp::Rect { x: 1.0, y: 2.0, w: 3.0, h: 4.0, color: Color::BLACK, gradient: None }],
            pixels: None,
            seq: 1,
        })))
        .unwrap();
        tx.send(PageMsg::Canvas(Box::new(CanvasFrame {
            index: 0,
            width: 640.0,
            height: 480.0,
            ops: Vec::new(),
            pixels: None,
            seq: 2,
        })))
        .unwrap();
        tx.send(PageMsg::Canvas(Box::new(CanvasFrame {
            index: 0,
            width: 640.0,
            height: 480.0,
            ops: vec![CanvasOp::Circle {
                x: 5.0,
                y: 6.0,
                r: 7.0,
                color: Color::WHITE,
                shadow_blur: 0.0,
                shadow_color: None,
                gradient: None,
            }],
            pixels: None,
            seq: 3,
        })))
        .unwrap();
        assert!(matches!(session.poll(), Poll::Canvas));
        assert_eq!(session.canvas_frames.len(), 2);
        let f0 = session.canvas_frames[0].as_ref().expect("frame 0");
        assert_eq!(f0.width, 640.0);
        assert_eq!(f0.ops.len(), 1);
        let f1 = session.canvas_frames[1].as_ref().expect("frame 1");
        assert_eq!(f1.height, 10.0);

        // Same-page update keeps canvas frames; canvas keeps priority for this poll
        // and the pending updated notification is delivered on the next poll.
        tx.send(PageMsg::Update(Box::new(PageUpdate {
            html: "<canvas data-foren-canvas-index=\"0\"></canvas><p>new</p>".into(),
            title: Some("New".into()),
        })))
        .unwrap();
        tx.send(PageMsg::Canvas(Box::new(CanvasFrame {
            index: 0,
            width: 640.0,
            height: 480.0,
            ops: Vec::new(),
            pixels: None,
            seq: 4,
        })))
        .unwrap();
        assert!(matches!(session.poll(), Poll::Canvas));
        assert_eq!(session.canvas_frames.len(), 2);
        assert!(matches!(session.poll(), Poll::Updated { .. }));

        let page2 = LoadedPage {
            final_url: "https://example.test/next".into(),
            base_url: "https://example.test/next".into(),
            title: Some("Next".into()),
            html: "<div>next</div>".into(),
            styles: css::DocumentStyles::default(),
            fonts: Vec::new(),
            needs_js: false,
            scripts_pending: false,
            favicon_url: None,
        };
        tx.send(PageMsg::Loaded(Box::new(page2))).unwrap();
        assert!(matches!(session.poll(), Poll::Loaded { .. }));
        assert!(session.canvas_frames.is_empty());
        assert!(matches!(session.poll(), Poll::None));
    }

    #[test]
    fn linked_stylesheets_keep_source_order_media_and_failed_slots() {
        let doc = html::parse(
            "<head><link rel='stylesheet' href='a.css'>\
             <style>p { color: red; font-size: 15px }</style>\
             <link rel='stylesheet' href='missing.css'>\
             <link rel='StyleSheet' href='b.css' media='(min-width: 600px)'>\
             <link rel='stylesheet' href='a.css' media='print'>\
             <link rel='stylesheet' href='disabled.css' disabled>\
             <link rel='alternate stylesheet' href='alt.css'></head><body><p>text</p></body>",
        );
        let base = Url::parse("https://example.test/dir/page.html").unwrap();
        let calls = AtomicUsize::new(0);
        let mut styles = load_linked_stylesheets(&doc, Some(&base), |url| {
            calls.fetch_add(1, Ordering::Relaxed);
            let text = match url.path.as_str() {
                "/dir/a.css" => "p { color: black; font-size: 10px }",
                "/dir/b.css" => "p { color: blue }",
                _ => return None,
            };
            Some((url.clone(), text.to_string()))
        });
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        let doc = html::parse(&html::serialize_document(&doc));
        let p = doc.find("p").unwrap();
        let mut computed = |width| {
            let vp = css::Viewport { width, height: 800.0 };
            let sheets = styles.for_viewport(&doc, vp);
            css::compute_style(p, &css::ComputedStyle::initial(), sheets, 16.0, vp, &[])
        };
        assert_eq!(computed(599.0).color, Color::rgb(255, 0, 0));
        let wide = computed(600.0);
        assert_eq!(wide.color, Color::rgb(0, 0, 255));
        assert_eq!(wide.font_size, 15.0);
    }

    #[test]
    fn linked_css_uses_redirect_destination_for_images_and_fonts() {
        let doc = html::parse(
            "<link rel='stylesheet' href='../theme.css'><style>p { margin: 0 }</style><p>text</p>",
        );
        let base = Url::parse("https://example.test/site/sub/").unwrap();
        let final_url = Url::parse("https://cdn.test/theme/v2/main.css?v=1").unwrap();
        let mut styles = load_linked_stylesheets(&doc, Some(&base), |url| {
            if url.to_string() != "https://example.test/site/theme.css" {
                return None;
            }
            Some((final_url.clone(), String::from(
                "@font-face { font-family: Demo; src: url(../demo.ttf) }\
                 p { background-image: url('icons/a b.png?x=1&y=2') }",
            )))
        });
        let doc = html::parse(&html::serialize_document(&doc));
        let sheets = styles.for_viewport(&doc, css::Viewport { width: 800.0, height: 600.0 });
        let fonts = collect_font_tasks(&sheets[0].font_faces, Some(&base));
        assert_eq!(fonts[0].url.to_string(), "https://cdn.test/theme/demo.ttf");
        let style = css::compute_style(
            doc.find("p").unwrap(), &css::ComputedStyle::initial(), sheets, 16.0,
            css::Viewport { width: 800.0, height: 600.0 }, &[],
        );
        assert_eq!(
            style.background_image_url.as_deref(),
            Some("https://cdn.test/theme/v2/icons/a%20b.png?x=1&y=2")
        );
    }

    #[test]
    fn linked_css_stays_out_of_html_and_js_snapshots() {
        let base = Url::parse("https://example.test/").unwrap();
        let doc = html::parse("<link rel='stylesheet' href='a.css'><p>text</p>");
        let text = r#"p::before { content: "</StYlE><script>&amp;<'"; }"#;
        let mut styles = load_linked_stylesheets(&doc, Some(&base), |url| Some((url.clone(), text.to_string())));
        let serialized = html::serialize_document(&doc);
        let js = crate::jsdom::Dom::from_html(&serialized);
        for snapshot in [serialized, js.serialize()] {
            let parsed = html::parse(&snapshot);
            assert!(parsed.find("style").is_none());
            assert!(parsed.find("script").is_none());
            let link = parsed.find("link").unwrap();
            assert_eq!(link.attr("href"), Some("a.css"));
            assert!(!snapshot.contains("amp;"));
            let sheets = styles.for_viewport(&parsed, css::Viewport::default());
            assert_eq!(sheets.len(), 1);
            assert_eq!(sheets[0].rules[0].declarations[0].1, r#""</StYlE><script>&amp;<'""#);
        }
    }

    #[test]
    fn parallel_map_preserves_order_and_contains_panics() {
        let items: Vec<usize> = (0..8).collect();
        let out = parallel_map(&items, 4, |n| {
            if *n == 5 {
                panic!("simulated worker panic");
            }
            Some(*n * 2)
        });
        for (i, value) in out.iter().enumerate() {
            if i == 5 {
                assert!(value.is_none());
            } else {
                assert_eq!(*value, Some(i * 2));
            }
        }
    }

    #[test]
    fn sniffs_html_prefix() {
        assert!(text_looks_like_html("  <!DOCTYPE html><html></html>"));
        assert!(text_looks_like_html("<html lang=\"en\">"));
        assert!(!text_looks_like_html("{\"html\": true}"));
    }

    #[test]
    fn resolves_document_base_href() {
        let doc = html::parse(
            "<html><head><base href=\"/docs/\"><base href=\"/ignored/\"></head><body></body></html>",
        );
        assert_eq!(
            document_base_url(&doc, "https://example.com/a/b.html"),
            "https://example.com/docs/"
        );
        let no_base = html::parse("<html><head></head></html>");
        assert_eq!(
            document_base_url(&no_base, "https://example.com/a/b.html"),
            "https://example.com/a/b.html"
        );
    }

    #[test]
    fn parses_meta_refresh_targets() {
        let immediate = "<html><head><meta http-equiv=\"refresh\" content=\"0; url=/next\"></head></html>";
        assert_eq!(
            meta_refresh_target(immediate, "https://example.com/old", 2.0).as_deref(),
            Some("https://example.com/next")
        );
        let quoted = "<meta http-equiv=\"Refresh\" content=\"1; URL='https://other.test/x?a=1&amp;b=2'\">";
        assert_eq!(
            meta_refresh_target(quoted, "https://example.com/", 2.0).as_deref(),
            Some("https://other.test/x?a=1&b=2")
        );
        let slow = "<meta http-equiv=\"refresh\" content=\"30; url=/later\">";
        assert_eq!(meta_refresh_target(slow, "https://example.com/", 2.0), None);
        let bad = "<meta http-equiv=\"refresh\" content=\"0; url=javascript:alert(1)\">";
        assert_eq!(meta_refresh_target(bad, "https://example.com/", 2.0), None);
    }

    #[test]
    fn meta_refresh_survives_serialization_round_trip() {
        let doc = html::parse(
            "<!DOCTYPE html><html><head><meta http-equiv=\"Refresh\" content=\"1; URL='/next?a=1&amp;b=2'\"></head><body><p>x</p></body></html>",
        );
        let out = html::serialize_document(&doc);
        assert_eq!(
            meta_refresh_target(&out, "https://example.com/dir/page", 2.0).as_deref(),
            Some("https://example.com/next?a=1&b=2")
        );
    }

    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0xDA, 0x63, 0xFC,
        0xCF, 0xC0, 0x50, 0x0F, 0x00, 0x04, 0x85, 0x01, 0x80, 0x84, 0xA9, 0x8C, 0x21, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    #[test]
    fn intrinsic_dimensions_reads_svg() {
        assert_eq!(
            intrinsic_dimensions(
                b"<svg width=\"144\" height=\"144\" viewBox=\"0 0 10 10\"></svg>",
                "image/svg+xml"
            ),
            Some((144.0, 144.0))
        );
        assert_eq!(
            intrinsic_dimensions(
                b"<?xml version=\"1.0\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0,0,24 12\"></svg>",
                "image/svg+xml"
            ),
            Some((24.0, 12.0))
        );
        assert_eq!(
            intrinsic_dimensions(
                b"<svg width=\"100%\" height=\"50%\" viewBox=\"-1 -2 30 15\">",
                ""
            ),
            Some((30.0, 15.0))
        );
        assert_eq!(
            intrinsic_dimensions(
                b"<svg width=\"10em\" height=\"20em\" viewBox=\"0 0 40 20\">",
                "text/plain"
            ),
            Some((40.0, 20.0))
        );
        assert_eq!(
            intrinsic_dimensions(b"<svg width=\"144.5px\" height=\"80px\">", ""),
            Some((144.5, 80.0))
        );
        assert_eq!(
            intrinsic_dimensions(b"<SVG WIDTH=\"10\" HEIGHT=\"20\">", ""),
            Some((10.0, 20.0))
        );
        assert_eq!(
            intrinsic_dimensions(b"<svg width=\"0\" height=\"80\">", "image/svg+xml"),
            None
        );
        assert_eq!(
            intrinsic_dimensions(b"<svg viewBox=\"0 0 0 10\">", "image/svg+xml"),
            None
        );
        assert_eq!(
            intrinsic_dimensions(b"<svg viewBox=\"0 0 10\">", "image/svg+xml"),
            None
        );
        assert_eq!(
            intrinsic_dimensions(b"<html></html>", "image/svg+xml"),
            None
        );
        assert_eq!(
            intrinsic_dimensions(b"<svg width=\"144\"", "image/svg+xml"),
            None
        );
    }

    #[test]
    fn intrinsic_dimensions_reads_png_gif_jpeg_and_webp() {
        assert_eq!(
            intrinsic_dimensions(PNG_1X1, "image/png"),
            Some((1.0, 1.0))
        );
        assert_eq!(intrinsic_dimensions(&PNG_1X1[..23], "image/png"), None);
        let mut bad_png = PNG_1X1.to_vec();
        bad_png[0] = 0;
        assert_eq!(intrinsic_dimensions(&bad_png, "image/png"), None);

        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&[10, 0, 20, 0, 0, 0, 0]);
        assert_eq!(intrinsic_dimensions(&gif, "image/gif"), Some((10.0, 20.0)));
        assert_eq!(intrinsic_dimensions(&gif[..9], "image/gif"), None);
        let gif87 = b"GIF87a\x01\x00\x02\x00\x00\x00\x00";
        assert_eq!(
            intrinsic_dimensions(gif87, "image/gif"),
            Some((1.0, 2.0))
        );

        let jpeg: Vec<u8> = vec![
            0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00,
            0x20, 0x00, 0x30, 0x03, 0x01, 0x22, 0x00, 0xFF, 0xD9,
        ];
        assert_eq!(
            intrinsic_dimensions(&jpeg, "image/jpeg"),
            Some((48.0, 32.0))
        );
        let jpeg_dht: Vec<u8> = vec![
            0xFF, 0xD8, 0xFF, 0xC4, 0x00, 0x08, 0, 0, 0, 0, 0, 0, 0xFF, 0xC2, 0x00, 0x0B, 0x08,
            0x00, 0x40, 0x00, 0x60, 0, 0, 0, 0, 0xFF, 0xD9,
        ];
        assert_eq!(
            intrinsic_dimensions(&jpeg_dht, "image/jpeg"),
            Some((96.0, 64.0))
        );
        assert_eq!(intrinsic_dimensions(&jpeg[..12], "image/jpeg"), None);
        assert_eq!(intrinsic_dimensions(&jpeg[..17], "image/jpeg"), None);

        let mut vp8x = Vec::from(&b"RIFF\x00\x00\x00\x00WEBPVP8X"[..]);
        vp8x.extend_from_slice(&[10, 0, 0, 0]);
        vp8x.extend_from_slice(&[0, 0, 0, 0, 99, 0, 0, 49, 0, 0]);
        assert_eq!(intrinsic_dimensions(&vp8x, "image/webp"), Some((100.0, 50.0)));
        assert_eq!(intrinsic_dimensions(&vp8x[..29], "image/webp"), None);

        let mut vp8l = Vec::from(&b"RIFF\x00\x00\x00\x00WEBPVP8L"[..]);
        vp8l.extend_from_slice(&[5, 0, 0, 0]);
        vp8l.push(0x2F);
        let bits: u32 = 99 | (199 << 14);
        vp8l.extend_from_slice(&bits.to_le_bytes());
        assert_eq!(
            intrinsic_dimensions(&vp8l, "image/webp"),
            Some((100.0, 200.0))
        );
        assert_eq!(intrinsic_dimensions(&vp8l[..24], "image/webp"), None);

        let mut vp8 = Vec::from(&b"RIFF\x00\x00\x00\x00WEBPVP8 "[..]);
        vp8.extend_from_slice(&[10, 0, 0, 0]);
        vp8.extend_from_slice(&[0, 0, 0]);
        vp8.extend_from_slice(&[0x9D, 0x01, 0x2A]);
        vp8.extend_from_slice(&320u16.to_le_bytes());
        vp8.extend_from_slice(&240u16.to_le_bytes());
        assert_eq!(
            intrinsic_dimensions(&vp8, "image/webp"),
            Some((320.0, 240.0))
        );
        assert_eq!(intrinsic_dimensions(&vp8[..25], "image/webp"), None);

        assert_eq!(intrinsic_dimensions(b"not an image", "image/png"), None);
        assert_eq!(intrinsic_dimensions(&[], "image/svg+xml"), None);
    }

    #[test]
    fn computes_intrinsic_dimension_attributes() {
        let both = |w: &str, h: &str| (Some(w.to_string()), Some(h.to_string()));
        assert_eq!(
            compute_injected_dims(None, None, 144.0, 144.0),
            both("144", "144")
        );
        assert_eq!(
            compute_injected_dims(None, None, 8000.0, 4000.0),
            both("4096", "2048")
        );
        assert_eq!(
            compute_injected_dims(None, None, 100000.0, 1.0),
            both("4096", "1")
        );
        assert_eq!(
            compute_injected_dims(Some("bad"), Some("0"), 100.0, 50.0),
            both("100", "50")
        );
        assert_eq!(
            compute_injected_dims(Some("80"), None, 200.0, 100.0),
            both("200", "100")
        );
        assert_eq!(
            compute_injected_dims(None, Some("50px"), 200.0, 100.0),
            both("200", "100")
        );
        assert_eq!(
            compute_injected_dims(None, None, 0.0, 100.0),
            (None, None)
        );
        assert_eq!(
            compute_injected_dims(None, None, f32::NAN, 100.0),
            (None, None)
        );
    }

    #[test]
    fn applying_dimensions_uses_custom_intrinsic_attributes() {
        let parsed = html::parse("<img src=a width=\"50%\" height=bad>");
        let mut img = parsed.find("img").unwrap().clone();
        let (width, height) = compute_injected_dims(img.attr("width"), img.attr("height"), 144.0, 144.0);
        apply_injected_dims(&mut img, width, height);
        assert_eq!(img.attr("width"), Some("50%"));
        assert_eq!(img.attr("height"), Some("bad"));
        assert_eq!(img.attr("data-foren-iw"), Some("144"));
        assert_eq!(img.attr("data-foren-ih"), Some("144"));
        // Re-applying replaces, never duplicates.
        apply_injected_dims(&mut img, Some("10".into()), Some("20".into()));
        assert_eq!(img.attr("data-foren-iw"), Some("10"));
        assert_eq!(img.attr("data-foren-ih"), Some("20"));
        assert_eq!(
            img.attrs
                .iter()
                .filter(|(key, _)| key.eq_ignore_ascii_case("data-foren-iw"))
                .count(),
            1
        );
        let doc = html::Element {
            name: "#document".to_string(),
            attrs: Vec::new(),
            children: vec![html::Node::Element(img)],
        };
        let out = html::serialize_document(&doc);
        assert!(out.contains("width=\"50%\""), "{out}");
        assert!(out.contains("data-foren-iw=\"10\""), "{out}");
    }

    fn spawn_test_server(
        routes: Vec<(&'static str, u16, &'static str, Vec<u8>)>,
        expected_requests: usize,
    ) -> (u16, thread::JoinHandle<usize>) {
        use std::io::{ErrorKind, Read, Write};
        use std::net::TcpListener;
        use std::time::Instant;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let handle = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut served = 0usize;
            while served < expected_requests && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 1024];
                        loop {
                            match stream.read(&mut chunk) {
                                Ok(0) => break,
                                Ok(n) => {
                                    buf.extend_from_slice(&chunk[..n]);
                                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        let request = String::from_utf8_lossy(&buf);
                        let path = request
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let (status, content_type, body) = routes
                            .iter()
                            .find(|(route, _, _, _)| *route == path)
                            .map(|(_, status, content_type, body)| {
                                (*status, *content_type, body.as_slice())
                            })
                            .unwrap_or((404, "text/plain", &b"not found"[..]));
                        let reason = if status == 200 { "OK" } else { "Not Found" };
                        let header = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(body);
                        let _ = stream.flush();
                        served += 1;
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            served
        });
        (port, handle)
    }

    #[derive(Debug, Clone)]
    struct CapturedRequest {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl CapturedRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    type TestRoute = (
        &'static str,
        u16,
        Vec<(&'static str, String)>,
        Vec<u8>,
    );

    fn spawn_capturing_server(
        routes: Vec<TestRoute>,
        expected_requests: usize,
    ) -> (u16, Arc<Mutex<Vec<CapturedRequest>>>, thread::JoinHandle<usize>) {
        use std::io::{ErrorKind, Read, Write};
        use std::net::TcpListener;
        use std::time::Instant;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_by_server = Arc::clone(&captured);
        let handle = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut served = 0usize;
            while served < expected_requests && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 1024];
                        let mut header_end = None;
                        while header_end.is_none() {
                            match stream.read(&mut chunk) {
                                Ok(0) => break,
                                Ok(n) => {
                                    buf.extend_from_slice(&chunk[..n]);
                                    header_end = buf
                                        .windows(4)
                                        .position(|w| w == b"\r\n\r\n")
                                        .map(|pos| pos + 4);
                                }
                                Err(_) => break,
                            }
                        }
                        let Some(header_end) = header_end else {
                            break;
                        };
                        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                        let mut lines = head.lines();
                        let first = lines.next().unwrap_or("");
                        let mut first_parts = first.split_whitespace();
                        let method = first_parts.next().unwrap_or("").to_string();
                        let path = first_parts.next().unwrap_or("/").to_string();
                        let mut headers = Vec::new();
                        for line in lines {
                            if let Some((name, value)) = line.split_once(':') {
                                headers.push((name.trim().to_string(), value.trim().to_string()));
                            }
                        }
                        let content_length = headers
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        while buf.len() < header_end + content_length {
                            match stream.read(&mut chunk) {
                                Ok(0) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                                Err(_) => break,
                            }
                        }
                        let body_end = (header_end + content_length).min(buf.len());
                        let body = buf[header_end..body_end].to_vec();
                        captured_by_server.lock().unwrap().push(CapturedRequest {
                            method,
                            path: path.clone(),
                            headers,
                            body,
                        });

                        let (status, route_headers, body) = routes
                            .iter()
                            .find(|(route, _, _, _)| *route == path)
                            .map(|(_, status, headers, body)| {
                                (*status, headers.clone(), body.clone())
                            })
                            .unwrap_or((
                                404,
                                vec![("Content-Type", "text/plain".to_string())],
                                b"not found".to_vec(),
                            ));
                        let reason = match status {
                            200 => "OK",
                            302 => "Found",
                            303 => "See Other",
                            307 => "Temporary Redirect",
                            308 => "Permanent Redirect",
                            404 => "Not Found",
                            _ => "Response",
                        };
                        let mut response = format!("HTTP/1.1 {status} {reason}\r\n");
                        for (name, value) in &route_headers {
                            response.push_str(&format!("{name}: {value}\r\n"));
                        }
                        response.push_str(&format!(
                            "Content-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        ));
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.write_all(&body);
                        let _ = stream.flush();
                        served += 1;
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            served
        });
        (port, captured, handle)
    }

    #[test]
    fn post_form_submission_sends_body_and_renders_redirected_response() {
        let response = r#"<html><head><title>After Post</title></head><body>
            <p id="result">posted ok</p></body></html>"#;
        let routes = vec![
            (
                "/submit",
                303,
                vec![("Location", "/result".to_string())],
                Vec::new(),
            ),
            (
                "/result",
                200,
                vec![("Content-Type", "text/html; charset=utf-8".to_string())],
                response.as_bytes().to_vec(),
            ),
        ];
        let (port, captured, handle) = spawn_capturing_server(routes, 2);
        let alive = AtomicBool::new(true);
        let url = format!("http://127.0.0.1:{port}/submit");
        let request = RequestData::post(
            b"a=1&b=hello%20world".to_vec(),
            Some("application/x-www-form-urlencoded".to_string()),
        );
        let page = fetch_page_with_request(&url, Some(&request), &alive).unwrap();
        assert_eq!(handle.join().unwrap(), 2);

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/submit");
        assert_eq!(requests[0].body, b"a=1&b=hello%20world");
        assert_eq!(
            requests[0].header("content-type"),
            Some("application/x-www-form-urlencoded")
        );
        assert_eq!(requests[0].header("content-length"), Some("19"));
        assert!(requests[0].header("content-type").is_some());

        // 303 See Other turns the redirect into a body-less GET.
        assert_eq!(requests[1].method, "GET");
        assert_eq!(requests[1].path, "/result");
        assert!(requests[1].body.is_empty());
        assert_eq!(requests[1].header("content-type"), None);

        assert_eq!(page.final_url, format!("http://127.0.0.1:{port}/result"));
        assert_eq!(page.title.as_deref(), Some("After Post"));
        assert!(page.html.contains("posted ok"), "{}", page.html);
        assert!(!page.html.contains("a=1&amp;b=hello"), "{}", page.html);
    }

    #[test]
    fn fetch_page_injects_intrinsic_image_dimensions() {
        let page = r#"<!DOCTYPE html><html><head><base href="/assets/"></head><body>
            <img src="logo.svg" alt="logo">
            <img src="/wide.svg" width="80">
            <img src="/missing.png">
            <img src="data:image/svg+xml,%3Csvg%20width='10'%20height='10'/%3E">
        </body></html>"#;
        let logo = r#"<svg xmlns="http://www.w3.org/2000/svg" width="144" height="144" viewBox="0 0 144 144"></svg>"#;
        let wide = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 200 100"></svg>"#;
        let routes = vec![
            ("/page", 200, "text/html; charset=utf-8", page.as_bytes().to_vec()),
            (
                "/assets/logo.svg",
                200,
                "image/svg+xml",
                logo.as_bytes().to_vec(),
            ),
            (
                "/wide.svg",
                200,
                "image/svg+xml",
                wide.as_bytes().to_vec(),
            ),
        ];
        let (port, handle) = spawn_test_server(routes, 4);
        let alive = AtomicBool::new(true);
        let url = format!("http://127.0.0.1:{port}/page");
        let page = fetch_page(&url, &alive).unwrap();
        assert_eq!(handle.join().unwrap(), 4);

        assert!(
            page.html.contains(
                "<img src=\"logo.svg\" alt=\"logo\" data-foren-iw=\"144\" data-foren-ih=\"144\">"
            ),
            "{}",
            page.html
        );
        assert!(
            page.html.contains(
                "<img src=\"/wide.svg\" width=\"80\" data-foren-iw=\"200\" data-foren-ih=\"100\">"
            ),
            "{}",
            page.html
        );
        assert!(
            page.html.contains("<img src=\"/missing.png\">"),
            "{}",
            page.html
        );
        assert!(
            page.html.contains("data:image/svg+xml,%3Csvg%20width='10'%20height='10'/%3E"),
            "{}",
            page.html
        );
        assert!(!page.html.contains("<!DOCTYPE"));
    }

    #[test]
    fn fetch_page_skips_image_when_cancelled_or_unavailable() {
        // No server is needed: an unreachable image must not fail the page.
        let page = r#"<html><body><img src="http://127.0.0.1:1/nope.png"></body></html>"#;
        let routes = vec![(
            "/page",
            200,
            "text/html; charset=utf-8",
            page.as_bytes().to_vec(),
        )];
        let (port, handle) = spawn_test_server(routes, 1);
        let alive = AtomicBool::new(true);
        let url = format!("http://127.0.0.1:{port}/page");
        let page = fetch_page(&url, &alive).unwrap();
        assert_eq!(handle.join().unwrap(), 1);
        assert!(page.html.contains("<img src=\"http://127.0.0.1:1/nope.png\">"), "{}", page.html);

        let cancelled = AtomicBool::new(false);
        assert!(fetch_page(&url, &cancelled).is_err());
    }

    #[test]
    fn fetch_page_resolves_responsive_and_lazy_images_before_probing() {
        let page = r#"<!DOCTYPE html><html><body>
            <picture>
              <source type="image/avif" srcset="hero.avif 1x">
              <source type="image/webp" srcset="hero-small.webp 640w, hero-large.webp 1280w" sizes="100vw">
              <img src="hero-fallback.jpg" data-src="ignored-lazy.jpg" alt="hero">
            </picture>
            <img src="" data-src="lazy.svg">
            <img srcset="wide-small.svg 640w, wide-large.svg 1280w" sizes="100vw">
        </body></html>"#;
        let hero = r#"<svg xmlns="http://www.w3.org/2000/svg" width="320" height="180" viewBox="0 0 320 180"></svg>"#;
        let lazy = r#"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64"></svg>"#;
        let wide = r#"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="100" viewBox="0 0 400 100"></svg>"#;
        let routes = vec![
            ("/page", 200, "text/html; charset=utf-8", page.as_bytes().to_vec()),
            (
                "/hero-large.webp",
                200,
                "image/svg+xml",
                hero.as_bytes().to_vec(),
            ),
            ("/lazy.svg", 200, "image/svg+xml", lazy.as_bytes().to_vec()),
            (
                "/wide-large.svg",
                200,
                "image/svg+xml",
                wide.as_bytes().to_vec(),
            ),
        ];
        // Page + exactly the three selected image URLs; unselected candidates
        // (avif, fallback jpg, 640w variants, lazy data-src) are never fetched.
        let (port, handle) = spawn_test_server(routes, 4);
        let alive = AtomicBool::new(true);
        let url = format!("http://127.0.0.1:{port}/page");
        let page = fetch_page(&url, &alive).unwrap();
        assert_eq!(handle.join().unwrap(), 4);

        assert!(
            page.html.contains(
                "<img src=\"hero-large.webp\" data-src=\"ignored-lazy.jpg\" alt=\"hero\" data-foren-iw=\"320\" data-foren-ih=\"180\">"
            ),
            "{}",
            page.html
        );
        assert!(
            page.html.contains(
                "<img src=\"lazy.svg\" data-src=\"lazy.svg\" data-foren-iw=\"64\" data-foren-ih=\"64\">"
            ),
            "{}",
            page.html
        );
        assert!(
            page.html.contains(
                "<img srcset=\"wide-small.svg 640w, wide-large.svg 1280w\" sizes=\"100vw\" src=\"wide-large.svg\" data-foren-iw=\"400\" data-foren-ih=\"100\">"
            ),
            "{}",
            page.html
        );
        // Picture/source markup survives serialization and probing.
        assert!(
            page.html.contains("<source type=\"image/avif\" srcset=\"hero.avif 1x\">"),
            "{}",
            page.html
        );
        assert!(
            page.html.contains(
                "<source type=\"image/webp\" srcset=\"hero-small.webp 640w, hero-large.webp 1280w\" sizes=\"100vw\">"
            ),
            "{}",
            page.html
        );
        assert!(page.html.contains("<picture>"), "{}", page.html);
        assert!(page.html.contains("</picture>"), "{}", page.html);
        assert!(!page.html.contains("src=\"hero-fallback.jpg\""), "{}", page.html);
        assert!(!page.html.contains("hero.avif\""), "{}", page.html);
    }

    fn sample_selection() -> TextSelection {
        TextSelection {
            anchor_item: 2,
            anchor_char: 5,
            focus_item: 4,
            focus_char: 9,
        }
    }

    #[test]
    fn session_starts_without_text_selection() {
        let (_tx, rx) = mpsc::channel();
        let session = test_session(rx);
        assert_eq!(session.selection, None);
        assert_eq!(
            TextSelection::default(),
            TextSelection {
                anchor_item: 0,
                anchor_char: 0,
                focus_item: 0,
                focus_char: 0,
            }
        );
    }

    #[test]
    fn loaded_page_clears_text_selection() {
        let (tx, rx) = mpsc::channel();
        let mut session = test_session(rx);
        session.selection = Some(sample_selection());
        let page = LoadedPage {
            final_url: "https://example.test/next".into(),
            base_url: "https://example.test/next".into(),
            title: Some("Next".into()),
            html: "<p>next</p>".into(),
            styles: css::DocumentStyles::default(),
            fonts: Vec::new(),
            needs_js: false,
            scripts_pending: false,
            favicon_url: None,
        };
        tx.send(PageMsg::Loaded(Box::new(page))).unwrap();
        assert!(matches!(session.poll(), Poll::Loaded { .. }));
        assert_eq!(session.selection, None);
    }

    #[test]
    fn same_page_update_preserves_text_selection() {
        let (tx, rx) = mpsc::channel();
        let mut session = test_session(rx);
        let page = LoadedPage {
            final_url: "https://example.test/".into(),
            base_url: "https://example.test/".into(),
            title: Some("Page".into()),
            html: "<p>hello</p>".into(),
            styles: css::DocumentStyles::default(),
            fonts: Vec::new(),
            needs_js: false,
            scripts_pending: false,
            favicon_url: None,
        };
        tx.send(PageMsg::Loaded(Box::new(page))).unwrap();
        assert!(matches!(session.poll(), Poll::Loaded { .. }));
        let selection = sample_selection();
        session.selection = Some(selection);
        tx.send(PageMsg::Update(Box::new(PageUpdate {
            html: "<p>hello spark</p>".into(),
            title: Some("Page".into()),
        })))
        .unwrap();
        assert!(matches!(session.poll(), Poll::Updated { .. }));
        assert_eq!(session.selection, Some(selection));
    }

    fn favicon_of(html_text: &str, base_url: &str, final_url: &str) -> Option<String> {
        let doc = html::parse(html_text);
        favicon_url_from_doc(&doc, base_url, final_url)
    }

    #[test]
    fn favicon_extracts_rel_priority_order() {
        let base = "https://example.com/dir/page.html";
        assert_eq!(
            favicon_of(
                r#"<html><head><link rel="icon" href="/icon.png"></head></html>"#,
                base,
                base
            )
            .as_deref(),
            Some("https://example.com/icon.png")
        );
        assert_eq!(
            favicon_of(
                r#"<html><head><link rel="Shortcut   ICON" href="/short.ico"></head></html>"#,
                base,
                base
            )
            .as_deref(),
            Some("https://example.com/short.ico")
        );
        assert_eq!(
            favicon_of(
                r#"<html><head><link rel="apple-touch-icon" href="/apple.png"></head></html>"#,
                base,
                base
            )
            .as_deref(),
            Some("https://example.com/apple.png")
        );
        // Stylesheets are ignored, falling back to the origin root.
        assert_eq!(
            favicon_of(
                r#"<html><head><link rel="stylesheet" href="/style.css"></head></html>"#,
                base,
                base
            )
            .as_deref(),
            Some("https://example.com/favicon.ico")
        );
        // Multiple links: icon/shortcut icon beats apple-touch-icon; first icon wins.
        assert_eq!(
            favicon_of(
                r#"<html><head>
                    <link rel="apple-touch-icon" href="/apple.png">
                    <link rel="shortcut icon" href="/short.ico">
                    <link rel="icon" href="/preferred.png">
                    <link rel="icon" href="/second.png">
                </head></html>"#,
                base,
                base
            )
            .as_deref(),
            Some("https://example.com/preferred.png")
        );
        // A malformed first icon href is skipped in favor of a later valid icon.
        assert_eq!(
            favicon_of(
                r#"<html><head>
                    <link rel="icon" href="http://[">
                    <link rel="icon" href="/ok.png">
                </head></html>"#,
                base,
                base
            )
            .as_deref(),
            Some("https://example.com/ok.png")
        );
    }

    #[test]
    fn favicon_relative_base_data_and_malformed() {
        let base = "https://example.com/dir/page.html";
        let with_base = r#"<html><head><base href="/assets/"><link rel="icon" href="fav.png"></head></html>"#;
        let doc = html::parse(with_base);
        let resolved_base = document_base_url(&doc, base);
        assert_eq!(
            favicon_url_from_doc(&doc, &resolved_base, base).as_deref(),
            Some("https://example.com/assets/fav.png")
        );
        assert_eq!(
            favicon_of(
                r#"<html><head><link rel="icon" href="//cdn.example.com/i.png"></head></html>"#,
                base,
                base
            )
            .as_deref(),
            Some("https://cdn.example.com/i.png")
        );
        let data_icon = "data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'/%3E";
        let data_html = format!(
            r#"<html><head><link rel="icon" href="{data_icon}"></head></html>"#
        );
        assert_eq!(
            favicon_of(&data_html, base, base).as_deref(),
            Some(data_icon)
        );
        // Non-image data URLs and malformed/unsupported hrefs fall back to root.
        assert_eq!(
            favicon_of(
                r#"<html><head><link rel="icon" href="data:text/plain,hi"></head></html>"#,
                base,
                base
            )
            .as_deref(),
            Some("https://example.com/favicon.ico")
        );
        assert_eq!(
            favicon_of(
                r#"<html><head><link rel="icon" href="http://["></head></html>"#,
                base,
                base
            )
            .as_deref(),
            Some("https://example.com/favicon.ico")
        );
        assert_eq!(
            favicon_of(
                r#"<html><head><link rel="icon" href="javascript:alert(1)"></head></html>"#,
                base,
                base
            )
            .as_deref(),
            Some("https://example.com/favicon.ico")
        );
    }

    #[test]
    fn favicon_fallback_root_and_non_http_pages() {
        assert_eq!(
            fallback_favicon_url("https://example.com/deep/page?x=1#f").as_deref(),
            Some("https://example.com/favicon.ico")
        );
        assert_eq!(
            fallback_favicon_url("http://example.com:8080/x").as_deref(),
            Some("http://example.com:8080/favicon.ico")
        );
        assert_eq!(
            fallback_favicon_url("https://example.com:443/x").as_deref(),
            Some("https://example.com/favicon.ico")
        );
        assert_eq!(fallback_favicon_url("about:blank"), None);
        assert_eq!(fallback_favicon_url("foren://newtab"), None);
        assert_eq!(fallback_favicon_url("file:///tmp/page.html"), None);
        assert_eq!(
            favicon_of(
                r#"<html><head></head></html>"#,
                "about:blank",
                "about:blank"
            ),
            None
        );
        assert_eq!(
            favicon_of(
                r#"<html><head><link rel="icon" href="/icon.png"></head></html>"#,
                "foren://newtab",
                "foren://newtab"
            ),
            None
        );
    }

    #[test]
    fn fetch_page_resolves_favicon_link_and_fallback() {
        let linked = r#"<html><head><link rel="shortcut icon" href="/icon.png"></head><body>linked</body></html>"#;
        let plain = r#"<html><head><title>Plain</title></head><body>plain</body></html>"#;
        let routes = vec![
            (
                "/page",
                200,
                "text/html; charset=utf-8",
                linked.as_bytes().to_vec(),
            ),
            (
                "/plain",
                200,
                "text/html; charset=utf-8",
                plain.as_bytes().to_vec(),
            ),
        ];
        let (port, handle) = spawn_test_server(routes, 2);
        let alive = AtomicBool::new(true);
        let page = fetch_page(&format!("http://127.0.0.1:{port}/page"), &alive).unwrap();
        assert_eq!(
            page.favicon_url.as_deref(),
            Some(format!("http://127.0.0.1:{port}/icon.png").as_str())
        );
        let plain_page =
            fetch_page(&format!("http://127.0.0.1:{port}/plain"), &alive).unwrap();
        assert_eq!(
            plain_page.favicon_url.as_deref(),
            Some(format!("http://127.0.0.1:{port}/favicon.ico").as_str())
        );
        assert_eq!(handle.join().unwrap(), 2);
    }

    #[test]
    fn poll_loaded_carries_and_replaces_favicon_url() {
        let (tx, rx) = mpsc::channel();
        let mut session = test_session(rx);
        assert_eq!(session.favicon_url, None);
        let page = LoadedPage {
            final_url: "https://example.test/".into(),
            base_url: "https://example.test/".into(),
            title: Some("Page".into()),
            html: "<p>hi</p>".into(),
            styles: css::DocumentStyles::default(),
            fonts: Vec::new(),
            needs_js: false,
            scripts_pending: false,
            favicon_url: Some("https://example.test/icon.png".into()),
        };
        tx.send(PageMsg::Loaded(Box::new(page))).unwrap();
        match session.poll() {
            Poll::Loaded {
                title,
                fonts,
                favicon_url,
                final_url,
            } => {
                assert_eq!(title.as_deref(), Some("Page"));
                assert!(fonts.is_empty());
                assert_eq!(
                    favicon_url.as_deref(),
                    Some("https://example.test/icon.png")
                );
                assert_eq!(final_url, "https://example.test/");
            }
            other => panic!("expected Loaded, got {}", matches!(other, Poll::None)),
        }
        assert_eq!(
            session.favicon_url.as_deref(),
            Some("https://example.test/icon.png")
        );
        let next = LoadedPage {
            final_url: "https://example.test/other".into(),
            base_url: "https://example.test/other".into(),
            title: None,
            html: "<p>other</p>".into(),
            styles: css::DocumentStyles::default(),
            fonts: Vec::new(),
            needs_js: false,
            scripts_pending: false,
            favicon_url: None,
        };
        tx.send(PageMsg::Loaded(Box::new(next))).unwrap();
        match session.poll() {
            Poll::Loaded { favicon_url, .. } => assert_eq!(favicon_url, None),
            _ => panic!("expected second Loaded"),
        }
        assert_eq!(session.favicon_url, None);
    }

    #[test]
    fn form_focus_fields_start_none_and_reset_on_loaded() {
        let (tx, rx) = mpsc::channel();
        let mut session = test_session(rx);
        assert_eq!(session.focused_control, None);
        assert_eq!(session.input_buffer, None);
        session.focused_control = Some(7);
        session.input_buffer = Some((7, "draft".into()));
        let page = LoadedPage {
            final_url: "https://example.test/form".into(),
            base_url: "https://example.test/form".into(),
            title: Some("Form".into()),
            html: "<input id=\"f\" value=\"x\">".into(),
            styles: css::DocumentStyles::default(),
            fonts: Vec::new(),
            needs_js: false,
            scripts_pending: false,
            favicon_url: None,
        };
        tx.send(PageMsg::Loaded(Box::new(page))).unwrap();
        assert!(matches!(session.poll(), Poll::Loaded { .. }));
        assert_eq!(session.focused_control, None);
        assert_eq!(session.input_buffer, None);
    }

    #[test]
    fn last_boxes_hash_starts_zero_and_resets_on_loaded() {
        let (tx, rx) = mpsc::channel();
        let mut session = test_session(rx);
        assert_eq!(session.last_boxes_hash, 0);
        session.last_boxes_hash = 0xdead_beef;
        let page = LoadedPage {
            final_url: "https://example.test/".into(),
            base_url: "https://example.test/".into(),
            title: Some("Boxes".into()),
            html: "<div id=\"x\"></div>".into(),
            styles: css::DocumentStyles::default(),
            fonts: Vec::new(),
            needs_js: false,
            scripts_pending: false,
            favicon_url: None,
        };
        tx.send(PageMsg::Loaded(Box::new(page))).unwrap();
        assert!(matches!(session.poll(), Poll::Loaded { .. }));
        assert_eq!(session.last_boxes_hash, 0);
    }


    #[test]
    #[ignore]
    fn temp_egui_demo_startup() {
        let url = std::env::var("FOREN_EGUI_URL").unwrap_or_else(|_| "http://127.0.0.1:8765/index.html".to_string());
        let alive = Arc::new(AtomicBool::new(true));
        let page = fetch_page(&url, &alive).expect("fetch egui page");
        eprintln!("[egui] fetched html_len={} scripts_pending={} title={:?} at {:?}", page.html.len(), page.scripts_pending, page.title, std::time::Instant::now());
        let (tx, rx) = mpsc::channel();
        let (etx, erx) = mpsc::channel();
        let base = Url::parse(&page.final_url).ok();
        let html_for_js = page.html.clone();
        let alive_clone = Arc::clone(&alive);
        let tx_clone = tx.clone();
        let handle = std::thread::Builder::new().stack_size(64 * 1024 * 1024).spawn(move || {
            crate::js::run_page_scripts_with_events(html_for_js, base, &tx_clone, &alive_clone, || {}, Some(erx));
        }).unwrap();
        let _ = etx.send(UiEvent::Resize { width: 1280.0, height: 700.0 });
        let _ = etx.send(UiEvent::LayoutBoxes { boxes: vec![
            LayoutBox { node_id: 1, x: 0.0, y: 0.0, w: 1280.0, h: 700.0, fixed: false, visibility_hidden: false },
        ] });
        let start = std::time::Instant::now();
        let mut updates = 0usize;
        let mut last_html = String::new();
        let mut frames = 0usize;
        let mut pixel_frames = 0usize;
        let mut last_dims = (0u32, 0u32);
        let mut last_sample = Vec::new();
        while start.elapsed() < Duration::from_secs(60) {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(PageMsg::Update(u)) => { updates += 1; last_html = u.html; eprintln!("[egui] update #{} len={}", updates, last_html.len()); }
                Ok(PageMsg::Canvas(f)) => {
                    frames += 1;
                    if let Some((w, h, px)) = &f.pixels {
                        pixel_frames += 1;
                        last_dims = (*w, *h);
                        let n = px.len();
                        let mut min = 255u8; let mut max = 0u8; let mut sum = 0u64;
                        for &b in px.iter().step_by(4) { if b < min { min = b; } if b > max { max = b; } sum += b as u64; }
                        last_sample = vec![min, max, (sum / (n as u64 / 4).max(1)) as u8];
                        eprintln!("[egui] canvas #{frames} pixels {}x{} len={} min={} max={} mean_r={}", w, h, n, min, max, sum / (n as u64 / 4).max(1));
                    } else {
                        eprintln!("[egui] canvas #{frames} ops={}", f.ops.len());
                    }
                }
                Ok(PageMsg::Loaded(_) | PageMsg::Navigate(_) | PageMsg::ScrollTo(_)
                    | PageMsg::ScrollToFragment(_) | PageMsg::Focus(_) | PageMsg::Clipboard(_)) => {}
                Ok(PageMsg::Failed(e)) => { eprintln!("[egui] FAILED {e}"); break; }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        alive.store(false, Ordering::Relaxed);
        let _ = handle.join();
        eprintln!("[egui] SUMMARY updates={updates} frames={frames} pixel_frames={pixel_frames} last_dims={:?} sample={:?}", last_dims, last_sample);
        if let Some(i) = last_html.find("center_text") {
            let end = (i + 400).min(last_html.len());
            eprintln!("[egui] center_text snippet: {}", &last_html[i..end]);
        }
        let text: String = {
            struct M;
            impl foren_core::layout::TextMeasurer for M {
                fn width(&mut self, text: &str, _b: bool, mono: bool, size: f32, _f: Option<&str>) -> f32 {
                    text.chars().count() as f32 * size * if mono { 0.6 } else { 0.5 }
                }
            }
            let mut m = M;
            let layout = foren_core::layout::layout_html(&last_html, None, 1280.0, 700.0, &mut m);
            layout.items.iter().filter_map(|it| match it { foren_core::layout::Item::Text { text, .. } => Some(text.clone()), _ => None }).collect::<Vec<_>>().join(" | ")
        };
        eprintln!("[egui] layout text: {}", &text.chars().take(500).collect::<String>());
        let _ = etx.send(UiEvent::Resize { width: 1280.0, height: 700.0 });
        assert!(updates > 0, "expected updates");
    }

    fn wpt_unescape_html_text(s: &str) -> String {
        s.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&#x27;", "'")
            .replace("&#34;", "\"")
            .replace("&amp;", "&")
    }

    fn wpt_extract_results(html: &str) -> Option<serde_json::Value> {
        let marker = "id=\"__wpt_results\"";
        let idx = html.find(marker)?;
        let start = idx + html[idx..].find('>')? + 1;
        let end = start + html[start..].find("</pre>")?;
        let text = wpt_unescape_html_text(&html[start..end]);
        match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(v) => Some(v),
            Err(e) => Some(serde_json::json!({"parse_error": e.to_string(), "raw": text})),
        }
    }

    fn wpt_run_one(url: &str, timeout_ms: u64) -> serde_json::Value {
        let started = Instant::now();
        let alive = Arc::new(AtomicBool::new(true));
        let page = match fetch_page(url, &alive) {
            Ok(page) => page,
            Err(err) => {
                return serde_json::json!({
                    "url": url,
                    "loaded": false,
                    "error": err,
                    "harness": serde_json::Value::Null,
                    "timed_out": false,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                });
            }
        };
        let final_url = page.final_url.clone();
        let document_url = Url::parse(&page.final_url).ok();
        let html_for_js = page.html.clone();
        let (tx, rx) = mpsc::channel();
        let alive_worker = Arc::clone(&alive);
        let tx_worker = tx.clone();
        let worker_timeout = Duration::from_millis(timeout_ms.max(500));
        let handle = std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(move || {
                crate::js::run_page_scripts_with_events_timeout(
                    html_for_js,
                    document_url,
                    &tx_worker,
                    &alive_worker,
                    || {},
                    None,
                    worker_timeout,
                );
            })
            .expect("spawn wpt page worker");
        drop(tx);
        let deadline = started + Duration::from_millis(timeout_ms);
        let mut harness = serde_json::Value::Null;
        let mut timed_out = true;
        let mut worker_error: Option<String> = None;
        let mut saw_update = false;
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            match rx.recv_timeout((deadline - now).min(Duration::from_millis(50))) {
                Ok(PageMsg::Update(u)) => {
                    saw_update = true;
                    if let Some(v) = wpt_extract_results(&u.html) {
                        harness = v;
                        timed_out = false;
                        break;
                    }
                }
                Ok(PageMsg::Failed(err)) => {
                    worker_error = Some(err);
                    timed_out = false;
                    break;
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        alive.store(false, Ordering::Relaxed);
        let _ = handle.join();
        serde_json::json!({
            "url": url,
            "final_url": final_url,
            "loaded": true,
            "error": worker_error,
            "harness": harness,
            "timed_out": timed_out,
            "saw_update": saw_update,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })
    }

    #[test]
    #[ignore]
    fn wpt_batch_driver() {
        use std::io::Write;
        let list_path = std::env::var("FOREN_WPT_LIST").expect("FOREN_WPT_LIST");
        let out_path = std::env::var("FOREN_WPT_OUT").expect("FOREN_WPT_OUT");
        let timeout_ms: u64 = std::env::var("FOREN_WPT_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2000);
        let urls: Vec<String> = std::fs::read_to_string(&list_path)
            .expect("read wpt list")
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(str::to_string)
            .collect();
        let mut out = std::fs::File::create(&out_path).expect("create wpt out");
        for url in urls {
            let rec = wpt_run_one(&url, timeout_ms);
            writeln!(out, "{}", rec).expect("write wpt result");
            out.flush().ok();
        }
    }
}
