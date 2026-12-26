#!/usr/bin/env bash
# End-to-end run of the release docker-compose.yml (Linux, needs docker compose, openssl, python3, curl).
#   scripts/e2e-compose.sh up      build the release images and start the stack with three Workers
#   scripts/e2e-compose.sh test    submit real work through the published Master port and check it
#   scripts/e2e-compose.sh down    remove the containers and volumes this script made; images stay
# The stack has its own project name, volumes and host ports, so it never touches another one here.
# The two extra Workers are copies of the release Worker: a result needs replicas of different owners.
# Test only: throwaway keys and passwords, accounts inserted by SQL. No role joins an overlay.
set -euo pipefail
exec 3>&2 # reachable from inside wait_for, which silences its command

cd "$(dirname "$0")/.."
DIR=${HIVEMIND_COMPOSE_E2E_DIR:-/tmp/hivemind-compose-e2e}
P=hm-compose-e2e
PASS=e2e-password-123
API=http://127.0.0.1:56106

if [ -e "$DIR/env" ]; then . "$DIR/env"; fi
export POSTGRES_HOST_PORT=56101 REDIS_HOST_PORT=56102 NODEPOOL_GRPC_HOST_PORT=56103 TORRENT_TRACKER_HOST_PORT=56104 \
    TORRENT_SEED_HOST_PORT=56105 MASTER_HTTP_HOST_PORT=56106 WORKER_GRPC_HOST_PORT=56107 WORKER_CONTROL_HOST_PORT=56108 \
    MASTER_UI_HOST_PORT=56109 WORKER_UI_HOST_PORT=56110 SITE_HOST_PORT=56111 \
    VITE_API_BASE=$API VITE_WORKER_CONTROL_BASE=http://127.0.0.1:56108 \
    WORKER_NODEPOOL_USERNAME=dc1 WORKER_NODEPOOL_PASSWORD=$PASS
for name in $(grep -oE '\$\{[A-Z_]+VOLUME_NAME' docker-compose.yml | tr -d '${' | sort -u); do
    export "$name=$P-$(tr 'A-Z_' 'a-z-' <<<"$name")"
done

# /dev/null keeps a local .env out of the run.
dc() { docker compose --env-file /dev/null -p "$P" -f docker-compose.yml -f "$DIR/workers.yml" "$@"; }
q() { dc exec -T postgres psql -U hivemind -d hivemind -tAc "$1"; }
json() { python3 -I -c 'import json,sys
v=json.load(sys.stdin)
for k in sys.argv[1].split("."): v=v[int(k)] if isinstance(v,list) else v[k]
print(v)' "$1"; }
api() { # method, path, optional JSON body
    curl -sS -f --max-time 60 -X "$1" -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' ${3:+-d "$3"} "$API$2"
}
sign_in() {
    TOKEN=$(curl -sS -f --max-time 60 -H 'content-type: application/json' -d "{\"username\":\"dc0\",\"password\":\"$PASS\"}" "$API/api/login" | json token)
}
wait_for() { # seconds, description, command
    local end=$((SECONDS + $1)) what=$2
    shift 2
    until "$@" >/dev/null 2>&1; do
        if ((SECONDS >= end)); then
            echo "timed out waiting for $what" >&2
            exit 1
        fi
        sleep 1
    done
}
task_done() {
    case "$(q "SELECT status FROM tasks WHERE task_id='$1'")" in
    COMPLETED) ;;
    FAILED | CANCELLED)
        echo "FAIL task $1: $(q "SELECT status, status_message FROM tasks WHERE task_id='$1'")" >&3
        exit 1
        ;;
    *) return 1 ;;
    esac
}
check() { # description, expected, actual
    [ "$2" = "$3" ] || { echo "FAIL $1: expected '$2', got '$3'" >&2; exit 1; }
    echo "ok   $1"
}
online() { [ "$(q "SELECT count(*) FROM worker_nodes WHERE last_heartbeat > NOW() - INTERVAL '30 seconds'")" = 3 ]; }

