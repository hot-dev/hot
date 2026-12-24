# MCP conformance

Runs the official [MCP conformance suite](https://github.com/modelcontextprotocol/conformance)
against a local `hot dev` server, for the current protocol (2026-07-28) and the
newest one that uses `initialize` (2025-11-25), and its scenarios for the Tasks
extension. CI runs it in the Hot Tests job.

```bash
cargo build --bin hot
scripts/integration/mcp-conformance/run.sh
```

Pass suite options to run something narrower:

```bash
scripts/integration/mcp-conformance/run.sh --scenario tools-call-with-progress --verbose
```

- `src/conformance.hot` has the tools the suite calls by name.
- `expected-failures.*.yml` list what Hot doesn't support, with the reason. A
  scenario on a list that starts to pass fails the run, so remove its line.
- `package.json` pins the suite. To move to a newer version, change it there,
  run `npm install --package-lock-only`, then update the tools and the lists.
