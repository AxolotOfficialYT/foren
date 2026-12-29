//! Origin-scoped Web Storage backing for the JS prelude.
//!
//! `localStorage` is persisted per origin under the Foren config directory
//! (`storage.json`) using atomic temp-file + rename writes. `sessionStorage`
//! stays in process memory only. Opaque origins (no base URL, `data:`,
//! `about:blank`, `file:`, ...) fall back to an in-memory per-thread bucket so
//! they never write to disk and never panic.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use foren_core::url::Url;

pub(crate) const PER_ORIGIN_LIMIT: usize = 5 * 1024 * 1024;
pub(crate) const TOTAL_LIMIT: usize = 50 * 1024 * 1024;
const MAX_ORIGINS: usize = 512;
const MAX_FILE_BYTES: u64 = (TOTAL_LIMIT + PER_ORIGIN_LIMIT + 1024 * 1024) as u64;
const STORAGE_VERSION: u64 = 1;
const STORAGE_FILE: &str = "storage.json";

/// Canonical origin key (`scheme://host:port`) for hierarchical URLs.
///
/// Returns `None` for opaque origins, including URLs without an authority,
/// empty hosts, `file:` URLs, and schemeless input.
pub(crate) fn origin_of_url(url: &Url) -> Option<String> {
    if !url.has_authority || url.host.is_empty() {
        return None;
    }
    let scheme = url.scheme.to_ascii_lowercase();
    if scheme.is_empty()
        || matches!(
            scheme.as_str(),
            "about" | "blob" | "data" | "file" | "javascript" | "mailto"
        )
    {
        return None;
    }
    let host = url.host.to_ascii_lowercase();
    match url.effective_port() {
        Some(port) => Some(format!("{scheme}://{host}:{port}")),
        None => Some(format!("{scheme}://{host}")),
    }
}

/// In-memory scope used for opaque origins/no base URL. The leading NUL makes
/// it impossible to collide with a normal origin key.
pub(crate) fn opaque_scope() -> String {
    format!("\0opaque:{:?}", std::thread::current().id())
}

/// Storage scope for the current document's base URL.
pub(crate) fn scope_key(base: Option<&Url>) -> String {
    base.and_then(origin_of_url).unwrap_or_else(opaque_scope)
}

fn is_opaque_scope(scope: &str) -> bool {
    scope.starts_with('\0')
}

/// Path for persisted localStorage. `FOREN_STORAGE_PATH` is an explicit
/// override useful for isolated tests; otherwise it follows `config_dir()`.
pub(crate) fn storage_file_path() -> PathBuf {
    if let Some(path) = std::env::var_os("FOREN_STORAGE_PATH") {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    crate::config::config_dir().join(STORAGE_FILE)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn parse_entries(json: &str) -> BTreeMap<String, String> {
    let parsed: serde_json::Value =
        serde_json::from_str(json).unwrap_or(serde_json::Value::Null);
    let mut entries = BTreeMap::new();
    if let serde_json::Value::Object(map) = parsed {
        for (k, v) in map {
            let text = match v {
                serde_json::Value::String(s) => s,
                other => other.to_string(),
            };
            entries.insert(k, text);
        }
    }
    entries
}

fn value_to_text(value: serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s,
        other => other.to_string(),
    }
}

/// Approximate serialized bytes for one origin's key/value map (including JSON
/// quoting/separator overhead). Good enough for quota enforcement while
/// avoiding repeated full serialization.
fn entries_size(entries: &BTreeMap<String, String>) -> usize {
    entries.iter().fold(0usize, |total, (k, v)| {
        total
            .saturating_add(k.len())
            .saturating_add(v.len())
            .saturating_add(8)
    })
}

fn corrupt_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".corrupt");
    PathBuf::from(os)
}

#[derive(Default)]
struct StoreData {
    origins: BTreeMap<String, BTreeMap<String, String>>,
}

