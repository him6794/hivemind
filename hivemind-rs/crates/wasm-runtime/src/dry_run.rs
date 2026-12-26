//! One metered run on this machine, to see a result and its price before a task is sent.

use crate::{decode_module, run, Failed};
use managed_function_runtime::dry_run::{
    DryRunFailure, DryRunLimits, DryRunOutcome, DryRunSuccess, FailureCause,
};
use managed_function_runtime::ExecutionReceipt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};

/// Runs a program as a replica would. `source` is the program as a task carries it.
pub fn dry_run(source: &str, input: &str, limits: DryRunLimits) -> DryRunOutcome {
    let failure = |failed: Failed| DryRunFailure {
        cause: match failed.code {
            "usage_exhausted" => FailureCause::UsageLimit,
            "cancelled" => FailureCause::TimedOut,
            _ => FailureCause::Program,
        },
        code: failed.code.into(),
        message: failed.message,
        line: None,
        column: None,
        usage_units: Some(failed.usage_units),
    };
    let module = decode_module(source).map_err(|error| {
        failure(Failed {
            code: "invalid_program",
            message: error.to_string(),
            usage_units: 0,
        })
    })?;
    let cancelled = AtomicBool::new(false);
    let (finished, ended) = mpsc::channel::<()>();
    let ran = std::thread::scope(|scope| {
        let flag = &cancelled;
        scope.spawn(move || {
            if ended.recv_timeout(limits.wall_time) == Err(RecvTimeoutError::Timeout) {
                flag.store(true, Ordering::Release);
            }
        });
        let ran = run(&module, input, limits.max_usage_units, &cancelled);
        drop(finished);
        ran
    });
    ran.map(|done| DryRunSuccess {
        receipt: ExecutionReceipt {
            executed_ops: done.usage_units,
            usage_units: done.usage_units,
            output_bytes: done.output.len(),
            ..ExecutionReceipt::default()
        },
        output: done.output,
    })
    .map_err(failure)
}
