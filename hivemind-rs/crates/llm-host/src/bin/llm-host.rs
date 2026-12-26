//! Operator tool for the Worker-side LLM host.
//!
//! `llm-host publish-catalog` checks a signed catalog locally, logs in to Nodepool,
//! and publishes it. The password is read from `LLM_HOST_PASSWORD`, never from the
//! command line, so it does not end up in shell history.

use anyhow::{bail, Context, Result};
use hivemind_model_catalog::{parse_public_key_hex, Catalog};
use hivemind_proto::llm_inference_service_client::LlmInferenceServiceClient;
use hivemind_proto::user_service_client::UserServiceClient;
use hivemind_proto::{LlmChatMessage, LlmInferRequest, LoginRequest, PublishModelCatalogRequest};
use std::collections::HashMap;
use std::path::PathBuf;

const USAGE: &str = "usage:
  llm-host publish-catalog --nodepool <host:port> --username <name> \
--catalog <catalog.json> --signature <catalog.sig> --public-key <catalog.public>
  llm-host chat --nodepool <host:port> --username <name> --model <model-id> --message <text>
  (set LLM_HOST_PASSWORD to the account password)";

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("publish-catalog") => publish_catalog(&parse_flags(&args[1..])?).await,
        Some("chat") => chat(&parse_flags(&args[1..])?).await,
        _ => bail!("{USAGE}"),
    }
}

fn parse_flags(args: &[String]) -> Result<HashMap<String, String>> {
    let mut flags = HashMap::new();
    let mut iter = args.iter();
    while let Some(name) = iter.next() {
        let key = name
            .strip_prefix("--")
            .with_context(|| format!("expected a --flag, got `{name}`"))?;
        let value = iter
            .next()
            .with_context(|| format!("--{key} needs a value"))?;
        flags.insert(key.to_owned(), value.clone());
    }
    Ok(flags)
}

fn required<'a>(flags: &'a HashMap<String, String>, name: &str) -> Result<&'a str> {
    flags
        .get(name)
        .map(String::as_str)
        .with_context(|| format!("--{name} is required\n{USAGE}"))
}

/// Sends one chat message straight to Nodepool, without the Master, and prints the answer
/// or the refusal. Useful when the Master cannot start.
async fn chat(flags: &HashMap<String, String>) -> Result<()> {
    let nodepool = required(flags, "nodepool")?;
    let username = required(flags, "username")?;
    let model = required(flags, "model")?;
    let message = required(flags, "message")?;
    let password = std::env::var("LLM_HOST_PASSWORD")
        .context("LLM_HOST_PASSWORD must hold the account password")?;

    let channel = tonic::transport::Endpoint::from_shared(format!("http://{nodepool}"))?
        .connect()
        .await
        .with_context(|| format!("could not connect to Nodepool at {nodepool}"))?;
    let login = UserServiceClient::new(channel.clone())
        .login(LoginRequest {
            username: username.to_owned(),
            password,
        })
        .await?
        .into_inner();
    if !login.success {
        bail!("login failed: {}", login.status_message);
    }

    let reply = LlmInferenceServiceClient::new(channel)
        .llm_infer(LlmInferRequest {
            token: login.token,
            model_id: model.to_owned(),
            messages: vec![LlmChatMessage {
                role: "user".to_owned(),
                content: message.to_owned(),
            }],
            max_tokens: 16,
            temperature: 0.0,
            ..Default::default()
        })
        .await;
    match reply {
        Ok(response) => println!("{}", response.into_inner().content),
        Err(status) => println!("refused: {:?} {}", status.code(), status.message()),
    }
    Ok(())
}

async fn publish_catalog(flags: &HashMap<String, String>) -> Result<()> {
    let nodepool = required(flags, "nodepool")?;
    let username = required(flags, "username")?;
    let catalog_path = PathBuf::from(required(flags, "catalog")?);
    let signature_path = PathBuf::from(required(flags, "signature")?);
    let public_key_path = PathBuf::from(required(flags, "public-key")?);
    let password = std::env::var("LLM_HOST_PASSWORD")
        .context("LLM_HOST_PASSWORD must hold the account password")?;

    let catalog_bytes = std::fs::read(&catalog_path)
        .with_context(|| format!("could not read {}", catalog_path.display()))?;
    let signature = std::fs::read_to_string(&signature_path)
        .with_context(|| format!("could not read {}", signature_path.display()))?
        .trim()
        .to_owned();
    let public_key_hex = std::fs::read_to_string(&public_key_path)
        .with_context(|| format!("could not read {}", public_key_path.display()))?;
    let public_key = parse_public_key_hex(public_key_hex.trim())?;
    // Check the signature here first, so a bad file never reaches Nodepool.
    let catalog = Catalog::verify_and_parse(&catalog_bytes, &signature, &public_key)?;

    let channel = tonic::transport::Endpoint::from_shared(format!("http://{nodepool}"))?
        .connect()
        .await
        .with_context(|| format!("could not connect to Nodepool at {nodepool}"))?;
    let login = UserServiceClient::new(channel.clone())
        .login(LoginRequest {
            username: username.to_owned(),
            password,
        })
        .await?
        .into_inner();
    if !login.success {
        bail!("login failed: {}", login.status_message);
    }

    let response = LlmInferenceServiceClient::new(channel)
        .publish_model_catalog(PublishModelCatalogRequest {
            token: login.token,
            catalog_json: catalog_bytes,
            signature_hex: signature,
        })
        .await?
        .into_inner();
    if !response.success {
        bail!("Nodepool refused the catalog: {}", response.status_message);
    }
    println!(
        "published catalog generation {} with {} model(s): {}",
        response.generation,
        response.model_count,
        catalog
            .models
            .iter()
            .map(|model| model.model_id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(())
}
