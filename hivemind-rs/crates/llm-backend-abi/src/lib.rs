//! The C ABI between the Hivemind Worker and an LLM backend module.
//!
//! A backend module is a shared library (`.dll` on Windows, `.so` on Linux) that a Worker loads
//! from a backend package only after the package's bytes match the signed catalog. The library
//! exports the functions named by the `SYMBOL_*` constants, with C linkage. Each request and each
//! reply is UTF-8 JSON, so a field can be added without breaking an older host, and a host refuses
//! any module whose `hm_llm_backend_abi_version` differs from `ABI_VERSION`.
//!
//! Rules a module follows:
//! - Every function that returns a `char *` returns a `Reply` envelope (`ok`, `error`, `value`). The
//!   host frees each returned string with `hm_llm_backend_free_string`.
//! - `hm_llm_backend_generate` calls `on_piece` with complete UTF-8 text, in order. A nonzero return
//!   from `on_piece` cancels the generation.
//! - Calls may come from several threads at once. A panic never crosses the boundary: it becomes a
//!   `Reply` with `ok: false`.
//!
//! Modules are written against `LlmBackend` and `LoadedInstance`, and the `export_llm_backend!`
//! macro generates the exports. The host side is `BackendModule`.

use std::ffi::{c_char, c_void, CStr, CString};
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// The ABI version this crate speaks. A module built against another version is refused.
pub const ABI_VERSION: u32 = 1;
/// Symbol the host reads first, to check the ABI version.
pub const SYMBOL_ABI_VERSION: &str = "hm_llm_backend_abi_version";
pub const SYMBOL_DESCRIBE: &str = "hm_llm_backend_describe";
pub const SYMBOL_PROBE: &str = "hm_llm_backend_probe";
pub const SYMBOL_LOAD: &str = "hm_llm_backend_load";
pub const SYMBOL_RENDER: &str = "hm_llm_backend_render";
pub const SYMBOL_GENERATE: &str = "hm_llm_backend_generate";
/// Optional: a module built before answer scoring existed still loads.
pub const SYMBOL_SCORE: &str = "hm_llm_backend_score";
pub const SYMBOL_UNLOAD: &str = "hm_llm_backend_unload";
pub const SYMBOL_FREE_STRING: &str = "hm_llm_backend_free_string";

/// Receives one piece of answer text. Return 0 to continue, nonzero to cancel the generation.
pub type PieceCallback =
    unsafe extern "C" fn(user: *mut c_void, piece: *const u8, len: usize) -> i32;

/// The envelope every reply is wrapped in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply<T> {
    pub ok: bool,
    /// Why a call failed, from the kinds in `ErrorKind`. Absent on success.
    #[serde(default)]
    pub kind: Option<String>,
    pub error: Option<String>,
    pub value: Option<T>,
}

impl<T> Reply<T> {
    pub fn success(value: T) -> Self {
        Self {
            ok: true,
            kind: None,
            error: None,
            value: Some(value),
        }
    }

    pub fn failure(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            kind: Some(kind.into()),
            error: Some(message.into()),
            value: None,
        }
    }
}

/// The reasons a module reports, so the host can answer its caller correctly without parsing text.
pub mod error_kind {
    /// The request is malformed or outside what the model accepts (for example, a prompt that does not fit).
    pub const INVALID_REQUEST: &str = "invalid_request";
    /// The model does not fit the memory the host gave it.
    pub const INSUFFICIENT_MEMORY: &str = "insufficient_memory";
    /// The handle names no loaded model.
    pub const NOT_LOADED: &str = "not_loaded";
    /// The module cannot run here, for example its engine did not start.
    pub const UNAVAILABLE: &str = "unavailable";
    /// The module panicked. The host treats it as a failed call and keeps running.
    pub const PANIC: &str = "panic";
    /// Anything else.
    pub const OTHER: &str = "other";
}

/// A failure a module reports: a kind from `error_kind` and a message for logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleError {
    pub kind: String,
    pub message: String,
}

impl ModuleError {
    pub fn new(kind: &str, message: impl Into<String>) -> Self {
        Self {
            kind: kind.to_owned(),
            message: message.into(),
        }
    }
}

impl From<String> for ModuleError {
    fn from(message: String) -> Self {
        Self::new(error_kind::OTHER, message)
    }
}

impl From<&str> for ModuleError {
    fn from(message: &str) -> Self {
        Self::new(error_kind::OTHER, message)
    }
}

