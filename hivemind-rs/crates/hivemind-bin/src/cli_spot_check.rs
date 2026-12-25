//! `hivemind spot-check list|answers`: an administrator reads which sampled tasks were re-run and how it went, or how
//! sampled model answers scored.
//!
//! The session token is read from `HIVEMIND_ADMIN_TOKEN`, not from a flag, so it does not show in process lists.

use anyhow::{anyhow, bail, Context, Result};
use hivemind_proto::spot_check_service_client::SpotCheckServiceClient;
use hivemind_proto::{ListAnswerChecksRequest, ListSpotChecksRequest};

const USAGE: &str =
    "Usage: hivemind spot-check list|answers [--nodepool <url>] [--limit <n>], with HIVEMIND_ADMIN_TOKEN set";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotCheckCommand {
    /// Model answers instead of tasks.
    pub answers: bool,
    pub nodepool: String,
    pub limit: u32,
}

pub(super) fn parse_spot_check_args(args: &[String]) -> Result<SpotCheckCommand> {
    let answers = match args.get(2).map(String::as_str) {
        Some("list") => false,
        Some("answers") => true,
        _ => bail!(USAGE),
    };
    let mut command = SpotCheckCommand {
        answers,
        nodepool: "http://127.0.0.1:50051".to_owned(),
        limit: 20,
    };
    for pair in args[3..].chunks(2) {
        let [flag, value] = pair else { bail!(USAGE) };
        match flag.as_str() {
            "--nodepool" => command.nodepool = value.clone(),
            "--limit" => command.limit = value.parse().context("invalid --limit")?,
            _ => bail!(USAGE),
        }
    }
    Ok(command)
}

pub async fn run_spot_check(command: SpotCheckCommand) -> Result<()> {
    let token = std::env::var("HIVEMIND_ADMIN_TOKEN").map_err(|_| anyhow!(USAGE))?;
    let mut client = SpotCheckServiceClient::connect(command.nodepool.clone())
        .await
        .with_context(|| format!("could not reach Nodepool at {}", command.nodepool))?;
    if command.answers {
        let reply = client
            .list_answer_checks(ListAnswerChecksRequest {
                token,
                limit: command.limit,
            })
            .await?
            .into_inner();
        println!(
            "worker\tmodel\tbuild\tverifier build\tanswers\tsuspicious\tmean gap\ttokens\tclaimed\tnote"
        );
        for row in reply.workers {
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{:.3}\t{}\t{}\t{}",
                row.worker_id,
                row.model_id,
                row.quantization,
                row.verifier_quantization,
                row.answers,
                row.suspicious,
                row.mean_excess_gap,
                row.answer_tokens,
                row.claimed_tokens,
                if row.likely_cheaper_build {
                    "likely a cheaper build"
                } else {
                    ""
                }
            );
        }
        println!("\nrequest\tworker\tverdict\tgap\treason");
        for check in reply.checks {
            println!(
                "{}\t{}\t{}\t{:.3}\t{}",
                check.request_id,
                check.worker_id,
                check.verdict,
                check.mean_excess_gap,
                check.reason
            );
        }
        return Ok(());
    }
    let reply = client
        .list_spot_checks(ListSpotChecksRequest {
            token,
            limit: command.limit,
        })
        .await?
        .into_inner();
    for check in reply.checks {
        println!("{}\t{}\t{}", check.task_id, check.verdict, check.verifier);
    }
    Ok(())
}
