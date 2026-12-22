//! `hivemind output`: the owner's side of sealed output storage. The key file
//! holds the only secret that opens the outputs, and it never leaves this
//! machine; submissions send the public key.

use std::{path::Path, time::Duration};

use anyhow::{anyhow, bail, ensure, Context, Result};
use hivemind_output_storage::{erasure, seal, DATA_SHARDS, TOTAL_SHARDS};
use sha2::{Digest, Sha256};

use super::{default_api_base, login, normalize_api_base};

const USAGE: &str = "Usage: hivemind output keygen <key-file>\n       hivemind output fetch <task-id> <name> --key <key-file> --out <file> --username <user> --password <pass> [--api <url>]";
const WAIT_FOR_SHARDS: Duration = Duration::from_secs(180);
const RETRY_EVERY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputCommand {
    Keygen {
        path: String,
    },
    Fetch {
        task_id: String,
        name: String,
        key: String,
        out: String,
        api_base: String,
        username: String,
        password: String,
    },
}

pub fn parse_output_args(args: &[String]) -> Result<OutputCommand> {
    match args.get(2).map(String::as_str) {
        Some("keygen") if args.len() == 4 => Ok(OutputCommand::Keygen {
            path: args[3].clone(),
        }),
        Some("fetch") if args.len() >= 5 => {
            let (task_id, name) = (args[3].clone(), args[4].clone());
            ensure!(super::is_safe_task_id(&task_id), "invalid task id");
            ensure!(is_output_name(&name), "invalid output name");
            let (mut key, mut out, mut username, mut password) = (None, None, None, None);
            let mut api_base = default_api_base();
            for pair in args[5..].chunks(2) {
                let [flag, value] = pair else {
                    bail!("missing value for {}", pair[0]);
                };
                match flag.as_str() {
                    "--key" => key = Some(value.clone()),
                    "--out" => out = Some(value.clone()),
                    "--username" => username = Some(value.clone()),
                    "--password" => password = Some(value.clone()),
                    "--api" => api_base = normalize_api_base(value),
                    other => bail!("unknown output flag {other}"),
                }
            }
            Ok(OutputCommand::Fetch {
                task_id,
                name,
                key: key.context("--key is required")?,
                out: out.context("--out is required")?,
                api_base,
                username: username.context("--username is required")?,
                password: password.context("--password is required")?,
            })
        }
        _ => Err(anyhow!(USAGE)),
    }
}

/// Creates a new file readable only by its owner. An existing file is never
/// overwritten, so a key cannot be lost by mistake.
fn create_private(path: &str, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(path)
        .with_context(|| format!("cannot create {path}"))?
        .write_all(bytes)?;
    Ok(())
}

pub fn read_owner_key(path: &str) -> Result<[u8; 32]> {
    let text = std::fs::read_to_string(Path::new(path))
        .with_context(|| format!("cannot read key file {path}"))?;
    let bytes = hex::decode(text.trim()).context("the key file is not hex")?;
    bytes
        .try_into()
        .map_err(|_| anyhow!("the key file must hold 32 bytes"))
}

/// The public key and a fresh salt to send with a submission.
pub fn submission_fields(key_file: &str) -> Result<(String, String)> {
    let public = seal::public_key(&read_owner_key(key_file)?);
    Ok((hex::encode(public), hex::encode(rand::random::<[u8; 32]>())))
}

#[derive(serde::Deserialize)]
struct FetchReply {
    success: bool,
    #[serde(default)]
    message: String,
    #[serde(default)]
    sealed_sha256: String,
    #[serde(default)]
    sealed_size: usize,
    #[serde(default)]
    available_shards: Vec<u8>,
    #[serde(default)]
    data_hex: String,
}

async fn get(client: &reqwest::Client, url: &str, token: &str) -> Result<FetchReply> {
    let response = client.get(url).bearer_auth(token).send().await?;
    let status = response.status();
    let reply: FetchReply = response
        .json()
        .await
        .with_context(|| format!("unreadable reply ({status})"))?;
    ensure!(reply.success, "{status}: {}", reply.message);
    Ok(reply)
}