/// What a module says about itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendDescription {
    pub backend_id: String,
    pub engine: String,
    pub engine_version: String,
    /// Device classes the module can run on, spelled as the catalog spells them (`cpu`, `nvidia_gpu`).
    pub device_classes: Vec<String>,
}

/// The devices a module can use on this host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceReport {
    pub devices: Vec<DeviceInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: String,
    pub device_class: String,
    pub name: String,
    /// Zero when the module does not know the total.
    pub memory_total_bytes: u64,
    /// Zero when the module does not know what is free.
    pub memory_free_bytes: u64,
}

/// What the host asks a module to load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadRequest {
    /// Absolute path of the verified GGUF file.
    pub model_path: String,
    /// Absolute path of the engine executable inside the verified package.
    pub engine_binary: String,
    /// The device the host picked from the probe report.
    pub device_id: String,
    /// Tokens each slot may hold.
    pub context_size: u32,
    /// Requests the engine decodes at once.
    pub parallel_slots: u32,
    pub threads: u32,
    /// Layers to place on the accelerator. Zero for a CPU device.
    pub gpu_layers: u32,
    /// `unsafe-dev-host` is the only value a module accepts until a sandbox backend exists.
    pub isolation: String,
    pub startup_timeout_ms: u64,
    /// The memory the host planned this model against. A GPU module sizes its offload from it and refuses
    /// to load without it. Absent from older hosts and from CPU loads, so the field is optional on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_budget: Option<ModuleMemoryBudget>,
}

/// Memory a model may use on this host: system RAM and accelerator memory, after the operator's caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleMemoryBudget {
    pub available_ram_bytes: u64,
    pub available_vram_bytes: u64,
}

/// What a successful load returns. `handle` names the loaded model in later calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadedModel {
    pub handle: u64,
    pub context_size: u32,
    pub gpu_layers: u32,
}

/// One chat turn, rendered into a prompt by the model's own template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTurn {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderRequest {
    pub handle: u64,
    pub messages: Vec<ChatTurn>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedPrompt {
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GenerateRequest {
    pub handle: u64,
    pub prompt: String,
    pub max_new_tokens: u32,
    pub temperature: f32,
    pub top_p: Option<f32>,
    pub stop: Vec<String>,
    pub seed: u32,
}

/// The counts a finished generation reports. A cancelled generation reports the counts so far.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerateOutcome {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// `eos` when the model stopped on its own, `limit` at the token limit, `stop` at a stop sequence,
    /// `cancelled` when the host asked it to stop.
    pub stop_type: String,
}

/// Asks how likely the loaded model finds an answer that something else wrote.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoreRequest {
    pub handle: u64,
    pub prompt: String,
    pub answer: String,
    /// The most tokens of the answer to score: half from its start, half from further on.
    pub max_tokens: u32,
    /// Picks where in a longer answer the second half is taken, so the writer cannot know which part is looked at.
    pub offset: u32,
}

/// A token and its log-probability.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TokenLogprob {
    pub token: i32,
    pub logprob: f32,
}

/// One token of the answer, and the tokens the model finds most likely at its place.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoredToken {
    pub token: i32,
    /// Most likely first. Empty where the model would end the answer.
    pub top: Vec<TokenLogprob>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoredAnswer {
    /// Tokens in the whole answer.
    pub answer_tokens: u64,
    pub tokens: Vec<ScoredToken>,
}

/// Reasons the host cannot use a module.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AbiError {
    #[error("the module could not be loaded: {0}")]
    Load(String),
    #[error("the module does not export `{0}`")]
    MissingSymbol(&'static str),
    #[error("the module speaks ABI version {found}; this Worker speaks {expected}")]
    VersionMismatch { found: u32, expected: u32 },
    #[error("the module's reply could not be read: {0}")]
    BadReply(String),
    #[error("the module refused the call ({kind}): {message}")]
    Refused { kind: String, message: String },
    #[error("the module returned no reply")]
    NoReply,
    #[error("the request could not be encoded: {0}")]
    BadRequest(String),
}

