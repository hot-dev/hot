# MCP conformance

Runs the official [MCP conformance suite](https://github.com/modelcontextprotocol/conformance)
against a local `hot dev` server, for the current protocol (2026-07-28) and the
newest one that uses `initialize` (2025-11-25), and its scenarios for the Tasks
extension. Then it runs the suite's sign-in scenarios against the `hot.dev/mcp`
client. CI runs it all in the Hot Tests job.

```bash
cargo build --bin hot
scripts/integration/mcp-conformance/run.sh
```

Pass suite options to run something narrower:

```bash
scripts/integration/mcp-conformance/run.sh --scenario tools-call-with-progress --verbose
```

Only the client, or one of its scenarios:

```bash
scripts/integration/mcp-conformance/run.sh client
scripts/integration/mcp-conformance/run.sh client --scenario auth/scope-step-up
```

- `src/conformance.hot` has the tools the suite calls by name.
- `client/src/client.hot` is the client the suite runs. It plays the user too.
- `client/refresh.mjs` and `client/src/refresh.hot` test what the suite doesn't
  cover: refreshing, revoked and expired tokens, and several calls at once.
- `expected-failures.*.yml` list what Hot doesn't support, with the reason. A
  scenario on a list that starts to pass fails the run, so remove its line.
- `package.json` pins the suite. To move to a newer version, change it there,
  run `npm install --package-lock-only`, then update the tools and the lists.
