#!/usr/bin/env bash
# End-to-end run over a private Headscale overlay (Linux, needs docker, cargo, protoc, openssl).
#   scripts/e2e-overlay.sh up      build, then start Headscale, Nodepool, website API, Master and Workers
#   scripts/e2e-overlay.sh test    submit real work and check it, including that files bypass Nodepool
#   scripts/e2e-overlay.sh test-shared-model
#                                  answer with a model none of the Workers can hold alone, and lose one mid-answer
#                                  needs `up` run with HIVEMIND_E2E_ENGINE, the output of build-llm-engine.sh,
#                                  and HIVEMIND_E2E_MODEL, a Q8_0 GGUF of 500 to 800 MB
#                                  HIVEMIND_E2E_ISOLATION=required runs the model in its runc sandbox, with the runc
#                                  of this machine in privileged containers
#   scripts/e2e-overlay.sh test-versions
#                                  a large and a small Worker choose the Q8 and the Q4 build of one model by themselves
#                                  needs also HIVEMIND_E2E_MODEL_Q4, a Q4_K_M GGUF of the same model
#   scripts/e2e-overlay.sh test-answer-check
#                                  a verifier tells an honest Q8_0 model from a Q2_K build passed off as one
#                                  needs also HIVEMIND_E2E_MODEL_Q2, a Q2_K GGUF of the same model
#   scripts/e2e-overlay.sh test-unreached   two Workers are killed and their tasks move (also part of test)
#   scripts/e2e-overlay.sh down    remove everything this script started
# Every role runs in its own container, so ports never clash with a stack on this machine, and
# clients reach Nodepool and each other only as deploy/headscale/policy.hujson allows.
# Test only: throwaway database, fixed passwords, accounts inserted by SQL.
set -euo pipefail
exec 3>&2 # reachable from inside wait_for, which silences its command

REPO=$(cd "$(dirname "$0")/.." && pwd)
DIR=${HIVEMIND_E2E_DIR:-/tmp/hivemind-overlay-e2e}
NET=hm-overlay-e2e
P=hm-ov
BIN_DIR=${HIVEMIND_E2E_BIN_DIR:-$REPO/hivemind-rs/target/debug}
RUN_IMAGE=${HIVEMIND_E2E_IMAGE:-ubuntu:26.04}
PASS=e2e-password-123
WORKERS=${HIVEMIND_E2E_WORKERS:-4}
PREFIX=() # runs in front of a role's program

q() { docker exec "$P-pg" psql -U hivemind -d hivemind -tAc "$1"; }
hs() { docker exec "$P-headscale" headscale "$@"; }

wait_for() { # seconds, description, command
    local end=$((SECONDS + $1)) what=$2
    shift 2
    until "$@" >/dev/null 2>&1; do
        if ((SECONDS >= end)); then
            echo "timed out waiting for $what; see: docker logs $P-<role>" >&2
            exit 1
        fi
        sleep 1
    done
}

down() {
    docker ps -aq --filter "label=$NET" | xargs -r docker rm -fv >/dev/null
    docker network rm "$NET" >/dev/null 2>&1 || true
    # Files written by containers belong to root.
    [ -d "$DIR" ] && docker run --rm -v "$DIR:/d" "$RUN_IMAGE" sh -c 'rm -rf /d/*' && rm -rf "$DIR"
    echo "stopped and cleaned"
}

box() { # container suffix, docker run arguments...
    local name=$1
    shift
    docker run -d --label "$NET" --network "$NET" --name "$P-$name" --hostname "$name" "$@" >/dev/null
}

role() { # container suffix, role, extra docker arguments...
    local name=$1 role=$2
    shift 2
    mkdir -p "$DIR/$name"
    docker run -d --label "$NET" --name "$P-$name" \
        -v "$BIN_DIR:/hm:ro" -v "$DIR/$name:/state" -v /etc/ssl/certs:/etc/ssl/certs:ro -w /state \
        -e HOME=/state -e XDG_STATE_HOME=/state/state -e XDG_CONFIG_HOME=/state/config \
        -e RUST_LOG="${RUST_LOG:-info}" -e JWT_SECRET=local-e2e-only-secret-0123456789abcdef \
        -e WORKER_EXECUTION_PUBLIC_KEY_PEM="$(cat "$DIR/exec.pub")" \
        -e WEBSITE_API_BASE=http://website:8090 -e HEADSCALE_LOGIN_SERVER=http://headscale:8080 \
        "$@" "$RUN_IMAGE" "${PREFIX[@]}" /hm/hivemind-bin "$role" >/dev/null
}

cli() { # arguments for hivemind-bin, run next to the Master
    docker run --rm --label "$NET" --network "$NET" -v "$BIN_DIR:/hm:ro" -v "$DIR/cli:/work" -w /work \
        -e HOME=/work -e RUST_LOG=warn "$RUN_IMAGE" /hm/hivemind-bin "$@"
}

net() { docker run --rm -i --label "$NET" --network "$NET" --entrypoint curl curlimages/curl:latest -sS --max-time 120 "$@"; }
json() { python3 -I -c 'import json,sys
v=json.load(sys.stdin)
for k in sys.argv[1].split("."): v=v[int(k)] if isinstance(v,list) else v[k]
print(v)' "$1"; }
token() { # account number
    net -H 'content-type: application/json' -d "{\"username\":\"ov$1\",\"password\":\"$PASS\"}" \
        http://website:8090/api/login | json token
}
api() { # method, path, token, optional JSON body
    net -f -X "$1" -H "authorization: Bearer $3" -H 'content-type: application/json' ${4:+-d "$4"} "http://master:8082$2"
}

status() { q "SELECT status FROM tasks WHERE task_id='$1'"; }
task_done() {
    case "$(status "$1")" in
    COMPLETED) ;;
    FAILED | CANCELLED)
        echo "FAIL task $1: $(q "SELECT status, status_message FROM tasks WHERE task_id='$1'")" >&3
        exit 1
        ;;
    *) return 1 ;;
    esac
}

