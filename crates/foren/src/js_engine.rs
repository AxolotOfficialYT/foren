//! Synchronous QuickJS compatibility shim for Foren's transition from Boa.
//!
//! The rest of the JavaScript bridge (`js.rs`) is written against a small,
//! value-only, synchronous API: `JsValue` primitives, `JsString`, `Source`,
//! native function pointers and a `Context`. This module hosts the QuickJS
//! runtime per page worker and adapts that API onto `rquickjs`.
//!
//! The shim represents primitive JS values plus copied binary data (`Bytes`)
//! for WebAssembly/binary bridges. Native callbacks receive primitives and
//! copied ArrayBuffer/typed-array bytes; objects/arrays/functions fall back to
//! JS `ToString` where possible, else `undefined`. Returning `JsValue::Bytes`
//! creates a fresh QuickJS `ArrayBuffer`. The JS prelude in `js.rs` keeps DOM
//! objects, event listeners, timers and promise glue on the JavaScript side,
//! so no persistent QuickJS handles need to cross this boundary.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use foren_core::net;
use foren_core::url::Url;
use rquickjs::context::EvalOptions;
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::prelude::*;
use rquickjs::runtime::InterruptHandler;
use rquickjs::{
    ArrayBuffer, CatchResultExt, CaughtError, Coerced, Ctx, Exception, Function, JobError, Module,
    Object, Runtime, U8Clamped, Value,
};

pub type JsResult<T> = Result<T, JsError>;

/// Default QuickJS heap limit (1 GiB).
pub const DEFAULT_MEMORY_LIMIT_BYTES: usize = 1024 * 1024 * 1024;
/// Default QuickJS stack limit (1 MiB).
pub const DEFAULT_MAX_STACK_SIZE: usize = 1024 * 1024;
/// Default QuickJS GC cycle threshold (16 MiB).
pub const DEFAULT_GC_THRESHOLD_BYTES: usize = 16 * 1024 * 1024;
/// Default wall-clock budget for one top-level script eval, event callback or
/// timer callback before the QuickJS interrupt handler aborts it.
pub const DEFAULT_SCRIPT_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound on remembered promise-rejection events per page engine.
pub const MAX_REJECTION_EVENTS: usize = 1024;

/// Prefix used as the synthetic QuickJS module name for inline
/// `<script type="module">` elements. Relative imports from such modules
/// resolve against the page URL and `import.meta.url` reports the page URL.
pub const MODULE_INLINE_PREFIX: &str = "foren-inline-module:";
/// Maximum size of one module source (bytes).
pub const MODULE_MAX_SOURCE_BYTES: usize = 8 * 1024 * 1024;
/// Maximum number of modules loaded per page.
pub const MODULE_MAX_MODULES: usize = 256;
/// Maximum cumulative module source size per page (bytes).
pub const MODULE_MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;
/// Per-module network timeout.
const MODULE_FETCH_TIMEOUT: Duration = Duration::from_secs(6);
/// Wall-clock cap for resolving/evaluating one module graph.
const MODULE_GRAPH_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsError {
    /// Formatted error text (what `Display`/`to_string()` returns).
    message: String,
    /// JavaScript error `name` (for example `"TypeError"`), when known.
    name: Option<String>,
    /// Raw JavaScript error message, when known.
    detail: Option<String>,
    /// JavaScript stack trace, when known.
    stack: Option<String>,
}

impl JsError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            name: None,
            detail: None,
            stack: None,
        }
    }

    fn with_details(
        message: impl Into<String>,
        name: Option<String>,
        detail: Option<String>,
        stack: Option<String>,
    ) -> Self {
        Self {
            message: message.into(),
            name,
            detail,
            stack,
        }
    }

    #[cfg(test)]
    /// Full formatted error text (identical to `to_string()`), including the
    /// `Error:` prefix and stack when present.
    pub fn text(&self) -> &str {
        &self.message
    }

    #[cfg(test)]
    /// JavaScript `error.message` when the error came from a JS exception,
    /// falling back to the full formatted text for engine/native errors.
    pub fn message(&self) -> &str {
        self.detail.as_deref().unwrap_or(&self.message)
    }

    #[cfg(test)]
    /// JavaScript `error.name` when the error came from a JS exception.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    #[cfg(test)]
    /// Raw JavaScript `error.message` when available (alias for
    /// [`message`](Self::message) that keeps the JS-only distinction).
    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }

    #[cfg(test)]
    /// JavaScript `error.stack` when available.
    pub fn stack(&self) -> Option<&str> {
        self.stack.as_deref()
    }
}

impl fmt::Display for JsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for JsError {}

impl From<String> for JsError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for JsError {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

fn rq_error_to_js_error(err: rquickjs::Error) -> JsError {
    JsError::new(err.to_string())
}

#[derive(Clone, Debug, PartialEq)]
pub struct JsString(pub String);

impl JsString {
    pub fn to_std_string_lossy(&self) -> String {
        self.0.clone()
    }
}

impl From<&str> for JsString {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for JsString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&String> for JsString {
    fn from(value: &String) -> Self {
        Self(value.clone())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum JsValue {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Bytes(Vec<u8>),
}

impl JsValue {
    pub fn undefined() -> Self {
        Self::Undefined
    }

    pub fn null() -> Self {
        Self::Null
    }

    pub fn to_string(&self, _ctx: &mut Context) -> JsResult<JsString> {
        Ok(JsString::from(js_value_display(self)))
    }

    pub fn to_number(&self, _ctx: &mut Context) -> JsResult<f64> {
        let n = match self {
            JsValue::Number(n) => *n,
            JsValue::Bool(b) => {
                if *b {
                    1.0
                } else {
                    0.0
                }
            }
            JsValue::Null => 0.0,
            JsValue::Undefined => f64::NAN,
            JsValue::String(s) => js_string_to_number(s),
            JsValue::Bytes(_) => {
                return Err(JsError::from("cannot convert binary bytes to a number"));
            }
        };
        Ok(n)
    }

    pub fn is_null_or_undefined(&self) -> bool {
        matches!(self, JsValue::Null | JsValue::Undefined)
    }

    #[cfg(test)]
    pub fn is_undefined(&self) -> bool {
        matches!(self, JsValue::Undefined)
    }

    #[cfg(test)]
    pub fn is_null(&self) -> bool {
        matches!(self, JsValue::Null)
    }

    #[cfg(test)]
    pub fn is_bool(&self) -> bool {
        matches!(self, JsValue::Bool(_))
    }

    #[cfg(test)]
    pub fn is_number(&self) -> bool {
        matches!(self, JsValue::Number(_))
    }

    #[cfg(test)]
    pub fn is_string(&self) -> bool {
        matches!(self, JsValue::String(_))
    }

    #[cfg(test)]
    pub fn is_bytes(&self) -> bool {
        matches!(self, JsValue::Bytes(_))
    }

    #[cfg(test)]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            JsValue::Bool(v) => Some(*v),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn as_number(&self) -> Option<f64> {
        match self {
            JsValue::Number(v) => Some(*v),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsValue::String(v) => Some(v.as_str()),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            JsValue::Bytes(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn type_name(&self) -> &'static str {
        match self {
            JsValue::Undefined => "undefined",
            JsValue::Null => "null",
            JsValue::Bool(_) => "boolean",
            JsValue::Number(_) => "number",
            JsValue::String(_) => "string",
            JsValue::Bytes(_) => "bytes",
        }
    }
}

impl From<f64> for JsValue {
    fn from(value: f64) -> Self {
        Self::Number(value)
    }
}

impl From<f32> for JsValue {
    fn from(value: f32) -> Self {
        Self::Number(value as f64)
    }
}

impl From<usize> for JsValue {
    fn from(value: usize) -> Self {
        Self::Number(value as f64)
    }
}

impl From<i32> for JsValue {
    fn from(value: i32) -> Self {
        Self::Number(value as f64)
    }
}

impl From<u32> for JsValue {
    fn from(value: u32) -> Self {
        Self::Number(value as f64)
    }
}

impl From<bool> for JsValue {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<&str> for JsValue {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<String> for JsValue {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<JsString> for JsValue {
    fn from(value: JsString) -> Self {
        Self::String(value.0)
    }
}

impl From<Vec<u8>> for JsValue {
    fn from(value: Vec<u8>) -> Self {
        Self::Bytes(value)
    }
}

impl From<&[u8]> for JsValue {
    fn from(value: &[u8]) -> Self {
        Self::Bytes(value.to_vec())
    }
}

impl From<i64> for JsValue {
    fn from(value: i64) -> Self {
        Self::Number(value as f64)
    }
}

impl From<u64> for JsValue {
    fn from(value: u64) -> Self {
        Self::Number(value as f64)
    }
}

fn number_to_js_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".to_owned();
    }
    if n == 0.0 {
        // Covers both +0 and -0: JS String(-0) === "0".
        return "0".to_owned();
    }
    if n.is_infinite() {
        return if n.is_sign_positive() {
            "Infinity".to_owned()
        } else {
            "-Infinity".to_owned()
        };
    }
    if n.fract() == 0.0 && n.abs() < 1e21 {
        format!("{n:.0}")
    } else {
        format!("{n}")
    }
}

fn js_value_display(value: &JsValue) -> String {
    match value {
        JsValue::Undefined => "undefined".to_owned(),
        JsValue::Null => "null".to_owned(),
        JsValue::Bool(b) => {
            if *b {
                "true".to_owned()
            } else {
                "false".to_owned()
            }
        }
        JsValue::Number(n) => number_to_js_string(*n),
        JsValue::String(s) => s.clone(),
        JsValue::Bytes(bytes) => format!("[bytes {}]", bytes.len()),
    }
}

fn js_string_to_number(s: &str) -> f64 {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    match trimmed {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return u64::from_str_radix(hex, 16)
            .map(|v| v as f64)
            .unwrap_or(f64::NAN);
    }
    if let Some(bin) = trimmed
        .strip_prefix("0b")
        .or_else(|| trimmed.strip_prefix("0B"))
    {
        return u64::from_str_radix(bin, 2)
            .map(|v| v as f64)
            .unwrap_or(f64::NAN);
    }
    if let Some(oct) = trimmed
        .strip_prefix("0o")
        .or_else(|| trimmed.strip_prefix("0O"))
    {
        return u64::from_str_radix(oct, 8)
            .map(|v| v as f64)
            .unwrap_or(f64::NAN);
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    bytes: Vec<u8>,
}

impl Source {
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.to_vec(),
        }
    }

    pub fn from_string(source: String) -> Self {
        Self {
            bytes: source.into_bytes(),
        }
    }

    pub fn from_str(source: &str) -> Self {
        Self::from_bytes(source.as_bytes())
    }

    #[cfg(test)]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

impl From<&str> for Source {
    fn from(value: &str) -> Self {
        Self::from_bytes(value.as_bytes())
    }
}

impl From<String> for Source {
    fn from(value: String) -> Self {
        Self::from_string(value)
    }
}

impl From<Vec<u8>> for Source {
    fn from(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }
}

/// Options controlling one synchronous `eval` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvalConfig {
    /// Script filename shown in QuickJS error stacks. `None` uses QuickJS's
    /// `"eval_script"` default.
    pub filename: Option<String>,
    /// Force strict mode (`"use strict"`) for this evaluation.
    pub strict: bool,
    /// Evaluate as a global script (`true`, the default) or as a module
    /// (`false`).
    pub global: bool,
    /// Enable top-level `await` handling for this evaluation.
    pub promise: bool,
    /// Omit stack frames before this eval from backtraces.
    pub backtrace_barrier: bool,
}

impl Default for EvalConfig {
    fn default() -> Self {
        Self {
            filename: Some("<script>".to_owned()),
            strict: false,
            global: true,
            promise: false,
            backtrace_barrier: false,
        }
    }
}

impl EvalConfig {
    pub fn named(filename: impl Into<String>) -> Self {
        Self {
            filename: Some(filename.into()),
            ..Self::default()
        }
    }

    pub fn with_filename(mut self, filename: impl Into<String>) -> Self {
        self.filename = Some(filename.into());
        self
    }

    #[cfg(test)]
    pub fn with_strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }

    #[cfg(test)]
    pub fn with_global(mut self, global: bool) -> Self {
        self.global = global;
        self
    }

    #[cfg(test)]
    pub fn with_promise(mut self, promise: bool) -> Self {
        self.promise = promise;
        self
    }

    #[cfg(test)]
    pub fn with_backtrace_barrier(mut self, barrier: bool) -> Self {
        self.backtrace_barrier = barrier;
        self
    }
}

/// QuickJS runtime resource configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeConfig {
    /// Heap limit in bytes (`0` asks QuickJS for no explicit limit).
    pub memory_limit_bytes: usize,
    /// Maximum JS call stack size in bytes.
    pub max_stack_size: usize,
    /// Garbage-collection cycle threshold in bytes.
    pub gc_threshold_bytes: usize,
    /// Wall-clock timeout for one armed script/event/timer task.
    pub script_timeout: Duration,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            memory_limit_bytes: DEFAULT_MEMORY_LIMIT_BYTES,
            max_stack_size: DEFAULT_MAX_STACK_SIZE,
            gc_threshold_bytes: DEFAULT_GC_THRESHOLD_BYTES,
            script_timeout: DEFAULT_SCRIPT_TIMEOUT,
        }
    }
}

impl RuntimeConfig {
    #[cfg(test)]
    pub fn new(
        memory_limit_bytes: usize,
        max_stack_size: usize,
        gc_threshold_bytes: usize,
    ) -> Self {
        Self {
            memory_limit_bytes,
            max_stack_size,
            gc_threshold_bytes,
            script_timeout: DEFAULT_SCRIPT_TIMEOUT,
        }
    }

