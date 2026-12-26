//! How long a Worker is busy with one unit of fuel, by kind of work. No kind should stand far above the first.
use std::{sync::atomic::AtomicBool, time::Instant};
fn main() {
    let locals = "(local ".to_string() + &"i64 ".repeat(5000) + ")";
    let cases = [
        ("loop add", r#"(module (func (export "_start") (local i64) (loop $l (local.set 0 (i64.add (local.get 0) (i64.const 3))) (br $l))))"#.to_string()),
        ("mem", r#"(module (memory (export "memory") 100) (func (export "_start") (local i32) (loop $l (i32.store (i32.and (local.get 0) (i32.const 4194300)) (i32.add (i32.load (i32.and (local.get 0) (i32.const 4194300))) (i32.const 1))) (local.set 0 (i32.add (local.get 0) (i32.const 40))) (br $l))))"#.to_string()),
        ("f64 div", r#"(module (func (export "_start") (local f64) (loop $l (local.set 0 (f64.div (local.get 0) (f64.const 3))) (br $l))))"#.to_string()),
        ("big frame", format!(r#"(module (func $f {locals}) (func (export "_start") (loop $l (call $f) (br $l))))"#)),
        ("grow", r#"(module (memory (export "memory") 1) (func (export "_start") (loop $l (drop (memory.grow (i32.const 2000))) (br $l))))"#.to_string()),
        ("table.fill", r#"(module (table 90000 funcref) (func (export "_start") (loop $l (table.fill (i32.const 0) (ref.null func) (i32.const 90000)) (br $l))))"#.to_string()),
        ("mem.fill", r#"(module (memory (export "memory") 1000) (func (export "_start") (loop $l (memory.fill (i32.const 0) (i32.const 1) (i32.const 60000000)) (br $l))))"#.to_string()),
        ("clock", r#"(module (import "wasi_snapshot_preview1" "clock_time_get" (func $c (param i32 i64 i32) (result i32))) (memory (export "memory") 1) (func (export "_start") (loop $l (drop (call $c (i32.const 0) (i64.const 0) (i32.const 0))) (br $l))))"#.to_string()),
        ("random", r#"(module (import "wasi_snapshot_preview1" "random_get" (func $c (param i32 i32) (result i32))) (memory (export "memory") 1) (func (export "_start") (loop $l (drop (call $c (i32.const 0) (i32.const 60000))) (br $l))))"#.to_string()),
    ];
    for (name, text) in cases {
        let wasm = wat::parse_str(&text).unwrap();
        let fuel = std::env::args()
            .nth(1)
            .map_or(200_000_000u64, |n| n.parse().unwrap());
        let t = Instant::now();
        let r = hivemind_wasm_runtime::run(
            &wasm,
            "1",
            fuel / hivemind_wasm_runtime::FUEL_PER_UNIT,
            &AtomicBool::new(false),
        );
        println!(
            "{name:12} {:8.2} ns/fuel {:?}",
            t.elapsed().as_nanos() as f64 / fuel as f64,
            r.map(|_| ()).map_err(|e| e.code)
        );
    }
}
