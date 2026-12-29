use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct SearchEngine {
    pub id: &'static str,
    pub name: &'static str,
    pub template: &'static str,
    pub blurb: &'static str,
}

pub static SEARCH_ENGINES: &[SearchEngine] = &[
    SearchEngine {
        id: "duckduckgo",
        name: "DuckDuckGo",
        template: "https://lite.duckduckgo.com/lite/?q={query}",
        blurb: "Private search, lightweight no-JS page",
    },
    SearchEngine {
        id: "bing",
        name: "Bing",
        template: "https://www.bing.com/search?q={query}",
        blurb: "Microsoft's search engine, server-rendered",
    },
    SearchEngine {
        id: "wikipedia",
        name: "Wikipedia",
        template: "https://en.wikipedia.org/w/index.php?search={query}",
        blurb: "The free encyclopedia",
    },
];

pub fn search_engine(id: &str) -> &'static SearchEngine {
    SEARCH_ENGINES
        .iter()
        .find(|e| e.id == id)
        .unwrap_or(&SEARCH_ENGINES[0])
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Bookmark {
    pub title: String,
    pub url: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryEntry {
    pub title: String,
    pub url: String,
    pub visited_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub theme: String,
    pub accent_override: Option<[u8; 3]>,
    pub homepage: String,
    pub search_engine: String,
    pub restore_session: bool,
    pub remember_history: bool,
    pub show_bookmarks_bar: bool,
    pub ui_scale: f32,
    pub font_scale: f32,
    pub animations: bool,
    pub bookmarks: Vec<Bookmark>,
    pub history: Vec<HistoryEntry>,
    pub session_urls: Vec<String>,
    pub session_active: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: "obsidian".to_string(),
            accent_override: None,
            homepage: "foren://newtab".to_string(),
            search_engine: "duckduckgo".to_string(),
            restore_session: false,
            remember_history: true,
            show_bookmarks_bar: true,
            ui_scale: 1.0,
            font_scale: 1.0,
            animations: true,
            bookmarks: vec![
                Bookmark {
                    title: "Foren Start".to_string(),
                    url: "foren://newtab".to_string(),
                },
                Bookmark {
                    title: "Rust".to_string(),
                    url: "https://www.rust-lang.org/".to_string(),
                },
                Bookmark {
                    title: "MDN Web Docs".to_string(),
                    url: "https://developer.mozilla.org/".to_string(),
                },
                Bookmark {
                    title: "crates.io".to_string(),
                    url: "https://crates.io/".to_string(),
                },
                Bookmark {
                    title: "egui".to_string(),
                    url: "https://egui.rs/".to_string(),
                },
                Bookmark {
                    title: "GitHub".to_string(),
                    url: "https://github.com/".to_string(),
                },
            ],
            history: Vec::new(),
            session_urls: Vec::new(),
            session_active: 0,
        }
    }
}

impl Settings {
    pub fn load() -> Self {
        let path = config_path();
        match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Settings>(&bytes) {
                Ok(mut settings) => {
                    settings.sanitize();
                    settings
                }
                Err(_) => {
                    // Keep the broken file around for inspection instead of silently losing it.
                    let _ = fs::rename(&path, path.with_extension("json.corrupt"));
                    Settings::default()
                }
            },
            Err(_) => Settings::default(),
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        let json = serde_json::to_vec_pretty(self)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        write_private_atomic(&config_path(), &json)
    }

    pub fn sanitize(&mut self) {
        self.ui_scale = self.ui_scale.clamp(0.7, 1.6);
        self.font_scale = self.font_scale.clamp(0.8, 1.4);
        if self.homepage.trim().is_empty() {
            self.homepage = "foren://newtab".to_string();
        }
        if !SEARCH_ENGINES.iter().any(|e| e.id == self.search_engine) {
            self.search_engine = SEARCH_ENGINES[0].id.to_string();
        }
        if !crate::theme::THEMES.iter().any(|t| t.id == self.theme) {
            self.theme = "obsidian".to_string();
        }
        self.history.truncate(500);
        self.bookmarks.truncate(200);
        if self.session_urls.is_empty() {
            self.session_active = 0;
        } else {
            self.session_active = self.session_active.min(self.session_urls.len() - 1);
        }
    }