    /// Set the per-task script watchdog timeout.
    #[allow(dead_code)]
    pub fn with_script_timeout(mut self, script_timeout: Duration) -> Self {
        self.script_timeout = script_timeout;
        self
    }
}

const WATCHDOG_DISARMED: u64 = u64::MAX;
const TRIP_NONE: u8 = 0;
const TRIP_TIMEOUT: u8 = 1;
const TRIP_CANCELLED: u8 = 2;

/// Why the script watchdog interrupted a running JS call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchdogTrip {
    /// The per-call deadline elapsed.
    Timeout,
    /// The page/tab cancel flag became false.
    Cancelled,
}

struct WatchdogShared {
    /// Monotonic reference used for deadline arithmetic in the interrupt
    /// handler without locking.
    base: Instant,
    /// Deadline in nanoseconds since `base`; `WATCHDOG_DISARMED` when idle.
    deadline_nanos: AtomicU64,
    timeout_nanos: AtomicU64,
    /// Nesting depth so inner guarded calls keep the outer deadline/trip.
    depth: AtomicU32,
    /// First reason the handler tripped (see `TRIP_*`).
    trip: AtomicU8,
}

fn duration_to_watchdog_nanos(timeout: Duration) -> u64 {
    timeout
        .as_nanos()
        .min((WATCHDOG_DISARMED - 1) as u128) as u64
}

/// Shared handle to a page engine's script watchdog.
#[derive(Clone)]
pub struct ScriptWatchdog {
    shared: Arc<WatchdogShared>,
}

impl ScriptWatchdog {
    fn new(timeout: Duration) -> Self {
        Self {
            shared: Arc::new(WatchdogShared {
                base: Instant::now(),
                deadline_nanos: AtomicU64::new(WATCHDOG_DISARMED),
                timeout_nanos: AtomicU64::new(duration_to_watchdog_nanos(timeout)),
                depth: AtomicU32::new(0),
                trip: AtomicU8::new(TRIP_NONE),
            }),
        }
    }

    fn shared(&self) -> Arc<WatchdogShared> {
        Arc::clone(&self.shared)
    }

    #[allow(dead_code)]
    pub fn set_timeout(&self, timeout: Duration) {
        self.shared
            .timeout_nanos
            .store(duration_to_watchdog_nanos(timeout), Ordering::Relaxed);
    }

    /// Arm the deadline for a top-level script/callback task. Nested calls
    /// keep the outermost task's deadline and trip reason.
    pub fn begin(&self) {
        if self.shared.depth.fetch_add(1, Ordering::AcqRel) == 0 {
            self.shared.trip.store(TRIP_NONE, Ordering::Relaxed);
            let timeout = self.shared.timeout_nanos.load(Ordering::Relaxed);
            let now = self
                .shared
                .base
                .elapsed()
                .as_nanos()
                .min((WATCHDOG_DISARMED - 1) as u128) as u64;
            let deadline = now
                .saturating_add(timeout)
                .min(WATCHDOG_DISARMED - 1);
            self.shared.deadline_nanos.store(deadline, Ordering::Release);
        }
    }

    /// Credit `extra` time to the current armed deadline so time spent in a
    /// blocking native call (for example synchronous fetch) is not charged
    /// against the script's JS execution budget.
    pub fn extend_deadline(&self, extra: Duration) {
        let extra = duration_to_watchdog_nanos(extra);
        if extra == 0 {
            return;
        }
        let mut current = self.shared.deadline_nanos.load(Ordering::Relaxed);
        loop {
            if current == WATCHDOG_DISARMED {
                return;
            }
            let next = current
                .saturating_add(extra)
                .min(WATCHDOG_DISARMED - 1);
            match self.shared.deadline_nanos.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    /// Disarm the task when its outermost guard ends and report whether the
    /// watchdog tripped while it was running.
    pub fn end(&self) -> Option<WatchdogTrip> {
        let current = self.shared.depth.load(Ordering::Acquire);
        if current == 0 {
            return None;
        }
        let previous = self.shared.depth.fetch_sub(1, Ordering::AcqRel);
        if previous > 1 {
            return None;
        }
        self.shared
            .deadline_nanos
            .store(WATCHDOG_DISARMED, Ordering::Release);
        match self.shared.trip.load(Ordering::Acquire) {
            TRIP_TIMEOUT => Some(WatchdogTrip::Timeout),
            TRIP_CANCELLED => Some(WatchdogTrip::Cancelled),
            _ => None,
        }
    }

    /// Arm the watchdog for the lifetime of the returned RAII guard.
    pub fn guard(&self) -> ScriptWatchdogGuard {
        self.begin();
        ScriptWatchdogGuard {
            watchdog: self.clone(),
            finished: false,
        }
    }
}

/// RAII guard returned by [`ScriptWatchdog::guard`]. Dropping it disarms the
/// deadline; call [`finish`](Self::finish) to learn whether it tripped.
pub struct ScriptWatchdogGuard {
    watchdog: ScriptWatchdog,
    finished: bool,
}

impl ScriptWatchdogGuard {
    pub fn finish(mut self) -> Option<WatchdogTrip> {
        self.finished = true;
        self.watchdog.end()
    }
}

impl Drop for ScriptWatchdogGuard {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.watchdog.end();
        }
    }
}

/// Build the QuickJS interrupt callback. QuickJS calls this periodically while
/// executing JS (and regexp/bytecode loops); returning `true` raises an
/// uncatchable `InternalError: interrupted` and returns control to Rust.
fn make_interrupt_handler(
    alive: Arc<AtomicBool>,
    shared: Arc<WatchdogShared>,
) -> InterruptHandler {
    Box::new(move || {
        if !alive.load(Ordering::Relaxed) {
            shared.trip.store(TRIP_CANCELLED, Ordering::Relaxed);
            return true;
        }
        let deadline = shared.deadline_nanos.load(Ordering::Relaxed);
        if deadline != WATCHDOG_DISARMED
            && shared.base.elapsed().as_nanos() >= deadline as u128
        {
            let _ = shared.trip.compare_exchange(
                TRIP_NONE,
                TRIP_TIMEOUT,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
            return true;
        }
        false
    })
}

/// Point-in-time QuickJS heap statistics.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JsMemoryStats {
    pub malloc_bytes: usize,
    pub malloc_limit_bytes: usize,
    pub memory_used_bytes: usize,
    pub malloc_count: usize,
    pub object_count: usize,
    pub atom_count: usize,
    pub string_count: usize,
}

/// One promise rejection event reported by QuickJS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsRejection {
    /// `true` when a previously unhandled rejection became handled.
    pub handled: bool,
    /// Extracted error information for the rejection reason.
    pub error: JsError,
}

thread_local! {
    /// Stack of erased QuickJS contexts currently executing a registered
    /// native callback on this thread. Native code (including Rust closures
    /// invoked deep inside Wasm imports) can evaluate JS against the top entry.
    static ACTIVE_CONTEXTS: RefCell<Vec<Ctx<'static>>> = RefCell::new(Vec::new());
}

struct ActiveContextGuard;

impl ActiveContextGuard {
    fn push(ctx: Ctx<'static>) -> Self {
        ACTIVE_CONTEXTS.with(|stack| stack.borrow_mut().push(ctx));
        Self
    }
}

impl Drop for ActiveContextGuard {
    fn drop(&mut self) {
        ACTIVE_CONTEXTS.with(|stack| {
            let _ = stack.borrow_mut().pop();
        });
    }
}

/// Evaluate JavaScript synchronously on the most recently active native
/// callback's QuickJS context.
///
/// Intended for Rust code running inside a registered native function (for
/// example a Wasm host-import closure) that needs to call back into JS and
/// synchronously obtain a result. Returns an error when called outside an
/// active native callback on this thread.
///
/// The context is cloned out of the thread-local stack before evaluation, so
/// nested callbacks can push/pop additional contexts without a `RefCell` borrow
/// conflict. Errors are caught/cleared for the nested evaluation and returned
/// as `JsError`; a native callback reporting that error back to JS creates a
/// fresh JS exception for the outer frame.
pub fn eval_in_active_context(code: &str) -> JsResult<JsValue> {
    eval_in_active_context_with_config(code, &EvalConfig::named("<native-callback>"))
}

/// Like [`eval_in_active_context`] but with explicit evaluation options
/// (filename, strict mode, module/top-level-await flags).
pub fn eval_in_active_context_with_config(code: &str, config: &EvalConfig) -> JsResult<JsValue> {
    let qjs = ACTIVE_CONTEXTS.with(|stack| stack.borrow().last().cloned());
    let Some(qjs) = qjs else {
        return Err(JsError::from("no active JS context"));
    };
    eval_bytes_with_config(&qjs, code.as_bytes().to_vec(), config)
}

/// Number of registered native callbacks currently active on this thread.
/// Primarily useful for diagnostics and tests.
#[cfg(test)]
pub fn active_context_depth() -> usize {
    ACTIVE_CONTEXTS.with(|stack| stack.borrow().len())
}

fn eval_options_from(config: &EvalConfig) -> EvalOptions {
    let mut opts = EvalOptions::default();
    opts.strict = config.strict;
    opts.global = config.global;
    opts.promise = config.promise;
    opts.backtrace_barrier = config.backtrace_barrier;
    opts.filename = config.filename.clone();
    opts
}

fn eval_bytes_with_config<'js>(
    qjs: &Ctx<'js>,
    bytes: Vec<u8>,
    config: &EvalConfig,
) -> JsResult<JsValue> {
    let opts = eval_options_from(config);
    match qjs
        .eval_with_options::<Value<'js>, _>(bytes, opts)
        .catch(qjs)
    {
        Ok(value) => Ok(rq_value_to_js(qjs, value)),
        Err(caught) => Err(caught_error_to_js_error(qjs, caught)),
    }
}

fn eval_bytes_with_filename(
    qjs: &Ctx<'_>,
    bytes: Vec<u8>,
    filename: &str,
) -> JsResult<JsValue> {
    let config = EvalConfig::default().with_filename(filename);
    eval_bytes_with_config(qjs, bytes, &config)
}

#[derive(Clone, Copy)]
pub struct NativeFunction {
    f: fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>,
}

impl NativeFunction {
    pub fn from_fn_ptr(
        f: fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>,
    ) -> Self {
        Self { f }
    }
}

/// Type-erased handle to a live QuickJS context.
///
/// Invariant: a `Context` is only ever constructed inside `PageEngine::with_context`
/// or as a temporary value inside a native callback, and is never allowed to
/// escape that dynamic scope. The `'static` marker lets the value-only shim API
/// avoid threading `'js` through every existing native function signature; all
/// uses through this module keep the short-lived invariant by construction.
pub struct Context {
    qjs: Ctx<'static>,
    module_host: Option<Arc<ModuleHost>>,
    watchdog: Option<ScriptWatchdog>,
}

impl Context {
    /// Shared watchdog handle for this engine (None for temporary native
    /// callback shim contexts created inside an already-armed call).
    pub fn script_watchdog(&self) -> Option<&ScriptWatchdog> {
        self.watchdog.as_ref()
    }

    /// Arm the script timeout around a JS call. Returns `None` for temporary
    /// native callback shim contexts created inside an already-armed call.
    pub fn script_guard(&self) -> Option<ScriptWatchdogGuard> {
        self.watchdog.as_ref().map(|watchdog| watchdog.guard())
    }

    pub fn eval(&mut self, src: Source) -> JsResult<JsValue> {
        eval_bytes_with_filename(&self.qjs, src.bytes, "<script>")
    }

    /// Evaluate `src` with explicit options (filename, strict mode, module
    /// mode, top-level `await` support).
    pub fn eval_with_config(&mut self, src: Source, config: &EvalConfig) -> JsResult<JsValue> {
        eval_bytes_with_config(&self.qjs, src.bytes, config)
    }

    /// Evaluate `src` with an explicit script filename for error stacks.
    pub fn eval_named(&mut self, src: Source, filename: &str) -> JsResult<JsValue> {
        self.eval_with_config(src, &EvalConfig::default().with_filename(filename))
    }

    #[cfg(test)]
    /// Convenience wrapper for evaluating UTF-8 source text.
    pub fn eval_str(&mut self, code: &str) -> JsResult<JsValue> {
        self.eval(Source::from_str(code))
    }

    /// Evaluate `source` as an ES module registered under `name` (the module
    /// URL used for import resolution and `import.meta.url`). `meta_url`
    /// overrides `import.meta.url` for inline modules whose synthetic `name`
    /// is not itself a fetchable URL. Static imports, re-exports and dynamic
    /// `import()` use the engine's module loader when installed.
    pub fn eval_module_named(
        &mut self,
        name: &str,
        source: &str,
        meta_url: Option<&str>,
    ) -> JsResult<JsValue> {
        let qjs = self.qjs.clone();
        if let Some(host) = &self.module_host {
            if host.is_loaded(name) {
                // Duplicate external module script or a module already pulled
                // in as a dependency: reuse it instead of re-evaluating.
                return Ok(JsValue::undefined());
            }
            host.begin_graph();
            if let Err(msg) = host.note_module(source.len()) {
                return Err(JsError::from(msg));
            }
        }
        let module = Module::declare(qjs.clone(), name.to_string(), source.as_bytes().to_vec())
            .catch(&qjs)
            .map_err(|caught| caught_error_to_js_error(&qjs, caught))?;
        let url = meta_url.unwrap_or(name);
        set_module_meta(&qjs, &module, url)
            .catch(&qjs)
            .map_err(|caught| caught_error_to_js_error(&qjs, caught))?;
        let (module, promise) = module
            .eval()
            .catch(&qjs)
            .map_err(|caught| caught_error_to_js_error(&qjs, caught))?;
        // Keep the evaluated module handle alive until its promise settles.
        let outcome = promise.finish::<()>().catch(&qjs);
        drop(module);
        match outcome {
            Ok(()) => {
                if let Some(host) = &self.module_host {
                    host.mark_loaded(name);
                }
                Ok(JsValue::undefined())
            }
            // Top-level await still pending (e.g. waiting on a timer). The
            // module evaluated without a synchronous error; its promise will
            // settle when pending jobs/timers run.
            Err(CaughtError::Error(rquickjs::Error::WouldBlock)) => {
                if let Some(host) = &self.module_host {
                    host.mark_loaded(name);
                }
                Ok(JsValue::undefined())
            }
            Err(caught) => Err(caught_error_to_js_error(&qjs, caught)),
        }
    }

