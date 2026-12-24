#!/usr/bin/env bash
# Run the MCP conformance suite against a local Hot server and the Hot client.
#
#   scripts/integration/mcp-conformance/run.sh                    # everything CI runs
#   scripts/integration/mcp-conformance/run.sh --scenario caching # one server scenario
#   scripts/integration/mcp-conformance/run.sh client             # only the client's sign-in
#   scripts/integration/mcp-conformance/run.sh client --scenario auth/scope-step-up
#
# HOT_BIN chooses the hot binary (default: target/debug/hot).
# MCP_CONFORMANCE_RESULTS keeps each scenario's checks in that directory.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
cd "$here/../../.."

hot_bin="${HOT_BIN:-./target/debug/hot}"
api_port="${MCP_CONFORMANCE_API_PORT:-46810}"
app_port="${MCP_CONFORMANCE_APP_PORT:-46811}"
url="http://localhost:$api_port/mcp/local/development/conformance"
state="$(mktemp -d "${TMPDIR:-/tmp}/mcp-conformance.XXXXXX")"
results="${MCP_CONFORMANCE_RESULTS:-$state/results}"
server_log="$state/server.log"
server_pid=""

cleanup() {
    status=$?
    if [ -n "$server_pid" ]; then
        # Draining workers can take minutes, and nothing here is worth keeping.
        kill -9 "$server_pid" 2>/dev/null || true
        wait "$server_pid" 2>/dev/null || true
    fi
    if [ "$status" -ne 0 ] && [ -s "$server_log" ]; then
        echo "--- last lines of the server log ---" >&2
        tail -n 60 "$server_log" >&2
    fi
    rm -rf "${state:?}"
}
trap cleanup EXIT

# Also after an update of the lock file.
installed="$here/node_modules/.installed-package-lock.json"
if ! cmp -s "$here/package-lock.json" "$installed"; then
    npm ci --prefix "$here" --ignore-scripts --no-audit --no-fund
    cp "$here/package-lock.json" "$installed"
fi

export MCP_CONFORMANCE_STATE="$state" MCP_CONFORMANCE_API_PORT="$api_port"

# How the hot.dev/mcp client signs in. The suite starts a server for each scenario.
client_suite() {
    "$here/node_modules/.bin/conformance" client --command "node $here/client/run.mjs $hot_bin" "$@"
}

client() {
    "$hot_bin" init -c "$here/client/hot.hot" >"$server_log" 2>&1
    if [ "$#" -gt 0 ]; then
        client_suite "$@"
        return
    fi
    client_suite --suite auth --spec-version 2026-07-28
    client_suite --suite auth --spec-version 2025-11-25
    client_suite --scenario auth/client-credentials-basic
    client_suite --scenario auth/2025-03-26-oauth-metadata-backcompat
    node "$here/client/refresh.mjs" "$hot_bin"
}

if [ "${1:-}" = client ]; then
    shift
    client "$@"
    exit
fi

conf=(-c scripts/integration/mcp-conformance/hot.hot)
"$hot_bin" init "${conf[@]}" >"$server_log" 2>&1
"$hot_bin" dev "${conf[@]}" --api.port "$api_port" --app.port "$app_port" >>"$server_log" 2>&1 &
server_pid=$!

# Ready once the service lists its tools: the deploy finished, not just the port.
list='{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
for attempt in $(seq 1 120); do
    if curl -sf -m 5 -H 'Content-Type: application/json' -d "$list" "$url" 2>/dev/null | grep -q test_simple_text; then
        break
    fi
    if ! kill -0 "$server_pid" 2>/dev/null || [ "$attempt" -eq 120 ]; then
        echo "The Hot server did not start serving $url" >&2
        exit 1
    fi
    sleep 1
done

suite() {
    "$here/node_modules/.bin/conformance" server --url "$url" --output-dir "$results" "$@"
}

if [ "$#" -gt 0 ]; then
    suite "$@"
    exit
fi

# An entry in an expected-failures file that starts passing fails the run, so
# the lists cannot go stale.
suite --suite all --spec-version 2026-07-28 --expected-failures "$here/expected-failures.2026-07-28.yml"
suite --suite all --spec-version 2025-11-25 --expected-failures "$here/expected-failures.2025-11-25.yml"

# Extensions are in no release's suite.
for scenario in capability-negotiation dispatch-and-envelope lifecycle mrtr-composition mrtr-input \
    request-headers request-state-removal required-task-error status-notifications wire-fields; do
    suite --scenario "tasks-$scenario"
done

client
