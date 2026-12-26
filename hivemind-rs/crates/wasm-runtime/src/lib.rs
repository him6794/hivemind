//! Runs a WebAssembly program as a Hivemind task.
//!
//! The program is a WASI preview 1 command, as `cargo build --target wasm32-wasip1` or wasi-sdk makes it. It reads the
//! task's JSON input from standard input and writes its result to standard output. It gets no files, no network, no
//! arguments and no environment.
//!
//! Several Workers run the same program and must agree on the result and on its cost, so nothing a program can see
//! differs between Workers: time only moves when the program looks at it, random numbers follow from the program and its
//! input, and the memory limit is the same everywhere.

pub mod dry_run;
mod wasi;

use base64::Engine as _;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;
use wasi::Host;
use wasmi::{
    Config, Engine, ExternType, Linker, Module, ResumableCall, Store, StoreLimits,
    StoreLimitsBuilder,
};

/// The runtime name of these tasks.
pub const RUNTIME: &str = "wasm-wasi-v1";
/// Largest program, before base64.
pub const MAX_MODULE_BYTES: usize = 1024 * 1024;
/// Largest program as a task carries it.
pub const MAX_SOURCE_BYTES: usize = MAX_MODULE_BYTES.div_ceil(3) * 4;
/// Memory a program may use.
pub const MAX_MEMORY_BYTES: usize = 128 * 1024 * 1024;
/// Largest result. Workers send it to each other's vote whole.
pub const MAX_OUTPUT_BYTES: usize = 240 * 1024;
/// wasmi fuel, about one instruction each, in one usage unit. A Worker is busy with 100 of them for about as long as
/// with one unit of `hcode`, 50 ns, so both earn it the same.
pub const FUEL_PER_UNIT: u64 = 100;

const MAX_TABLE_ELEMENTS: usize = 100_000;
const MAX_CALL_DEPTH: usize = 10_000;
const MAX_STACK_BYTES: usize = 8 * 1024 * 1024;
/// How much runs between two looks at the cancel flag.
const FUEL_SLICE: u64 = 20_000_000;
const START: &str = "_start";

/// Names everything that can change a program's result or its cost. Workers with different digests never vote together.
static SEMANTICS: LazyLock<String> = LazyLock::new(|| {
    let manifest = format!(
        "{RUNTIME};wasmi=2.0.6;wasi=1;module={MAX_MODULE_BYTES};memory={MAX_MEMORY_BYTES};\
         table={MAX_TABLE_ELEMENTS};depth={MAX_CALL_DEPTH};stack={MAX_STACK_BYTES};\
         output={MAX_OUTPUT_BYTES};unit={FUEL_PER_UNIT}"
    );
    format!("sha256:{}", hex::encode(Sha256::digest(manifest)))
});

/// The digest of this runtime's rules.
pub fn semantics_digest() -> &'static str {
    &SEMANTICS
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModuleError {
    #[error("the program is not valid base64")]
    Encoding,
    #[error("the program is larger than {} KiB", MAX_MODULE_BYTES / 1024)]
    TooLarge,
    #[error("the program is not a WebAssembly module")]
    NotWasm,
    #[error("the program is not a valid WebAssembly module: {0}")]
    Invalid(String),
    #[error("the program needs `{0}`, which tasks do not have; build it for wasm32-wasip1")]
    Import(String),
    #[error("the program has no `_start` function; build it as a command, not as a library")]
    NoStart,
}

/// Decodes a program as a task carries it. This checks only its size and its header, so it is safe and cheap to call
/// on anything a user sends.
pub fn decode_module(source: &str) -> Result<Vec<u8>, ModuleError> {
    let source = source.trim();
    if source.len() > MAX_SOURCE_BYTES {
        return Err(ModuleError::TooLarge);
    }
    let module = base64::engine::general_purpose::STANDARD
        .decode(source)
        .map_err(|_| ModuleError::Encoding)?;
    if module.len() > MAX_MODULE_BYTES {
        return Err(ModuleError::TooLarge);
    }
    if !module.starts_with(b"\0asm\x01\0\0\0") {
        return Err(ModuleError::NotWasm);
    }
    Ok(module)
}

/// A program as a task carries it.
pub fn encode_module(module: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(module)
}

/// Whether a Worker would start this program.
pub fn check_module(module: &[u8]) -> Result<(), ModuleError> {
    load(module).map(drop)
}

/// What a finished program left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished {
    pub output: String,
    pub usage_units: u64,
}

/// Why a program did not finish. `code` is stable; `message` is for the user.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct Failed {
    pub code: &'static str,
    pub message: String,
    pub usage_units: u64,
}