    pub fn run_jobs(&mut self) -> JsResult<()> {
        if let Some(host) = &self.module_host {
            // Dynamic `import()` jobs may start a new module graph here; give
            // that graph a fresh time budget.
            host.begin_graph();
        }
        let qjs = &self.qjs;
        match qjs.drain_jobs() {
            Ok(()) => Ok(()),
            Err(job_err) => Err(job_error_to_js_error(qjs, job_err)),
        }
    }

    #[cfg(test)]
    /// Run QuickJS' cycle garbage collector.
    pub fn run_gc(&self) {
        self.qjs.run_gc();
    }

    #[cfg(test)]
    /// True when a pending JS exception is set on this context.
    pub fn has_exception(&self) -> bool {
        self.qjs.has_exception()
    }

    pub fn register_global_builtin_callable(
        &mut self,
        name: JsString,
        arity: usize,
        f: NativeFunction,
    ) -> JsResult<()> {
        let qjs = self.qjs.clone();
        let fptr = f.f;
        let function = Function::new(
            qjs.clone(),
            move |nctx: Ctx<'static>,
                  this: This<Value<'static>>,
                  args: Rest<Value<'static>>|
                  -> rquickjs::Result<Value<'static>> {
                let this_value = rq_value_to_js(&nctx, this.0);
                let mut arg_values = Vec::with_capacity(args.0.len());
                for arg in args.0 {
                    arg_values.push(rq_value_to_js(&nctx, arg));
                }

                // SAFETY: This temporary shim `Context` only lives for this
                // callback invocation. The native function receives a borrow
                // and cannot retain it after returning; the erased `Ctx`
                // clone is dropped before this callback exits, while the
                // QuickJS call is still active.
                let erased = unsafe { erase_ctx_lifetime(nctx.clone()) };
                let mut shim_ctx = Context {
                    qjs: erased.clone(),
                    module_host: None,
                    watchdog: None,
                };
                // Push the active context for reentrant native -> JS callbacks;
                // the guard pops on normal return as well as panic unwinding.
                let active_guard = ActiveContextGuard::push(erased);
                let result = (fptr)(&this_value, &arg_values, &mut shim_ctx);
                drop(shim_ctx);
                drop(active_guard);

                match result {
                    Ok(value) => js_value_to_rq(&nctx, value),
                    Err(err) => Err(Exception::throw_message(&nctx, &err.to_string())),
                }
            },
        )
        .map_err(rq_error_to_js_error)?
        .with_name(name.0.as_str())
        .map_err(rq_error_to_js_error)?
        .with_length(arity)
        .map_err(rq_error_to_js_error)?;

        self.qjs
            .globals()
            .set(name.0.as_str(), function)
            .map_err(rq_error_to_js_error)?;
        Ok(())
    }
}


fn module_url_origin(url: &Url) -> Option<String> {
    if !url.has_authority || url.host.is_empty() {
        return None;
    }
    let scheme = url.scheme.to_ascii_lowercase();
    if matches!(
        scheme.as_str(),
        "about" | "blob" | "data" | "file" | "javascript" | "mailto"
    ) {
        return None;
    }
    let host = url.host.to_ascii_lowercase();
    if url.is_default_port() {
        return Some(format!("{scheme}://{host}"));
    }
    match url.effective_port() {
        Some(port) => Some(format!("{scheme}://{host}:{port}")),
        None => Some(format!("{scheme}://{host}")),
    }
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u32;
    let mut seen_padding = false;
    for &byte in input.as_bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            seen_padding = true;
            continue;
        }
        if seen_padding {
            return Err("invalid base64 data URL (data after padding)".to_string());
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err("invalid base64 data URL".to_string()),
        } as u32;
        buf = (buf << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    // Reject truncated groups other than the valid 2/3-byte remainders.
    if bits >= 6 {
        return Err("truncated base64 data URL".to_string());
    }
    Ok(out)
}

fn decode_data_url_module(url: &Url) -> Result<String, String> {
    let mut raw = url.path.clone();
    if let Some(query) = &url.query {
        raw.push('?');
        raw.push_str(query);
    }
    let Some((meta, payload)) = raw.split_once(',') else {
        return Err("invalid data: module URL (missing comma)".to_string());
    };
    let is_base64 = meta
        .rsplit(';')
        .next()
        .map(|part| part.trim().eq_ignore_ascii_case("base64"))
        .unwrap_or(false);
    let bytes = if is_base64 {
        base64_decode(payload)?
    } else {
        percent_decode(payload)
    };
    String::from_utf8(bytes).map_err(|_| "data: module URL is not valid UTF-8".to_string())
}

fn cors_allows_module(page_origin: Option<&str>, response: &net::HttpResponse) -> bool {
    let Some(origin) = page_origin else {
        return true;
    };
    match response.header("access-control-allow-origin").map(str::trim) {
        Some("*") => true,
        Some(value) => value == origin,
        None => false,
    }
}

/// Fetch one module source (HTTP(S) or `data:`) using the shared page cookie
/// jar / network stack. Cross-origin HTTP(S) modules require a matching
/// `Access-Control-Allow-Origin` response header.
pub fn fetch_module_source(
    alive: &AtomicBool,
    page_url: Option<&Url>,
    name: &str,
) -> Result<String, String> {
    if !alive.load(Ordering::Relaxed) {
        return Err("module load cancelled".to_string());
    }
    let url = Url::parse(name).map_err(|e| format!("invalid module URL {name:?}: {e}"))?;
    match url.scheme.as_str() {
        "data" => {
            let code = decode_data_url_module(&url)?;
            if code.len() > MODULE_MAX_SOURCE_BYTES {
                return Err(format!(
                    "module source too large ({} bytes, limit {})",
                    code.len(),
                    MODULE_MAX_SOURCE_BYTES
                ));
            }
            Ok(code)
        }
        "http" | "https" => {
            let mut fetch_url = url.clone();
            fetch_url.fragment = None;
            let page_origin = page_url.and_then(module_url_origin);
            let module_origin = module_url_origin(&url);
            let cross_origin = match (&page_origin, &module_origin) {
                (Some(a), Some(b)) => a != b,
                _ => false,
            };
            let response = if cross_origin {
                let origin = page_origin.as_deref().unwrap_or("null");
                net::fetch_with_options(
                    &fetch_url,
                    "GET",
                    &[("Origin", origin)],
                    &[],
                    MODULE_FETCH_TIMEOUT,
                    Some(alive),
                )
            } else {
                net::fetch_cancellable(&fetch_url, MODULE_FETCH_TIMEOUT, alive)
            }
            .map_err(|e| format!("failed to fetch module {}: {e}", fetch_url))?;
            if !(200..300).contains(&response.status) {
                return Err(format!(
                    "failed to fetch module {}: HTTP {}",
                    fetch_url, response.status
                ));
            }
            if cross_origin && !cors_allows_module(page_origin.as_deref(), &response) {
                return Err(format!(
                    "CORS blocked module {} (missing Access-Control-Allow-Origin for {})",
                    fetch_url,
                    page_origin.as_deref().unwrap_or("null")
                ));
            }
            let (code, _) = response.decoded_body();
            if code.len() > MODULE_MAX_SOURCE_BYTES {
                return Err(format!(
                    "module source too large ({} bytes, limit {})",
                    code.len(),
                    MODULE_MAX_SOURCE_BYTES
                ));
            }
            Ok(code)
        }
        other => Err(format!(
            "unsupported module URL scheme {other:?} for {name}"
        )),
    }
}

struct ModuleLoadState {
    loaded: usize,
    bytes: usize,
    deadline: Instant,
    /// Modules already declared/evaluated in this page (for root script
    /// deduplication; QuickJS also caches dependencies internally).
    loaded_names: HashSet<String>,
}

struct ModuleHost {
    alive: Arc<AtomicBool>,
    // Module origin checks use the document URL. Relative imports in inline
    // modules resolve against the document's (possibly different) base URL.
    page_url: Option<Url>,
    base_url: Option<Url>,
    state: Mutex<ModuleLoadState>,
}

impl ModuleHost {
    fn new(alive: Arc<AtomicBool>, page_url: Option<Url>, base_url: Option<Url>) -> Self {
        Self {
            alive,
            page_url,
            base_url,
            state: Mutex::new(ModuleLoadState {
                loaded: 0,
                bytes: 0,
                deadline: Instant::now() + MODULE_GRAPH_TIMEOUT,
                loaded_names: HashSet::new(),
            }),
        }
    }

    fn begin_graph(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.deadline = Instant::now() + MODULE_GRAPH_TIMEOUT;
        }
    }

    fn check_deadline(&self) -> Result<(), String> {
        if let Ok(state) = self.state.lock() {
            if Instant::now() > state.deadline {
                return Err(format!(
                    "module graph load timed out after {}s",
                    MODULE_GRAPH_TIMEOUT.as_secs()
                ));
            }
        }
        Ok(())
    }

    fn note_module(&self, bytes: usize) -> Result<(), String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "module loader state unavailable".to_string())?;
        if Instant::now() > state.deadline {
            return Err(format!(
                "module graph load timed out after {}s",
                MODULE_GRAPH_TIMEOUT.as_secs()
            ));
        }
        if state.loaded >= MODULE_MAX_MODULES {
            return Err(format!(
                "module limit exceeded ({} modules per page)",
                MODULE_MAX_MODULES
            ));
        }
        if bytes > MODULE_MAX_SOURCE_BYTES {
            return Err(format!(
                "module source too large ({bytes} bytes, limit {MODULE_MAX_SOURCE_BYTES})"
            ));
        }
        if state.bytes.saturating_add(bytes) > MODULE_MAX_TOTAL_BYTES {
            return Err(format!(
                "total module source size limit exceeded ({MODULE_MAX_TOTAL_BYTES} bytes per page)"
            ));
        }
        state.loaded += 1;
        state.bytes = state.bytes.saturating_add(bytes);
        Ok(())
    }

    fn fetch_source(&self, name: &str) -> Result<String, String> {
        self.check_deadline()?;
        fetch_module_source(self.alive.as_ref(), self.page_url.as_ref(), name)
    }

    fn is_loaded(&self, name: &str) -> bool {
        self.state
            .lock()
            .map(|state| state.loaded_names.contains(name))
            .unwrap_or(false)
    }

    fn mark_loaded(&self, name: &str) {
        if let Ok(mut state) = self.state.lock() {
            state.loaded_names.insert(name.to_string());
        }
    }
}

fn resolve_specifier_against_url(base_url: &Url, specifier: &str) -> Result<String, String> {
    let spec = specifier.trim();
    let parsed_absolute = Url::parse(spec);
    let absolute = parsed_absolute.is_ok() && !spec.starts_with("//");
    let relative_like = spec.is_empty()
        || spec == "."
        || spec == ".."
        || spec.starts_with("./")
        || spec.starts_with("../")
        || spec.starts_with('/')
        || spec.starts_with('?')
        || spec.starts_with('#');
    if !absolute && !relative_like {
        return Err(format!(
            "cannot resolve bare module specifier {specifier:?} (import maps are not supported)"
        ));
    }
    let base_hierarchical = base_url.has_authority || base_url.scheme == "file";
    if !absolute && !base_hierarchical {
        return Err(format!(
            "cannot resolve module specifier {specifier:?} against opaque module URL {}",
            base_url
        ));
    }
    let resolved = base_url
        .join(spec)
        .map_err(|e| format!("invalid module specifier {specifier:?}: {e}"))?;
    Ok(resolved.to_string())
}

fn module_base_url(host: &ModuleHost, base: &str) -> Result<Url, String> {
    if base.starts_with(MODULE_INLINE_PREFIX) || base == "<script>" || base.is_empty() {
        return host.base_url.clone().ok_or_else(|| {
            "no page URL available to resolve relative module specifier".to_string()
        });
    }
    match Url::parse(base) {
        Ok(url) => Ok(url),
        Err(_) => host.base_url.clone().ok_or_else(|| {
            "no page URL available to resolve relative module specifier".to_string()
        }),
    }
}

fn resolve_module_specifier(
    host: &ModuleHost,
    base: &str,
    specifier: &str,
) -> Result<String, String> {
    let spec = specifier.trim();
    // Absolute URLs (including data: modules) do not need a page/module base.
    if !spec.starts_with("//") {
        if let Ok(url) = Url::parse(spec) {
            return Ok(url.to_string());
        }
    }
    let base_url = module_base_url(host, base)?;
    resolve_specifier_against_url(&base_url, spec)
}

fn set_module_meta<'js>(
    ctx: &Ctx<'js>,
    module: &Module<'js>,
    meta_url: &str,
) -> rquickjs::Result<()> {
    let meta = module.meta()?;
    meta.set("url", meta_url.to_string())?;
    let base = meta_url.to_string();
    let resolve_fn = Function::new(
        ctx.clone(),
        move |rctx: Ctx<'js>, specifier: Coerced<String>| -> rquickjs::Result<String> {
            let base_url = Url::parse(&base)
                .map_err(|_| Exception::throw_type(&rctx, "module URL is not a valid URL"))?;
            resolve_specifier_against_url(&base_url, &specifier.0)
                .map_err(|msg| Exception::throw_type(&rctx, &msg))
        },
    )?;
    meta.set("resolve", resolve_fn)?;
    Ok(())
}

struct PageModuleResolver {
    host: Arc<ModuleHost>,
}

impl Resolver for PageModuleResolver {
    fn resolve<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        resolve_module_specifier(&self.host, base, name)
            .map_err(|msg| Exception::throw_type(ctx, &msg))
    }
}