up() {
    [ -e "$DIR" ] && { echo "$DIR exists; run '$0 down' first" >&2; exit 1; }
    if [ -z "${HIVEMIND_E2E_SKIP_BUILD:-}" ]; then
        (cd "$REPO/hivemind-rs" && cargo build -p hivemind-bin -p hivemind-llm-host -p hivemind-llm-runtime --bins)
    fi
    mkdir -p "$DIR/headscale" "$DIR/cli" "$DIR/tailscale"
    openssl genpkey -algorithm ed25519 -out "$DIR/exec.key" 2>/dev/null
    openssl pkey -in "$DIR/exec.key" -pubout -out "$DIR/exec.pub"
    cp "$REPO/deploy/headscale/policy.hujson" "$DIR/headscale/"
    cat >"$DIR/headscale/config.yaml" <<YAML
server_url: http://headscale:8080
listen_addr: 0.0.0.0:8080
metrics_listen_addr: 127.0.0.1:9090
grpc_listen_addr: 127.0.0.1:50443
grpc_allow_insecure: true
noise: { private_key_path: /var/lib/headscale/noise_private.key }
prefixes: { v4: 100.64.0.0/10, v6: fd7a:115c:a1e0::/48, allocation: sequential }
derp:
  server: { enabled: false }
  urls: [https://controlplane.tailscale.com/derpmap/default]
  auto_update_enabled: false
database: { type: sqlite, sqlite: { path: /var/lib/headscale/db.sqlite } }
policy: { mode: file, path: /etc/headscale/policy.hujson }
dns: { magic_dns: false, override_local_dns: false, base_domain: e2e.invalid }
unix_socket: /var/run/headscale/headscale.sock
YAML
    docker network create "$NET" >/dev/null
    echo "== database, Headscale"
    box pg -e POSTGRES_USER=hivemind -e POSTGRES_PASSWORD=e2e -e POSTGRES_DB=hivemind --network-alias pg postgres:16
    box redis --network-alias redis redis:7
    # The policy names this user, so Headscale can load only once it exists.
    docker run --rm --label "$NET" -v "$DIR/headscale:/etc/headscale" -v "$DIR/headscale/data:/var/lib/headscale" \
        headscale/headscale:0.27.1 version >/dev/null
    box headscale --network-alias headscale -v "$DIR/headscale:/etc/headscale" \
        -v "$DIR/headscale/data:/var/lib/headscale" headscale/headscale:0.27.1 serve
    wait_for 60 Headscale hs users list
    hs users create nodepool >/dev/null
    local api_key node_key
    api_key=$(hs apikeys create --expiration 24h | tail -1)
    node_key=$(hs preauthkeys create --user 1 --tags tag:hm-nodepool --expiration 1h | tail -1)
    wait_for 60 postgres docker exec "$P-pg" pg_isready -h 127.0.0.1 -U hivemind

    echo "== Nodepool with an overlay sidecar"
    box ts --network-alias nodepool --cap-add NET_ADMIN --device /dev/net/tun -v "$DIR/tailscale:/var/lib/tailscale" \
        -e TS_AUTHKEY="$node_key" -e TS_USERSPACE=false -e TS_STATE_DIR=/var/lib/tailscale \
        -e TS_EXTRA_ARGS="--login-server=http://headscale:8080 --hostname=hivemind-nodepool" tailscale/tailscale:stable
    wait_for 90 "the Nodepool overlay address" docker exec "$P-ts" tailscale ip -4
    local nodepool_ip
    nodepool_ip=$(docker exec "$P-ts" tailscale ip -4)
    local catalog=()
    if [ -n "${HIVEMIND_E2E_ENGINE:-}" ]; then
        # Nodepool accepts only catalogs signed with the key it was started with.
        make_catalog "$DIR/llm" "$HIVEMIND_E2E_ENGINE" 1 "$MODEL_ID" Q8_0 "${HIVEMIND_E2E_MODEL:?}"
        catalog=(-v "$DIR/llm:/llm:ro" -e LLM_CATALOG_PUBLIC_KEY_FILE=/llm/catalog.public)
    fi
    role nodepool nodepool "${catalog[@]}" --network "container:$P-ts" \
        -e DATABASE_URL=postgres://hivemind:e2e@pg:5432/hivemind -e REDIS_URL=redis://redis:6379 \
        -e WORKER_EXECUTION_PRIVATE_KEY_PEM="$(cat "$DIR/exec.key")" -e NODEPOOL_GRPC_ADDR=0.0.0.0:50051 \
        -e HEADSCALE_URL=http://headscale:8080 -e HEADSCALE_API_KEY="$api_key" -e HEADSCALE_CLIENT_USER=nodepool \
        -e NODEPOOL_OVERLAY_GRPC_ENDPOINT="$nodepool_ip:50051" \
        -e HIVEMIND_ADMIN_USERS=ov91 -e HIVEMIND_SPOT_CHECK_RATE_BPS=10000 -e HIVEMIND_SPOT_CHECK_SEED=e2e-spot-check-seed-0123 \
        -e HIVEMIND_SPOT_CHECK_VERIFIERS=ov-worker-$WORKERS \
        -e HIVEMIND_LLM_CHECK_RATE_BPS=10000 -e HIVEMIND_LLM_CHECK_VERIFIERS=ov-judge \
        -e TORRENT_TRACKER_LISTEN_ADDR=127.0.0.1:56969 -e TORRENT_SEED_LISTEN_ADDR=127.0.0.1:56881
    # -T would need a second tool in the image; Postgres has bash.
    wait_for 120 Nodepool docker exec "$P-pg" bash -c '</dev/tcp/nodepool/50051'
    role website website --network "$NET" --hostname website --network-alias website \
        -e WEBSITE_HTTP_ADDR=0.0.0.0:8090 -e NODEPOOL_GRPC_ADDR=nodepool:50051
    wait_for 60 "website API" docker exec "$P-pg" bash -c '</dev/tcp/website/8090'

    echo "== accounts, Master, $WORKERS Workers"
    q "CREATE EXTENSION IF NOT EXISTS pgcrypto" >/dev/null
    q "INSERT INTO users (username,password_hash,balance,email,email_verified_at) SELECT 'ov'||n, crypt('$PASS', gen_salt('bf',6)), CASE WHEN n=0 THEN 1000000 ELSE 0 END, 'ov'||n||'@example.com', NOW() FROM generate_series(0,$WORKERS) n" >/dev/null
    # Clients get only the overlay address, which works once they have joined.
    # The website API stands in for a website sign-in; it hands each client its token.
    role master master --network "$NET" --hostname master --network-alias master \
        -e MASTER_HTTP_ADDR=0.0.0.0:8082 -e NODEPOOL_GRPC_ADDR="$nodepool_ip:50051"
    wait_for 60 Master docker exec "$P-pg" bash -c '</dev/tcp/master/8082'
    api GET /api/balance "$(token 0)" >/dev/null # the first signed-in request joins the overlay
    local n
    for n in $(seq 1 "$WORKERS"); do
        role "worker$n" worker --network "$NET" --hostname "worker$n" -e WORKER_ID="ov-worker-$n" \
            -e WORKER_NODEPOOL_USERNAME="ov$n" -e WORKER_NODEPOOL_TOKEN="$(token "$n")" \
            -e NODEPOOL_GRPC_ADDR="$nodepool_ip:50051" -e WORKER_GRPC_ADDR=0.0.0.0:50053 \
            -e WORKER_CONTROL_HTTP_ADDR=127.0.0.1:18080
    done
    registered() { [ "$(q "SELECT count(*) FROM worker_nodes")" = "$WORKERS" ]; }
    wait_for 240 "$WORKERS Workers" registered
    q "UPDATE worker_nodes SET registered_at = NOW() - INTERVAL '2 days'" >/dev/null
    echo "== up: every client is on the overlay"
    hs nodes list
}

LOGIN=(--api http://master:8082 --username ov0 --password "$PASS")

check() { # description, expected, actual
    [ "$2" = "$3" ] || { echo "FAIL $1: expected '$2', got '$3'" >&2; exit 1; }
    echo "ok   $1"
}

test_all() {
    local id=t$RANDOM
    echo "== a task whose input files stay on the Master's machine"
    # Two 3 MB tensors: several chunks each.
    python3 -I - "$DIR/cli" <<'PY'
import json, struct, sys
for name, seed in (("a", 1), ("b", 2)):
    n = 750_000
    head = json.dumps({"x": {"dtype": "F32", "shape": [n], "data_offsets": [0, 4 * n]}}).encode()
    head += b" " * (-len(head) % 8)
    with open(f"{sys.argv[1]}/{name}.safetensors", "wb") as f:
        f.write(struct.pack("<Q", len(head)) + head)
        f.write(b"".join(struct.pack("<f", (i * seed) % 7) for i in range(n)))
PY
    cat >"$DIR/cli/sum.hc" <<'HC'
let a = load_tensor_slice("a", "x", 700000, [16]);
let b = load_tensor_slice("b", "x", 700000, [16]);
return tolist(a + b);
HC
    cli submit sum.hc "${LOGIN[@]}" --task-id "$id" --max-cpt 100000 --p2p required \
        --artifact a=a.safetensors --artifact b=b.safetensors --input '{"x":1}'
    wait_for 180 "task $id" task_done "$id"
    check "the program read both files" "[0.0,3.0,6.0,9.0,5.0,8.0,11.0,0.0,3.0,6.0,9.0,5.0,8.0,11.0,0.0,3.0]" "$(q "SELECT output FROM tasks WHERE task_id='$id'")"
    check "Nodepool never held a byte of the files" 0 \
        "$(q "SELECT (SELECT count(*) FROM general_compute_artifact_chunks) + (SELECT count(*) FROM general_compute_artifact_sources)")"
    check "the files came from an overlay source" t \
        "$(q "SELECT count(*) > 0 FROM hcode_artifact_read_leases")"
    kept() { [ "$(docker exec "$P-master" sh -c 'ls /state/.local/share/.hivemind/master-files | wc -l')" = 0 ]; }
    wait_for 60 "the Master to delete the files" kept
    echo "ok   the Master deleted the files after the task ended"

    echo "== files survive a Master restart while no Worker can take the task"
    id=r$RANDOM
    local n workers=()
    for n in $(seq 1 "$WORKERS"); do workers+=("$P-worker$n"); done
    docker stop -t 5 "${workers[@]}" >/dev/null
    offline() { [ "$(q "SELECT count(*) FROM worker_nodes WHERE last_heartbeat > NOW() - INTERVAL '45 seconds'")" = 0 ]; }
    wait_for 90 "the Workers to count as offline" offline
    cli submit sum.hc "${LOGIN[@]}" --task-id "$id" --max-cpt 100000 --p2p required \
        --artifact a=a.safetensors --artifact b=b.safetensors --input '{"x":2}'
    docker restart -t 5 "$P-master" >/dev/null
    wait_for 60 Master docker exec "$P-pg" bash -c '</dev/tcp/master/8082'
    api GET /api/balance "$(token 0)" >/dev/null # tokens are not kept on disk
    docker start "${workers[@]}" >/dev/null
    wait_for 240 "task $id" task_done "$id"
    check "Nodepool still holds no bytes" 0 "$(q "SELECT count(*) FROM general_compute_artifact_chunks")"

    echo "== a pipeline"
    local pipeline
    pipeline=$(api POST /api/pipelines "$(token 0)" '{"name":"e2e","replica_count":3,"nodes":[
        {"node_id":"a","source":"return get(input, \"x\") * 2;","input":{"x":3},"max_cpt":1000},
        {"node_id":"b","source":"return get(input, \"x\") + 1;","input":{"x":4},"max_cpt":1000},
        {"node_id":"sum","source":"return get(get(input, \"deps\"), \"a\") + get(get(input, \"deps\"), \"b\");","depends_on":["a","b"],"max_cpt":1000}]}' | json pipeline_id)
    finished() { api GET "/api/jobs/$pipeline/items" "$(token 0)" >"$DIR/cli/items.json" && [ "$(json items.2.state <"$DIR/cli/items.json")" = completed ]; }
    wait_for 180 "pipeline $pipeline" finished
    check "the last node used both results" 11 "$(json items.2.output_preview <"$DIR/cli/items.json")"

    echo "== a compiled WebAssembly program, alone and in a pipeline"
    # Counts the words of its input and fails on an empty one.
    cat >"$DIR/cli/words.rs" <<'RS'
use std::{collections::BTreeMap, io::Read};
fn main() {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text).unwrap();
    let mut words = BTreeMap::new();
    for word in text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()) {
        *words.entry(word).or_insert(0) += 1;
    }
    if words.is_empty() {
        eprintln!("nothing to count");
        std::process::exit(3);
    }
    println!("{words:?}");
}
RS
    rustc --edition 2021 --target wasm32-wasip1 -O -C strip=symbols -o "$DIR/cli/words.wasm" "$DIR/cli/words.rs"
    id=w$RANDOM
    cli submit words.wasm "${LOGIN[@]}" --task-id "$id" --max-cpt 100000 --input '["to be or not to be"]'
    wait_for 180 "task $id" task_done "$id"
    check "the program counted the words" '{"be": 2, "not": 1, "or": 1, "to": 2}' "$(q "SELECT output FROM tasks WHERE task_id='$id'")"
    check "its use was measured and paid" t \
        "$(q "SELECT count(*) = 1 AND bool_and(state = 'settled' AND actual_usage_cpt > 0 AND charged_amount_cpt < 100000) FROM managed_consensus_usage_holds WHERE task_id='$id'")"
    id=x$RANDOM
    cli submit words.wasm "${LOGIN[@]}" --task-id "$id" --max-cpt 100000 --input '[]'
    failed() { [ "$(q "SELECT status FROM tasks WHERE task_id='$id'")" = FAILED ]; }
    wait_for 180 "task $id to fail" failed
    q "SELECT status_message FROM tasks WHERE task_id='$id'"
    pipeline=$(python3 -I -c 'import base64, json, sys
program = base64.b64encode(open(sys.argv[1], "rb").read()).decode()
print(json.dumps({"name": "wasm", "replica_count": 3, "nodes": [
    {"node_id": "a", "source": "return \"x y x\";", "max_cpt": 1000},
    {"node_id": "count", "runtime": "wasm-wasi-v1", "source": program, "depends_on": ["a"], "max_cpt": 100000}]}))' "$DIR/cli/words.wasm" >"$DIR/cli/wasm-pipeline.json"
        api POST /api/pipelines "$(token 0)" "$(cat "$DIR/cli/wasm-pipeline.json")" | json pipeline_id)
    finished() { api GET "/api/jobs/$pipeline/items" "$(token 0)" >"$DIR/cli/items.json" && [ "$(json items.1.state <"$DIR/cli/items.json")" = completed ]; }
    wait_for 180 "pipeline $pipeline" finished
    json items.1.output_preview <"$DIR/cli/items.json"

    echo "== a pipeline node reads the tensor the node before it saved"
    pipeline=$(api POST /api/pipelines "$(token 0)" '{"name":"files","replica_count":3,"nodes":[
        {"node_id":"make","source":"save_tensor(\"weights\", tensor([1.5, 2.5, 4.0])); return 3;","max_cpt":1000},
        {"node_id":"use","source":"return tolist(load_tensor(\"make.weights\", \"weights\") * 2.0);","depends_on":["make"],"max_cpt":1000}]}' | json pipeline_id)
    finished() { api GET "/api/jobs/$pipeline/items" "$(token 0)" >"$DIR/cli/items.json" && [ "$(json items.1.state <"$DIR/cli/items.json")" = completed ]; }
    wait_for 180 "pipeline $pipeline" finished
    check "the tensor arrived" "[3.0,5.0,8.0]" "$(json items.1.output_preview <"$DIR/cli/items.json")"
    check "Nodepool deleted the handed-over file" 0 "$(q "SELECT count(*) FROM pipeline_files")"

    echo "== the verifier Worker re-runs sampled tasks"
    # It never checks a task it helped compute, so submit until one was left to the others.
    verified() {
        [ "$(q "SELECT count(DISTINCT t.runtime) FROM managed_spot_checks c JOIN tasks t USING (task_id)
            WHERE c.verdict='verified' AND t.runtime IN ('hcode', 'wasm-wasi-v1')")" = 2 ] && return
        api POST /api/pipelines "$(token 0)" "$(cat "$DIR/cli/wasm-pipeline.json")" >/dev/null
        api POST /api/pipelines "$(token 0)" '{"name":"more","replica_count":3,"nodes":[{"node_id":"a","source":"return 1 + 1;","max_cpt":1000}]}' >/dev/null
        sleep 8
        return 1
    }
    wait_for 300 "a verified spot check of an hcode and a WebAssembly task" verified
    check "no spot check disagreed" 0 "$(q "SELECT count(*) FROM managed_spot_checks WHERE verdict='mismatch'")"

    test_openai_api
    test_sign_in
    test_database_error
    test_unreached_worker
    test_other_websites
    test_stop
}

