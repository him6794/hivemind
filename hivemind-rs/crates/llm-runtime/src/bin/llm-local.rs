//! Development CLI for the local model path: keys, catalog signing, metainfo,
//! private-swarm seed and fetch, backend packaging, and one completion through a backend module.
//!
//! Nothing here is a production control plane. `run` refuses to load a model unless the operator passes
//! `--isolation unsafe-dev-host`, and `required` is the default. That default fails until a sandbox backend exists.

use std::collections::HashMap;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use hivemind_llm_backend_abi::{
    BackendModule, GenerateOutcome, GenerateRequest, LoadRequest, ModuleMemoryBudget,
};
use hivemind_llm_runtime::memory::{plan_context, usable_for_model};
use hivemind_llm_runtime::{file_type_label, generate_manifest, read_summary, sha256_file};
use hivemind_model_catalog::{
    parse_public_key_hex, parse_secret_key_hex, sha256_hex, sign_catalog, BlockQuota, Catalog,
    ModelEntry, TOKENS_PER_BLOCK,
};
use hivemind_model_swarm::{
    download, DownloadOptions, Metainfo, SeedServer, DEFAULT_MAX_CONNECTIONS,
};
use rand::RngCore;
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        bail!(USAGE);
    }
    let command = args.remove(0);
    let flags = parse_flags(&args)?;
    match command.as_str() {
        "keygen" => keygen(&flags),
        "runtime-manifest" => runtime_manifest(&flags),
        "make-metainfo" => make_metainfo(&flags),
        "package-backend" => package_backend(&flags),
        "sign-catalog" => sign_catalog_command(&flags),
        "verify-catalog" => verify_catalog_command(&flags),
        "seed" => seed(&flags).await,
        "fetch" => fetch(&flags).await,
        "run" => run(&flags).await,
        other => bail!("unknown command `{other}`\n{USAGE}"),
    }
}

const USAGE: &str = "usage:
  llm-local keygen --secret <file> --public <file>
  llm-local runtime-manifest --dir <dir> --out <file>
  llm-local package-backend --module <library> --engine-dir <dir> --out <zip> [--metainfo-dir <dir> [--piece-length <bytes>]]
  llm-local make-metainfo --file <file> --piece-length <bytes> --out <file>
  llm-local sign-catalog --catalog <file> --secret <file> --out <file>
  llm-local verify-catalog --catalog <file> --signature <file> --public <file>
  llm-local seed --catalog <file> --signature <file> --public <file> --model-id <id> --file <gguf> --metainfo <file> --listen <addr> [--seconds <n>] [--max-upload-mbps <n>]
  llm-local fetch --catalog <file> --signature <file> --public <file> --model-id <id> --metainfo <file> --peer <addr[,addr]> --out-dir <dir> [--max-download-mbps <n>]
  llm-local run --catalog <file> --signature <file> --public <file> --model-id <id> --models-dir <dir> --module <library> --engine <executable> --prompt <text> --max-tokens <n> [--device <id>] [--ram-budget-mb <n>] [--vram-budget-mb <n>] [--temperature <f>] [--seed <n>] [--threads <n>] [--slots <n>] [--context <n>] [--ram-mb <n>] [--isolation unsafe-dev-host]";

type Flags = HashMap<String, String>;

fn parse_flags(args: &[String]) -> Result<Flags> {
    let mut flags = Flags::new();
    let mut index = 0;
    while index < args.len() {
        let key = args[index]
            .strip_prefix("--")
            .ok_or_else(|| anyhow!("expected a --flag, found `{}`", args[index]))?;
        let value = args
            .get(index + 1)
            .ok_or_else(|| anyhow!("--{key} needs a value"))?;
        if flags.insert(key.to_owned(), value.clone()).is_some() {
            bail!("--{key} is given twice");
        }
        index += 2;
    }
    Ok(flags)
}

fn required<'a>(flags: &'a Flags, name: &str) -> Result<&'a str> {
    flags
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| anyhow!("missing --{name}"))
}

fn optional<'a>(flags: &'a Flags, name: &str, default: &'a str) -> &'a str {
    flags.get(name).map_or(default, String::as_str)
}

/// The most bytes per second a `--max-…-mbps` flag allows, or `None` when the flag is not given.
/// The range matches the Worker's resource settings.
fn bytes_per_sec_flag(flags: &Flags, name: &str) -> Result<Option<u64>> {
    let Some(value) = flags.get(name) else {
        return Ok(None);
    };
    let mbps: u64 = value
        .parse()
        .with_context(|| format!("--{name} must be a whole number of megabits per second"))?;
    if !(1..=100_000).contains(&mbps) {
        bail!("--{name} must be from 1 to 100000 megabits per second");
    }
    Ok(Some(mbps_to_bytes_per_sec(mbps)))
}

