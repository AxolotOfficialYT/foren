use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, vec2, Align2, CornerRadius, Frame, Id, Key, Margin, Modifiers, RichText, Stroke,
};
use foren_core::net;
use foren_core::url::{from_address_bar, Url};

use crate::chrome::{self, SuggestState};
use crate::config::{load_cookies, save_cookies, search_engine, Settings};
use crate::images::ImageCache;
use crate::pages;
use crate::pages::settings::SettingsSection;
use crate::pages::web::FindState;
use crate::tabs::{back_index, forward_index, next_active_after_close, Location, Page, Tab};
use crate::theme::{self, effective_palette, theme_by_id, Palette};
use crate::web::{Poll, WebSession};
use crate::widgets;

#[derive(Debug, Clone)]
pub enum Action {
    NewTab,
    CloseTab(u64),
    SelectTab(u64),
    MoveTab {
        tab_id: u64,
        to_index: usize,
    },
    ReopenClosedTab,
    NextTab,
    PrevTab,
    Navigate(String),
    Back,
    Forward,
    Reload,
    Home,
    ToggleBookmark,
    CopyAddress,
    RemoveBookmark(String),
    ZoomIn,
    ZoomOut,
    ZoomReset,
    OpenInternal(&'static str),
    OpenInNewTab { url: String, focus: bool },
    CopyLink(String),
    OpenSection(SettingsSection),
    ClearHistory,
    SettingsChanged,
    ResetAccent,
    MenuToggle,
    CloseMenu,
    Quit,
    OpenFind,
    Stop,
    ToggleFullscreen,
    AddBookmark {
        title: String,
        url: String,
    },
    UpdateBookmark {
        original_url: String,
        title: String,
        url: String,
    },
    RemoveHistory {
        url: String,
        visited_at: u64,
    },
    ClearCookies,
    ClearBrowsingData,
}

#[derive(Clone)]
struct ClosedTab {
    page: Page,
    history: Vec<Location>,
    hist_index: usize,
    address: String,
    zoom: f32,
    newtab_query: String,
    favicon_url: Option<String>,
}

pub struct ForenApp {
    settings: Settings,
    palette: Palette,
    tabs: Vec<Tab>,
    active: usize,
    next_tab_id: u64,
    settings_section: SettingsSection,
    closed_tabs: Vec<ClosedTab>,
    dirty: bool,
    dirty_since: Instant,
    menu_open: bool,
    menu_anchor: Option<egui::Rect>,
    focus_url: bool,
    toast: Option<(String, Instant)>,
    hovered_link: Option<String>,
    last_title: String,
    urlbar_id: Id,
    find: FindState,
    find_tab: Option<u64>,
    sessions: HashMap<u64, WebSession>,
    /// Form POST navigations from page JavaScript waiting for the next
    /// `WebSession` start on their tab.
    pending_navigations: HashMap<u64, crate::js::PendingNavigation>,
    stopped_tabs: HashSet<u64>,
    suggest: SuggestState,
    history_filter: String,
    focus_newtab: bool,
    fullscreen: bool,
    images: ImageCache,
}

impl ForenApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::install_fonts(&cc.egui_ctx);

        let mut settings = Settings::load();
        settings.sanitize();
        net::import_cookies(&load_cookies());
        let fullscreen = cc
            .egui_ctx
            .input(|i| i.viewport().fullscreen.unwrap_or(false));
        let palette = effective_palette(theme_by_id(&settings.theme), settings.accent_override);
        theme::apply(
            &cc.egui_ctx,
            &palette,
            settings.ui_scale,
            settings.font_scale,
            settings.animations,
        );

        let mut app = Self {
            settings,
            palette,
            tabs: Vec::new(),
            active: 0,
            next_tab_id: 1,
            settings_section: SettingsSection::Appearance,
            closed_tabs: Vec::new(),
            dirty: false,
            dirty_since: Instant::now(),
            menu_open: false,
            menu_anchor: None,
            focus_url: false,
            toast: None,
            hovered_link: None,
            last_title: String::new(),
            urlbar_id: Id::unique("foren-urlbar"),
            find: FindState::default(),
            find_tab: None,
            sessions: HashMap::new(),
            pending_navigations: HashMap::new(),
            stopped_tabs: HashSet::new(),
            suggest: SuggestState::default(),
            history_filter: String::new(),
            focus_newtab: false,
            fullscreen,
            images: ImageCache::default(),
        };