test_openai_api() {
    echo "== the OpenAI-compatible routes fail in the form OpenAI clients read"
    local key
    key=$(token 0)
    refusal() { net "$@" -H 'content-type: application/json' | json error.code; }
    check "no token" invalid_api_key "$(refusal http://master:8082/v1/models)"
    check "a wrong token" invalid_api_key "$(refusal -H 'authorization: Bearer hmk_wrong' http://master:8082/v1/models)"
    check "an unknown model" model_not_found "$(refusal -H "authorization: Bearer $key" http://master:8082/v1/models/org/none)"
    check "a body that is not JSON" invalid_request \
        "$(refusal -H "authorization: Bearer $key" -d '{' http://master:8082/v1/chat/completions)"
    check "JSON mode is refused, not ignored" unsupported_parameter \
        "$(refusal -H "authorization: Bearer $key" -d '{"model":"m","messages":[{"role":"user","content":"a"}],"response_format":{"type":"json_object"}}' http://master:8082/v1/chat/completions)"
}

test_stop() {
    echo "== every role ends in order when the system asks it to"
    local name begun
    stop() { # container suffix; prints the exit code, or how long it took if that was too long
        begun=$SECONDS
        docker stop -t 30 "$P-$1" >/dev/null
        if [ $((SECONDS - begun)) -gt 9 ]; then echo "took $((SECONDS - begun)) s"; else docker inspect -f '{{.State.ExitCode}}' "$P-$1"; fi
    }
    check "a Worker ends by itself" 0 "$(stop worker1)"
    check "Nodepool knew at once that it left" OFFLINE "$(q "SELECT status FROM worker_nodes WHERE worker_id='ov-worker-1'")"
    docker start "$P-worker1" >/dev/null
    back() { [ "$(q "SELECT status FROM worker_nodes WHERE worker_id='ov-worker-1'")" != OFFLINE ]; }
    wait_for 90 "the Worker to come back" back
    for name in master nodepool website; do
        check "$name ends by itself" 0 "$(stop "$name")"
        docker start "$P-$name" >/dev/null
    done
    # Nobody has signed in since its restart, so this works only if the Master went back to the overlay itself.
    by_password() {
        net -f -H 'content-type: application/json' -d "{\"username\":\"ov0\",\"password\":\"$PASS\"}" http://master:8082/api/login >/dev/null 2>&1
    }
    wait_for 60 "a password sign-in at the restarted Master" by_password
    echo "ok   a restarted Master returns to the overlay by itself"
    signed_in() { [ -n "$(token 0 2>/dev/null)" ]; }
    wait_for 90 "the services to come back" signed_in
}