/// Megabits per second as bytes per second.
fn mbps_to_bytes_per_sec(mbps: u64) -> u64 {
    mbps * 1_000_000 / 8
}

fn random_peer_id() -> [u8; 20] {
    let mut peer_id = [0u8; 20];
    peer_id[..8].copy_from_slice(b"-HM0001-");
    rand::thread_rng().fill_bytes(&mut peer_id[8..]);
    peer_id
}

fn keygen(flags: &Flags) -> Result<()> {
    let mut seed = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut seed);
    let secret = hex::encode(seed);
    let public = hex::encode(parse_secret_key_hex(&secret)?.verifying_key().to_bytes());
    std::fs::write(required(flags, "secret")?, format!("{secret}\n"))?;
    std::fs::write(required(flags, "public")?, format!("{public}\n"))?;
    println!("{}", serde_json::json!({ "public_key": public }));
    Ok(())
}

fn runtime_manifest(flags: &Flags) -> Result<()> {
    let manifest = generate_manifest(Path::new(required(flags, "dir")?))?;
    let bytes = serde_json::to_vec_pretty(&manifest)?;
    std::fs::write(required(flags, "out")?, &bytes)?;
    println!(
        "{}",
        serde_json::json!({
            "manifest_sha256": sha256_hex(&bytes),
            "files": manifest.files.len(),
        })
    );
    Ok(())
}

fn make_metainfo(flags: &Flags) -> Result<()> {
    let piece_length: u32 = required(flags, "piece-length")?
        .parse()
        .context("--piece-length must be a number of bytes")?;
    let metainfo = Metainfo::from_file(Path::new(required(flags, "file")?), piece_length)?;
    let bytes = metainfo.to_bytes();
    std::fs::write(required(flags, "out")?, &bytes)?;
    println!(
        "{}",
        serde_json::json!({
            "name": metainfo.name(),
            "length": metainfo.length(),
            "piece_length": metainfo.piece_length(),
            "pieces": metainfo.piece_count(),
            "infohash": metainfo.infohash_hex(),
            "metainfo_sha256": sha256_hex(&bytes),
        })
    );
    Ok(())
}

fn sign_catalog_command(flags: &Flags) -> Result<()> {
    let bytes = std::fs::read(required(flags, "catalog")?)?;
    let catalog: Catalog = serde_json::from_slice(&bytes)?;
    catalog.validate()?;
    let secret = std::fs::read_to_string(required(flags, "secret")?)?;
    let signature = sign_catalog(&bytes, &parse_secret_key_hex(secret.trim())?);
    std::fs::write(required(flags, "out")?, format!("{signature}\n"))?;
    println!("{}", serde_json::json!({ "signed_bytes": bytes.len() }));
    Ok(())
}

fn verify_catalog_command(flags: &Flags) -> Result<()> {
    let catalog = load_catalog(flags)?;
    let models: Vec<&str> = catalog.models.iter().map(|m| m.model_id.as_str()).collect();
    println!(
        "{}",
        serde_json::json!({
            "verified": true,
            "generation": catalog.generation,
            "models": models,
        })
    );
    Ok(())
}

/// Loads the catalog only after its signature verifies under the pinned key.
fn load_catalog(flags: &Flags) -> Result<Catalog> {
    let bytes = std::fs::read(required(flags, "catalog")?)?;
    let signature = std::fs::read_to_string(required(flags, "signature")?)?;
    let public = std::fs::read_to_string(required(flags, "public")?)?;
    let key = parse_public_key_hex(public.trim())?;
    Ok(Catalog::verify_and_parse(&bytes, signature.trim(), &key)?)
}

/// Checks that the metainfo is the one the catalog names, before any peer is trusted.
fn check_metainfo(bytes: &[u8], model: &ModelEntry) -> Result<Metainfo> {
    if sha256_hex(bytes) != model.swarm.metainfo_sha256 {
        bail!("metainfo bytes do not match the catalog digest");
    }
    let metainfo = Metainfo::parse(bytes)?;
    if metainfo.infohash_hex() != model.swarm.infohash {
        bail!("metainfo infohash does not match the catalog");
    }
    if metainfo.piece_length() != model.swarm.piece_length {
        bail!("metainfo piece length does not match the catalog");
    }
    if metainfo.length() != model.gguf.size_bytes || metainfo.name() != model.gguf.file_name {
        bail!("metainfo file name or length does not match the catalog");
    }
    Ok(metainfo)
}

