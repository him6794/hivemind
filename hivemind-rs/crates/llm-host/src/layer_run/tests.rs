use super::*;
use crate::layers::{LayerGrpcService, LayerSlot};
use ed25519_dalek::pkcs8::{EncodePrivateKey, EncodePublicKey};
use hivemind_auth::worker_execution::{
    llm_layer_task_id, WorkerExecutionSigner, WORKER_EXECUTION_ROLE,
};
use hivemind_models::Claims;
use hivemind_petals::process::{EngineClient, EngineInfo};
use hivemind_proto::llm_layer_service_server::LlmLayerServiceServer;
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MODEL: &str = "model";
const REQUEST: &str = "req-1";
const LAYERS: u32 = 9;

fn hop(worker: &str, start: u32, end: u32) -> LlmLayerHop {
    LlmLayerHop {
        worker_id: worker.to_owned(),
        endpoint: String::new(),
        start_layer: start,
        end_layer: end,
        token: String::new(),
    }
}

fn names(path: Option<Vec<LlmLayerHop>>) -> Option<Vec<String>> {
    path.map(|path| path.into_iter().map(|hop| hop.worker_id).collect())
}

#[test]
fn a_path_joins_up_and_avoids_failed_workers_and_dead_ends() {
    // `dead` starts where the first range ends but nothing follows it.
    let hops = [
        hop("dead", 3, 5),
        hop("b1", 3, 6),
        hop("b2", 3, 6),
        hop("c", 6, 9),
    ];
    let path = |failed: &[&str]| {
        let failed = failed.iter().map(|name| (*name).to_owned()).collect();
        names(choose_path(&hops, &failed, 3, 9))
    };
    assert_eq!(path(&[]), Some(vec!["b1".to_owned(), "c".to_owned()]));
    assert_eq!(path(&["b1"]), Some(vec!["b2".to_owned(), "c".to_owned()]));
    assert_eq!(path(&["c"]), None);
    assert_eq!(
        names(choose_path(&hops, &HashSet::new(), 9, 9)),
        Some(vec![])
    );
}

#[test]
fn a_character_split_over_tokens_is_shown_once_it_is_whole() {
    let mut filter = TextFilter::new(Vec::new());
    let bytes = "好".as_bytes();
    assert_eq!(filter.push(&bytes[..2]), (String::new(), false));
    assert_eq!(filter.push(&bytes[2..]), ("好".to_owned(), false));
    assert_eq!(filter.push(&[0xff, b'a']), ("\u{fffd}a".to_owned(), false));
    assert_eq!(filter.push(&bytes[..1]), (String::new(), false));
    assert_eq!(filter.finish(), "\u{fffd}");
}

#[test]
fn a_stop_sequence_split_over_tokens_never_shows() {
    let mut filter = TextFilter::new(vec!["END".to_owned(), "再見".to_owned()]);
    assert_eq!(filter.push(b"one E"), ("one ".to_owned(), false));
    assert_eq!(filter.push(b"N"), (String::new(), false));
    assert_eq!(filter.push(b"X E"), ("ENX ".to_owned(), false));
    assert_eq!(filter.push("再".as_bytes()), ("E".to_owned(), false));
    assert_eq!(filter.push("見 later".as_bytes()), (String::new(), true));
}