impl StoreData {
    /// Read a storage file, treating missing, oversized, or corrupt files as
    /// empty. Corrupt files are moved aside for inspection, mirroring config.
    fn load_from(path: &Path) -> Self {
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(_) => return Self::default(),
        };
        if metadata.len() > MAX_FILE_BYTES {
            let _ = fs::rename(path, corrupt_path(path));
            return Self::default();
        }
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(_) => return Self::default(),
        };
        match Self::from_json_bytes(&bytes) {
            Some(data) => data,
            None => {
                let _ = fs::rename(path, corrupt_path(path));
                Self::default()
            }
        }
    }

    fn from_json_bytes(bytes: &[u8]) -> Option<Self> {
        let root: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let object = root.as_object()?;
        let origins_obj = match object.get("origins") {
            Some(serde_json::Value::Object(map)) => map,
            Some(_) => return Some(Self::default()),
            None => object,
        };

        let mut data = Self::default();
        let mut total = 0usize;
        for (origin, value) in origins_obj {
            if origin.is_empty() || is_opaque_scope(origin) {
                continue;
            }
            let Some(map) = value.as_object() else {
                continue;
            };
            let mut entries = BTreeMap::new();
            for (k, v) in map {
                entries.insert(k.clone(), value_to_text(v.clone()));
            }
            if entries.is_empty() {
                continue;
            }
            let size = entries_size(&entries);
            if size > PER_ORIGIN_LIMIT {
                continue;
            }
            if data.origins.len() >= MAX_ORIGINS {
                break;
            }
            if total.saturating_add(size) > TOTAL_LIMIT {
                continue;
            }
            total = total.saturating_add(size);
            data.origins.insert(origin.clone(), entries);
        }
        Some(data)
    }

    fn origin_json(&self, origin: &str) -> String {
        match self.origins.get(origin) {
            Some(entries) => {
                serde_json::to_string(entries).unwrap_or_else(|_| "{}".to_string())
            }
            None => "{}".to_string(),
        }
    }

    fn validate_entries(&self, origin: &str, entries: &BTreeMap<String, String>) -> bool {
        let size = entries_size(entries);
        if size > PER_ORIGIN_LIMIT {
            return false;
        }
        let is_new = !self.origins.contains_key(origin);
        if is_new && self.origins.len() >= MAX_ORIGINS {
            return false;
        }
        let mut total = size;
        for (other_origin, other_entries) in &self.origins {
            if other_origin == origin {
                continue;
            }
            total = total.saturating_add(entries_size(other_entries));
            if total > TOTAL_LIMIT {
                return false;
            }
        }
        true
    }

    fn set_origin(&mut self, origin: &str, entries: BTreeMap<String, String>) -> bool {
        if origin.is_empty() || is_opaque_scope(origin) {
            return false;
        }
        if !self.validate_entries(origin, &entries) {
            return false;
        }
        if entries.is_empty() {
            self.origins.remove(origin);
        } else {
            self.origins.insert(origin.to_string(), entries);
        }
        true
    }

    fn save_to(&self, path: &Path) -> bool {
        let origins: serde_json::Map<String, serde_json::Value> = self
            .origins
            .iter()
            .map(|(origin, entries)| {
                let map: serde_json::Map<String, serde_json::Value> = entries
                    .iter()
                    .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                    .collect();
                (origin.clone(), serde_json::Value::Object(map))
            })
            .collect();
        let root = serde_json::json!({
            "version": STORAGE_VERSION,
            "origins": serde_json::Value::Object(origins),
        });
        let bytes = match serde_json::to_vec_pretty(&root) {
            Ok(bytes) => bytes,
            Err(_) => return false,
        };
        crate::config::write_private_atomic(path, &bytes).is_ok()
    }
}

struct LocalCache {
    path: PathBuf,
    data: StoreData,
}

static LOCAL: Mutex<Option<LocalCache>> = Mutex::new(None);
static OPAQUE_LOCAL: Mutex<Option<BTreeMap<String, BTreeMap<String, String>>>> =
    Mutex::new(None);
static SESSION: Mutex<Option<BTreeMap<String, BTreeMap<String, String>>>> =
    Mutex::new(None);

fn opaque_load(scope: &str) -> String {
    let guard = lock(&OPAQUE_LOCAL);
    guard
        .as_ref()
        .and_then(|store| store.get(scope))
        .and_then(|entries| serde_json::to_string(entries).ok())
        .unwrap_or_else(|| "{}".to_string())
}