async fn seed(flags: &Flags) -> Result<()> {
    let catalog = load_catalog(flags)?;
    let model = catalog.model(required(flags, "model-id")?)?;
    let file = PathBuf::from(required(flags, "file")?);
    let metainfo_bytes = std::fs::read(required(flags, "metainfo")?)?;
    let metainfo = check_metainfo(&metainfo_bytes, model)?;
    // A seed serves content to others, so it checks the file against the catalog first.
    let (size, digest) = sha256_file(&file)?;
    if size != model.gguf.size_bytes || digest != model.gguf.sha256 {
        bail!("file does not match the catalog digest; refusing to seed it");
    }
    let listen: SocketAddr = required(flags, "listen")?
        .parse()
        .context("--listen must be host:port")?;
    let listener = TcpListener::bind(listen).await?;
    let seed = SeedServer::with_upload_limit(
        metainfo.clone(),
        file,
        random_peer_id(),
        DEFAULT_MAX_CONNECTIONS,
        bytes_per_sec_flag(flags, "max-upload-mbps")?,
    )?;
    println!(
        "{}",
        serde_json::json!({
            "seeding": model.model_id,
            "listen": listener.local_addr()?.to_string(),
            "infohash": metainfo.infohash_hex(),
        })
    );
    let serving = tokio::spawn(seed.clone().serve(listener));
    match flags.get("seconds") {
        Some(seconds) => {
            let seconds: u64 = seconds.parse().context("--seconds must be a number")?;
            tokio::time::sleep(Duration::from_secs(seconds)).await;
        }
        None => {
            tokio::signal::ctrl_c().await?;
        }
    }
    serving.abort();
    println!(
        "{}",
        serde_json::json!({ "uploaded_bytes": seed.uploaded_bytes() })
    );
    Ok(())
}

async fn fetch(flags: &Flags) -> Result<()> {
    let catalog = load_catalog(flags)?;
    let model = catalog.model(required(flags, "model-id")?)?;
    let metainfo_bytes = std::fs::read(required(flags, "metainfo")?)?;
    let metainfo = check_metainfo(&metainfo_bytes, model)?;
    let peers = required(flags, "peer")?
        .split(',')
        .map(|peer| peer.trim().parse::<SocketAddr>())
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("--peer must be host:port[,host:port]")?;
    let out_dir = PathBuf::from(required(flags, "out-dir")?);
    std::fs::create_dir_all(&out_dir)?;
    let destination = out_dir.join(&model.gguf.file_name);
    let started = Instant::now();
    let options = DownloadOptions {
        max_bytes_per_sec: bytes_per_sec_flag(flags, "max-download-mbps")?,
        ..DownloadOptions::default()
    };
    let report = download(&metainfo, &peers, &destination, options).await?;
    let seconds = started.elapsed().as_secs_f64();
    let (size, digest) = sha256_file(&destination)?;
    if size != model.gguf.size_bytes || digest != model.gguf.sha256 {
        std::fs::remove_file(&destination)?;
        bail!("downloaded file fails the catalog digest and was removed");
    }
    println!(
        "{}",
        serde_json::json!({
            "fetched": destination.display().to_string(),
            "bytes": report.bytes,
            "pieces": report.pieces,
            "resumed_pieces": report.resumed_pieces,
            "rejected_pieces": report.rejected_pieces,
            "peers_connected": report.peers_connected,
            "seconds": seconds,
            "mib_per_second": (report.bytes as f64 / 1_048_576.0) / seconds,
            "peer_errors": report.peer_errors,
        })
    );
    Ok(())
}

