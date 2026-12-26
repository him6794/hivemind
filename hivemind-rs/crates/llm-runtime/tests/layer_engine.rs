//! Runs the real layer engine on a real model. Skipped unless these are set:
//!
//! - `HIVEMIND_LAYER_ENGINE`: the `layer-engine` binary, with the llama.cpp libraries beside it
//! - `HIVEMIND_LAYER_MODEL`: a GGUF model of a supported architecture
//!
//! It also runs in the platform sandbox where there is one.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hivemind_llm_runtime::{IsolationPolicy, LayerEngine, LayerEngineConfig};
use hivemind_petals::process::{ChatTurn, EngineError, Forwarded};
use hivemind_petals::shard::{GgufIndex, Part};

const TOKENS: u32 = 24;

fn cut(model: &Path, dir: &Path, name: &str, part: Part) -> PathBuf {
    let out = dir.join(name);
    let mut source = File::open(model).expect("model");
    let index = GgufIndex::read(&mut source).expect("index");
    let mut file = File::create(&out).expect("part");
    index
        .write_part(part, &mut source, &mut file)
        .expect("write part");
    out
}

/// Starts one engine per range, the first with the head, and returns the greedy answer.
async fn generate(
    binary: &Path,
    model: &Path,
    ranges: &[std::ops::Range<u32>],
    policy: &IsolationPolicy,
) -> Vec<i32> {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut engines = Vec::new();
    for (index, range) in ranges.iter().enumerate() {
        let layers = cut(
            model,
            dir.path(),
            &format!("{index}.gguf"),
            Part::Layers {
                start: range.start,
                end: range.end,
            },
        );
        let config = LayerEngineConfig {
            binary: binary.to_path_buf(),
            head: (index == 0).then(|| cut(model, dir.path(), "head.gguf", Part::Head)),
            layers: Some(layers),
            sequences: 2,
            context_size: 1024,
            threads: 4,
            gpu_layers: 0,
            memory_bytes: 1 << 30,
            startup_timeout: Duration::from_secs(120),
        };
        engines.push(LayerEngine::start(&config, policy).await.expect("start"));
    }
    assert!(engines.last().expect("engine").info().tail);

    let head = engines[0].client();
    let prompt = head
        .render(&[ChatTurn {
            role: "user".to_owned(),
            content: "Name three primary colours.".to_owned(),
        }])
        .await
        .expect("render");
    let mut tokens = head.tokenize(&prompt).await.expect("tokenize");
    for engine in &engines {
        engine.client().open(1, 0.0, 1.0, 0).await.expect("open");
    }
    let mut position = 0;
    let mut answer = Vec::new();
    while answer.len() < TOKENS as usize {
        let mut states = head.embed(&tokens).await.expect("embed");
        for engine in &engines {
            match engine
                .client()
                .forward(1, position, true, &states, engine.info().tail)
                .await
                .expect("forward")
            {
                Forwarded::Hidden(next) => states = next,
                Forwarded::Token(token) => answer.push(token),
                Forwarded::Accepted => panic!("a sample was asked for"),
            }
        }
        position += tokens.len() as u32;
        let last = *answer.last().expect("token");
        if head.piece(last).await.expect("piece").end_of_answer {
            break;
        }
        tokens = vec![last];
    }
    // A wrong request is refused, and the engine goes on.
    assert!(matches!(
        head.forward(0, 0, false, &[0; 16], false).await,
        Err(EngineError::Refused(_))
    ));
    engines[0].client().close(1).await.expect("close");
    answer
}

#[tokio::test(flavor = "multi_thread")]
async fn a_split_model_answers_like_the_whole_one_in_and_out_of_the_sandbox() {
    let (Some(binary), Some(model)) = (
        std::env::var_os("HIVEMIND_LAYER_ENGINE").map(PathBuf::from),
        std::env::var_os("HIVEMIND_LAYER_MODEL").map(PathBuf::from),
    ) else {
        eprintln!("skipped: HIVEMIND_LAYER_ENGINE and HIVEMIND_LAYER_MODEL are not set");
        return;
    };
    let layers = GgufIndex::read(&mut File::open(&model).expect("model"))
        .expect("index")
        .layers();
    let host = IsolationPolicy::UnsafeDevelopmentHost;
    let whole = generate(&binary, &model, std::slice::from_ref(&(0..layers)), &host).await;
    assert!(whole.len() > 3, "the model said something: {whole:?}");
    let split = [0..layers / 3, layers / 3..layers];
    assert_eq!(generate(&binary, &model, &split, &host).await, whole);

    let sandbox = IsolationPolicy::Required;
    if let Err(error) = sandbox.require_backend() {
        eprintln!("the sandbox was not tried: {error}");
        return;
    }
    assert_eq!(generate(&binary, &model, &split, &sandbox).await, whole);
}