    pub fn add_history(&mut self, url: &str, title: &str) {
        if !self.remember_history {
            return;
        }
        let now = now_unix();
        if let Some(front) = self.history.first_mut() {
            if front.url == url {
                front.visited_at = now;
                if !title.is_empty() {
                    front.title = title.to_string();
                }
                return;
            }
        }
        self.history.insert(
            0,
            HistoryEntry {
                title: title.to_string(),
                url: url.to_string(),
                visited_at: now,
            },
        );
        self.history.truncate(500);
    }

    pub fn clear_history(&mut self) {
        self.history.clear();
    }

    pub fn is_bookmarked(&self, url: &str) -> bool {
        self.bookmarks.iter().any(|b| b.url == url)
    }

    /// Add or replace a bookmark. Returns true when a new entry was inserted.
    /// Invalid/empty URLs are rejected (the caller can toast `bookmark_url_error`).
    pub fn add_bookmark(&mut self, title: &str, url: &str) -> Result<bool, String> {
        let url = normalize_bookmark_url(url)?;
        if let Some(existing) = self.bookmarks.iter_mut().find(|b| b.url == url) {
            let clean = bookmark_title(title, &url);
            if existing.title != clean {
                existing.title = clean;
                return Ok(false);
            }
            return Ok(false);
        }
        let title = bookmark_title(title, &url);
        self.bookmarks.insert(0, Bookmark { title, url });
        self.bookmarks.truncate(200);
        Ok(true)
    }

    /// Remove the bookmark whose URL matches exactly.
    pub fn remove_bookmark(&mut self, url: &str) -> bool {
        let before = self.bookmarks.len();
        self.bookmarks.retain(|b| b.url != url);
        self.bookmarks.len() != before
    }

    /// Replace a bookmark's title and/or URL. Returns Ok(true) when changed,
    /// Ok(false) when the edit was a no-op, or Err for an invalid URL.
    pub fn update_bookmark(
        &mut self,
        original_url: &str,
        title: &str,
        url: &str,
    ) -> Result<bool, String> {
        let url = normalize_bookmark_url(url)?;
        let Some(pos) = self.bookmarks.iter().position(|b| b.url == original_url) else {
            return Ok(false);
        };
        if url != original_url && self.bookmarks.iter().any(|b| b.url == url) {
            return Err("A bookmark for that address already exists".to_string());
        }
        let title = bookmark_title(title, &url);
        let bookmark = &mut self.bookmarks[pos];
        if bookmark.url == url && bookmark.title == title {
            return Ok(false);
        }
        bookmark.title = title;
        bookmark.url = url;
        Ok(true)
    }

    /// Remove a single history entry identified by URL + visit timestamp.
    pub fn remove_history(&mut self, url: &str, visited_at: u64) -> bool {
        let before = self.history.len();
        if let Some(pos) = self
            .history
            .iter()
            .position(|e| e.url == url && e.visited_at == visited_at)
        {
            self.history.remove(pos);
        }
        self.history.len() != before
    }
}