        let had_restored = app.settings.restore_session
            && app
                .settings
                .session_urls
                .iter()
                .any(|u| !u.trim().is_empty());
        for url in session_start_urls(&app.settings) {
            let id = app.next_tab_id;
            app.next_tab_id += 1;
            app.tabs.push(Tab::new(id, &url));
        }
        app.active = if had_restored {
            app.settings.session_active.min(app.tabs.len().saturating_sub(1))
        } else {
            0
        };
        app.focus_newtab = matches!(
            app.tabs.get(app.active).map(|t| &t.page),
            Some(Page::NewTab)
        );
        app
    }

    fn active_tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    fn resolve_input(&self, input: &str) -> Result<String, String> {
        let template = search_engine(&self.settings.search_engine).template;
        from_address_bar(input, template)
            .map(|u| u.to_string())
            .map_err(|e| e.to_string())
    }

    fn home_url(&self) -> String {
        let raw = self.settings.homepage.trim();
        if raw.is_empty() {
            return "foren://newtab".to_string();
        }
        self.resolve_input(raw)
            .unwrap_or_else(|_| "foren://newtab".to_string())
    }

    fn new_tab_with(&mut self, url: &str) {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let tab = Tab::new(id, url);
        let is_newtab = matches!(tab.page, Page::NewTab);
        let insert_at = (self.active + 1).min(self.tabs.len());
        self.tabs.insert(insert_at, tab);
        self.active = insert_at;
        self.focus_newtab = is_newtab;
        self.reset_find();
        self.suggest.reset();
    }

    fn reset_find(&mut self) {
        self.find = FindState::default();
        self.find_tab = None;
    }

    fn move_tab_to(&mut self, tab_id: u64, to_index: usize) {
        let active_id = self.tabs.get(self.active).map(|t| t.id);
        if !move_tab(&mut self.tabs, tab_id, to_index) {
            return;
        }
        self.active = active_index_for(&self.tabs, active_id, self.active);
    }

    /// Keep find-in-page scoped to the active web tab: close/reset when the
    /// active tab changes or is not a web page. Same-tab updates keep it open.
    fn sync_find_with_active_tab(&mut self) {
        let Some(tab) = self.tabs.get(self.active) else {
            self.reset_find();
            return;
        };
        let is_web = matches!(tab.page, Page::Web { .. });
        let tab_id = tab.id;
        if !is_web || (self.find_tab.is_some() && self.find_tab != Some(tab_id)) {
            self.reset_find();
        }
    }

    fn open_internal(&mut self, url: &str) {
        let canonical = Url::parse(url)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| url.to_string());
        if let Some(pos) = self.tabs.iter().position(|t| t.url() == canonical) {
            let target_is_newtab = matches!(self.tabs[pos].page, Page::NewTab);
            if pos != self.active {
                self.active = pos;
                self.reset_find();
                self.suggest.reset();
                if target_is_newtab {
                    self.focus_newtab = true;
                }
            }
            return;
        }
        self.new_tab_with(&canonical);
    }

    fn open_in_new_tab(&mut self, url: &str, focus: bool) {
        let canonical = Url::parse(url)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| url.to_string());
        let page = Page::from_url(&canonical);
        let is_web = matches!(page, Page::Web { .. });
        let is_newtab = matches!(page, Page::NewTab);
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let tab = Tab::new(id, &canonical);
        let insert_at = (self.active + 1).min(self.tabs.len());
        self.tabs.insert(insert_at, tab);
        if focus {
            self.active = insert_at;
            self.focus_url = is_web;
            self.focus_newtab = is_newtab;
            self.reset_find();
            self.suggest.reset();
        }
        if is_web && self.settings.remember_history {
            let title = Page::from_url(&canonical).default_title(&canonical);
            self.settings.add_history(&canonical, &title);
            self.mark_dirty();
        }
    }

    fn close_tab(&mut self, id: u64) {
        let Some(pos) = self.tabs.iter().position(|t| t.id == id) else {
            return;
        };
        let old_active = self.tabs.get(self.active).map(|t| t.id);
        let tab = self.tabs.remove(pos);
        self.sessions.remove(&id);
        self.pending_navigations.remove(&id);
        self.stopped_tabs.remove(&id);
        self.closed_tabs.push(ClosedTab {
            page: tab.page,
            history: tab.history,
            hist_index: tab.hist_index,
            address: tab.address,
            zoom: tab.zoom,
            newtab_query: tab.newtab_query,
            favicon_url: tab.favicon_url,
        });
        if self.closed_tabs.len() > 10 {
            self.closed_tabs.remove(0);
        }
        if self.tabs.is_empty() {
            self.active = 0;
            self.reset_find();
            self.new_tab_with("foren://newtab");
            return;
        }
        if let Some(next) = next_active_after_close(pos, self.active, self.tabs.len()) {
            self.active = next;
        }
        let new_active = self.tabs.get(self.active).map(|t| t.id);
        if self.find_tab == Some(id) || old_active != new_active {
            self.reset_find();
        }
    }

    fn reopen_closed_tab(&mut self) {
        let Some(closed) = self.closed_tabs.pop() else {
            return;
        };
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let tab = Tab {
            id,
            page: closed.page,
            history: closed.history,
            hist_index: closed.hist_index,
            address: closed.address,
            zoom: closed.zoom,
            newtab_query: closed.newtab_query,
            favicon_url: closed.favicon_url,
        };
        let insert_at = (self.active + 1).min(self.tabs.len());
        self.tabs.insert(insert_at, tab);
        self.active = insert_at;
        self.focus_newtab = false;
        self.reset_find();
        self.suggest.reset();
    }

    fn navigate(&mut self, idx: usize, input: &str) {
        if idx >= self.tabs.len() {
            return;
        }
        match self.resolve_input(input) {
            Ok(url) => self.load_url(idx, url, true),
            Err(err) => self.show_toast(format!("Invalid address: {err}")),
        }
    }

    fn load_url(&mut self, idx: usize, url: String, push: bool) {
        self.load_url_with_request(idx, url, push, None);
    }

    fn load_url_with_request(
        &mut self,
        idx: usize,
        url: String,
        push: bool,
        request: Option<crate::js::PendingNavigation>,
    ) {
        if idx >= self.tabs.len() {
            return;
        }
        let page = Page::from_url(&url);
        let is_web = matches!(page, Page::Web { .. });
        let is_newtab = matches!(page, Page::NewTab);
        let tab_id = self.tabs[idx].id;
        self.stopped_tabs.remove(&tab_id);
        let same_document = is_web
            && request.is_none()
            && self
                .sessions
                .get_mut(&tab_id)
                .is_some_and(|s| s.jump_to_fragment(&url));
        let title = if same_document {
            self.tabs[idx].title()
        } else {
            page.default_title(&url)
        };
        {
            let tab = &mut self.tabs[idx];
            if push && (!same_document || tab.url() != url) {
                tab.history.truncate(tab.hist_index + 1);
                tab.history.push(Location {
                    url: url.clone(),
                    title: title.clone(),
                });
                tab.hist_index = tab.history.len() - 1;
            } else if let Some(loc) = tab.history.get_mut(tab.hist_index) {
                loc.url = url.clone();
                loc.title = title.clone();
            }
            tab.page = page;
            tab.address = url.clone();
            if !same_document {
                tab.favicon_url = None;
            }
        }
        if let Some(mut nav) = request {
            nav.url = url.clone();
            self.pending_navigations.insert(tab_id, nav);
        } else {
            self.pending_navigations.remove(&tab_id);
        }
        if idx == self.active {
            self.reset_find();
            self.suggest.reset();
            self.focus_newtab = is_newtab;
        }
        if is_web && self.settings.remember_history {
            self.settings.add_history(&url, &title);
            self.mark_dirty();
        }
    }

    fn restore_index(&mut self, idx: usize, new_index: usize) {
        let Some(tab_id) = self.tabs.get(idx).map(|t| t.id) else {
            return;
        };
        self.stopped_tabs.remove(&tab_id);
        let Some(tab) = self.tabs.get_mut(idx) else {
            return;
        };
        if new_index >= tab.history.len() {
            return;
        }
        self.pending_navigations.remove(&tab_id);
        tab.hist_index = new_index;
        let loc = tab.history[new_index].clone();
        tab.address = loc.url.clone();
        tab.page = Page::from_url(&loc.url);
        if !self
            .sessions
            .get_mut(&tab_id)
            .is_some_and(|s| s.jump_to_fragment(&loc.url))
        {
            tab.favicon_url = None;
        }
        if idx == self.active {
            self.reset_find();
            self.suggest.reset();
            self.focus_newtab = false;
        }
    }

    fn go_back(&mut self, idx: usize) {
        if let Some(tab) = self.tabs.get(idx) {
            if let Some(target) = back_index(tab.hist_index) {
                self.restore_index(idx, target);
            }
        }
    }

    fn go_forward(&mut self, idx: usize) {
        if let Some(tab) = self.tabs.get(idx) {
            if let Some(target) = forward_index(tab.hist_index, tab.history.len()) {
                self.restore_index(idx, target);
            }
        }
    }

    fn reload(&mut self, idx: usize) {
        let Some(tab) = self.tabs.get_mut(idx) else {
            return;
        };
        let url = tab.url().to_string();
        if url.is_empty() {
            return;
        }
        let tab_id = tab.id;
        tab.page = Page::from_url(&url);
        tab.address = url;
        tab.favicon_url = None;
        self.sessions.remove(&tab_id);
        self.pending_navigations.remove(&tab_id);
        self.stopped_tabs.remove(&tab_id);
        if idx == self.active {
            self.reset_find();
            self.suggest.reset();
        }
        self.show_toast("Reloaded");
    }

    fn stop_active(&mut self) {
        let idx = self.active;
        let Some(tab) = self.tabs.get(idx) else {
            return;
        };
        if !matches!(tab.page, Page::Web { .. }) {
            return;
        }
        let id = tab.id;
        let loading = self
            .sessions
            .get(&id)
            .map(|s| s.is_loading())
            .unwrap_or(false);
        if loading {
            self.sessions.remove(&id);
            self.stopped_tabs.insert(id);
            self.show_toast("Stopped loading");
        }
    }

    fn open_find(&mut self) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        if matches!(tab.page, Page::Web { .. }) {
            let id = tab.id;
            self.find.open = true;
            self.find.focus_requested = true;
            self.find_tab = Some(id);
        } else {
            self.show_toast("Find in page works on web pages");
        }
    }

    fn toggle_bookmark(&mut self) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let url = tab.url().to_string();
        if url.is_empty() {
            return;
        }
        let title = tab.title();
        if self.settings.remove_bookmark(&url) {
            self.mark_dirty();
            self.show_toast("Bookmark removed");
        } else if self.settings.add_bookmark(&title, &url).is_ok() {
            self.mark_dirty();
            self.show_toast("Bookmark added");
        }
    }

    fn zoom_by(&mut self, direction: i32) {
        const LEVELS: &[f32] = &[
            0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5,
        ];
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let idx = LEVELS
            .iter()
            .position(|z| (*z - tab.zoom).abs() < 0.02)
            .unwrap_or(5);
        let new_idx = (idx as i32 + direction).clamp(0, LEVELS.len() as i32 - 1) as usize;
        let new_zoom = LEVELS[new_idx];
        if (new_zoom - tab.zoom).abs() < 0.001 && new_idx == idx {
            return;
        }
        tab.zoom = new_zoom;
        self.show_toast(format!("Zoom {:.0}%", new_zoom * 100.0));
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now() + Duration::from_millis(2600)));
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
        self.dirty_since = Instant::now();
    }

    fn service_web_sessions(&mut self, ctx: &egui::Context) {
        self.stopped_tabs.retain(|id| {
            self.tabs
                .iter()
                .any(|t| t.id == *id && matches!(t.page, Page::Web { .. }))
        });
        let stopped = &self.stopped_tabs;
        let web_tabs: Vec<(u64, String)> = self
            .tabs
            .iter()
            .filter(|t| !stopped.contains(&t.id))
            .filter_map(|t| match &t.page {
                Page::Web { url } => Some((t.id, url.clone())),
                _ => None,
            })
            .collect();

        for (tab_id, url) in &web_tabs {
            let mut pending = self.pending_navigations.get(tab_id).cloned();
            if pending.as_ref().is_some_and(|nav| nav.url != *url) {
                self.pending_navigations.remove(tab_id);
                pending = None;
            }
            let needs_new = pending.is_some()
                || match self.sessions.get(tab_id) {
                    Some(session) => session.url != *url,
                    None => true,
                };
            if needs_new {
                let session = match pending {
                    Some(nav) => {
                        self.pending_navigations.remove(tab_id);
                        let request = crate::web::RequestData {
                            method: nav.method,
                            body: nav.body,
                            content_type: nav.content_type,
                        };
                        WebSession::start_with_request(url, Some(request), ctx)
                    }
                    None => {
                        self.pending_navigations.remove(tab_id);
                        WebSession::start(url, ctx)
                    }
                };
                self.sessions.insert(*tab_id, session);
            }
        }

        let valid_ids: HashSet<u64> = web_tabs.iter().map(|(id, _)| *id).collect();
        self.sessions.retain(|id, _| valid_ids.contains(id));
        self.pending_navigations.retain(|id, _| valid_ids.contains(id));

        let ids: Vec<u64> = self.sessions.keys().copied().collect();
        let mut loaded: Vec<(u64, Option<String>, Option<String>)> = Vec::new();
        let mut favicons: Vec<(u64, Option<String>)> = Vec::new();
        let mut navigations: Vec<(u64, crate::js::PendingNavigation)> = Vec::new();
        let mut loading = false;
        let active_id = self.active_tab().id;
        for id in ids {
            if let Some(session) = self.sessions.get_mut(&id) {
                match session.poll() {
                    Poll::Navigate(nav) => navigations.push((id, nav)),
                    Poll::Loaded {
                        title,
                        fonts,
                        favicon_url,
                        final_url,
                    } => {
                        for font in fonts {
                            theme::register_web_font(ctx, &font.family, font.bold, font.bytes);
                        }
                        if !final_url.is_empty() {
                            session.url = final_url.clone();
                        }
                        // A fast worker may already have queued updates or a redirect.
                        ctx.request_repaint();
                        loaded.push((id, title, Some(final_url)));
                        favicons.push((id, favicon_url));
                    }
                    Poll::Updated { title } => {
                        loaded.push((id, title, None));
                    }
                    Poll::Canvas => {
                        ctx.request_repaint();
                    }
                    Poll::Failed => {
                        ctx.request_repaint();
                    }
                    Poll::None => {
                        if session.is_loading() {
                            loading = true;
                        }
                    }
                }
                // Include clipboard requests that arrived during this poll.
                if id != active_id || !ctx.input(|i| i.focused) {
                    session.deactivate_input();
                }
            }
        }
        for (tab_id, nav) in navigations {
            if let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) {
                // Page navigation is a URL, never address-bar search text.
                if let Ok(url) = Url::parse(&nav.url) {
                    if matches!(url.scheme.as_str(), "http" | "https") {
                        let resolved = url.to_string();
                        let same_url = self.tabs[idx].url() == resolved;
                        let request = if nav.is_post() { Some(nav) } else { None };
                        if same_url {
                            self.sessions.remove(&tab_id);
                        }
                        self.load_url_with_request(idx, resolved, !same_url, request);
                        ctx.request_repaint();
                    }
                }
            }
        }

        for (tab_id, favicon_url) in favicons {
            if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
                if favicon_url.is_some() || tab.favicon_url.is_none() {
                    tab.set_favicon_url(favicon_url);
                }
            }
        }

        for (tab_id, title, final_url) in loaded {
            let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) else {
                continue;
            };
            if let Some(final_url) = final_url {
                if !final_url.is_empty() && tab.url() != final_url {
                    let old_url = tab.url().to_string();
                    if let Some(loc) = tab.history.get_mut(tab.hist_index) {
                        loc.url = final_url.clone();
                    }
                    tab.address = final_url.clone();
                    tab.page = Page::from_url(&final_url);
                    if self.settings.remember_history {
                        if let Some(entry) =
                            self.settings.history.iter_mut().find(|e| e.url == old_url)
                        {
                            entry.url = final_url.clone();
                        }
                    }
                }
            }
            let tab_url = tab.url().to_string();
            if let Some(title) = title {
                if let Some(loc) = tab.history.get_mut(tab.hist_index) {
                    loc.title = title.clone();
                }
                let mut history_changed = false;
                for entry in self.settings.history.iter_mut() {
                    if entry.url == tab_url && entry.title != title {
                        entry.title = title.clone();
                        history_changed = true;
                        break;
                    }
                }
                if history_changed {
                    self.mark_dirty();
                }
            }
        }

        if loading {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
    }

    fn save_now(&self) -> std::io::Result<()> {
        let mut to_save = self.settings.clone();
        if self.settings.restore_session {
            to_save.session_urls = self
                .tabs
                .iter()
                .map(|t| t.url().to_string())
                .filter(|u| !u.is_empty())
                .collect();
            to_save.session_active = self.active;
        } else {
            to_save.session_urls.clear();
            to_save.session_active = 0;
        }
        to_save.sanitize();
        let result = to_save.save();
        let _ = save_cookies(&net::export_cookies());
        result
    }

    fn persist_if_due(&mut self) {
        if self.dirty && self.dirty_since.elapsed() >= Duration::from_millis(400) {
            self.dirty = false;
            if let Err(e) = self.save_now() {
                self.show_toast(format!("Couldn't save settings: {e}"));
            }
        }
    }

    fn on_settings_changed(&mut self, ctx: &egui::Context) {
        self.palette = effective_palette(theme_by_id(&self.settings.theme), self.settings.accent_override);
        theme::apply(
            ctx,
            &self.palette,
            self.settings.ui_scale,
            self.settings.font_scale,
            self.settings.animations,
        );
    }

    fn apply(&mut self, action: Action, ctx: &egui::Context) {
        match action {
            Action::NewTab => {
                self.new_tab_with("foren://newtab");
                self.focus_url = false;
            }
            Action::CloseTab(id) => self.close_tab(id),
            Action::SelectTab(id) => {
                if let Some(pos) = self.tabs.iter().position(|t| t.id == id) {
                    if pos != self.active {
                        self.active = pos;
                        self.reset_find();
                        self.suggest.reset();
                    }
                }
            }
            Action::MoveTab { tab_id, to_index } => self.move_tab_to(tab_id, to_index),
            Action::ReopenClosedTab => self.reopen_closed_tab(),
            Action::NextTab => {
                if self.tabs.len() > 1 {
                    self.active = (self.active + 1) % self.tabs.len();
                    self.reset_find();
                    self.suggest.reset();
                }
            }
            Action::PrevTab => {
                if self.tabs.len() > 1 {
                    self.active = (self.active + self.tabs.len() - 1) % self.tabs.len();
                    self.reset_find();
                    self.suggest.reset();
                }
            }
            Action::Navigate(input) => {
                let idx = self.active;
                self.navigate(idx, &input);
            }
            Action::Back => {
                let idx = self.active;
                self.go_back(idx);
            }
            Action::Forward => {
                let idx = self.active;
                self.go_forward(idx);
            }
            Action::Reload => {
                let idx = self.active;
                self.reload(idx);
            }
            Action::Home => {
                let url = self.home_url();
                let idx = self.active;
                self.navigate(idx, &url);
            }
            Action::ToggleBookmark => self.toggle_bookmark(),
            Action::CopyAddress => {
                if let Some(tab) = self.tabs.get(self.active) {
                    let url = tab.url().to_string();
                    if !url.is_empty() {
                        ctx.copy_text(url);
                        self.show_toast("Address copied");
                    }
                }
            }
            Action::RemoveBookmark(url) => {
                if self.settings.remove_bookmark(&url) {
                    self.mark_dirty();
                    self.show_toast("Bookmark removed");
                }
            }
            Action::ZoomIn => self.zoom_by(1),
            Action::ZoomOut => self.zoom_by(-1),
            Action::ZoomReset => {
                if let Some(tab) = self.tabs.get_mut(self.active) {
                    tab.zoom = 1.0;
                }
                self.show_toast("Zoom reset to 100%");
            }
            Action::OpenInternal(name) => self.open_internal(&format!("foren://{name}")),
            Action::OpenInNewTab { url, focus } => self.open_in_new_tab(&url, focus),
            Action::CopyLink(url) => {
                ctx.copy_text(url);
                self.show_toast("Link copied");
            }
            Action::OpenSection(section) => {
                self.settings_section = section;
                self.open_internal("foren://settings");
            }
            Action::ClearHistory => {
                self.settings.clear_history();
                self.mark_dirty();
                self.show_toast("Browsing history cleared");
            }
            Action::SettingsChanged => {
                self.on_settings_changed(ctx);
                self.mark_dirty();
            }
            Action::ResetAccent => {
                self.settings.accent_override = None;
                self.on_settings_changed(ctx);
                self.mark_dirty();
            }
            Action::MenuToggle => self.menu_open = !self.menu_open,
            Action::CloseMenu => self.menu_open = false,
            Action::Quit => {
                let _ = self.save_now();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Action::OpenFind => self.open_find(),
            Action::Stop => self.stop_active(),
            Action::ToggleFullscreen => {
                self.fullscreen = !self.fullscreen;
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
            }
            Action::AddBookmark { title, url } => match self.settings.add_bookmark(&title, &url) {
                Ok(inserted) => {
                    self.mark_dirty();
                    self.show_toast(if inserted {
                        "Bookmark added"
                    } else {
                        "Bookmark updated"
                    });
                }
                Err(err) => self.show_toast(format!("Bookmark not added: {err}")),
            },
            Action::UpdateBookmark {
                original_url,
                title,
                url,
            } => match self.settings.update_bookmark(&original_url, &title, &url) {
                Ok(true) => {
                    self.mark_dirty();
                    self.show_toast("Bookmark updated");
                }
                Ok(false) => {}
                Err(err) => self.show_toast(format!("Bookmark not updated: {err}")),
            },
            Action::RemoveHistory { url, visited_at } => {
                if self.settings.remove_history(&url, visited_at) {
                    self.mark_dirty();
                    self.show_toast("History entry removed");
                }
            }
            Action::ClearCookies => {
                net::clear_cookies();
                let _ = save_cookies(&net::export_cookies());
                self.show_toast("Cookies cleared");
            }
            Action::ClearBrowsingData => {
                self.settings.clear_history();
                net::clear_cookies();
                let _ = save_cookies(&net::export_cookies());
                self.mark_dirty();
                self.show_toast("History and cookies cleared");
            }
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let active_tab_id = self.tabs.get(self.active).map(|t| t.id);
        let active_web_id = self.tabs.get(self.active).and_then(|t| match t.page {
            Page::Web { .. } => Some(t.id),
            _ => None,
        });
        let find_open = self.find.open;
        let find_count = self.find.match_count;
        let find_focused = ctx.memory(|m| m.has_focus(find_input_id()));
        let urlbar_focused = ctx.memory(|m| m.has_focus(self.urlbar_id));
        let menu_open = self.menu_open;
        let active_loading = active_tab_id
            .map(|id| {
                !self.stopped_tabs.contains(&id)
                    && self.sessions.get(&id).map(|s| s.is_loading()).unwrap_or(false)
            })
            .unwrap_or(false);
        let active_is_newtab = self
            .tabs
            .get(self.active)
            .map(|t| matches!(t.page, Page::NewTab))
            .unwrap_or(false);
        let mut open_find = false;
        let mut find_next = false;
        let mut find_prev = false;
        let mut close_find = false;
        let mut acts: Vec<Action> = Vec::new();
        let mut focus_url = false;
        let mut focus_newtab = false;
        let mut stop = false;
        ctx.input_mut(|i| {
            if i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::T) {
                acts.push(Action::ReopenClosedTab);
            }
            if i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::Tab) {
                acts.push(Action::PrevTab);
            }
            if i.consume_key(Modifiers::CTRL, Key::Tab) {
                acts.push(Action::NextTab);
            }
            if i.consume_key(Modifiers::CTRL, Key::T) {
                acts.push(Action::NewTab);
            }
            if i.consume_key(Modifiers::CTRL, Key::W) {
                if let Some(id) = active_tab_id {
                    acts.push(Action::CloseTab(id));
                }
            }
            if i.consume_key(Modifiers::CTRL, Key::L) {
                focus_url = true;
            }
            if i.consume_key(Modifiers::CTRL, Key::K) {
                if active_is_newtab {
                    focus_newtab = true;
                } else {
                    focus_url = true;
                }
            }
            if i.consume_key(Modifiers::CTRL, Key::B) {
                acts.push(Action::OpenInternal("bookmarks"));
            }
            if i.consume_key(Modifiers::CTRL, Key::H) {
                acts.push(Action::OpenInternal("history"));
            }
            if i.consume_key(Modifiers::CTRL, Key::PageDown) {
                acts.push(Action::NextTab);
            }
            if i.consume_key(Modifiers::CTRL, Key::PageUp) {
                acts.push(Action::PrevTab);
            }
            if i.consume_key(Modifiers::NONE, Key::F11)
                || i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::F)
            {
                acts.push(Action::ToggleFullscreen);
            }
            if i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::R) {
                acts.push(Action::Reload);
            }
            if i.consume_key(Modifiers::CTRL, Key::R) {
                acts.push(Action::Reload);
            }
            if i.consume_key(Modifiers::NONE, Key::F5) {
                acts.push(Action::Reload);
            }
            if i.consume_key(Modifiers::CTRL, Key::D) {
                acts.push(Action::ToggleBookmark);
            }
            if i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::C) {
                acts.push(Action::CopyAddress);
            }
            if i.consume_key(Modifiers::CTRL, Key::Comma) {
                acts.push(Action::OpenSection(SettingsSection::Appearance));
            }
            if i.consume_key(Modifiers::CTRL, Key::Plus) || i.consume_key(Modifiers::CTRL, Key::Equals) {
                acts.push(Action::ZoomIn);
            }
            if i.consume_key(Modifiers::CTRL, Key::Minus) {
                acts.push(Action::ZoomOut);
            }
            if i.consume_key(Modifiers::CTRL, Key::Num0) {
                acts.push(Action::ZoomReset);
            }
            if i.consume_key(Modifiers::NONE, Key::F1) {
                acts.push(Action::OpenInternal("about"));
            }
            if i.consume_key(Modifiers::ALT, Key::ArrowLeft) {
                acts.push(Action::Back);
            }
            if i.consume_key(Modifiers::ALT, Key::ArrowRight) {
                acts.push(Action::Forward);
            }
            if active_web_id.is_some() && i.consume_key(Modifiers::CTRL, Key::F) {
                open_find = true;
            }
            if find_open && find_count > 0 {
                if i.consume_key(Modifiers::SHIFT, Key::F3) {
                    find_prev = true;
                } else if i.consume_key(Modifiers::NONE, Key::F3) {
                    find_next = true;
                }
                if i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::G) {
                    find_prev = true;
                } else if i.consume_key(Modifiers::CTRL, Key::G) {
                    find_next = true;
                }
            }
            if find_open && find_focused {
                if i.consume_key(Modifiers::SHIFT, Key::Enter) {
                    if find_count > 0 {
                        find_prev = true;
                    }
                } else if i.consume_key(Modifiers::NONE, Key::Enter) {
                    if find_count > 0 {
                        find_next = true;
                    }
                }
            }
            if find_open && i.consume_key(Modifiers::NONE, Key::Escape) {
                close_find = true;
            }
            if !find_open
                && !urlbar_focused
                && !menu_open
                && active_loading
                && i.consume_key(Modifiers::NONE, Key::Escape)
            {
                stop = true;
            }
        });
        if focus_url {
            self.focus_url = true;
            self.focus_newtab = false;
        }
        if focus_newtab {
            self.focus_newtab = true;
            self.focus_url = false;
        }
        if stop {
            acts.push(Action::Stop);
        }
        if open_find {
            if let Some(id) = active_web_id {
                self.find.open = true;
                self.find.focus_requested = true;
                self.find_tab = Some(id);
            }
        }
        if find_open && find_count > 0 {
            if find_next {
                self.find.active = find_step(self.find.active, find_count, true);
            } else if find_prev {
                self.find.active = find_step(self.find.active, find_count, false);
            }
        }
        if close_find {
            self.find.open = false;
            ctx.memory_mut(|m| m.surrender_focus(find_input_id()));
        }
        for action in acts {
            self.apply(action, &ctx);
        }
    }

    fn update_window_title(&mut self, ctx: &egui::Context) {
        let title = format!("{} — Foren {}", self.active_tab().title(), crate::FOREN_VERSION);
        if title != self.last_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.last_title = title;
        }
    }
}