up() {
    [ -e "$DIR" ] && { echo "$DIR exists; run '$0 down' first" >&2; exit 1; }
    (umask 077 && mkdir -p "$DIR")
    openssl genpkey -algorithm ed25519 -out "$DIR/exec.key" 2>/dev/null
    openssl pkey -in "$DIR/exec.key" -pubout -out "$DIR/exec.pub"
    cat >"$DIR/env" <<ENV
export JWT_SECRET=$(openssl rand -hex 32) POSTGRES_PASSWORD=$(openssl rand -hex 16)
export WORKER_EXECUTION_PRIVATE_KEY_PEM="\$(cat "$DIR/exec.key")" WORKER_EXECUTION_PUBLIC_KEY_PEM="\$(cat "$DIR/exec.pub")"
ENV
    . "$DIR/env"
    {
        echo "services:"
        for n in 2 3; do
            cat <<YAML
  worker$n:
    extends: { file: $PWD/docker-compose.yml, service: worker }
    environment: { WORKER_NODEPOOL_USERNAME: dc$n, WORKER_ADVERTISE_ADDR: "worker$n:50053" }
    ports: !reset []
    volumes: !override [ "worker$n-state:/var/lib/hivemind/worker-state" ]
YAML
        done
        echo "volumes: { worker2-state: {}, worker3-state: {} }"
    } >"$DIR/workers.yml"
    if [ -z "${HIVEMIND_E2E_SKIP_BUILD:-}" ]; then
        dc build nodepool # the other roles reuse its layers
        dc build
    fi
    dc up -d --wait nodepool
    q "CREATE EXTENSION IF NOT EXISTS pgcrypto" >/dev/null
    q "INSERT INTO users (username,password_hash,balance,email,email_verified_at) SELECT 'dc'||n, crypt('$PASS', gen_salt('bf',6)), CASE WHEN n=0 THEN 1000000 ELSE 0 END, 'dc'||n||'@example.com', NOW() FROM generate_series(0,3) n" >/dev/null
    dc up -d
    wait_for 120 "three Workers" online
    q "UPDATE worker_nodes SET registered_at = NOW() - INTERVAL '2 days'" >/dev/null
    dc ps -a --format '{{.Service}} {{.Status}}'
}

allowed_origin() { # port, origin
    curl -s -o /dev/null -D - --max-time 20 -H "Origin: $2" "http://127.0.0.1:$1/api/startup-status" |
        tr -d '\r' | awk -F': ' 'tolower($1) == "access-control-allow-origin" {print $2}'
}

run_task() { # task id: a sum over its input
    api POST /api/tasks "{\"task_id\":\"$1\",\"runtime\":\"hcode\",\"task_source\":\"return get(input, \\\"x\\\") * 2;\",\"torrent\":\"{\\\"x\\\":21}\",\"max_cpt\":1000}" >/dev/null
    wait_for 120 "task $1" task_done "$1"
    check "task $1 returned the result" 42 "$(q "SELECT output FROM tasks WHERE task_id='$1'")"
}