/// Loads one model through a backend module and runs one completion. The model file is checked against the
/// catalog and its own header before it is loaded, and the window is planned from `--ram-mb`.
async fn run(flags: &Flags) -> Result<()> {
    let catalog = load_catalog(flags)?;
    let model: ModelEntry = catalog.model(required(flags, "model-id")?)?.clone();

    let models_dir = PathBuf::from(required(flags, "models-dir")?);
    let model_path = models_dir.join(&model.gguf.file_name);
    let (size, digest) = sha256_file(&model_path).with_context(|| {
        format!(
            "model file {} is missing; fetch it first",
            model_path.display()
        )
    })?;
    if size != model.gguf.size_bytes || digest != model.gguf.sha256 {
        bail!("model file does not match the catalog digest");
    }
    let summary = read_summary(&model_path).context("the model header cannot be read")?;
    if let Some(label) = summary.file_type.and_then(file_type_label) {
        if label != model.quantization {
            bail!(
                "the file's header says {label}, but the catalog says {}",
                model.quantization
            );
        }
    }

    let isolation = match optional(flags, "isolation", "required") {
        "required" => bail!(
            "isolation `required` cannot run: no sandbox backend exists yet; pass --isolation unsafe-dev-host for development"
        ),
        "unsafe-dev-host" => {
            eprintln!("warning: running the model without isolation; development only");
            "unsafe-dev-host"
        }
        other => bail!("unknown --isolation `{other}`"),
    };
    let slots: u32 = optional(flags, "slots", "1")
        .parse()
        .context("--slots must be a number")?;
    let threads: u32 = optional(flags, "threads", "4")
        .parse()
        .context("--threads must be a number")?;
    let ram_mb: u64 = optional(flags, "ram-mb", "8192")
        .parse()
        .context("--ram-mb must be a number")?;
    let requested_context: u32 = optional(flags, "context", &model.context_length.to_string())
        .parse()
        .context("--context must be a number")?;
    let max_tokens: u32 = required(flags, "max-tokens")?
        .parse()
        .context("--max-tokens must be a number")?;
    let plan = plan_context(
        model.gguf.size_bytes,
        &summary,
        requested_context,
        model.context_length,
        slots,
        usable_for_model(ram_mb * 1024 * 1024, false),
        4096,
    )
    .context("the model does not fit the memory given with --ram-mb")?;
    if max_tokens > plan.max_output_tokens {
        bail!(
            "--max-tokens {max_tokens} is above this host's limit of {} for this model",
            plan.max_output_tokens
        );
    }

    // This development run has no account balance, so the debit always succeeds.
    let mut quota = BlockQuota::default();
    let admission = quota.admit(&model, max_tokens, |_| true)?;
    let input_blocks = admission.input_blocks();
    let output_blocks = admission.output_blocks();
    let charge_cpt = admission.charge_cpt();
    let reserved_input = admission.reserved_input_tokens();
    let reserved_output = admission.reserved_output_tokens();

    let module = BackendModule::open(Path::new(required(flags, "module")?))
        .map_err(|error| anyhow!("the backend module cannot be loaded: {error}"))?;
    let description = module
        .describe()
        .map_err(|error| anyhow!("the backend module does not describe itself: {error}"))?;
    let memory_budget = match (
        optional_mb(flags, "ram-budget-mb")?,
        optional_mb(flags, "vram-budget-mb")?,
    ) {
        (None, None) => None,
        (ram, vram) => Some(ModuleMemoryBudget {
            available_ram_bytes: ram.unwrap_or(0),
            available_vram_bytes: vram.unwrap_or(0),
        }),
    };
    let load = LoadRequest {
        model_path: model_path.to_string_lossy().into_owned(),
        engine_binary: required(flags, "engine")?.to_owned(),
        device_id: optional(flags, "device", "cpu").to_owned(),
        context_size: plan.context_per_slot,
        parallel_slots: slots,
        threads,
        gpu_layers: 0,
        isolation: isolation.to_owned(),
        startup_timeout_ms: 120_000,
        memory_budget,
    };
    let prompt = required(flags, "prompt")?.to_owned();
    let temperature: f32 = optional(flags, "temperature", "0")
        .parse()
        .context("--temperature must be a number")?;
    let seed: u32 = optional(flags, "seed", "1")
        .parse()
        .context("--seed must be a number")?;

    let started = Instant::now();
    // The module runs its engine on its own runtime, so it is called off the async thread.
    let (content, outcome, loaded_context, loaded_gpu_layers) =
        tokio::task::spawn_blocking(move || -> Result<(String, GenerateOutcome, u32, u32)> {
            let loaded = module
                .load(&load)
                .map_err(|error| anyhow!("the model does not load: {error}"))?;
            let request = GenerateRequest {
                handle: loaded.handle,
                prompt,
                max_new_tokens: max_tokens,
                temperature,
                top_p: None,
                stop: Vec::new(),
                seed,
            };
            let mut content = String::new();
            let outcome = module.generate(&request, &mut |piece: &str| {
                content.push_str(piece);
                true
            });
            module.unload(loaded.handle);
            let outcome = outcome.map_err(|error| anyhow!("generation failed: {error}"))?;
            Ok((content, outcome, loaded.context_size, loaded.gpu_layers))
        })
        .await
        .context("the model task stopped")??;
    quota.settle(admission, outcome.prompt_tokens, outcome.completion_tokens)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "model_id": model.model_id,
            "catalog_generation": catalog.generation,
            "backend_id": description.backend_id,
            "engine_version": description.engine_version,
            "quantization": model.quantization,
            "isolation": isolation,
            "context_per_slot": loaded_context,
            "gpu_layers": loaded_gpu_layers,
            "max_output_tokens": plan.max_output_tokens,
            "content": content,
            "stop_type": outcome.stop_type,
            "prompt_tokens": outcome.prompt_tokens,
            "completion_tokens": outcome.completion_tokens,
            "billing": {
                "block_tokens": TOKENS_PER_BLOCK,
                "input_blocks_charged": input_blocks,
                "output_blocks_charged": output_blocks,
                "charge_cpt": charge_cpt,
                "reserved_input_tokens": reserved_input,
                "reserved_output_tokens": reserved_output,
                "input_tokens_remaining": quota.input_available(),
                "output_tokens_remaining": quota.output_available(),
                "input_cpt_per_million_tokens": model.prices.input_cpt_per_million_tokens,
                "output_cpt_per_million_tokens": model.prices.output_cpt_per_million_tokens,
            },
            "wall_seconds_including_load": started.elapsed().as_secs_f64(),
        }))?
    );
    Ok(())
}