impl Drop for ForenApp {
    fn drop(&mut self) {
        let _ = self.save_now();
    }
}

impl eframe::App for ForenApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.tabs.is_empty() {
            self.new_tab_with("foren://newtab");
        }
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        }
        self.sync_find_with_active_tab();
        // An Enter/Escape in the toolbar can release focus before the web view
        // runs. Remember who owned the frame's keyboard input before that.
        let browser_keyboard = self.menu_open
            || self.focus_url
            || ctx.memory(|m| {
                [self.urlbar_id, find_input_id()]
                    .into_iter()
                    .any(|id| m.has_focus(id) || m.had_focus_last_frame(id))
            });
        self.handle_shortcuts(&ctx);
        let browser_keyboard =
            browser_keyboard || self.find.focus_requested || self.menu_open || self.focus_url;
        self.service_web_sessions(&ctx);

        let mut actions: Vec<Action> = Vec::new();
        let p = self.palette;
        let active_idx = self.active;
        let active_tab_id = self.tabs[active_idx].id;
        let loading_ids: HashSet<u64> = self
            .sessions
            .iter()
            .filter(|(id, s)| s.is_loading() && !self.stopped_tabs.contains(id))
            .map(|(id, _)| *id)
            .collect();
        let active_loading = loading_ids.contains(&active_tab_id);

        egui::Panel::top("foren-tabstrip")
            .frame(
                Frame::new()
                    .fill(p.bg)
                    .inner_margin(Margin::symmetric(6, 4)),
            )
            .show_separator_line(false)
            .show(ui, |ui| {
                chrome::tab_strip(
                    ui,
                    &self.tabs,
                    active_tab_id,
                    &loading_ids,
                    &mut self.images,
                    &p,
                    &mut actions,
                );
            });

        let bookmarked = {
            let url = self.tabs[active_idx].url();
            self.settings.is_bookmarked(url)
        };
        let engine = search_engine(&self.settings.search_engine);
        egui::Panel::top("foren-toolbar")
            .frame(
                Frame::new()
                    .fill(p.surface)
                    .inner_margin(Margin::symmetric(10, 6)),
            )
            .show_separator_line(false)
            .show(ui, |ui| {
                chrome::toolbar(
                    ui,
                    &mut self.tabs[active_idx],
                    &p,
                    bookmarked,
                    self.urlbar_id,
                    self.focus_url,
                    self.menu_open,
                    active_loading,
                    &self.settings.history,
                    &self.settings.bookmarks,
                    engine,
                    &mut self.suggest,
                    &mut actions,
                    &mut self.menu_anchor,
                );
            });
        self.focus_url = false;

        if self.settings.show_bookmarks_bar {
            egui::Panel::top("foren-bookmarksbar")
                .frame(
                    Frame::new()
                        .fill(p.surface)
                        .inner_margin(Margin::symmetric(10, 2)),
                )
                .show_separator_line(true)
                .show(ui, |ui| {
                    chrome::bookmarks_bar(ui, &self.settings.bookmarks, &p, &mut actions);
                });
        }

        if let Some((_, until)) = &self.toast {
            if Instant::now() >= *until {
                self.toast = None;
            }
        }
        let toast_msg = self.toast.as_ref().map(|(m, _)| m.clone());
        let zoom = self.tabs[active_idx].zoom;
        egui::Panel::bottom("foren-status")
            .frame(
                Frame::new()
                    .fill(p.bg)
                    .inner_margin(Margin::symmetric(12, 4)),
            )
            .show_separator_line(false)
            .show(ui, |ui| {
                chrome::status_bar(
                    ui,
                    &p,
                    toast_msg.as_deref(),
                    self.hovered_link.as_deref(),
                    active_loading,
                    zoom,
                );
            });

        self.hovered_link = None;
        let focus_newtab = self.focus_newtab;
        egui::CentralPanel::default()
            .frame(Frame::new().fill(p.bg).inner_margin(Margin::same(0)))
            .show(ui, |ui| {
                if active_loading {
                    chrome::loading_indicator(ui, &p);
                    ui.ctx().request_repaint_after(Duration::from_millis(16));
                }
                let page = self.tabs[active_idx].page.clone();
                match page {
                    Page::NewTab => pages::newtab::show(
                        ui,
                        &p,
                        &mut self.tabs[active_idx].newtab_query,
                        &self.settings.bookmarks,
                        focus_newtab,
                        &mut actions,
                    ),
                    Page::Settings => pages::settings::show(
                        ui,
                        &mut self.settings,
                        &p,
                        &mut self.settings_section,
                        &mut actions,
                    ),
                    Page::History => pages::history::show(
                        ui,
                        &p,
                        &mut self.settings,
                        &mut self.history_filter,
                        &mut actions,
                    ),
                    Page::Bookmarks => {
                        pages::bookmarks::show(ui, &p, &mut self.settings, &mut actions)
                    }
                    Page::About => pages::about::show(ui, &p),
                    Page::Web { url } => {
                        let tab_id = self.tabs[active_idx].id;
                        let zoom = self.tabs[active_idx].zoom;
                        if let Some(session) = self.sessions.get_mut(&tab_id) {
                            pages::web::show(
                                ui,
                                tab_id,
                                session,
                                zoom,
                                &p,
                                &mut self.images,
                                &mut self.hovered_link,
                                &mut actions,
                                &mut self.find,
                                browser_keyboard,
                            );
                        } else if self.stopped_tabs.contains(&tab_id) {
                            pages::placeholder::stopped(ui, &p, &url, &mut actions);
                        } else {
                            pages::placeholder::web(ui, &p, &url, &mut actions);
                        }
                    }
                    Page::NotFound { url } => {
                        pages::placeholder::not_found(ui, &p, &url, &mut actions)
                    }
                }
            });
        self.focus_newtab = false;

        if self.find.open && matches!(self.tabs[active_idx].page, Page::Web { .. }) {
            show_find_bar(&ctx, &mut self.find, &p);
        }

        if self.menu_open {
            if let Some(anchor) = self.menu_anchor {
                let can_reopen = !self.closed_tabs.is_empty();
                let can_find = matches!(self.tabs[active_idx].page, Page::Web { .. });
                let zoom = self.tabs[active_idx].zoom;
                let fullscreen = self.fullscreen;
                chrome::menu_popup(
                    &ctx,
                    anchor,
                    &p,
                    can_reopen,
                    active_loading,
                    can_find,
                    fullscreen,
                    zoom,
                    &mut actions,
                );
            }
        }

        for action in actions {
            self.apply(action, &ctx);
        }
        self.update_window_title(&ctx);
        self.persist_if_due();
        if self.toast.is_some() {
            ctx.request_repaint_after(Duration::from_millis(300));
        }
    }
}