/// Waits for enough shards, rebuilds the sealed bytes and decrypts them here.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_output(
    client: &reqwest::Client,
    api_base: &str,
    token: &str,
    task_id: &str,
    name: &str,
    owner_key: &[u8; 32],
    wait: Duration,
    retry: Duration,
) -> Result<Vec<u8>> {
    let url = format!("{api_base}/api/tasks/{task_id}/outputs/{name}");
    let deadline = std::time::Instant::now() + wait;
    let ready = loop {
        let reply = match get(client, &url, token).await {
            Ok(reply) => reply,
            // A task that has just finished is placed within seconds. Other
            // refusals (balance, Workers, expiry) are reported at once.
            Err(error)
                if error.to_string().contains("placement is pending")
                    && std::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(retry).await;
                continue;
            }
            Err(error) => return Err(error),
        };
        if reply.available_shards.len() >= DATA_SHARDS {
            break reply;
        }
        ensure!(
            std::time::Instant::now() < deadline,
            "only {} of {DATA_SHARDS} shards arrived; the storing Workers may be offline",
            reply.available_shards.len()
        );
        tokio::time::sleep(retry).await;
    };
    let mut shards = Vec::new();
    for index in ready.available_shards.iter().take(DATA_SHARDS) {
        let reply = get(client, &format!("{url}?shard={index}"), token).await?;
        shards.push(erasure::Shard {
            index: *index,
            bytes: hex::decode(reply.data_hex).context("shard is not hex")?,
        });
    }
    let sealed = erasure::decode(&shards, DATA_SHARDS, TOTAL_SHARDS, ready.sealed_size)?;
    ensure!(
        format!("sha256:{}", hex::encode(Sha256::digest(&sealed))) == ready.sealed_sha256,
        "the rebuilt output does not match its certified digest"
    );
    seal::open(owner_key, task_id, name, &sealed)
}

/// Parses `name=task-id/output`.
pub fn parse_from_output(spec: &str) -> Result<(String, String, String)> {
    let (alias, source) = spec
        .split_once('=')
        .context("--from-output requires name=task-id/output")?;
    let (task_id, name) = source
        .split_once('/')
        .context("--from-output requires name=task-id/output")?;
    ensure!(
        !alias.is_empty() && super::is_safe_task_id(task_id) && is_output_name(name),
        "invalid --from-output value"
    );
    Ok((alias.to_owned(), task_id.to_owned(), name.to_owned()))
}

/// Fetches and decrypts, on this machine, the earlier outputs a submission uses.
/// They are then uploaded like any other input, so Nodepool and the executing
/// Workers see their content.
pub async fn fetch_earlier(
    client: &reqwest::Client,
    submit: &super::SubmitCommand,
    token: &str,
) -> Result<Vec<(String, Vec<u8>)>> {
    if submit.from_outputs.is_empty() {
        return Ok(Vec::new());
    }
    let key_file = submit
        .output_key
        .as_ref()
        .context("--from-output needs --output-key")?;
    let key = read_owner_key(key_file)?;
    let mut artifacts = Vec::new();
    for (alias, task_id, name) in &submit.from_outputs {
        let bytes = fetch_output(
            client,
            &submit.api_base,
            token,
            task_id,
            name,
            &key,
            WAIT_FOR_SHARDS,
            RETRY_EVERY,
        )
        .await
        .with_context(|| format!("cannot use output {name} of task {task_id}"))?;
        artifacts.push((alias.clone(), bytes));
    }
    Ok(artifacts)
}

fn is_output_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

