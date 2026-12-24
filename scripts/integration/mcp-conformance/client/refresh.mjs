// What the suite doesn't cover: how the client keeps a sign-in going.
//   node refresh.mjs <hot binary>
// One small server is the MCP server, its authorization server and the app's
// callback address, and runs src/refresh.hot against itself. Refresh tokens
// work once; GET /log lists the requests, and POST /set changes `state`.
import { spawn } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { copyFileSync } from 'node:fs';
import { createServer } from 'node:http';

const access = new Map(), refresh = new Map(), codes = new Map();
// delay: before a token answer. failure: its status. hidden: only a 401 says
// where the metadata is. most: the scopes that are given, whatever is asked.
// moved: the new address of a path, for a 307.
const state = { delay: 0, failure: null, hidden: false, most: null, moved: null };
const errors = { 400: 'invalid_grant', 401: 'invalid_client', 503: 'server_error' };
let log = [], base;

const body = async (request) => { let text = ''; for await (const part of request) text += part; return text; };

function grant(form) {
  const type = form.get('grant_type');
  if (type === 'client_credentials') return form.get('scope') ?? 'read';
  if (type === 'refresh_token') {
    const scope = refresh.get(form.get('refresh_token'));
    refresh.delete(form.get('refresh_token'));
    return scope;
  }
  const code = codes.get(form.get('code'));
  codes.delete(form.get('code'));
  const verified = createHash('sha256').update(form.get('code_verifier')).digest('base64url') === code?.code_challenge;
  return verified ? code.scope : undefined;
}

const server = createServer(async (request, reply) => {
  const url = new URL(request.url, base), text = await body(request);
  const json = (status, value, headers = {}) => {
    reply.writeHead(status, { 'content-type': 'application/json', ...headers });
    reply.end(JSON.stringify(value));
  };
  const moved = state.moved?.[url.pathname];
  if (moved) {
    log.push(`redirect ${url.pathname}`);
    return json(307, {}, { location: moved });
  }
  switch (url.pathname) {
    case '/elsewhere': log.push('elsewhere'); return json(200, {});
    case '/log': { const seen = log; log = []; return json(200, seen); }
    case '/set': {
      const { revoke, ...changes } = JSON.parse(text);
      if (revoke) access.clear();
      return json(200, Object.assign(state, changes));
    }
    case '/callback': return json(200, Object.fromEntries(url.searchParams));
    case '/.well-known/oauth-protected-resource/mcp':
      if (state.hidden) return json(404, {});
    // falls through
    case '/hidden-metadata':
      return json(200, { resource: `${base}/mcp`, authorization_servers: [base], scopes_supported: ['read'] });
    case '/.well-known/oauth-authorization-server':
      return json(200, {
        issuer: base, authorization_endpoint: `${base}/authorize`, token_endpoint: `${base}/token`,
        registration_endpoint: `${base}/register`, code_challenge_methods_supported: ['S256'],
      });
    case '/register': log.push('register'); return json(201, { client_id: randomUUID(), client_secret: 'test-secret' });
    case '/authorize': {
      const asked = Object.fromEntries(url.searchParams), code = randomUUID(), back = new URL(asked.redirect_uri);
      codes.set(code, asked);
      back.search = new URLSearchParams({ code, state: asked.state });
      log.push(`authorize ${asked.scope}`);
      reply.writeHead(302, { location: back.href });
      return reply.end();
    }
    case '/token': {
      const form = new URLSearchParams(text);
      log.push(form.get('grant_type'));
      if (state.delay) await new Promise((done) => setTimeout(done, state.delay));
      if (state.failure) return json(state.failure, { error: errors[state.failure] });
      const asked = grant(form), scope = state.most ? asked?.split(' ').filter((one) => state.most.includes(one)).join(' ') : asked;
      if (!scope) return json(400, { error: 'invalid_grant', error_description: 'unknown or used' });
      const token = { access_token: randomUUID(), refresh_token: randomUUID(), expires_in: 3600, scope };
      access.set(token.access_token, scope.split(' '));
      refresh.set(token.refresh_token, scope);
      return json(200, token);
    }
    case '/mcp': {
      const { id, method } = JSON.parse(text);
      const scopes = access.get(request.headers.authorization?.slice('Bearer '.length));
      const result = (value) => json(200, { jsonrpc: '2.0', id, result: { resultType: 'complete', ...value } });
      const where = state.hidden ? ` resource_metadata="${base}/hidden-metadata"` : '';
      if (!scopes) return json(401, {}, { 'www-authenticate': `Bearer${where}` });
      if (method === 'tools/list') return result({ tools: [{ name: 'save', inputSchema: { type: 'object' } }] });
      if (method === 'tools/call' && !scopes.includes('write'))
        return json(403, {}, { 'www-authenticate': 'Bearer error="insufficient_scope", scope="write"' });
      if (method === 'tools/call') {
        const message = { jsonrpc: '2.0', id, result: { resultType: 'complete', content: [{ type: 'text', text: 'saved' }] } };
        reply.writeHead(200, { 'content-type': 'text/event-stream' });
        return reply.end(`event: message\ndata: ${JSON.stringify(message)}\n\n`);
      }
      return result({ supportedVersions: ['2026-07-28'], serverInfo: { name: 'test', version: '1' }, capabilities: { tools: {} } });
    }
    default: return json(404, {});
  }
});

server.listen(0, '127.0.0.1', () => {
  base = `http://localhost:${server.address().port}`;
  const dir = process.env.MCP_CONFORMANCE_STATE, db = `${dir}/refresh-${process.pid}.db`;
  copyFileSync(`${dir}/client.db`, db);
  const conf = 'scripts/integration/mcp-conformance/client/hot.hot';
  const client = spawn(process.argv[2], ['eval', '-c', conf, '--db.uri', `sqlite:${db}`, '::mcp-conformance::refresh/main()'], {
    stdio: 'inherit',
    env: { ...process.env, MCP_REFRESH_SERVER: base },
  });
  client.on('exit', (code) => process.exit(code ?? 1));
});