/// Runs `module` on `input` for at most `max_usage_units`. It stops soon after `cancelled` becomes true.
pub fn run(
    module: &[u8],
    input: &str,
    max_usage_units: u64,
    cancelled: &AtomicBool,
) -> Result<Finished, Failed> {
    let budget = max_usage_units.saturating_mul(FUEL_PER_UNIT);
    let units = |fuel: u64| {
        fuel.div_ceil(FUEL_PER_UNIT)
            .clamp(1, max_usage_units.max(1))
    };
    let over_budget = || Failed {
        code: "usage_exhausted",
        message: format!("the program used up its budget of {max_usage_units} units"),
        usage_units: max_usage_units,
    };
    // Reading the program costs as much as copying it.
    let loading = module.len() as u64;
    if loading > budget {
        return Err(over_budget());
    }
    let seed = Sha256::new()
        .chain_update(b"hivemind-wasm-random-v1")
        .chain_update(Sha256::digest(module))
        .chain_update(input)
        .finalize()
        .into();
    let invalid = |error: String| Failed {
        code: "invalid_program",
        message: error,
        usage_units: units(loading),
    };
    let (engine, module) = load(module).map_err(|error| invalid(error.to_string()))?;
    let limits = StoreLimitsBuilder::new()
        .memory_size(MAX_MEMORY_BYTES)
        .table_elements(MAX_TABLE_ELEMENTS)
        .instances(1)
        .memories(1)
        .build();
    let host = Host::new(input, budget, loading, seed);
    let mut store = Store::new(&engine, State { host, limits });
    store.limiter(|state| &mut state.limits);
    let mut linker = Linker::new(&engine);
    wasi::define(&mut linker, &module).map_err(|error| invalid(error.to_string()))?;

    grant(&mut store);
    let ended = start(&mut store, &linker, &module, cancelled);
    let left = store.get_fuel().unwrap_or(0);
    let host = store.into_data().host;
    let used = host.used(left);
    let fail = |code, message| {
        Err(Failed {
            code,
            message,
            usage_units: units(used),
        })
    };
    let status = match ended {
        // A program that asked for too much and one that ran too long end alike, whatever stopped them.
        Err(Stop::OutOfBudget) => return Err(over_budget()),
        _ if used > budget => return Err(over_budget()),
        Err(Stop::Cancelled) => return fail("cancelled", "the program was stopped".into()),
        Err(Stop::Failed(error)) => match error.i32_exit_status() {
            Some(status) => status,
            None if host.output_full => {
                return fail(
                    "output_limit",
                    format!("the program wrote more than {MAX_OUTPUT_BYTES} bytes"),
                )
            }
            None => {
                let message = with_log(format!("the program crashed: {error}"), &host.log);
                return fail("program_crashed", message);
            }
        },
        Ok(()) => 0,
    };
    if status != 0 {
        let message = with_log(format!("the program ended with status {status}"), &host.log);
        return fail("program_failed", message);
    }
    match String::from_utf8(host.output) {
        Ok(output) => Ok(Finished {
            output,
            usage_units: units(used),
        }),
        Err(_) => fail(
            "invalid_output",
            "the program wrote output that is not UTF-8 text".into(),
        ),
    }
}

struct State {
    host: Host,
    limits: StoreLimits,
}

enum Stop {
    OutOfBudget,
    Cancelled,
    Failed(wasmi::Error),
}

fn load(module: &[u8]) -> Result<(Engine, Module), ModuleError> {
    let mut config = Config::default();
    config
        .consume_fuel(true)
        .ignore_custom_sections(true)
        .wasm_multi_memory(false)
        .set_max_recursion_depth(MAX_CALL_DEPTH)
        .set_max_stack_height(MAX_STACK_BYTES);
    let engine = Engine::new(&config);
    let module =
        Module::new(&engine, module).map_err(|error| ModuleError::Invalid(error.to_string()))?;
    for import in module.imports() {
        if import.module() != wasi::MODULE || !matches!(import.ty(), ExternType::Func(_)) {
            return Err(ModuleError::Import(format!(
                "{}.{}",
                import.module(),
                import.name()
            )));
        }
    }
    match module.get_export(START) {
        Some(ExternType::Func(ty)) if ty.params().is_empty() && ty.results().is_empty() => {
            Ok((engine, module))
        }
        _ => Err(ModuleError::NoStart),
    }
}

/// Gives the program its next slice of fuel, and what it had left.
fn grant(store: &mut Store<State>) {
    let left = store.get_fuel().unwrap_or(0);
    let slice = store.data_mut().host.grant(left, FUEL_SLICE);
    // Fuel is always on, so this cannot fail.
    let _ = store.set_fuel(slice);
}

fn start(
    store: &mut Store<State>,
    linker: &Linker<State>,
    module: &Module,
    cancelled: &AtomicBool,
) -> Result<(), Stop> {
    let failed = |error: wasmi::Error| {
        if error.as_trap_code() == Some(wasmi::TrapCode::OutOfFuel) || wasi::is_over_budget(&error)
        {
            Stop::OutOfBudget
        } else {
            Stop::Failed(error)
        }
    };
    // Setting up memory is not metered by the engine, so it is charged by size afterwards.
    let instance = linker
        .instantiate_and_start(&mut *store, module)
        .map_err(failed)?;
    if let Some(memory) = instance.get_memory(&*store, "memory") {
        let size = memory.data_size(&*store) as u64;
        store.data_mut().host.charge_setup(size / 64);
    }
    let function = instance
        .get_func(&*store, START)
        .ok_or_else(|| Stop::Failed(wasmi::Error::new("no start function")))?;
    let mut call = function
        .call_resumable(&mut *store, &[], &mut [])
        .map_err(failed)?;
    loop {
        call = match call {
            ResumableCall::Finished => return Ok(()),
            ResumableCall::HostTrap(trap) => return Err(failed(trap.into_host_error())),
            ResumableCall::OutOfFuel(paused) => {
                if cancelled.load(Ordering::Acquire) {
                    return Err(Stop::Cancelled);
                }
                let needed = paused.required_fuel();
                grant(store);
                if store.get_fuel().unwrap_or(0) < needed {
                    // One large step, such as growing memory, can need more than a slice.
                    let left = store.get_fuel().unwrap_or(0);
                    let more = store.data_mut().host.grant(left, needed);
                    let _ = store.set_fuel(more);
                    if more < needed {
                        return Err(Stop::OutOfBudget);
                    }
                }
                paused.resume(&mut *store, &mut []).map_err(failed)?
            }
        };
    }
}

/// The program's own words are what its author needs to see.
fn with_log(message: String, log: &[u8]) -> String {
    let log = String::from_utf8_lossy(log);
    match log.trim() {
        "" => message,
        log => format!("{message}: {log}"),
    }
}

#[cfg(test)]
mod tests;