/// An engine whose states are one number per token. Each layer adds its index, and the last one makes the next token
/// from every state it has seen, so a lost, repeated, or misplaced state changes the answer.
fn fake_engine(start: u32, end: u32, die_after: Option<u32>, seen: Arc<AtomicU32>) -> HeldLayers {
    let (stdin, mut requests) = tokio::io::duplex(1 << 20);
    let (mut answers, stdout) = tokio::io::duplex(1 << 20);
    tokio::spawn(async move {
        let mut sums = std::collections::HashMap::<u32, (u32, f32)>::new();
        while let Ok(length) = requests.read_u32_le().await {
            let id = requests.read_u32_le().await.expect("id");
            let op = requests.read_u8().await.expect("op");
            let mut body = vec![0; length as usize - 5];
            requests.read_exact(&mut body).await.expect("body");
            let word = |at: usize| u32::from_le_bytes(body[at..at + 4].try_into().expect("word"));
            let answer: Result<Vec<u8>, &str> = match op {
                // render, tokenize: one token per byte
                2 => Ok(b"rendered".to_vec()),
                3 => Ok(body
                    .iter()
                    .flat_map(|b| i32::from(*b).to_le_bytes())
                    .collect()),
                4 => Ok((0..body.len() / 4)
                    .flat_map(|i| (word(i * 4) as f32).to_le_bytes())
                    .collect()),
                // piece: a letter; token 25 ends the answer
                5 => Ok(vec![u8::from(word(0) == 25), b'a' + word(0) as u8 % 26]),
                6 => {
                    sums.insert(word(0), (0, 0.0));
                    Ok(Vec::new())
                }
                7 => {
                    let count = seen.fetch_add(1, Ordering::SeqCst);
                    if die_after.is_some_and(|limit| count >= limit) {
                        return;
                    }
                    let (next, sum) = sums.get_mut(&word(0)).expect("open");
                    assert_eq!(*next, word(4), "states arrive in order");
                    let states: Vec<f32> = (0..(body.len() - 9) / 4)
                        .map(|i| f32::from_bits(word(9 + i * 4)) + (start..end).sum::<u32>() as f32)
                        .collect();
                    for state in &states {
                        *sum = (*sum * 3.0 + state + *next as f32) % 1009.0;
                        *next += 1;
                    }
                    if end < LAYERS {
                        Ok(states
                            .iter()
                            .flat_map(|state| state.to_le_bytes())
                            .collect())
                    } else if body[8] == 1 {
                        Ok((*sum as i32 % 25).to_le_bytes().to_vec())
                    } else {
                        Ok(Vec::new())
                    }
                }
                8 => {
                    sums.remove(&word(0));
                    Ok(Vec::new())
                }
                _ => Err("unknown"),
            };
            let (status, payload) = match answer {
                Ok(payload) => (0, payload),
                Err(text) => (1, text.as_bytes().to_vec()),
            };
            let mut frame = (payload.len() as u32 + 5).to_le_bytes().to_vec();
            frame.extend(id.to_le_bytes());
            frame.push(status);
            frame.extend(payload);
            if answers.write_all(&frame).await.is_err() {
                return;
            }
        }
    });
    HeldLayers::connected(
        MODEL.to_owned(),
        start,
        end,
        EngineClient::new(stdin, stdout),
        EngineInfo {
            hidden: 1,
            head: start == 0,
            layers: true,
            tail: end == LAYERS,
            seqs: 2,
            ctx: 4096,
            batch: 512,
        },
    )
}

struct Keys {
    signer: WorkerExecutionSigner,
    verifier: WorkerExecutionVerifier,
}

fn keys() -> Keys {
    let key = ed25519_dalek::SigningKey::from_bytes(&[4; 32]);
    let private = key.to_pkcs8_pem(Default::default()).expect("private");
    let public = key
        .verifying_key()
        .to_public_key_pem(Default::default())
        .expect("public");
    Keys {
        signer: WorkerExecutionSigner::from_pem(&private).expect("signer"),
        verifier: WorkerExecutionVerifier::from_pem(&public).expect("verifier"),
    }
}

impl Keys {
    fn sign(&self, mut hop: LlmLayerHop, request_id: &str) -> LlmLayerHop {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_secs() as usize;
        hop.token = self
            .signer
            .encode_claims(&Claims {
                sub: "owner".to_owned(),
                user_id: "owner".to_owned(),
                role: Some(WORKER_EXECUTION_ROLE.to_owned()),
                task_id: Some(llm_layer_task_id(
                    request_id,
                    MODEL,
                    hop.start_layer,
                    hop.end_layer,
                    &hop.endpoint,
                )),
                worker_id: Some(hop.worker_id.clone()),
                exp: now + 60,
                iat: now,
            })
            .expect("token");
        hop
    }
}

fn dialer() -> LayerDialer {
    Arc::new(|target| Box::pin(async move { Ok(target) }))
}

