//! Context and output planning from the memory a host has.
//!
//! A model server keeps the weights in memory and reserves a KV cache for every token of
//! every slot's window. Given the memory a host can give a model, this module finds the
//! largest per-slot window that fits, and from it the largest output a request may ask for.
//! The output limit therefore follows the host's RAM or VRAM instead of a fixed number.

use crate::gguf::GgufSummary;
use crate::server::{
    usable_memory, RuntimeError, MAX_NEW_TOKENS, MAX_PARALLEL_SLOTS, MIN_SAFE_CONTEXT,
};

const MIB: u64 = 1024 * 1024;
const RAM_RESERVE_PERCENT: u64 = 15;
const ACCELERATOR_RESERVE_PERCENT: u64 = 10;
const HEADROOM_FLOOR_BYTES: u64 = 256 * MIB;
/// Largest window any model may have, in tokens.
const MAX_WINDOW_TOKENS: u64 = 131_072;
/// The window a model should get on a host to be worth preferring. When two sizes of one model can both be
/// hosted, the larger is used only if it gets at least this window; otherwise the smaller one is tried.
pub const PREFERRED_MIN_WINDOW: u32 = 4096;

/// The memory a model may use on a host with `available_bytes`. Accelerator memory keeps 10% free and host
/// RAM 15%, as the planner has always done.
#[must_use]
pub fn usable_for_model(available_bytes: u64, accelerator: bool) -> u64 {
    let reserve = if accelerator {
        ACCELERATOR_RESERVE_PERCENT
    } else {
        RAM_RESERVE_PERCENT
    };
    usable_memory(available_bytes, reserve, HEADROOM_FLOOR_BYTES)
}

/// Working memory beyond the weights and the KV cache: the larger of an eighth of the weights and 64 MiB.
#[must_use]
pub fn working_bytes(model_bytes: u64) -> u64 {
    (model_bytes / 8).max(64 * MIB)
}

/// The window and output a model can have on one host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextPlan {
    /// Tokens each slot may hold: the prompt and the output together.
    pub context_per_slot: u32,
    /// Requests the server decodes at once.
    pub slots: u32,
    pub kv_bytes_per_token: u64,
    /// Weights, the KV cache for every slot, and working memory.
    pub required_bytes: u64,
    /// The largest output a request may ask for on this host.
    pub max_output_tokens: u32,
}