/// Move `tab_id` to final index `to_index` in `tabs` (clamped), returning
/// whether the order changed.
fn move_tab(tabs: &mut Vec<Tab>, tab_id: u64, to_index: usize) -> bool {
    let Some(from) = tabs.iter().position(|t| t.id == tab_id) else {
        return false;
    };
    let tab = tabs.remove(from);
    let target = to_index.min(tabs.len());
    if target == from {
        tabs.insert(from, tab);
        return false;
    }
    tabs.insert(target, tab);
    true
}

fn active_index_for(tabs: &[Tab], active_id: Option<u64>, fallback: usize) -> usize {
    active_id
        .and_then(|id| tabs.iter().position(|t| t.id == id))
        .unwrap_or_else(|| fallback.min(tabs.len().saturating_sub(1)))
}

#[allow(deprecated)]
fn find_input_id() -> Id {
    Id::new("foren-find-input")
}

fn find_step(active: usize, count: usize, forward: bool) -> usize {
    if count == 0 {
        return 0;
    }
    let cur = active.min(count - 1);
    if forward {
        (cur + 1) % count
    } else {
        (cur + count - 1) % count
    }
}

fn find_match_label(query: &str, active: usize, count: usize) -> String {
    if query.is_empty() {
        String::new()
    } else if count == 0 {
        "No matches".to_string()
    } else {
        format!("{}/{}", active.min(count - 1) + 1, count)
    }
}