/// Serves layers as a Worker and returns the hop Nodepool would name. `die_after` ends its engine at that forward.
async fn worker(
    keys: &Keys,
    name: &str,
    start: u32,
    end: u32,
    die_after: Option<u32>,
) -> LlmLayerHop {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let endpoint = listener.local_addr().expect("address").to_string();
    let slot = LayerSlot::default();
    slot.set(Some(Arc::new(fake_engine(
        start,
        end,
        die_after,
        Arc::default(),
    ))));
    let own_name = name.to_owned();
    let service = LayerGrpcService::new(
        slot,
        keys.verifier.clone(),
        Arc::new(move || Some(own_name.clone())),
        Arc::new(|| true),
        dialer(),
    );
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(LlmLayerServiceServer::new(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    keys.sign(
        LlmLayerHop {
            endpoint,
            ..hop(name, start, end)
        },
        REQUEST,
    )
}

async fn ask(
    keys: &Keys,
    held: HeldLayers,
    hops: Vec<LlmLayerHop>,
) -> Result<(String, LayerEvent), HostError> {
    let (text, _, done) = ask_from(keys, held, hops, Vec::new(), usize::MAX).await?;
    Ok((text, done.expect("the answer has an end")))
}

/// Goes on after `resume` and stops listening after `take` tokens. Returns the text, its tokens, and the end.
async fn ask_from(
    keys: &Keys,
    held: HeldLayers,
    hops: Vec<LlmLayerHop>,
    resume: Vec<i32>,
    take: usize,
) -> Result<(String, Vec<i32>, Option<LayerEvent>), HostError> {
    let runner = LayerRunner {
        held: Arc::new(held),
        dialer: dialer(),
        verifier: keys.verifier.clone(),
    };
    let mut events = runner
        .start(
            InferInput::Prompt("a prompt long enough to need several pieces. ".repeat(20)),
            LayerRequest {
                request_id: REQUEST.to_owned(),
                worker_id: "head".to_owned(),
                hops,
                sampling: SamplingParams {
                    max_new_tokens: 30,
                    temperature: 0.0,
                    top_p: None,
                    stop: Vec::new(),
                },
                seed: 0,
                resume,
            },
        )
        .await?;
    let mut text = String::new();
    let mut tokens = Vec::new();
    while tokens.len() < take {
        match events.recv().await.expect("the answer has no end")? {
            LayerEvent::Delta { text: more, token } => {
                text.push_str(&more);
                tokens.push(token);
            }
            done => {
                if let LayerEvent::Done { text: rest, .. } = &done {
                    text.push_str(rest);
                }
                return Ok((text, tokens, Some(done)));
            }
        }
    }
    Ok((text, tokens, None))
}

#[tokio::test(flavor = "multi_thread")]
async fn another_first_worker_goes_on_where_a_lost_one_stopped() {
    let keys = keys();
    let hops = vec![
        worker(&keys, "middle", 3, 6, None).await,
        worker(&keys, "last", 6, 9, None).await,
    ];
    let (shown, tokens, _) = ask_from(&keys, head(), hops.clone(), Vec::new(), 11)
        .await
        .expect("the first part");
    let (rest, _, done) = ask_from(&keys, head(), hops.clone(), tokens.clone(), usize::MAX)
        .await
        .expect("the rest");
    assert_eq!(shown + &rest, whole(&keys).await);
    // The count covers the whole answer, which is billed once.
    assert!(matches!(
        done,
        Some(LayerEvent::Done {
            completion_tokens: 30,
            prompt_tokens: 900,
            ..
        })
    ));
    let complete = vec![tokens[0]; 30];
    let refused = ask_from(&keys, head(), hops, complete, usize::MAX).await;
    assert!(matches!(refused, Err(HostError::InvalidRequest(_))));
}

fn head() -> HeldLayers {
    fake_engine(0, 3, None, Arc::default())
}

async fn whole(keys: &Keys) -> String {
    let (text, done) = ask(
        keys,
        fake_engine(0, LAYERS, None, Arc::default()),
        Vec::new(),
    )
    .await
    .expect("whole model");
    assert!(matches!(
        done,
        LayerEvent::Done {
            completion_tokens: 30,
            stop_type: "limit",
            ..
        }
    ));
    text
}

#[tokio::test(flavor = "multi_thread")]
async fn shared_layers_give_the_whole_models_answer_and_name_the_workers() {
    let keys = keys();
    let hops = vec![
        worker(&keys, "middle", 3, 6, None).await,
        worker(&keys, "last", 6, 9, None).await,
    ];
    let (text, done) = ask(&keys, head(), hops).await.expect("answer");
    assert_eq!(text, whole(&keys).await);
    let LayerEvent::Done {
        workers,
        prompt_tokens,
        ..
    } = done
    else {
        panic!("not the end");
    };
    assert_eq!(prompt_tokens, 900);
    assert_eq!(workers, ["head", "middle", "last"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_lost_mid_answer_is_replaced_without_a_gap_or_a_repeat() {
    let keys = keys();
    for lost_is_last in [false, true] {
        // Four prompt pieces, then a few tokens, then the engine is gone.
        let (middle, last) = if lost_is_last {
            (None, Some(9))
        } else {
            (Some(9), None)
        };
        let hops = vec![
            worker(&keys, "middle", 3, 6, middle).await,
            worker(&keys, "last", 6, 9, last).await,
            worker(&keys, "middle-2", 3, 6, None).await,
            worker(&keys, "last-2", 6, 9, None).await,
        ];
        let (text, done) = ask(&keys, head(), hops).await.expect("answer");
        assert_eq!(text, whole(&keys).await, "last lost: {lost_is_last}");
        let LayerEvent::Done { workers, .. } = done else {
            panic!("not the end");
        };
        let expected = if lost_is_last {
            ["head", "middle", "last-2"]
        } else {
            ["head", "middle-2", "last"]
        };
        assert_eq!(workers, expected);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_cannot_be_reached_is_skipped_and_no_replacement_is_an_error() {
    let keys = keys();
    let mut gone = worker(&keys, "gone", 3, 6, None).await;
    gone.endpoint = "127.0.0.1:1".to_owned();
    let gone = keys.sign(gone, REQUEST);
    let last = worker(&keys, "last", 6, 9, None).await;
    let error = ask(&keys, head(), vec![gone.clone(), last.clone()])
        .await
        .expect_err("nobody else has the middle");
    assert!(matches!(error, HostError::Module(_)), "{error}");
    let middle = worker(&keys, "middle", 3, 6, None).await;
    let (text, _) = ask(&keys, head(), vec![gone, middle, last])
        .await
        .expect("answer");
    assert_eq!(text, whole(&keys).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hop_nodepool_did_not_sign_is_refused() {
    let keys = keys();
    let middle = worker(&keys, "middle", 3, 6, None).await;
    let last = worker(&keys, "last", 6, 9, None).await;
    // Another request's token, a moved endpoint, and another Worker's name.
    let other_request = keys.sign(last.clone(), "req-2");
    let moved = LlmLayerHop {
        endpoint: "127.0.0.1:9".to_owned(),
        ..last.clone()
    };
    let renamed = LlmLayerHop {
        worker_id: "middle".to_owned(),
        ..last
    };
    for forged in [other_request, moved, renamed] {
        // The first Worker refuses it, and so does the Worker that would pass the states on.
        let refused = ask(&keys, head(), vec![middle.clone(), forged.clone()]).await;
        assert!(matches!(refused, Err(HostError::InvalidRequest(_))));
        let refused = Downstream::open(
            &dialer(),
            LlmLayerOpen {
                request_id: REQUEST.to_owned(),
                run_id: "run".to_owned(),
                model_id: MODEL.to_owned(),
                path: vec![middle.clone(), forged],
                ..Default::default()
            },
        )
        .await
        .expect("connected")
        .failure()
        .await;
        assert_eq!(blamed(&refused).as_deref(), Some("middle"));
        assert!(
            matches!(refused.code(), Code::PermissionDenied),
            "{refused:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_worker_refuses_and_a_finished_request_frees_its_place() {
    let held = Arc::new(head());
    let first = held.sequence().expect("first");
    let _second = held.sequence().expect("second");
    assert!(held.sequence().is_none());
    drop(first);
    tokio::time::timeout(Duration::from_secs(5), async {
        while held.sequence().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the place is free again");
}
