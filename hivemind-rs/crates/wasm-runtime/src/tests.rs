use super::*;
use std::time::{Duration, Instant};

const PLENTY: u64 = 1_000_000;

fn module(text: &str) -> Vec<u8> {
    wat::parse_str(text).expect("valid test program")
}

fn run_with(text: &str, input: &str, units: u64) -> Result<Finished, Failed> {
    run(&module(text), input, units, &AtomicBool::new(false))
}

/// A program with memory and the usual imports around `body`.
fn program(body: &str) -> String {
    let import = |name: &str, params: &str| {
        format!(
            r#"(import "wasi_snapshot_preview1" "{name}" (func ${name} (param {params}) (result i32)))"#
        )
    };
    format!(
        r#"(module {} {} {} {}
            (import "wasi_snapshot_preview1" "proc_exit" (func $proc_exit (param i32)))
            (memory (export "memory") 1)
            (func $write (param $fd i32) (param $at i32) (param $len i32)
                (i32.store (i32.const 0) (local.get $at))
                (i32.store (i32.const 4) (local.get $len))
                (drop (call $fd_write (local.get $fd) (i32.const 0) (i32.const 1) (i32.const 8))))
            {body})"#,
        import("fd_read", "i32 i32 i32 i32"),
        import("fd_write", "i32 i32 i32 i32"),
        import("random_get", "i32 i32"),
        import("clock_time_get", "i32 i64 i32"),
    )
}

/// Copies its input to its output.
const ECHO: &str = r#"(func (export "_start")
    (i32.store (i32.const 0) (i32.const 1000))
    (i32.store (i32.const 4) (i32.const 500))
    (drop (call $fd_read (i32.const 0) (i32.const 0) (i32.const 1) (i32.const 8)))
    (call $write (i32.const 1) (i32.const 1000) (i32.load (i32.const 8))))"#;

