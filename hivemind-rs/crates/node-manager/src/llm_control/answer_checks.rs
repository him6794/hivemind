//! Checks of answers that other accounts' Workers gave.
//!
//! Nodepool picks a share of the finished public requests and has a verifier Worker, named by its operator, score the
//! text it relayed itself (see `hivemind_llm_verifier::answer_check`). The result is recorded for the administrator
//! and changes no settlement, reputation or balance. The operator bears the cost.
//!
//! A sampled prompt and answer wait in memory only; they are never written to the database. Requests served by the
//! caller's own devices are never sampled.

use super::*;
use hivemind_auth::worker_execution::llm_score_task_id;
use hivemind_llm_verifier::answer_check::{
    likely_cheaper_build, score, AnswerScore, Sampling, Step,
};
use hivemind_proto::{
    AnswerCheckEntry, AnswerCheckWorker, LlmChatMessage, WorkerLlmScoreRequest,
    WorkerLlmScoreResponse,
};

/// Answers waiting for a verifier. More are not sampled.
const MAX_QUEUED: usize = 64;
/// A longer prompt and answer are not kept for a check.
const MAX_SAMPLE_BYTES: usize = 256 * 1024;
/// Tokens scored in one answer.
const SCORED_TOKENS: u32 = 96;
/// How long an answer waits for a verifier that is free.
const VERIFIER_WAIT: Duration = Duration::from_secs(120);
const VERIFIER_POLL: Duration = Duration::from_secs(5);
/// Days the per-Worker averages cover.
const SUMMARY_DAYS: i32 = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerCheckSettings {
    pub rate_bps: u32,
    pub verifiers: Vec<String>,
}

impl AnswerCheckSettings {
    /// `None` when the checks are off. A half-set configuration is an error, not silence.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let read = |name| std::env::var(name).unwrap_or_default();
        Self::parse(
            &read("HIVEMIND_LLM_CHECK_RATE_BPS"),
            &read("HIVEMIND_LLM_CHECK_VERIFIERS"),
        )
    }

    fn parse(rate: &str, verifiers: &str) -> anyhow::Result<Option<Self>> {
        let rate_bps = match rate.trim() {
            "" => 0,
            rate => rate
                .parse::<u32>()
                .ok()
                .filter(|rate| *rate <= 10_000)
                .ok_or_else(|| {
                    anyhow::anyhow!("HIVEMIND_LLM_CHECK_RATE_BPS must be from 0 to 10000")
                })?,
        };
        if rate_bps == 0 {
            return Ok(None);
        }
        let verifiers: Vec<String> = verifiers
            .split(',')
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect();
        anyhow::ensure!(
            !verifiers.is_empty(),
            "set HIVEMIND_LLM_CHECK_VERIFIERS to the Worker ids that score answers"
        );
        Ok(Some(Self {
            rate_bps,
            verifiers,
        }))
    }
}

/// One answer to check.
pub(super) struct AnswerSample {
    pub request_id: String,
    pub model_id: String,
    pub worker_id: String,
    pub worker_owner: String,
    pub quantization: String,
    pub messages: Vec<LlmChatMessage>,
    pub prompt: String,
    pub answer: String,
    pub sampling: Sampling,
    pub claimed_tokens: u32,
}

/// Decides which answers are checked, and holds them for the runner.
#[derive(Clone)]
pub(super) struct AnswerChecks {
    rate_bps: u32,
    queue: mpsc::Sender<AnswerSample>,
}

impl AnswerChecks {
    /// Whether to check the answer of a request about to start. The draw stays on Nodepool, so a Worker cannot tell.
    pub(super) fn draws(&self) -> bool {
        use rand::Rng;
        rand::thread_rng().gen_range(0..10_000) < self.rate_bps
    }

    pub(super) fn submit(&self, sample: AnswerSample) {
        let prompt: usize = sample.messages.iter().map(|m| m.content.len()).sum();
        if prompt + sample.prompt.len() + sample.answer.len() > MAX_SAMPLE_BYTES {
            return;
        }
        if let Err(error) = self.queue.try_send(sample) {
            tracing::warn!(%error, "an answer was not checked: the verifiers are behind");
        }
    }
}

/// A verifier that can take an answer now.
struct Verifier {
    worker_id: String,
    owner: String,
    address: String,
    quantization: String,
    _slot: InFlightGuard,
}

/// How a check ended.
struct Outcome {
    verifier: String,
    verifier_quantization: String,
    answer_tokens: u32,
    result: Result<AnswerScore, String>,
}

impl Outcome {
    fn unverified(reason: impl Into<String>) -> Self {
        Self {
            verifier: String::new(),
            verifier_quantization: String::new(),
            answer_tokens: 0,
            result: Err(reason.into()),
        }
    }
}