/// Validate and canonicalize an address typed into the bookmark editor.
/// Bare hosts such as `example.com/docs` gain an `https://` prefix.
pub fn normalize_bookmark_url(raw: &str) -> Result<String, String> {
    let input = raw.trim();
    if input.is_empty() {
        return Err("Enter an address to bookmark".to_string());
    }
    let lower = input.to_ascii_lowercase();
    let has_scheme = ["http://", "https://", "foren://", "about:"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
        || input.contains("://");
    let candidate = if has_scheme {
        input.to_string()
    } else {
        format!("https://{input}")
    };
    let parsed = foren_core::url::Url::parse(&candidate).map_err(|_| {
        "That doesn't look like a web address (try https://example.com)".to_string()
    })?;
    match parsed.scheme.as_str() {
        "http" | "https" | "foren" | "about" => {
            if matches!(parsed.scheme.as_str(), "http" | "https") && parsed.host.is_empty() {
                return Err("Enter a web address with a host, like https://example.com".to_string());
            }
            Ok(parsed.to_string())
        }
        "javascript" | "data" | "file" => {
            Err("That address type can't be bookmarked for safety".to_string())
        }
        _ => Err("Only web and Foren addresses can be bookmarked".to_string()),
    }
}

/// Fallback title for a bookmark when the title field is left blank.
pub fn bookmark_title(title: &str, url: &str) -> String {
    let clean = title.trim();
    if !clean.is_empty() {
        return clean.to_string();
    }
    foren_core::url::Url::parse(url)
        .ok()
        .map(|u| {
            if u.host.is_empty() {
                url.to_string()
            } else {
                u.host
            }
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| url.to_string())
}

pub fn config_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("foren");
        }
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".config").join("foren")
}

pub fn config_path() -> PathBuf {
    config_dir().join("settings.json")
}

pub fn cookies_path() -> PathBuf {
    config_dir().join("cookies.txt")
}