/// Plans the window for one model.
///
/// `requested_context` is the operator's window and `catalog_context` the model's own limit; the
/// window is the smaller of those and the largest that fits `usable_bytes` with `slots` slots. The
/// output limit is `output_cap` (never above the protocol maximum) and never more than one token less
/// than the window, because the prompt shares it.
pub fn plan_context(
    model_bytes: u64,
    summary: &GgufSummary,
    requested_context: u32,
    catalog_context: u32,
    slots: u32,
    usable_bytes: u64,
    output_cap: u32,
) -> Result<ContextPlan, RuntimeError> {
    if slots == 0 || slots > MAX_PARALLEL_SLOTS {
        return Err(RuntimeError::InvalidConfig("parallel slots must be 1 to 8"));
    }
    let kv_bytes_per_token = summary.kv_bytes_per_token();
    if kv_bytes_per_token == 0 {
        return Err(RuntimeError::InvalidConfig(
            "the model header gives no KV cache to size",
        ));
    }
    let fixed = model_bytes.saturating_add(working_bytes(model_bytes));
    if fixed >= usable_bytes {
        return Err(RuntimeError::InsufficientMemory(format!(
            "the model needs {} MiB before any context, only {} MiB usable",
            fixed.div_ceil(MIB),
            usable_bytes / MIB,
        )));
    }
    let room = usable_bytes - fixed;
    let memory_tokens = room / kv_bytes_per_token.saturating_mul(u64::from(slots));
    let ceiling = u64::from(requested_context.min(catalog_context).max(1)).min(MAX_WINDOW_TOKENS);
    let window = memory_tokens.min(ceiling);
    let floor = u64::from(MIN_SAFE_CONTEXT).min(ceiling);
    if window < floor {
        return Err(RuntimeError::InsufficientMemory(format!(
            "a {floor}-token window for {slots} slot(s) needs {} MiB of KV cache, only {} MiB usable",
            (kv_bytes_per_token * floor * u64::from(slots)).div_ceil(MIB),
            room / MIB,
        )));
    }
    let context_per_slot = u32::try_from(window).unwrap_or(u32::MAX);
    let kv_total = kv_bytes_per_token
        .saturating_mul(u64::from(context_per_slot))
        .saturating_mul(u64::from(slots));
    let max_output_tokens = output_cap
        .min(MAX_NEW_TOKENS)
        .min(context_per_slot.saturating_sub(1))
        .max(1);
    Ok(ContextPlan {
        context_per_slot,
        slots,
        kv_bytes_per_token,
        required_bytes: fixed.saturating_add(kv_total),
        max_output_tokens,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 360M-class model: 32 layers, 5 KV heads, 64-wide heads. 32 x 5 x (2 + 2 blocks) x 34 = 21,760 bytes a token
    /// at q8_0.
    fn small_summary() -> GgufSummary {
        GgufSummary {
            version: 3,
            architecture: "llama".to_owned(),
            file_type: Some(7),
            context_length: Some(8192),
            layers: 32,
            kv_heads_total: 32 * 5,
            key_head_dim: 64,
            value_head_dim: 64,
        }
    }

    const MODEL_BYTES: u64 = 386_404_992;

    #[test]
    fn plenty_of_memory_gives_the_model_its_full_window_and_the_output_cap() {
        let plan = plan_context(
            MODEL_BYTES,
            &small_summary(),
            8192,
            8192,
            1,
            8 * 1024 * MIB,
            4096,
        )
        .expect("fits");
        assert_eq!(plan.context_per_slot, 8192);
        assert_eq!(plan.max_output_tokens, 4096);
        assert_eq!(plan.kv_bytes_per_token, 21_760);
    }

    #[test]
    fn a_small_host_gives_a_smaller_window_and_a_smaller_output_limit() {
        // Usable memory leaves about 60 MiB for the KV cache: about 2,900 tokens at q8_0, under the 4,096 output cap.
        let usable = MODEL_BYTES + working_bytes(MODEL_BYTES) + 60 * MIB;
        let plan =
            plan_context(MODEL_BYTES, &small_summary(), 8192, 8192, 1, usable, 4096).expect("fits");
        assert!(
            plan.context_per_slot < 4096,
            "window {}",
            plan.context_per_slot
        );
        assert!(
            plan.context_per_slot >= 2_500,
            "window {}",
            plan.context_per_slot
        );
        assert_eq!(plan.max_output_tokens, plan.context_per_slot - 1);
        assert!(plan.required_bytes <= usable);
    }

    #[test]
    fn every_extra_slot_shrinks_each_window() {
        let usable = MODEL_BYTES + working_bytes(MODEL_BYTES) + 600 * MIB;
        let one =
            plan_context(MODEL_BYTES, &small_summary(), 8192, 8192, 1, usable, 4096).expect("fits");
        let four =
            plan_context(MODEL_BYTES, &small_summary(), 8192, 8192, 4, usable, 4096).expect("fits");
        assert!(four.context_per_slot < one.context_per_slot);
        assert_eq!(four.slots, 4);
    }

    #[test]
    fn the_operator_window_and_the_catalog_limit_both_cap_the_window() {
        let plan = plan_context(
            MODEL_BYTES,
            &small_summary(),
            2048,
            8192,
            1,
            8 * 1024 * MIB,
            4096,
        )
        .expect("fits");
        assert_eq!(plan.context_per_slot, 2048);
        let plan = plan_context(
            MODEL_BYTES,
            &small_summary(),
            16_384,
            4096,
            1,
            8 * 1024 * MIB,
            4096,
        )
        .expect("fits");
        assert_eq!(plan.context_per_slot, 4096);
    }

    #[test]
    fn the_output_cap_is_honoured_below_the_window() {
        let plan = plan_context(
            MODEL_BYTES,
            &small_summary(),
            8192,
            8192,
            1,
            8 * 1024 * MIB,
            1024,
        )
        .expect("fits");
        assert_eq!(plan.max_output_tokens, 1024);
    }

    #[test]
    fn a_model_that_does_not_fit_is_refused_with_the_numbers() {
        match plan_context(
            MODEL_BYTES,
            &small_summary(),
            8192,
            8192,
            1,
            300 * MIB,
            4096,
        ) {
            Err(RuntimeError::InsufficientMemory(reason)) => {
                assert!(reason.contains("MiB"), "{reason}");
            }
            other => panic!("expected insufficient memory, got {other:?}"),
        }
    }

    #[test]
    fn too_many_slots_are_refused() {
        assert!(matches!(
            plan_context(
                MODEL_BYTES,
                &small_summary(),
                8192,
                8192,
                9,
                8 * 1024 * MIB,
                4096
            ),
            Err(RuntimeError::InvalidConfig(_))
        ));
    }

    #[test]
    fn a_model_header_with_no_kv_cache_is_refused() {
        let mut summary = small_summary();
        summary.kv_heads_total = 0;
        assert!(matches!(
            plan_context(MODEL_BYTES, &summary, 8192, 8192, 1, 8 * 1024 * MIB, 4096),
            Err(RuntimeError::InvalidConfig(_))
        ));
    }

    #[test]
    fn accelerators_keep_a_smaller_share_free_than_host_ram() {
        let gib = 1024 * MIB;
        assert!(usable_for_model(8 * gib, true) > usable_for_model(8 * gib, false));
        assert_eq!(usable_for_model(100, false), 0);
    }
}