impl GrpcLlmInferenceService {
    /// Turns the checks on and starts the task that runs them.
    #[must_use]
    pub fn with_answer_checks(mut self, settings: Option<AnswerCheckSettings>) -> Self {
        let Some(settings) = settings else {
            return self;
        };
        let (queue, mut waiting) = mpsc::channel(MAX_QUEUED);
        let runner = self.clone();
        self.checks = Some(AnswerChecks {
            rate_bps: settings.rate_bps,
            queue,
        });
        tokio::spawn(async move {
            while let Some(sample) = waiting.recv().await {
                let outcome = runner.check_answer(&settings.verifiers, &sample).await;
                if let Err(error) = record(&runner.db_pool, &sample, &outcome).await {
                    tracing::warn!(%error, "an answer check could not be recorded");
                }
            }
        });
        self
    }

    /// Waits for a verifier and scores one answer. A verifier that fails is tried again until the wait is over.
    async fn check_answer(&self, verifiers: &[String], sample: &AnswerSample) -> Outcome {
        let deadline = Instant::now() + VERIFIER_WAIT;
        let mut reason = "no verifier with this model was free".to_owned();
        loop {
            match self.free_verifier(verifiers, sample).await {
                Ok(Some(verifier)) => match self.ask_verifier(&verifier, sample).await {
                    Ok(reply) => {
                        return Outcome {
                            verifier: verifier.worker_id,
                            verifier_quantization: verifier.quantization,
                            answer_tokens: reply.answer_tokens,
                            result: judge(&reply, sample.sampling),
                        }
                    }
                    Err(status) => {
                        reason = format!("the verifier could not score it: {}", status.message());
                        // Another try would end the same way.
                        if matches!(status.code(), Code::InvalidArgument | Code::Unimplemented) {
                            return Outcome::unverified(reason);
                        }
                    }
                },
                Ok(None) => {}
                Err(status) => reason = status.message().to_owned(),
            }
            if Instant::now() >= deadline {
                return Outcome::unverified(reason);
            }
            tokio::time::sleep(VERIFIER_POLL).await;
        }
    }

    /// A named verifier that has the model loaded and a free slot. Never one of the account that gave the answer. One
    /// that runs the same build is preferred: it adds the least noise.
    async fn free_verifier(
        &self,
        verifiers: &[String],
        sample: &AnswerSample,
    ) -> Result<Option<Verifier>, Status> {
        let rows = sqlx::query(
            "SELECT worker_id, owner, quantization, max_concurrent FROM llm_worker_models
             WHERE worker_id = ANY($1) AND model_id = $2 AND state = 'loaded'
               AND updated_at > NOW() - ($3::int * INTERVAL '1 second')
               AND worker_id <> $4 AND LOWER(owner) <> LOWER($5)
             ORDER BY (quantization = $6) DESC, worker_id",
        )
        .bind(verifiers)
        .bind(&sample.model_id)
        .bind(MODEL_STATUS_FRESHNESS_SECONDS)
        .bind(&sample.worker_id)
        .bind(&sample.worker_owner)
        .bind(&sample.quantization)
        .fetch_all(&self.db_pool)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;
        for row in rows {
            let worker_id: String = row.get("worker_id");
            let Some(worker) = self
                .state
                .node_manager
                .get_worker(&worker_id)
                .await
                .map_err(|e| Status::internal(e.to_string()))?
            else {
                continue;
            };
            if self
                .state
                .node_manager
                .worker_address_policy()
                .check(&worker.ip)
                .is_err()
            {
                continue;
            }
            let slots = u32::try_from(row.get::<i32, _>("max_concurrent")).unwrap_or(1);
            if let Some(slot) = self
                .in_flight
                .try_begin(&worker_id, &sample.model_id, slots)
            {
                return Ok(Some(Verifier {
                    worker_id,
                    owner: row.get("owner"),
                    address: worker.ip,
                    quantization: row.get("quantization"),
                    _slot: slot,
                }));
            }
        }
        Ok(None)
    }

    async fn ask_verifier(
        &self,
        verifier: &Verifier,
        sample: &AnswerSample,
    ) -> Result<WorkerLlmScoreResponse, Status> {
        let check_id = format!("check-{}", uuid::Uuid::new_v4());
        let token = self.sign_for_worker(
            &verifier.owner,
            &verifier.worker_id,
            llm_score_task_id(&check_id),
            WORKER_TOKEN_TTL_SECONDS,
        )?;
        let call = WorkerLlmScoreRequest {
            token,
            check_id,
            model_id: sample.model_id.clone(),
            messages: sample.messages.clone(),
            prompt: sample.prompt.clone(),
            answer: sample.answer.clone(),
            max_tokens: SCORED_TOKENS,
            offset: rand::random(),
        };
        let channel = connect_worker(&verifier.address).await?;
        tokio::time::timeout(
            WORKER_INFER_TIMEOUT,
            WorkerLlmServiceClient::new(channel).score(call),
        )
        .await
        .map_err(|_| Status::deadline_exceeded("it took too long"))?
        .map(Response::into_inner)
    }
}