struct PageModuleLoader {
    host: Arc<ModuleHost>,
}

impl Loader for PageModuleLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js>> {
        let source = self
            .host
            .fetch_source(name)
            .map_err(|msg| Exception::throw_message(ctx, &msg))?;
        self.host
            .note_module(source.len())
            .map_err(|msg| Exception::throw_message(ctx, &msg))?;
        let module = Module::declare(ctx.clone(), name.to_string(), source)?;
        self.host.mark_loaded(name);
        set_module_meta(ctx, &module, name)?;
        Ok(module)
    }
}

pub struct PageEngine {
    // Drop order matters: QuickJS aborts if a runtime is freed while
    // contexts created from it are still alive, so context must drop first.
    context: rquickjs::Context,
    runtime: rquickjs::Runtime,
    config: RuntimeConfig,
    #[allow(dead_code)] // read by the test-only rejection inspection API
    rejections: Arc<Mutex<Vec<JsRejection>>>,
    module_host: Option<Arc<ModuleHost>>,
    watchdog: ScriptWatchdog,
}

impl PageEngine {
    #[cfg(test)]
    pub fn new() -> JsResult<Self> {
        Self::with_config(RuntimeConfig::default())
    }

    /// Create a page engine with explicit QuickJS heap/stack/GC limits.
    pub fn with_config(config: RuntimeConfig) -> JsResult<Self> {
        let runtime = Runtime::new().map_err(rq_error_to_js_error)?;
        runtime.set_memory_limit(config.memory_limit_bytes);
        runtime.set_max_stack_size(config.max_stack_size);
        runtime.set_gc_threshold(config.gc_threshold_bytes);
        let watchdog = ScriptWatchdog::new(config.script_timeout);
        runtime.set_interrupt_handler(Some(make_interrupt_handler(
            Arc::new(AtomicBool::new(true)),
            watchdog.shared(),
        )));
        let rejections = Arc::new(Mutex::new(Vec::new()));
        {
            let rejections = Arc::clone(&rejections);
            runtime.set_host_promise_rejection_tracker(Some(Box::new(
                move |ctx, _promise, reason, is_handled| {
                    let error = js_error_from_value(&ctx, reason, "Unhandled promise rejection: ");
                    if let Ok(mut events) = rejections.lock() {
                        if events.len() < MAX_REJECTION_EVENTS {
                            events.push(JsRejection {
                                handled: is_handled,
                                error,
                            });
                        }
                    }
                },
            )));
        }
        let context = rquickjs::Context::full(&runtime).map_err(rq_error_to_js_error)?;
        Ok(Self {
            context,
            runtime,
            config,
            rejections,
            module_host: None,
            watchdog,
        })
    }

    /// Install the page/tab cancellation flag polled by the QuickJS interrupt
    /// handler. Must not be called from inside [`with_context`](Self::with_context)
    /// (the runtime lock is already held there).
    pub fn set_watchdog(&mut self, alive: Arc<AtomicBool>) {
        self.runtime
            .set_interrupt_handler(Some(make_interrupt_handler(alive, self.watchdog.shared())));
    }

    /// Change the script timeout used by future armed tasks.
    #[allow(dead_code)]
    pub fn set_script_timeout(&mut self, timeout: Duration) {
        self.config.script_timeout = timeout;
        self.watchdog.set_timeout(timeout);
    }

    /// Configured per-task script timeout.
    #[allow(dead_code)]
    pub fn script_timeout(&self) -> Duration {
        self.config.script_timeout
    }

    /// Arm the script deadline for the current top-level task.
    #[allow(dead_code)]
    pub fn begin_script(&self) {
        self.watchdog.begin();
    }

    /// Disarm the current task and report whether/why the watchdog tripped.
    #[allow(dead_code)]
    pub fn end_script(&self) -> Option<WatchdogTrip> {
        self.watchdog.end()
    }

    /// Arm the script deadline for the lifetime of the returned RAII guard.
    #[allow(dead_code)]
    pub fn script_guard(&self) -> ScriptWatchdogGuard {
        self.watchdog.guard()
    }

    /// Install the page ES module loader/resolver. Module fetches share the
    /// page URL (for relative resolution, CORS origin and cookie jar) and the
    /// `alive` cancellation flag.
    pub fn set_page_module_loader(
        &mut self,
        alive: Arc<AtomicBool>,
        page_url: Option<Url>,
        base_url: Option<Url>,
    ) {
        let host = Arc::new(ModuleHost::new(alive, page_url, base_url));
        self.runtime.set_loader(
            PageModuleResolver {
                host: Arc::clone(&host),
            },
            PageModuleLoader {
                host: Arc::clone(&host),
            },
        );
        self.module_host = Some(host);
    }

    #[cfg(test)]
    pub fn config(&self) -> RuntimeConfig {
        self.config
    }

    #[cfg(test)]
    /// Point-in-time QuickJS heap statistics.
    ///
    /// Must not be called from inside [`with_context`](Self::with_context);
    /// QuickJS' runtime lock is already held there.
    pub fn memory_usage(&self) -> JsMemoryStats {
        let usage = self.runtime.memory_usage();
        let cvt = |v: i64| usize::try_from(v.max(0)).unwrap_or(usize::MAX);
        JsMemoryStats {
            malloc_bytes: cvt(usage.malloc_size),
            malloc_limit_bytes: cvt(usage.malloc_limit),
            memory_used_bytes: cvt(usage.memory_used_size),
            malloc_count: cvt(usage.malloc_count),
            object_count: cvt(usage.obj_count),
            atom_count: cvt(usage.atom_count),
            string_count: cvt(usage.str_count),
        }
    }

    #[cfg(test)]
    pub fn allocated_bytes(&self) -> usize {
        self.memory_usage().malloc_bytes
    }

    #[cfg(test)]
    /// Run QuickJS' cycle collector. Must be called outside `with_context`
    /// (use [`Context::run_gc`] inside a context closure).
    pub fn run_gc(&self) {
        self.runtime.run_gc();
    }

    #[cfg(test)]
    /// True when microtasks/promise jobs are waiting to be drained.
    ///
    /// Must not be called from inside [`with_context`](Self::with_context) on
    /// the same engine (QuickJS' runtime lock is already held there); use
    /// [`Context::run_jobs`] inside the closure.
    pub fn has_pending_jobs(&self) -> bool {
        self.runtime.is_job_pending()
    }

    #[cfg(test)]
    /// Run pending jobs on this engine's context.
    pub fn run_jobs(&self) -> JsResult<()> {
        self.with_context(|ctx| ctx.run_jobs())
    }

    #[cfg(test)]
    /// Number of recorded promise rejection events without clearing them.
    pub fn rejection_count(&self) -> usize {
        self.rejections.lock().map(|v| v.len()).unwrap_or(0)
    }

    #[cfg(test)]
    /// Take all recorded promise rejection events (bounded FIFO events).
    pub fn take_rejections(&self) -> Vec<JsRejection> {
        self.rejections
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default()
    }

    pub fn with_context<R>(&self, f: impl FnOnce(&mut Context) -> R) -> R {
        self.context.with(|qctx| {
            // SAFETY: `ctx` (and its erased `Ctx`) is confined to this
            // `with_context` call. `f` receives only `&mut Context`; it cannot
            // move the context out, and the temporary drops before the
            // surrounding `rquickjs::Context::with` returns.
            let static_ctx = unsafe { erase_ctx_lifetime(qctx) };
            let mut ctx = Context {
                qjs: static_ctx,
                module_host: self.module_host.clone(),
                watchdog: Some(self.watchdog.clone()),
            };
            f(&mut ctx)
        })
    }
}

/// Erase the `'js` borrow lifetime on a `Ctx`.
///
/// # Safety
/// The returned `Ctx` must not outlive the `Context::with` / native-call scope
/// that produced the input `Ctx`. Callers in this module keep it in a local
/// shim `Context` that drops before that scope ends and never expose it outside.
unsafe fn erase_ctx_lifetime<'js>(ctx: Ctx<'js>) -> Ctx<'static> {
    unsafe { std::mem::transmute::<Ctx<'js>, Ctx<'static>>(ctx) }
}

fn rq_value_to_js<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> JsValue {
    if value.is_undefined() {
        return JsValue::Undefined;
    }
    if value.is_null() {
        return JsValue::Null;
    }
    if let Some(b) = value.as_bool() {
        return JsValue::Bool(b);
    }
    if let Some(n) = value.as_number() {
        return JsValue::Number(n);
    }
    if let Some(s) = value.as_string() {
        return JsValue::String(s.to_string_lossy().unwrap_or_default());
    }
    if let Some(bytes) = bytes_from_rq_value(ctx, &value) {
        return JsValue::Bytes(bytes);
    }
    // BigInt has no separate `JsValue` variant: the native bridge receives
    // its exact decimal string (`String(123n) === "123"`), which also avoids
    // precision loss for values outside the f64 integer range.
    if value.is_big_int() {
        return match value.get::<Coerced<std::string::String>>() {
            Ok(s) => JsValue::String(s.0),
            Err(_) => {
                let _ = ctx.catch();
                JsValue::Undefined
            }
        };
    }
    // Symbols cannot be implicitly converted to strings (JS ToString throws).
    // Bridge values are value-only, so symbols become `undefined` without
    // leaving a pending exception behind.
    if value.is_symbol() {
        return JsValue::Undefined;
    }
    // Other objects/arrays/functions: approximate with JS ToString for bridge
    // arguments. If coercion throws (for example a throwing `toString` or a
    // null-prototype object), clear the pending exception and fall back to
    // `undefined` so bridge callbacks keep running.
    match value.get::<Coerced<std::string::String>>() {
        Ok(s) => JsValue::String(s.0),
        Err(_) => {
            let _ = ctx.catch();
            JsValue::Undefined
        }
    }
}

/// Copy out the bytes of an ArrayBuffer, any typed-array view (including
/// offset/length subarray views), or a DataView. The returned `Vec<u8>` is an
/// owned copy, so JS may mutate/detach the original buffer immediately after.
/// Multi-byte typed arrays copy their raw backing bytes in native endianness.
fn bytes_from_rq_value<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Option<Vec<u8>> {
    let obj = value.as_object()?;

    // Check the class directly before calling `as_array_buffer()`:
    // rquickjs 0.15's `Object::as_array_buffer()` calls `JS_GetArrayBuffer`
    // unconditionally, which throws "ArrayBuffer object expected" (setting a
    // pending QuickJS exception) for every other object.
    if unsafe { rquickjs::qjs::JS_IsArrayBuffer(value.as_raw()) } {
        if let Some(buffer) = obj.as_array_buffer() {
            let bytes = unsafe { buffer.as_bytes() }.unwrap_or(&[]).to_vec();
            return Some(bytes);
        }
        // Detached ArrayBuffers have no backing bytes; report empty bytes
        // instead of falling through to ToString.
        return Some(Vec::new());
    }

    macro_rules! try_typed_array {
        ($ty:ty) => {
            if let Some(array) = obj.as_typed_array::<$ty>() {
                let bytes = unsafe { array.as_bytes() }.unwrap_or(&[]).to_vec();
                return Some(bytes);
            }
        };
    }
    try_typed_array!(i8);
    try_typed_array!(u8);
    try_typed_array!(i16);
    try_typed_array!(u16);
    try_typed_array!(i32);
    try_typed_array!(u32);
    try_typed_array!(i64);
    try_typed_array!(u64);
    try_typed_array!(f32);
    try_typed_array!(f64);
    try_typed_array!(U8Clamped);

    // `JS_IsDataView` is FFI; it only inspects the already-owned value tags.
    if unsafe { rquickjs::qjs::JS_IsDataView(value.as_raw()) } {
        let buffer_value: Value<'js> = match obj.get("buffer") {
            Ok(v) => v,
            Err(_) => {
                let _ = ctx.catch();
                return Some(Vec::new());
            }
        };
        let offset: usize = match obj.get("byteOffset") {
            Ok(v) => v,
            Err(_) => {
                let _ = ctx.catch();
                return Some(Vec::new());
            }
        };
        let length: usize = match obj.get("byteLength") {
            Ok(v) => v,
            Err(_) => {
                let _ = ctx.catch();
                return Some(Vec::new());
            }
        };
        let Some(buffer_obj) = buffer_value.as_object() else {
            // Detached DataViews may expose a null buffer.
            return Some(Vec::new());
        };
        let Some(buffer) = buffer_obj.as_array_buffer() else {
            return Some(Vec::new());
        };
        let bytes = unsafe { buffer.as_bytes() }.unwrap_or(&[]);
        let start = offset.min(bytes.len());
        let end = start.saturating_add(length).min(bytes.len());
        return Some(bytes[start..end].to_vec());
    }

    None
}

fn js_value_to_rq<'js>(ctx: &Ctx<'js>, value: JsValue) -> rquickjs::Result<Value<'js>> {
    Ok(match value {
        JsValue::Undefined => Value::new_undefined(ctx.clone()),
        JsValue::Null => Value::new_null(ctx.clone()),
        JsValue::Bool(b) => Value::new_bool(ctx.clone(), b),
        JsValue::Number(n) => Value::new_number(ctx.clone(), n),
        JsValue::String(s) => rquickjs::String::from_str(ctx.clone(), &s)?.into_value(),
        // Transfer ownership of the Vec into QuickJS without an intermediate
        // copy (`ArrayBuffer::new` uses a QuickJS-backed reallocator).
        JsValue::Bytes(bytes) => ArrayBuffer::new(ctx.clone(), bytes)?.into_value(),
    })
}

/// Read a string-coercible own/prototype property without letting a throwing
/// getter leave a pending exception behind.
fn read_object_prop_string<'js>(
    ctx: &Ctx<'js>,
    obj: &Object<'js>,
    key: &str,
) -> Option<String> {
    match obj.get::<_, Option<Coerced<std::string::String>>>(key) {
        Ok(value) => value.map(|v| v.0),
        Err(_) => {
            let _ = ctx.catch();
            None
        }
    }
}