/// The resolved exports of one module.
#[derive(Clone, Copy)]
pub struct Symbols {
    pub abi_version: unsafe extern "C" fn() -> u32,
    pub describe: unsafe extern "C" fn() -> *mut c_char,
    pub probe: unsafe extern "C" fn() -> *mut c_char,
    pub load: unsafe extern "C" fn(*const c_char) -> *mut c_char,
    pub render: unsafe extern "C" fn(*const c_char) -> *mut c_char,
    pub generate: unsafe extern "C" fn(*const c_char, PieceCallback, *mut c_void) -> *mut c_char,
    pub score: Option<unsafe extern "C" fn(*const c_char) -> *mut c_char>,
    pub unload: unsafe extern "C" fn(u64),
    pub free_string: unsafe extern "C" fn(*mut c_char),
}

/// A backend module the host has loaded and checked.
pub struct BackendModule {
    symbols: Symbols,
    _library: Option<libloading::Library>,
}

impl BackendModule {
    /// Loads the module library at `path` and checks its ABI version.
    ///
    /// The caller must have verified the file against the signed catalog first: loading a library runs
    /// code in this process.
    pub fn open(path: &Path) -> Result<Self, AbiError> {
        // SAFETY: loading a library runs its initializers. The caller verified the file before this call.
        let library = unsafe { libloading::Library::new(path) }
            .map_err(|error| AbiError::Load(error.to_string()))?;
        // SAFETY: each symbol has the signature the ABI defines, and the library stays alive in `self`.
        let symbols = unsafe { read_symbols(&library)? };
        let module = Self {
            symbols,
            _library: Some(library),
        };
        module.check_version()?;
        Ok(module)
    }

    /// Wraps resolved exports. The module must outlive every call through the returned value.
    pub fn from_symbols(symbols: Symbols) -> Result<Self, AbiError> {
        let module = Self {
            symbols,
            _library: None,
        };
        module.check_version()?;
        Ok(module)
    }

    fn check_version(&self) -> Result<(), AbiError> {
        // SAFETY: the exported function takes no arguments and returns a plain integer.
        let found = unsafe { (self.symbols.abi_version)() };
        if found == ABI_VERSION {
            Ok(())
        } else {
            Err(AbiError::VersionMismatch {
                found,
                expected: ABI_VERSION,
            })
        }
    }

    /// What the module says it is.
    pub fn describe(&self) -> Result<BackendDescription, AbiError> {
        // SAFETY: no arguments; the reply is freed by `take_reply`.
        let reply = unsafe { (self.symbols.describe)() };
        self.take_reply(reply)
    }

    /// The devices the module can use here.
    pub fn probe(&self) -> Result<DeviceReport, AbiError> {
        // SAFETY: no arguments; the reply is freed by `take_reply`.
        let reply = unsafe { (self.symbols.probe)() };
        self.take_reply(reply)
    }

    /// Loads one model.
    pub fn load(&self, request: &LoadRequest) -> Result<LoadedModel, AbiError> {
        let body = encode(request)?;
        // SAFETY: `body` is a NUL-terminated string that lives for the call.
        let reply = unsafe { (self.symbols.load)(body.as_ptr()) };
        self.take_reply(reply)
    }

    /// Renders chat turns with the loaded model's own template.
    pub fn render(&self, request: &RenderRequest) -> Result<RenderedPrompt, AbiError> {
        let body = encode(request)?;
        // SAFETY: as for `load`.
        let reply = unsafe { (self.symbols.render)(body.as_ptr()) };
        self.take_reply(reply)
    }