fn find_bar_button(ui: &mut egui::Ui, label: &str, tooltip: &str, p: &Palette) -> bool {
    let text = RichText::new(label)
        .size(widgets::scale_size(14.0))
        .color(p.text);
    ui.add(
        egui::Button::new(text)
            .fill(p.surface_alt)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(CornerRadius::same(6))
            .min_size(vec2(26.0, 26.0)),
    )
    .on_hover_text(tooltip)
    .clicked()
}

fn show_find_bar(ctx: &egui::Context, find: &mut FindState, p: &Palette) {
    egui::Area::new(Id::unique("foren-find-bar"))
        .order(egui::Order::Foreground)
        .anchor(Align2::RIGHT_TOP, vec2(-18.0, 144.0))
        .show(ctx, |ui| {
            Frame::new()
                .fill(p.surface)
                .stroke(Stroke::new(1.0, p.border))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(8))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let input_id = find_input_id();
                        let focused = ui.memory(|m| m.has_focus(input_id));
                        let mut step_next = false;
                        let mut step_prev = false;
                        let mut close = false;
                        if focused {
                            ctx.input_mut(|i| {
                                if i.consume_key(Modifiers::NONE, Key::Escape) {
                                    close = true;
                                } else if i.consume_key(Modifiers::SHIFT, Key::Enter) {
                                    step_prev = true;
                                } else if i.consume_key(Modifiers::NONE, Key::Enter) {
                                    step_next = true;
                                }
                            });
                        }
                        let edit_frame = Frame::new()
                            .fill(p.surface_alt)
                            .stroke(Stroke::new(1.0, p.border))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(8, 5));
                        let output = egui::TextEdit::singleline(&mut find.query)
                            .id(input_id)
                            .frame(edit_frame)
                            .desired_width(190.0)
                            .font(widgets::font(13.0))
                            .text_color(p.text)
                            .hint_text(RichText::new("Find in page").color(p.muted))
                            .show(ui);
                        let response = output.response.response;
                        if find.focus_requested {
                            response.request_focus();
                            find.focus_requested = false;
                        }
                        if response.changed() {
                            find.active = 0;
                            ctx.request_repaint();
                        }
                        if step_next || step_prev {
                            let count = find.match_count;
                            if count > 0 {
                                find.active = find_step(find.active, count, step_next);
                            }
                        }
                        let count = find.match_count;
                        let label = find_match_label(&find.query, find.active, count);
                        if !label.is_empty() {
                            let color = if count == 0 { p.danger } else { p.muted };
                            ui.label(
                                RichText::new(label)
                                    .size(widgets::scale_size(12.0))
                                    .color(color),
                            );
                        }
                        if find_bar_button(ui, "<", "Previous match (Shift+F3)", p) && count > 0 {
                            find.active = find_step(find.active, count, false);
                        }
                        if find_bar_button(ui, ">", "Next match (F3)", p) && count > 0 {
                            find.active = find_step(find.active, count, true);
                        }
                        if find_bar_button(ui, "x", "Close (Esc)", p) {
                            close = true;
                        }
                        if close {
                            find.open = false;
                            ctx.memory_mut(|m| m.surrender_focus(input_id));
                        }
                    });
                });
        });
}