fn exception_fields<'js>(
    ctx: &Ctx<'js>,
    ex: &Exception<'js>,
) -> (Option<String>, Option<String>, Option<String>) {
    let obj = ex.as_object();
    (
        read_object_prop_string(ctx, obj, "name"),
        read_object_prop_string(ctx, obj, "message"),
        read_object_prop_string(ctx, obj, "stack"),
    )
}

/// Format an exception the way `rquickjs::Exception`'s `Display` does
/// (`"Error: <message>"` plus a newline and stack when available).
fn format_exception_fields(
    _name: &Option<String>,
    detail: &Option<String>,
    stack: &Option<String>,
) -> String {
    let mut out = String::from("Error:");
    if let Some(message) = detail {
        out.push(' ');
        out.push_str(message);
    }
    if let Some(stack) = stack {
        out.push('\n');
        out.push_str(stack);
    }
    out
}

fn js_error_from_exception<'js>(ctx: &Ctx<'js>, ex: &Exception<'js>) -> JsError {
    let (name, detail, stack) = exception_fields(ctx, ex);
    let display = format_exception_fields(&name, &detail, &stack);
    JsError::with_details(display, name, detail, stack)
}

/// Convert an arbitrary thrown JS value / job reason into a [`JsError`],
/// extracting `name`/`message`/`stack` for Error objects and clearing any
/// exception thrown by a hostile `toString` coercion.
fn js_error_from_value<'js>(ctx: &Ctx<'js>, value: Value<'js>, prefix: &str) -> JsError {
    if let Some(obj) = value.as_object() {
        if let Some(ex) = Exception::from_object(obj.clone()) {
            let (name, detail, stack) = exception_fields(ctx, &ex);
            let display = format_exception_fields(&name, &detail, &stack);
            return JsError::with_details(
                format!("{prefix}{display}"),
                name,
                detail,
                stack,
            );
        }
    }
    // Plain object with error-like properties (thrown `{name,message,stack}`
    // literal). Read the properties before ToString, which may invoke a
    // throwing or side-effecting `toString`.
    let object_fields = value.as_object().map(|obj| {
        (
            read_object_prop_string(ctx, obj, "name"),
            read_object_prop_string(ctx, obj, "message"),
            read_object_prop_string(ctx, obj, "stack"),
        )
    });
    if let Some((name, detail, stack)) = object_fields.clone() {
        if name.is_some() || detail.is_some() {
            let mut display = String::new();
            if let Some(name) = &name {
                display.push_str(name);
                if detail.is_some() {
                    display.push_str(": ");
                }
            }
            if let Some(detail) = &detail {
                display.push_str(detail);
            }
            if let Some(stack) = &stack {
                display.push('\n');
                display.push_str(stack);
            }
            return JsError::with_details(
                format!("{prefix}{display}"),
                name,
                detail,
                stack,
            );
        }
    }
    match value.get::<Coerced<std::string::String>>() {
        Ok(s) => {
            let (name, detail, stack) = object_fields.unwrap_or_else(|| (None, None, None));
            JsError::with_details(
                format!("{prefix}{}", s.0),
                name,
                detail.or(Some(s.0)),
                stack,
            )
        }
        Err(_) => {
            let _ = ctx.catch();
            if let Some((name, detail, stack)) = object_fields {
                let rendered = detail
                    .as_deref()
                    .or(name.as_deref())
                    .unwrap_or("unprintable value");
                return JsError::with_details(
                    format!("{prefix}{rendered}"),
                    name,
                    detail,
                    stack,
                );
            }
            JsError::new(format!("{prefix}(unprintable value)"))
        }
    }
}

fn caught_error_to_js_error<'js>(ctx: &Ctx<'js>, caught: CaughtError<'js>) -> JsError {
    match caught {
        CaughtError::Exception(ex) => js_error_from_exception(ctx, &ex),
        CaughtError::Value(value) => {
            js_error_from_value(ctx, value, "Uncaught JS exception: ")
        }
        CaughtError::Error(err) => JsError::new(format!("JS engine error: {err}")),
    }
}

