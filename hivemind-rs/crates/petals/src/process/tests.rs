use super::*;
use tokio::io::DuplexStream;

/// A client, and the engine's ends of its stdin and stdout.
fn connect() -> (EngineClient, DuplexStream, DuplexStream) {
    let (stdin, engine_in) = tokio::io::duplex(1 << 16);
    let (engine_out, stdout) = tokio::io::duplex(1 << 16);
    (EngineClient::new(stdin, stdout), engine_in, engine_out)
}

async fn take(stdin: &mut DuplexStream) -> (u32, u8, Vec<u8>) {
    let length = stdin.read_u32_le().await.expect("length") as usize;
    let id = stdin.read_u32_le().await.expect("id");
    let op = stdin.read_u8().await.expect("op");
    let mut payload = vec![0; length - 5];
    stdin.read_exact(&mut payload).await.expect("payload");
    (id, op, payload)
}

async fn answer(stdout: &mut DuplexStream, id: u32, status: u8, payload: &[u8]) {
    stdout
        .write_u32_le(payload.len() as u32 + 5)
        .await
        .expect("length");
    stdout.write_u32_le(id).await.expect("id");
    stdout.write_u8(status).await.expect("status");
    stdout.write_all(payload).await.expect("payload");
}

#[tokio::test]
async fn calls_that_overlap_each_get_their_own_answer() {
    let (client, mut stdin, mut stdout) = connect();
    let states = [0u8; 8];
    let engine = async {
        let first = take(&mut stdin).await;
        let second = take(&mut stdin).await;
        assert_eq!((first.1, second.1), (FORWARD, FORWARD));
        for (id, _, payload) in [first, second] {
            answer(&mut stdout, id, 0, &[payload[0]; 8]).await;
        }
    };
    let (one, two, ()) = tokio::join!(
        client.forward(1, 0, false, &states, false),
        client.forward(2, 0, false, &states, false),
        engine
    );
    assert_eq!(one, Ok(Forwarded::Hidden(vec![1; 8])));
    assert_eq!(two, Ok(Forwarded::Hidden(vec![2; 8])));
}

#[tokio::test]
async fn a_refusal_leaves_the_engine_usable() {
    let (client, mut stdin, mut stdout) = connect();
    let engine = async {
        let (id, _, _) = take(&mut stdin).await;
        answer(&mut stdout, id, 1, b"the sequence is not open").await;
        let (id, _, _) = take(&mut stdin).await;
        answer(&mut stdout, id, 0, &7i32.to_le_bytes()).await;
    };
    let calls = async {
        assert_eq!(
            client.forward(0, 0, true, &[0; 4], true).await,
            Err(EngineError::Refused("the sequence is not open".to_owned()))
        );
        assert_eq!(
            client.forward(0, 0, true, &[0; 4], true).await,
            Ok(Forwarded::Token(7))
        );
    };
    tokio::join!(engine, calls);
    assert!(!client.is_stopped());
}

#[tokio::test]
async fn a_dead_engine_fails_the_waiting_call_and_every_later_one() {
    let (client, mut stdin, stdout) = connect();
    let engine = async {
        take(&mut stdin).await;
        drop(stdout);
    };
    let (waiting, ()) = tokio::join!(client.info(), engine);
    assert_eq!(waiting, Err(EngineError::Stopped));
    assert!(client.is_stopped());
    assert_eq!(client.close(0).await, Err(EngineError::Stopped));
}

#[tokio::test]
async fn states_of_the_wrong_size_are_not_passed_on() {
    let (client, mut stdin, mut stdout) = connect();
    let engine = async {
        let (id, _, _) = take(&mut stdin).await;
        answer(&mut stdout, id, 0, &[0; 4]).await;
    };
    let (got, ()) = tokio::join!(client.forward(0, 0, false, &[0; 8], false), engine);
    assert_eq!(got, Err(EngineError::BadAnswer));
}

#[tokio::test]
async fn dropping_the_client_closes_the_engines_stdin() {
    let (client, mut stdin, _stdout) = connect();
    drop(client);
    assert!(stdin.read_u8().await.is_err());
}