fn judge(reply: &WorkerLlmScoreResponse, sampling: Sampling) -> Result<AnswerScore, String> {
    let steps: Vec<Step> = reply
        .tokens
        .iter()
        .map(|step| Step {
            token: step.token,
            top: step.top.iter().map(|t| (t.token, t.logprob)).collect(),
        })
        .collect();
    score(&steps, sampling).ok_or_else(|| "the answer is too short to judge".to_owned())
}

async fn record(
    pool: &PgPool,
    sample: &AnswerSample,
    outcome: &Outcome,
) -> Result<(), sqlx::Error> {
    let (verdict, reason, gap, scored) = match &outcome.result {
        Ok(score) => (
            if score.suspicious() {
                "suspicious"
            } else {
                "consistent"
            },
            "",
            score.mean_excess_gap,
            score.scored_tokens,
        ),
        Err(reason) => ("unverified", reason.as_str(), 0.0, 0),
    };
    if verdict == "suspicious" {
        tracing::warn!(
            worker_id = %sample.worker_id, model_id = %sample.model_id, gap,
            "an answer does not look like the advertised model's"
        );
    }
    let int = |value: u32| i32::try_from(value).unwrap_or(i32::MAX);
    sqlx::query(
        "INSERT INTO llm_answer_checks
            (request_id, model_id, worker_id, quantization, verifier, verifier_quantization, verdict, reason,
             mean_excess_gap, scored_tokens, answer_tokens, claimed_tokens)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
         ON CONFLICT (request_id) DO NOTHING",
    )
    .bind(&sample.request_id)
    .bind(&sample.model_id)
    .bind(&sample.worker_id)
    .bind(&sample.quantization)
    .bind(&outcome.verifier)
    .bind(&outcome.verifier_quantization)
    .bind(verdict)
    .bind(reason)
    .bind(gap)
    .bind(i32::try_from(scored).unwrap_or(i32::MAX))
    .bind(int(outcome.answer_tokens))
    .bind(int(sample.claimed_tokens))
    .execute(pool)
    .await?;
    Ok(())
}