fn job_error_to_js_error<'js>(ctx: &Ctx<'js>, job_err: JobError) -> JsError {
    match job_err.into_value(ctx) {
        Ok(value) => js_error_from_value(ctx, value, "Unhandled job exception: "),
        Err(err) => JsError::new(format!("Job exception unavailable: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn native_add(
        _this: &JsValue,
        args: &[JsValue],
        ctx: &mut Context,
    ) -> JsResult<JsValue> {
        let a = match args.first() {
            Some(v) => v.to_number(ctx)?,
            None => 0.0,
        };
        let b = match args.get(1) {
            Some(v) => v.to_number(ctx)?,
            None => 0.0,
        };
        Ok(JsValue::from(a + b))
    }

    fn native_join(
        _this: &JsValue,
        args: &[JsValue],
        ctx: &mut Context,
    ) -> JsResult<JsValue> {
        let mut out = String::new();
        for arg in args {
            out.push_str(&arg.to_string(ctx)?.0);
        }
        Ok(JsValue::from(out))
    }

    fn native_this_string(
        this: &JsValue,
        _args: &[JsValue],
        ctx: &mut Context,
    ) -> JsResult<JsValue> {
        Ok(JsValue::from(this.to_string(ctx)?.0))
    }

    fn native_return_null(
        _this: &JsValue,
        _args: &[JsValue],
        _ctx: &mut Context,
    ) -> JsResult<JsValue> {
        Ok(JsValue::null())
    }

    fn native_return_undefined(
        _this: &JsValue,
        _args: &[JsValue],
        _ctx: &mut Context,
    ) -> JsResult<JsValue> {
        Ok(JsValue::undefined())
    }

    fn native_fail(
        _this: &JsValue,
        _args: &[JsValue],
        _ctx: &mut Context,
    ) -> JsResult<JsValue> {
        Err(JsError::from("native boom"))
    }

    fn native_bytes_len(
        _this: &JsValue,
        args: &[JsValue],
        _ctx: &mut Context,
    ) -> JsResult<JsValue> {
        match args.first() {
            Some(JsValue::Bytes(bytes)) => Ok(JsValue::from(bytes.len() as f64)),
            _ => Err(JsError::from("expected binary bytes")),
        }
    }

    fn native_bytes_sum(
        _this: &JsValue,
        args: &[JsValue],
        _ctx: &mut Context,
    ) -> JsResult<JsValue> {
        match args.first() {
            Some(JsValue::Bytes(bytes)) => {
                Ok(JsValue::from(bytes.iter().map(|b| *b as f64).sum::<f64>()))
            }
            _ => Err(JsError::from("expected binary bytes")),
        }
    }

    fn native_echo_bytes(
        _this: &JsValue,
        args: &[JsValue],
        _ctx: &mut Context,
    ) -> JsResult<JsValue> {
        match args.first() {
            Some(JsValue::Bytes(bytes)) => Ok(JsValue::Bytes(bytes.clone())),
            _ => Err(JsError::from("expected binary bytes")),
        }
    }

    fn native_make_bytes(
        _this: &JsValue,
        _args: &[JsValue],
        _ctx: &mut Context,
    ) -> JsResult<JsValue> {
        Ok(JsValue::Bytes(vec![9, 8, 7, 6]))
    }

    fn native_empty_bytes(
        _this: &JsValue,
        _args: &[JsValue],
        _ctx: &mut Context,
    ) -> JsResult<JsValue> {
        Ok(JsValue::Bytes(Vec::new()))
    }

    fn native_eval_add(
        _this: &JsValue,
        _args: &[JsValue],
        _ctx: &mut Context,
    ) -> JsResult<JsValue> {
        eval_in_active_context("1 + 2")
    }

    fn native_eval_mutate(
        _this: &JsValue,
        _args: &[JsValue],
        _ctx: &mut Context,
    ) -> JsResult<JsValue> {
        eval_in_active_context("globalThis.cbMutated = 41; cbMutated + 1")
    }

    fn native_depth_probe(
        _this: &JsValue,
        _args: &[JsValue],
        _ctx: &mut Context,
    ) -> JsResult<JsValue> {
        Ok(JsValue::from(active_context_depth() as f64))
    }

    fn native_outer_nested(
        _this: &JsValue,
        _args: &[JsValue],
        _ctx: &mut Context,
    ) -> JsResult<JsValue> {
        eval_in_active_context("__innerNested()")
    }

    fn native_inner_nested(
        _this: &JsValue,
        _args: &[JsValue],
        _ctx: &mut Context,
    ) -> JsResult<JsValue> {
        eval_in_active_context("__depthProbe() + 10")
    }

    fn native_call_bad(
        _this: &JsValue,
        _args: &[JsValue],
        _ctx: &mut Context,
    ) -> JsResult<JsValue> {
        let err = eval_in_active_context("throw new Error('callback boom')").unwrap_err();
        Err(err)
    }

    fn native_recover_bad(
        _this: &JsValue,
        _args: &[JsValue],
        _ctx: &mut Context,
    ) -> JsResult<JsValue> {
        // Swallow a failing nested callback evaluation; the exception must be
        // cleared so another nested eval in the same native callback works.
        let _ = eval_in_active_context("throw 'ignored'");
        eval_in_active_context("6 * 7")
    }

    #[allow(dead_code)]
    fn eval_str(engine: &PageEngine, code: &str) -> JsResult<JsValue> {
        engine.with_context(|ctx| ctx.eval(Source::from_bytes(code.as_bytes())))
    }

    #[test]
    fn value_conversions_and_js_like_string_number_formatting() {
        let engine = PageEngine::new().expect("engine");
        engine.with_context(|ctx| {
            assert_eq!(JsValue::undefined().to_string(ctx).unwrap().0, "undefined");
            assert_eq!(JsValue::null().to_string(ctx).unwrap().0, "null");
            assert_eq!(JsValue::Bool(true).to_string(ctx).unwrap().0, "true");
            assert_eq!(JsValue::Bool(false).to_string(ctx).unwrap().0, "false");
            assert_eq!(JsValue::Number(42.0).to_string(ctx).unwrap().0, "42");
            assert_eq!(JsValue::Number(-0.0).to_string(ctx).unwrap().0, "0");
            assert_eq!(JsValue::Number(1.5).to_string(ctx).unwrap().0, "1.5");
            assert_eq!(JsValue::Number(f64::NAN).to_string(ctx).unwrap().0, "NaN");
            assert_eq!(
                JsValue::Number(f64::INFINITY).to_string(ctx).unwrap().0,
                "Infinity"
            );
            assert_eq!(
                JsValue::from("hello").to_string(ctx).unwrap().0,
                "hello"
            );
            assert_eq!(
                JsValue::Bytes(vec![1, 2, 3]).to_string(ctx).unwrap().0,
                "[bytes 3]"
            );
            assert!(JsValue::Bytes(vec![1]).to_number(ctx).is_err());
            assert!(!JsValue::Bytes(vec![]).is_null_or_undefined());
            assert_eq!(
                JsValue::from(vec![4u8, 5]),
                JsValue::Bytes(vec![4, 5])
            );
            assert_eq!(
                JsString::from("x").to_std_string_lossy(),
                "x".to_owned()
            );

            assert_eq!(JsValue::from(3.0).to_number(ctx).unwrap(), 3.0);
            assert_eq!(JsValue::Bool(true).to_number(ctx).unwrap(), 1.0);
            assert_eq!(JsValue::Bool(false).to_number(ctx).unwrap(), 0.0);
            assert_eq!(JsValue::Null.to_number(ctx).unwrap(), 0.0);
            assert!(JsValue::Undefined.to_number(ctx).unwrap().is_nan());
            assert_eq!(JsValue::from("").to_number(ctx).unwrap(), 0.0);
            assert_eq!(JsValue::from("  42.5 ").to_number(ctx).unwrap(), 42.5);
            assert_eq!(JsValue::from("0x10").to_number(ctx).unwrap(), 16.0);
            assert_eq!(JsValue::from("0b101").to_number(ctx).unwrap(), 5.0);
            assert_eq!(JsValue::from("0o17").to_number(ctx).unwrap(), 15.0);
            assert!(JsValue::from("nope").to_number(ctx).unwrap().is_nan());

            assert!(JsValue::Undefined.is_null_or_undefined());
            assert!(JsValue::Null.is_null_or_undefined());
            assert!(!JsValue::Bool(false).is_null_or_undefined());
            assert_eq!(JsValue::from(1usize), JsValue::Number(1.0));
            assert_eq!(JsValue::from(2i32), JsValue::Number(2.0));
            assert_eq!(JsValue::from(3u32), JsValue::Number(3.0));
            assert_eq!(JsValue::from(4f32), JsValue::Number(4.0));
            assert_eq!(JsValue::from(JsString::from("v")), JsValue::String("v".into()));
        });
    }

    #[test]
    fn eval_arithmetic_string_globals_persist_and_sloppy_assignment() {
        let engine = PageEngine::new().expect("engine");
        engine.with_context(|ctx| {
            let v = ctx.eval(Source::from_bytes(b"1 + 2 * 3")).unwrap();
            assert_eq!(v, JsValue::Number(7.0));

            let v = ctx.eval(Source::from_bytes(b"'hi' + '!'")).unwrap();
            assert_eq!(v, JsValue::String("hi!".into()));

            let v = ctx.eval(Source::from_bytes(b"undefined")).unwrap();
            assert_eq!(v, JsValue::Undefined);
            let v = ctx.eval(Source::from_bytes(b"null")).unwrap();
            assert_eq!(v, JsValue::Null);
            let v = ctx.eval(Source::from_bytes(b"true")).unwrap();
            assert_eq!(v, JsValue::Bool(true));

            ctx.eval(Source::from_bytes(b"var x = 10; globalThis.y = 32;"))
                .unwrap();
            assert_eq!(
                ctx.eval(Source::from_bytes(b"x + y")).unwrap(),
                JsValue::Number(42.0)
            );

            // strict=false: classic script sloppy assignment to an undeclared name.
            let v = ctx
                .eval(Source::from_bytes(b"sloppyGlobal = 5; sloppyGlobal"))
                .unwrap();
            assert_eq!(v, JsValue::Number(5.0));
            assert_eq!(
                ctx.eval(Source::from_bytes(b"globalThis.sloppyGlobal"))
                    .unwrap(),
                JsValue::Number(5.0)
            );

            // Multiple evaluations share the same global context.
            ctx.eval(Source::from_bytes(b"globalThis.counter = 1;"))
                .unwrap();
            ctx.eval(Source::from_bytes(b"counter += 1;")).unwrap();
            assert_eq!(
                ctx.eval(Source::from_bytes(b"counter")).unwrap(),
                JsValue::Number(2.0)
            );
            ctx.run_jobs().unwrap();
        });
    }

    #[test]
    fn registered_native_functions_convert_args_results_this_and_errors() {
        let engine = PageEngine::new().expect("engine");
        engine.with_context(|ctx| {
            ctx.register_global_builtin_callable(
                JsString::from("__add"),
                2,
                NativeFunction::from_fn_ptr(native_add),
            )
            .unwrap();
            ctx.register_global_builtin_callable(
                JsString::from("__join"),
                2,
                NativeFunction::from_fn_ptr(native_join),
            )
            .unwrap();
            ctx.register_global_builtin_callable(
                JsString::from("__thisString"),
                0,
                NativeFunction::from_fn_ptr(native_this_string),
            )
            .unwrap();
            ctx.register_global_builtin_callable(
                JsString::from("__retNull"),
                0,
                NativeFunction::from_fn_ptr(native_return_null),
            )
            .unwrap();
            ctx.register_global_builtin_callable(
                JsString::from("__retUndef"),
                0,
                NativeFunction::from_fn_ptr(native_return_undefined),
            )
            .unwrap();
            ctx.register_global_builtin_callable(
                JsString::from("__fail"),
                0,
                NativeFunction::from_fn_ptr(native_fail),
            )
            .unwrap();

            assert_eq!(
                ctx.eval(Source::from_bytes(b"__add(2.5, 4)"))
                    .unwrap(),
                JsValue::Number(6.5)
            );
            assert_eq!(
                ctx.eval(Source::from_bytes(b"__join('a', 5)"))
                    .unwrap(),
                JsValue::String("a5".into())
            );
            assert_eq!(
                ctx.eval(Source::from_bytes(b"__join(true, null)"))
                    .unwrap(),
                JsValue::String("truenull".into())
            );
            assert_eq!(
                ctx.eval(Source::from_bytes(b"__thisString.call(12.5)"))
                    .unwrap(),
                JsValue::String("12.5".into())
            );
            assert_eq!(
                ctx.eval(Source::from_bytes(b"__retNull()")).unwrap(),
                JsValue::Null
            );
            assert_eq!(
                ctx.eval(Source::from_bytes(b"__retUndef()")).unwrap(),
                JsValue::Undefined
            );
            assert_eq!(
                ctx.eval(Source::from_bytes(b"__add.length")).unwrap(),
                JsValue::Number(2.0)
            );

            let err = ctx.eval(Source::from_bytes(b"__fail()")).unwrap_err();
            assert!(
                err.to_string().contains("native boom"),
                "unexpected native error: {err}"
            );
            // Native error is a JS exception; catchable from JS and context recovers.
            assert_eq!(
                ctx.eval(Source::from_bytes(
                    b"try { __fail(); 'no' } catch (e) { e.message }"
                ))
                .unwrap(),
                JsValue::String("native boom".into())
            );
            assert_eq!(
                ctx.eval(Source::from_bytes(b"1 + 1")).unwrap(),
                JsValue::Number(2.0)
            );
            // Objects passed as bridge arguments fall back to ToString.
            assert_eq!(
                ctx.eval(Source::from_bytes(b"__join([1, 2], 3)"))
                    .unwrap(),
                JsValue::String("1,23".into())
            );
        });
    }

    #[test]
    fn reentrant_eval_in_active_context_evaluates_and_mutates_globals() {
        let engine = PageEngine::new().expect("engine");
        assert_eq!(active_context_depth(), 0);
        let err = eval_in_active_context("1 + 1").unwrap_err().to_string();
        assert!(
            err.contains("no active JS context"),
            "unexpected outside-native error: {err}"
        );
        assert_eq!(active_context_depth(), 0);

        engine.with_context(|ctx| {
            ctx.register_global_builtin_callable(
                JsString::from("__cbEvalAdd"),
                0,
                NativeFunction::from_fn_ptr(native_eval_add),
            )
            .unwrap();
            ctx.register_global_builtin_callable(
                JsString::from("__cbEvalMutate"),
                0,
                NativeFunction::from_fn_ptr(native_eval_mutate),
            )
            .unwrap();

            assert_eq!(
                ctx.eval(Source::from_bytes(b"__cbEvalAdd()")).unwrap(),
                JsValue::Number(3.0)
            );
            assert_eq!(
                ctx.eval(Source::from_bytes(b"__cbEvalMutate()")).unwrap(),
                JsValue::Number(42.0)
            );
            assert_eq!(
                ctx.eval(Source::from_bytes(b"cbMutated")).unwrap(),
                JsValue::Number(41.0)
            );
            assert_eq!(active_context_depth(), 0);
        });
        assert_eq!(active_context_depth(), 0);
    }

    #[test]
    fn reentrant_nested_native_eval_tracks_context_stack_depth() {
        let engine = PageEngine::new().expect("engine");
        engine.with_context(|ctx| {
            for (name, f) in [
                ("__depthProbe", native_depth_probe as _),
                ("__outerNested", native_outer_nested as _),
                ("__innerNested", native_inner_nested as _),
            ] {
                ctx.register_global_builtin_callable(
                    JsString::from(name),
                    0,
                    NativeFunction::from_fn_ptr(f),
                )
                .unwrap();
            }

            assert_eq!(
                ctx.eval(Source::from_bytes(b"__depthProbe()")).unwrap(),
                JsValue::Number(1.0)
            );
            assert_eq!(active_context_depth(), 0);

            // native outer (depth 1) -> eval JS -> native inner (depth 2)
            // -> eval JS -> native depth probe (depth 3) -> 3 + 10 -> 13.
            assert_eq!(
                ctx.eval(Source::from_bytes(b"__outerNested()")).unwrap(),
                JsValue::Number(13.0)
            );
            assert_eq!(active_context_depth(), 0);
        });
        assert_eq!(active_context_depth(), 0);
    }

    #[test]
    fn reentrant_callback_errors_propagate_as_js_errors_and_clean_stack() {
        let engine = PageEngine::new().expect("engine");
        engine.with_context(|ctx| {
            ctx.register_global_builtin_callable(
                JsString::from("__callBad"),
                0,
                NativeFunction::from_fn_ptr(native_call_bad),
            )
            .unwrap();

            let err = ctx
                .eval(Source::from_bytes(b"__callBad()"))
                .unwrap_err()
                .to_string();
            assert!(err.contains("callback boom"), "unexpected error: {err}");
            assert_eq!(active_context_depth(), 0);

            // The native error can be caught by outer JS and reported.
            match ctx
                .eval(Source::from_bytes(
                    b"try { __callBad(); 'no' } catch (e) { e.message }",
                ))
                .unwrap()
            {
                JsValue::String(s) => {
                    assert!(s.contains("callback boom"), "unexpected catch message: {s}");
                }
                other => panic!("unexpected catch result: {other:?}"),
            }
            assert_eq!(active_context_depth(), 0);
            assert_eq!(
                ctx.eval(Source::from_bytes(b"2 + 2")).unwrap(),
                JsValue::Number(4.0)
            );
        });
        assert_eq!(active_context_depth(), 0);
    }

    #[test]
    fn reentrant_callback_can_recover_after_ignored_nested_error() {
        let engine = PageEngine::new().expect("engine");
        engine.with_context(|ctx| {
            ctx.register_global_builtin_callable(
                JsString::from("__recoverBad"),
                0,
                NativeFunction::from_fn_ptr(native_recover_bad),
            )
            .unwrap();
            assert_eq!(
                ctx.eval(Source::from_bytes(b"__recoverBad()")).unwrap(),
                JsValue::Number(42.0)
            );
            assert_eq!(active_context_depth(), 0);
            // No stale outer exception from the swallowed nested throw.
            assert_eq!(
                ctx.eval(Source::from_bytes(b"3 * 3")).unwrap(),
                JsValue::Number(9.0)
            );
        });
        assert_eq!(active_context_depth(), 0);
    }

    #[test]
    fn binary_arraybuffer_typed_array_and_dataview_bridges_round_trip() {
        let engine = PageEngine::new().expect("engine");
        engine.with_context(|ctx| {
            for (name, arity, f) in [
                ("__bytesLen", 1, native_bytes_len as _),
                ("__bytesSum", 1, native_bytes_sum as _),
                ("__echoBytes", 1, native_echo_bytes as _),
                ("__makeBytes", 0, native_make_bytes as _),
                ("__emptyBytes", 0, native_empty_bytes as _),
            ] {
                ctx.register_global_builtin_callable(
                    JsString::from(name),
                    arity,
                    NativeFunction::from_fn_ptr(f),
                )
                .unwrap();
            }

            // ArrayBuffer from Uint8Array.buffer arrives as copied Bytes.
            assert_eq!(
                ctx.eval(Source::from_bytes(
                    b"__bytesSum(new Uint8Array([1, 2, 3]).buffer)"
                ))
                .unwrap(),
                JsValue::Number(6.0)
            );
            assert_eq!(
                ctx.eval(Source::from_bytes(b"__bytesLen(new Uint8Array([1, 2, 3]))"))
                    .unwrap(),
                JsValue::Number(3.0)
            );

            // Typed-array views respect byteOffset/byteLength.
            assert_eq!(
                ctx.eval(Source::from_bytes(
                    b"var b = new ArrayBuffer(4); var full = new Uint8Array(b); \
                      full[1] = 7; full[2] = 9; \
                      __bytesSum(new Uint8Array(b, 1, 2))"
                ))
                .unwrap(),
                JsValue::Number(16.0)
            );
            assert_eq!(
                ctx.eval(Source::from_bytes(
                    b"__bytesSum(full.subarray(1, 3))"
                ))
                .unwrap(),
                JsValue::Number(16.0)
            );

            // Non-byte typed arrays copy raw bytes; reinterpretation round-trips.
            assert_eq!(
                ctx.eval(Source::from_bytes(b"__bytesLen(new Int32Array([1, -2]))"))
                    .unwrap(),
                JsValue::Number(8.0)
            );
            assert_eq!(
                ctx.eval(Source::from_bytes(
                    b"const src = new Int32Array([1, -2, 300]); \
                      const echoed = new Int32Array(__echoBytes(src)); \
                      echoed.length === 3 && echoed[0] === 1 && echoed[1] === -2 && echoed[2] === 300"
                ))
                .unwrap(),
                JsValue::Bool(true)
            );
            assert_eq!(
                ctx.eval(Source::from_bytes(
                    b"const u8c = new Uint8ClampedArray([0, 128, 255]); \
                      __bytesSum(u8c) === 383 && __bytesLen(u8c) === 3"
                ))
                .unwrap(),
                JsValue::Bool(true)
            );
            assert_eq!(
                ctx.eval(Source::from_bytes(
                    b"const f64 = new Float64Array([1.5]); __bytesLen(f64) === 8"
                ))
                .unwrap(),
                JsValue::Bool(true)
            );

            // DataView copies only its view slice.
            assert_eq!(
                ctx.eval(Source::from_bytes(
                    b"const dv = new DataView(new Uint8Array([5, 6, 7, 8]).buffer, 1, 2); \
                      __bytesSum(dv) === 13 && __bytesLen(dv) === 2"
                ))
                .unwrap(),
                JsValue::Bool(true)
            );

            // Native Bytes -> fresh QuickJS ArrayBuffer visible to JS.
            assert_eq!(
                ctx.eval(Source::from_bytes(
                    b"const out = __echoBytes(new Uint8Array([1, 2, 3])); \
                      out instanceof ArrayBuffer && out.byteLength === 3 && \
                      out instanceof ArrayBuffer && \
                      (() => { const u = new Uint8Array(out); return u[0] === 1 && u[1] === 2 && u[2] === 3; })()"
                ))
                .unwrap(),
                JsValue::Bool(true)
            );
            assert_eq!(
                ctx.eval(Source::from_bytes(
                    b"const made = __makeBytes(); \
                      made instanceof ArrayBuffer && made.byteLength === 4 && \
                      (() => { const u = new Uint8Array(made); return u[0] === 9 && u[1] === 8 && u[2] === 7 && u[3] === 6; })()"
                ))
                .unwrap(),
                JsValue::Bool(true)
            );
            assert_eq!(
                ctx.eval(Source::from_bytes(
                    b"const empty = __emptyBytes(); \
                      empty instanceof ArrayBuffer && empty.byteLength === 0"
                ))
                .unwrap(),
                JsValue::Bool(true)
            );

            // Eval result conversion also yields Bytes for ArrayBuffer values.
            assert_eq!(
                ctx.eval(Source::from_bytes(
                    b"new Uint8Array([4, 5, 6]).buffer"
                ))
                .unwrap(),
                JsValue::Bytes(vec![4, 5, 6])
            );
            assert_eq!(
                ctx.eval(Source::from_bytes(b"new Uint8Array([])"))
                    .unwrap(),
                JsValue::Bytes(Vec::new())
            );
        });
    }

    #[test]
    fn eval_errors_report_message_and_recover() {
        let engine = PageEngine::new().expect("engine");
        engine.with_context(|ctx| {
            let syntax = ctx
                .eval(Source::from_bytes(b"let x = ;"))
                .unwrap_err()
                .to_string();
            assert!(!syntax.is_empty());
            assert!(
                syntax.to_lowercase().contains("syntax")
                    || syntax.to_lowercase().contains("unexpected")
                    || syntax.to_lowercase().contains("token"),
                "unexpected syntax error message: {syntax}"
            );

            let runtime = ctx
                .eval(Source::from_bytes(b"throw new Error('boom')"))
                .unwrap_err()
                .to_string();
            assert!(runtime.contains("boom"), "unexpected runtime error: {runtime}");
            assert!(runtime.contains("Error"), "missing error prefix: {runtime}");
            assert!(runtime.contains('\n'), "missing stack: {runtime}");

            let thrown_value = ctx
                .eval(Source::from_bytes(b"throw 'oops'"))
                .unwrap_err()
                .to_string();
            assert!(thrown_value.contains("oops"), "thrown value error: {thrown_value}");

            // Context stays usable after both syntax and runtime errors.
            assert_eq!(
                ctx.eval(Source::from_bytes(b"3 + 4")).unwrap(),
                JsValue::Number(7.0)
            );
        });
    }

    #[test]
    fn modern_js_promises_microtasks_and_run_jobs() {
        let engine = PageEngine::new().expect("engine");
        engine.with_context(|ctx| {
            assert_eq!(
                ctx.eval(Source::from_bytes(
                    b"class A { constructor() { this.x = 1; } m() { return 2; } } \
                      class B { x = 5; getX() { return this.x; } } \
                      (new A()).x + (new A()).m() + (new B()).getX()"
                ))
                .unwrap(),
                JsValue::Number(8.0)
            );

            ctx.eval(Source::from_bytes(
                b"globalThis.result = 0; \
                  Promise.resolve(41).then(v => { result = v + 1; });",
            ))
            .unwrap();
            // Promise reactions are queued until explicitly drained.
            assert_eq!(
                ctx.eval(Source::from_bytes(b"result")).unwrap(),
                JsValue::Number(0.0)
            );
            ctx.run_jobs().unwrap();
            assert_eq!(
                ctx.eval(Source::from_bytes(b"result")).unwrap(),
                JsValue::Number(42.0)
            );

            ctx.eval(Source::from_bytes(
                b"queueMicrotask(() => { result += 1; });",
            ))
            .unwrap();
            ctx.run_jobs().unwrap();
            assert_eq!(
                ctx.eval(Source::from_bytes(b"result")).unwrap(),
                JsValue::Number(43.0)
            );

            ctx.eval(Source::from_bytes(
                b"globalThis.asyncResult = 0; \
                  async function value() { return 7; } \
                  value().then(v => { asyncResult = v; });",
            ))
            .unwrap();
            ctx.run_jobs().unwrap();
            assert_eq!(
                ctx.eval(Source::from_bytes(b"asyncResult")).unwrap(),
                JsValue::Number(7.0)
            );

            ctx.eval(Source::from_bytes(
                b"queueMicrotask(() => { throw new Error('job boom'); });",
            ))
            .unwrap();
            let err = ctx.run_jobs().unwrap_err().to_string();
            assert!(err.contains("job boom"), "unexpected job error: {err}");
            assert_eq!(
                ctx.eval(Source::from_bytes(b"2 + 2")).unwrap(),
                JsValue::Number(4.0)
            );
        });
    }

    fn native_nested_throw(
        _this: &JsValue,
        _args: &[JsValue],
        _ctx: &mut Context,
    ) -> JsResult<JsValue> {
        let err = match eval_in_active_context("throw new TypeError('nested boom')") {
            Ok(_) => return Err(JsError::from("nested throw unexpectedly succeeded")),
            Err(err) => err,
        };
        if err.name() != Some("TypeError") {
            return Err(JsError::from(format!(
                "nested TypeError name missing: {:?}",
                err.name()
            )));
        }
        if err.detail() != Some("nested boom") {
            return Err(JsError::from(format!(
                "nested TypeError detail missing: {:?}",
                err.detail()
            )));
        }
        if !err.stack().unwrap_or("").contains("<native-callback>") {
            return Err(JsError::from(format!(
                "nested stack missing callback filename: {:?}",
                err.stack()
            )));
        }
        Err(err)
    }

    fn native_nested_recover(
        _this: &JsValue,
        _args: &[JsValue],
        _ctx: &mut Context,
    ) -> JsResult<JsValue> {
        let err = match eval_in_active_context("throw new RangeError('nested ignored')") {
            Ok(_) => return Err(JsError::from("nested throw unexpectedly succeeded")),
            Err(err) => err,
        };
        if err.name() != Some("RangeError") || err.detail() != Some("nested ignored") {
            return Err(JsError::from(format!(
                "nested error fields lost: name={:?} detail={:?}",
                err.name(),
                err.detail()
            )));
        }
        // The nested exception must have been cleared: a second nested eval
        // and the outer JS frame both continue normally.
        eval_in_active_context("21 * 2")
    }

    #[test]
    fn jsvalue_helpers_cover_every_variant_and_extra_from_impls() {
        assert_eq!(JsValue::undefined().type_name(), "undefined");
        assert!(JsValue::undefined().is_undefined());
        assert!(!JsValue::undefined().is_null());
        assert_eq!(JsValue::null().type_name(), "null");
        assert!(JsValue::null().is_null());
        assert_eq!(JsValue::Bool(true).type_name(), "boolean");
        assert_eq!(JsValue::Bool(true).as_bool(), Some(true));
        assert_eq!(JsValue::Bool(false).as_bool(), Some(false));
        assert_eq!(JsValue::Number(2.5).type_name(), "number");
        assert_eq!(JsValue::Number(2.5).as_number(), Some(2.5));
        assert_eq!(JsValue::from("hi").type_name(), "string");
        assert_eq!(JsValue::from("hi").as_str(), Some("hi"));
        assert_eq!(JsValue::Bytes(vec![1, 2]).type_name(), "bytes");
        assert_eq!(JsValue::Bytes(vec![1, 2]).as_bytes(), Some(&[1u8, 2][..]));
        assert!(JsValue::Bytes(vec![1]).is_bytes());
        assert!(JsValue::Bool(true).is_bool());
        assert!(JsValue::Number(1.0).is_number());
        assert!(JsValue::from("x").is_string());
        assert!(!JsValue::undefined().is_bool());
        assert!(!JsValue::undefined().is_number());
        assert!(!JsValue::undefined().is_string());
        assert_eq!(JsValue::undefined().as_bytes(), None);
        assert_eq!(JsValue::undefined().as_str(), None);
        assert_eq!(JsValue::undefined().as_number(), None);
        assert_eq!(JsValue::undefined().as_bool(), None);
        assert_eq!(JsValue::from(&[7u8, 8][..]), JsValue::Bytes(vec![7, 8]));
        assert_eq!(JsValue::from(9i64), JsValue::Number(9.0));
        assert_eq!(JsValue::from(10u64), JsValue::Number(10.0));
        let source = Source::from_str("1 + 1");
        assert_eq!(source.as_bytes(), b"1 + 1");
        assert_eq!(source.len(), 5);
        assert!(!source.is_empty());
        assert!(Source::from_string(String::new()).is_empty());
        assert_eq!(Source::from("abc").as_bytes(), b"abc");
        assert_eq!(EvalConfig::default().filename.as_deref(), Some("<script>"));
        let custom = EvalConfig::named("a.js")
            .with_strict(true)
            .with_global(false)
            .with_promise(true)
            .with_backtrace_barrier(true);
        assert!(custom.strict && !custom.global && custom.promise && custom.backtrace_barrier);
        assert_eq!(custom.filename.as_deref(), Some("a.js"));
    }

    #[test]
    fn bigint_symbol_function_and_hostile_tostring_convert_safely() {
        let engine = PageEngine::new().expect("engine");
        engine.with_context(|ctx| {
            // BigInt converts to an exact decimal string, including values
            // outside the i64/f64 exact integer range.
            assert_eq!(
                ctx.eval_str("9007199254740993n").unwrap(),
                JsValue::String("9007199254740993".into())
            );
            assert_eq!(
                ctx.eval_str("-123456789012345678901234567890n").unwrap(),
                JsValue::String("-123456789012345678901234567890".into())
            );
            // And that string round-trips through JsValue::to_number.
            let v = ctx.eval_str("123n").unwrap();
            assert_eq!(v.to_number(ctx).unwrap(), 123.0);
            assert_eq!(v.to_string(ctx).unwrap().0, "123");

            // Symbols cannot be coerced to string; represent as undefined and
            // do not leave a pending exception.
            assert_eq!(ctx.eval_str("Symbol('sym')").unwrap(), JsValue::Undefined);
            assert!(!ctx.has_exception());

            // Functions fall back to their source text via ToString.
            match ctx.eval_str("(function add(a) { return a + 1; })").unwrap() {
                JsValue::String(s) => assert!(s.contains("function"), "function text: {s}"),
                other => panic!("function result: {other:?}"),
            }
            // Objects use custom toString when present.
            assert_eq!(
                ctx.eval_str("({ toString() { return 'custom!'; } })").unwrap(),
                JsValue::String("custom!".into())
            );
            // Throwing toString falls back to undefined, clears the exception,
            // and leaves the context healthy.
            assert_eq!(
                ctx.eval_str("({ toString() { throw new Error('no string'); } })")
                    .unwrap(),
                JsValue::Undefined
            );
            assert!(!ctx.has_exception());
            assert_eq!(ctx.eval_str("Object.create(null)").unwrap(), JsValue::Undefined);
            assert!(!ctx.has_exception());
            assert_eq!(ctx.eval_str("40 + 2").unwrap(), JsValue::Number(42.0));
        });
    }

    #[test]
    fn typed_array_dataview_conversions_cover_every_element_type() {
        let engine = PageEngine::new().expect("engine");
        engine.with_context(|ctx| {
            ctx.register_global_builtin_callable(
                JsString::from("__echoBytes"),
                1,
                NativeFunction::from_fn_ptr(native_echo_bytes),
            )
            .unwrap();
            // Every typed-array class yields its raw bytes; returning Bytes
            // creates an ArrayBuffer that can be reinterpreted under a new view.
            assert_eq!(
                ctx.eval_str(
                    "const i8 = new Int8Array([-1, 2]); \
                     const i16 = new Int16Array([-300, 400]); \
                     const u16 = new Uint16Array([65535, 2]); \
                     const u32 = new Uint32Array([4294967295, 7]); \
                     const f32 = new Float32Array([1.5, -2.25]); \
                     const f64 = new Float64Array([Math.PI]); \
                     const u8c = new Uint8ClampedArray([0, 255]); \
                     new Int8Array(__echoBytes(i8))[0] === -1 && \
                     new Int16Array(__echoBytes(i16))[0] === -300 && \
                     new Uint16Array(__echoBytes(u16))[0] === 65535 && \
                     new Uint32Array(__echoBytes(u32))[0] === 4294967295 && \
                     new Float32Array(__echoBytes(f32))[1] === -2.25 && \
                     new Float64Array(__echoBytes(f64))[0] === Math.PI && \
                     new Uint8ClampedArray(__echoBytes(u8c))[1] === 255"
                )
                .unwrap(),
                JsValue::Bool(true)
            );
            // BigInt64Array / BigUint64Array copy bytes and return ArrayBuffer.
            assert_eq!(
                ctx.eval_str(
                    "const bi = new BigInt64Array([-5n, 9007199254740993n]); \
                     const bu = new BigUint64Array([18446744073709551615n]); \
                     const biOut = __echoBytes(bi); \
                     const buOut = __echoBytes(bu); \
                     biOut instanceof ArrayBuffer && biOut.byteLength === 16 && \
                     buOut instanceof ArrayBuffer && buOut.byteLength === 8 && \
                     new BigInt64Array(biOut)[1] === 9007199254740993n && \
                     new BigUint64Array(buOut)[0] === 18446744073709551615n"
                )
                .unwrap(),
                JsValue::Bool(true)
            );
            assert_eq!(
                ctx.eval_str("new BigInt64Array([-5n]).buffer").unwrap(),
                JsValue::Bytes((-5i64).to_ne_bytes().to_vec())
            );
            // DataView slices respect byteOffset/byteLength; detached buffers
            // return an empty view rather than reading freed memory.
            assert_eq!(
                ctx.eval_str(
                    "const backing = new Uint8Array([10, 20, 30, 40, 50]).buffer; \
                     __echoBytes(new DataView(backing, 2, 2))"
                )
                .unwrap(),
                JsValue::Bytes(vec![30, 40])
            );
            assert_eq!(
                ctx.eval_str(
                    "const det = new ArrayBuffer(4); \
                     const view = new Uint8Array(det); \
                     det.transfer(); \
                     __echoBytes(view)"
                )
                .unwrap(),
                JsValue::Bytes(Vec::new())
            );
            assert_eq!(
                ctx.eval_str(
                    "const det2 = new ArrayBuffer(4); \
                     const dv2 = new DataView(det2); \
                     det2.transfer(); \
                     __echoBytes(det2)"
                )
                .unwrap(),
                JsValue::Bytes(Vec::new())
            );
            assert_eq!(
                ctx.eval_str(
                    "const det3 = new ArrayBuffer(4); \
                     const dv3 = new DataView(det3); \
                     const wrapped = [det3, dv3]; \
                     det3.transfer(); \
                     __echoBytes(dv3)"
                )
                .unwrap(),
                JsValue::Bytes(Vec::new())
            );
        });
    }

    #[test]
    fn eval_config_strict_filename_and_structured_error_details() {
        let engine = PageEngine::new().expect("engine");
        engine.with_context(|ctx| {
            // Strict mode rejects implicit globals; EvalConfig::strict forces it.
            let strict_err = ctx
                .eval_with_config(
                    Source::from_bytes(b"strictOnlyUndeclared = 1;"),
                    &EvalConfig::default().with_strict(true),
                )
                .unwrap_err();
            assert_eq!(strict_err.name(), Some("ReferenceError"), "{strict_err:?}");
            assert!(
                strict_err.detail().unwrap_or("").contains("strictOnlyUndeclared"),
                "strict detail: {:?}",
                strict_err.detail()
            );
            assert!(
                strict_err.stack().is_some(),
                "strict error should have a stack: {strict_err:?}"
            );
            // Default (sloppy) mode still allows the assignment.
            assert_eq!(
                ctx.eval_str("sloppyOnlyUndeclared = 3; sloppyOnlyUndeclared")
                    .unwrap(),
                JsValue::Number(3.0)
            );

            // Filename flows into QuickJS error stacks.
            let named = ctx
                .eval_named(
                    Source::from_bytes(b"function boom() { throw new RangeError('named boom'); } boom()"),
                    "widget.js",
                )
                .unwrap_err();
            assert_eq!(named.name(), Some("RangeError"), "{named:?}");
            assert_eq!(named.detail(), Some("named boom"));
            let stack = named.stack().expect("stack");
            assert!(stack.contains("widget.js"), "stack should name file: {stack}");
            assert_eq!(named.message(), "named boom");
            assert!(named.text().contains("named boom"));
            assert!(named.text().contains('\n'));
            assert_eq!(named.to_string(), named.text());

            // Syntax errors expose name + message + stack fields too.
            let syntax = ctx
                .eval_with_config(
                    Source::from_bytes(b"let broken = ;"),
                    &EvalConfig::named("broken.js"),
                )
                .unwrap_err();
            assert_eq!(syntax.name(), Some("SyntaxError"), "{syntax:?}");
            assert!(!syntax.detail().unwrap_or("").is_empty());
            assert_eq!(syntax.message(), syntax.detail().unwrap());
            assert!(syntax.text().contains("Error"), "{syntax:?}");

            // Thrown primitive and thrown plain-object values.
            let primitive = ctx.eval_str("throw 'oops'").unwrap_err();
            assert_eq!(primitive.name(), None);
            assert_eq!(primitive.detail(), Some("oops"));
            assert!(primitive.message().contains("oops"));
            assert!(primitive.text().contains("oops"));
            let plain = ctx
                .eval_str("throw { name: 'CustomError', message: 'plain boom', stack: 'fake stack' }")
                .unwrap_err();
            assert_eq!(plain.name(), Some("CustomError"));
            assert_eq!(plain.detail(), Some("plain boom"));
            assert_eq!(plain.stack(), Some("fake stack"));
            assert_eq!(plain.message(), "plain boom");
            assert!(plain.text().contains("plain boom"));
            // Context remains healthy after every failure kind.
            assert_eq!(ctx.eval_str("6 * 7").unwrap(), JsValue::Number(42.0));
            assert!(!ctx.has_exception());
        });
    }

    #[test]
    fn runtime_config_memory_limit_gc_and_stack_overflow_recover() {
        let config = RuntimeConfig::new(4 * 1024 * 1024, 512 * 1024, 512 * 1024);
        let engine = PageEngine::with_config(config).expect("engine with config");
        assert_eq!(engine.config(), config);
        engine.with_context(|ctx| {
            assert_eq!(ctx.eval_str("1 + 1").unwrap(), JsValue::Number(2.0));
            ctx.run_gc();
            assert_eq!(ctx.eval_str("1 + 2").unwrap(), JsValue::Number(3.0));
            // Exceeding the 4 MiB heap limit is reported as an exception, not
            // an abort, and JS remains usable afterward.
            let oom = ctx
                .eval_str("new ArrayBuffer(32 * 1024 * 1024)")
                .unwrap_err();
            let lower = oom.to_string().to_lowercase();
            assert!(
                lower.contains("memory") || lower.contains("alloc"),
                "unexpected OOM error: {oom}"
            );
            assert_eq!(ctx.eval_str("2 + 2").unwrap(), JsValue::Number(4.0));
        });
        let stats = engine.memory_usage();
        assert!(stats.malloc_bytes > 0, "stats: {stats:?}");
        assert!(stats.malloc_count > 0, "stats: {stats:?}");
        assert!(stats.atom_count > 0, "stats: {stats:?}");
        assert!(engine.allocated_bytes() > 0);
        engine.run_gc();
        assert!(engine.allocated_bytes() > 0);

        // Default 1 GiB engine reports the configured limit and survives a
        // JS-level stack overflow with a catchable error.
        let engine = PageEngine::new().expect("engine");
        engine.with_context(|ctx| {
            let err = ctx
                .eval_str("function recurse() { return recurse(); } recurse()")
                .unwrap_err();
            let lower = format!("{} {:?}", err, err.detail()).to_lowercase();
            assert!(
                lower.contains("stack") || lower.contains("call"),
                "unexpected stack-overflow error: {err:?}"
            );
            assert_eq!(ctx.eval_str("40 + 2").unwrap(), JsValue::Number(42.0));
        });
    }

    #[test]
    fn jobs_continue_after_failure_and_rejections_are_tracked() {
        let engine = PageEngine::new().expect("engine");
        engine.with_context(|ctx| {
            ctx.eval_str(
                "globalThis.jobLog = []; \
                 Promise.resolve(1).then(v => { jobLog.push(v); }); \
                 queueMicrotask(() => { jobLog.push(2); throw new Error('first job fails'); }); \
                 queueMicrotask(() => { jobLog.push(3); });",
            )
            .unwrap();
        });
        assert!(engine.has_pending_jobs(), "queued microtasks should be pending");
        engine.with_context(|ctx| {
            // The first failing job stops the drain; its exception is reported
            // with structured details and the remaining jobs stay queued.
            let err = ctx.run_jobs().unwrap_err();
            assert_eq!(err.name(), Some("Error"), "{err:?}");
            assert_eq!(err.detail(), Some("first job fails"));
            assert!(err.stack().is_some(), "job error stack: {err:?}");
            assert_eq!(
                ctx.eval_str("jobLog.join(',')").unwrap(),
                JsValue::String("1,2".into())
            );
        });
        assert!(engine.has_pending_jobs(), "later microtask still pending");
        engine.with_context(|ctx| {
            // A second drain continues with the jobs left in the queue.
            ctx.run_jobs().unwrap();
            assert_eq!(
                ctx.eval_str("jobLog.join(',')").unwrap(),
                JsValue::String("1,2,3".into())
            );
        });
        assert!(!engine.has_pending_jobs());

        // Unhandled promise rejection events are captured with Error details
        // and can be drained; attaching a handler later reports handled=true.
        let engine = PageEngine::new().expect("engine");
        engine.with_context(|ctx| {
            ctx.eval_str(
                "globalThis.u = Promise.reject(new TypeError('unhandled boom'));",
            )
            .unwrap();
            ctx.eval_str(
                "globalThis.h = Promise.reject(new RangeError('later handled')); \
                 h.catch(() => {});",
            )
            .unwrap();
        });
        engine.run_jobs().unwrap();
        let events = engine.take_rejections();
        assert!(
            events.iter().any(|e| !e.handled
                && e.error.name() == Some("TypeError")
                && e.error.detail() == Some("unhandled boom")),
            "missing unhandled TypeError event: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| e.handled && e.error.name() == Some("RangeError")),
            "missing handled RangeError event: {events:?}"
        );
        assert_eq!(engine.rejection_count(), 0);
        assert!(engine.take_rejections().is_empty());
    }

    #[test]
    fn reentrant_nested_errors_keep_fields_and_clear_exception_state() {
        let engine = PageEngine::new().expect("engine");
        engine.with_context(|ctx| {
            ctx.register_global_builtin_callable(
                JsString::from("__nestedThrow"),
                0,
                NativeFunction::from_fn_ptr(native_nested_throw),
            )
            .unwrap();
            ctx.register_global_builtin_callable(
                JsString::from("__nestedRecover"),
                0,
                NativeFunction::from_fn_ptr(native_nested_recover),
            )
            .unwrap();
            // Outer JS catches the error produced by the native callback; the
            // bridge formats the full nested message including stack.
            match ctx
                .eval_str("try { __nestedThrow(); 'no error' } catch (e) { e.message }")
                .unwrap()
            {
                JsValue::String(s) => {
                    assert!(s.contains("nested boom"), "caught message: {s}");
                    assert!(s.contains("<native-callback>"), "nested stack missing: {s}");
                    assert!(s.contains("Error:"), "expected Error prefix: {s}");
                }
                other => panic!("unexpected catch value: {other:?}"),
            }
            assert_eq!(active_context_depth(), 0);
            // Ignoring a nested exception and evaluating again works, and the
            // outer frame sees no stale exception.
            assert_eq!(
                ctx.eval_str("__nestedRecover() + 1").unwrap(),
                JsValue::Number(43.0)
            );
            assert_eq!(active_context_depth(), 0);
            assert!(!ctx.has_exception());
            assert_eq!(ctx.eval_str("2 + 2").unwrap(), JsValue::Number(4.0));

            // Eval options work for reentrant eval inside native callbacks.
            assert_eq!(
                eval_in_active_context_with_config(
                    "21 * 2",
                    &EvalConfig::named("nested.js")
                )
                .is_err(),
                true,
                "outside a callback there is no active context"
            );
        });
    }


    #[test]
    fn inline_module_resolution_uses_the_resource_base_and_preserves_page_url() {
        let page = Url::parse("https://example.test/page").unwrap();
        let base = Url::parse("https://static.example.test/assets/").unwrap();
        let host = ModuleHost::new(Arc::new(AtomicBool::new(true)), Some(page), Some(base));
        assert_eq!(
            resolve_module_specifier(&host, "<script>", "./main.js").unwrap(),
            "https://static.example.test/assets/main.js"
        );
        assert_eq!(
            host.page_url.unwrap().to_string(),
            "https://example.test/page"
        );
    }

    #[test]
    fn watchdog_times_out_infinite_loop_and_engine_remains_usable() {
        let config = RuntimeConfig::default().with_script_timeout(Duration::from_millis(100));
        let engine = PageEngine::with_config(config).expect("engine");
        assert_eq!(engine.script_timeout(), Duration::from_millis(100));
        let start = Instant::now();
        engine.begin_script();
        // QuickJS raises an uncatchable InternalError, so the JS catch
        // clause must not swallow the interrupt.
        let result = engine.with_context(|ctx| {
            ctx.eval_str("try { while(true){} } catch (e) { 'caught' }")
        });
        let trip = engine.end_script();
        let elapsed = start.elapsed();
        assert!(result.is_err(), "expected interrupt error, got {result:?}");
        assert_eq!(trip, Some(WatchdogTrip::Timeout));
        assert!(elapsed < Duration::from_secs(2), "timeout took {elapsed:?}");

        // The runtime/context remains usable after an interrupt.
        let guard = engine.script_guard();
        let follow = engine.with_context(|ctx| ctx.eval_str("40 + 2"));
        let follow_trip = guard.finish();
        assert_eq!(follow.expect("follow-up eval"), JsValue::Number(42.0));
        assert_eq!(follow_trip, None);
    }

    #[test]
    fn watchdog_allows_normal_eval_with_cancel_flag_installed() {
        let alive = Arc::new(AtomicBool::new(true));
        let config = RuntimeConfig::default().with_script_timeout(Duration::from_millis(200));
        let mut engine = PageEngine::with_config(config).expect("engine");
        engine.set_watchdog(Arc::clone(&alive));
        for _ in 0..5 {
            let guard = engine.script_guard();
            let result = engine.with_context(|ctx| ctx.eval_str("1 + 1"));
            let trip = guard.finish();
            assert_eq!(result.expect("normal eval"), JsValue::Number(2.0));
            assert_eq!(trip, None);
        }
    }

    #[test]
    fn watchdog_cancel_flag_interrupts_running_loop_and_allows_clean_drop() {
        let alive = Arc::new(AtomicBool::new(true));
        let mut engine = PageEngine::with_config(RuntimeConfig::default()).expect("engine");
        engine.set_script_timeout(Duration::from_secs(30));
        assert_eq!(engine.script_timeout(), Duration::from_secs(30));
        engine.set_watchdog(Arc::clone(&alive));
        let cancel = Arc::clone(&alive);
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            cancel.store(false, Ordering::Relaxed);
        });
        let start = Instant::now();
        engine.begin_script();
        let result = engine.with_context(|ctx| ctx.eval_str("while(true){}"));
        let trip = engine.end_script();
        let elapsed = start.elapsed();
        canceller.join().expect("canceller thread");
        assert!(result.is_err(), "expected interrupt error, got {result:?}");
        assert_eq!(trip, Some(WatchdogTrip::Cancelled));
        assert!(elapsed < Duration::from_secs(2), "cancel took {elapsed:?}");

        // Re-enable the flag and verify the engine still evaluates cleanly.
        alive.store(true, Ordering::Relaxed);
        let guard = engine.script_guard();
        let follow = engine.with_context(|ctx| ctx.eval_str("6 * 7"));
        let follow_trip = guard.finish();
        assert_eq!(follow.expect("follow-up eval"), JsValue::Number(42.0));
        assert_eq!(follow_trip, None);
        drop(engine);
    }

    #[test]
    fn module_host_enforces_module_count_and_source_size_caps() {
        let host = ModuleHost::new(Arc::new(AtomicBool::new(true)), None, None);
        assert!(host.note_module(MODULE_MAX_SOURCE_BYTES + 1).is_err());
        for _ in 0..MODULE_MAX_MODULES {
            assert!(host.note_module(1).is_ok());
        }
        assert!(host.note_module(1).is_err());

        let host = ModuleHost::new(Arc::new(AtomicBool::new(true)), None, None);
        for _ in 0..(MODULE_MAX_TOTAL_BYTES / MODULE_MAX_SOURCE_BYTES) {
            assert!(host.note_module(MODULE_MAX_SOURCE_BYTES).is_ok());
        }
        assert!(host.note_module(1).is_err());
    }

}
