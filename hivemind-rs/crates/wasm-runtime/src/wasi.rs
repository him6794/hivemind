//! The part of WASI preview 1 a task has: standard input, output and error, a clock and random numbers that are the
//! same on every Worker, and nothing else. Everything else a program may ask for answers "not supported", so programs
//! that only mention files still run.

use crate::State;
use sha2::{Digest, Sha256};
use wasmi::{Caller, Error, Extern, ExternType, Linker, Memory, Module, Val, ValType};

pub const MODULE: &str = "wasi_snapshot_preview1";

const OK: i32 = 0;
const BADF: i32 = 8;
const FAULT: i32 = 21;
const INVAL: i32 = 28;
const NOSYS: i32 = 52;
const SPIPE: i32 = 70;

/// Buffers one read or write may name, as Linux allows.
const MAX_BUFFERS: u32 = 1024;
/// How much of standard error is kept: its end.
const LOG_BYTES: usize = 2048;
/// The clock starts here, 2020-01-01, and moves this much each time the program looks.
const EPOCH_NANOS: u64 = 1_577_836_800_000_000_000;
const TICK_NANOS: u64 = 1_000_000;

#[derive(Debug, thiserror::Error)]
#[error("the budget is used up")]
struct OverBudget;
impl wasmi::errors::HostError for OverBudget {}

pub fn is_over_budget(error: &Error) -> bool {
    error.downcast_ref::<OverBudget>().is_some()
}

/// What the program's calls out of the sandbox act on, and the meter.
pub struct Host {
    input: Vec<u8>,
    read: usize,
    pub output: Vec<u8>,
    pub output_full: bool,
    pub log: Vec<u8>,
    clock: u64,
    seed: [u8; 32],
    random_block: u64,
    /// Fuel the program may use in all, what the engine was given of it, and what was used outside the engine.
    budget: u64,
    granted: u64,
    outside: u64,
}

impl Host {
    pub fn new(input: &str, budget: u64, used: u64, seed: [u8; 32]) -> Self {
        Self {
            input: input.as_bytes().to_vec(),
            read: 0,
            output: Vec::new(),
            output_full: false,
            log: Vec::new(),
            clock: EPOCH_NANOS,
            seed,
            random_block: 0,
            budget,
            granted: 0,
            outside: used,
        }
    }

    /// The fuel used so far, when the engine still has `left`.
    pub fn used(&self, left: u64) -> u64 {
        self.granted
            .saturating_sub(left)
            .saturating_add(self.outside)
    }

    /// Hands the engine up to `more` of the budget. Returns what it has then.
    pub fn grant(&mut self, left: u64, more: u64) -> u64 {
        let unspent = self.budget.saturating_sub(self.used(left));
        let more = more.min(unspent.saturating_sub(left));
        self.granted += more;
        left + more
    }

    pub fn charge_setup(&mut self, fuel: u64) {
        self.outside = self.outside.saturating_add(fuel);
    }

    fn random(&mut self) -> [u8; 32] {
        self.random_block += 1;
        Sha256::new()
            .chain_update(self.seed)
            .chain_update(self.random_block.to_be_bytes())
            .finalize()
            .into()
    }
}

/// Charges for `bytes` handled for the program, before they are.
fn charge(caller: &mut Caller<'_, State>, bytes: u64) -> Result<(), Error> {
    let left = caller.get_fuel()?;
    let host = &mut caller.data_mut().host;
    host.outside = host.outside.saturating_add(100 + bytes / 4);
    if host.used(left) > host.budget {
        return Err(Error::host(OverBudget));
    }
    Ok(())
}

