#!/usr/bin/env bash
# Tags the nodes that enrolled before tags existed, so that loading deploy/headscale/policy.hujson does not cut
# them off. Run on the Headscale host, then point `policy.path` at the policy file and restart Headscale.
#
#   HEADSCALE="docker compose exec -T headscale headscale" NODEPOOL_NODES="nodepool" \
#     bash scripts/apply-headscale-policy.sh [--apply]
#
# Without --apply it only prints what it would do. NODEPOOL_NODES lists the Nodepool hosts by node name; every
# other untagged node of the `nodepool` user is a client.
set -euo pipefail

HEADSCALE="${HEADSCALE:-headscale}"
NODEPOOL_NODES="${NODEPOOL_NODES:?set NODEPOOL_NODES to the Nodepool node names, space separated}"
APPLY="${1:-}"

${HEADSCALE} nodes list -o json | NODEPOOL_NODES="${NODEPOOL_NODES}" python3 -I -c '
import json, os, sys
nodepools = set(os.environ["NODEPOOL_NODES"].split())
nodes = json.load(sys.stdin)
names = {n.get("given_name") or n.get("name") for n in nodes}
missing = nodepools - names
if missing:
    sys.exit("no node named: " + ", ".join(sorted(missing)))
for n in nodes:
    if (n.get("user") or {}).get("name") != "nodepool":
        continue
    name = n.get("given_name") or n.get("name")
    tags = (n.get("forced_tags") or []) + (n.get("valid_tags") or []) + (n.get("tags") or [])
    if any(t in ("tag:hm-nodepool", "tag:hm-client") for t in tags):
        continue
    print(n["id"], "tag:hm-nodepool" if name in nodepools else "tag:hm-client", name)
' | while read -r id tag name; do
  echo "node ${id} (${name}) -> ${tag}"
  if [[ "${APPLY}" == "--apply" ]]; then
    ${HEADSCALE} nodes tag -i "${id}" -t "${tag}" </dev/null >/dev/null
  fi
done