/// The newest checks, and the averages of each Worker, highest first.
pub(crate) async fn list(
    pool: &PgPool,
    limit: u32,
) -> Result<(Vec<AnswerCheckEntry>, Vec<AnswerCheckWorker>), sqlx::Error> {
    let small = |value: i32| u32::try_from(value).unwrap_or(0);
    let large = |value: i64| u64::try_from(value).unwrap_or(0);
    let checks = sqlx::query(
        "SELECT *, EXTRACT(EPOCH FROM checked_at)::bigint AS at FROM llm_answer_checks
         ORDER BY checked_at DESC, request_id LIMIT $1",
    )
    .bind(i64::from(limit.clamp(1, 500)))
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|row| AnswerCheckEntry {
        request_id: row.get("request_id"),
        model_id: row.get("model_id"),
        worker_id: row.get("worker_id"),
        verdict: row.get("verdict"),
        reason: row.get("reason"),
        mean_excess_gap: row.get("mean_excess_gap"),
        scored_tokens: small(row.get("scored_tokens")),
        answer_tokens: small(row.get("answer_tokens")),
        claimed_tokens: small(row.get("claimed_tokens")),
        verifier: row.get("verifier"),
        checked_at_unix: row.get("at"),
    })
    .collect();
    let workers = sqlx::query(
        "SELECT worker_id, model_id, quantization, verifier_quantization, COUNT(*) AS answers,
                COUNT(*) FILTER (WHERE verdict = 'suspicious') AS suspicious,
                SUM(mean_excess_gap * scored_tokens) / SUM(scored_tokens) AS gap,
                SUM(answer_tokens)::bigint AS answer_tokens, SUM(claimed_tokens)::bigint AS claimed_tokens
         FROM llm_answer_checks
         WHERE scored_tokens > 0 AND checked_at > NOW() - ($1::int * INTERVAL '1 day')
         GROUP BY worker_id, model_id, quantization, verifier_quantization
         ORDER BY gap DESC, worker_id LIMIT 500",
    )
    .bind(SUMMARY_DAYS)
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|row| {
        let quantization: String = row.get("quantization");
        let verifier_quantization: String = row.get("verifier_quantization");
        let answers = u32::try_from(row.get::<i64, _>("answers")).unwrap_or(u32::MAX);
        let gap: f64 = row.get("gap");
        AnswerCheckWorker {
            worker_id: row.get("worker_id"),
            model_id: row.get("model_id"),
            likely_cheaper_build: quantization == verifier_quantization
                && likely_cheaper_build(answers, gap),
            quantization,
            verifier_quantization,
            answers,
            suspicious: u32::try_from(row.get::<i64, _>("suspicious")).unwrap_or(u32::MAX),
            mean_excess_gap: gap,
            answer_tokens: large(row.get("answer_tokens")),
            claimed_tokens: large(row.get("claimed_tokens")),
        }
    })
    .collect();
    Ok((checks, workers))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hivemind_proto::{LlmScoredToken, LlmTokenLogprob};

    #[test]
    fn checks_are_off_by_default_and_a_half_set_configuration_is_an_error() {
        assert_eq!(AnswerCheckSettings::parse("", "v").unwrap(), None);
        assert_eq!(AnswerCheckSettings::parse("0", "").unwrap(), None);
        assert!(AnswerCheckSettings::parse("500", " , ").is_err());
        assert!(AnswerCheckSettings::parse("10001", "v").is_err());
        let on = AnswerCheckSettings::parse("500", "v1, v2")
            .unwrap()
            .unwrap();
        assert_eq!((on.rate_bps, on.verifiers.len()), (500, 2));
    }

    #[test]
    fn a_full_queue_drops_the_sample_instead_of_waiting() {
        let (queue, mut waiting) = mpsc::channel(1);
        let checks = AnswerChecks {
            rate_bps: 10_000,
            queue,
        };
        assert!(checks.draws());
        checks.submit(sample("too-long", &"x".repeat(MAX_SAMPLE_BYTES + 1)));
        checks.submit(sample("first", "a"));
        checks.submit(sample("second", "a"));
        assert_eq!(waiting.try_recv().unwrap().request_id, "first");
        assert!(waiting.try_recv().is_err());
    }

    fn sample(request_id: &str, answer: &str) -> AnswerSample {
        AnswerSample {
            request_id: request_id.into(),
            model_id: "m".into(),
            worker_id: "w".into(),
            worker_owner: "bob".into(),
            quantization: "Q8_0".into(),
            messages: Vec::new(),
            prompt: "secret question".into(),
            answer: answer.into(),
            sampling: Sampling {
                temperature: 0.0,
                top_p: 0.0,
            },
            claimed_tokens: 20,
        }
    }

    fn reply(token: i32, count: usize) -> WorkerLlmScoreResponse {
        let top = vec![
            LlmTokenLogprob {
                token: 1,
                logprob: -0.1,
            },
            LlmTokenLogprob {
                token: 2,
                logprob: -2.1,
            },
        ];
        WorkerLlmScoreResponse {
            answer_tokens: count as u32,
            tokens: vec![LlmScoredToken { token, top }; count],
        }
    }

    #[tokio::test]
    async fn verdicts_are_recorded_and_averaged_per_worker() {
        // Without a database this returns early, as the other database tests in this crate do.
        let config = hivemind_config::HivemindConfig::for_test();
        let Ok(fixture) =
            hivemind_database::postgres::create_isolated_test_pool_with_config(&config, "answers")
                .await
        else {
            assert!(std::env::var("HIVEMIND_REQUIRE_TEST_DATABASE").is_err());
            return;
        };
        let pool = fixture.pool.clone();
        hivemind_database::postgres::run_migrations(&pool)
            .await
            .unwrap();
        for (id, reply) in [
            ("honest", reply(1, 10)),
            ("cheap", reply(2, 30)),
            ("short", reply(1, 3)),
        ] {
            let sample = sample(id, "secret answer");
            let outcome = Outcome {
                verifier: "v".into(),
                verifier_quantization: "Q8_0".into(),
                answer_tokens: reply.answer_tokens,
                result: judge(&reply, sample.sampling),
            };
            record(&pool, &sample, &outcome).await.unwrap();
        }
        let (checks, workers) = list(&pool, 10).await.unwrap();
        let verdict = |id: &str| {
            checks
                .iter()
                .find(|check| check.request_id == id)
                .map(|check| check.verdict.clone())
                .unwrap()
        };
        assert_eq!(verdict("honest"), "consistent");
        assert_eq!(verdict("cheap"), "suspicious");
        assert_eq!(verdict("short"), "unverified");
        assert_eq!(workers.len(), 1);
        assert_eq!((workers[0].answers, workers[0].suspicious), (2, 1));
        assert!((workers[0].mean_excess_gap - 1.5).abs() < 1e-3);
        assert_eq!(
            (workers[0].answer_tokens, workers[0].claimed_tokens),
            (40, 40)
        );
        // Neither the prompt nor the answer is stored.
        let stored: String =
            sqlx::query_scalar("SELECT string_agg(c::text, ' ') FROM llm_answer_checks c")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(!stored.contains("secret"));

        pool.close().await;
        fixture.cleanup().await.ok();
    }
}