/// URLs to open at startup: restored session tabs when enabled, otherwise the
/// homepage/start page. Blank entries are ignored.
fn session_start_urls(settings: &Settings) -> Vec<String> {
    let restored: Vec<String> = if settings.restore_session {
        settings
            .session_urls
            .iter()
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty())
            .collect()
    } else {
        Vec::new()
    };
    if restored.is_empty() {
        vec![startup_tab_url(settings)]
    } else {
        restored
    }
}

fn startup_tab_url(settings: &Settings) -> String {
    let raw = settings.homepage.trim();
    if raw.is_empty() {
        return "foren://newtab".to_string();
    }
    let template = search_engine(&settings.search_engine).template;
    from_address_bar(raw, template)
        .map(|u| u.to_string())
        .unwrap_or_else(|_| "foren://newtab".to_string())
}

#[cfg(test)]
mod tests {
    use super::{
        active_index_for, find_match_label, find_step, move_tab, session_start_urls,
        startup_tab_url, Tab,
    };
    use crate::config::Settings;

    #[test]
    fn find_step_wraps_next_and_previous() {
        assert_eq!(find_step(0, 3, true), 1);
        assert_eq!(find_step(2, 3, true), 0);
        assert_eq!(find_step(0, 3, false), 2);
        assert_eq!(find_step(1, 3, false), 0);
        assert_eq!(find_step(2, 2, false), 0);
    }

