#!/usr/bin/env bash
# Local end-to-end run of sealed output storage (Linux, needs docker, cargo, protoc, openssl, curl).
#   scripts/local-e2e-outputs.sh up     build, start 1 Nodepool + 1 Master + 6 Workers, run the whole flow
#   scripts/local-e2e-outputs.sh play   start the website, Master UI and Worker UI to use it like a new user
#   scripts/local-e2e-outputs.sh down   stop everything this script started and delete its data
# Test only: throwaway database, fixed passwords, accounts inserted by SQL.
set -euo pipefail

REPO=$(cd "$(dirname "$0")/.." && pwd)
DIR=${HIVEMIND_E2E_DIR:-/tmp/hivemind-local-e2e}
PG=hivemind-local-e2e-pg
REDIS=hivemind-local-e2e-redis
BIN=$REPO/hivemind-rs/target/debug/hivemind-bin
API=http://127.0.0.1:8082
PASS=e2e-password-123

q() { docker exec "$PG" psql -U hivemind -d hivemind -tAc "$1"; }

wait_for() { # seconds, description, command
    local end=$((SECONDS + $1)) what=$2
    shift 2
    until "$@" >/dev/null 2>&1; do
        if ((SECONDS >= end)); then
            echo "timed out waiting for $what; logs are in $DIR" >&2
            exit 1
        fi
        sleep 1
    done
}

listening() { ss -ltn | grep -q ":$1 "; }
workers_registered() { [ "$(q 'SELECT count(*) FROM worker_nodes')" = "$1" ]; }
task_done() { case "$(q "SELECT status FROM tasks WHERE task_id='$1'")" in COMPLETED) ;; FAILED) echo "task $1 failed" >&2; exit 1 ;; *) return 1 ;; esac; }