/// Builds a backend package: a zip of the module library, the engine files, and a manifest that lists them with
/// their sizes and SHA-256 digests. Prints the digests the catalog pins. The swarm pin comes from `make-metainfo`
/// on the zip.
fn package_backend(flags: &Flags) -> Result<()> {
    let module_path = PathBuf::from(required(flags, "module")?);
    let engine_dir = PathBuf::from(required(flags, "engine-dir")?);
    let out = PathBuf::from(required(flags, "out")?);
    let module_name = module_path
        .file_name()
        .ok_or_else(|| anyhow!("--module has no file name"))?
        .to_string_lossy()
        .into_owned();

    // The manifest is generated from the staged bytes, so it cannot drift from what the zip holds.
    // Unique per call, not per process: two packagings in one process must not share a staging directory.
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let staging =
        std::env::temp_dir().join(format!("llm-local-package-{}-{unique}", std::process::id()));
    if staging.exists() {
        std::fs::remove_dir_all(&staging)?;
    }
    std::fs::create_dir_all(&staging)?;
    std::fs::copy(&module_path, staging.join(&module_name)).context("copy the module library")?;
    // Symlinks are followed: a release ships `libllama.so.0` as a link to the versioned library, and the
    // installer refuses links, so each link name is packaged as its own copy of the bytes.
    for entry in std::fs::read_dir(&engine_dir).context("read --engine-dir")? {
        let entry = entry?;
        if std::fs::metadata(entry.path())
            .context("stat an engine file")?
            .is_file()
        {
            std::fs::copy(entry.path(), staging.join(entry.file_name()))
                .context("copy an engine file")?;
        }
    }
    let manifest = generate_manifest(&staging)?;
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;

    let mut writer = zip::ZipWriter::new(std::fs::File::create(&out).context("create --out")?);
    let options = zip::write::SimpleFileOptions::default();
    writer.start_file("manifest.json", options)?;
    writer.write_all(&manifest_bytes)?;
    for name in manifest.files.keys() {
        writer.start_file(name.as_str(), options)?;
        let mut file = std::fs::File::open(staging.join(name))?;
        std::io::copy(&mut file, &mut writer)?;
    }
    writer.finish()?;
    let _ = std::fs::remove_dir_all(&staging);

    let (size, digest) = sha256_file(&out)?;
    let mut summary = serde_json::json!({
        "package_file": out.display().to_string(),
        "size_bytes": size,
        "sha256": digest,
        "manifest_sha256": sha256_hex(&manifest_bytes),
        "module_library_file": module_name,
        "files": manifest.files.len(),
    });
    // The swarm pins must describe the zip as packaged. Writing the metainfo here keeps the catalog's
    // pins and the file a Worker offers from drifting apart, which happens when they are made separately.
    if let Some(dir) = flags.get("metainfo-dir") {
        let piece_length: u32 = match flags.get("piece-length") {
            Some(value) => value
                .parse()
                .context("--piece-length must be a number of bytes")?,
            None => DEFAULT_PIECE_LENGTH,
        };
        let metainfo = Metainfo::from_file(&out, piece_length)?;
        let bytes = metainfo.to_bytes();
        let dir = PathBuf::from(dir);
        std::fs::create_dir_all(&dir).context("create --metainfo-dir")?;
        std::fs::write(
            dir.join(format!("{}.metainfo", metainfo.infohash_hex())),
            &bytes,
        )?;
        summary["swarm"] = serde_json::json!({
            "infohash": metainfo.infohash_hex(),
            "metainfo_sha256": sha256_hex(&bytes),
            "piece_length": metainfo.piece_length(),
        });
    }
    println!("{summary}");
    Ok(())
}

