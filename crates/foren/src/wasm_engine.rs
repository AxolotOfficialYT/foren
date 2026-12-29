#![allow(dead_code)]
//! Lazy per-page WebAssembly backend (phase 1).
//!
//! `WasmLazy` stays completely uninitialized (no wasmi `Engine`/`Store`) until a
//! page actually validates/compiles/uses Wasm. `WasmLazy::drop_runtime`/`reset`
//! drops the whole runtime and frees all compiled modules, instances, memories,
//! globals and tables when a page/tab closes.
//!
//! Phase 1 is self-contained Rust and intentionally has no JS integration yet.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use wasmi::{
    AsContext, AsContextMut, Caller, Engine, Error, Extern, ExternRef, ExternType, Func, FuncType,
    Global, GlobalType, Instance, Linker, Memory, MemoryType, Module, Mutability, Nullable, Ref,
    RefType, Store, StoreContext, StoreLimits, StoreLimitsBuilder, Table, TableType, Val, ValType,
};

pub type WasmId = u32;

/// Hard cap on incoming Wasm module bytes (64 MiB).
pub const MAX_MODULE_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_MODULES: usize = 256;
pub const MAX_INSTANCES: usize = 256;
pub const MAX_MEMORIES: usize = 256;
pub const MAX_GLOBALS: usize = 1024;
pub const MAX_TABLES: usize = 256;
/// Per-memory cap: 4096 Wasm pages = 256 MiB.
pub const MAX_MEMORY_PAGES: u32 = 4096;
/// Per-table cap on elements.
pub const MAX_TABLE_ELEMENTS: u32 = 1_000_000;
/// Cap on distinct interned funcref tokens (host-visible function references).
pub const MAX_FUNC_TOKENS: usize = 100_000;

/// Host-visible token for a `wasmi::Func` reference stored in a `funcref`
/// table or passed back through the bridge. Token `0` is reserved for Wasm
/// `null`; real tokens start at `1`. Tokens are interned per store, so the
/// same function always yields the same token while the runtime is alive.
pub type WasmFuncToken = u32;

/// Compile-time Wasm feature support of the engine built into Foren.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WasmFeatureSupport {
    pub mutable_global: bool,
    pub multi_value: bool,
    pub multi_memory: bool,
    pub sign_extension: bool,
    pub saturating_float_to_int: bool,
    pub bulk_memory: bool,
    pub reference_types: bool,
    pub tail_call: bool,
    pub extended_const: bool,
    pub floats: bool,
    pub memory64: bool,
    pub simd: bool,
    pub relaxed_simd: bool,
    pub custom_page_sizes: bool,
    pub wide_arithmetic: bool,
    /// Shared memories / atomics (WebAssembly threads proposal).
    pub shared_memory: bool,
}

impl WasmFeatureSupport {
    /// Features enabled by the `wasmi` configuration compiled into Foren.
    pub const fn current() -> Self {
        Self {
            mutable_global: true,
            multi_value: true,
            multi_memory: true,
            sign_extension: true,
            saturating_float_to_int: true,
            bulk_memory: true,
            reference_types: true,
            tail_call: true,
            extended_const: true,
            floats: true,
            // Foren enables wasmi with only `std` + `validate`; its `memory64`
            // and `simd` Cargo features are off, and config leaves threads off.
            memory64: false,
            simd: false,
            relaxed_simd: false,
            custom_page_sizes: false,
            wide_arithmetic: false,
            shared_memory: false,
        }
    }
}