#[test]
fn a_program_reads_its_input_and_writes_its_result() {
    let done = run_with(&program(ECHO), r#"{"n":7,"é":1}"#, PLENTY).unwrap();
    assert_eq!(done.output, r#"{"n":7,"é":1}"#);
    assert!(done.usage_units > 0 && done.usage_units < 100, "{done:?}");
}

#[test]
fn every_run_has_the_same_result_and_the_same_cost() {
    let noisy = program(
        r#"(func (export "_start") (local $i i32)
            (drop (call $random_get (i32.const 1000) (i32.const 40)))
            (drop (call $clock_time_get (i32.const 0) (i64.const 1) (i32.const 1040)))
            (i32.store8 (i32.const 1048) (f32.gt (f32.const 1.5) (f32.const 0.5)))
            ;; Text, so that it can be a result: each byte as one of 16 letters.
            (loop $next
                (i32.store8 (i32.add (i32.const 1000) (local.get $i))
                    (i32.add (i32.const 97)
                        (i32.and (i32.load8_u (i32.add (i32.const 1000) (local.get $i))) (i32.const 15))))
                (local.set $i (i32.add (local.get $i) (i32.const 1)))
                (br_if $next (i32.lt_u (local.get $i) (i32.const 49))))
            (call $write (i32.const 1) (i32.const 1000) (i32.const 49)))"#,
    );
    let first = run_with(&noisy, "1", PLENTY).unwrap();
    assert_eq!(first.output.len(), 49);
    assert_eq!(run_with(&noisy, "1", PLENTY).unwrap(), first);
    // Another budget slices the run differently, which must not show.
    assert_eq!(
        run_with(&noisy, "1", first.usage_units).unwrap(),
        first,
        "the cost is exact"
    );
    assert_ne!(run_with(&noisy, "2", PLENTY).unwrap().output, first.output);
}

#[test]
fn an_endless_program_ends_with_its_budget_or_when_cancelled() {
    let endless = module(&program(r#"(func (export "_start") (loop $l (br $l)))"#));
    let failed = run(&endless, "1", 5_000, &AtomicBool::new(false)).unwrap_err();
    assert_eq!(failed.code, "usage_exhausted");
    assert_eq!(failed.usage_units, 5_000);

    let cancelled = AtomicBool::new(false);
    let started = Instant::now();
    let failed = std::thread::scope(|scope| {
        let running = scope.spawn(|| run(&endless, "1", u64::MAX, &cancelled));
        std::thread::sleep(Duration::from_millis(50));
        cancelled.store(true, Ordering::Release);
        running.join().unwrap().unwrap_err()
    });
    assert_eq!(failed.code, "cancelled");
    assert!(started.elapsed() < Duration::from_secs(20));
}

#[test]
fn work_outside_the_program_is_metered_too() {
    // A few instructions that would hash 60 KiB each time.
    let random = program(
        r#"(func (export "_start") (loop $l
            (drop (call $random_get (i32.const 1000) (i32.const 60000))) (br $l)))"#,
    );
    let failed = run_with(&random, "1", 100_000).unwrap_err();
    assert_eq!(failed.code, "usage_exhausted");
    assert_eq!(failed.usage_units, 100_000);
}

#[test]
fn memory_stops_growing_at_the_limit() {
    // Asks for a page at a time until refused, then writes how many it got as two bytes of text.
    let greedy = program(
        r#"(func (export "_start") (local $n i32)
            (block $full (loop $more
                (br_if $full (i32.eq (memory.grow (i32.const 64)) (i32.const -1)))
                (local.set $n (i32.add (local.get $n) (i32.const 1)))
                (br $more)))
            (i32.store8 (i32.const 100) (i32.add (i32.const 48) (local.get $n)))
            (call $write (i32.const 1) (i32.const 100) (i32.const 1)))"#,
    );
    // 2048 pages in all, one of them from the start, so 31 steps of 64.
    let done = run_with(&greedy, "1", PLENTY).unwrap();
    assert_eq!(done.output, char::from(48 + 31).to_string());
    assert!(done.usage_units > MAX_MEMORY_BYTES as u64 / 64 / FUEL_PER_UNIT / 2);
    let huge = r#"(module (memory (export "memory") 3000) (func (export "_start")))"#;
    assert_eq!(
        run_with(huge, "1", PLENTY).unwrap_err().code,
        "program_crashed"
    );
}

#[test]
fn a_failure_says_what_the_program_said() {
    let body = |end: &str| {
        program(&format!(
            r#"(data (i32.const 200) "no such column\n")
            (func (export "_start") (call $write (i32.const 2) (i32.const 200) (i32.const 15)) {end})"#
        ))
    };
    let failed = run_with(&body("(call $proc_exit (i32.const 3))"), "1", PLENTY).unwrap_err();
    assert_eq!(failed.code, "program_failed");
    assert_eq!(
        failed.message,
        "the program ended with status 3: no such column"
    );
    let failed = run_with(&body("unreachable"), "1", PLENTY).unwrap_err();
    assert_eq!(failed.code, "program_crashed");
    assert!(failed.message.ends_with(": no such column"), "{failed}");
    // Leaving with status 0 is how most programs finish.
    let done = run_with(&body("(call $proc_exit (i32.const 0))"), "1", PLENTY).unwrap();
    assert_eq!(done.output, "");
}

#[test]
fn output_is_bounded_and_must_be_text() {
    let flood = program(
        r#"(func (export "_start") (loop $l
            (call $write (i32.const 1) (i32.const 1000) (i32.const 1000)) (br $l)))"#,
    );
    assert_eq!(
        run_with(&flood, "1", PLENTY).unwrap_err().code,
        "output_limit"
    );
    let binary = program(
        r#"(data (i32.const 200) "\ff\fe")
        (func (export "_start") (call $write (i32.const 1) (i32.const 200) (i32.const 2)))"#,
    );
    assert_eq!(
        run_with(&binary, "1", PLENTY).unwrap_err().code,
        "invalid_output"
    );
}