test_all() {
    local id=t$RANDOM url
    for url in 56106/health 56108/api/worker-info 56109/ 56110/ 56111/; do
        check "port $url answers" 200 "$(curl -s -o /dev/null -w '%{http_code}' --max-time 20 "http://127.0.0.1:$url")"
    done
    # port of the API, port of its UI
    for url in "56106 56109" "56108 56110"; do
        set -- $url
        for host in localhost 127.0.0.1; do
            check "the UI at $host:$2 may read its API" "http://$host:$2" "$(allowed_origin "$1" "http://$host:$2")"
        done
        check "another website may not read port $1" "" "$(allowed_origin "$1" http://evil.example)"
    done
    sign_in
    echo "== a task through the published Master port"
    run_task "$id"
    check "the charge is settled" t \
        "$(q "SELECT count(*) = 1 AND bool_and(state = 'settled' AND charged_amount_cpt > 0) FROM managed_consensus_usage_holds WHERE task_id='$id'")"
    check "the submitter paid" t "$(q "SELECT balance < 1000000 FROM users WHERE username='dc0'")"
    check "Workers earned" t "$(q "SELECT SUM(balance) > 0 FROM users WHERE username IN ('dc1','dc2','dc3')")"

    echo "== a task with an input file"
    python3 -I - "$DIR/a.safetensors" <<'PY'
import json, struct, sys
head = json.dumps({"x": {"dtype": "F32", "shape": [3], "data_offsets": [0, 12]}}).encode()
head += b" " * (-len(head) % 8)
open(sys.argv[1], "wb").write(struct.pack("<Q", len(head)) + head + struct.pack("<3f", 1, 2, 4))
PY
    echo 'return tolist(load_tensor("a", "x") * 2.0);' >"$DIR/double.hc"
    dc exec -T master sh -c 'cat >/tmp/a.safetensors' <"$DIR/a.safetensors"
    dc exec -T master sh -c 'cat >/tmp/double.hc' <"$DIR/double.hc"
    id=f$RANDOM
    dc exec -T master /app/hivemind-bin submit /tmp/double.hc --api http://127.0.0.1:8082 --username dc0 --password "$PASS" \
        --task-id "$id" --max-cpt 100000 --p2p off --artifact a=/tmp/a.safetensors --input '{}'
    wait_for 120 "task $id" task_done "$id"
    check "the program read the file" "[2.0,4.0,8.0]" "$(q "SELECT output FROM tasks WHERE task_id='$id'")"
    gone() { [ "$(q "SELECT count(*) FROM general_compute_artifact_chunks")" = 0 ]; }
    # Replicas still stopping may read it for ten minutes, so make the task older instead of waiting.
    q "UPDATE tasks SET completed_at = completed_at - INTERVAL '11 minutes' WHERE task_id='$id'" >/dev/null
    wait_for 60 "Nodepool to delete the file" gone
    echo "ok   Nodepool deleted the staged file"

    echo "== a pipeline"
    local pipeline
    pipeline=$(api POST /api/pipelines '{"name":"compose","replica_count":3,"nodes":[
        {"node_id":"a","source":"return 5;","max_cpt":1000},
        {"node_id":"b","source":"return get(get(input, \"deps\"), \"a\") + 1;","depends_on":["a"],"max_cpt":1000}]}' | json pipeline_id)
    finished() { api GET "/api/jobs/$pipeline/items" >"$DIR/items.json" && [ "$(json items.1.state <"$DIR/items.json")" = completed ]; }
    wait_for 120 "pipeline $pipeline" finished
    check "the last node used the first result" 6 "$(json items.1.output_preview <"$DIR/items.json")"

    echo "== the stack is stopped and started again"
    local before
    before=$(q "SELECT count(*) FROM tasks WHERE status='COMPLETED'")
    dc stop
    dc up -d --wait nodepool
    dc up -d
    check "finished tasks are kept" "$before" "$(q "SELECT count(*) FROM tasks WHERE status='COMPLETED'")"
    fresh() { [ "$(q "SELECT count(*) FROM worker_nodes WHERE last_heartbeat > NOW() - INTERVAL '10 seconds'")" = 3 ]; }
    wait_for 120 "the three Workers to return" fresh
    wait_for 60 Master sign_in
    sign_in
    check "no Worker registered twice" 3 "$(q "SELECT count(*) FROM worker_nodes")"
    run_task "s$RANDOM"
    check "no service restarted by itself" 0 \
        "$(dc ps -aq | xargs docker inspect -f '{{.RestartCount}}' | awk '{n+=$1} END {print n}')"
    echo "all checks passed"
}

down() {
    [ -e "$DIR/workers.yml" ] && dc down --volumes --remove-orphans
    rm -rf "$DIR"
    echo "stopped and cleaned"
}

case "${1:-}" in
up) up ;;
test) test_all ;;
down) down ;;
*)
    grep '^#   ' "$0"
    exit 2
    ;;
esac