pub async fn run_output(command: OutputCommand) -> Result<()> {
    match command {
        OutputCommand::Keygen { path } => {
            let secret = rand::random::<[u8; 32]>();
            create_private(&path, hex::encode(secret).as_bytes())?;
            println!("Wrote {path}. Keep it safe: without it the outputs cannot be opened.");
        }
        OutputCommand::Fetch {
            task_id,
            name,
            key,
            out,
            api_base,
            username,
            password,
        } => {
            let owner_key = read_owner_key(&key)?;
            let client = reqwest::Client::new();
            let token = login(&client, &api_base, &username, &password).await?;
            let bytes = fetch_output(
                &client,
                &api_base,
                &token,
                &task_id,
                &name,
                &owner_key,
                WAIT_FOR_SHARDS,
                RETRY_EVERY,
            )
            .await?;
            create_private(&out, &bytes)?;
            println!("Wrote {} bytes to {out}", bytes.len());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parsing_requires_the_key_and_refuses_unsafe_names() {
        let base = [
            "hivemind",
            "output",
            "fetch",
            "t1",
            "weights",
            "--key",
            "k",
            "--out",
            "o",
            "--username",
            "u",
            "--password",
            "p",
        ];
        assert!(parse_output_args(&args(&base)).is_ok());
        assert!(parse_output_args(&args(&base[..5])).is_err());
        let mut bad = base;
        bad[4] = "../x";
        assert!(parse_output_args(&args(&bad)).is_err());
        assert!(parse_output_args(&args(&["hivemind", "output"])).is_err());
    }

    #[test]
    fn from_output_names_an_alias_a_task_and_an_output() {
        assert_eq!(
            parse_from_output("w=task-1/weights").unwrap(),
            ("w".into(), "task-1".into(), "weights".into())
        );
        for bad in ["weights", "w=task", "=t/o", "w=../x/o", "w=t/Bad Name"] {
            assert!(parse_from_output(bad).is_err(), "{bad}");
        }
        let submit = |extra: &[&str]| {
            let mut all = vec!["hivemind", "submit", "job.hc", "--from-output", "w=t/o"];
            all.extend_from_slice(extra);
            crate::cli::parse_cli_args(&args(&all))
        };
        assert!(submit(&["--output-key", "k"]).is_ok());
        assert!(submit(&[]).is_err());
        assert!(submit(&["--output-key", "k", "--max-cpt", "auto"]).is_err());
    }

    #[test]
    fn a_key_file_is_private_never_overwritten_and_usable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owner.key");
        let path = path.to_str().unwrap();
        create_private(path, hex::encode([7u8; 32]).as_bytes()).unwrap();
        assert!(create_private(path, b"other").is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let (public, salt) = submission_fields(path).unwrap();
        assert_eq!(public, hex::encode(seal::public_key(&[7; 32])));
        assert_eq!(salt.len(), 64);
        assert_ne!(salt, submission_fields(path).unwrap().1);
    }
}

#[cfg(test)]
mod fetch_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A stand-in Master that serves three of the five shards, as two storing
    /// Workers being offline would.
    async fn master(sealed: Vec<u8>, corrupt: bool) -> String {
        let shards = erasure::encode(&sealed, DATA_SHARDS, TOTAL_SHARDS).unwrap();
        let digest = format!("sha256:{}", hex::encode(Sha256::digest(&sealed)));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0u8; 4096];
                let read = stream.read(&mut request).await.unwrap();
                let line = String::from_utf8_lossy(&request[..read]).into_owned();
                let data = line
                    .split_once("?shard=")
                    .and_then(|(_, rest)| rest.split_whitespace().next())
                    .and_then(|index| index.parse::<usize>().ok())
                    .map(|index| {
                        let mut bytes = shards[index].bytes.clone();
                        if corrupt {
                            bytes[0] ^= 1;
                        }
                        hex::encode(bytes)
                    })
                    .unwrap_or_default();
                let body = serde_json::json!({
                    "success": true,
                    "sealed_sha256": digest,
                    "sealed_size": sealed.len(),
                    "available_shards": [1, 3, 4],
                    "data_hex": data,
                })
                .to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn the_owner_rebuilds_and_decrypts_and_damage_is_refused() {
        let owner = [3u8; 32];
        let plain: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let sealed =
            seal::seal(&seal::public_key(&owner), &[1; 32], "t1", "weights", &plain).unwrap();
        let client = reqwest::Client::new();
        let wait = Duration::from_secs(5);
        let fetch = |base: String, key: [u8; 32]| {
            let client = client.clone();
            async move { fetch_output(&client, &base, "token", "t1", "weights", &key, wait, wait).await }
        };
        let good = master(sealed.clone(), false).await;
        assert_eq!(fetch(good.clone(), owner).await.unwrap(), plain);
        assert!(
            fetch(good, [4; 32]).await.is_err(),
            "another key opens nothing"
        );
        assert!(fetch(master(sealed, true).await, owner).await.is_err());
    }
}