fn opaque_save(scope: &str, json: &str) -> bool {
    let entries = parse_entries(json);
    if entries_size(&entries) > PER_ORIGIN_LIMIT {
        return false;
    }
    let mut guard = lock(&OPAQUE_LOCAL);
    let store = guard.get_or_insert_with(BTreeMap::new);
    if entries.is_empty() {
        store.remove(scope);
    } else {
        store.insert(scope.to_string(), entries);
    }
    true
}

pub(crate) fn local_load(scope: &str) -> String {
    if is_opaque_scope(scope) {
        return opaque_load(scope);
    }
    let path = storage_file_path();
    let mut guard = lock(&LOCAL);
    if guard.as_ref().map_or(true, |cache| cache.path != path) {
        let data = StoreData::load_from(&path);
        *guard = Some(LocalCache { path, data });
    }
    guard
        .as_ref()
        .map(|cache| cache.data.origin_json(scope))
        .unwrap_or_else(|| "{}".to_string())
}

pub(crate) fn local_save(scope: &str, json: &str) -> bool {
    if is_opaque_scope(scope) {
        return opaque_save(scope, json);
    }
    let path = storage_file_path();
    let entries = parse_entries(json);
    let mut guard = lock(&LOCAL);
    if guard.as_ref().map_or(true, |cache| cache.path != path) {
        let data = StoreData::load_from(&path);
        *guard = Some(LocalCache {
            path: path.clone(),
            data,
        });
    }
    let Some(cache) = guard.as_mut() else {
        return false;
    };
    let previous = cache.data.origins.get(scope).cloned();
    if !cache.data.set_origin(scope, entries) {
        return false;
    }
    if !cache.data.save_to(&path) {
        if let Some(previous) = previous {
            cache.data.origins.insert(scope.to_string(), previous);
        } else {
            cache.data.origins.remove(scope);
        }
        return false;
    }
    true
}

pub(crate) fn session_load(scope: &str) -> String {
    let guard = lock(&SESSION);
    guard
        .as_ref()
        .and_then(|store| store.get(scope))
        .and_then(|entries| serde_json::to_string(entries).ok())
        .unwrap_or_else(|| "{}".to_string())
}