test_unreached_worker() {
    echo "== two of four Workers vanish without a word, and their tasks go to the others"
    local n moved ids=()
    echo 'return input["a"] + input["b"];' >"$DIR/cli/add.hc"
    # Killed, not stopped: Nodepool still counts it as online and keeps choosing it.
    docker kill "$P-worker3" "$P-worker4" >/dev/null
    for n in 1 2 3 4 5 6 7 8; do
        ids+=("gone$RANDOM-$n")
        cli submit add.hc "${LOGIN[@]}" --task-id "${ids[-1]}" --max-cpt 1000 --input '{"a":1,"b":2}' >/dev/null
    done
    for n in "${ids[@]}"; do wait_for 90 "task $n" task_done "$n"; done
    n=$(printf "'%s'," "${ids[@]}"); n=${n%,}
    check "all eight tasks have their answer" "3 8" "$(q "SELECT output||' '||count(*) FROM tasks WHERE task_id IN ($n) GROUP BY output")"
    check "each still has three replicas" "24" "$(q "SELECT count(*) FROM managed_consensus_replicas WHERE task_id IN ($n)")"
    check "the vanished Workers earned nothing" 0 "$(q "SELECT count(*) FROM managed_consensus_replicas WHERE task_id IN ($n) AND worker_id IN ('ov-worker-3','ov-worker-4') AND result_digest IS NOT NULL")"
    moved=$(docker logs "$P-nodepool" 2>&1 | grep -c 'replica moved to another Worker')
    check "at least one replica had to move" yes "$([ "$moved" -gt 0 ] && echo yes || echo no)"
    docker start "$P-worker3" "$P-worker4" >/dev/null
}