/// Offers `module` every function it imports.
pub fn define(linker: &mut Linker<State>, module: &Module) -> Result<(), Error> {
    linker
        .func_wrap(MODULE, "args_sizes_get", none_sizes)?
        .func_wrap(MODULE, "args_get", |_: i32, _: i32| OK)?
        .func_wrap(MODULE, "environ_sizes_get", none_sizes)?
        .func_wrap(MODULE, "environ_get", |_: i32, _: i32| OK)?
        .func_wrap(MODULE, "clock_res_get", clock_resolution)?
        .func_wrap(MODULE, "clock_time_get", clock_time)?
        .func_wrap(MODULE, "random_get", random)?
        .func_wrap(MODULE, "poll_oneoff", poll)?
        .func_wrap(MODULE, "sched_yield", || OK)?
        .func_wrap(MODULE, "proc_exit", |status: i32| -> Result<(), Error> {
            Err(Error::i32_exit(status))
        })?
        .func_wrap(MODULE, "fd_read", fd_read)?
        .func_wrap(MODULE, "fd_write", fd_write)?
        .func_wrap(MODULE, "fd_close", |fd: i32| stream(fd, OK))?
        .func_wrap(MODULE, "fd_seek", |fd: i32, _: i64, _: i32, _: i32| {
            stream(fd, SPIPE)
        })?
        .func_wrap(MODULE, "fd_fdstat_get", fdstat)?
        .func_wrap(MODULE, "fd_fdstat_set_flags", |fd: i32, _: i32| {
            stream(fd, OK)
        })?
        // There are no open directories, which is how a program learns that it has no files.
        .func_wrap(MODULE, "fd_prestat_get", |_: i32, _: i32| BADF)?
        .func_wrap(MODULE, "fd_prestat_dir_name", |_: i32, _: i32, _: i32| BADF)?;
    for import in module.imports() {
        let ExternType::Func(ty) = import.ty() else {
            continue;
        };
        if KNOWN.contains(&import.name()) {
            continue;
        }
        if ty.results() != [ValType::I32] {
            return Err(Error::new(format!(
                "`{}` is not a WASI function",
                import.name()
            )));
        }
        linker.func_new(MODULE, import.name(), ty.clone(), |_, _, results| {
            results[0] = Val::I32(NOSYS);
            Ok(())
        })?;
    }
    Ok(())
}

const KNOWN: [&str; 18] = [
    "args_sizes_get",
    "args_get",
    "environ_sizes_get",
    "environ_get",
    "clock_res_get",
    "clock_time_get",
    "random_get",
    "poll_oneoff",
    "sched_yield",
    "proc_exit",
    "fd_read",
    "fd_write",
    "fd_close",
    "fd_seek",
    "fd_fdstat_get",
    "fd_fdstat_set_flags",
    "fd_prestat_get",
    "fd_prestat_dir_name",
];

fn stream(fd: i32, answer: i32) -> i32 {
    if (0..=2).contains(&fd) {
        answer
    } else {
        BADF
    }
}

fn memory(caller: &Caller<'_, State>) -> Result<Memory, Error> {
    caller
        .get_export("memory")
        .and_then(Extern::into_memory)
        .ok_or_else(|| Error::new("the program does not export its memory"))
}

fn put(caller: &mut Caller<'_, State>, at: i32, bytes: &[u8]) -> Result<i32, Error> {
    let memory = memory(caller)?;
    Ok(match memory.write(caller, at as u32 as usize, bytes) {
        Ok(()) => OK,
        Err(_) => FAULT,
    })
}

fn none_sizes(mut caller: Caller<'_, State>, count: i32, bytes: i32) -> Result<i32, Error> {
    match put(&mut caller, count, &[0; 4])? {
        OK => put(&mut caller, bytes, &[0; 4]),
        error => Ok(error),
    }
}

fn clock_resolution(mut caller: Caller<'_, State>, _: i32, at: i32) -> Result<i32, Error> {
    put(&mut caller, at, &TICK_NANOS.to_le_bytes())
}

fn clock_time(mut caller: Caller<'_, State>, _: i32, _: i64, at: i32) -> Result<i32, Error> {
    charge(&mut caller, 8)?;
    let host = &mut caller.data_mut().host;
    host.clock = host.clock.saturating_add(TICK_NANOS);
    let now = host.clock;
    put(&mut caller, at, &now.to_le_bytes())
}

fn random(mut caller: Caller<'_, State>, at: i32, len: i32) -> Result<i32, Error> {
    let (at, len) = (at as u32 as usize, len as u32 as usize);
    let memory = memory(&caller)?;
    if at.saturating_add(len) > memory.data_size(&caller) {
        return Ok(FAULT);
    }
    // Hashing costs far more than copying.
    charge(&mut caller, len as u64 * 32)?;
    let (data, state) = memory.data_and_store_mut(&mut caller);
    for chunk in data[at..at + len].chunks_mut(32) {
        chunk.copy_from_slice(&state.host.random()[..chunk.len()]);
    }
    Ok(OK)
}