    #[test]
    fn find_step_handles_empty_and_out_of_range() {
        assert_eq!(find_step(5, 0, true), 0);
        assert_eq!(find_step(5, 0, false), 0);
        assert_eq!(find_step(10, 3, true), 0);
        assert_eq!(find_step(10, 3, false), 1);
    }

    #[test]
    fn find_match_label_formats_states() {
        assert_eq!(find_match_label("", 0, 0), "");
        assert_eq!(find_match_label("x", 0, 0), "No matches");
        assert_eq!(find_match_label("x", 0, 4), "1/4");
        assert_eq!(find_match_label("x", 2, 4), "3/4");
        assert_eq!(find_match_label("x", 9, 4), "4/4");
    }

    fn tabs_with_ids(ids: &[u64]) -> Vec<Tab> {
        ids.iter()
            .map(|id| Tab::new(*id, &format!("https://example.test/{id}")))
            .collect()
    }

    fn tab_ids(tabs: &[Tab]) -> Vec<u64> {
        tabs.iter().map(|t| t.id).collect()
    }

    #[test]
    fn move_tab_reorders_and_clamps_target_index() {
        let mut tabs = tabs_with_ids(&[1, 2, 3, 4]);
        assert!(move_tab(&mut tabs, 2, 2));
        assert_eq!(tab_ids(&tabs), vec![1, 3, 2, 4]);
        assert!(move_tab(&mut tabs, 1, usize::MAX));
        assert_eq!(tab_ids(&tabs), vec![3, 2, 4, 1]);
        assert!(move_tab(&mut tabs, 4, 0));
        assert_eq!(tab_ids(&tabs), vec![4, 3, 2, 1]);
        // Same final slot and unknown ids are no-ops.
        assert!(!move_tab(&mut tabs, 3, 1));
        assert_eq!(tab_ids(&tabs), vec![4, 3, 2, 1]);
        assert!(!move_tab(&mut tabs, 999, 0));
        assert_eq!(tab_ids(&tabs), vec![4, 3, 2, 1]);
        // Clamping a mid target on a two-tab strip.
        let mut pair = tabs_with_ids(&[10, 20]);
        assert!(move_tab(&mut pair, 10, 99));
        assert_eq!(tab_ids(&pair), vec![20, 10]);
        assert!(!move_tab(&mut pair, 10, 1));
        assert_eq!(tab_ids(&pair), vec![20, 10]);
    }