/// Feature support snapshot for diagnostics / JS bridge capability checks.
pub fn wasm_feature_support() -> WasmFeatureSupport {
    WasmFeatureSupport::current()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WasmValue {
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
    /// Host-side externref token (`None` = Wasm null).
    ExternRef(Option<u32>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WasmValType {
    I32,
    I64,
    F32,
    F64,
    V128,
    FuncRef,
    ExternRef,
}

fn wasm_value_type(value: &WasmValue) -> WasmValType {
    match value {
        WasmValue::I32(_) => WasmValType::I32,
        WasmValue::I64(_) => WasmValType::I64,
        WasmValue::F32(_) => WasmValType::F32,
        WasmValue::F64(_) => WasmValType::F64,
        WasmValue::ExternRef(_) => WasmValType::ExternRef,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WasmFuncType {
    pub params: Vec<WasmValType>,
    pub results: Vec<WasmValType>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WasmGlobalType {
    pub value_type: WasmValType,
    pub mutable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WasmTableType {
    /// `WasmValType::FuncRef` or `WasmValType::ExternRef`.
    pub element: WasmValType,
    pub min: u64,
    pub max: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WasmExportKind {
    Func,
    Memory,
    Global,
    Table,
}

/// Export metadata for building JS `instance.exports` objects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WasmExportInfo {
    pub name: String,
    pub kind: WasmExportKind,
    pub func_type: Option<WasmFuncType>,
    pub global_type: Option<WasmGlobalType>,
    /// Table element type and limits for Table exports.
    pub table_type: Option<WasmTableType>,
    /// Host memory/global/table id for Memory/Global/Table exports.
    pub id: Option<WasmId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WasmImportKind {
    Func,
    Memory,
    Global,
    Table,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WasmLimits {
    pub min: u64,
    pub max: Option<u64>,
}

/// Import metadata for building JS WebAssembly import objects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WasmImportInfo {
    pub module: String,
    pub name: String,
    pub kind: WasmImportKind,
    pub func_type: Option<WasmFuncType>,
    pub global_type: Option<WasmGlobalType>,
    /// Memory/table limits when applicable.
    pub limits: Option<WasmLimits>,
    /// Table element type and limits for Table imports.
    pub table_type: Option<WasmTableType>,
}

/// Context passed to Rust host function callbacks.
pub struct WasmCallerCtx<'a, 'b> {
    caller: &'a mut Caller<'b, WasmHostState>,
}

impl<'a, 'b> WasmCallerCtx<'a, 'b> {
    pub fn data(&self) -> &WasmHostState {
        self.caller.data()
    }

    pub fn data_mut(&mut self) -> &mut WasmHostState {
        self.caller.data_mut()
    }

    pub fn get_export(&self, name: &str) -> Option<Extern> {
        self.caller.get_export(name)
    }

    /// Read from an exported memory of the calling instance.
    pub fn memory_read(
        &mut self,
        export_name: &str,
        offset: usize,
        len: usize,
    ) -> Result<Vec<u8>, String> {
        let Some(Extern::Memory(memory)) = self.caller.get_export(export_name) else {
            return Err(format!("export '{export_name}' is not a memory"));
        };
        let size = memory.data_size(&*self.caller);
        let end = offset
            .checked_add(len)
            .ok_or_else(|| "memory range overflow".to_string())?;
        if end > size {
            return Err(format!(
                "memory read out of bounds: {offset}+{len} > {size}"
            ));
        }
        let mut buf = vec![0u8; len];
        memory
            .read(&*self.caller, offset, &mut buf)
            .map_err(|e| format!("memory read: {e}"))?;
        Ok(buf)
    }

    /// Write to an exported memory of the calling instance.
    pub fn memory_write(
        &mut self,
        export_name: &str,
        offset: usize,
        data: &[u8],
    ) -> Result<(), String> {
        let Some(Extern::Memory(memory)) = self.caller.get_export(export_name) else {
            return Err(format!("export '{export_name}' is not a memory"));
        };
        let size = memory.data_size(&*self.caller);
        let end = offset
            .checked_add(data.len())
            .ok_or_else(|| "memory range overflow".to_string())?;
        if end > size {
            return Err(format!(
                "memory write out of bounds: {offset}+{} > {size}",
                data.len()
            ));
        }
        memory
            .write(&mut *self.caller, offset, data)
            .map_err(|e| format!("memory write: {e}"))
    }
}

pub type WasmHostFunc = Arc<
    dyn for<'a, 'b> Fn(
            &[WasmValue],
            &mut WasmCallerCtx<'a, 'b>,
        ) -> Result<Vec<WasmValue>, String>
        + Send
        + Sync,
>;

/// Host imports for instantiating a module.
#[derive(Clone, Default)]
pub struct WasmImports {
    pub functions: HashMap<(String, String), WasmHostFunc>,
    pub memories: HashMap<(String, String), WasmId>,
    pub globals: HashMap<(String, String), WasmId>,
    pub tables: HashMap<(String, String), WasmId>,
}

impl WasmImports {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn function<F>(&mut self, module: &str, name: &str, f: F) -> &mut Self
    where
        F: for<'a, 'b> Fn(
                &[WasmValue],
                &mut WasmCallerCtx<'a, 'b>,
            ) -> Result<Vec<WasmValue>, String>
            + Send
            + Sync
            + 'static,
    {
        self.functions
            .insert((module.to_string(), name.to_string()), Arc::new(f));
        self
    }

    pub fn memory(&mut self, module: &str, name: &str, id: WasmId) -> &mut Self {
        self.memories
            .insert((module.to_string(), name.to_string()), id);
        self
    }

    pub fn global(&mut self, module: &str, name: &str, id: WasmId) -> &mut Self {
        self.globals
            .insert((module.to_string(), name.to_string()), id);
        self
    }

    pub fn table(&mut self, module: &str, name: &str, id: WasmId) -> &mut Self {
        self.tables
            .insert((module.to_string(), name.to_string()), id);
        self
    }
}

/// Per-store data shared with wasmi host functions.
pub struct WasmHostState {
    pub limiter: StoreLimits,
    host_funcs: HashMap<u64, WasmHostFunc>,
    next_host_func_id: u64,
    /// Cached Wasm externref handles for host tokens (same token = same reference).
    externrefs: HashMap<u32, ExternRef>,
    /// Host-created, imported and exported memories, shared with reentrant callbacks.
    pub memories: HashMap<WasmId, Memory>,
    memory_keys: HashMap<String, WasmId>,
    next_memory_id: WasmId,
    /// Host-created, imported and exported globals, shared with reentrant callbacks.
    pub globals: HashMap<WasmId, Global>,
    global_keys: HashMap<String, WasmId>,
    next_global_id: WasmId,
    /// Host-created, imported and exported tables, shared with reentrant callbacks.
    pub tables: HashMap<WasmId, Table>,
    table_keys: HashMap<String, WasmId>,
    next_table_id: WasmId,
    /// Interned host tokens for `funcref` tables and function references.
    func_tokens: HashMap<WasmFuncToken, Func>,
    func_token_keys: HashMap<String, WasmFuncToken>,
    next_func_token: WasmFuncToken,
}

impl WasmHostState {
    pub fn host_func_count(&self) -> usize {
        self.host_funcs.len()
    }

    pub fn func_token_count(&self) -> usize {
        self.func_tokens.len()
    }
}

fn externref_for_token<C>(ctx: &mut C, token: u32) -> ExternRef
where
    C: AsContextMut<Data = WasmHostState>,
{
    if let Some(&existing) = ctx.as_context().data().externrefs.get(&token) {
        return existing;
    }
    let reference = ExternRef::new(&mut *ctx, token);
    ctx.as_context_mut()
        .data_mut()
        .externrefs
        .insert(token, reference);
    reference
}

fn wasm_to_val<C>(ctx: &mut C, value: WasmValue) -> Val
where
    C: AsContextMut<Data = WasmHostState>,
{
    match value {
        WasmValue::I32(v) => Val::I32(v),
        WasmValue::I64(v) => Val::I64(v),
        WasmValue::F32(v) => Val::from(v),
        WasmValue::F64(v) => Val::from(v),
        WasmValue::ExternRef(None) => Val::ExternRef(Nullable::Null),
        WasmValue::ExternRef(Some(token)) => {
            Val::ExternRef(Nullable::Val(externref_for_token(ctx, token)))
        }
    }
}

fn val_to_wasm(ctx: StoreContext<'_, WasmHostState>, val: &Val) -> Result<WasmValue, String> {
    match val {
        Val::I32(v) => Ok(WasmValue::I32(*v)),
        Val::I64(v) => Ok(WasmValue::I64(*v)),
        Val::F32(v) => Ok(WasmValue::F32(v.to_float())),
        Val::F64(v) => Ok(WasmValue::F64(v.to_float())),
        Val::ExternRef(nullable) => match nullable.val() {
            None => Ok(WasmValue::ExternRef(None)),
            Some(reference) => {
                let data = reference.data(ctx);
                let token = data
                    .downcast_ref::<u32>()
                    .copied()
                    .ok_or_else(|| "externref does not carry a u32 token".to_string())?;
                Ok(WasmValue::ExternRef(Some(token)))
            }
        },
        other => Err(format!("unsupported Wasm value at JS boundary: {other:?}")),
    }
}

fn externref_ref_from_value<C>(ctx: &mut C, value: WasmValue) -> Result<Ref, String>
where
    C: AsContextMut<Data = WasmHostState>,
{
    match value {
        WasmValue::ExternRef(None) => Ok(Ref::Extern(Nullable::Null)),
        WasmValue::ExternRef(Some(token)) => Ok(Ref::Extern(Nullable::Val(externref_for_token(
            ctx, token,
        )))),
        other => Err(format!("expected externref value, got {other:?}")),
    }
}

/// Intern a `wasmi::Func` as a host-visible funcref token (stable for the
/// lifetime of the store, so the same function always maps to the same id).
fn intern_func_token_in<C>(ctx: &mut C, func: Func) -> Result<WasmFuncToken, String>
where
    C: AsContextMut<Data = WasmHostState>,
{
    // `Func` is a transparent handle; its Debug form is its unique arena key
    // (store id + handle), matching how memories/globals/tables are interned.
    let key = format!("{func:?}");
    let existing = {
        let ctx_ref = ctx.as_context();
        ctx_ref.data().func_token_keys.get(&key).copied()
    };
    if let Some(token) = existing {
        return Ok(token);
    }
    if ctx.as_context().data().func_tokens.len() >= MAX_FUNC_TOKENS {
        return Err(format!("funcref token limit reached ({MAX_FUNC_TOKENS})"));
    }
    let mut ctx_mut = ctx.as_context_mut();
    let state = ctx_mut.data_mut();
    let mut token = state.next_func_token.max(1);
    while state.func_tokens.contains_key(&token) {
        token = token.wrapping_add(1).max(1);
    }
    state.next_func_token = token.wrapping_add(1).max(1);
    state.func_tokens.insert(token, func);
    state.func_token_keys.insert(key, token);
    Ok(token)
}

fn func_lookup_token_in<C>(ctx: &C, token: WasmFuncToken) -> Result<Func, String>
where
    C: AsContext<Data = WasmHostState>,
{
    ctx.as_context()
        .data()
        .func_tokens
        .get(&token)
        .copied()
        .ok_or_else(|| format!("unknown funcref token {token}"))
}

fn func_ref_from_token_in<C>(ctx: &C, token: Option<WasmFuncToken>) -> Result<Ref, String>
where
    C: AsContext<Data = WasmHostState>,
{
    match token {
        None => Ok(Ref::Func(Nullable::Null)),
        Some(token) => func_lookup_token_in(ctx, token).map(|func| Ref::Func(Nullable::Val(func))),
    }
}

fn table_get_func_in<C>(
    ctx: &mut C,
    id: WasmId,
    index: u32,
) -> Result<Option<WasmFuncToken>, String>
where
    C: AsContextMut<Data = WasmHostState>,
{
    let table = table_lookup_in(ctx, id)?;
    let ty = table.ty(ctx.as_context());
    if ty.element() != RefType::Func {
        return Err("table.get (funcref) is only supported for funcref tables".to_string());
    }
    let Some(reference) = table.get(ctx.as_context(), u64::from(index)) else {
        return Err(format!("table index {index} out of bounds"));
    };
    match reference {
        Ref::Func(Nullable::Null) => Ok(None),
        Ref::Func(Nullable::Val(func)) => intern_func_token_in(ctx, func).map(Some),
        Ref::Extern(_) => Err("table element is not a funcref".to_string()),
    }
}

fn table_set_func_in<C>(
    ctx: &mut C,
    id: WasmId,
    index: u32,
    token: Option<WasmFuncToken>,
) -> Result<(), String>
where
    C: AsContextMut<Data = WasmHostState>,
{
    let table = table_lookup_in(ctx, id)?;
    let ty = table.ty(ctx.as_context());
    if ty.element() != RefType::Func {
        return Err("table.set (funcref) is only supported for funcref tables".to_string());
    }
    let reference = func_ref_from_token_in(ctx, token)?;
    table
        .set(&mut *ctx, u64::from(index), reference)
        .map_err(|e| format!("table set: {e}"))
}

fn table_grow_func_in<C>(
    ctx: &mut C,
    id: WasmId,
    delta: u32,
    init: Option<WasmFuncToken>,
) -> Result<u32, String>
where
    C: AsContextMut<Data = WasmHostState>,
{
    let table = table_lookup_in(ctx, id)?;
    let ty = table.ty(ctx.as_context());
    if ty.element() != RefType::Func {
        return Err("table.grow (funcref) is only supported for funcref tables".to_string());
    }
    let old = table.size(ctx.as_context());
    let new_len = old
        .checked_add(u64::from(delta))
        .ok_or_else(|| "table grow overflow".to_string())?;
    if new_len > u64::from(MAX_TABLE_ELEMENTS) {
        return Err(format!(
            "table grow exceeds cap {MAX_TABLE_ELEMENTS} elements"
        ));
    }
    let init_ref = func_ref_from_token_in(ctx, init)?;
    if delta == 0 {
        return u32::try_from(old).map_err(|_| format!("table size {old} exceeds u32"));
    }
    let prev = table
        .grow(&mut *ctx, u64::from(delta), init_ref)
        .map_err(|e| format!("table grow: {e}"))?;
    u32::try_from(prev).map_err(|_| format!("table size {prev} exceeds u32"))
}

fn val_type_to_wasm(ty: ValType) -> WasmValType {
    match ty {
        ValType::I32 => WasmValType::I32,
        ValType::I64 => WasmValType::I64,
        ValType::F32 => WasmValType::F32,
        ValType::F64 => WasmValType::F64,
        ValType::V128 => WasmValType::V128,
        ValType::FuncRef => WasmValType::FuncRef,
        ValType::ExternRef => WasmValType::ExternRef,
    }
}

fn func_type_to_wasm(ty: &FuncType) -> WasmFuncType {
    WasmFuncType {
        params: ty.params().iter().copied().map(val_type_to_wasm).collect(),
        results: ty.results().iter().copied().map(val_type_to_wasm).collect(),
    }
}

fn global_type_to_wasm(ty: &GlobalType) -> WasmGlobalType {
    WasmGlobalType {
        value_type: val_type_to_wasm(ty.content()),
        mutable: ty.mutability().is_mut(),
    }
}

fn ref_type_to_wasm(ty: RefType) -> WasmValType {
    match ty {
        RefType::Func => WasmValType::FuncRef,
        RefType::Extern => WasmValType::ExternRef,
    }
}

fn table_type_to_wasm(ty: &TableType) -> WasmTableType {
    WasmTableType {
        element: ref_type_to_wasm(ty.element()),
        min: ty.minimum(),
        max: ty.maximum(),
    }
}

/// True when `bytes` is valid Wasm binary according to this engine's config.
/// Does not allocate instances/stores or initialize any lazy runtime.
pub fn validate(bytes: &[u8]) -> bool {
    validate_detailed(bytes).is_ok()
}

/// Validate Wasm bytes and return a diagnostic when invalid or too large.
pub fn validate_detailed(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() > MAX_MODULE_BYTES {
        return Err(format!(
            "module too large: {} bytes > {MAX_MODULE_BYTES}",
            bytes.len()
        ));
    }
    let engine = Engine::default();
    Module::validate(&engine, bytes).map_err(|e| format!("invalid wasm module: {e}"))
}

pub struct WasmRuntime {
    engine: Engine,
    store: Store<WasmHostState>,
    modules: HashMap<WasmId, Module>,
    next_module_id: WasmId,
    instances: HashMap<WasmId, Instance>,
    export_info: HashMap<WasmId, Vec<WasmExportInfo>>,
    next_instance_id: WasmId,
    /// Host function trampoline ids registered while instantiating each
    /// instance, removed again on `drop_instance` / failed instantiation.
    instance_host_funcs: HashMap<WasmId, Vec<u64>>,
    /// Interned funcref tokens for each instance's function imports.
    import_func_tokens: HashMap<WasmId, HashMap<(String, String), WasmFuncToken>>,
}

impl WasmRuntime {
    pub fn new() -> Self {
        let engine = Engine::default();
        let limits = StoreLimitsBuilder::new()
            .memory_size(MAX_MEMORY_PAGES as usize * 65536)
            .table_elements(MAX_TABLE_ELEMENTS as usize)
            .build();
        let mut store = Store::new(
            &engine,
            WasmHostState {
                limiter: limits,
                host_funcs: HashMap::new(),
                next_host_func_id: 1,
                externrefs: HashMap::new(),
                memories: HashMap::new(),
                memory_keys: HashMap::new(),
                next_memory_id: 1,
                globals: HashMap::new(),
                global_keys: HashMap::new(),
                next_global_id: 1,
                tables: HashMap::new(),
                table_keys: HashMap::new(),
                next_table_id: 1,
                func_tokens: HashMap::new(),
                func_token_keys: HashMap::new(),
                next_func_token: 1,
            },
        );
        store.limiter(|state| &mut state.limiter);
        Self {
            engine,
            store,
            modules: HashMap::new(),
            next_module_id: 1,
            instances: HashMap::new(),
            export_info: HashMap::new(),
            next_instance_id: 1,
            instance_host_funcs: HashMap::new(),
            import_func_tokens: HashMap::new(),
        }
    }

    pub fn validate(&self, bytes: &[u8]) -> bool {
        if bytes.len() > MAX_MODULE_BYTES {
            return false;
        }
        Module::validate(&self.engine, bytes).is_ok()
    }

    /// Validate Wasm bytes and return the validator's diagnostic on failure.
    pub fn validate_detailed(&self, bytes: &[u8]) -> Result<(), String> {
        if bytes.len() > MAX_MODULE_BYTES {
            return Err(format!(
                "module too large: {} bytes > {MAX_MODULE_BYTES}",
                bytes.len()
            ));
        }
        Module::validate(&self.engine, bytes)
            .map_err(|e| format!("invalid wasm module: {e}"))
    }

    pub fn module_count(&self) -> usize {
        self.modules.len()
    }

    pub fn instance_count(&self) -> usize {
        self.instances.len()
    }

    pub fn memory_count(&self) -> usize {
        self.store.data().memories.len()
    }

    pub fn compile(&mut self, bytes: &[u8]) -> Result<WasmId, String> {
        if bytes.len() > MAX_MODULE_BYTES {
            return Err(format!(
                "module too large: {} bytes > {MAX_MODULE_BYTES}",
                bytes.len()
            ));
        }
        if self.modules.len() >= MAX_MODULES {
            return Err(format!("module limit reached ({MAX_MODULES})"));
        }
        let module = Module::new(&self.engine, bytes)
            .map_err(|e| format!("compile module: {e}"))?;
        let id = self.next_module_id.max(1);
        self.next_module_id = id.saturating_add(1).max(1);
        self.modules.insert(id, module);
        Ok(id)
    }

    fn register_host_func(&mut self, func: WasmHostFunc) -> u64 {
        let state = self.store.data_mut();
        let id = state.next_host_func_id.max(1);
        state.next_host_func_id = id.saturating_add(1).max(1);
        state.host_funcs.insert(id, func);
        id
    }

    pub fn instantiate(
        &mut self,
        module_id: WasmId,
        imports: &WasmImports,
    ) -> Result<WasmId, String> {
        if self.instances.len() >= MAX_INSTANCES {
            return Err(format!("instance limit reached ({MAX_INSTANCES})"));
        }
        let module = self
            .modules
            .get(&module_id)
            .cloned()
            .ok_or_else(|| format!("unknown module id {module_id}"))?;
        let mut linker: Linker<WasmHostState> = Linker::new(&self.engine);
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let mut registered_host_funcs: Vec<u64> = Vec::new();
        let mut import_func_tokens: HashMap<(String, String), WasmFuncToken> =
            HashMap::new();
        let attempt: Result<(Instance, Vec<WasmExportInfo>), String> = (|| {
            for import in module.imports() {
                let key = (import.module().to_string(), import.name().to_string());
                if !seen.insert(key.clone()) {
                    continue;
                }
                match import.ty() {
                    ExternType::Func(func_ty) => {
                        let Some(callback) = imports.functions.get(&key).cloned() else {
                            return Err(format!(
                                "missing function import {}.{}",
                                key.0, key.1
                            ));
                        };
                        let func_id = self.register_host_func(callback);
                        registered_host_funcs.push(func_id);
                        let result_types: Vec<ValType> = func_ty.results().to_vec();
                        let expected_results = result_types.clone();
                        let func = Func::new(
                            &mut self.store,
                            func_ty.clone(),
                            move |mut caller, params, results| {
                                let Some(cb) = caller
                                    .data()
                                    .host_funcs
                                    .get(&func_id)
                                    .cloned()
                                else {
                                    return Err(Error::new("host function missing"));
                                };
                                let mut args = Vec::with_capacity(params.len());
                                for param in params {
                                    args.push(
                                        val_to_wasm(caller.as_context(), param)
                                            .map_err(Error::new)?,
                                    );
                                }
                                let outcome = {
                                    let _guard = CallerGuard::install(&mut caller);
                                    let mut ctx = WasmCallerCtx {
                                        caller: &mut caller,
                                    };
                                    cb(&args, &mut ctx)
                                }
                                .map_err(Error::new)?;
                                if outcome.len() != expected_results.len() {
                                    return Err(Error::new(format!(
                                        "host function result count mismatch: got {}, expected {}",
                                        outcome.len(),
                                        expected_results.len()
                                    )));
                                }
                                for (index, value) in outcome.into_iter().enumerate() {
                                    let val = wasm_to_val(&mut caller, value);
                                    if val.ty() != expected_results[index] {
                                        return Err(Error::new(format!(
                                            "host function result type mismatch at {index}"
                                        )));
                                    }
                                    results[index] = val;
                                }
                                Ok(())
                            },
                        );
                        linker
                            .define(&key.0, &key.1, Extern::Func(func))
                            .map_err(|e| {
                                format!("define function import {}.{}: {e}", key.0, key.1)
                            })?;
                        let token = intern_func_token_in(&mut self.store, func)?;
                        import_func_tokens.insert(key.clone(), token);
                    }
                    ExternType::Memory(_) => {
                        let Some(&id) = imports.memories.get(&key) else {
                            return Err(format!("missing memory import {}.{}", key.0, key.1));
                        };
                        let Some(&memory) = self.store.data().memories.get(&id) else {
                            return Err(format!(
                                "unknown host memory id {id} for {}.{}",
                                key.0, key.1
                            ));
                        };
                        linker
                            .define(&key.0, &key.1, Extern::Memory(memory))
                            .map_err(|e| {
                                format!("define memory import {}.{}: {e}", key.0, key.1)
                            })?;
                    }
                    ExternType::Global(_) => {
                        let Some(&id) = imports.globals.get(&key) else {
                            return Err(format!("missing global import {}.{}", key.0, key.1));
                        };
                        let Some(&global) = self.store.data().globals.get(&id) else {
                            return Err(format!(
                                "unknown host global id {id} for {}.{}",
                                key.0, key.1
                            ));
                        };
                        linker
                            .define(&key.0, &key.1, Extern::Global(global))
                            .map_err(|e| {
                                format!("define global import {}.{}: {e}", key.0, key.1)
                            })?;
                    }
                    ExternType::Table(_) => {
                        let Some(&id) = imports.tables.get(&key) else {
                            return Err(format!("missing table import {}.{}", key.0, key.1));
                        };
                        let Some(&table) = self.store.data().tables.get(&id) else {
                            return Err(format!(
                                "unknown host table id {id} for {}.{}",
                                key.0, key.1
                            ));
                        };
                        linker
                            .define(&key.0, &key.1, Extern::Table(table))
                            .map_err(|e| {
                                format!("define table import {}.{}: {e}", key.0, key.1)
                            })?;
                    }
                }
            }
            let instance = linker
                .instantiate_and_start(&mut self.store, &module)
                .map_err(|e| format!("instantiate: {e}"))?;
            // Collect raw exports first so we can intern memories/globals/tables.
            let raw_exports: Vec<(String, Extern)> = instance
                .exports(&self.store)
                .map(|export| (export.name().to_string(), export.into_extern()))
                .collect();
            let mut infos = Vec::with_capacity(raw_exports.len());
            for (name, ext) in raw_exports {
                match ext {
                    Extern::Func(func) => {
                        let ty = func.ty(&self.store);
                        infos.push(WasmExportInfo {
                            name,
                            kind: WasmExportKind::Func,
                            func_type: Some(func_type_to_wasm(&ty)),
                            global_type: None,
                            table_type: None,
                            id: None,
                        });
                    }
                    Extern::Memory(memory) => {
                        let id = self.intern_memory(memory)?;
                        infos.push(WasmExportInfo {
                            name,
                            kind: WasmExportKind::Memory,
                            func_type: None,
                            global_type: None,
                            table_type: None,
                            id: Some(id),
                        });
                    }
                    Extern::Global(global) => {
                        let ty = global.ty(&self.store);
                        let id = self.intern_global(global)?;
                        infos.push(WasmExportInfo {
                            name,
                            kind: WasmExportKind::Global,
                            func_type: None,
                            global_type: Some(global_type_to_wasm(&ty)),
                            table_type: None,
                            id: Some(id),
                        });
                    }
                    Extern::Table(table) => {
                        let ty = table.ty(&self.store);
                        let id = self.intern_table(table)?;
                        infos.push(WasmExportInfo {
                            name,
                            kind: WasmExportKind::Table,
                            func_type: None,
                            global_type: None,
                            table_type: Some(table_type_to_wasm(&ty)),
                            id: Some(id),
                        });
                    }
                }
            }
            Ok((instance, infos))
        })();
        let (instance, infos) = match attempt {
            Ok(result) => result,
            Err(err) => {
                // Failed instantiation (including a trapping start function)
                // must not leak registered host callback closures.
                let state = self.store.data_mut();
                for func_id in registered_host_funcs {
                    state.host_funcs.remove(&func_id);
                }
                return Err(err);
            }
        };
        let instance_id = self.next_instance_id.max(1);
        self.next_instance_id = instance_id.saturating_add(1).max(1);
        self.instances.insert(instance_id, instance);
        self.export_info.insert(instance_id, infos);
        if !registered_host_funcs.is_empty() {
            self.instance_host_funcs
                .insert(instance_id, registered_host_funcs);
        }
        if !import_func_tokens.is_empty() {
            self.import_func_tokens
                .insert(instance_id, import_func_tokens);
        }
        Ok(instance_id)
    }

    pub fn exports(&self, instance_id: WasmId) -> Vec<WasmExportInfo> {
        self.export_info
            .get(&instance_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Export metadata for a compiled module before any instance exists.
    /// Host ids are `None` because no instance has interned its externals yet.
    pub fn module_exports(&self, module_id: WasmId) -> Result<Vec<WasmExportInfo>, String> {
        let module = self
            .modules
            .get(&module_id)
            .ok_or_else(|| format!("unknown module id {module_id}"))?;
        let mut exports = Vec::new();
        for export in module.exports() {
            let (kind, func_type, global_type, table_type) = match export.ty() {
                ExternType::Func(ty) => (
                    WasmExportKind::Func,
                    Some(func_type_to_wasm(ty)),
                    None,
                    None,
                ),
                ExternType::Memory(_) => (WasmExportKind::Memory, None, None, None),
                ExternType::Global(ty) => (
                    WasmExportKind::Global,
                    None,
                    Some(global_type_to_wasm(ty)),
                    None,
                ),
                ExternType::Table(ty) => (
                    WasmExportKind::Table,
                    None,
                    None,
                    Some(table_type_to_wasm(ty)),
                ),
            };
            exports.push(WasmExportInfo {
                name: export.name().to_string(),
                kind,
                func_type,
                global_type,
                table_type,
                id: None,
            });
        }
        Ok(exports)
    }

    /// Describe all imports required by a compiled module.
    pub fn module_imports(&self, module_id: WasmId) -> Result<Vec<WasmImportInfo>, String> {
        let module = self
            .modules
            .get(&module_id)
            .ok_or_else(|| format!("unknown module id {module_id}"))?;
        let mut imports = Vec::new();
        for import in module.imports() {
            let (kind, func_type, global_type, limits, table_type) = match import.ty() {
                ExternType::Func(ty) => (
                    WasmImportKind::Func,
                    Some(func_type_to_wasm(ty)),
                    None,
                    None,
                    None,
                ),
                ExternType::Memory(ty) => (
                    WasmImportKind::Memory,
                    None,
                    None,
                    Some(WasmLimits {
                        min: ty.minimum(),
                        max: ty.maximum(),
                    }),
                    None,
                ),
                ExternType::Global(ty) => (
                    WasmImportKind::Global,
                    None,
                    Some(global_type_to_wasm(ty)),
                    None,
                    None,
                ),
                ExternType::Table(ty) => (
                    WasmImportKind::Table,
                    None,
                    None,
                    Some(WasmLimits {
                        min: ty.minimum(),
                        max: ty.maximum(),
                    }),
                    Some(table_type_to_wasm(ty)),
                ),
            };
            imports.push(WasmImportInfo {
                module: import.module().to_string(),
                name: import.name().to_string(),
                kind,
                func_type,
                global_type,
                limits,
                table_type,
            });
        }
        Ok(imports)
    }

    pub fn export_memory_id(&self, instance_id: WasmId, export_name: &str) -> Option<WasmId> {
        self.export_id_of_kind(instance_id, export_name, WasmExportKind::Memory)
    }

    pub fn export_global_id(&self, instance_id: WasmId, export_name: &str) -> Option<WasmId> {
        self.export_id_of_kind(instance_id, export_name, WasmExportKind::Global)
    }

    pub fn export_table_id(&self, instance_id: WasmId, export_name: &str) -> Option<WasmId> {
        self.export_id_of_kind(instance_id, export_name, WasmExportKind::Table)
    }

    fn export_id_of_kind(
        &self,
        instance_id: WasmId,
        export_name: &str,
        kind: WasmExportKind,
    ) -> Option<WasmId> {
        self.export_info.get(&instance_id)?.iter().find_map(|info| {
            (info.kind == kind && info.name == export_name)
                .then_some(info.id)
                .flatten()
        })
    }

    pub fn call(
        &mut self,
        instance_id: WasmId,
        export_name: &str,
        args: &[WasmValue],
    ) -> Result<Vec<WasmValue>, String> {
        let Some(&instance) = self.instances.get(&instance_id) else {
            return Err(format!("unknown instance id {instance_id}"));
        };
        let Some(func) = instance.get_func(&self.store, export_name) else {
            return Err(format!(
                "export '{export_name}' is not a function on instance {instance_id}"
            ));
        };
        let ty = func.ty(&self.store);
        if args.len() != ty.params().len() {
            return Err(format!(
                "argument count mismatch for '{export_name}': got {}, expected {}",
                args.len(),
                ty.params().len()
            ));
        }
        for (index, (arg, expected)) in args.iter().zip(ty.params().iter()).enumerate() {
            let actual = wasm_value_type(arg);
            let expected = val_type_to_wasm(*expected);
            if actual != expected {
                return Err(format!(
                    "argument type mismatch for '{export_name}' at {index}: got {actual:?}, expected {expected:?}"
                ));
            }
        }
        let mut inputs = Vec::with_capacity(args.len());
        for arg in args.iter().copied() {
            inputs.push(wasm_to_val(&mut self.store, arg));
        }
        let mut outputs: Vec<Val> = ty
            .results()
            .iter()
            .copied()
            .map(Val::default_for_ty)
            .collect();
        func.call(&mut self.store, &inputs, &mut outputs)
            .map_err(|e| format!("wasm call '{export_name}': {e}"))?;
        let mut results = Vec::with_capacity(outputs.len());
        for output in &outputs {
            results.push(val_to_wasm(self.store.as_context(), output)?);
        }
        Ok(results)
    }

    /// Call an exported function by host token (for example a function fetched
    /// from a `funcref` table with [`table_get_func`](Self::table_get_func)).
    pub fn call_func_token(
        &mut self,
        token: WasmFuncToken,
        args: &[WasmValue],
    ) -> Result<Vec<WasmValue>, String> {
        let func = func_lookup_token_in(&self.store, token)?;
        call_func_with_prefix(&mut self.store, func, args, "funcref", "wasm call")
    }

    /// Signature of a function referred to by a funcref token.
    pub fn func_type_for_token(&self, token: WasmFuncToken) -> Result<WasmFuncType, String> {
        let func = func_lookup_token_in(&self.store, token)?;
        Ok(func_type_to_wasm(&func.ty(&self.store)))
    }

    /// Intern (or look up) the funcref token for an exported function.
    /// Useful for storing exported Wasm functions in `funcref` tables.
    pub fn func_token_for_export(
        &mut self,
        instance_id: WasmId,
        export_name: &str,
    ) -> Result<WasmFuncToken, String> {
        let Some(&instance) = self.instances.get(&instance_id) else {
            return Err(format!("unknown instance id {instance_id}"));
        };
        let Some(func) = instance.get_func(&self.store, export_name) else {
            return Err(format!(
                "export '{export_name}' is not a function on instance {instance_id}"
            ));
        };
        intern_func_token_in(&mut self.store, func)
    }

    /// Interned funcref token for a function imported by an instance (the
    /// host trampoline created for `module.name`).
    pub fn func_token_for_import(
        &self,
        instance_id: WasmId,
        module: &str,
        name: &str,
    ) -> Result<WasmFuncToken, String> {
        self.import_func_tokens
            .get(&instance_id)
            .and_then(|map| map.get(&(module.to_string(), name.to_string())))
            .copied()
            .ok_or_else(|| {
                format!("no function import {module}.{name} on instance {instance_id}")
            })
    }

    /// Number of registered host-function trampoline closures (diagnostics).
    pub fn host_func_count(&self) -> usize {
        self.store.data().host_func_count()
    }

    /// Number of interned funcref tokens (diagnostics).
    pub fn func_token_count(&self) -> usize {
        self.store.data().func_token_count()
    }

    pub fn drop_instance(&mut self, instance_id: WasmId) -> Result<(), String> {
        match self.instances.remove(&instance_id) {
            Some(_) => {
                self.export_info.remove(&instance_id);
                self.import_func_tokens.remove(&instance_id);
                if let Some(func_ids) = self.instance_host_funcs.remove(&instance_id) {
                    let state = self.store.data_mut();
                    for func_id in func_ids {
                        state.host_funcs.remove(&func_id);
                    }
                }
                Ok(())
            }
            None => Err(format!("unknown instance id {instance_id}")),
        }
    }

    pub fn drop_module(&mut self, module_id: WasmId) -> Result<(), String> {
        if self.modules.remove(&module_id).is_some() {
            Ok(())
        } else {
            Err(format!("unknown module id {module_id}"))
        }
    }

    pub fn create_memory(
        &mut self,
        initial_pages: u32,
        maximum_pages: Option<u32>,
    ) -> Result<WasmId, String> {
        if self.store.data().memories.len() >= MAX_MEMORIES {
            return Err(format!("memory limit reached ({MAX_MEMORIES})"));
        }
        if initial_pages > MAX_MEMORY_PAGES {
            return Err(format!(
                "initial memory pages {initial_pages} exceeds cap {MAX_MEMORY_PAGES}"
            ));
        }
        if let Some(max) = maximum_pages {
            if max > MAX_MEMORY_PAGES {
                return Err(format!(
                    "maximum memory pages {max} exceeds cap {MAX_MEMORY_PAGES}"
                ));
            }
            if max < initial_pages {
                return Err(format!(
                    "maximum memory pages {max} is less than initial {initial_pages}"
                ));
            }
        }
        let ty = MemoryType::new(initial_pages, maximum_pages);
        let memory =
            Memory::new(&mut self.store, ty).map_err(|e| format!("create memory: {e}"))?;
        self.intern_memory(memory)
    }

    fn intern_memory(&mut self, memory: Memory) -> Result<WasmId, String> {
        let key = format!("{memory:?}");
        if let Some(&id) = self.store.data().memory_keys.get(&key) {
            return Ok(id);
        }
        if self.store.data().memories.len() >= MAX_MEMORIES {
            return Err(format!("memory limit reached ({MAX_MEMORIES})"));
        }
        let state = self.store.data_mut();
        let id = state.next_memory_id.max(1);
        state.next_memory_id = id.saturating_add(1).max(1);
        state.memories.insert(id, memory);
        state.memory_keys.insert(key, id);
        Ok(id)
    }

    pub fn memory_pages(&self, id: WasmId) -> Result<u32, String> {
        memory_pages_in(&self.store, id)
    }

    pub fn memory_read(
        &self,
        id: WasmId,
        offset: usize,
        len: usize,
    ) -> Result<Vec<u8>, String> {
        memory_read_in(&self.store, id, offset, len)
    }

    pub fn memory_write(
        &mut self,
        id: WasmId,
        offset: usize,
        data: &[u8],
    ) -> Result<(), String> {
        memory_write_in(&mut self.store, id, offset, data)
    }

    /// Grow `memory` by `delta_pages`, returning the **previous page count**
    /// (matching `WebAssembly.Memory.prototype.grow`). Errors if the cap/max is exceeded.
    pub fn memory_grow(&mut self, id: WasmId, delta_pages: u32) -> Result<u32, String> {
        memory_grow_in(&mut self.store, id, delta_pages)
    }

    /// Current byte length of a memory (`pages * 65536`).
    pub fn memory_size_bytes(&self, id: WasmId) -> Result<usize, String> {
        memory_size_bytes_in(&self.store, id)
    }

    /// Read the entire memory into a new byte vector.
    pub fn memory_read_all(&self, id: WasmId) -> Result<Vec<u8>, String> {
        let size = self.memory_size_bytes(id)?;
        self.memory_read(id, 0, size)
    }

    /// Replace the entire memory contents. `data.len()` must equal
    /// `memory_size_bytes(id)` (use `memory_write` for partial writes).
    pub fn memory_write_all(&mut self, id: WasmId, data: &[u8]) -> Result<(), String> {
        let size = self.memory_size_bytes(id)?;
        if data.len() != size {
            return Err(format!(
                "memory write_all length mismatch: got {}, memory has {size} bytes",
                data.len()
            ));
        }
        self.memory_write(id, 0, data)
    }

    pub fn create_global(
        &mut self,
        value: WasmValue,
        mutable: bool,
    ) -> Result<WasmId, String> {
        if self.store.data().globals.len() >= MAX_GLOBALS {
            return Err(format!("global limit reached ({MAX_GLOBALS})"));
        }
        let mutability = if mutable {
            Mutability::Var
        } else {
            Mutability::Const
        };
        let initial = wasm_to_val(&mut self.store, value);
        let global = Global::new(&mut self.store, initial, mutability);
        self.intern_global(global)
    }

    fn intern_global(&mut self, global: Global) -> Result<WasmId, String> {
        let key = format!("{global:?}");
        if let Some(&id) = self.store.data().global_keys.get(&key) {
            return Ok(id);
        }
        if self.store.data().globals.len() >= MAX_GLOBALS {
            return Err(format!("global limit reached ({MAX_GLOBALS})"));
        }
        let state = self.store.data_mut();
        let id = state.next_global_id.max(1);
        state.next_global_id = id.saturating_add(1).max(1);
        state.globals.insert(id, global);
        state.global_keys.insert(key, id);
        Ok(id)
    }

    pub fn global_get(&self, id: WasmId) -> Result<WasmValue, String> {
        global_get_in(&self.store, id)
    }

    pub fn global_set(&mut self, id: WasmId, value: WasmValue) -> Result<(), String> {
        global_set_in(&mut self.store, id, value)
    }

    /// Create a nullable `funcref` table.
    pub fn create_table(
        &mut self,
        minimum: u32,
        maximum: Option<u32>,
    ) -> Result<WasmId, String> {
        self.create_table_with_type(WasmValType::FuncRef, minimum, maximum)
    }

    /// Create a nullable `externref` table (used by wasm-bindgen externref tables).
    pub fn create_externref_table(
        &mut self,
        minimum: u32,
        maximum: Option<u32>,
    ) -> Result<WasmId, String> {
        self.create_table_with_type(WasmValType::ExternRef, minimum, maximum)
    }

    /// Create a nullable table with the given element type (`FuncRef` or `ExternRef`).
    pub fn create_table_with_type(
        &mut self,
        element: WasmValType,
        minimum: u32,
        maximum: Option<u32>,
    ) -> Result<WasmId, String> {
        let ref_type = match element {
            WasmValType::FuncRef => RefType::Func,
            WasmValType::ExternRef => RefType::Extern,
            other => {
                return Err(format!("unsupported table element type {other:?}"));
            }
        };
        if self.store.data().tables.len() >= MAX_TABLES {
            return Err(format!("table limit reached ({MAX_TABLES})"));
        }
        if minimum > MAX_TABLE_ELEMENTS {
            return Err(format!(
                "table minimum {minimum} exceeds cap {MAX_TABLE_ELEMENTS}"
            ));
        }
        if let Some(max) = maximum {
            if max > MAX_TABLE_ELEMENTS {
                return Err(format!(
                    "table maximum {max} exceeds cap {MAX_TABLE_ELEMENTS}"
                ));
            }
            if max < minimum {
                return Err(format!(
                    "table maximum {max} is less than minimum {minimum}"
                ));
            }
        }
        let ty = TableType::new(ref_type, minimum, maximum);
        let table = Table::new(&mut self.store, ty, Ref::default_for_ty(ref_type))
            .map_err(|e| format!("create table: {e}"))?;
        self.intern_table(table)
    }

    fn intern_table(&mut self, table: Table) -> Result<WasmId, String> {
        let key = format!("{table:?}");
        if let Some(&id) = self.store.data().table_keys.get(&key) {
            return Ok(id);
        }
        if self.store.data().tables.len() >= MAX_TABLES {
            return Err(format!("table limit reached ({MAX_TABLES})"));
        }
        let state = self.store.data_mut();
        let id = state.next_table_id.max(1);
        state.next_table_id = id.saturating_add(1).max(1);
        state.tables.insert(id, table);
        state.table_keys.insert(key, id);
        Ok(id)
    }

    pub fn table_type(&self, id: WasmId) -> Result<WasmTableType, String> {
        let table = table_lookup_in(&self.store, id)?;
        let ty = table.ty(&self.store);
        Ok(table_type_to_wasm(&ty))
    }

    pub fn table_len(&self, id: WasmId) -> Result<u32, String> {
        table_len_in(&self.store, id)
    }

    pub fn table_size(&self, id: WasmId) -> Result<u32, String> {
        self.table_len(id)
    }

    /// Grow an `externref` table by `delta`, filling new slots with `init`.
    /// Returns the **previous table length**. Funcref tables return an error.
    pub fn table_grow(
        &mut self,
        id: WasmId,
        delta: u32,
        init: WasmValue,
    ) -> Result<u32, String> {
        table_grow_in(&mut self.store, id, delta, init)
    }

    pub fn table_get(&self, id: WasmId, index: u32) -> Result<WasmValue, String> {
        table_get_in(&self.store, id, index)
    }

    pub fn table_set(
        &mut self,
        id: WasmId,
        index: u32,
        value: &WasmValue,
    ) -> Result<(), String> {
        table_set_in(&mut self.store, id, index, value)
    }

    // ----- funcref table host API (token-based) -----

    /// Read a `funcref` table slot: `Ok(None)` means Wasm `null`, `Ok(Some(token))`
    /// is an interned function token callable with [`call_func_token`](Self::call_func_token).
    pub fn table_get_func(
        &mut self,
        id: WasmId,
        index: u32,
    ) -> Result<Option<WasmFuncToken>, String> {
        table_get_func_in(&mut self.store, id, index)
    }

    /// Write a `funcref` table slot (`None` stores Wasm `null`).
    pub fn table_set_func(
        &mut self,
        id: WasmId,
        index: u32,
        token: Option<WasmFuncToken>,
    ) -> Result<(), String> {
        table_set_func_in(&mut self.store, id, index, token)
    }

    /// Grow a `funcref` table by `delta`, filling new slots with `init`
    /// (`None` = null). Returns the previous table length.
    pub fn table_grow_func(
        &mut self,
        id: WasmId,
        delta: u32,
        init: Option<WasmFuncToken>,
    ) -> Result<u32, String> {
        table_grow_func_in(&mut self.store, id, delta, init)
    }

    // ----- explicit resource release (GC hooks for JS wrappers) -----

    /// Release a host/program memory id. Existing Wasm instances that still
    /// reference it keep working; later host calls using `id` are rejected.
    pub fn release_memory(&mut self, id: WasmId) -> Result<(), String> {
        let state = self.store.data_mut();
        if state.memories.remove(&id).is_some() {
            state.memory_keys.retain(|_, mapped| *mapped != id);
            Ok(())
        } else {
            Err(format!("unknown memory id {id}"))
        }
    }

    /// Release a host/program global id.
    pub fn release_global(&mut self, id: WasmId) -> Result<(), String> {
        let state = self.store.data_mut();
        if state.globals.remove(&id).is_some() {
            state.global_keys.retain(|_, mapped| *mapped != id);
            Ok(())
        } else {
            Err(format!("unknown global id {id}"))
        }
    }

    /// Release a host/program table id.
    pub fn release_table(&mut self, id: WasmId) -> Result<(), String> {
        let state = self.store.data_mut();
        if state.tables.remove(&id).is_some() {
            state.table_keys.retain(|_, mapped| *mapped != id);
            Ok(())
        } else {
            Err(format!("unknown table id {id}"))
        }
    }
}

fn memory_lookup_in<C>(ctx: &C, id: WasmId) -> Result<Memory, String>
where
    C: AsContext<Data = WasmHostState>,
{
    ctx.as_context()
        .data()
        .memories
        .get(&id)
        .copied()
        .ok_or_else(|| format!("unknown memory id {id}"))
}

fn memory_pages_in<C>(ctx: &C, id: WasmId) -> Result<u32, String>
where
    C: AsContext<Data = WasmHostState>,
{
    let memory = memory_lookup_in(ctx, id)?;
    let pages = memory.size(ctx.as_context());
    u32::try_from(pages).map_err(|_| format!("memory pages {pages} exceed u32"))
}

fn memory_size_bytes_in<C>(ctx: &C, id: WasmId) -> Result<usize, String>
where
    C: AsContext<Data = WasmHostState>,
{
    let memory = memory_lookup_in(ctx, id)?;
    Ok(memory.data_size(ctx.as_context()))
}

fn memory_read_in<C>(
    ctx: &C,
    id: WasmId,
    offset: usize,
    len: usize,
) -> Result<Vec<u8>, String>
where
    C: AsContext<Data = WasmHostState>,
{
    let memory = memory_lookup_in(ctx, id)?;
    let size = memory.data_size(ctx.as_context());
    let end = offset
        .checked_add(len)
        .ok_or_else(|| "memory range overflow".to_string())?;
    if end > size {
        return Err(format!(
            "memory read out of bounds: {offset}+{len} > {size}"
        ));
    }
    let mut buf = vec![0u8; len];
    memory
        .read(ctx.as_context(), offset, &mut buf)
        .map_err(|e| format!("memory read: {e}"))?;
    Ok(buf)
}

fn memory_write_in<C>(
    ctx: &mut C,
    id: WasmId,
    offset: usize,
    data: &[u8],
) -> Result<(), String>
where
    C: AsContextMut<Data = WasmHostState>,
{
    let memory = memory_lookup_in(ctx, id)?;
    let size = memory.data_size(ctx.as_context());
    let end = offset
        .checked_add(data.len())
        .ok_or_else(|| "memory range overflow".to_string())?;
    if end > size {
        return Err(format!(
            "memory write out of bounds: {offset}+{} > {size}",
            data.len()
        ));
    }
    memory
        .write(&mut *ctx, offset, data)
        .map_err(|e| format!("memory write: {e}"))
}

fn memory_grow_in<C>(ctx: &mut C, id: WasmId, delta_pages: u32) -> Result<u32, String>
where
    C: AsContextMut<Data = WasmHostState>,
{
    let memory = memory_lookup_in(ctx, id)?;
    let old = memory.size(ctx.as_context());
    let new_pages = old
        .checked_add(u64::from(delta_pages))
        .ok_or_else(|| "memory grow overflow".to_string())?;
    if new_pages > u64::from(MAX_MEMORY_PAGES) {
        return Err(format!(
            "memory grow exceeds cap {MAX_MEMORY_PAGES} pages"
        ));
    }
    let prev = memory
        .grow(&mut *ctx, u64::from(delta_pages))
        .map_err(|e| format!("memory grow: {e}"))?;
    u32::try_from(prev).map_err(|_| format!("memory pages {prev} exceed u32"))
}

fn global_lookup_in<C>(ctx: &C, id: WasmId) -> Result<Global, String>
where
    C: AsContext<Data = WasmHostState>,
{
    ctx.as_context()
        .data()
        .globals
        .get(&id)
        .copied()
        .ok_or_else(|| format!("unknown global id {id}"))
}

fn global_get_in<C>(ctx: &C, id: WasmId) -> Result<WasmValue, String>
where
    C: AsContext<Data = WasmHostState>,
{
    let global = global_lookup_in(ctx, id)?;
    let value = global.get(ctx.as_context());
    val_to_wasm(ctx.as_context(), &value)
}

fn global_set_in<C>(ctx: &mut C, id: WasmId, value: WasmValue) -> Result<(), String>
where
    C: AsContextMut<Data = WasmHostState>,
{
    let global = global_lookup_in(ctx, id)?;
    let val = wasm_to_val(ctx, value);
    global
        .set(&mut *ctx, val)
        .map_err(|e| format!("global set: {e}"))
}

fn table_lookup_in<C>(ctx: &C, id: WasmId) -> Result<Table, String>
where
    C: AsContext<Data = WasmHostState>,
{
    ctx.as_context()
        .data()
        .tables
        .get(&id)
        .copied()
        .ok_or_else(|| format!("unknown table id {id}"))
}

fn table_len_in<C>(ctx: &C, id: WasmId) -> Result<u32, String>
where
    C: AsContext<Data = WasmHostState>,
{
    let table = table_lookup_in(ctx, id)?;
    let size = table.size(ctx.as_context());
    u32::try_from(size).map_err(|_| format!("table size {size} exceeds u32"))
}

fn table_grow_in<C>(
    ctx: &mut C,
    id: WasmId,
    delta: u32,
    init: WasmValue,
) -> Result<u32, String>
where
    C: AsContextMut<Data = WasmHostState>,
{
    let table = table_lookup_in(ctx, id)?;
    let ty = table.ty(ctx.as_context());
    if ty.element() != RefType::Extern {
        return Err("table.grow is only supported for externref tables".to_string());
    }
    let old = table.size(ctx.as_context());
    let new_len = old
        .checked_add(u64::from(delta))
        .ok_or_else(|| "table grow overflow".to_string())?;
    if new_len > u64::from(MAX_TABLE_ELEMENTS) {
        return Err(format!(
            "table grow exceeds cap {MAX_TABLE_ELEMENTS} elements"
        ));
    }
    let init_ref = externref_ref_from_value(ctx, init)?;
    if delta == 0 {
        return u32::try_from(old).map_err(|_| format!("table size {old} exceeds u32"));
    }
    let prev = table
        .grow(&mut *ctx, u64::from(delta), init_ref)
        .map_err(|e| format!("table grow: {e}"))?;
    u32::try_from(prev).map_err(|_| format!("table size {prev} exceeds u32"))
}

fn table_get_in<C>(ctx: &C, id: WasmId, index: u32) -> Result<WasmValue, String>
where
    C: AsContext<Data = WasmHostState>,
{
    let table = table_lookup_in(ctx, id)?;
    let ty = table.ty(ctx.as_context());
    if ty.element() != RefType::Extern {
        return Err("table.get is only supported for externref tables".to_string());
    }
    let Some(reference) = table.get(ctx.as_context(), u64::from(index)) else {
        return Err(format!("table index {index} out of bounds"));
    };
    let Some(nullable) = reference.as_extern() else {
        return Err("table element is not an externref".to_string());
    };
    match nullable {
        Nullable::Null => Ok(WasmValue::ExternRef(None)),
        Nullable::Val(extern_ref) => {
            let data = extern_ref.data(ctx.as_context());
            let token = data
                .downcast_ref::<u32>()
                .copied()
                .ok_or_else(|| "externref does not carry a u32 token".to_string())?;
            Ok(WasmValue::ExternRef(Some(token)))
        }
    }
}

fn table_set_in<C>(ctx: &mut C, id: WasmId, index: u32, value: &WasmValue) -> Result<(), String>
where
    C: AsContextMut<Data = WasmHostState>,
{
    let table = table_lookup_in(ctx, id)?;
    let ty = table.ty(ctx.as_context());
    if ty.element() != RefType::Extern {
        return Err("table.set is only supported for externref tables".to_string());
    }
    let reference = externref_ref_from_value(ctx, *value)?;
    table
        .set(&mut *ctx, u64::from(index), reference)
        .map_err(|e| format!("table set: {e}"))
}

// ----- Reentrant host-callback table access -----

thread_local! {
    static CURRENT_CALLER: Cell<*mut ()> = Cell::new(std::ptr::null_mut());
}

struct CallerGuard {
    prev: *mut (),
}

impl CallerGuard {
    fn install(caller: &mut Caller<'_, WasmHostState>) -> Self {
        let ptr = caller as *mut Caller<'_, WasmHostState> as *mut ();
        let prev = CURRENT_CALLER.with(|cell| {
            let prev = cell.get();
            cell.set(ptr);
            prev
        });
        Self { prev }
    }
}

impl Drop for CallerGuard {
    fn drop(&mut self) {
        CURRENT_CALLER.with(|cell| cell.set(self.prev));
    }
}

fn with_current_caller<R>(f: impl FnOnce(&mut Caller<'_, WasmHostState>) -> R) -> Option<R> {
    let ptr = CURRENT_CALLER.with(|cell| cell.get());
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `CallerGuard::install` stores a pointer to the live `Caller`
    // passed to the host function trampoline on this thread and restores the
    // previous pointer (possibly null or an outer callback's caller) on drop.
    let caller = unsafe { &mut *ptr.cast::<Caller<'_, WasmHostState>>() };
    Some(f(caller))
}

/// Table length while a host callback is executing (`None` outside callbacks).
pub fn reentrant_table_len(id: WasmId) -> Option<Result<u32, String>> {
    with_current_caller(|caller| table_len_in(caller, id))
}

/// Grow a table while a host callback is executing (`None` outside callbacks).
/// Returns the previous table length.
pub fn reentrant_table_grow(
    id: WasmId,
    delta: u32,
    init: &WasmValue,
) -> Option<Result<u32, String>> {
    with_current_caller(|caller| table_grow_in(caller, id, delta, *init))
}

/// Read a table element while a host callback is executing (`None` outside callbacks).
pub fn reentrant_table_get(id: WasmId, index: u32) -> Option<Result<WasmValue, String>> {
    with_current_caller(|caller| table_get_in(caller, id, index))
}

/// Write a table element while a host callback is executing (`None` outside callbacks).
pub fn reentrant_table_set(
    id: WasmId,
    index: u32,
    value: &WasmValue,
) -> Option<Result<(), String>> {
    with_current_caller(|caller| table_set_in(caller, id, index, value))
}

/// Read a funcref table slot as an interned token while a host callback is
/// executing (`None` outside callbacks). `Ok(None)` is Wasm `null`.
pub fn reentrant_table_get_func(
    id: WasmId,
    index: u32,
) -> Option<Result<Option<WasmFuncToken>, String>> {
    with_current_caller(|caller| table_get_func_in(caller, id, index))
}

/// Write a funcref table slot (token or `None` for null) while a host callback
/// is executing (`None` outside callbacks).
pub fn reentrant_table_set_func(
    id: WasmId,
    index: u32,
    token: Option<WasmFuncToken>,
) -> Option<Result<(), String>> {
    with_current_caller(|caller| table_set_func_in(caller, id, index, token))
}

/// Grow a funcref table while a host callback is executing (`None` outside
/// callbacks). Returns the previous table length.
pub fn reentrant_table_grow_func(
    id: WasmId,
    delta: u32,
    init: Option<WasmFuncToken>,
) -> Option<Result<u32, String>> {
    with_current_caller(|caller| table_grow_func_in(caller, id, delta, init))
}

/// Memory page count while a host callback is executing (`None` outside callbacks).
pub fn reentrant_memory_pages(id: WasmId) -> Option<Result<u32, String>> {
    with_current_caller(|caller| memory_pages_in(caller, id))
}

/// Memory byte length while a host callback is executing (`None` outside callbacks).
pub fn reentrant_memory_size_bytes(id: WasmId) -> Option<Result<usize, String>> {
    with_current_caller(|caller| memory_size_bytes_in(caller, id))
}

/// Read memory while a host callback is executing (`None` outside callbacks).
pub fn reentrant_memory_read(
    id: WasmId,
    offset: usize,
    len: usize,
) -> Option<Result<Vec<u8>, String>> {
    with_current_caller(|caller| memory_read_in(caller, id, offset, len))
}

/// Write memory while a host callback is executing (`None` outside callbacks).
pub fn reentrant_memory_write(
    id: WasmId,
    offset: usize,
    data: &[u8],
) -> Option<Result<(), String>> {
    with_current_caller(|caller| memory_write_in(caller, id, offset, data))
}

/// Grow memory while a host callback is executing (`None` outside callbacks).
/// Returns the previous page count.
pub fn reentrant_memory_grow(id: WasmId, delta: u32) -> Option<Result<u32, String>> {
    with_current_caller(|caller| memory_grow_in(caller, id, delta))
}

/// Read a global while a host callback is executing (`None` outside callbacks).
pub fn reentrant_global_get(id: WasmId) -> Option<Result<WasmValue, String>> {
    with_current_caller(|caller| global_get_in(caller, id))
}

/// Write a global while a host callback is executing (`None` outside callbacks).
pub fn reentrant_global_set(id: WasmId, value: &WasmValue) -> Option<Result<(), String>> {
    with_current_caller(|caller| global_set_in(caller, id, *value))
}

fn call_func_with_prefix<C>(
    ctx: &mut C,
    func: Func,
    args: &[WasmValue],
    label: &str,
    prefix: &str,
) -> Result<Vec<WasmValue>, String>
where
    C: AsContextMut<Data = WasmHostState>,
{
    let ty = func.ty(ctx.as_context());
    if args.len() != ty.params().len() {
        return Err(format!(
            "argument count mismatch for '{label}': got {}, expected {}",
            args.len(),
            ty.params().len()
        ));
    }
    for (index, (arg, &expected)) in args.iter().zip(ty.params().iter()).enumerate() {
        let actual = wasm_value_type(arg);
        let expected = val_type_to_wasm(expected);
        if actual != expected {
            return Err(format!(
                "argument type mismatch for '{label}' at {index}: got {actual:?}, expected {expected:?}"
            ));
        }
    }
    let mut inputs = Vec::with_capacity(args.len());
    for arg in args.iter().copied() {
        inputs.push(wasm_to_val(ctx, arg));
    }
    let mut outputs: Vec<Val> = ty
        .results()
        .iter()
        .copied()
        .map(Val::default_for_ty)
        .collect();
    func.call(&mut *ctx, &inputs, &mut outputs)
        .map_err(|e| format!("{prefix} '{label}': {e}"))?;
    let mut results = Vec::with_capacity(outputs.len());
    for output in &outputs {
        results.push(val_to_wasm(ctx.as_context(), output)?);
    }
    Ok(results)
}

fn call_func_in<C>(
    ctx: &mut C,
    func: Func,
    args: &[WasmValue],
    label: &str,
) -> Result<Vec<WasmValue>, String>
where
    C: AsContextMut<Data = WasmHostState>,
{
    call_func_with_prefix(ctx, func, args, label, "wasm reentrant call")
}

/// Call an exported function of the currently executing instance from inside a
/// host callback. Returns `None` outside host callbacks.
pub fn reentrant_call(
    export_name: &str,
    args: &[WasmValue],
) -> Option<Result<Vec<WasmValue>, String>> {
    with_current_caller(|caller| {
        let Some(export) = caller.get_export(export_name) else {
            return Err(format!("wasm export '{export_name}' not found"));
        };
        match export {
            Extern::Func(func) => call_func_in(caller, func, args, export_name),
            _ => Err(format!("wasm export '{export_name}' is not a function")),
        }
    })
}

/// Call a known wasmi function handle from inside a host callback.
pub fn reentrant_call_func(
    func: &Func,
    args: &[WasmValue],
) -> Option<Result<Vec<WasmValue>, String>> {
    with_current_caller(|caller| call_func_in(caller, *func, args, "func"))
}

/// Intern a funcref token for an exported function of the currently executing
/// instance from inside a host callback. Returns `None` outside callbacks.
pub fn reentrant_export_func_token(
    export_name: &str,
) -> Option<Result<WasmFuncToken, String>> {
    with_current_caller(|caller| {
        let Some(export) = caller.get_export(export_name) else {
            return Err(format!("wasm export '{export_name}' not found"));
        };
        match export {
            Extern::Func(func) => intern_func_token_in(caller, func),
            _ => Err(format!("wasm export '{export_name}' is not a function")),
        }
    })
}

/// Call a function by interned funcref token while a host callback is
/// executing (`None` outside callbacks).
pub fn reentrant_call_func_token(
    token: WasmFuncToken,
    args: &[WasmValue],
) -> Option<Result<Vec<WasmValue>, String>> {
    with_current_caller(|caller| {
        let func = func_lookup_token_in(caller, token)?;
        call_func_with_prefix(
            caller,
            func,
            args,
            &format!("funcref token {token}"),
            "wasm reentrant call",
        )
    })
}

/// Signature of a funcref token while a host callback is executing (`None`
/// outside callbacks).
pub fn reentrant_func_type_for_token(
    token: WasmFuncToken,
) -> Option<Result<WasmFuncType, String>> {
    with_current_caller(|caller| {
        let func = func_lookup_token_in(caller, token)?;
        let ty = func.ty(caller.as_context());
        Ok(func_type_to_wasm(&ty))
    })
}

/// Look up the signature of an exported function of the currently executing
/// instance from inside a host callback.
pub fn reentrant_export_signature(export_name: &str) -> Option<Result<WasmFuncType, String>> {
    with_current_caller(|caller| match caller.get_export(export_name) {
        Some(Extern::Func(func)) => {
            let ty = func.ty(caller.as_context());
            Ok(func_type_to_wasm(&ty))
        }
        Some(_) => Err(format!("wasm export '{export_name}' is not a function")),
        None => Err(format!("wasm export '{export_name}' not found")),
    })
}

impl Default for WasmRuntime {
    fn default() -> Self {
        Self::new()
    }
}

/// Lazy wrapper: no wasmi Engine/Store exists until first real use.
#[derive(Default)]
pub struct WasmLazy {
    inner: Option<WasmRuntime>,
}

impl WasmLazy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_initialized(&self) -> bool {
        self.inner.is_some()
    }

    pub fn ensure(&mut self) -> &mut WasmRuntime {
        if self.inner.is_none() {
            self.inner = Some(WasmRuntime::new());
        }
        self.inner.as_mut().expect("runtime initialized")
    }

    pub fn runtime(&self) -> Option<&WasmRuntime> {
        self.inner.as_ref()
    }

    pub fn runtime_mut(&mut self) -> Option<&mut WasmRuntime> {
        self.inner.as_mut()
    }

    /// Drop the whole Wasm runtime and free all memory; does not initialize it.
    pub fn drop_runtime(&mut self) {
        self.inner = None;
    }

    pub fn reset(&mut self) {
        self.inner = None;
    }

    /// Validate without initializing the lazy runtime/store.
    pub fn validate(&self, bytes: &[u8]) -> bool {
        validate(bytes)
    }

    /// Validate with a diagnostic message, without initializing the runtime.
    pub fn validate_detailed(&self, bytes: &[u8]) -> Result<(), String> {
        validate_detailed(bytes)
    }

    pub fn compile(&mut self, bytes: &[u8]) -> Result<WasmId, String> {
        self.ensure().compile(bytes)
    }

    pub fn instantiate(
        &mut self,
        module_id: WasmId,
        imports: &WasmImports,
    ) -> Result<WasmId, String> {
        self.ensure().instantiate(module_id, imports)
    }

    pub fn exports(&self, instance_id: WasmId) -> Vec<WasmExportInfo> {
        match &self.inner {
            Some(runtime) => runtime.exports(instance_id),
            None => Vec::new(),
        }
    }

    pub fn module_exports(&self, module_id: WasmId) -> Result<Vec<WasmExportInfo>, String> {
        match &self.inner {
            Some(runtime) => runtime.module_exports(module_id),
            None => Err(format!("unknown module id {module_id}")),
        }
    }

    pub fn call(
        &mut self,
        instance_id: WasmId,
        export_name: &str,
        args: &[WasmValue],
    ) -> Result<Vec<WasmValue>, String> {
        self.ensure().call(instance_id, export_name, args)
    }

    /// Call an interned funcref token (from a `funcref` table) with typed args.
    pub fn call_func_token(
        &mut self,
        token: WasmFuncToken,
        args: &[WasmValue],
    ) -> Result<Vec<WasmValue>, String> {
        self.ensure().call_func_token(token, args)
    }

    pub fn func_type_for_token(&self, token: WasmFuncToken) -> Result<WasmFuncType, String> {
        match &self.inner {
            Some(runtime) => runtime.func_type_for_token(token),
            None => Err(format!("unknown funcref token {token}")),
        }
    }

    pub fn func_token_for_export(
        &mut self,
        instance_id: WasmId,
        export_name: &str,
    ) -> Result<WasmFuncToken, String> {
        self.ensure().func_token_for_export(instance_id, export_name)
    }

    pub fn func_token_for_import(
        &self,
        instance_id: WasmId,
        module: &str,
        name: &str,
    ) -> Result<WasmFuncToken, String> {
        match &self.inner {
            Some(runtime) => runtime.func_token_for_import(instance_id, module, name),
            None => Err(format!("unknown instance id {instance_id}")),
        }
    }

    pub fn host_func_count(&self) -> usize {
        self.inner
            .as_ref()
            .map(|runtime| runtime.host_func_count())
            .unwrap_or(0)
    }

    pub fn func_token_count(&self) -> usize {
        self.inner
            .as_ref()
            .map(|runtime| runtime.func_token_count())
            .unwrap_or(0)
    }

    pub fn drop_instance(&mut self, instance_id: WasmId) -> Result<(), String> {
        self.ensure().drop_instance(instance_id)
    }

    pub fn drop_module(&mut self, module_id: WasmId) -> Result<(), String> {
        self.ensure().drop_module(module_id)
    }

    pub fn create_memory(
        &mut self,
        initial_pages: u32,
        maximum_pages: Option<u32>,
    ) -> Result<WasmId, String> {
        self.ensure().create_memory(initial_pages, maximum_pages)
    }

    pub fn memory_pages(&self, id: WasmId) -> Result<u32, String> {
        match &self.inner {
            Some(runtime) => runtime.memory_pages(id),
            None => Err(format!("unknown memory id {id}")),
        }
    }

    pub fn memory_read(&self, id: WasmId, offset: usize, len: usize) -> Result<Vec<u8>, String> {
        match &self.inner {
            Some(runtime) => runtime.memory_read(id, offset, len),
            None => Err(format!("unknown memory id {id}")),
        }
    }

    pub fn memory_write(&mut self, id: WasmId, offset: usize, data: &[u8]) -> Result<(), String> {
        self.ensure().memory_write(id, offset, data)
    }

    pub fn memory_grow(&mut self, id: WasmId, delta_pages: u32) -> Result<u32, String> {
        self.ensure().memory_grow(id, delta_pages)
    }

    pub fn create_global(&mut self, value: WasmValue, mutable: bool) -> Result<WasmId, String> {
        self.ensure().create_global(value, mutable)
    }

    pub fn global_get(&self, id: WasmId) -> Result<WasmValue, String> {
        match &self.inner {
            Some(runtime) => runtime.global_get(id),
            None => Err(format!("unknown global id {id}")),
        }
    }

    pub fn global_set(&mut self, id: WasmId, value: WasmValue) -> Result<(), String> {
        self.ensure().global_set(id, value)
    }

    pub fn create_table(
        &mut self,
        minimum: u32,
        maximum: Option<u32>,
    ) -> Result<WasmId, String> {
        self.ensure().create_table(minimum, maximum)
    }

    pub fn create_externref_table(
        &mut self,
        minimum: u32,
        maximum: Option<u32>,
    ) -> Result<WasmId, String> {
        self.ensure().create_externref_table(minimum, maximum)
    }

    pub fn create_table_with_type(
        &mut self,
        element: WasmValType,
        minimum: u32,
        maximum: Option<u32>,
    ) -> Result<WasmId, String> {
        self.ensure()
            .create_table_with_type(element, minimum, maximum)
    }

    pub fn table_type(&self, id: WasmId) -> Result<WasmTableType, String> {
        match &self.inner {
            Some(runtime) => runtime.table_type(id),
            None => Err(format!("unknown table id {id}")),
        }
    }

    pub fn table_len(&self, id: WasmId) -> Result<u32, String> {
        match &self.inner {
            Some(runtime) => runtime.table_len(id),
            None => Err(format!("unknown table id {id}")),
        }
    }

    pub fn table_size(&self, id: WasmId) -> Result<u32, String> {
        self.table_len(id)
    }

    pub fn table_grow(
        &mut self,
        id: WasmId,
        delta: u32,
        init: WasmValue,
    ) -> Result<u32, String> {
        self.ensure().table_grow(id, delta, init)
    }

    pub fn table_get(&self, id: WasmId, index: u32) -> Result<WasmValue, String> {
        match &self.inner {
            Some(runtime) => runtime.table_get(id, index),
            None => Err(format!("unknown table id {id}")),
        }
    }

    pub fn table_set(
        &mut self,
        id: WasmId,
        index: u32,
        value: &WasmValue,
    ) -> Result<(), String> {
        self.ensure().table_set(id, index, value)
    }

    pub fn table_get_func(
        &mut self,
        id: WasmId,
        index: u32,
    ) -> Result<Option<WasmFuncToken>, String> {
        self.ensure().table_get_func(id, index)
    }

    pub fn table_set_func(
        &mut self,
        id: WasmId,
        index: u32,
        token: Option<WasmFuncToken>,
    ) -> Result<(), String> {
        self.ensure().table_set_func(id, index, token)
    }

    pub fn table_grow_func(
        &mut self,
        id: WasmId,
        delta: u32,
        init: Option<WasmFuncToken>,
    ) -> Result<u32, String> {
        self.ensure().table_grow_func(id, delta, init)
    }

    pub fn release_memory(&mut self, id: WasmId) -> Result<(), String> {
        match &mut self.inner {
            Some(runtime) => runtime.release_memory(id),
            None => Err(format!("unknown memory id {id}")),
        }
    }

    pub fn release_global(&mut self, id: WasmId) -> Result<(), String> {
        match &mut self.inner {
            Some(runtime) => runtime.release_global(id),
            None => Err(format!("unknown global id {id}")),
        }
    }

    pub fn release_table(&mut self, id: WasmId) -> Result<(), String> {
        match &mut self.inner {
            Some(runtime) => runtime.release_table(id),
            None => Err(format!("unknown table id {id}")),
        }
    }

    pub fn module_imports(&self, module_id: WasmId) -> Result<Vec<WasmImportInfo>, String> {
        match &self.inner {
            Some(runtime) => runtime.module_imports(module_id),
            None => Err(format!("unknown module id {module_id}")),
        }
    }

    pub fn export_memory_id(&self, instance_id: WasmId, export_name: &str) -> Option<WasmId> {
        self.inner
            .as_ref()
            .and_then(|runtime| runtime.export_memory_id(instance_id, export_name))
    }

    pub fn export_global_id(&self, instance_id: WasmId, export_name: &str) -> Option<WasmId> {
        self.inner
            .as_ref()
            .and_then(|runtime| runtime.export_global_id(instance_id, export_name))
    }

    pub fn export_table_id(&self, instance_id: WasmId, export_name: &str) -> Option<WasmId> {
        self.inner
            .as_ref()
            .and_then(|runtime| runtime.export_table_id(instance_id, export_name))
    }

    pub fn memory_size_bytes(&self, id: WasmId) -> Result<usize, String> {
        match &self.inner {
            Some(runtime) => runtime.memory_size_bytes(id),
            None => Err(format!("unknown memory id {id}")),
        }
    }

    pub fn memory_read_all(&self, id: WasmId) -> Result<Vec<u8>, String> {
        match &self.inner {
            Some(runtime) => runtime.memory_read_all(id),
            None => Err(format!("unknown memory id {id}")),
        }
    }

    pub fn memory_write_all(&mut self, id: WasmId, data: &[u8]) -> Result<(), String> {
        self.ensure().memory_write_all(id, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn wasm(src: &str) -> Vec<u8> {
        wat::parse_str(src).expect("wat")
    }

    #[test]
    fn lazy_runtime_initializes_only_on_compile_and_drops() {
        let mut lazy = WasmLazy::default();
        let add = wasm(r#"(module (func (export "add") (param i32 i32) (result i32) local.get 0 local.get 1 i32.add))"#);
        assert!(!lazy.is_initialized());
        assert!(lazy.validate(&add));
        assert!(!lazy.validate(b"not wasm"));
        assert!(!lazy.is_initialized(), "validate must not initialize runtime");
        assert!(lazy.runtime().is_none());
        let module = lazy.compile(&add).unwrap();
        assert!(lazy.is_initialized());
        assert!(lazy.runtime().is_some());
        let _instance = lazy.instantiate(module, &WasmImports::new()).unwrap();
        lazy.drop_runtime();
        assert!(!lazy.is_initialized());
        assert!(lazy.runtime().is_none());
        assert!(lazy.call(1, "add", &[]).is_err());
        // reset also works and re-initializes lazily
        let _ = lazy.compile(&add).unwrap();
        assert!(lazy.is_initialized());
        lazy.reset();
        assert!(!lazy.is_initialized());
    }

    #[test]
    fn compile_instantiate_call_exports_and_multivalue() {
        let src = r#"(module
            (func (export "add") (param i32 i32) (result i32)
                local.get 0 local.get 1 i32.add)
            (func (export "swap") (param i32 i64) (result i64 i32)
                local.get 1 local.get 0)
            (func (export "f64scale") (param f64 f64) (result f64)
                local.get 0 local.get 1 f64.mul)
            (func (export "f32add") (param f32 f32) (result f32)
                local.get 0 local.get 1 f32.add)
        )"#;
        let bytes = wasm(src);
        assert!(validate(&bytes));
        let mut runtime = WasmRuntime::new();
        let module = runtime.compile(&bytes).unwrap();
        let instance = runtime.instantiate(module, &WasmImports::new()).unwrap();
        assert_eq!(
            runtime
                .call(instance, "add", &[WasmValue::I32(2), WasmValue::I32(40)])
                .unwrap(),
            vec![WasmValue::I32(42)]
        );
        assert_eq!(
            runtime
                .call(instance, "swap", &[WasmValue::I32(7), WasmValue::I64(9)])
                .unwrap(),
            vec![WasmValue::I64(9), WasmValue::I32(7)]
        );
        assert_eq!(
            runtime
                .call(
                    instance,
                    "f64scale",
                    &[WasmValue::F64(1.5), WasmValue::F64(4.0)]
                )
                .unwrap(),
            vec![WasmValue::F64(6.0)]
        );
        assert_eq!(
            runtime
                .call(instance, "f32add", &[WasmValue::F32(1.25), WasmValue::F32(2.5)])
                .unwrap(),
            vec![WasmValue::F32(3.75)]
        );
        assert!(runtime.call(instance, "missing", &[]).is_err());
        assert!(runtime.call(instance, "add", &[WasmValue::I32(1)]).is_err());

        let exports = runtime.exports(instance);
        let add = exports.iter().find(|e| e.name == "add").expect("add export");
        assert_eq!(add.kind, WasmExportKind::Func);
        assert_eq!(
            add.func_type.as_ref().unwrap(),
            &WasmFuncType {
                params: vec![WasmValType::I32, WasmValType::I32],
                results: vec![WasmValType::I32],
            }
        );
        // Dropping module prevents new instantiations, dropping instance stops calls.
        runtime.drop_instance(instance).unwrap();
        assert!(runtime.call(instance, "add", &[WasmValue::I32(1), WasmValue::I32(2)]).is_err());
        assert!(runtime.exports(instance).is_empty());
        runtime.drop_module(module).unwrap();
        assert!(runtime.instantiate(module, &WasmImports::new()).is_err());
    }

    #[test]
    fn traps_and_start_traps_return_errors() {
        let bytes = wasm(r#"(module
            (func (export "div") (param i32 i32) (result i32)
                local.get 0 local.get 1 i32.div_s)
            (func (export "unreachable") unreachable)
        )"#);
        let mut runtime = WasmRuntime::new();
        let module = runtime.compile(&bytes).unwrap();
        let instance = runtime.instantiate(module, &WasmImports::new()).unwrap();
        let err = runtime
            .call(instance, "div", &[WasmValue::I32(10), WasmValue::I32(0)])
            .unwrap_err();
        assert!(!err.is_empty(), "trap error should be reported");
        let err = runtime.call(instance, "unreachable", &[]).unwrap_err();
        assert!(!err.is_empty(), "unreachable error should be reported");

        let start_trap = wasm(r#"(module (func $s unreachable) (start $s))"#);
        let module = runtime.compile(&start_trap).unwrap();
        let err = runtime.instantiate(module, &WasmImports::new()).unwrap_err();
        assert!(err.contains("instantiate"), "start trap error: {err}");
    }

    #[test]
    fn host_memory_create_read_write_grow_and_wasm_access() {
        let bytes = wasm(r#"(module
            (memory (export "mem") 1 3)
            (func (export "store") (param i32 i32)
                local.get 0 local.get 1 i32.store)
            (func (export "load") (param i32) (result i32)
                local.get 0 i32.load)
        )"#);
        let mut runtime = WasmRuntime::new();
        let created = runtime.create_memory(1, Some(2)).unwrap();
        assert_eq!(runtime.memory_pages(created).unwrap(), 1);
        runtime.memory_write(created, 100, b"abc").unwrap();
        assert_eq!(runtime.memory_read(created, 100, 3).unwrap(), b"abc");
        assert!(runtime.memory_read(created, 65535, 2).is_err());
        assert!(runtime.memory_write(created, 65535, b"xy").is_err());
        assert_eq!(runtime.memory_grow(created, 1).unwrap(), 1);
        assert_eq!(runtime.memory_pages(created).unwrap(), 2);
        assert!(runtime.memory_grow(created, 1).is_err(), "max 2 pages");
        assert!(runtime.memory_grow(created, 99).is_err());
        assert!(runtime.create_memory(MAX_MEMORY_PAGES + 1, None).is_err());
        assert!(runtime.create_memory(2, Some(1)).is_err());
        assert!(runtime.memory_pages(9999).is_err());

        let module = runtime.compile(&bytes).unwrap();
        let instance = runtime.instantiate(module, &WasmImports::new()).unwrap();
        let exports = runtime.exports(instance);
        let mem = exports
            .iter()
            .find(|e| e.name == "mem")
            .expect("mem export");
        assert_eq!(mem.kind, WasmExportKind::Memory);
        let mem_id = mem.id.expect("memory id");
        runtime
            .call(instance, "store", &[WasmValue::I32(4), WasmValue::I32(0x1234_5678)])
            .unwrap();
        assert_eq!(
            runtime.memory_read(mem_id, 4, 4).unwrap(),
            vec![0x78, 0x56, 0x34, 0x12]
        );
        runtime.memory_write(mem_id, 8, &42i32.to_le_bytes()).unwrap();
        assert_eq!(
            runtime
                .call(instance, "load", &[WasmValue::I32(8)])
                .unwrap(),
            vec![WasmValue::I32(42)]
        );
        assert_eq!(runtime.memory_pages(mem_id).unwrap(), 1);
        // A module declaring a memory above the per-memory cap is rejected.
        let huge_mem = wasm(r#"(module (memory 5000))"#);
        let huge_id = runtime.compile(&huge_mem).unwrap();
        assert!(runtime.instantiate(huge_id, &WasmImports::new()).is_err());
    }

    #[test]
    fn imported_host_function_is_called_and_errors_propagate() {
        let bytes = wasm(r#"(module
            (import "env" "log" (func $log (param i32) (result i32)))
            (func (export "call") (param i32) (result i32)
                local.get 0 call $log)
        )"#);
        let seen = Arc::new(Mutex::new(Vec::<i32>::new()));
        let seen_cb = Arc::clone(&seen);
        let mut imports = WasmImports::new();
        imports.function("env", "log", move |args, _ctx| {
            match args.first().copied() {
                Some(WasmValue::I32(v)) => {
                    seen_cb.lock().unwrap().push(v);
                    Ok(vec![WasmValue::I32(v * 2)])
                }
                other => Err(format!("bad arg {other:?}")),
            }
        });
        let mut runtime = WasmRuntime::new();
        let module = runtime.compile(&bytes).unwrap();
        let instance = runtime.instantiate(module, &imports).unwrap();
        assert_eq!(
            runtime
                .call(instance, "call", &[WasmValue::I32(7)])
                .unwrap(),
            vec![WasmValue::I32(14)]
        );
        assert_eq!(*seen.lock().unwrap(), vec![7]);

        // Host error becomes a Wasm call error.
        let bad_bytes = wasm(r#"(module
            (import "env" "fail" (func $f (result i32)))
            (func (export "go") (result i32) call $f)
        )"#);
        let mut imports = WasmImports::new();
        imports.function("env", "fail", |_args, _ctx| Err("host boom".to_string()));
        let module = runtime.compile(&bad_bytes).unwrap();
        let instance = runtime.instantiate(module, &imports).unwrap();
        let err = runtime.call(instance, "go", &[]).unwrap_err();
        assert!(err.contains("host boom"), "host error text: {err}");

        // Missing import is rejected cleanly.
        let module = runtime.compile(&bad_bytes).unwrap();
        let err = runtime
            .instantiate(module, &WasmImports::new())
            .unwrap_err();
        assert!(err.contains("missing function import"), "{err}");
    }

    #[test]
    fn imported_and_exported_memory_global_table_work() {
        let bytes = wasm(r#"(module
            (import "env" "mem" (memory 1))
            (import "env" "g" (global $g (mut i32)))
            (import "env" "tbl" (table 2 funcref))
            (global $gx (export "gx") (mut i32) (i32.const 5))
            (table $tx (export "tx") 2 funcref)
            (func (export "store") (param i32 i32) local.get 0 local.get 1 i32.store)
            (func (export "load") (param i32) (result i32) local.get 0 i32.load)
            (func (export "getg") (result i32) global.get $g)
            (func (export "incg") (result i32)
                global.get $g i32.const 1 i32.add global.set $g global.get $g)
            (func (export "getgx") (result i32) global.get $gx)
        )"#);
        let mut runtime = WasmRuntime::new();
        let mem_id = runtime.create_memory(1, Some(4)).unwrap();
        let global_id = runtime.create_global(WasmValue::I32(10), true).unwrap();
        let table_id = runtime.create_table(2, Some(4)).unwrap();
        let mut imports = WasmImports::new();
        imports
            .memory("env", "mem", mem_id)
            .global("env", "g", global_id)
            .table("env", "tbl", table_id);
        let module = runtime.compile(&bytes).unwrap();
        let instance = runtime.instantiate(module, &imports).unwrap();

        runtime
            .call(instance, "store", &[WasmValue::I32(0), WasmValue::I32(0x0102_0304)])
            .unwrap();
        assert_eq!(runtime.memory_read(mem_id, 0, 4).unwrap(), vec![4, 3, 2, 1]);
        runtime.memory_write(mem_id, 4, &99i32.to_le_bytes()).unwrap();
        assert_eq!(
            runtime.call(instance, "load", &[WasmValue::I32(4)]).unwrap(),
            vec![WasmValue::I32(99)]
        );
        assert_eq!(runtime.call(instance, "getg", &[]).unwrap(), vec![WasmValue::I32(10)]);
        assert_eq!(runtime.call(instance, "incg", &[]).unwrap(), vec![WasmValue::I32(11)]);
        assert_eq!(runtime.global_get(global_id).unwrap(), WasmValue::I32(11));
        runtime.global_set(global_id, WasmValue::I32(20)).unwrap();
        assert_eq!(runtime.call(instance, "getg", &[]).unwrap(), vec![WasmValue::I32(20)]);
        assert_eq!(runtime.call(instance, "getgx", &[]).unwrap(), vec![WasmValue::I32(5)]);
        assert_eq!(runtime.table_size(table_id).unwrap(), 2);

        let exports = runtime.exports(instance);
        let gx = exports.iter().find(|e| e.name == "gx").expect("gx");
        assert_eq!(gx.kind, WasmExportKind::Global);
        let gx_id = gx.id.expect("gx id");
        assert_eq!(runtime.global_get(gx_id).unwrap(), WasmValue::I32(5));
        runtime.global_set(gx_id, WasmValue::I32(6)).unwrap();
        assert_eq!(runtime.call(instance, "getgx", &[]).unwrap(), vec![WasmValue::I32(6)]);
        let tx = exports.iter().find(|e| e.name == "tx").expect("tx");
        assert_eq!(tx.kind, WasmExportKind::Table);
        assert_eq!(runtime.table_size(tx.id.unwrap()).unwrap(), 2);

        let ro_id = runtime.create_global(WasmValue::I32(1), false).unwrap();
        assert!(runtime.global_set(ro_id, WasmValue::I32(2)).is_err());
        assert!(runtime.create_table(5, Some(2)).is_err());
        let missing_global_module = runtime
            .compile(&wasm(r#"(module (import "e" "g" (global i32)))"#))
            .unwrap();
        let mut missing_imports = WasmImports::new();
        missing_imports.global("e", "g", 9999);
        assert!(runtime
            .instantiate(missing_global_module, &missing_imports)
            .is_err());
    }

    #[test]
    fn module_imports_reports_metadata_for_all_extern_kinds() {
        let bytes = wasm(r#"(module
            (import "env" "log" (func $log (param i32 f64) (result i32)))
            (import "env" "mem" (memory 1 3))
            (import "env" "g" (global (mut i32)))
            (import "env" "tbl" (table 2 4 funcref))
            (func (export "noop"))
        )"#);
        let mut lazy = WasmLazy::default();
        let module = lazy.compile(&bytes).unwrap();
        let imports = lazy.module_imports(module).unwrap();
        assert_eq!(imports.len(), 4, "{imports:?}");
        let find = |name: &str| {
            imports
                .iter()
                .find(|info| info.name == name)
                .unwrap_or_else(|| panic!("missing import {name}: {imports:?}"))
        };
        assert_eq!(
            *find("log"),
            WasmImportInfo {
                module: "env".into(),
                name: "log".into(),
                kind: WasmImportKind::Func,
                func_type: Some(WasmFuncType {
                    params: vec![WasmValType::I32, WasmValType::F64],
                    results: vec![WasmValType::I32],
                }),
                global_type: None,
                limits: None,
                table_type: None,
            }
        );
        assert_eq!(find("mem").kind, WasmImportKind::Memory);
        assert_eq!(
            find("mem").limits,
            Some(WasmLimits { min: 1, max: Some(3) })
        );
        assert_eq!(find("g").kind, WasmImportKind::Global);
        assert_eq!(
            find("g").global_type,
            Some(WasmGlobalType {
                value_type: WasmValType::I32,
                mutable: true,
            })
        );
        assert_eq!(find("tbl").kind, WasmImportKind::Table);
        assert_eq!(
            find("tbl").limits,
            Some(WasmLimits { min: 2, max: Some(4) })
        );
        assert_eq!(
            find("tbl").table_type,
            Some(WasmTableType {
                element: WasmValType::FuncRef,
                min: 2,
                max: Some(4),
            })
        );

        let empty = lazy
            .compile(&wasm(r#"(module (func (export "f")))"#))
            .unwrap();
        assert!(lazy.module_imports(empty).unwrap().is_empty());
        assert!(lazy.module_imports(9999).is_err());
    }

    #[test]
    fn lazy_validate_compile_drop_and_full_memory_sync_with_wasm() {
        let bytes = wasm(r#"(module
            (memory (export "mem") 1 2)
            (func (export "store") (param i32 i32)
                local.get 0 local.get 1 i32.store)
            (func (export "load") (param i32) (result i32)
                local.get 0 i32.load)
        )"#);
        let mut lazy = WasmLazy::default();
        assert!(!lazy.is_initialized());
        assert!(lazy.validate(&bytes));
        assert!(!lazy.is_initialized(), "validate must stay lazy");
        assert!(lazy.module_imports(1).is_err());

        let module = lazy.compile(&bytes).unwrap();
        assert!(lazy.is_initialized());
        let instance = lazy.instantiate(module, &WasmImports::new()).unwrap();
        let exports = lazy.exports(instance);
        let mem_info = exports
            .iter()
            .find(|e| e.name == "mem")
            .expect("memory export metadata");
        assert_eq!(mem_info.kind, WasmExportKind::Memory);
        let mem_id = mem_info.id.expect("exported memory id");
        assert_eq!(
            lazy.export_memory_id(instance, "mem"),
            Some(mem_id),
            "export id helper matches metadata"
        );
        assert_eq!(lazy.export_memory_id(instance, "missing"), None);
        assert_eq!(lazy.memory_pages(mem_id).unwrap(), 1);
        assert_eq!(lazy.memory_size_bytes(mem_id).unwrap(), 65536);

        // Full-buffer sync mirrors JS WebAssembly.Memory.buffer copying.
        let mut buffer = lazy.memory_read_all(mem_id).unwrap();
        assert_eq!(buffer.len(), 65536);
        buffer[0..4].copy_from_slice(&0x0403_0201i32.to_le_bytes());
        lazy.memory_write_all(mem_id, &buffer).unwrap();
        assert_eq!(
            lazy.call(instance, "store", &[WasmValue::I32(8), WasmValue::I32(77)])
                .unwrap(),
            Vec::<WasmValue>::new()
        );
        let after = lazy.memory_read_all(mem_id).unwrap();
        assert_eq!(&after[0..4], &[1, 2, 3, 4]);
        assert_eq!(&after[8..12], &77i32.to_le_bytes());
        assert_eq!(
            lazy.call(instance, "load", &[WasmValue::I32(8)]).unwrap(),
            vec![WasmValue::I32(77)]
        );
        let bad_len = vec![0u8; 16];
        assert!(lazy.memory_write_all(mem_id, &bad_len).is_err());

        // memory_grow returns the previous page count and updates byte length.
        assert_eq!(lazy.memory_grow(mem_id, 1).unwrap(), 1);
        assert_eq!(lazy.memory_pages(mem_id).unwrap(), 2);
        assert_eq!(lazy.memory_size_bytes(mem_id).unwrap(), 131072);
        assert_eq!(lazy.memory_read_all(mem_id).unwrap().len(), 131072);
        assert!(lazy.memory_grow(mem_id, 1).is_err(), "max is 2 pages");
        assert!(lazy.memory_grow(mem_id, MAX_MEMORY_PAGES + 1).is_err());

        // Drop frees the lazy runtime entirely.
        lazy.drop_runtime();
        assert!(!lazy.is_initialized());
        assert!(lazy.memory_read_all(mem_id).is_err());
        assert!(lazy.memory_size_bytes(mem_id).is_err());
        assert!(lazy.call(instance, "load", &[WasmValue::I32(0)]).is_err());
        // Recompiling starts a fresh lazy runtime.
        let _ = lazy.compile(&bytes).unwrap();
        assert!(lazy.is_initialized());
    }

    #[test]
    fn module_exports_reports_metadata_before_instantiation() {
        let bytes = wasm(r#"(module
            (func (export "add") (param i32 f64) (result f64)
                local.get 1)
            (memory (export "mem") 1 2)
            (global (export "gx") (mut i32) (i32.const 5))
            (table (export "tbl") 2 funcref)
        )"#);
        let mut lazy = WasmLazy::default();
        let module = lazy.compile(&bytes).unwrap();
        let exports = lazy.module_exports(module).unwrap();
        assert_eq!(exports.len(), 4, "{exports:?}");
        let find = |name: &str| {
            exports
                .iter()
                .find(|info| info.name == name)
                .unwrap_or_else(|| panic!("missing export {name}: {exports:?}"))
        };
        let add = find("add");
        assert_eq!(add.kind, WasmExportKind::Func);
        assert_eq!(
            add.func_type,
            Some(WasmFuncType {
                params: vec![WasmValType::I32, WasmValType::F64],
                results: vec![WasmValType::F64],
            })
        );
        assert_eq!(add.global_type, None);
        assert_eq!(add.id, None);
        let mem = find("mem");
        assert_eq!(mem.kind, WasmExportKind::Memory);
        assert_eq!(mem.func_type, None);
        assert_eq!(mem.global_type, None);
        assert_eq!(mem.id, None);
        let gx = find("gx");
        assert_eq!(gx.kind, WasmExportKind::Global);
        assert_eq!(
            gx.global_type,
            Some(WasmGlobalType {
                value_type: WasmValType::I32,
                mutable: true,
            })
        );
        assert_eq!(gx.id, None);
        let tbl = find("tbl");
        assert_eq!(tbl.kind, WasmExportKind::Table);
        assert_eq!(tbl.func_type, None);
        assert_eq!(tbl.global_type, None);
        assert_eq!(tbl.id, None);

        // Empty module and error cases.
        let empty = lazy
            .compile(&wasm(r#"(module)"#))
            .unwrap();
        assert!(lazy.module_exports(empty).unwrap().is_empty());
        assert!(lazy.module_exports(9999).is_err());
        let uninitialized = WasmLazy::default();
        assert!(uninitialized.module_exports(1).is_err());

        // WasmRuntime direct method agrees with lazy forwarding.
        let runtime = lazy.runtime().expect("runtime initialized");
        assert_eq!(
            runtime.module_exports(module).unwrap().len(),
            4
        );
    }

    #[test]
    fn externref_table_tokens_null_grow_get_set_and_funcref_errors() {
        let mut runtime = WasmRuntime::new();
        let id = runtime.create_externref_table(2, Some(4)).unwrap();
        assert_eq!(
            runtime.table_type(id).unwrap(),
            WasmTableType {
                element: WasmValType::ExternRef,
                min: 2,
                max: Some(4),
            }
        );
        assert_eq!(runtime.table_len(id).unwrap(), 2);
        assert_eq!(runtime.table_size(id).unwrap(), 2);
        assert_eq!(runtime.table_get(id, 0).unwrap(), WasmValue::ExternRef(None));
        assert_eq!(runtime.table_get(id, 1).unwrap(), WasmValue::ExternRef(None));
        assert!(runtime.table_get(id, 2).is_err(), "out of bounds");

        runtime
            .table_set(id, 0, &WasmValue::ExternRef(Some(7)))
            .unwrap();
        assert_eq!(
            runtime.table_get(id, 0).unwrap(),
            WasmValue::ExternRef(Some(7))
        );
        runtime
            .table_set(id, 0, &WasmValue::ExternRef(None))
            .unwrap();
        assert_eq!(runtime.table_get(id, 0).unwrap(), WasmValue::ExternRef(None));
        assert!(
            runtime.table_set(id, 0, &WasmValue::I32(3)).is_err(),
            "numeric value must be rejected for externref table"
        );
        assert!(runtime.table_set(id, 99, &WasmValue::ExternRef(Some(1))).is_err());

        // Grow fills new slots with init token/null and returns previous length.
        assert_eq!(runtime.table_grow(id, 2, WasmValue::ExternRef(Some(9))).unwrap(), 2);
        assert_eq!(runtime.table_len(id).unwrap(), 4);
        assert_eq!(
            runtime.table_get(id, 2).unwrap(),
            WasmValue::ExternRef(Some(9))
        );
        assert_eq!(
            runtime.table_get(id, 3).unwrap(),
            WasmValue::ExternRef(Some(9))
        );
        assert_eq!(runtime.table_grow(id, 0, WasmValue::ExternRef(None)).unwrap(), 4);
        assert!(runtime.table_grow(id, 1, WasmValue::ExternRef(None)).is_err());
        assert!(runtime.table_grow(id, 1, WasmValue::I32(1)).is_err());

        // Caps and constructor checks.
        assert!(runtime.create_externref_table(5, Some(2)).is_err());
        assert!(runtime
            .create_externref_table(MAX_TABLE_ELEMENTS + 1, None)
            .is_err());
        assert!(runtime
            .create_table_with_type(WasmValType::I32, 1, None)
            .is_err());
        assert!(runtime.table_type(9999).is_err());
        assert!(runtime.table_len(9999).is_err());

        // Funcref tables keep working for wasm but host get/set/grow return errors.
        let fun = runtime.create_table(1, Some(2)).unwrap();
        assert_eq!(
            runtime.table_type(fun).unwrap(),
            WasmTableType {
                element: WasmValType::FuncRef,
                min: 1,
                max: Some(2),
            }
        );
        assert_eq!(runtime.table_len(fun).unwrap(), 1);
        assert!(runtime.table_get(fun, 0).is_err());
        assert!(runtime
            .table_set(fun, 0, &WasmValue::ExternRef(None))
            .is_err());
        assert!(runtime.table_grow(fun, 1, WasmValue::ExternRef(None)).is_err());
    }

    #[test]
    fn wasm_externref_table_export_set_get_grow_and_metadata() {
        let bytes = wasm(r#"(module
            (table (export "ext") 2 8 externref)
            (func (export "grow") (param externref) (result i32)
                local.get 0
                i32.const 1
                table.grow 0)
            (func (export "setget") (param i32 externref) (result externref)
                local.get 0
                local.get 1
                table.set 0
                local.get 0
                table.get 0)
        )"#);
        let mut runtime = WasmRuntime::new();
        let module = runtime.compile(&bytes).unwrap();
        let exports_meta = runtime.module_exports(module).unwrap();
        let ext_meta = exports_meta
            .iter()
            .find(|e| e.name == "ext")
            .expect("module table export");
        assert_eq!(ext_meta.kind, WasmExportKind::Table);
        assert_eq!(
            ext_meta.table_type,
            Some(WasmTableType {
                element: WasmValType::ExternRef,
                min: 2,
                max: Some(8),
            })
        );
        assert_eq!(ext_meta.id, None);
        assert_eq!(
            exports_meta
                .iter()
                .find(|e| e.name == "grow")
                .unwrap()
                .func_type
                .as_ref()
                .unwrap()
                .params,
            vec![WasmValType::ExternRef]
        );

        let instance = runtime.instantiate(module, &WasmImports::new()).unwrap();
        let exports = runtime.exports(instance);
        let ext = exports.iter().find(|e| e.name == "ext").unwrap();
        assert_eq!(ext.kind, WasmExportKind::Table);
        assert_eq!(
            ext.table_type,
            Some(WasmTableType {
                element: WasmValType::ExternRef,
                min: 2,
                max: Some(8),
            })
        );
        let table_id = ext.id.expect("host table id");
        assert_eq!(runtime.export_table_id(instance, "ext"), Some(table_id));
        assert_eq!(runtime.table_len(table_id).unwrap(), 2);
        assert_eq!(runtime.table_get(table_id, 0).unwrap(), WasmValue::ExternRef(None));

        // wasm table.grow with an externref init token.
        assert_eq!(
            runtime
                .call(instance, "grow", &[WasmValue::ExternRef(Some(5))])
                .unwrap(),
            vec![WasmValue::I32(2)]
        );
        assert_eq!(runtime.table_len(table_id).unwrap(), 3);
        assert_eq!(
            runtime.table_get(table_id, 2).unwrap(),
            WasmValue::ExternRef(Some(5))
        );
        // wasm table.grow with null init.
        assert_eq!(
            runtime
                .call(instance, "grow", &[WasmValue::ExternRef(None)])
                .unwrap(),
            vec![WasmValue::I32(3)]
        );
        assert_eq!(runtime.table_get(table_id, 3).unwrap(), WasmValue::ExternRef(None));

        // wasm table.set/get preserve host tokens and null.
        assert_eq!(
            runtime
                .call(
                    instance,
                    "setget",
                    &[WasmValue::I32(0), WasmValue::ExternRef(Some(11))]
                )
                .unwrap(),
            vec![WasmValue::ExternRef(Some(11))]
        );
        assert_eq!(
            runtime.table_get(table_id, 0).unwrap(),
            WasmValue::ExternRef(Some(11))
        );
        assert_eq!(
            runtime
                .call(
                    instance,
                    "setget",
                    &[WasmValue::I32(1), WasmValue::ExternRef(None)]
                )
                .unwrap(),
            vec![WasmValue::ExternRef(None)]
        );
        assert_eq!(runtime.table_get(table_id, 1).unwrap(), WasmValue::ExternRef(None));
    }

    #[test]
    fn externref_table_import_and_host_callbacks_interop() {
        let bytes = wasm(r#"(module
            (import "env" "tbl" (table 2 10 externref))
            (import "env" "sink" (func $sink (param externref)))
            (import "env" "echo" (func $echo (param externref) (result externref)))
            (func (export "read") (param i32)
                local.get 0
                table.get 0
                call $sink)
            (func (export "write") (param i32 externref)
                local.get 0
                local.get 1
                table.set 0)
            (func (export "echoAt") (param i32) (result externref)
                local.get 0
                table.get 0
                call $echo)
            (func (export "grow") (param externref) (result i32)
                local.get 0
                i32.const 1
                table.grow 0)
            (func (export "tsize") (result i32)
                table.size 0)
        )"#);
        let mut runtime = WasmRuntime::new();
        let module = runtime.compile(&bytes).unwrap();
        let imports_meta = runtime.module_imports(module).unwrap();
        let tbl_meta = imports_meta
            .iter()
            .find(|i| i.name == "tbl")
            .expect("table import");
        assert_eq!(tbl_meta.kind, WasmImportKind::Table);
        assert_eq!(
            tbl_meta.table_type,
            Some(WasmTableType {
                element: WasmValType::ExternRef,
                min: 2,
                max: Some(10),
            })
        );
        let sink_meta = imports_meta
            .iter()
            .find(|i| i.name == "sink")
            .expect("sink import");
        assert_eq!(
            sink_meta.func_type.as_ref().unwrap().params,
            vec![WasmValType::ExternRef]
        );

        let table_id = runtime.create_externref_table(2, Some(10)).unwrap();
        runtime
            .table_set(table_id, 0, &WasmValue::ExternRef(Some(7)))
            .unwrap();
        let sunk = Arc::new(Mutex::new(Vec::<Option<u32>>::new()));
        let echoed = Arc::new(Mutex::new(Vec::<Option<u32>>::new()));
        let sunk_cb = Arc::clone(&sunk);
        let echoed_cb = Arc::clone(&echoed);
        let mut imports = WasmImports::new();
        imports.table("env", "tbl", table_id);
        imports.function("env", "sink", move |args, _ctx| {
            match args.first().copied() {
                Some(WasmValue::ExternRef(token)) => {
                    sunk_cb.lock().unwrap().push(token);
                    Ok(vec![])
                }
                other => Err(format!("unexpected sink arg {other:?}")),
            }
        });
        imports.function("env", "echo", move |args, _ctx| {
            match args.first().copied() {
                Some(WasmValue::ExternRef(token)) => {
                    echoed_cb.lock().unwrap().push(token);
                    // Map 7 -> 42 to prove a new host token returns to wasm.
                    let out = match token {
                        Some(7) => Some(42),
                        None => None,
                        Some(other) => Some(other),
                    };
                    Ok(vec![WasmValue::ExternRef(out)])
                }
                other => Err(format!("unexpected echo arg {other:?}")),
            }
        });
        let instance = runtime.instantiate(module, &imports).unwrap();
        assert_eq!(
            runtime.call(instance, "tsize", &[]).unwrap(),
            vec![WasmValue::I32(2)]
        );
        runtime.call(instance, "read", &[WasmValue::I32(0)]).unwrap();
        assert_eq!(*sunk.lock().unwrap(), vec![Some(7)]);
        assert_eq!(
            runtime
                .call(instance, "echoAt", &[WasmValue::I32(0)])
                .unwrap(),
            vec![WasmValue::ExternRef(Some(42))]
        );
        assert_eq!(*echoed.lock().unwrap(), vec![Some(7)]);
        // Null externref round-trips through wasm table + host callback.
        runtime
            .table_set(table_id, 1, &WasmValue::ExternRef(None))
            .unwrap();
        assert_eq!(
            runtime
                .call(instance, "echoAt", &[WasmValue::I32(1)])
                .unwrap(),
            vec![WasmValue::ExternRef(None)]
        );
        assert_eq!(*echoed.lock().unwrap(), vec![Some(7), None]);
        runtime
            .call(
                instance,
                "write",
                &[WasmValue::I32(1), WasmValue::ExternRef(Some(99))],
            )
            .unwrap();
        assert_eq!(
            runtime.table_get(table_id, 1).unwrap(),
            WasmValue::ExternRef(Some(99))
        );
        // wasm table.grow on imported externref table shares host table id.
        assert_eq!(
            runtime
                .call(instance, "grow", &[WasmValue::ExternRef(Some(55))])
                .unwrap(),
            vec![WasmValue::I32(2)]
        );
        assert_eq!(runtime.table_len(table_id).unwrap(), 3);
        assert_eq!(
            runtime.table_get(table_id, 2).unwrap(),
            WasmValue::ExternRef(Some(55))
        );
        assert_eq!(
            runtime.call(instance, "tsize", &[]).unwrap(),
            vec![WasmValue::I32(3)]
        );
    }

    #[test]
    fn reentrant_table_ops_from_host_callback_grow_set_get_exported_table() {
        let bytes = wasm(r#"(module
            (import "env" "init" (func $init (result i32)))
            (table (export "ext") 2 10 externref)
            (func (export "run") (result i32)
                call $init
                drop
                table.size 0)
            (func (export "get") (param i32) (result externref)
                local.get 0
                table.get 0)
        )"#);
        let slot = Arc::new(Mutex::new(0u32));
        let slot_cb = Arc::clone(&slot);
        let mut imports = WasmImports::new();
        imports.function("env", "init", move |_args, _ctx| {
            let id = *slot_cb.lock().unwrap();
            assert_eq!(reentrant_table_len(id).unwrap().unwrap(), 2);
            assert_eq!(
                reentrant_table_grow(id, 4, &WasmValue::ExternRef(None))
                    .unwrap()
                    .unwrap(),
                2
            );
            reentrant_table_set(id, 0, &WasmValue::ExternRef(Some(77)))
                .unwrap()
                .unwrap();
            reentrant_table_set(id, 1, &WasmValue::ExternRef(None))
                .unwrap()
                .unwrap();
            assert_eq!(
                reentrant_table_get(id, 0).unwrap().unwrap(),
                WasmValue::ExternRef(Some(77))
            );
            assert_eq!(
                reentrant_table_get(id, 4).unwrap().unwrap(),
                WasmValue::ExternRef(None)
            );
            assert!(reentrant_table_get(id, 99).unwrap().is_err());
            assert_eq!(
                reentrant_table_grow(id, 1, &WasmValue::ExternRef(Some(8)))
                    .unwrap()
                    .unwrap(),
                6
            );
            Ok(vec![WasmValue::I32(123)])
        });
        let mut runtime = WasmRuntime::new();
        let module = runtime.compile(&bytes).unwrap();
        assert!(reentrant_table_len(1).is_none());
        assert!(reentrant_table_grow(1, 1, &WasmValue::ExternRef(None)).is_none());
        assert!(reentrant_table_get(1, 0).is_none());
        assert!(reentrant_table_set(1, 0, &WasmValue::ExternRef(None)).is_none());

        let instance = runtime.instantiate(module, &imports).unwrap();
        let table_id = runtime
            .exports(instance)
            .into_iter()
            .find(|e| e.name == "ext")
            .and_then(|e| e.id)
            .expect("exported table id");
        *slot.lock().unwrap() = table_id;
        assert_eq!(runtime.table_len(table_id).unwrap(), 2);

        assert_eq!(
            runtime.call(instance, "run", &[]).unwrap(),
            vec![WasmValue::I32(7)]
        );
        assert_eq!(runtime.table_len(table_id).unwrap(), 7);
        assert_eq!(
            runtime.table_get(table_id, 0).unwrap(),
            WasmValue::ExternRef(Some(77))
        );
        assert_eq!(
            runtime.table_get(table_id, 6).unwrap(),
            WasmValue::ExternRef(Some(8))
        );
        assert_eq!(
            runtime.call(instance, "get", &[WasmValue::I32(0)]).unwrap(),
            vec![WasmValue::ExternRef(Some(77))]
        );
        assert_eq!(
            runtime.call(instance, "get", &[WasmValue::I32(4)]).unwrap(),
            vec![WasmValue::ExternRef(None)]
        );
        runtime
            .table_set(table_id, 3, &WasmValue::ExternRef(Some(5)))
            .unwrap();
        assert_eq!(
            runtime.call(instance, "get", &[WasmValue::I32(3)]).unwrap(),
            vec![WasmValue::ExternRef(Some(5))]
        );
        assert!(reentrant_table_len(table_id).is_none());
    }

    #[test]
    fn reentrant_memory_ops_from_host_callback_exported_memory_and_global() {
        let bytes = wasm(r#"(module
            (import "env" "init" (func $init (result i32)))
            (memory (export "mem") 1 4)
            (global $g (export "g") (mut i32) (i32.const 10))
            (func (export "run") (result i32)
                call $init
                drop
                i32.const 0
                i32.load)
            (func (export "load") (param i32) (result i32)
                local.get 0
                i32.load)
            (func (export "getg") (result i32)
                global.get $g)
        )"#);
        let slot = Arc::new(Mutex::new((0u32, 0u32)));
        let slot_cb = Arc::clone(&slot);
        let mut imports = WasmImports::new();
        imports.function("env", "init", move |_args, _ctx| {
            let (mem_id, global_id) = *slot_cb.lock().unwrap();
            assert_eq!(reentrant_memory_pages(mem_id).unwrap().unwrap(), 1);
            assert_eq!(
                reentrant_memory_size_bytes(mem_id).unwrap().unwrap(),
                65536
            );
            let initial = 1234i32.to_le_bytes();
            reentrant_memory_write(mem_id, 0, &initial)
                .unwrap()
                .unwrap();
            assert_eq!(
                reentrant_memory_read(mem_id, 0, 4).unwrap().unwrap(),
                initial.to_vec()
            );
            assert!(reentrant_memory_read(mem_id, 65535, 2).unwrap().is_err());
            assert!(reentrant_memory_write(mem_id, 65535, b"xy")
                .unwrap()
                .is_err());
            // Grow by 2 pages (1 -> 3); old page count is returned.
            assert_eq!(reentrant_memory_grow(mem_id, 2).unwrap().unwrap(), 1);
            assert_eq!(reentrant_memory_pages(mem_id).unwrap().unwrap(), 3);
            assert_eq!(
                reentrant_memory_size_bytes(mem_id).unwrap().unwrap(),
                196608
            );
            assert!(reentrant_memory_grow(mem_id, 2).unwrap().is_err());
            let new_page_val = 777i32.to_le_bytes();
            reentrant_memory_write(mem_id, 131080, &new_page_val)
                .unwrap()
                .unwrap();
            assert_eq!(
                reentrant_memory_read(mem_id, 131080, 4).unwrap().unwrap(),
                new_page_val.to_vec()
            );
            assert_eq!(reentrant_memory_grow(mem_id, 1).unwrap().unwrap(), 3);
            assert_eq!(reentrant_memory_pages(mem_id).unwrap().unwrap(), 4);
            assert!(reentrant_memory_grow(mem_id, 1).unwrap().is_err());

            assert_eq!(
                reentrant_global_get(global_id).unwrap().unwrap(),
                WasmValue::I32(10)
            );
            reentrant_global_set(global_id, &WasmValue::I32(20))
                .unwrap()
                .unwrap();
            assert_eq!(
                reentrant_global_get(global_id).unwrap().unwrap(),
                WasmValue::I32(20)
            );
            Ok(vec![WasmValue::I32(123)])
        });
        let mut runtime = WasmRuntime::new();
        let module = runtime.compile(&bytes).unwrap();
        // Outside a host callback there is no active reentrant context.
        assert!(reentrant_memory_pages(1).is_none());
        assert!(reentrant_memory_size_bytes(1).is_none());
        assert!(reentrant_memory_read(1, 0, 1).is_none());
        assert!(reentrant_memory_write(1, 0, &[1]).is_none());
        assert!(reentrant_memory_grow(1, 1).is_none());
        assert!(reentrant_global_get(1).is_none());
        assert!(reentrant_global_set(1, &WasmValue::I32(1)).is_none());

        let instance = runtime.instantiate(module, &imports).unwrap();
        let exports = runtime.exports(instance);
        let mem_id = exports
            .iter()
            .find(|e| e.name == "mem")
            .and_then(|e| e.id)
            .expect("exported memory id");
        let global_id = exports
            .iter()
            .find(|e| e.name == "g")
            .and_then(|e| e.id)
            .expect("exported global id");
        *slot.lock().unwrap() = (mem_id, global_id);

        // Wasm observes bytes/writes/growth done reentrantly by the callback.
        assert_eq!(
            runtime.call(instance, "run", &[]).unwrap(),
            vec![WasmValue::I32(1234)]
        );
        assert_eq!(runtime.memory_pages(mem_id).unwrap(), 4);
        assert_eq!(
            runtime
                .call(instance, "load", &[WasmValue::I32(131080)])
                .unwrap(),
            vec![WasmValue::I32(777)]
        );
        assert_eq!(
            runtime.memory_read(mem_id, 131080, 4).unwrap(),
            777i32.to_le_bytes().to_vec()
        );
        assert_eq!(
            runtime.call(instance, "getg", &[]).unwrap(),
            vec![WasmValue::I32(20)]
        );
        assert_eq!(runtime.global_get(global_id).unwrap(), WasmValue::I32(20));

        // Normal non-reentrant paths share the same host-state maps.
        runtime.memory_write(mem_id, 12, b"ok").unwrap();
        assert_eq!(runtime.memory_read(mem_id, 12, 2).unwrap(), b"ok");
        assert!(reentrant_memory_pages(mem_id).is_none());
    }

    #[test]
    fn reentrant_memory_ops_from_host_callback_imported_memory_shared_map() {
        let bytes = wasm(r#"(module
            (import "env" "mem" (memory 1 4))
            (import "env" "init" (func $init (result i32)))
            (func (export "run") (result i32)
                call $init
                drop
                i32.const 0
                i32.load)
            (func (export "load") (param i32) (result i32)
                local.get 0
                i32.load)
        )"#);
        let mut runtime = WasmRuntime::new();
        let mem_id = runtime.create_memory(1, Some(4)).unwrap();
        runtime.memory_write(mem_id, 0, &999i32.to_le_bytes()).unwrap();
        let slot = Arc::new(Mutex::new(mem_id));
        let slot_cb = Arc::clone(&slot);
        let mut imports = WasmImports::new();
        imports.memory("env", "mem", mem_id);
        imports.function("env", "init", move |_args, _ctx| {
            let id = *slot_cb.lock().unwrap();
            // Sees the bytes written through the normal runtime path.
            assert_eq!(
                reentrant_memory_read(id, 0, 4).unwrap().unwrap(),
                999i32.to_le_bytes().to_vec()
            );
            reentrant_memory_write(id, 8, &321i32.to_le_bytes())
                .unwrap()
                .unwrap();
            assert_eq!(reentrant_memory_grow(id, 1).unwrap().unwrap(), 1);
            assert_eq!(reentrant_memory_pages(id).unwrap().unwrap(), 2);
            reentrant_memory_write(id, 65552, &555i32.to_le_bytes())
                .unwrap()
                .unwrap();
            assert_eq!(
                reentrant_memory_read(id, 65552, 4).unwrap().unwrap(),
                555i32.to_le_bytes().to_vec()
            );
            Ok(vec![WasmValue::I32(0)])
        });
        let module = runtime.compile(&bytes).unwrap();
        let instance = runtime.instantiate(module, &imports).unwrap();
        assert_eq!(
            runtime.call(instance, "run", &[]).unwrap(),
            vec![WasmValue::I32(999)]
        );
        assert_eq!(runtime.memory_pages(mem_id).unwrap(), 2);
        assert_eq!(
            runtime.memory_read(mem_id, 8, 4).unwrap(),
            321i32.to_le_bytes().to_vec()
        );
        assert_eq!(
            runtime
                .call(instance, "load", &[WasmValue::I32(65552)])
                .unwrap(),
            vec![WasmValue::I32(555)]
        );
        assert!(reentrant_memory_read(mem_id, 0, 1).is_none());
    }

    #[test]
    fn long_underscore_closure_export_name_is_preserved_and_callable() {
        let name = "wasm_bindgen__convert__closures_____invoke__h0f5548a976d30517";
        let src = format!(
            r#"(module (func (export "{name}") (param i32 i32 externref externref) (result i32) i32.const 42))"#
        );
        let bytes = wasm(&src);
        let mut lazy = WasmLazy::default();
        let module = lazy.compile(&bytes).unwrap();
        let mod_exports = lazy.module_exports(module).unwrap();
        assert!(mod_exports.iter().any(|e| e.name == name));
        let instance = lazy.instantiate(module, &WasmImports::new()).unwrap();
        let inst_exports = lazy.exports(instance);
        let meta = inst_exports
            .iter()
            .find(|e| e.name == name && e.kind == WasmExportKind::Func)
            .expect("long underscore export metadata");
        assert_eq!(meta.name, name);
        assert_eq!(
            lazy.call(
                instance,
                name,
                &[
                    WasmValue::I32(0),
                    WasmValue::I32(0),
                    WasmValue::ExternRef(None),
                    WasmValue::ExternRef(None),
                ]
            )
            .unwrap(),
            vec![WasmValue::I32(42)]
        );
    }

    #[test]
    fn reentrant_call_exports_from_host_callback_including_nested_callbacks() {
        let bytes = wasm(r#"(module
            (import "env" "invoke" (func $invoke (param i32) (result i32)))
            (import "env" "inner" (func $inner (result i32)))
            (func (export "echoRef") (param externref) (result externref)
                local.get 0)
            (func (export "closure") (param i32) (result i32)
                call $inner
                local.get 0
                i32.add)
            (func (export "run") (param i32) (result i32)
                local.get 0
                call $invoke
                i32.const 1
                i32.add)
        )"#);
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let invoke_log = Arc::clone(&log);
        let inner_log = Arc::clone(&log);
        let mut imports = WasmImports::new();
        imports.function("env", "inner", move |_args, _ctx| {
            inner_log.lock().unwrap().push("inner".to_string());
            // Nested host callback can reentrantly call an exported function.
            let echoed = reentrant_call("echoRef", &[WasmValue::ExternRef(Some(88))])
                .expect("nested callback active")
                .expect("nested reentrant call");
            assert_eq!(echoed, vec![WasmValue::ExternRef(Some(88))]);
            Ok(vec![WasmValue::I32(100)])
        });
        imports.function("env", "invoke", move |args, ctx| {
            let arg = match args.first().copied() {
                Some(WasmValue::I32(v)) => v,
                other => return Err(format!("bad invoke arg {other:?}")),
            };
            invoke_log.lock().unwrap().push(format!("invoke:{arg}"));
            // Signature helper works without a WasmRuntime reference.
            assert_eq!(
                reentrant_export_signature("closure").unwrap().unwrap(),
                WasmFuncType {
                    params: vec![WasmValType::I32],
                    results: vec![WasmValType::I32],
                }
            );
            assert!(reentrant_export_signature("missing_export")
                .unwrap()
                .is_err());
            // Exported closure call via name, with externref token round-trip.
            let echoed = reentrant_call("echoRef", &[WasmValue::ExternRef(Some(77))])
                .unwrap()
                .unwrap();
            assert_eq!(echoed, vec![WasmValue::ExternRef(Some(77))]);
            let null_echo = reentrant_call("echoRef", &[WasmValue::ExternRef(None)])
                .unwrap()
                .unwrap();
            assert_eq!(null_echo, vec![WasmValue::ExternRef(None)]);
            // Call via a Func handle exported from the active caller as well.
            match ctx.get_export("echoRef") {
                Some(Extern::Func(func)) => {
                    let out = reentrant_call_func(&func, &[WasmValue::ExternRef(Some(55))])
                        .unwrap()
                        .unwrap();
                    assert_eq!(out, vec![WasmValue::ExternRef(Some(55))]);
                }
                other => panic!("echoRef export missing: {other:?}"),
            }
            // Reentrant call into a closure that itself calls a host callback.
            let closure_out = reentrant_call("closure", &[WasmValue::I32(10)])
                .unwrap()
                .unwrap();
            assert_eq!(closure_out, vec![WasmValue::I32(110)]);
            // After nested callback returns, the outer caller pointer is restored.
            let after = reentrant_call("echoRef", &[WasmValue::ExternRef(Some(99))])
                .unwrap()
                .unwrap();
            assert_eq!(after, vec![WasmValue::ExternRef(Some(99))]);
            assert!(reentrant_call("missing_export", &[]).unwrap().is_err());
            assert!(reentrant_call("closure", &[]).unwrap().is_err(), "arg count");
            assert!(
                reentrant_call("closure", &[WasmValue::ExternRef(None)])
                    .unwrap()
                    .is_err(),
                "arg type"
            );
            let closure_value = match closure_out[0] {
                WasmValue::I32(v) => v,
                other => panic!("unexpected closure result {other:?}"),
            };
            Ok(vec![WasmValue::I32(closure_value)])
        });
        let mut runtime = WasmRuntime::new();
        let module = runtime.compile(&bytes).unwrap();
        assert!(reentrant_call("run", &[WasmValue::I32(1)]).is_none());
        let instance = runtime.instantiate(module, &imports).unwrap();
        assert!(reentrant_call("run", &[WasmValue::I32(1)]).is_none());
        assert!(reentrant_export_signature("closure").is_none());
        assert_eq!(
            runtime.call(instance, "run", &[WasmValue::I32(4)]).unwrap(),
            vec![WasmValue::I32(111)]
        );
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "invoke:4".to_string(),
                "inner".to_string(),
            ]
        );
        // Normal non-reentrant wasm call still works afterward.
        let direct = runtime
            .call(instance, "closure", &[WasmValue::I32(5)])
            .unwrap();
        assert_eq!(direct, vec![WasmValue::I32(105)]);
    }

    #[test]
    fn funcref_table_tokens_export_import_grow_and_call_indirect() {
        let bytes = wasm(r#"(module
            (type $bin (func (param i32 i32) (result i32)))
            (type $unary (func (param i32) (result i32)))
            (import "env" "callback" (func $callback (param i32) (result i32)))
            (table $ft (export "tbl") 3 6 funcref)
            (func $add (export "add") (type $bin) (param i32 i32) (result i32)
                local.get 0 local.get 1 i32.add)
            (func $inc (export "inc") (type $unary) (param i32) (result i32)
                local.get 0 i32.const 1 i32.add)
            (elem (table $ft) (i32.const 0) func $add)
            (func (export "callAdd") (param i32 i32) (result i32)
                local.get 0 local.get 1 i32.const 0 call_indirect (type $bin))
            (func (export "dispatchUnary") (param i32 i32) (result i32)
                local.get 0 local.get 1 call_indirect (type $unary))
        )"#);
        let mut imports = WasmImports::new();
        imports.function("env", "callback", |args, _ctx| match args.first() {
            Some(WasmValue::I32(v)) => Ok(vec![WasmValue::I32(v * 3)]),
            other => Err(format!("bad callback arg {other:?}")),
        });
        let mut runtime = WasmRuntime::new();
        let module = runtime.compile(&bytes).unwrap();
        let exports_meta = runtime.module_exports(module).unwrap();
        let tbl_meta = exports_meta
            .iter()
            .find(|e| e.name == "tbl")
            .expect("table export metadata");
        assert_eq!(tbl_meta.kind, WasmExportKind::Table);
        assert_eq!(
            tbl_meta.table_type,
            Some(WasmTableType {
                element: WasmValType::FuncRef,
                min: 3,
                max: Some(6),
            })
        );
        assert_eq!(
            runtime
                .module_imports(module)
                .unwrap()
                .iter()
                .find(|i| i.name == "callback")
                .unwrap()
                .func_type
                .as_ref()
                .unwrap()
                .params,
            vec![WasmValType::I32]
        );

        let instance = runtime.instantiate(module, &imports).unwrap();
        assert_eq!(runtime.host_func_count(), 1);
        let table_id = runtime
            .exports(instance)
            .into_iter()
            .find(|e| e.name == "tbl")
            .and_then(|e| e.id)
            .expect("exported funcref table id");
        assert_eq!(runtime.table_len(table_id).unwrap(), 3);

        // Active element segment populated slot 0 with the exported `$add`.
        let add_token = runtime.func_token_for_export(instance, "add").unwrap();
        let inc_token = runtime.func_token_for_export(instance, "inc").unwrap();
        let cb_token = runtime.func_token_for_import(instance, "env", "callback").unwrap();
        assert_ne!(add_token, inc_token);
        assert_ne!(add_token, cb_token);
        assert_eq!(
            runtime.table_get_func(table_id, 0).unwrap(),
            Some(add_token),
            "element-segment function and export token must be interned identically"
        );
        assert_eq!(runtime.table_get_func(table_id, 1).unwrap(), None);
        assert_eq!(
            runtime.func_token_for_export(instance, "add").unwrap(),
            add_token,
            "token interning is stable"
        );
        assert!(runtime.func_token_for_export(instance, "nope").is_err());
        assert!(runtime.func_token_for_import(instance, "env", "nope").is_err());

        // call_indirect already works with the element-segment entry.
        assert_eq!(
            runtime
                .call(instance, "callAdd", &[WasmValue::I32(20), WasmValue::I32(22)])
                .unwrap(),
            vec![WasmValue::I32(42)]
        );

        // Store exported + imported function tokens into host funcref slots.
        runtime
            .table_set_func(table_id, 1, Some(inc_token))
            .unwrap();
        runtime
            .table_set_func(table_id, 2, Some(cb_token))
            .unwrap();
        assert_eq!(
            runtime.table_get_func(table_id, 1).unwrap(),
            Some(inc_token)
        );
        assert_eq!(runtime.table_get_func(table_id, 2).unwrap(), Some(cb_token));
        assert_eq!(
            runtime
                .call(
                    instance,
                    "dispatchUnary",
                    &[WasmValue::I32(41), WasmValue::I32(1)]
                )
                .unwrap(),
            vec![WasmValue::I32(42)],
            "indirect call into exported function via host-set funcref"
        );
        assert_eq!(
            runtime
                .call(
                    instance,
                    "dispatchUnary",
                    &[WasmValue::I32(7), WasmValue::I32(2)]
                )
                .unwrap(),
            vec![WasmValue::I32(21)],
            "indirect call into imported host callback via funcref token"
        );

        // Token-based direct calls and signatures.
        assert_eq!(
            runtime
                .call_func_token(add_token, &[WasmValue::I32(4), WasmValue::I32(5)])
                .unwrap(),
            vec![WasmValue::I32(9)]
        );
        assert_eq!(
            runtime
                .call_func_token(cb_token, &[WasmValue::I32(6)])
                .unwrap(),
            vec![WasmValue::I32(18)]
        );
        assert_eq!(
            runtime.func_type_for_token(inc_token).unwrap(),
            WasmFuncType {
                params: vec![WasmValType::I32],
                results: vec![WasmValType::I32],
            }
        );
        assert!(runtime.func_type_for_token(999_999).is_err());
        assert!(runtime
            .call_func_token(add_token, &[WasmValue::I32(1)])
            .is_err());
        assert!(runtime
            .call_func_token(add_token, &[WasmValue::I32(1), WasmValue::I64(2)])
            .is_err());
        assert!(runtime.call_func_token(999_999, &[]).is_err());

        // Null funcref slot traps on call_indirect.
        runtime.table_set_func(table_id, 0, None).unwrap();
        assert_eq!(runtime.table_get_func(table_id, 0).unwrap(), None);
        let trap = runtime
            .call(instance, "callAdd", &[WasmValue::I32(1), WasmValue::I32(2)])
            .unwrap_err()
            .to_lowercase();
        assert!(
            trap.contains("null") || trap.contains("uninitialized") || trap.contains("indirect"),
            "unexpected null funcref trap: {trap}"
        );

        // Wrong token / wrong table element type are rejected cleanly.
        assert!(runtime.table_set_func(table_id, 1, Some(999_999)).is_err());
        assert!(runtime.table_get_func(999_999, 0).is_err());
        let ext_table = runtime.create_externref_table(1, None).unwrap();
        assert!(runtime.table_get_func(ext_table, 0).is_err());
        assert!(runtime.table_set_func(ext_table, 0, Some(inc_token)).is_err());
        assert!(runtime.table_grow_func(ext_table, 1, None).is_err());
        assert!(runtime
            .table_set(ext_table, 0, &WasmValue::ExternRef(Some(3)))
            .is_ok());
        assert_eq!(
            runtime.table_get(ext_table, 0).unwrap(),
            WasmValue::ExternRef(Some(3))
        );

        // Grow with token fill value returns old length and fills new slots.
        assert_eq!(runtime.table_grow_func(table_id, 2, Some(inc_token)).unwrap(), 3);
        assert_eq!(runtime.table_len(table_id).unwrap(), 5);
        assert_eq!(runtime.table_get_func(table_id, 3).unwrap(), Some(inc_token));
        assert_eq!(runtime.table_get_func(table_id, 4).unwrap(), Some(inc_token));
        assert_eq!(
            runtime
                .call(
                    instance,
                    "dispatchUnary",
                    &[WasmValue::I32(9), WasmValue::I32(4)]
                )
                .unwrap(),
            vec![WasmValue::I32(10)]
        );
        assert_eq!(runtime.table_grow_func(table_id, 0, None).unwrap(), 5);
        assert!(runtime.table_grow_func(table_id, 2, None).is_err(), "max 6");
        assert!(runtime.table_grow_func(table_id, 1, Some(999_999)).is_err());

        // Host token/closure cleanup on drop_instance. Exported tables stay
        // alive (JS may still hold a Table wrapper) until explicitly released.
        runtime.drop_instance(instance).unwrap();
        assert_eq!(runtime.host_func_count(), 0);
        assert!(runtime.func_token_for_import(instance, "env", "callback").is_err());
        assert_eq!(runtime.table_len(table_id).unwrap(), 5);
        runtime.release_table(table_id).unwrap();
        assert!(runtime.table_len(table_id).is_err());
    }

    #[test]
    fn imported_funcref_table_host_tokens_and_call_indirect() {
        let bytes = wasm(r#"(module
            (type $unary (func (param i32) (result i32)))
            (import "env" "tbl" (table $t 2 4 funcref))
            (func $double (export "double") (type $unary) (param i32) (result i32)
                local.get 0 i32.const 2 i32.mul)
            (func (export "call") (param i32 i32) (result i32)
                local.get 0 local.get 1 call_indirect (type $unary))
        )"#);
        let mut runtime = WasmRuntime::new();
        let host_table = runtime.create_table(2, Some(4)).unwrap();
        let mut imports = WasmImports::new();
        imports.table("env", "tbl", host_table);
        let module = runtime.compile(&bytes).unwrap();
        let meta = runtime
            .module_imports(module)
            .unwrap()
            .into_iter()
            .find(|i| i.name == "tbl")
            .expect("table import metadata");
        assert_eq!(meta.kind, WasmImportKind::Table);
        assert_eq!(
            meta.table_type,
            Some(WasmTableType {
                element: WasmValType::FuncRef,
                min: 2,
                max: Some(4),
            })
        );
        let instance = runtime.instantiate(module, &imports).unwrap();
        // Imported funcref table is still the host table id and empty slots
        // are null funcrefs.
        assert_eq!(runtime.table_len(host_table).unwrap(), 2);
        assert_eq!(runtime.table_get_func(host_table, 0).unwrap(), None);
        let trap = runtime
            .call(instance, "call", &[WasmValue::I32(1), WasmValue::I32(0)])
            .unwrap_err()
            .to_lowercase();
        assert!(
            trap.contains("null") || trap.contains("uninitialized") || trap.contains("indirect"),
            "{trap}"
        );

        let token = runtime.func_token_for_export(instance, "double").unwrap();
        runtime
            .table_set_func(host_table, 0, Some(token))
            .unwrap();
        assert_eq!(runtime.table_get_func(host_table, 0).unwrap(), Some(token));
        assert_eq!(
            runtime
                .call(instance, "call", &[WasmValue::I32(21), WasmValue::I32(0)])
                .unwrap(),
            vec![WasmValue::I32(42)]
        );
        // The export has the same token as the value read from the table.
        assert_eq!(
            runtime.table_get_func(host_table, 0).unwrap(),
            Some(runtime.func_token_for_export(instance, "double").unwrap())
        );
    }

    #[test]
    fn externref_globals_imported_exported_and_null_roundtrip() {
        let bytes = wasm(r#"(module
            (import "env" "eg" (global $eg (mut externref)))
            (global $egx (export "egx") (mut externref) (ref.null extern))
            (func (export "getE") (result externref) global.get $eg)
            (func (export "setE") (param externref) local.get 0 global.set $eg)
            (func (export "getX") (result externref) global.get $egx)
            (func (export "setX") (param externref) local.get 0 global.set $egx)
        )"#);
        let mut runtime = WasmRuntime::new();
        let gid = runtime
            .create_global(WasmValue::ExternRef(Some(11)), true)
            .unwrap();
        let mut imports = WasmImports::new();
        imports.global("env", "eg", gid);
        let module = runtime.compile(&bytes).unwrap();
        let import_meta = runtime
            .module_imports(module)
            .unwrap()
            .into_iter()
            .find(|i| i.name == "eg")
            .unwrap();
        assert_eq!(
            import_meta.global_type,
            Some(WasmGlobalType {
                value_type: WasmValType::ExternRef,
                mutable: true,
            })
        );
        let instance = runtime.instantiate(module, &imports).unwrap();
        assert_eq!(
            runtime.call(instance, "getE", &[]).unwrap(),
            vec![WasmValue::ExternRef(Some(11))]
        );
        runtime
            .call(instance, "setE", &[WasmValue::ExternRef(Some(99))])
            .unwrap();
        assert_eq!(runtime.global_get(gid).unwrap(), WasmValue::ExternRef(Some(99)));
        runtime
            .call(instance, "setE", &[WasmValue::ExternRef(None)])
            .unwrap();
        assert_eq!(runtime.global_get(gid).unwrap(), WasmValue::ExternRef(None));

        let ex_id = runtime
            .exports(instance)
            .into_iter()
            .find(|e| e.name == "egx")
            .and_then(|e| e.id)
            .expect("exported externref global id");
        assert_eq!(
            runtime.table_type(ex_id).is_err(),
            true,
            "global id is not a table"
        );
        assert_eq!(runtime.global_get(ex_id).unwrap(), WasmValue::ExternRef(None));
        runtime
            .call(instance, "setX", &[WasmValue::ExternRef(Some(5))])
            .unwrap();
        assert_eq!(
            runtime.call(instance, "getX", &[]).unwrap(),
            vec![WasmValue::ExternRef(Some(5))]
        );
        runtime.global_set(ex_id, WasmValue::ExternRef(Some(8))).unwrap();
        assert_eq!(
            runtime.call(instance, "getX", &[]).unwrap(),
            vec![WasmValue::ExternRef(Some(8))]
        );
        // Host tokens are cached: same token always refers to same externref.
        assert_eq!(
            runtime.call(instance, "getX", &[]).unwrap(),
            vec![WasmValue::ExternRef(Some(8))]
        );
        assert!(runtime.global_set(ex_id, WasmValue::I32(1)).is_err());
        // Released globals are rejected by later host lookups.
        runtime.release_global(ex_id).unwrap();
        assert!(runtime.global_get(ex_id).is_err());
        assert!(runtime.release_global(ex_id).is_err());
    }

    #[test]
    fn call_argument_count_type_validation_and_trap_messages() {
        let bytes = wasm(r#"(module
            (func (export "f") (param i32 i64 f32 f64 externref) (result i32)
                i32.const 7)
            (func (export "div") (param i32 i32) (result i32)
                local.get 0 local.get 1 i32.div_s)
            (func (export "unreachable") unreachable)
            (memory (export "mem") 1)
            (func (export "load") (param i32) (result i32)
                local.get 0 i32.load)
        )"#);
        let mut runtime = WasmRuntime::new();
        let module = runtime.compile(&bytes).unwrap();
        let instance = runtime.instantiate(module, &WasmImports::new()).unwrap();

        let valid = [
            WasmValue::I32(1),
            WasmValue::I64(2),
            WasmValue::F32(3.0),
            WasmValue::F64(4.0),
            WasmValue::ExternRef(Some(5)),
        ];
        assert_eq!(
            runtime.call(instance, "f", &valid).unwrap(),
            vec![WasmValue::I32(7)]
        );
        let count = runtime
            .call(instance, "f", &valid[..4])
            .unwrap_err()
            .to_lowercase();
        assert!(count.contains("argument count"), "count error: {count}");
        let mut wrong = valid.to_vec();
        wrong[0] = WasmValue::I64(1);
        let ty = runtime.call(instance, "f", &wrong).unwrap_err();
        assert!(ty.contains("argument type"), "type error: {ty}");
        assert!(ty.contains("I32") && ty.contains("I64"), "type text: {ty}");
        let mut wrong = valid.to_vec();
        wrong[4] = WasmValue::I32(5);
        assert!(runtime.call(instance, "f", &wrong).is_err());
        let mut wrong = valid.to_vec();
        wrong[2] = WasmValue::F64(3.0);
        assert!(runtime.call(instance, "f", &wrong).is_err());

        let div = runtime
            .call(instance, "div", &[WasmValue::I32(1), WasmValue::I32(0)])
            .unwrap_err()
            .to_lowercase();
        assert!(
            div.contains("divide") || div.contains("division"),
            "div trap: {div}"
        );
        let unreachable = runtime
            .call(instance, "unreachable", &[])
            .unwrap_err()
            .to_lowercase();
        assert!(unreachable.contains("unreachable"), "trap: {unreachable}");
        let oob = runtime
            .call(instance, "load", &[WasmValue::I32(65536)])
            .unwrap_err()
            .to_lowercase();
        assert!(
            oob.contains("out of bounds") || oob.contains("oob"),
            "oob trap: {oob}"
        );

        // Token-based calls enforce the same count/type validation.
        let token = runtime.func_token_for_export(instance, "f").unwrap();
        assert!(runtime
            .call_func_token(token, &valid[..3])
            .unwrap_err()
            .contains("argument count"));
        assert!(runtime
            .call_func_token(token, &[WasmValue::I32(1)])
            .is_err());
    }

    #[test]
    fn wasm_feature_support_validation_multi_memory_and_segments() {
        let support = wasm_feature_support();
        assert_eq!(support, WasmFeatureSupport::current());
        assert!(support.multi_memory);
        assert!(support.reference_types);
        assert!(support.bulk_memory);
        assert!(support.multi_value);
        assert!(!support.memory64, "wasmi memory64 feature is disabled");
        assert!(!support.simd);
        assert!(!support.shared_memory);

        // Detailed validation diagnostics.
        let empty = wasm(r#"(module)"#);
        assert!(validate(&empty));
        assert!(validate_detailed(&empty).is_ok());
        assert!(!validate(b"definitely not wasm"));
        let invalid = validate_detailed(b"definitely not wasm").unwrap_err();
        assert!(invalid.contains("invalid wasm module"), "{invalid}");
        let mut runtime = WasmRuntime::new();
        assert!(runtime.validate(&empty));
        assert!(runtime.validate_detailed(&empty).is_ok());
        assert!(runtime.validate_detailed(b"\0asm\x01\0\0\0").is_ok());

        // memory64 / shared memories / SIMD are rejected under this config.
        let memory64 = wasm(r#"(module (memory i64 1))"#);
        assert!(!validate(&memory64), "memory64 must be rejected");
        let shared = wasm(r#"(module (memory 1 1 shared))"#);
        assert!(!validate(&shared), "shared memory must be rejected");

        // Multiple memories validate and instantiate with independent host ids.
        let multi = wasm(r#"(module
            (memory (export "a") 1 3)
            (memory (export "b") 2 4)
        )"#);
        assert!(validate(&multi));
        let module = runtime.compile(&multi).unwrap();
        let instance = runtime.instantiate(module, &WasmImports::new()).unwrap();
        let exports = runtime.exports(instance);
        let a = exports.iter().find(|e| e.name == "a").unwrap();
        let b = exports.iter().find(|e| e.name == "b").unwrap();
        assert_eq!(a.kind, WasmExportKind::Memory);
        assert_eq!(b.kind, WasmExportKind::Memory);
        let (a_id, b_id) = (a.id.unwrap(), b.id.unwrap());
        assert_ne!(a_id, b_id);
        assert_eq!(runtime.memory_pages(a_id).unwrap(), 1);
        assert_eq!(runtime.memory_pages(b_id).unwrap(), 2);
        runtime.memory_write(a_id, 0, b"alpha").unwrap();
        runtime.memory_write(b_id, 0, b"beta!").unwrap();
        assert_eq!(runtime.memory_read(a_id, 0, 5).unwrap(), b"alpha");
        assert_eq!(runtime.memory_read(b_id, 0, 5).unwrap(), b"beta!");
        assert_eq!(runtime.release_memory(b_id), Ok(()));
        assert!(runtime.memory_pages(b_id).is_err());
        assert_eq!(runtime.memory_pages(a_id).unwrap(), 1);
        runtime.drop_instance(instance).unwrap();

        // Start function runs once at instantiation and can touch globals/memory.
        let start_mod = wasm(r#"(module
            (memory (export "mem") 1)
            (global $g (mut i32) (i32.const 0))
            (func $start
                i32.const 7 global.set $g
                i32.const 0 i32.const 123 i32.store)
            (start $start)
            (func (export "get") (result i32) global.get $g)
            (func (export "load") (result i32) i32.const 0 i32.load)
        )"#);
        let module = runtime.compile(&start_mod).unwrap();
        let instance = runtime.instantiate(module, &WasmImports::new()).unwrap();
        assert_eq!(runtime.call(instance, "get", &[]).unwrap(), vec![WasmValue::I32(7)]);
        assert_eq!(runtime.call(instance, "load", &[]).unwrap(), vec![WasmValue::I32(123)]);
        let mem_id = runtime.export_memory_id(instance, "mem").unwrap();
        assert_eq!(runtime.memory_read(mem_id, 0, 4).unwrap(), 123i32.to_le_bytes().to_vec());

        // Data segments initialize memory; out-of-bounds data/elem segments and
        // oversized declared limits fail at instantiation with a diagnostic.
        let data_mod = wasm(r#"(module
            (memory (export "mem") 1)
            (data (i32.const 8) "hello")
            (func (export "load") (result i32) i32.const 8 i32.load8_u)
        )"#);
        let module = runtime.compile(&data_mod).unwrap();
        let instance = runtime.instantiate(module, &WasmImports::new()).unwrap();
        let mem_id = runtime.export_memory_id(instance, "mem").unwrap();
        assert_eq!(runtime.memory_read(mem_id, 8, 5).unwrap(), b"hello");
        let bad_data = wasm(r#"(module (memory 1) (data (i32.const 65535) "ab"))"#);
        let bad_data_module = runtime.compile(&bad_data).unwrap();
        let err = runtime
            .instantiate(bad_data_module, &WasmImports::new())
            .unwrap_err();
        assert!(err.contains("instantiate"), "bad data segment error: {err}");
        let bad_elem = wasm(r#"(module
            (table 1 funcref)
            (func $f)
            (elem (i32.const 1) func $f)
        )"#);
        let bad_elem_module = runtime.compile(&bad_elem).unwrap();
        let err = runtime
            .instantiate(bad_elem_module, &WasmImports::new())
            .unwrap_err();
        assert!(err.contains("instantiate"), "bad element segment error: {err}");
        let huge_table = wasm(r#"(module (table 2000000 funcref))"#);
        let module = runtime.compile(&huge_table).unwrap();
        assert!(runtime.instantiate(module, &WasmImports::new()).is_err());
        let huge_memory = wasm(r#"(module (memory 4097))"#);
        let module = runtime.compile(&huge_memory).unwrap();
        assert!(runtime.instantiate(module, &WasmImports::new()).is_err());
    }

    #[test]
    fn failed_instantiate_cleans_host_funcs_and_release_resources() {
        // A start function that calls a host import and then traps must not
        // leak the host closure registration.
        let traps_after_import = wasm(r#"(module
            (import "env" "f" (func $f))
            (func $start call $f unreachable)
            (start $start)
        )"#);
        let called = Arc::new(Mutex::new(false));
        let called_cb = Arc::clone(&called);
        let mut imports = WasmImports::new();
        imports.function("env", "f", move |_args, _ctx| {
            *called_cb.lock().unwrap() = true;
            Ok(vec![])
        });
        let mut runtime = WasmRuntime::new();
        let module = runtime.compile(&traps_after_import).unwrap();
        let err = runtime.instantiate(module, &imports).unwrap_err();
        assert!(err.contains("instantiate"), "start trap error: {err}");
        assert!(*called.lock().unwrap(), "import callback should have run");
        assert_eq!(runtime.host_func_count(), 0, "failed start leaked host func");

        // Missing import also cleans up earlier registered host funcs.
        let two_imports = wasm(r#"(module
            (import "env" "ok" (func $ok))
            (import "env" "missing" (func $missing))
        )"#);
        let mut imports = WasmImports::new();
        imports.function("env", "ok", |_args, _ctx| Ok(vec![]));
        let module = runtime.compile(&two_imports).unwrap();
        let err = runtime.instantiate(module, &imports).unwrap_err();
        assert!(err.contains("missing"), "missing import error: {err}");
        assert_eq!(runtime.host_func_count(), 0);

        // Successful instance registers one closure; drop_instance frees it.
        let ok_mod = wasm(r#"(module
            (import "env" "ok" (func $ok (result i32)))
            (func (export "run") (result i32) call $ok)
        )"#);
        let mut imports = WasmImports::new();
        imports.function("env", "ok", |_args, _ctx| Ok(vec![WasmValue::I32(5)]));
        let module = runtime.compile(&ok_mod).unwrap();
        let instance = runtime.instantiate(module, &imports).unwrap();
        assert_eq!(runtime.host_func_count(), 1);
        assert_eq!(runtime.call(instance, "run", &[]).unwrap(), vec![WasmValue::I32(5)]);
        runtime.drop_instance(instance).unwrap();
        assert_eq!(runtime.host_func_count(), 0);
        assert!(runtime.drop_instance(instance).is_err());

        // Explicit release hooks remove host-created externals.
        let mem = runtime.create_memory(1, Some(2)).unwrap();
        let global = runtime.create_global(WasmValue::I32(9), true).unwrap();
        let table = runtime.create_externref_table(1, None).unwrap();
        assert!(runtime.memory_pages(mem).is_ok());
        assert!(runtime.global_get(global).is_ok());
        assert!(runtime.table_len(table).is_ok());
        runtime.release_memory(mem).unwrap();
        runtime.release_global(global).unwrap();
        runtime.release_table(table).unwrap();
        assert!(runtime.memory_pages(mem).is_err());
        assert!(runtime.global_get(global).is_err());
        assert!(runtime.table_len(table).is_err());
        assert!(runtime.release_memory(mem).is_err());
        assert!(runtime.release_global(global).is_err());
        assert!(runtime.release_table(table).is_err());

        // Lazy wrapper forwards the new token/release APIs.
        let lazy = WasmLazy::default();
        assert!(lazy.validate_detailed(b"nope").is_err());
        assert!(!lazy.is_initialized());
        assert!(lazy.func_type_for_token(1).is_err());
        assert_eq!(lazy.host_func_count(), 0);
    }

    #[test]
    fn reentrant_funcref_table_token_ops_from_host_callback() {
        let bytes = wasm(r#"(module
            (type $bin (func (param i32 i32) (result i32)))
            (import "env" "init" (func $init (result i32)))
            (table (export "ext") 1 4 funcref)
            (func $add (export "add") (type $bin) (param i32 i32) (result i32)
                local.get 0 local.get 1 i32.add)
            (func (export "run") (param i32) (result i32)
                call $init drop
                local.get 0 i32.const 10 i32.const 0 call_indirect (type $bin))
        )"#);
        let table_slot = Arc::new(Mutex::new(0u32));
        let observed = Arc::new(Mutex::new(Vec::<String>::new()));
        let slot_cb = Arc::clone(&table_slot);
        let observed_cb = Arc::clone(&observed);
        let mut imports = WasmImports::new();
        imports.function("env", "init", move |_args, _ctx| {
            let table_id = *slot_cb.lock().unwrap();
            // Inside a callback the reentrant entry points are active, but
            // unknown ids/tokens still report normal errors.
            assert!(reentrant_table_len(999_999).unwrap().is_err());
            assert!(reentrant_export_func_token("missing").unwrap().is_err());
            assert!(reentrant_table_get_func(999_999, 0).unwrap().is_err());
            assert!(reentrant_table_set_func(999_999, 0, None).unwrap().is_err());
            assert!(reentrant_call_func_token(999_999, &[]).unwrap().is_err());
            assert!(reentrant_func_type_for_token(999_999).unwrap().is_err());

            let token = reentrant_export_func_token("add")
                .expect("active callback")
                .expect("export token");
            reentrant_table_set_func(table_id, 0, Some(token))
                .unwrap()
                .unwrap();
            assert_eq!(
                reentrant_table_get_func(table_id, 0)
                    .unwrap()
                    .unwrap(),
                Some(token)
            );
            assert_eq!(
                reentrant_func_type_for_token(token).unwrap().unwrap(),
                WasmFuncType {
                    params: vec![WasmValType::I32, WasmValType::I32],
                    results: vec![WasmValType::I32],
                }
            );
            // Nested reentrant call through the token while the host callback
            // is still on the stack.
            assert_eq!(
                reentrant_call_func_token(token, &[WasmValue::I32(3), WasmValue::I32(4)])
                    .unwrap()
                    .unwrap(),
                vec![WasmValue::I32(7)]
            );
            // Grow with token fill and verify new slots.
            assert_eq!(
                reentrant_table_grow_func(table_id, 2, Some(token))
                    .unwrap()
                    .unwrap(),
                1
            );
            assert_eq!(reentrant_table_len(table_id).unwrap().unwrap(), 3);
            assert_eq!(
                reentrant_table_get_func(table_id, 2)
                    .unwrap()
                    .unwrap(),
                Some(token)
            );
            assert!(reentrant_table_grow_func(table_id, 5, None)
                .unwrap()
                .is_err());
            assert!(reentrant_table_set_func(table_id, 0, Some(777_777))
                .unwrap()
                .is_err());
            observed_cb.lock().unwrap().push(format!("token={token}"));
            Ok(vec![WasmValue::I32(0)])
        });
        let mut runtime = WasmRuntime::new();
        let module = runtime.compile(&bytes).unwrap();
        let instance = runtime.instantiate(module, &imports).unwrap();
        let table_id = runtime.export_table_id(instance, "ext").expect("table id");
        *table_slot.lock().unwrap() = table_id;
        assert_eq!(
            runtime
                .call(instance, "run", &[WasmValue::I32(5)])
                .unwrap(),
            vec![WasmValue::I32(15)]
        );
        let token = runtime.table_get_func(table_id, 0).unwrap().unwrap();
        assert_eq!(
            runtime.table_get_func(table_id, 2).unwrap(),
            Some(token)
        );
        assert_eq!(
            runtime
                .call_func_token(token, &[WasmValue::I32(8), WasmValue::I32(9)])
                .unwrap(),
            vec![WasmValue::I32(17)]
        );
        assert_eq!(observed.lock().unwrap().len(), 1);
        assert!(reentrant_table_get_func(table_id, 0).is_none());
        assert!(reentrant_export_func_token("add").is_none());
    }
}
