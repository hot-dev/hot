// The client command of the conformance suite: node run.mjs <hot binary> <server URL>
// Runs client.hot with a new database, and with a callback address that answers
// with its query, where an app would have a page.
import { spawn } from 'node:child_process';
import { copyFileSync } from 'node:fs';
import { createServer } from 'node:http';

const [hot, server] = process.argv.slice(2);
const state = process.env.MCP_CONFORMANCE_STATE;
const callback = createServer((request, reply) => {
  reply.setHeader('content-type', 'application/json');
  reply.end(JSON.stringify(Object.fromEntries(new URL(request.url, 'http://localhost').searchParams)));
});
callback.listen(0, '127.0.0.1', () => {
  const db = `${state}/client-${process.pid}.db`;
  copyFileSync(`${state}/client.db`, db);
  const conf = 'scripts/integration/mcp-conformance/client/hot.hot';
  const client = spawn(hot, ['eval', '-c', conf, '--db.uri', `sqlite:${db}`, '::mcp-conformance::client/main()'], {
    stdio: 'inherit',
    env: {
      ...process.env,
      MCP_CONFORMANCE_SERVER: server,
      MCP_CONFORMANCE_CALLBACK: `http://localhost:${callback.address().port}/callback`,
    },
  });
  client.on('exit', (code) => process.exit(code ?? 1));
});
