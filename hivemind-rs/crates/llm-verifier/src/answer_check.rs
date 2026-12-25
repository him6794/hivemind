//! Tells whether a model wrote an answer, from the answer alone.
//!
//! A reference that runs the advertised model reads the answer token by token. Each token costs a gap: how much
//! less likely the reference finds it than its own first choice. Sampling makes an honest model pay a gap too, so
//! the average gap its sampling settings give is taken off. An honest answer comes out near zero, and a cheaper
//! build or another model above it. Nothing the answering Worker says about itself is used.
//!
//! Measured in section 13.9 of `docs/LLM_INFERENCE_PLAN_2026-11-13.md`.

/// Above this one answer is suspicious. In the measurement honest answers stayed below 0.16 and a Q4_K_M build passing
/// for Q8_0 below 0.26.
pub const SUSPICIOUS_EXCESS_GAP: f64 = 0.3;
/// A build this close shows only in the average. Honest Workers averaged at most 0.00, a Q4_K_M build passing for
/// Q8_0 0.09 to 0.11.
const CHEAPER_BUILD_GAP: f64 = 0.05;
const CHEAPER_BUILD_ANSWERS: u32 = 20;
/// Fewer scored tokens than this say nothing.
pub const MIN_SCORED_TOKENS: usize = 8;
/// What the engine samples with when a request leaves it open.
const DEFAULT_TOP_P: f64 = 0.95;
const MIN_P: f64 = 0.05;

/// One token of the answer, and the reference's most likely tokens at its place with their log-probabilities,
/// most likely first.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub token: i32,
    pub top: Vec<(i32, f32)>,
}

/// The sampling settings of the request. A `top_p` of zero means the request named none.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sampling {
    pub temperature: f32,
    pub top_p: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AnswerScore {
    pub scored_tokens: usize,
    pub mean_excess_gap: f64,
}

impl AnswerScore {
    #[must_use]
    pub fn suspicious(&self) -> bool {
        self.mean_excess_gap > SUSPICIOUS_EXCESS_GAP
    }
}

/// Whether the average over a Worker's answers points to a cheaper build than it advertises. Meaningful only when the
/// reference runs the advertised build.
#[must_use]
pub fn likely_cheaper_build(answers: u32, mean_excess_gap: f64) -> bool {
    answers >= CHEAPER_BUILD_ANSWERS && mean_excess_gap > CHEAPER_BUILD_GAP
}

/// `None` when too few tokens could be scored. Steps where the reference named nothing are left out.
#[must_use]
pub fn score(steps: &[Step], sampling: Sampling) -> Option<AnswerScore> {
    let mut total = 0.0;
    let mut scored = 0usize;
    for step in steps {
        let (Some(first), Some(last)) = (step.top.first(), step.top.last()) else {
            continue;
        };
        if step.top.iter().any(|(_, logprob)| !logprob.is_finite()) {
            continue;
        }
        // A token outside the list is at most as likely as the last one on it.
        let own = step
            .top
            .iter()
            .find(|(token, _)| *token == step.token)
            .unwrap_or(last);
        total += f64::from(first.1 - own.1) - expected_gap(&step.top, sampling);
        scored += 1;
    }
    (scored >= MIN_SCORED_TOKENS).then(|| AnswerScore {
        scored_tokens: scored,
        mean_excess_gap: total / scored as f64,
    })
}

/// The average gap of a token the reference itself would sample here. As in the engine, top-p and min-p cut the list
/// before the temperature applies.
fn expected_gap(top: &[(i32, f32)], sampling: Sampling) -> f64 {
    let temperature = f64::from(sampling.temperature);
    if temperature <= 0.0 {
        return 0.0;
    }
    let top_p = if sampling.top_p > 0.0 {
        f64::from(sampling.top_p)
    } else {
        DEFAULT_TOP_P
    };
    let best = f64::from(top[0].1);
    let (mut seen, mut weights, mut gaps) = (0.0, 0.0, 0.0);
    for &(_, logprob) in top {
        let gap = best - f64::from(logprob);
        if seen >= top_p || (-gap).exp() < MIN_P {
            break;
        }
        seen += f64::from(logprob).exp();
        let weight = (-gap / temperature).exp();
        weights += weight;
        gaps += gap * weight;
    }
    if weights > 0.0 {
        gaps / weights
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GREEDY: Sampling = Sampling {
        temperature: 0.0,
        top_p: 0.0,
    };

    fn steps(token: i32, count: usize) -> Vec<Step> {
        let top = vec![
            (1, 0.6_f32.ln()),
            (2, 0.3_f32.ln()),
            (3, 0.09_f32.ln()),
            (4, 0.01_f32.ln()),
        ];
        vec![Step { token, top }; count]
    }

    #[test]
    fn the_references_own_choices_cost_nothing_and_unlikely_ones_are_flagged() {
        let honest = score(&steps(1, 20), GREEDY).expect("enough tokens");
        assert_eq!((honest.scored_tokens, honest.mean_excess_gap), (20, 0.0));
        assert!(!honest.suspicious());
        let other = score(&steps(3, 20), GREEDY).expect("enough tokens");
        assert!(other.suspicious());
        // A token the reference does not list costs as much as the last one it does.
        let unlisted = score(&steps(99, 20), GREEDY).expect("enough tokens");
        assert!((unlisted.mean_excess_gap - 60.0_f64.ln()).abs() < 1e-3);
    }

    #[test]
    fn sampling_from_the_references_own_distribution_averages_out_to_zero() {
        // Shares of 0.6 : 0.3 : 0.09. The fourth token is below min-p, so it is never drawn.
        let mut drawn = steps(1, 60);
        drawn.extend(steps(2, 30));
        drawn.extend(steps(3, 9));
        let sampling = Sampling {
            temperature: 1.0,
            top_p: 1.0,
        };
        let score = score(&drawn, sampling).expect("enough tokens");
        assert!(score.mean_excess_gap.abs() < 1e-4, "{score:?}");
    }

    #[test]
    fn a_close_build_shows_only_over_many_answers() {
        assert!(!likely_cheaper_build(4, 0.09));
        assert!(likely_cheaper_build(40, 0.09));
        assert!(!likely_cheaper_build(40, 0.02));
    }

    #[test]
    fn a_tight_top_p_leaves_only_the_first_choice() {
        let sampling = Sampling {
            temperature: 1.0,
            top_p: 0.5,
        };
        assert_eq!(expected_gap(&steps(1, 1)[0].top, sampling), 0.0);
    }

    #[test]
    fn too_little_evidence_gives_no_score() {
        assert_eq!(score(&steps(3, MIN_SCORED_TOKENS - 1), GREEDY), None);
        let mut silent = steps(3, 20);
        silent.iter_mut().for_each(|step| step.top.clear());
        assert_eq!(score(&silent, GREEDY), None);
        let mut broken = steps(3, 20);
        broken.iter_mut().for_each(|step| step.top[0].1 = f32::NAN);
        assert_eq!(score(&broken, GREEDY), None);
    }
}