    /// Generates an answer, passing each piece of text to `on_piece` as it is produced. `on_piece`
    /// returns `false` to stop the generation early.
    pub fn generate(
        &self,
        request: &GenerateRequest,
        on_piece: &mut dyn FnMut(&str) -> bool,
    ) -> Result<GenerateOutcome, AbiError> {
        let body = encode(request)?;
        let mut slot = CallbackSlot { on_piece };
        let user = (&mut slot as *mut CallbackSlot<'_>).cast::<c_void>();
        // SAFETY: `body` lives for the call, and `slot` outlives it, so the callback's user pointer is
        // valid for every piece the module sends.
        let reply = unsafe { (self.symbols.generate)(body.as_ptr(), trampoline, user) };
        self.take_reply(reply)
    }

    /// Scores an answer. Refused as `UNAVAILABLE` by a module that cannot.
    pub fn score(&self, request: &ScoreRequest) -> Result<ScoredAnswer, AbiError> {
        let score = self.symbols.score.ok_or_else(|| AbiError::Refused {
            kind: error_kind::UNAVAILABLE.to_owned(),
            message: "this backend package is too old to score answers".to_owned(),
        })?;
        let body = encode(request)?;
        // SAFETY: as for `load`.
        let reply = unsafe { score(body.as_ptr()) };
        self.take_reply(reply)
    }

    /// Frees the model loaded under `handle`.
    pub fn unload(&self, handle: u64) {
        // SAFETY: the module ignores unknown handles.
        unsafe { (self.symbols.unload)(handle) };
    }

    /// Copies a reply out of the module, frees it, and unwraps the envelope.
    fn take_reply<T: DeserializeOwned>(&self, pointer: *mut c_char) -> Result<T, AbiError> {
        if pointer.is_null() {
            return Err(AbiError::NoReply);
        }
        // SAFETY: the module returned a NUL-terminated string it owns until we free it below.
        let text = unsafe { CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: the pointer came from this module and is freed exactly once.
        unsafe { (self.symbols.free_string)(pointer) };
        let reply: Reply<T> =
            serde_json::from_str(&text).map_err(|error| AbiError::BadReply(error.to_string()))?;
        if reply.ok {
            reply
                .value
                .ok_or_else(|| AbiError::BadReply("the reply carries no value".to_owned()))
        } else {
            Err(AbiError::Refused {
                kind: reply.kind.unwrap_or_else(|| error_kind::OTHER.to_owned()),
                message: reply
                    .error
                    .unwrap_or_else(|| "no reason was given".to_owned()),
            })
        }
    }
}

/// Resolves every export from `library`.
///
/// # Safety
/// The library must be a backend module built against this ABI, so that each symbol has the signature
/// its `Symbols` field declares.
unsafe fn read_symbols(library: &libloading::Library) -> Result<Symbols, AbiError> {
    Ok(Symbols {
        abi_version: symbol(library, SYMBOL_ABI_VERSION)?,
        describe: symbol(library, SYMBOL_DESCRIBE)?,
        probe: symbol(library, SYMBOL_PROBE)?,
        load: symbol(library, SYMBOL_LOAD)?,
        render: symbol(library, SYMBOL_RENDER)?,
        generate: symbol(library, SYMBOL_GENERATE)?,
        score: symbol(library, SYMBOL_SCORE).ok(),
        unload: symbol(library, SYMBOL_UNLOAD)?,
        free_string: symbol(library, SYMBOL_FREE_STRING)?,
    })
}

/// Copies one function pointer out of the library.
///
/// # Safety
/// `F` must be the function pointer type the named export has.
unsafe fn symbol<F: Copy>(
    library: &libloading::Library,
    name: &'static str,
) -> Result<F, AbiError> {
    let mut bytes = name.as_bytes().to_vec();
    bytes.push(0);
    library
        .get::<F>(&bytes)
        .map(|symbol| *symbol)
        .map_err(|_| AbiError::MissingSymbol(name))
}

fn encode<T: Serialize>(value: &T) -> Result<CString, AbiError> {
    let text =
        serde_json::to_string(value).map_err(|error| AbiError::BadRequest(error.to_string()))?;
    CString::new(text).map_err(|_| AbiError::BadRequest("the request holds a NUL byte".to_owned()))
}

/// Passes the host's closure through the C callback's user pointer.
struct CallbackSlot<'a> {
    on_piece: &'a mut dyn FnMut(&str) -> bool,
}

/// The C callback: decodes one piece and hands it to the host closure. A panic or invalid UTF-8 cancels
/// the generation rather than unwinding into the module.
unsafe extern "C" fn trampoline(user: *mut c_void, piece: *const u8, len: usize) -> i32 {
    if len == 0 {
        return 0;
    }
    if user.is_null() || piece.is_null() {
        return 1;
    }
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // `user` points at the `CallbackSlot` that `generate` created for this call, and `piece` points at
        // `len` readable bytes that the module keeps valid until the callback returns.
        let slot = &mut *user.cast::<CallbackSlot>();
        let bytes = std::slice::from_raw_parts(piece, len);
        match std::str::from_utf8(bytes) {
            Ok(text) => {
                if (slot.on_piece)(text) {
                    0
                } else {
                    1
                }
            }
            Err(_) => 1,
        }
    }));
    outcome.unwrap_or(1)
}

// -- Module side -------------------------------------------------------------------------------------