    #[test]
    fn active_tab_identity_follows_reorder() {
        let mut tabs = tabs_with_ids(&[1, 2, 3, 4]);
        // Moving another tab keeps the active tab id selected at its new index.
        let active_id = Some(2u64);
        assert!(move_tab(&mut tabs, 4, 0));
        assert_eq!(tab_ids(&tabs), vec![4, 1, 2, 3]);
        let idx = active_index_for(&tabs, active_id, 0);
        assert_eq!(idx, 2);
        assert_eq!(tabs[idx].id, 2);
        // Moving the active tab carries the active id with it.
        assert!(move_tab(&mut tabs, 2, 3));
        assert_eq!(tab_ids(&tabs), vec![4, 1, 3, 2]);
        let idx = active_index_for(&tabs, active_id, 0);
        assert_eq!(idx, 3);
        assert_eq!(tabs[idx].id, 2);
        // Clamping fallback when the active id disappeared.
        assert_eq!(active_index_for(&tabs, Some(99), 99), 3);
        assert_eq!(active_index_for(&[], Some(1), 5), 0);
    }

    #[test]
    fn startup_url_defaults_to_newtab_and_resolves_homepage() {
        let mut settings = Settings::default();
        assert_eq!(startup_tab_url(&settings), "foren://newtab");
        settings.homepage = "https://example.com/start".into();
        assert_eq!(startup_tab_url(&settings), "https://example.com/start");
        settings.homepage = "   ".into();
        assert_eq!(startup_tab_url(&settings), "foren://newtab");
    }

    #[test]
    fn startup_url_searches_single_word_homepages() {
        let mut settings = Settings::default();
        settings.homepage = "rust".into();
        let url = startup_tab_url(&settings);
        assert!(url.contains("duckduckgo.com"), "{url}");
        settings.search_engine = "wikipedia".into();
        let url = startup_tab_url(&settings);
        assert!(url.contains("wikipedia.org"), "{url}");
    }

    #[test]
    fn session_start_urls_restores_trimmed_urls_when_enabled() {
        let mut settings = Settings::default();
        settings.session_urls = vec![
            "  https://a.test/ ".into(),
            "   ".into(),
            "foren://settings".into(),
        ];
        settings.restore_session = false;
        assert_eq!(session_start_urls(&settings), vec!["foren://newtab".to_string()]);
        settings.restore_session = true;
        assert_eq!(
            session_start_urls(&settings),
            vec!["https://a.test/".to_string(), "foren://settings".to_string()]
        );
    }

    #[test]
    fn session_start_urls_falls_back_when_all_restored_urls_blank() {
        let mut settings = Settings::default();
        settings.restore_session = true;
        settings.session_urls = vec!["".into(), "  ".into()];
        settings.homepage = "https://home.test/".into();
        assert_eq!(session_start_urls(&settings), vec!["https://home.test/".to_string()]);
    }
}