/// Waiting takes no time: every timer has already fired, and the clock says so.
fn poll(
    mut caller: Caller<'_, State>,
    subscriptions: i32,
    events: i32,
    count: i32,
    fired: i32,
) -> Result<i32, Error> {
    let count = count as u32;
    if count == 0 || count > MAX_BUFFERS {
        return Ok(INVAL);
    }
    charge(&mut caller, u64::from(count) * 80)?;
    let memory = memory(&caller)?;
    for index in 0..count as usize {
        let mut subscription = [0u8; 48];
        let at = (subscriptions as u32 as usize).saturating_add(index * 48);
        if memory.read(&caller, at, &mut subscription).is_err() {
            return Ok(FAULT);
        }
        let mut event = [0u8; 32];
        event[..8].copy_from_slice(&subscription[..8]);
        event[10] = subscription[8];
        if subscription[8] == 0 {
            let time = |bytes: &[u8]| bytes.iter().rev().fold(0u64, |n, b| n << 8 | u64::from(*b));
            let timeout = time(&subscription[24..32]);
            let absolute = subscription[40] & 1 == 1;
            let host = &mut caller.data_mut().host;
            let until = if absolute {
                timeout
            } else {
                host.clock.saturating_add(timeout)
            };
            host.clock = host.clock.max(until);
        }
        let at = (events as u32 as usize).saturating_add(index * 32);
        if memory.write(&mut caller, at, &event).is_err() {
            return Ok(FAULT);
        }
    }
    put(&mut caller, fired, &count.to_le_bytes())
}

fn fdstat(mut caller: Caller<'_, State>, fd: i32, at: i32) -> Result<i32, Error> {
    if !(0..=2).contains(&fd) {
        return Ok(BADF);
    }
    // Neither a file nor a terminal; it can be read (2) or written (64).
    let mut stat = [0u8; 24];
    stat[8] = if fd == 0 { 2 } else { 64 };
    put(&mut caller, at, &stat)
}

/// The buffers a read or write names, as ranges of the program's memory.
fn buffers(
    caller: &mut Caller<'_, State>,
    list: i32,
    count: i32,
) -> Result<Result<Vec<std::ops::Range<usize>>, i32>, Error> {
    let count = count as u32;
    if count > MAX_BUFFERS {
        return Ok(Err(INVAL));
    }
    charge(caller, u64::from(count) * 8)?;
    let memory = memory(caller)?;
    let size = memory.data_size(&*caller);
    let mut ranges = Vec::with_capacity(count as usize);
    for index in 0..count as usize {
        let mut entry = [0u8; 8];
        let at = (list as u32 as usize).saturating_add(index * 8);
        if memory.read(&*caller, at, &mut entry).is_err() {
            return Ok(Err(FAULT));
        }
        let [a, b, c, d, e, f, g, h] = entry;
        let start = u32::from_le_bytes([a, b, c, d]) as usize;
        let end = start.saturating_add(u32::from_le_bytes([e, f, g, h]) as usize);
        if end > size {
            return Ok(Err(FAULT));
        }
        ranges.push(start..end);
    }
    Ok(Ok(ranges))
}

fn fd_read(
    mut caller: Caller<'_, State>,
    fd: i32,
    list: i32,
    count: i32,
    done: i32,
) -> Result<i32, Error> {
    if fd != 0 {
        return Ok(BADF);
    }
    let ranges = match buffers(&mut caller, list, count)? {
        Ok(ranges) => ranges,
        Err(error) => return Ok(error),
    };
    let memory = memory(&caller)?;
    let mut total = 0;
    for range in ranges {
        let host = &caller.data().host;
        let len = range.len().min(host.input.len() - host.read);
        if len == 0 {
            continue;
        }
        charge(&mut caller, len as u64)?;
        let (data, state) = memory.data_and_store_mut(&mut caller);
        let host = &mut state.host;
        data[range.start..range.start + len]
            .copy_from_slice(&host.input[host.read..host.read + len]);
        host.read += len;
        total += len as u32;
    }
    put(&mut caller, done, &total.to_le_bytes())
}

fn fd_write(
    mut caller: Caller<'_, State>,
    fd: i32,
    list: i32,
    count: i32,
    done: i32,
) -> Result<i32, Error> {
    if fd != 1 && fd != 2 {
        return Ok(BADF);
    }
    let ranges = match buffers(&mut caller, list, count)? {
        Ok(ranges) => ranges,
        Err(error) => return Ok(error),
    };
    let memory = memory(&caller)?;
    let mut total = 0u32;
    for range in ranges {
        charge(&mut caller, range.len() as u64)?;
        total = total.wrapping_add(range.len() as u32);
        let (data, state) = memory.data_and_store_mut(&mut caller);
        let (bytes, host) = (&data[range], &mut state.host);
        if fd == 1 {
            if host.output.len() + bytes.len() > crate::MAX_OUTPUT_BYTES {
                host.output_full = true;
                return Err(Error::new("too much output"));
            }
            host.output.extend_from_slice(bytes);
        } else {
            host.log
                .extend_from_slice(&bytes[bytes.len().saturating_sub(LOG_BYTES)..]);
            let excess = host.log.len().saturating_sub(LOG_BYTES);
            host.log.drain(..excess);
        }
    }
    put(&mut caller, done, &total.to_le_bytes())
}