/// Load persisted cookie lines (see foren_core::net::export_cookies/import_cookies).
pub fn load_cookies() -> Vec<String> {
    match fs::read_to_string(cookies_path()) {
        Ok(text) => text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Persist cookie lines atomically (best-effort).
pub fn save_cookies(lines: &[String]) -> std::io::Result<()> {
    let mut text = lines.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    write_private_atomic(&cookies_path(), text.as_bytes())
}

/// Create `dir` (and missing ancestors), applying mode 0700 to directories we
/// create on unix. Existing directories are left untouched.
fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    #[cfg(unix)]
    let result = {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
    };
    #[cfg(not(unix))]
    let result = fs::create_dir_all(dir);
    match result {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
        Err(e) => Err(e),
    }
}

/// Best-effort fsync of a directory so a rename survives a crash.
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    {
        if let Ok(handle) = fs::File::open(dir) {
            let _ = handle.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Atomically write `bytes` to `path` via a uniquely named private temp file in
/// the same directory, fsyncing the data before renaming it into place.
/// Settings, cookies and localStorage all go through this so they are never
/// world-readable and never leave a predictable `*.tmp` name behind.
pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    ensure_private_dir(dir)?;

    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "foren".to_string());

    let (tmp, mut file) = {
        let mut attempts = 0u32;
        loop {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = dir.join(format!(".{name}.{}.{}.tmp", std::process::id(), n));
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&candidate) {
                Ok(file) => break (candidate, file),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempts < 32 => {
                    attempts += 1;
                }
                Err(e) => return Err(e),
            }
        }
    };

    let write_result = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    sync_dir(dir);
    Ok(())
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn format_time_ago(visited_at: u64, now: u64) -> String {
    let secs = now.saturating_sub(visited_at);
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3600 {
        format!("{} min ago", secs / 60)
    } else if secs < 86400 {
        format!("{} hr ago", secs / 3600)
    } else if secs < 86400 * 2 {
        "yesterday".to_string()
    } else {
        format!("{} days ago", secs / 86400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static XDG_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn defaults_start_with_empty_history() {
        let s = Settings::default();
        assert!(s.history.is_empty());
        let json = serde_json::to_string(&s).unwrap();
        assert!(!json.contains("\"downloads\""));
    }

    #[test]
    fn old_settings_with_downloads_key_still_loads() {
        let json = r#"{
            "theme": "nord",
            "homepage": "https://example.com/",
            "downloads": [
                {
                    "filename": "paper.pdf",
                    "path": "/home/u/paper.pdf",
                    "size": 2048,
                    "url": "https://example.test/paper.pdf",
                    "time": 123
                }
            ],
            "bookmarks": [],
            "history": []
        }"#;
        let mut s: Settings = serde_json::from_str(json).unwrap();
        s.sanitize();
        assert_eq!(s.theme, "nord");
        assert_eq!(s.homepage, "https://example.com/");
        assert!(s.history.is_empty());
        assert_eq!(s.search_engine, "duckduckgo");
    }

    #[test]
    fn normalize_bookmark_url_adds_scheme_and_canonicalizes() {
        assert_eq!(
            normalize_bookmark_url("example.com/docs").unwrap(),
            "https://example.com/docs"
        );
        assert_eq!(
            normalize_bookmark_url("  https://Example.COM/  ").unwrap(),
            "https://example.com/"
        );
        assert_eq!(
            normalize_bookmark_url("foren://settings").unwrap(),
            "foren://settings"
        );
        assert_eq!(
            normalize_bookmark_url("about:blank").unwrap(),
            "about:blank"
        );
    }

    #[test]
    fn normalize_bookmark_url_rejects_bad_input() {
        assert!(normalize_bookmark_url("").is_err());
        assert!(normalize_bookmark_url("   ").is_err());
        assert!(normalize_bookmark_url("hello world").is_err());
        assert!(normalize_bookmark_url("file:///etc/passwd").is_err());
        assert!(normalize_bookmark_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn bookmark_title_prefers_given_title_then_host() {
        assert_eq!(bookmark_title("  Docs ", "https://example.com/a"), "Docs");
        assert_eq!(bookmark_title("", "https://example.com/a"), "example.com");
        assert_eq!(bookmark_title("   ", "foren://newtab"), "newtab");
        assert_eq!(bookmark_title("", "not a url"), "not a url");
    }

    #[test]
    fn add_update_and_remove_bookmark() {
        let mut s = Settings::default();
        s.bookmarks.clear();
        assert!(s.add_bookmark("", "example.com/a").unwrap());
        assert_eq!(s.bookmarks[0].title, "example.com");
        assert_eq!(s.bookmarks[0].url, "https://example.com/a");
        // Adding the same URL updates the title instead of duplicating.
        assert!(!s.add_bookmark("New title", "https://example.com/a").unwrap());
        assert_eq!(s.bookmarks.len(), 1);
        assert_eq!(s.bookmarks[0].title, "New title");

        assert!(s
            .update_bookmark("https://example.com/a", "Docs", "https://example.com/b")
            .unwrap());
        assert_eq!(s.bookmarks[0].title, "Docs");
        assert_eq!(s.bookmarks[0].url, "https://example.com/b");
        // No-op edit reports false.
        assert!(!s
            .update_bookmark("https://example.com/b", "Docs", "https://example.com/b")
            .unwrap());
        // Unknown original URL is a no-op.
        assert!(!s
            .update_bookmark("https://missing.test/", "x", "https://example.com/c")
            .unwrap());
        assert!(s.remove_bookmark("https://example.com/b"));
        assert!(!s.remove_bookmark("https://example.com/b"));
        assert!(s.bookmarks.is_empty());
    }

    #[test]
    fn update_bookmark_rejects_duplicate_target_url() {
        let mut s = Settings::default();
        s.bookmarks.clear();
        s.add_bookmark("A", "https://a.test/").unwrap();
        s.add_bookmark("B", "https://b.test/").unwrap();
        let err = s
            .update_bookmark("https://a.test/", "A", "https://b.test/")
            .unwrap_err();
        assert!(err.contains("already exists"));
        assert!(s
            .update_bookmark("https://a.test/", "A", "not a url at all")
            .is_err());
    }

    #[test]
    fn remove_history_requires_matching_url_and_time() {
        let mut s = Settings::default();
        s.history = vec![
            HistoryEntry {
                title: "A".into(),
                url: "https://a.test/".into(),
                visited_at: 10,
            },
            HistoryEntry {
                title: "A again".into(),
                url: "https://a.test/".into(),
                visited_at: 20,
            },
            HistoryEntry {
                title: "B".into(),
                url: "https://b.test/".into(),
                visited_at: 10,
            },
        ];
        assert!(!s.remove_history("https://a.test/", 99));
        assert!(s.remove_history("https://a.test/", 20));
        assert_eq!(s.history.len(), 2);
        assert_eq!(s.history[0].visited_at, 10);
        assert_eq!(s.history[1].url, "https://b.test/");
    }

    #[test]
    fn session_active_defaults_to_zero_and_is_clamped_by_sanitize() {
        let s: Settings = serde_json::from_str(r#"{"session_urls":["https://a.test/"]}"#).unwrap();
        assert_eq!(s.session_active, 0);
        let mut s = Settings::default();
        s.session_active = 9;
        s.sanitize();
        assert_eq!(s.session_active, 0);
        s.session_urls = vec!["https://a.test/".into(), "https://b.test/".into()];
        s.session_active = 9;
        s.sanitize();
        assert_eq!(s.session_active, 1);
    }

    #[test]
    fn add_history_dedups_front_and_honors_remember_flag() {
        let mut s = Settings::default();
        s.history.clear();
        s.add_history("https://a.test/", "A");
        s.add_history("https://b.test/", "B");
        s.add_history("https://b.test/", "B2");
        assert_eq!(s.history.len(), 2);
        assert_eq!(s.history[0].url, "https://b.test/");
        assert_eq!(s.history[0].title, "B2");
        s.remember_history = false;
        s.add_history("https://c.test/", "C");
        assert_eq!(s.history.len(), 2);
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "foren-config-test-{}-{}-{}",
                std::process::id(),
                tag,
                n
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct XdgGuard {
        previous: Option<std::ffi::OsString>,
    }

    impl XdgGuard {
        fn set(dir: &Path) -> Self {
            let previous = std::env::var_os("XDG_CONFIG_HOME");
            std::env::set_var("XDG_CONFIG_HOME", dir);
            Self { previous }
        }
    }

    impl Drop for XdgGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
        }
    }

    fn assert_no_tmp_files(dir: &Path) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                assert!(!name.ends_with(".tmp"), "leftover temp file: {name}");
            }
        }
    }

    #[test]
    fn settings_and_cookies_save_privately_without_tmp_leftovers() {
        let _lock = XDG_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let temp = TempDir::new("persist");
        let xdg = temp.path().join("xdg");
        let _guard = XdgGuard::set(&xdg);

        let mut settings = Settings::default();
        settings.theme = "nord".into();
        settings.homepage = "https://example.test/".into();
        settings.save().unwrap();
        let settings_path = config_path();
        let loaded: Settings = serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
        assert_eq!(loaded, settings);

        // Saving again replaces the file cleanly without accumulating temps.
        settings.homepage = "https://second.test/".into();
        settings.save().unwrap();
        let loaded: Settings = serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
        assert_eq!(loaded.homepage, "https://second.test/");

        let cookies = ["a=1".to_string(), "b=2".to_string()];
        save_cookies(&cookies).unwrap();
        assert_eq!(fs::read_to_string(cookies_path()).unwrap(), "a=1\nb=2\n");
        assert_eq!(load_cookies(), vec!["a=1".to_string(), "b=2".to_string()]);
        assert_no_tmp_files(&config_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [&settings_path, &cookies_path()] {
                let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "unexpected mode for {}", path.display());
            }
            let dir_mode = fs::metadata(config_dir()).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "new config dir should be private");
        }
    }

    #[test]
    fn settings_and_cookies_save_fail_cleanly_when_dir_unusable() {
        let _lock = XDG_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let temp = TempDir::new("unwritable");
        let blocker = temp.path().join("not-a-dir");
        fs::write(&blocker, b"x").unwrap();
        let _guard = XdgGuard::set(&blocker);

        assert!(Settings::default().save().is_err());
        assert!(save_cookies(&["a=1".to_string()]).is_err());
        assert!(write_private_atomic(&blocker.join("settings.json"), b"{}").is_err());
        assert_eq!(fs::read(&blocker).unwrap(), b"x".as_slice());
        assert_no_tmp_files(temp.path());
    }
}
