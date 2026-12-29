use foren_core::url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Page {
    NewTab,
    Settings,
    History,
    Bookmarks,
    About,
    Web { url: String },
    NotFound { url: String },
}

impl Page {
    pub fn from_url(url: &str) -> Page {
        match Url::parse(url) {
            Err(_) => Page::NotFound {
                url: url.to_string(),
            },
            Ok(parsed) => match parsed.scheme.as_str() {
                "foren" | "about" => {
                    let key = if parsed.has_authority {
                        parsed.host.as_str()
                    } else {
                        parsed.path.as_str()
                    };
                    match key {
                        "" | "/" | "newtab" | "home" | "start" | "blank" => Page::NewTab,
                        "settings" => Page::Settings,
                        "history" => Page::History,
                        "bookmarks" => Page::Bookmarks,
                        "about" | "foren" | "version" => Page::About,
                        _ => Page::NotFound {
                            url: url.to_string(),
                        },
                    }
                }
                "http" | "https" => Page::Web {
                    url: url.to_string(),
                },
                _ => Page::NotFound {
                    url: url.to_string(),
                },
            },
        }
    }

    pub fn default_title(&self, url: &str) -> String {
        match self {
            Page::NewTab => "New Tab".to_string(),
            Page::Settings => "Settings".to_string(),
            Page::History => "History".to_string(),
            Page::Bookmarks => "Bookmarks".to_string(),
            Page::About => "About Foren".to_string(),
            Page::Web { .. } => match Url::parse(url) {
                Ok(parsed) => {
                    if parsed.host.is_empty() {
                        url.to_string()
                    } else {
                        parsed.host.clone()
                    }
                }
                Err(_) => url.to_string(),
            },
            Page::NotFound { .. } => "Page not found".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub url: String,
    pub title: String,
}

#[derive(Debug, Clone)]
pub struct Tab {
    pub id: u64,
    pub page: Page,
    pub history: Vec<Location>,
    pub hist_index: usize,
    pub address: String,
    pub zoom: f32,
    pub newtab_query: String,
    /// Resolved favicon URL for this tab's current page, if any.
    pub favicon_url: Option<String>,
}

impl Tab {
    pub fn new(id: u64, url: &str) -> Self {
        let page = Page::from_url(url);
        let title = page.default_title(url);
        Self {
            id,
            page,
            history: vec![Location {
                url: url.to_string(),
                title,
            }],
            hist_index: 0,
            address: url.to_string(),
            zoom: 1.0,
            newtab_query: String::new(),
            favicon_url: None,
        }
    }

    pub fn set_favicon_url(&mut self, url: Option<String>) {
        self.favicon_url = url;
    }

    pub fn title(&self) -> String {
        self.history
            .get(self.hist_index)
            .map(|l| l.title.clone())
            .unwrap_or_else(|| self.page.default_title(&self.address))
    }

    /// The committed URL of this tab (ignores unsubmitted edits in the address bar).
    pub fn url(&self) -> &str {
        self.history
            .get(self.hist_index)
            .map(|l| l.url.as_str())
            .unwrap_or("")
    }

    pub fn can_go_back(&self) -> bool {
        self.hist_index > 0
    }

    pub fn can_go_forward(&self) -> bool {
        self.hist_index + 1 < self.history.len()
    }
}

/// Entry index reached by going back from `hist_index`, or `None` at the start
/// of a tab's history.
pub fn back_index(hist_index: usize) -> Option<usize> {
    hist_index.checked_sub(1)
}

/// Entry index reached by going forward from `hist_index` in a history of
/// `len` entries, or `None` at the newest entry.
pub fn forward_index(hist_index: usize, len: usize) -> Option<usize> {
    if hist_index + 1 < len {
        Some(hist_index + 1)
    } else {
        None
    }
}

/// Active index after closing the tab at `closed_pos` when the previously
/// active tab was at `active_pos`, with `new_len` tabs remaining. Returns
/// `None` when no tabs remain. Closing a background tab keeps the active tab
/// selected; closing the active tab picks the next one (or the previous one at
/// the end of the strip).
pub fn next_active_after_close(closed_pos: usize, active_pos: usize, new_len: usize) -> Option<usize> {
    if new_len == 0 {
        None
    } else if closed_pos < active_pos {
        Some(active_pos - 1)
    } else {
        Some(active_pos.min(new_len - 1))
    }
}

#[cfg(test)]
mod tests {
    use super::{back_index, forward_index, next_active_after_close, Page, Tab};

    #[test]
    fn internal_urls_map_to_pages_with_aliases() {
        assert_eq!(Page::from_url("foren://newtab"), Page::NewTab);
        assert_eq!(Page::from_url("about:home"), Page::NewTab);
        assert_eq!(Page::from_url("foren://blank"), Page::NewTab);
        assert_eq!(Page::from_url("foren://settings"), Page::Settings);
        assert_eq!(Page::from_url("about:history"), Page::History);
        assert_eq!(Page::from_url("foren://bookmarks"), Page::Bookmarks);
        assert_eq!(Page::from_url("about:version"), Page::About);
        assert!(matches!(
            Page::from_url("foren://downloads"),
            Page::NotFound { .. }
        ));
        assert!(matches!(
            Page::from_url("foren://nope"),
            Page::NotFound { .. }
        ));
    }

    #[test]
    fn web_and_unsupported_urls_map_correctly() {
        assert_eq!(
            Page::from_url("https://example.test/a"),
            Page::Web {
                url: "https://example.test/a".to_string()
            }
        );
        assert!(matches!(Page::from_url("ftp://example.test/"), Page::NotFound { .. }));
        assert!(matches!(Page::from_url("not a url"), Page::NotFound { .. }));
    }

    #[test]
    fn page_default_titles_are_stable() {
        assert_eq!(Page::NewTab.default_title(""), "New Tab");
        assert_eq!(Page::Settings.default_title(""), "Settings");
        assert_eq!(Page::History.default_title(""), "History");
        assert_eq!(Page::Bookmarks.default_title(""), "Bookmarks");
        assert_eq!(Page::About.default_title(""), "About Foren");
        assert_eq!(
            Page::NotFound { url: "x".into() }.default_title("x"),
            "Page not found"
        );
        assert_eq!(
            Page::Web { url: "https://docs.rs/x".into() }.default_title("https://docs.rs/x"),
            "docs.rs"
        );
    }

    #[test]
    fn tab_history_navigation_helpers_cover_bounds() {
        assert_eq!(back_index(0), None);
        assert_eq!(back_index(1), Some(0));
        assert_eq!(back_index(4), Some(3));
        assert_eq!(forward_index(0, 1), None);
        assert_eq!(forward_index(0, 2), Some(1));
        assert_eq!(forward_index(1, 2), None);
        assert_eq!(forward_index(0, 0), None);
    }

    #[test]
    fn active_index_after_closing_tabs() {
        // Closing a tab before the active one shifts it left.
        assert_eq!(next_active_after_close(0, 2, 3), Some(1));
        // Closing a background tab keeps the active index.
        assert_eq!(next_active_after_close(3, 1, 4), Some(1));
        // Closing the active tab selects its right-hand neighbour.
        assert_eq!(next_active_after_close(1, 1, 3), Some(1));
        // Closing the active last tab selects the previous one.
        assert_eq!(next_active_after_close(2, 2, 2), Some(1));
        // Closing the only tab leaves nothing.
        assert_eq!(next_active_after_close(0, 0, 0), None);
    }

    #[test]
    fn tab_tracks_history_and_zoom_defaults() {
        let tab = Tab::new(7, "https://example.test/");
        assert_eq!(tab.id, 7);
        assert_eq!(tab.url(), "https://example.test/");
        assert!(!tab.can_go_back());
        assert!(!tab.can_go_forward());
        assert!((tab.zoom - 1.0).abs() < f32::EPSILON);
        assert_eq!(tab.title(), "example.test");
    }
}
