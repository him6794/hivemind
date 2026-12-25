//! `hivemind spot-check list`: an administrator reads which sampled tasks were re-run and how it went.
//!
//! The session token is read from `HIVEMIND_ADMIN_TOKEN`, not from a flag, so it does not show in process lists.

use anyhow::{anyhow, bail, Context, Result};
use hivemind_proto::spot_check_service_client::SpotCheckServiceClient;
use hivemind_proto::ListSpotChecksRequest;

const USAGE: &str =
    "Usage: hivemind spot-check list [--nodepool <url>] [--limit <n>], with HIVEMIND_ADMIN_TOKEN set";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotCheckCommand {
    pub nodepool: String,
    pub limit: u32,
}

pub(super) fn parse_spot_check_args(args: &[String]) -> Result<SpotCheckCommand> {
    if args.get(2).map(String::as_str) != Some("list") {
        bail!(USAGE);
    }
    let mut command = SpotCheckCommand {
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