/// What a module implements once per library.
pub trait LlmBackend: Send + Sync + 'static {
    fn describe(&self) -> BackendDescription;
    fn probe(&self) -> Result<DeviceReport, ModuleError>;
    fn load(&self, request: LoadRequest) -> Result<LoadedBackend, ModuleError>;
}

/// A model a module has loaded.
pub trait LoadedInstance: Send + Sync {
    fn render(&self, turns: &[ChatTurn]) -> Result<String, ModuleError>;
    fn generate(
        &self,
        request: &GenerateRequest,
        on_piece: &mut dyn FnMut(&str) -> bool,
    ) -> Result<GenerateOutcome, ModuleError>;
    fn score(&self, _request: &ScoreRequest) -> Result<ScoredAnswer, ModuleError> {
        Err(ModuleError::new(
            error_kind::UNAVAILABLE,
            "this backend does not score answers",
        ))
    }
}

/// The result of a successful load: the instance and the numbers the host needs.
pub struct LoadedBackend {
    pub instance: Box<dyn LoadedInstance>,
    pub context_size: u32,
    pub gpu_layers: u32,
}

/// Runs `work` and encodes its outcome as a reply. A panic becomes a failed reply.
pub fn guarded<T: Serialize>(work: impl FnOnce() -> Result<T, ModuleError>) -> *mut c_char {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
        .unwrap_or_else(|_| Err(ModuleError::new(error_kind::PANIC, "the module panicked")));
    let reply = match outcome {
        Ok(value) => Reply::success(value),
        Err(error) => Reply::<T>::failure(error.kind, error.message),
    };
    let text = serde_json::to_string(&reply).unwrap_or_else(|_| {
        r#"{"ok":false,"error":"the reply could not be encoded","value":null}"#.to_owned()
    });
    match CString::new(text) {
        Ok(text) => text.into_raw(),
        Err(_) => CString::new(r#"{"ok":false,"error":"the reply held a NUL byte","value":null}"#)
            .unwrap_or_default()
            .into_raw(),
    }
}

/// Decodes a request string.
///
/// # Safety
/// `pointer` must be null or a NUL-terminated string that stays valid for the call.
pub unsafe fn parse_request<T: DeserializeOwned>(pointer: *const c_char) -> Result<T, ModuleError> {
    if pointer.is_null() {
        return Err(ModuleError::new(
            error_kind::INVALID_REQUEST,
            "the request is missing",
        ));
    }
    // The caller guarantees a valid NUL-terminated string.
    let text = CStr::from_ptr(pointer)
        .to_str()
        .map_err(|_| ModuleError::new(error_kind::INVALID_REQUEST, "the request is not UTF-8"))?;
    serde_json::from_str(text).map_err(|error| {
        ModuleError::new(
            error_kind::INVALID_REQUEST,
            format!("the request does not parse: {error}"),
        )
    })
}

/// Frees a string a module returned.
///
/// # Safety
/// `pointer` must be null or a string this module returned and that has not been freed.
pub unsafe fn free_reply(pointer: *mut c_char) {
    if !pointer.is_null() {
        // The pointer came from `CString::into_raw` in `guarded` and is freed once.
        drop(CString::from_raw(pointer));
    }
}

/// Generates the C exports for a module. `$backend` implements `LlmBackend` and `Default`, and the
/// macro must be invoked once per library.
#[macro_export]
macro_rules! export_llm_backend {
    ($backend:ty) => {
        static __HM_BACKEND: ::std::sync::OnceLock<$backend> = ::std::sync::OnceLock::new();
        static __HM_NEXT_HANDLE: ::std::sync::atomic::AtomicU64 =
            ::std::sync::atomic::AtomicU64::new(1);
        static __HM_INSTANCES: ::std::sync::Mutex<
            Option<::std::collections::HashMap<u64, ::std::sync::Arc<dyn $crate::LoadedInstance>>>,
        > = ::std::sync::Mutex::new(None);

        fn __hm_backend() -> &'static $backend {
            __HM_BACKEND.get_or_init(<$backend as ::std::default::Default>::default)
        }

        fn __hm_insert(instance: ::std::sync::Arc<dyn $crate::LoadedInstance>) -> u64 {
            let handle = __HM_NEXT_HANDLE.fetch_add(1, ::std::sync::atomic::Ordering::Relaxed);
            let mut guard = __HM_INSTANCES
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            guard
                .get_or_insert_with(::std::collections::HashMap::new)
                .insert(handle, instance);
            handle
        }

        fn __hm_get(
            handle: u64,
        ) -> Result<::std::sync::Arc<dyn $crate::LoadedInstance>, $crate::ModuleError> {
            let guard = __HM_INSTANCES
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            guard
                .as_ref()
                .and_then(|map| map.get(&handle).cloned())
                .ok_or_else(|| {
                    $crate::ModuleError::new(
                        $crate::error_kind::NOT_LOADED,
                        format!("no model is loaded under handle {handle}"),
                    )
                })
        }

        fn __hm_remove(handle: u64) {
            let mut guard = __HM_INSTANCES
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(map) = guard.as_mut() {
                map.remove(&handle);
            }
        }

        #[no_mangle]
        pub extern "C" fn hm_llm_backend_abi_version() -> u32 {
            $crate::ABI_VERSION
        }

        #[no_mangle]
        pub extern "C" fn hm_llm_backend_describe() -> *mut ::std::ffi::c_char {
            $crate::guarded(|| Ok(__hm_backend().describe()))
        }

        #[no_mangle]
        pub extern "C" fn hm_llm_backend_probe() -> *mut ::std::ffi::c_char {
            $crate::guarded(|| __hm_backend().probe())
        }

        #[no_mangle]
        pub unsafe extern "C" fn hm_llm_backend_load(
            request: *const ::std::ffi::c_char,
        ) -> *mut ::std::ffi::c_char {
            $crate::guarded(|| {
                let request: $crate::LoadRequest = $crate::parse_request(request)?;
                let loaded = __hm_backend().load(request)?;
                let context_size = loaded.context_size;
                let gpu_layers = loaded.gpu_layers;
                let handle = __hm_insert(::std::sync::Arc::from(loaded.instance));
                Ok($crate::LoadedModel {
                    handle,
                    context_size,
                    gpu_layers,
                })
            })
        }

        #[no_mangle]
        pub unsafe extern "C" fn hm_llm_backend_render(
            request: *const ::std::ffi::c_char,
        ) -> *mut ::std::ffi::c_char {
            $crate::guarded(|| {
                let request: $crate::RenderRequest = $crate::parse_request(request)?;
                let instance = __hm_get(request.handle)?;
                let prompt = instance.render(&request.messages)?;
                Ok($crate::RenderedPrompt { prompt })
            })
        }

        #[no_mangle]
        pub unsafe extern "C" fn hm_llm_backend_generate(
            request: *const ::std::ffi::c_char,
            on_piece: $crate::PieceCallback,
            user: *mut ::std::ffi::c_void,
        ) -> *mut ::std::ffi::c_char {
            $crate::guarded(|| {
                // The host passes a callback and a user pointer that stay valid for this call.
                let request: $crate::GenerateRequest = $crate::parse_request(request)?;
                let instance = __hm_get(request.handle)?;
                let mut emit =
                    |piece: &str| -> bool { on_piece(user, piece.as_ptr(), piece.len()) == 0 };
                instance.generate(&request, &mut emit)
            })
        }

        #[no_mangle]
        pub unsafe extern "C" fn hm_llm_backend_score(
            request: *const ::std::ffi::c_char,
        ) -> *mut ::std::ffi::c_char {
            $crate::guarded(|| {
                let request: $crate::ScoreRequest = $crate::parse_request(request)?;
                __hm_get(request.handle)?.score(&request)
            })
        }

        #[no_mangle]
        pub extern "C" fn hm_llm_backend_unload(handle: u64) {
            __hm_remove(handle);
        }

        #[no_mangle]
        pub unsafe extern "C" fn hm_llm_backend_free_string(value: *mut ::std::ffi::c_char) {
            $crate::free_reply(value)
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct EchoBackend;

    impl LlmBackend for EchoBackend {
        fn describe(&self) -> BackendDescription {
            BackendDescription {
                backend_id: "echo-cpu".to_owned(),
                engine: "echo".to_owned(),
                engine_version: "1".to_owned(),
                device_classes: vec!["cpu".to_owned()],
            }
        }

        fn probe(&self) -> Result<DeviceReport, ModuleError> {
            Ok(DeviceReport {
                devices: vec![DeviceInfo {
                    id: "cpu".to_owned(),
                    device_class: "cpu".to_owned(),
                    name: "test cpu".to_owned(),
                    memory_total_bytes: 0,
                    memory_free_bytes: 0,
                }],
            })
        }

        fn load(&self, request: LoadRequest) -> Result<LoadedBackend, ModuleError> {
            if request.model_path == "panic" {
                panic!("a deliberate test panic");
            }
            if request.isolation != "unsafe-dev-host" {
                return Err(ModuleError::new(
                    error_kind::INVALID_REQUEST,
                    "only unsafe-dev-host is accepted",
                ));
            }
            Ok(LoadedBackend {
                instance: Box::new(EchoInstance),
                context_size: request.context_size,
                gpu_layers: 0,
            })
        }
    }

    struct EchoInstance;

    impl LoadedInstance for EchoInstance {
        fn render(&self, turns: &[ChatTurn]) -> Result<String, ModuleError> {
            Ok(turns
                .iter()
                .map(|turn| format!("{}: {}\n", turn.role, turn.content))
                .collect())
        }

        fn generate(
            &self,
            request: &GenerateRequest,
            on_piece: &mut dyn FnMut(&str) -> bool,
        ) -> Result<GenerateOutcome, ModuleError> {
            let pieces = ["héllo", " ", "wörld"];
            let mut completion_tokens = 0u64;
            for piece in pieces {
                completion_tokens += 1;
                if !on_piece(piece) {
                    return Ok(GenerateOutcome {
                        prompt_tokens: request.prompt.len() as u64,
                        completion_tokens,
                        stop_type: "cancelled".to_owned(),
                    });
                }
            }
            Ok(GenerateOutcome {
                prompt_tokens: request.prompt.len() as u64,
                completion_tokens,
                stop_type: "eos".to_owned(),
            })
        }

        fn score(&self, request: &ScoreRequest) -> Result<ScoredAnswer, ModuleError> {
            Ok(ScoredAnswer {
                answer_tokens: request.answer.len() as u64,
                tokens: vec![ScoredToken {
                    token: 7,
                    top: vec![TokenLogprob {
                        token: 7,
                        logprob: -0.5,
                    }],
                }],
            })
        }
    }

    export_llm_backend!(EchoBackend);

    fn symbols() -> Symbols {
        Symbols {
            abi_version: hm_llm_backend_abi_version,
            describe: hm_llm_backend_describe,
            probe: hm_llm_backend_probe,
            load: hm_llm_backend_load,
            render: hm_llm_backend_render,
            generate: hm_llm_backend_generate,
            score: Some(hm_llm_backend_score),
            unload: hm_llm_backend_unload,
            free_string: hm_llm_backend_free_string,
        }
    }

    fn module() -> BackendModule {
        BackendModule::from_symbols(symbols()).expect("the ABI version matches")
    }

    #[test]
    fn an_answer_is_scored_and_a_module_without_scoring_still_works() {
        let request = |handle| ScoreRequest {
            handle,
            prompt: "p".to_owned(),
            answer: "four".to_owned(),
            max_tokens: 8,
            offset: 0,
        };
        let current = module();
        let loaded = current
            .load(&load_request("unsafe-dev-host"))
            .expect("load");
        let scored = current.score(&request(loaded.handle)).expect("score");
        assert_eq!((scored.answer_tokens, scored.tokens[0].token), (4, 7));

        let older = BackendModule::from_symbols(Symbols {
            score: None,
            ..symbols()
        })
        .expect("a module without the export loads");
        assert_eq!(older.describe().expect("describe").backend_id, "echo-cpu");
        assert!(matches!(
            older.score(&request(loaded.handle)),
            Err(AbiError::Refused { kind, .. }) if kind == error_kind::UNAVAILABLE
        ));
    }

    fn load_request(isolation: &str) -> LoadRequest {
        LoadRequest {
            model_path: "/models/m.gguf".to_owned(),
            engine_binary: "/runtime/llama-server".to_owned(),
            device_id: "cpu".to_owned(),
            context_size: 2048,
            parallel_slots: 2,
            threads: 4,
            gpu_layers: 0,
            isolation: isolation.to_owned(),
            startup_timeout_ms: 1000,
            memory_budget: None,
        }
    }

    #[test]
    fn a_request_without_a_memory_budget_still_decodes_from_an_older_host() {
        let older = r#"{"model_path":"/m.gguf","engine_binary":"/e","device_id":"cpu","context_size":512,
            "parallel_slots":1,"threads":1,"gpu_layers":0,"isolation":"unsafe-dev-host","startup_timeout_ms":1000}"#;
        let request: LoadRequest = serde_json::from_str(older).expect("older request decodes");
        assert_eq!(request.memory_budget, None);
    }

    #[test]
    fn a_module_reports_its_identity_and_devices_through_the_envelope() {
        let module = module();
        assert_eq!(module.describe().expect("describe").backend_id, "echo-cpu");
        let devices = module.probe().expect("probe").devices;
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].device_class, "cpu");
    }

    #[test]
    fn a_load_that_the_module_refuses_comes_back_as_a_refusal_with_the_reason() {
        let module = module();
        match module.load(&load_request("required")) {
            Err(AbiError::Refused { kind, message }) => {
                assert_eq!(kind, error_kind::INVALID_REQUEST);
                assert!(message.contains("unsafe-dev-host"));
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_loaded_model_renders_and_generates_pieces_in_order() {
        let module = module();
        let loaded = module.load(&load_request("unsafe-dev-host")).expect("load");
        assert_eq!(loaded.context_size, 2048);
        let prompt = module
            .render(&RenderRequest {
                handle: loaded.handle,
                messages: vec![ChatTurn {
                    role: "user".to_owned(),
                    content: "hi".to_owned(),
                }],
            })
            .expect("render")
            .prompt;
        assert_eq!(prompt, "user: hi\n");

        let mut pieces = Vec::new();
        let outcome = module
            .generate(
                &GenerateRequest {
                    handle: loaded.handle,
                    prompt,
                    max_new_tokens: 8,
                    temperature: 0.0,
                    top_p: None,
                    stop: Vec::new(),
                    seed: 0,
                },
                &mut |piece| {
                    pieces.push(piece.to_owned());
                    true
                },
            )
            .expect("generate");
        assert_eq!(pieces.concat(), "héllo wörld");
        assert_eq!(outcome.completion_tokens, 3);
        assert_eq!(outcome.stop_type, "eos");
    }

    #[test]
    fn a_callback_that_says_stop_cancels_the_generation() {
        let module = module();
        let loaded = module.load(&load_request("unsafe-dev-host")).expect("load");
        let mut seen = 0;
        let outcome = module
            .generate(
                &GenerateRequest {
                    handle: loaded.handle,
                    prompt: "x".to_owned(),
                    max_new_tokens: 8,
                    temperature: 0.0,
                    top_p: None,
                    stop: Vec::new(),
                    seed: 0,
                },
                &mut |_| {
                    seen += 1;
                    false
                },
            )
            .expect("generate");
        assert_eq!(seen, 1);
        assert_eq!(outcome.stop_type, "cancelled");
    }

    #[test]
    fn an_unloaded_handle_is_refused() {
        let module = module();
        let loaded = module.load(&load_request("unsafe-dev-host")).expect("load");
        module.unload(loaded.handle);
        match module.render(&RenderRequest {
            handle: loaded.handle,
            messages: Vec::new(),
        }) {
            Err(AbiError::Refused { kind, .. }) => assert_eq!(kind, error_kind::NOT_LOADED),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_panic_in_the_module_becomes_a_refusal_and_the_host_survives() {
        let module = module();
        let mut request = load_request("unsafe-dev-host");
        request.model_path = "panic".to_owned();
        match module.load(&request) {
            Err(AbiError::Refused { kind, message }) => {
                assert_eq!(kind, error_kind::PANIC);
                assert!(message.contains("panicked"), "{message}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(module.probe().is_ok());
    }

    #[test]
    fn a_module_built_for_another_abi_version_is_refused_before_use() {
        unsafe extern "C" fn other_version() -> u32 {
            ABI_VERSION + 1
        }
        let symbols = Symbols {
            abi_version: other_version,
            ..symbols()
        };
        assert!(matches!(
            BackendModule::from_symbols(symbols),
            Err(AbiError::VersionMismatch { .. })
        ));
    }

    #[test]
    fn a_reply_envelope_round_trips() {
        let reply = Reply::success(RenderedPrompt {
            prompt: "p".to_owned(),
        });
        let text = serde_json::to_string(&reply).expect("encode");
        let back: Reply<RenderedPrompt> = serde_json::from_str(&text).expect("decode");
        assert_eq!(back, reply);
        let failed: Reply<RenderedPrompt> = Reply::failure(error_kind::OTHER, "nope");
        assert!(!failed.ok && failed.value.is_none());
        assert_eq!(failed.kind.as_deref(), Some(error_kind::OTHER));
    }
}