test_other_websites() {
    echo "== another website cannot use the local API"
    local base network key
    for base in "http://127.0.0.1:18080 worker1" "http://127.0.0.1:8082 master"; do
        network=container:$P-${base#* }
        base=${base% *}
        ask_local() { docker run --rm --label "$NET" --network "$network" --entrypoint curl curlimages/curl:latest -sS -o /dev/null -w '%{http_code}' "$@" "$base/api/auth/status"; }
        check "$network answers its own page" 200 "$(ask_local -H 'sec-fetch-site: same-origin')"
        check "$network refuses a public name pointed at it" 403 "$(ask_local -H 'host: evil.example:18080')"
        check "$network refuses a request from another site" 403 "$(ask_local -H 'sec-fetch-site: cross-site' -H 'sec-fetch-mode: no-cors')"
        local_curl() { docker run --rm --label "$NET" --network "$network" --entrypoint curl curlimages/curl:latest -sS "$@"; }
        key=$(local_curl -X POST "$base/api/auth/start" | json status_key)
        check "$network shows a sign-in to the page that started it" pending \
            "$(local_curl -H "authorization: Bearer $key" "$base/api/auth/status" | json state)"
        check "$network hides it from everyone else" idle "$(local_curl "$base/api/auth/status" | json state)"
    done
}

test_database_error() {
    echo "== the database cannot answer"
    local session out
    session=$(token 0)
    q "ALTER TABLE account_sessions RENAME TO account_sessions_away" >/dev/null
    out=$(net -w ' %{http_code}' -H "authorization: Bearer $session" http://master:8082/api/tokens)
    q "ALTER TABLE account_sessions_away RENAME TO account_sessions" >/dev/null
    echo "$out"
    check "a client is told to try again, not to sign in again" 503 "${out##* }"
    check "the answer does not name the table" "" "$(grep -o account_sessions <<<"$out" || true)"
    check "the log of Nodepool has the text under the reference" 1 \
        "$(docker logs "$P-nodepool" 2>&1 | grep "$(grep -oE 'reference [0-9a-f]{12}' <<<"$out" | cut -d' ' -f2)" | grep -c account_sessions)"
    check "the session still works afterwards" 200 \
        "$(net -o /dev/null -w '%{http_code}' -H "authorization: Bearer $session" http://master:8082/api/balance)"
}

test_sign_in() {
    echo "== signing out, and guessing a password"
    local session other name=guess$RANDOM n
    session=$(token 0)
    other=$(token 0)
    code() { net -o /dev/null -w '%{http_code}' -H "authorization: Bearer $1" http://master:8082/api/balance; }
    check "a session works before signing out" 200 "$(code "$session")"
    check "signing out ends the session" True "$(api POST /api/logout "$session" | json session_ended)"
    check "the ended session is refused" 401 "$(code "$session")"
    check "another session of the account still works" 200 "$(code "$other")"

    q "INSERT INTO users (username, password_hash, email, email_verified_at)
        SELECT '$name', password_hash, '$name@example.com', NOW() FROM users WHERE username='ov0'" >/dev/null
    sign_in() { net -H 'content-type: application/json' -d "{\"username\":\"$name\",\"password\":\"$1\"}" http://website:8090/api/login; }
    check "the right password signs in" True "$(sign_in "$PASS" | json success)"
    for n in $(seq 1 11); do sign_in "wrong-$n" >/dev/null; done
    check "after too many guesses even the right password waits" False "$(sign_in "$PASS" | json success)"
    sign_in "$PASS" | json message
    check "other accounts still sign in" 200 "$(code "$(token 0)")"
}

# One account with its own Workers, each allowed less memory than the model needs.
SHARED=${HIVEMIND_E2E_SHARED_WORKERS:-4}
MODEL_ID=e2e-shared-model

make_catalog() { # directory, engine directory, generation, then a model id, quantization and file for each model
    local dir=$1 engine=$2 generation=$3 llm="$BIN_DIR/llm-local" models=()
    shift 3
    mkdir -p "$dir/metainfo" "$dir/seed/packages"
    cp "$engine"/*.zip "$dir/seed/packages/"
    cp "$engine"/*.metainfo "$dir/metainfo/"
    [ -e "$dir/catalog.secret" ] || "$llm" keygen --secret "$dir/catalog.secret" --public "$dir/catalog.public" >/dev/null
    while (($#)); do
        cp "$3" "$dir/seed/$1.gguf"
        "$llm" make-metainfo --file "$dir/seed/$1.gguf" --piece-length 1048576 --out "$dir/model.metainfo" >"$dir/$1.json"
        mv "$dir/model.metainfo" "$dir/metainfo/$(json infohash <"$dir/$1.json").metainfo"
        models+=("$1" "$2")
        shift 3
    done
    python3 -I - "$dir" "$engine/package.json" "$generation" "${FAMILY-$MODEL_ID}" "${models[@]}" <<'PY'
import hashlib, json, os, sys
base, package, generation, family, *models = sys.argv[1:]
package = json.load(open(package))
def digest(path):
    with open(path, "rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()
def entry(model_id, quantization):
    gguf, model = f"{base}/seed/{model_id}.gguf", json.load(open(f"{base}/{model_id}.json"))
    return {
        "model_id": model_id, "family": family or model_id, "display_name": "Test model", "artifact_format": "gguf",
        "quantization": quantization, "context_length": 2048 if len(models) == 2 else 8192, "ram_bytes": os.path.getsize(gguf) + (128 << 20),
        "gguf": {"file_name": os.path.basename(gguf), "size_bytes": os.path.getsize(gguf), "sha256": digest(gguf)},
        "swarm": {k: model[k] for k in ("metainfo_sha256", "infohash", "piece_length")},
        "license": {"spdx": "Apache-2.0", "text_sha256": "0" * 64, "text_source": "https://example.com/license",
                    "model_card": "https://example.com/model"},
        "prices": {"input_cpt_per_million_tokens": 10, "output_cpt_per_million_tokens": 20},
    }
json.dump({
    "schema": "hivemind-model-catalog/v2", "generation": int(generation), "issued_at": "2026-01-01T00:00:00Z",
    "backends": [{
        "backend_id": "llamacpp-cpu", "display_name": "llama.cpp (CPU)", "platform": "linux-x64",
        "accelerators": ["cpu"], "priority": 10, "requires": {"min_ram_bytes": 0, "min_accelerator_bytes": 0},
        "module": {"abi_version": 1, "engine": "llama.cpp", "engine_version": package["engine_version"],
                   "library_file": package["module_library_file"], "engine_file": "llama-server"},
        "package": {"file_name": os.path.basename(package["package_file"]), "size_bytes": package["size_bytes"],
                    "sha256": package["sha256"], "manifest_sha256": package["manifest_sha256"],
                    "swarm": {k: package["swarm"][k] for k in ("metainfo_sha256", "infohash", "piece_length")}},
    }],
    "models": [entry(*pair) for pair in zip(models[::2], models[1::2])],
}, open(f"{base}/catalog.json", "w"), indent=1)
PY
    "$llm" sign-catalog --catalog "$dir/catalog.json" --secret "$dir/catalog.secret" --out "$dir/catalog.sig" >/dev/null
}

ask() { # output tokens; streams the raw events
    net -N --max-time 600 -H "authorization: Bearer $(token 90)" -H 'content-type: application/json' \
        -d "{\"model\":\"$MODEL_ID\",\"stream\":true,\"temperature\":0,\"max_tokens\":$1,\"messages\":[{\"role\":\"user\",\"content\":\"Count from one to fifty in words.\"}]}" \
        http://master:8082/v1/chat/completions
}
answer() { # the text of a recorded stream; fails unless the stream finished properly
    python3 -I - "$1" <<'PY'
import json, sys
text, reason = "", None
for line in open(sys.argv[1]):
    if not line.startswith("data: ") or line.startswith("data: [DONE]"):
        continue
    event = json.loads(line[6:])
    if "error" in event:
        sys.exit(f"the stream failed: {event['error']}")
    for choice in event.get("choices", []):
        delta = choice.get("delta", {})
        text += (delta.get("content") or "") + (delta.get("reasoning_content") or "")
        reason = choice.get("finish_reason") or reason
if reason is None:
    sys.exit("the stream ended without a finish reason")
print(text)
PY
}

publish_catalog() { # directory
    q "INSERT INTO users (username,password_hash,balance,email,email_verified_at) SELECT 'ov'||n, crypt('$PASS', gen_salt('bf',6)), 1000000, 'ov'||n||'@example.com', NOW() FROM unnest(ARRAY[90,91,92]) n ON CONFLICT DO NOTHING" >/dev/null
    docker run --rm --label "$NET" --network "$NET" -v "$BIN_DIR:/hm:ro" -v "$1:/llm:ro" -e LLM_HOST_PASSWORD="$PASS" \
        "$RUN_IMAGE" /hm/llm-host publish-catalog --nodepool nodepool:50051 --username ov91 \
        --catalog /llm/catalog.json --signature /llm/catalog.sig --public-key /llm/catalog.public
}

llm_worker() { # catalog directory, name, account, model list, extra docker arguments...
    local dir=$1 name=$2 account=$3 models=$4 nodepool_ip
    shift 4
    nodepool_ip=$(docker exec "$P-ts" tailscale ip -4)
    role "$name" worker --network "$NET" --hostname "$name" -v "$dir:/llm:ro" -e WORKER_ID="ov-$name" \
        -e WORKER_NODEPOOL_USERNAME="ov$account" -e WORKER_NODEPOOL_TOKEN="$(token "$account")" \
        -e NODEPOOL_GRPC_ADDR="$nodepool_ip:50051" -e WORKER_GRPC_ADDR=0.0.0.0:50053 \
        -e WORKER_CONTROL_HTTP_ADDR=127.0.0.1:18080 -e LLM_HOST_ENABLED=true \
        -e LLM_HOST_CATALOG=/llm/catalog.json -e LLM_HOST_CATALOG_SIGNATURE=/llm/catalog.sig \
        -e LLM_HOST_CATALOG_PUBLIC_KEY=/llm/catalog.public -e LLM_HOST_METAINFO_DIR=/llm/metainfo \
        -e LLM_HOST_MODELS_DIR=/state/models -e LLM_HOST_MODELS="$models" -e LLM_HOST_THREADS=2 \
        -e LLM_HOST_ISOLATION="${HIVEMIND_E2E_ISOLATION:-unsafe-dev-host}" "$@"
}

isolate() { # sets isolation, docker arguments, and PREFIX for Workers that run models
    isolation=()
    if [ "${HIVEMIND_E2E_ISOLATION:-}" = required ]; then
        isolation=(--privileged --cgroupns private -v "$(readlink -f "$(command -v runc)"):/opt/runc:ro"
            -v "$(ldd "$(command -v runc)" | awk '/libseccomp/{print $3}'):/usr/lib/x86_64-linux-gnu/libseccomp.so.2:ro")
        # A cgroup that holds processes cannot limit its children, so the Worker moves out of the top one.
        # runc runs itself again from an overlay of its directory, which does not show a file mounted there.
        # shellcheck disable=SC2016 # expanded in the container
        PREFIX=(sh -c 'cp /opt/runc /usr/sbin/runc && cd /sys/fs/cgroup && mkdir init && echo $$ >init/cgroup.procs &&
            echo "+cpu +memory +pids" >cgroup.subtree_control && cd /state && exec "$0" "$@"')
    fi
}

test_shared_model() {
    local dir=$DIR/llm n
    [ -e "$dir/catalog.sig" ] || { echo "run '$0 up' with HIVEMIND_E2E_ENGINE and HIVEMIND_E2E_MODEL set" >&2; exit 1; }
    publish_catalog "$dir"
    isolate
    echo "== one Worker of another account holds the files, $SHARED small Workers want the model"
    mkdir -p "$DIR/seed/models"
    cp -r "$dir/seed/." "$DIR/seed/models/"
    llm_worker "$dir" seed 91 "$MODEL_ID" "${isolation[@]}" -e LLM_HOST_SEED_LISTEN=0.0.0.0:18450
    for n in $(seq 1 "$SHARED"); do
        llm_worker "$dir" "small$n" 90 "$MODEL_ID" --memory "${HIVEMIND_E2E_SHARED_MEMORY:-900m}" "${isolation[@]}"
    done
    ready() {
        [ "$(q "SELECT count(*) FROM llm_layer_workers WHERE ready_end > 0 AND (ready_start, ready_end) = (assigned_start, assigned_end)")" -ge "$SHARED" ]
    }
    wait_for 600 "the layers to load" ready
    q "SELECT worker_id, ready_start, ready_end, total_layers FROM llm_layer_workers ORDER BY 2, 1"
    check "the Worker that sent the files is credited, and only by the other account" "ov-seed|ov90" \
        "$(q "SELECT DISTINCT uploader_worker, downloader_owner FROM llm_model_uploads")"
    check "no more is credited than the size of each file" t \
        "$(q "SELECT bool_and(sum <= $(stat -c %s "$HIVEMIND_E2E_MODEL")) FROM (SELECT SUM(bytes) FROM llm_model_uploads GROUP BY downloader_owner, infohash) x")"
    # The account owns no Worker with the whole model, and the seeding account shares nothing, so only the chain can answer.
    ask 120 >"$DIR/llm/whole.sse"
    answer "$DIR/llm/whole.sse" >"$DIR/llm/whole.txt"
    check "the Workers answered together" t "$([ -s "$DIR/llm/whole.txt" ] && echo t)"
    head -c 300 "$DIR/llm/whole.txt"
    echo

    echo "== a Worker disappears in the middle of the same answer"
    local victim
    victim=$(q "SELECT a.worker_id FROM llm_layer_workers a WHERE EXISTS (SELECT 1 FROM llm_layer_workers b WHERE b.worker_id <> a.worker_id AND b.model_id = a.model_id AND b.ready_start = a.ready_start AND b.ready_end = a.ready_end) AND a.ready_start > 0 ORDER BY 1 LIMIT 1")
    [ -n "$victim" ] || { echo "FAIL: no layers are held twice, so there is nothing to fail over to" >&2; exit 1; }
    ask 120 >"$DIR/llm/lost.sse" &
    local asking=$!
    started() { [ "$(grep -c '^data: ' "$DIR/llm/lost.sse")" -ge 15 ]; }
    wait_for 120 "the answer to start" started
    docker kill "$P-${victim#ov-}" >/dev/null
    wait "$asking"
    answer "$DIR/llm/lost.sse" >"$DIR/llm/lost.txt"
    check "the answer is the same without it" "$(cat "$DIR/llm/whole.txt")" "$(cat "$DIR/llm/lost.txt")"

    echo "== the Worker that serves the request, with the first layers, disappears"
    docker start "$P-${victim#ov-}" >/dev/null
    wait_for 300 "the layers to load again" ready
    ask 120 >"$DIR/llm/head.sse" &
    asking=$!
    started() { [ "$(grep -c '^data: ' "$DIR/llm/head.sse")" -ge 15 ]; }
    wait_for 120 "the answer to start" started
    # Nodepool names the Worker of the running request in its admission.
    victim=$(q "SELECT worker_id FROM llm_inference_requests WHERE status='admitted' ORDER BY created_at DESC LIMIT 1")
    check "it holds the first layers" 0 "$(q "SELECT ready_start FROM llm_layer_workers WHERE worker_id='$victim'")"
    docker kill "$P-${victim#ov-}" >/dev/null
    wait "$asking"
    answer "$DIR/llm/head.sse" >"$DIR/llm/head.txt"
    check "the answer goes on without a gap" "$(cat "$DIR/llm/whole.txt")" "$(cat "$DIR/llm/head.txt")"
    check "it was billed once" 1 "$(q "SELECT count(*) FROM llm_inference_requests WHERE request_id LIKE (SELECT request_id FROM llm_inference_requests ORDER BY created_at DESC LIMIT 1) || '%'")"
}

test_versions() {
    local dir=$DIR/versions
    [ -s "${HIVEMIND_E2E_MODEL_Q4:-}" ] || { echo "set HIVEMIND_E2E_MODEL_Q4 to a Q4_K_M GGUF of the model" >&2; exit 1; }
    mkdir -p "$dir"
    cp "$DIR"/llm/catalog.{secret,public} "$dir/" # the key Nodepool was started with
    make_catalog "$dir" "$HIVEMIND_E2E_ENGINE" 2 e2e-q8 Q8_0 "$HIVEMIND_E2E_MODEL" e2e-q4 Q4_K_M "$HIVEMIND_E2E_MODEL_Q4"
    publish_catalog "$dir"
    isolate
    echo "== a large and a small Worker may host either build of one model"
    local name
    for name in large little; do
        mkdir -p "$DIR/$name/models"
        cp -r "$dir/seed/." "$DIR/$name/models/"
    done
    llm_worker "$dir" large 90 e2e-q8,e2e-q4 --memory 4g "${isolation[@]}"
    llm_worker "$dir" little 90 e2e-q8,e2e-q4 --memory "${HIVEMIND_E2E_LITTLE_MEMORY:-1200m}" "${isolation[@]}"
    hosted() { [ "$(q "SELECT count(DISTINCT worker_id) FROM llm_worker_models WHERE worker_id IN ('ov-large','ov-little')")" = 2 ]; }
    wait_for 600 "both Workers to host a build" hosted
    q "SELECT * FROM llm_worker_models" | cut -c1-200
    local n model
    for n in large:e2e-q8:Q8_0 little:e2e-q4:Q4_K_M; do
        IFS=: read -r name model n <<<"$n"
        net -f -H "authorization: Bearer $(token 90)" -H 'content-type: application/json' \
            -d "{\"model\":\"$model\",\"temperature\":0,\"max_tokens\":16,\"messages\":[{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"Say hello.\"}]}]}" \
            http://master:8082/v1/chat/completions >"$dir/$name.json"
        check "the $name Worker answers with $n" "ov-$name $n" "$(json hivemind.worker_id <"$dir/$name.json") $(json hivemind.quantization <"$dir/$name.json")"
    done
}

test_answer_check() {
    local dir=$DIR/answers truth=$DIR/truth topic model stream n=0
    [ -s "${HIVEMIND_E2E_MODEL_Q2:-}" ] || { echo "set HIVEMIND_E2E_MODEL_Q2 to a Q2_K GGUF of the model" >&2; exit 1; }
    mkdir -p "$dir" "$truth" "$DIR/helper/models" "$DIR/judge/models"
    cp "$DIR"/llm/catalog.{secret,public} "$dir/" # the key Nodepool was started with
    cp "$DIR"/llm/catalog.{secret,public} "$truth/"
    # A Q2_K file whose header claims Q8_0. The verifier's own catalog names the real Q8_0 file under both ids.
    python3 -I - "$HIVEMIND_E2E_MODEL_Q2" "$dir/fake.gguf" <<'PY'
import struct, sys
data = bytearray(open(sys.argv[1], "rb").read())
at = data.index(b"general.file_type") + len(b"general.file_type")
assert struct.unpack_from("<I", data, at)[0] == 4, "not a u32"
struct.pack_into("<I", data, at + 4, 7)
open(sys.argv[2], "wb").write(data)
PY
    FAMILY="" make_catalog "$dir" "$HIVEMIND_E2E_ENGINE" 3 e2e-honest Q8_0 "$HIVEMIND_E2E_MODEL" e2e-cheat Q8_0 "$dir/fake.gguf"
    FAMILY="" make_catalog "$truth" "$HIVEMIND_E2E_ENGINE" 3 e2e-honest Q8_0 "$HIVEMIND_E2E_MODEL" e2e-cheat Q8_0 "$HIVEMIND_E2E_MODEL"
    publish_catalog "$dir"
    isolate
    echo "== a Worker that shares publicly, and the operator's verifier"
    cp -r "$dir/seed/." "$DIR/helper/models/"
    cp -r "$truth/seed/." "$DIR/judge/models/"
    llm_worker "$dir" helper 92 e2e-honest,e2e-cheat "${isolation[@]}"
    llm_worker "$truth" judge 91 e2e-honest,e2e-cheat "${isolation[@]}"
    share() {
        docker run --rm --label "$NET" --network "container:$P-helper" curlimages/curl:latest -sSf -H "authorization: Bearer $(token 92)" \
            -H 'content-type: application/json' -d '{"share_public_llm":true}' http://127.0.0.1:18080/api/sharing
    }
    wait_for 120 "the Worker to accept its settings" share
    hosted() { [ "$(q "SELECT count(*) FROM llm_worker_models WHERE state='loaded' AND (worker_id='ov-judge' OR worker_id='ov-helper' AND accepts_public)")" = 4 ]; }
    wait_for 600 "both Workers to host both models" hosted
    sleep 5 # each also announces a model it has just loaded
    for topic in "why the sky is blue" "how a bicycle stays upright" "what a hash table is" "how bread rises"; do
        for model in e2e-honest e2e-cheat; do
            n=$((n + 1))
            stream=$([ $((n % 4)) -lt 2 ] && echo true || echo false)
            # Half of them are streamed. All are sampled at a usual temperature.
            net -f --max-time 600 -o /dev/null -H "authorization: Bearer $(token 90)" -H 'content-type: application/json' \
                -d "{\"model\":\"$model\",\"stream\":$stream,\"temperature\":0.7,\"max_tokens\":160,\"messages\":[{\"role\":\"user\",\"content\":\"Explain $topic.\"}]}" \
                http://master:8082/v1/chat/completions
        done
    done
    judged() { [ "$(q "SELECT count(*) FROM llm_answer_checks")" = "$n" ]; }
    wait_for 600 "the answers to be checked" judged
    check "the honest answers" "consistent 4" "$(q "SELECT verdict||' '||count(*) FROM llm_answer_checks WHERE model_id='e2e-honest' GROUP BY verdict")"
    # One of its answers can fall into a loop the real model finds likely too.
    check "the cheaper build's answers are suspicious" t "$(q "SELECT count(*) >= 3 FROM llm_answer_checks WHERE model_id='e2e-cheat' AND verdict='suspicious'")"
    docker run --rm --label "$NET" --network "$NET" -v "$BIN_DIR:/hm:ro" -e HIVEMIND_ADMIN_TOKEN="$(token 91)" "$RUN_IMAGE" \
        /hm/hivemind-bin spot-check answers --nodepool http://nodepool:50051
}

case "${1:-}" in
up) up ;;
test) test_all ;;
test-unreached)
    api GET /api/balance "$(token 0)" >/dev/null # joins the overlay, should the Master have restarted
    test_unreached_worker
    ;;
test-shared-model) test_shared_model ;;
test-versions) test_versions ;;
test-answer-check) test_answer_check ;;
down) down ;;
*) echo "usage: $0 up|test|test-unreached|test-shared-model|test-versions|test-answer-check|down" >&2; exit 2 ;;
esac