/// The piece size the model files are published with, so package and model swarms use the same unit.
const DEFAULT_PIECE_LENGTH: u32 = 1 << 20;

/// A megabyte count flag, when it is given.
fn optional_mb(flags: &Flags, name: &str) -> Result<Option<u64>> {
    let Some(value) = flags.get(name) else {
        return Ok(None);
    };
    let mb: u64 = value
        .parse()
        .with_context(|| format!("--{name} must be a number of megabytes"))?;
    Ok(Some(mb.saturating_mul(1024 * 1024)))
}

#[cfg(all(test, unix))]
mod package_backend_tests {
    use super::*;

    #[test]
    fn a_symlinked_engine_library_is_packaged_as_its_own_copy() {
        let dir = std::env::temp_dir().join(format!("llm-local-pkg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = dir.join("engine");
        std::fs::create_dir_all(&engine).expect("engine dir");
        std::fs::write(dir.join("module.so"), b"module").expect("module");
        std::fs::write(engine.join("libllama.so.0.1"), b"real library").expect("library");
        std::os::unix::fs::symlink("libllama.so.0.1", engine.join("libllama.so.0")).expect("link");
        std::fs::write(engine.join("llama-server"), b"engine").expect("engine");
        let out = dir.join("pkg.zip");
        let flags: Flags = [
            ("module", dir.join("module.so").display().to_string()),
            ("engine-dir", engine.display().to_string()),
            ("out", out.display().to_string()),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();

        package_backend(&flags).expect("packages");

        let mut archive =
            zip::ZipArchive::new(std::fs::File::open(&out).expect("zip")).expect("archive");
        let mut link_copy = Vec::new();
        std::io::Read::read_to_end(
            &mut archive
                .by_name("libllama.so.0")
                .expect("the link name is in the package"),
            &mut link_copy,
        )
        .expect("read");
        assert_eq!(link_copy, b"real library");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn packaging_with_a_metainfo_dir_writes_the_file_the_catalog_pins() {
        let dir = std::env::temp_dir().join(format!("llm-local-meta-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = dir.join("engine");
        std::fs::create_dir_all(&engine).expect("engine dir");
        std::fs::write(dir.join("module.so"), b"module").expect("module");
        std::fs::write(engine.join("llama-server"), b"engine").expect("engine");
        let out = dir.join("pkg.zip");
        let meta_dir = dir.join("meta");
        let flags: Flags = [
            ("module", dir.join("module.so").display().to_string()),
            ("engine-dir", engine.display().to_string()),
            ("out", out.display().to_string()),
            ("metainfo-dir", meta_dir.display().to_string()),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();

        package_backend(&flags).expect("packages");

        let written: Vec<_> = std::fs::read_dir(&meta_dir)
            .expect("metainfo dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(written.len(), 1, "one metainfo file for the one package");
        assert!(written[0].ends_with(".metainfo"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod bandwidth_flag_tests {
    use super::*;

    fn flags(pairs: &[(&str, &str)]) -> Flags {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn a_megabit_limit_becomes_bytes_per_second() {
        assert_eq!(mbps_to_bytes_per_sec(8), 1_000_000);
        assert_eq!(mbps_to_bytes_per_sec(100), 12_500_000);
    }

    #[test]
    fn the_limit_flag_is_optional_and_checked() {
        assert_eq!(
            bytes_per_sec_flag(&flags(&[]), "max-upload-mbps").expect("optional"),
            None
        );
        assert_eq!(
            bytes_per_sec_flag(&flags(&[("max-upload-mbps", "8")]), "max-upload-mbps")
                .expect("a valid limit"),
            Some(1_000_000)
        );
        for invalid in ["0", "100001", "fast"] {
            assert!(
                bytes_per_sec_flag(&flags(&[("max-upload-mbps", invalid)]), "max-upload-mbps")
                    .is_err(),
                "{invalid} is not a limit"
            );
        }
    }
}