pub(crate) fn session_save(scope: &str, json: &str) -> bool {
    let entries = parse_entries(json);
    if entries_size(&entries) > PER_ORIGIN_LIMIT {
        return false;
    }
    let mut guard = lock(&SESSION);
    let store = guard.get_or_insert_with(BTreeMap::new);
    if entries.is_empty() {
        store.remove(scope);
    } else {
        store.insert(scope.to_string(), entries);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "foren-storage-test-{}-{}-{}",
                std::process::id(),
                tag,
                n
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> PathBuf {
            self.0.join("storage.json")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn load_local_at(path: &Path, origin: &str) -> String {
        StoreData::load_from(path).origin_json(origin)
    }

    fn save_local_at(path: &Path, origin: &str, json: &str) -> bool {
        let mut data = StoreData::load_from(path);
        if !data.set_origin(origin, parse_entries(json)) {
            return false;
        }
        data.save_to(path)
    }

    #[test]
    fn origins_are_canonical_and_isolated() {
        let https = Url::parse("https://Example.COM/some/path").unwrap();
        let https_explicit = Url::parse("https://example.com:443/other").unwrap();
        let http = Url::parse("http://example.com/").unwrap();
        let other_port = Url::parse("https://example.com:8443/").unwrap();
        let other_host = Url::parse("https://other.example/").unwrap();

        assert_eq!(origin_of_url(&https).as_deref(), Some("https://example.com:443"));
        assert_eq!(
            origin_of_url(&https),
            origin_of_url(&https_explicit),
            "default ports must canonicalize to the same origin"
        );
        assert_ne!(origin_of_url(&https), origin_of_url(&http));
        assert_ne!(origin_of_url(&https), origin_of_url(&other_port));
        assert_ne!(origin_of_url(&https), origin_of_url(&other_host));

        let dir = TempDir::new("isolation");
        let path = dir.path();
        let a = origin_of_url(&https).unwrap();
        let b = origin_of_url(&other_host).unwrap();
        assert!(save_local_at(&path, &a, r#"{"token":"a"}"#));
        assert!(save_local_at(&path, &b, r#"{"token":"b"}"#));

        let a_json: serde_json::Value = serde_json::from_str(&load_local_at(&path, &a)).unwrap();
        let b_json: serde_json::Value = serde_json::from_str(&load_local_at(&path, &b)).unwrap();
        assert_eq!(a_json["token"], "a");
        assert_eq!(b_json["token"], "b");
        assert_eq!(load_local_at(&path, "https://missing.example:443"), "{}");
    }

    #[test]
    fn opaque_origins_have_no_persistent_origin() {
        for raw in [
            "data:text/html,<h1>hi</h1>",
            "about:blank",
            "file:///tmp/example.html",
            "file://localhost/tmp/example.html",
            "javascript:void(0)",
        ] {
            let url = Url::parse(raw).unwrap();
            assert!(
                origin_of_url(&url).is_none(),
                "{raw} should be treated as opaque"
            );
            let scope = scope_key(Some(&url));
            assert!(is_opaque_scope(&scope));
        }
        assert!(is_opaque_scope(&scope_key(None)));
    }

    #[test]
    fn local_storage_roundtrips_and_persists_on_disk() {
        let dir = TempDir::new("roundtrip");
        let path = dir.path();
        let origin = "https://persist.example:443";

        assert_eq!(load_local_at(&path, origin), "{}");
        assert!(save_local_at(
            &path,
            origin,
            r#"{"alpha":"one","beta":"two"}"#
        ));
        assert!(path.exists());
        let raw = fs::read(&path).unwrap();
        let file_json: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(file_json["version"], 1);
        assert_eq!(file_json["origins"][origin]["alpha"], "one");

        // A fresh read (simulating a new process/page) sees the persisted data.
        let loaded: serde_json::Value =
            serde_json::from_str(&load_local_at(&path, origin)).unwrap();
        assert_eq!(loaded["alpha"], "one");
        assert_eq!(loaded["beta"], "two");

        // Updating and removing keys persists and keeps valid JSON.
        assert!(save_local_at(&path, origin, r#"{"beta":"changed"}"#));
        let loaded: serde_json::Value =
            serde_json::from_str(&load_local_at(&path, origin)).unwrap();
        assert!(loaded.get("alpha").is_none());
        assert_eq!(loaded["beta"], "changed");
        let raw = fs::read(&path).unwrap();
        let _: serde_json::Value = serde_json::from_slice(&raw).unwrap();

        // Clearing an origin removes it from the persisted file.
        assert!(save_local_at(&path, origin, "{}"));
        assert_eq!(load_local_at(&path, origin), "{}");
        let raw = fs::read(&path).unwrap();
        let file_json: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert!(file_json["origins"].get(origin).is_none());
    }

    #[test]
    fn corrupt_or_missing_files_recover_safely() {
        let dir = TempDir::new("corrupt");
        let path = dir.path();
        let origin = "https://recover.example:443";

        assert_eq!(load_local_at(&path, origin), "{}");

        fs::write(&path, b"{not valid json").unwrap();
        assert_eq!(load_local_at(&path, origin), "{}");
        assert!(corrupt_path(&path).exists());
        assert!(!path.exists());

        // Recovery after corruption: saving again creates valid JSON.
        assert!(save_local_at(&path, origin, r#"{"ok":"yes"}"#));
        let raw = fs::read(&path).unwrap();
        let file_json: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(file_json["origins"][origin]["ok"], "yes");

        // Wrong top-level shape is also tolerated.
        fs::write(&path, b"{\"version\":1,\"origins\":\"broken\"}").unwrap();
        assert_eq!(load_local_at(&path, origin), "{}");

        // A JSON array / truncated file is corrupt, not a panic.
        fs::write(&path, b"[]").unwrap();
        assert_eq!(load_local_at(&path, origin), "{}");
        fs::write(&path, b"{\"version\":1,\"origins\":{").unwrap();
        assert_eq!(load_local_at(&path, origin), "{}");
    }

    #[test]
    fn per_origin_quota_rejects_oversized_saves_without_corrupting_file() {
        let dir = TempDir::new("quota");
        let path = dir.path();
        let origin = "https://quota.example:443";
        assert!(save_local_at(&path, origin, r#"{"small":"keep"}"#));

        let huge = "x".repeat(PER_ORIGIN_LIMIT);
        let json = serde_json::json!({ "big": huge }).to_string();
        assert!(!save_local_at(&path, origin, &json));

        // Previous data and valid JSON remain.
        let loaded: serde_json::Value =
            serde_json::from_str(&load_local_at(&path, origin)).unwrap();
        assert_eq!(loaded["small"], "keep");
        assert!(loaded.get("big").is_none());
        let raw = fs::read(&path).unwrap();
        let _: serde_json::Value = serde_json::from_slice(&raw).unwrap();

        // Other origins can still be stored.
        assert!(save_local_at(&path, "https://other.example:443", r#"{"k":"v"}"#));
    }

    #[test]
    fn session_storage_is_origin_scoped_and_not_written_to_disk() {
        let dir = TempDir::new("session");
        let path = dir.path();
        let origin_a = "https://session-a.example:443";
        let origin_b = "https://session-b.example:443";

        assert_eq!(session_load(origin_a), "{}");
        assert!(session_save(origin_a, r#"{"count":"1"}"#));
        assert_eq!(session_load(origin_b), "{}");

        let loaded: serde_json::Value =
            serde_json::from_str(&session_load(origin_a)).unwrap();
        assert_eq!(loaded["count"], "1");

        // Session data must not appear in the persistent local store or on disk.
        assert_eq!(load_local_at(&path, origin_a), "{}");
        assert!(!path.exists());
    }

    #[test]
    fn opaque_local_storage_is_in_memory_only() {
        let dir = TempDir::new("opaque-local");
        let path = dir.path();
        let scope = format!("\0opaque:test-opaque-local-{}", std::process::id());

        assert_eq!(opaque_load(&scope), "{}");
        assert!(opaque_save(&scope, r#"{"k":"v"}"#));
        let loaded: serde_json::Value = serde_json::from_str(&opaque_load(&scope)).unwrap();
        assert_eq!(loaded["k"], "v");
        assert_eq!(load_local_at(&path, &scope), "{}");
        assert!(!path.exists());

        assert!(opaque_save(&scope, "{}"));
        assert_eq!(opaque_load(&scope), "{}");
    }

    #[test]
    fn poisoned_mutex_is_recovered() {
        let mutex = Arc::new(Mutex::new(7usize));
        let cloned = Arc::clone(&mutex);
        let _ = std::thread::spawn(move || {
            let _guard = cloned.lock().unwrap();
            panic!("poison the test mutex");
        })
        .join();
        assert!(mutex.is_poisoned());
        let guard = lock(&mutex);
        assert_eq!(*guard, 7);
    }

    fn assert_no_tmp_files(dir: &Path) {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(!name.ends_with(".tmp"), "leftover temp file: {name}");
        }
    }

    #[test]
    fn storage_saves_privately_without_tmp_leftovers() {
        let dir = TempDir::new("private");
        let path = dir.path();
        let origin = "https://private.example:443";

        assert!(save_local_at(&path, origin, r#"{"secret":"value"}"#));
        let raw = fs::read(&path).unwrap();
        let file_json: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(file_json["origins"][origin]["secret"], "value");

        // Saving again keeps valid contents and leaves no temp files behind.
        assert!(save_local_at(&path, origin, r#"{"secret":"updated"}"#));
        let loaded: serde_json::Value = serde_json::from_str(&load_local_at(&path, origin)).unwrap();
        assert_eq!(loaded["secret"], "updated");
        assert_no_tmp_files(&dir.0);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "storage file should be owner-only");
        }
    }

    #[test]
    fn storage_save_failure_leaves_no_temp_files() {
        let dir = TempDir::new("unwritable");
        let blocker = dir.0.join("not-a-dir");
        fs::write(&blocker, b"x").unwrap();
        let path = blocker.join("storage.json");

        assert!(!save_local_at(&path, "https://fail.example:443", r#"{"a":"b"}"#));
        assert_eq!(fs::read(&blocker).unwrap(), b"x".as_slice());
        assert_no_tmp_files(&dir.0);
    }
}