#[test]
fn bad_pointers_are_errors_and_files_do_not_exist() {
    // Each answer becomes a digit pair: fault (21), bad descriptor (08), not supported (52).
    let text = r#"(module
        (import "wasi_snapshot_preview1" "random_get" (func $random (param i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "fd_prestat_get" (func $prestat (param i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "path_open"
            (func $open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
        (memory (export "memory") 1)
        (func (export "_start")
            (if (i32.ne (call $random (i32.const 65530) (i32.const 100)) (i32.const 21))
                (then (call $exit (i32.const 1))))
            (if (i32.ne (call $random (i32.const -1) (i32.const -1)) (i32.const 21))
                (then (call $exit (i32.const 2))))
            (if (i32.ne (call $prestat (i32.const 3) (i32.const 0)) (i32.const 8))
                (then (call $exit (i32.const 3))))
            (if (i32.ne (call $open (i32.const 3) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0)
                    (i64.const 0) (i64.const 0) (i32.const 0) (i32.const 0)) (i32.const 52))
                (then (call $exit (i32.const 4))))))"#;
    run_with(text, "1", PLENTY).unwrap();
}

#[test]
fn only_wasi_commands_are_accepted() {
    let check = |text: &str| check_module(&module(text));
    assert_eq!(check(&program(ECHO)), Ok(()));
    assert_eq!(check("(module)"), Err(ModuleError::NoStart));
    assert_eq!(
        check(r#"(module (func (export "_start") (param i32)))"#),
        Err(ModuleError::NoStart)
    );
    assert_eq!(
        check(r#"(module (import "env" "socket" (func)) (func (export "_start")))"#),
        Err(ModuleError::Import("env.socket".into()))
    );
    assert_eq!(
        check(r#"(module (import "env" "memory" (memory 1)) (func (export "_start")))"#),
        Err(ModuleError::Import("env.memory".into()))
    );
    let broken = [&b"\0asm\x01\0\0\0"[..], &[1, 200, 3]].concat();
    assert!(matches!(
        check_module(&broken),
        Err(ModuleError::Invalid(_))
    ));
}

#[test]
fn a_program_travels_as_bounded_base64() {
    let echo = module(&program(ECHO));
    assert_eq!(decode_module(&encode_module(&echo)), Ok(echo));
    assert_eq!(decode_module("return 1;"), Err(ModuleError::Encoding));
    assert_eq!(decode_module("cmV0dXJu"), Err(ModuleError::NotWasm));
    let mut large = b"\0asm\x01\0\0\0".to_vec();
    large.resize(MAX_MODULE_BYTES, 0);
    let encoded = encode_module(&large);
    assert_eq!(encoded.len(), MAX_SOURCE_BYTES);
    assert_eq!(
        decode_module(&encoded).map(|bytes| bytes.len()),
        Ok(MAX_MODULE_BYTES)
    );
    large.push(0);
    assert_eq!(
        decode_module(&encode_module(&large)),
        Err(ModuleError::TooLarge)
    );
}

#[test]
fn a_dry_run_costs_what_a_replica_costs_and_ends_in_time() {
    use managed_function_runtime::dry_run::{DryRunLimits, FailureCause};
    let echo = module(&program(ECHO));
    let limits = DryRunLimits::default();
    let dry = dry_run::dry_run(&encode_module(&echo), "[1]", limits).unwrap();
    let real = run_with(&program(ECHO), "[1]", PLENTY).unwrap();
    assert_eq!(
        (dry.output, dry.receipt.usage_units),
        (real.output, real.usage_units)
    );
    let endless = module(&program(r#"(func (export "_start") (loop $l (br $l)))"#));
    let failed = dry_run::dry_run(
        &encode_module(&endless),
        "1",
        DryRunLimits {
            max_usage_units: u64::MAX,
            wall_time: Duration::from_millis(50),
        },
    )
    .unwrap_err();
    assert_eq!(failed.cause, FailureCause::TimedOut);
}
