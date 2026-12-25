//! Runs a real llama.cpp server when the environment points at one.
//!
//! Set `HM_LLM_TEST_BINARY` to the llama-server executable and `HM_LLM_TEST_MODEL`
//! to a GGUF file. Without both variables the test skips, so CI stays offline.
//! The prompt-token count below is specific to SmolLM2-360M-Instruct (Q8_0).

use std::path::PathBuf;
use std::time::Duration;

use hivemind_llm_runtime::{
    ChatMessage, CompletionRequest, IsolationPolicy, LlamaServer, ServerConfig,
};

fn configured() -> Option<(PathBuf, PathBuf)> {
    let binary = std::env::var_os("HM_LLM_TEST_BINARY")?;
    let model = std::env::var_os("HM_LLM_TEST_MODEL")?;
    Some((PathBuf::from(binary), PathBuf::from(model)))
}

#[tokio::test]
async fn a_real_server_gives_stable_greedy_output_and_exact_counts() {
    let Some((binary, model)) = configured() else {
        eprintln!("skipped: set HM_LLM_TEST_BINARY and HM_LLM_TEST_MODEL to run this test");
        return;
    };
    let mut config = ServerConfig::new(binary, model, 512, 2);
    config.startup_timeout = Duration::from_secs(120);
    config.request_timeout = Duration::from_secs(120);
    let policy = IsolationPolicy::UnsafeDevelopmentHost;
    let host = greedy_twice(&config, policy).await;
    if let Err(error) = IsolationPolicy::Required.require_backend() {
        eprintln!("the sandbox was not tried: {error}");
        return;
    }
    let before = engines();
    let sandboxed = greedy_twice(&config, IsolationPolicy::Required).await;
    assert_eq!(engines(), before, "no engine outlives its server");
    assert_eq!(sandboxed, host, "the sandbox changes nothing");
}

/// Engines that run in a sandbox on this computer.
fn engines() -> usize {
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return 0;
    };
    processes
        .flatten()
        .filter_map(|process| std::fs::read(process.path().join("cmdline")).ok())
        .filter(|command| command.starts_with(b"/opt/hivemind/runtime/"))
        .count()
}

async fn greedy_twice(config: &ServerConfig, policy: IsolationPolicy) -> String {
    let server = LlamaServer::start(config, policy)
        .await
        .expect("server starts after the key check passes");
    let request = CompletionRequest {
        prompt: "The capital of France is".to_owned(),
        max_new_tokens: 16,
        temperature: 0.0,
        top_p: None,
        stop: Vec::new(),
        seed: 7,
    };
    let first = server.complete(&request).await.expect("first completion");
    let second = server.complete(&request).await.expect("second completion");
    server.shutdown().await.expect("the server stops");

    assert_eq!(
        first.content, second.content,
        "greedy output is reproducible"
    );
    assert_eq!(first.prompt_tokens, second.prompt_tokens);
    assert_eq!(
        first.prompt_tokens, 5,
        "matches llama-tokenize for this model"
    );
    assert_eq!(first.completion_tokens, 16);
    assert_eq!(first.stop_type, "limit");
    first.content
}

#[tokio::test]
async fn a_real_server_renders_chat_turns_with_the_model_template() {
    let Some((binary, model)) = configured() else {
        eprintln!("skipped: set HM_LLM_TEST_BINARY and HM_LLM_TEST_MODEL to run this test");
        return;
    };
    let mut config = ServerConfig::new(binary, model, 512, 2);
    config.startup_timeout = Duration::from_secs(120);
    config.request_timeout = Duration::from_secs(120);
    let server = LlamaServer::start(&config, IsolationPolicy::UnsafeDevelopmentHost)
        .await
        .expect("server starts after the key check passes");
    let messages = [ChatMessage {
        role: "user".to_owned(),
        content: "Say hi".to_owned(),
    }];
    let prompt = server
        .apply_template(&messages)
        .await
        .expect("chat template renders");
    let completion = server
        .complete(&CompletionRequest {
            prompt: prompt.clone(),
            max_new_tokens: 8,
            temperature: 0.0,
            top_p: None,
            stop: Vec::new(),
            seed: 7,
        })
        .await
        .expect("rendered prompt completes");
    server.shutdown().await.expect("the server stops");

    assert!(
        prompt.contains("<|im_start|>user\nSay hi<|im_end|>"),
        "the model's ChatML template wraps the user turn: {prompt:?}"
    );
    assert!(completion.prompt_tokens > 5, "the template adds tokens");
    assert!(completion.completion_tokens >= 1);
}