down() {
    if [ -d "$DIR" ]; then
        for f in "$DIR"/*.pid; do
            [ -f "$f" ] && { kill -- "-$(cat "$f")" 2>/dev/null || kill "$(cat "$f")" 2>/dev/null; } || true
        done
        rm -rf "$DIR"
    fi
    docker rm -f "$PG" "$REDIS" >/dev/null 2>&1 || true
    echo "stopped and cleaned"
}

start() { # name, role, extra env...
    local name=$1 role=$2
    shift 2
    mkdir -p "$DIR/$name"
    (
        cd "$DIR/$name"
        exec env HOME="$DIR/$name" XDG_STATE_HOME="$DIR/$name/state" XDG_CONFIG_HOME="$DIR/$name/config" \
            DATABASE_URL=postgres://hivemind:e2e@127.0.0.1:55499/hivemind REDIS_URL=redis://127.0.0.1:56379 \
            JWT_SECRET=local-e2e-only-secret-0123456789abcdef \
            WORKER_EXECUTION_PRIVATE_KEY_PEM="$(cat "$DIR/exec.key")" \
            WORKER_EXECUTION_PUBLIC_KEY_PEM="$(cat "$DIR/exec.pub")" \
            NODEPOOL_GRPC_ADDR=127.0.0.1:50051 MASTER_HTTP_ADDR=127.0.0.1:8082 \
            MAIL_TRANSPORT=file MAIL_OUTBOX_DIR="$DIR/mail" PUBLIC_SITE_URL=http://localhost:8081 RUST_LOG=info \
            WEBSITE_API_BASE=http://localhost:8081 \
            TORRENT_TRACKER_LISTEN_ADDR=127.0.0.1:56969 TORRENT_SEED_LISTEN_ADDR=127.0.0.1:56881 \
            "$@" "$BIN" "$role" >"$DIR/$name.log" 2>&1
    ) &
    echo $! >"$DIR/$name.pid"
}

cli() { HOME="$DIR/cli" RUST_LOG=warn "$BIN" "$@"; }

# Database, Nodepool, Master and N Workers that sign in by themselves. Extra arguments are
# further ports that must be free.
cluster() {
    local workers=$1
    for tool in docker cargo openssl curl ss; do
        command -v "$tool" >/dev/null || { echo "missing tool: $tool" >&2; exit 1; }
    done
    [ -n "${PROTOC:-}" ] || command -v protoc >/dev/null ||
        { echo "missing protoc: sudo apt install protobuf-compiler libprotobuf-dev" >&2; exit 1; }
    [ -e "$DIR" ] && { echo "$DIR exists; run '$0 down' first" >&2; exit 1; }
    for port in 50051 8082 55499 56379 56969 56881 50061 50062 50063 50064 50065 50066 "${@:2}"; do
        ! listening "$port" || { echo "port $port is already in use" >&2; exit 1; }
    done
    # Workers may not advertise loopback, so they use the docker bridge address of this host.
    local bridge
    bridge=$(docker network inspect bridge -f '{{(index .IPAM.Config 0).Gateway}}')

    echo "== build"
    (cd "$REPO/hivemind-rs" && cargo build -p hivemind-bin --bin hivemind-bin)

    echo "== start database, Nodepool, Master, $workers Workers"
    mkdir -p "$DIR/cli"
    openssl genpkey -algorithm ed25519 -out "$DIR/exec.key"
    openssl pkey -in "$DIR/exec.key" -pubout -out "$DIR/exec.pub"
    docker run -d --name "$PG" -p 127.0.0.1:55499:5432 -e POSTGRES_USER=hivemind \
        -e POSTGRES_PASSWORD=e2e -e POSTGRES_DB=hivemind postgres:16 >/dev/null
    docker run -d --name "$REDIS" -p 127.0.0.1:56379:6379 redis:7 >/dev/null
    # -h 127.0.0.1 skips the temporary socket-only server the image runs while initialising.
    wait_for 60 postgres docker exec "$PG" pg_isready -h 127.0.0.1 -U hivemind
    start nodepool nodepool
    wait_for 120 Nodepool listening 50051
    start master master
    wait_for 60 Master curl -sf "$API/health"

    # Users 1-6 run the Workers; user 7 submits tasks.
    q "CREATE EXTENSION IF NOT EXISTS pgcrypto" >/dev/null
    q "INSERT INTO users (username,password_hash,balance,email,email_verified_at) SELECT 'e2euser'||n, crypt('$PASS', gen_salt('bf',6)), CASE WHEN n=7 THEN 1000000 ELSE 0 END, 'e2euser'||n||'@example.com', NOW() FROM generate_series(1,7) n" >/dev/null
    local n
    for n in $(seq 1 "$workers"); do
        start "worker$n" worker WORKER_ID="e2e-worker-$n" \
            WORKER_NODEPOOL_USERNAME="e2euser$n" WORKER_NODEPOOL_PASSWORD="$PASS" \
            WORKER_GRPC_ADDR="$bridge:$((50060 + n))" WORKER_ADVERTISE_ADDR="$bridge:$((50060 + n))" \
            WORKER_CONTROL_HTTP_ADDR="127.0.0.1:$((18090 + n))"
    done
    wait_for 120 "$workers Workers" workers_registered "$workers"
    # A Worker only stores shards after 24 hours; pretend these registered two days ago.
    q "UPDATE worker_nodes SET registered_at = NOW() - INTERVAL '2 days'" >/dev/null
}

up() {
    cluster 6
    printf '%s\n' 'let t = tensor([[1.5, 2.0], [3.0, 4.0]]);' 'let n = save_tensor("out", t);' 'return n;' >"$DIR/program.hc"
    printf '%s\n' 'let t = load_tensor("w", "out");' 'let n = save_tensor("out", t);' 'return tolist(t);' >"$DIR/downstream.hc"
    local login=(--api "$API" --username e2euser7 --password "$PASS")
    local submit=(--input '{"x":1}' --max-cpt 10000 --output-key "$DIR/owner.key" --output-days 1)

    echo "== keygen, submit, fetch"
    cli output keygen "$DIR/owner.key"
    cli submit "$DIR/program.hc" "${login[@]}" --task-id demo-1 "${submit[@]}"
    wait_for 180 "task demo-1" task_done demo-1
    cli output fetch demo-1 out --key "$DIR/owner.key" --out "$DIR/out.safetensors" "${login[@]}"

    echo "== second task reads the first task's output"
    cli submit "$DIR/downstream.hc" "${login[@]}" --task-id demo-2 "${submit[@]}" --from-output w=demo-1/out
    wait_for 180 "task demo-2" task_done demo-2
    cli output fetch demo-2 out --key "$DIR/owner.key" --out "$DIR/copy.safetensors" "${login[@]}"
    cmp "$DIR/out.safetensors" "$DIR/copy.safetensors"

    cat <<EOF

== PASS: both tasks completed and the two outputs are identical. The cluster is still running.

Try it yourself (fetch only works once the task has completed; if it says PENDING, wait a few seconds and repeat):
  cd $DIR
  HOME=$DIR/cli $BIN submit program.hc --api $API --username e2euser7 --password $PASS \\
      --task-id my-1 --input '{"x":1}' --max-cpt 10000 --output-key owner.key --output-days 1
  HOME=$DIR/cli $BIN output fetch my-1 out --key owner.key --out my.safetensors \\
      --api $API --username e2euser7 --password $PASS

Which Workers hold the shards:
  docker exec $PG psql -U hivemind -d hivemind -c "SELECT o.task_id, s.shard_index, s.worker_id, s.state FROM output_shards s JOIN output_objects o ON o.id=s.object_id ORDER BY 1,2"
Kill one Worker:  kill \$(cat $DIR/worker1.pid)
Logs: $DIR/*.log
Stop and delete everything: $0 down
EOF
}

ui() { # name, directory, environment and command
    local name=$1 dir=$2
    shift 2
    (cd "$REPO/$dir" && exec setsid env "$@" >"$DIR/$name.log" 2>&1) &
    echo $! >"$DIR/$name.pid"
}

play() {
    local d port bridge
    for d in frontend frontend/bff frontend/master-ui frontend/worker-ui; do
        [ -d "$REPO/$d/node_modules" ] || { echo "run 'npm install' in $d first" >&2; exit 1; }
    done
    if [ -z "${HIVEMIND_E2E_SKIP_WEB_BUILD:-}" ]; then
        echo "== build the website (10 minutes or more on a slow drive; HIVEMIND_E2E_SKIP_WEB_BUILD=1 reuses frontend/out)"
        (cd "$REPO/frontend" && npm run build >/dev/null)
    fi
    cluster 5 3100 3101 3102 3000 3001 8081 18080
    echo "== start website backend, website, Master UI, Worker UI, your own Worker"
    # The captcha secret is Cloudflare's published always-pass test value (needs internet).
    local secret=local-only-proxy-secret-0123456789abcdef
    ui website frontend/bff HOST=127.0.0.1 PORT=3100 PROXY_SHARED_SECRET="$secret" \
        TURNSTILE_SECRET_KEY=1x0000000000000000000000000000000AA \
        WEBSITE_PROTO_PATH="$REPO/proto/hivemind.proto" \
        WEBSITE_NODEPOOL_GRPC_ADDR=127.0.0.1:50051 node server.mjs
    # "next dev" compiles far too slowly on some drives, so serve the static export.
    ui site frontend API_ORIGIN=http://127.0.0.1:3100 PROXY_SHARED_SECRET="$secret" \
        node scripts/serve-static-export.mjs --directory out --port 3102
    # As on the public site, enrollment and VPN requests go to the Rust website service and
    # everything else to the site and its account backend.
    start enroll website WEBSITE_HTTP_ADDR=127.0.0.1:3101 WEBSITE_NODEPOOL_GRPC_ADDR=127.0.0.1:50051
    cat >"$DIR/router.mjs" <<'ROUTER'
import http from 'node:http';
http.createServer((req, res) => {
  const port = /^\/api\/(enrollment|vpn)\//.test(req.url) ? 3101 : 3102;
  const up = http.request({ host: '127.0.0.1', port, path: req.url, method: req.method, headers: req.headers },
    (r) => { res.writeHead(r.statusCode, r.headers); r.pipe(res); });
  up.on('error', () => { res.writeHead(502); res.end(); });
  req.pipe(up);
}).listen(8081, 'localhost');
ROUTER
    ui router . node "$DIR/router.mjs"
    ui master-ui frontend/master-ui VITE_API_BASE="$API" npx vite --port 3000 --strictPort
    ui worker-ui frontend/worker-ui VITE_WORKER_CONTROL_BASE=http://127.0.0.1:18080 npx vite --port 3001 --strictPort
    bridge=$(docker network inspect bridge -f '{{(index .IPAM.Config 0).Gateway}}')
    start myworker worker WORKER_ID=my-worker \
        WORKER_GRPC_ADDR="$bridge:50066" WORKER_ADVERTISE_ADDR="$bridge:50066" \
        WORKER_CONTROL_HTTP_ADDR=127.0.0.1:18080
    for port in 3100 3101 3102 8081 3000 3001 18080; do
        wait_for 120 "port $port" listening "$port"
    done
    # The Worker's control API answers 503 until it has finished starting.
    wait_for 120 "your Worker" curl -sf http://127.0.0.1:18080/api/auth/status
    cat <<EOF

Ready. Use it like a new user:
  1. Website (register an account):  http://localhost:8081
  2. Master UI (submit a task):      http://localhost:3000
  3. Worker UI (share your machine): http://localhost:3001
The 5 Workers already running stand in for other people's machines.

Verification mail is not sent; open the link from: grep -ho 'http[^ ]*verify-email[^ ]*' $DIR/mail/*.eml
Master UI and Worker UI sign in through the website: press the button there, sign in, approve.
Verifying your email grants 1000 CPT, so keep a task's maximum charge below that. For more,
sign in to the website as e2euser7 / $PASS (a "friend" with 1000000 CPT) and transfer.
Stop and delete everything: $0 down
EOF
}

case "${1:-}" in
    up) up ;;
    play) play ;;
    down) down ;;
    *) echo "usage: $0 up|play|down" >&2; exit 2 ;;
esac
