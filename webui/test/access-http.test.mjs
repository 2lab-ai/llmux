// Real WebUI HTTP requests against a private issuer, daemon and temporary config.
import test from 'node:test';
import { runInNewContext } from 'node:vm';
import { installHelper } from './fixtures/remote-login.mjs';
import assert from 'node:assert/strict';
import http from 'node:http';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const owner = { email: 'owner@example.test', subject: 'U1' };
const member = { email: 'member@example.test', role: 'member' };
const manager = { email: 'lead@example.test', subject: 'U3', role: 'account_manager' };
const initial = { version: 1, revision: 0, admins: [owner], grants: [member, manager] };
const sid = '11111111-1111-1111-1111-111111111111';
const sid2 = '22222222-2222-2222-2222-222222222222';
const canary = 'PRIVATE_MARKER';
const tokenOf = (name) => 'test-' + name;
const me = (subject, email, provider = 'google', isAdmin = false) =>
  ({ user: { slackUserId: subject, email, name: subject, provider }, isAdmin, csrfToken: 'upstream-only' });
const server = fileURLToPath(new URL('../server.mjs', import.meta.url));

function dashboard() {
  const now = Date.now(), day = Math.floor(now / 86400000), hour = Math.floor(now / 3600000);
  const uid = session_id => JSON.stringify({ session_id, device_id: canary });
  return {
    guarded_writes: true,
    accounts: [{ name: 'seat', revision:'x'.repeat(43), type: 'oauth', paused: false, pool: 'shared', healthy: true, status: 'ok' }],
    pools: [{ name: 'shared', members: ['seat'] }], config_path: canary, session_labels: { [uid(sid)]: canary },
    client_keys: [{ id: canary, name: canary, email: 'secret@example.test' }],
    activity: {
      completed: [
        { id: 10, kind: 'request', msg_kind: 'user', user_id: uid(sid), at_ms: now - 500, tenant: canary,
          status: 400, excerpt: canary, model: canary, account: canary, client_name: canary },
        { id: 11, kind: 'request', user_id: uid('"><svg onload=INJECTION()>'), at_ms: now, status: 200 },
      ],
      in_flight: [{ user_id: uid(sid2), started_at_ms: now, tenant: 'another-private-tenant', excerpt: canary }],
    },
    calendar_day: day + 1, daily_usage: [{ day: day - 80 }, { day: day - 91 }], daily_perf: [{ day: day - 80 }, { day: day - 91 }],
    usage_stats: [{ gran: 'hour', bucket: hour - 60 }, { gran: 'day', bucket: day - 80 }, { gran: 'hour', bucket: hour - 75 }],
    windowed: [{ requests: 4 }], logs: [
      ...Array.from({ length: 111 }, () => ({ level: 'INFO', text: 'healthy' })),
      { level: 'WARN', text: 'Authorization: Bearer raw-secret', private: canary },
      { level: 'WARN', text: 'api_key=raw-secret' },
      { level: 'INFO', text: 'ok <script>alert(1)</script> proxy-key-for-tests' },
    ],
  };
}

async function fixture(t, { local = false, explicit = true, remoteLogin = false, publicOrigin } = {}) {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'llmux-access-'));
  const config = path.join(home, 'config.json'), file = config + '.web-access.json';
  const write = doc => fs.writeFileSync(file, JSON.stringify(doc), { mode: 0o600 });
  if (explicit) write(initial);
  const helper = path.join(home,'helper');
  if (remoteLogin) await installHelper(helper);
  fs.writeFileSync(config, JSON.stringify({ proxy: { api_key: 'proxy-key-for-tests' } }));
  fs.mkdirSync(path.join(home, 'ui')); fs.writeFileSync(path.join(home, 'ui', 'resource-picker.js'), 'export default 1');
  const identities = {
    owner: me('U1', owner.email, 'google', true),
    another: me('U4', 'other@example.test', 'google', true),
    member: me('U2', '  MEMBER@example.test '),
    slack: me('U5', member.email, 'slack'),
    manager: me('U3', 'slack-placeholder', 'slack'),
    spoof: me('U7', manager.email), bad: me('U1', owner.email, 'google', 'true'),
    unlisted: me('U8', 'nobody@example.test'),
    anonymous: { user: null, isAdmin: true },
  };
  const state = { home, config, file, write, identities, calls: [], dashboard: dashboard(), output: '' };
  const service = http.createServer(async (req, res) => {
    const url = new URL(req.url, 'http://localhost');
    const json = (status, body) => { res.writeHead(status, { 'content-type': 'application/json' }); res.end(JSON.stringify(body)); };
    if (url.pathname === '/auth/me') {
      const key = req.headers.cookie?.split('soma_dash_token=test-')[1];
      await state.onAuth?.(key);
      if (state.unavailableOnce) {
        state.unavailableOnce=false;
        return json(503,{error:canary});
      }
      if (key === 'down') return json(500, { error: canary });
      return identities[key] ? json(200, identities[key]) : json(401, {});
    }
    state.calls.push(req.url);
    await state.onDaemon?.(url.pathname, req.method);
    if (req.headers['x-api-key'] !== 'proxy-key-for-tests') return json(401, {});
    if (url.pathname === '/llmux/keys') return json(200, { keys: state.keys || [], guarded_writes:true });
    if (url.pathname === '/llmux/keys/pools') return json(200, { ok: true, entry: { id: 'k-one', pools: [] } });
    if (url.pathname === '/llmux/status') return json(200, { default_pools: [] });
    if (url.pathname === '/llmux/login/start') return json(200, { ok: true, provider: 'grok', state: 'login-task' });
    if (url.pathname === '/llmux/login/status') return json(200, state.login || { phase: 'pending' });
    if (url.pathname === '/llmux/login/cancel') return json(200, { ok: true, cancelled: true });
    if (url.pathname === '/llmux/reset-credits') return json(200, { account: 'seat', credits: [], redeemable: false });
    if (url.pathname === '/llmux/pause-account' && req.method === 'POST') {
      let raw = '';
      for await (const chunk of req) raw += chunk;
      const { account, paused } = JSON.parse(raw);
      if (account !== 'seat') return json(400, { error: canary });
      state.dashboard.accounts[0].paused = paused;
      if (state.lostReceipt) return res.destroy();
      return json(200, { ok: true, account, paused });
    }
    if (url.pathname === '/llmux/raw-io') return json(200, state.raw || {
      id: 10, ts_ms: Date.now(), request_body: JSON.stringify({ messages: [{ role: 'user', content: canary }] }),
      response_body: JSON.stringify({ content: [{ type: 'text', text: canary }] }),
    });
    if (url.pathname === '/llmux/models') return json(200, { models: state.models || [] });
    if (url.pathname === '/llmux/dashboard') return json(state.down ? 503 : 200, state.dashboard);
    if (url.pathname === '/llmux/keys/usage') {
      const from_ms = await state.onUsage?.();
      return json(200, { from_ms, tenants: [], models: url.searchParams.get('models') });
    }
    return json(404, { error: canary });
  });
  service.listen(0, '127.0.0.1'); await once(service, 'listening');
  const daemon = 'http://127.0.0.1:' + service.address().port;
  let child;
  const stop = async () => { if (child?.exitCode === null && !child.signalCode) { child.kill(); await once(child, 'exit'); } };
  t.after(async () => {
    await stop(); service.closeAllConnections(); service.close();
    fs.rmSync(home, { recursive: true, force: true });
    assert.doesNotMatch(state.output, /PRIVATE_MARKER|upstream-only|proxy-key-for-tests|raw-secret|query-secret/);
  });
  state.start = async () => {
    await stop();
    const probe = http.createServer().listen(0, '127.0.0.1'); await once(probe, 'listening');
    const port = probe.address().port; probe.close(); await once(probe, 'close');
    state.root = 'http://127.0.0.1:' + port;
    child = spawn(process.execPath, [server], {
      env: { HOME: home, PORT: String(port), BIND: '127.0.0.1', LLMUX_CONFIG: config, LLMUX_URL: daemon,
        UI_DIST: path.join(home, 'ui'), TRANSCRIPT_ROOTS: home, LLMUX_ACTIVITY: path.join(home, 'empty.jsonl'),
        ...(explicit && { LLMUX_WEBUI_ACCESS_FILE: file }),
        ...(remoteLogin && { LLMUX_WEBUI_LOGIN_HELPER: helper }),
        ...(!local && { AUTH: 'soma', SOMA_AUTH_ME: daemon + '/auth/me', SSO_ORIGIN: daemon,
          PUBLIC_ORIGIN: publicOrigin || state.root, COOKIE_DOMAIN: 'example.test' }) },
    });
    await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error('WebUI startup timeout')), 5000);
      child.stderr.on('data', b => { state.output += b; });
      child.stdout.on('data', b => { state.output += b; if (b.includes('[llmux-webui]')) { clearTimeout(timer); resolve(); } });
      child.once('exit', () => { clearTimeout(timer); reject(new Error('WebUI stopped before listening')); });
    });
  };
  state.get = (who, route, opts = {}) => fetch(state.root + route, { redirect: 'manual', ...opts,
    headers: { ...(who && { cookie: (route.startsWith('/__llmux/bridge') ? 'soma_dash_token=' : 'llmux_sso=') + tokenOf(who) }), ...opts.headers } });
  state.post = (who, csrf, body, headers, route = '/api/access') => state.get(who, route, {
    method: 'POST', body: typeof body === 'string' ? body : JSON.stringify(body),
    headers: { origin: publicOrigin || state.root, 'content-type': 'application/json', 'x-llmux-csrf': csrf, ...headers },
  });
  state.who = async name => (await state.get(name, '/api/whoami')).json();
  await state.start();
  return state;
}

test('bridge and API check the same trusted identity, never accept a Slack email or another admin', async t => {
  const f = await fixture(t);
  for (const [name, role] of [['owner', 'admin'], ['manager', 'account_manager'], ['member', 'member']]) {
    const who = await f.who(name);
    assert.equal(who.role, role); assert.equal(who.isAdmin, role === 'admin');
    assert.match(who.csrf, /^[\w-]{32,}$/); assert.doesNotMatch(JSON.stringify(who), /upstream-only|slackUserId/);
    const bridge = await f.get(name, '/__llmux/bridge?next=/');
    assert.equal(bridge.status, 302); assert.match(bridge.headers.get('set-cookie'), /llmux_sso=.*HttpOnly; Secure/);
  }
  f.identities.unlisted.user.name = '<script>query-secret</script>';
  for (const name of ['another', 'slack', 'spoof', 'bad', 'anonymous', 'unlisted']) {
    const denied = await f.get(name, '/api/whoami?admin=1');
    assert.equal(denied.status, 403, name); assert.match(denied.headers.get('content-type'), /json/);
    const bridge = await f.get(name, '/__llmux/bridge');
    assert.equal(bridge.status, 403); assert.doesNotMatch(await bridge.text(), /query-secret/);
  }
  f.identities.owner.isAdmin = false;
  assert.equal((await f.get('owner', '/api/access')).status, 403);
  for (const [name, code] of [[null, 401], ['down', 503]]) {
    const response = await f.get(name, '/api/sessions');
    assert.equal(response.status, code); assert.equal(response.headers.get('cache-control'), 'no-store');
    assert.match(response.headers.get('content-type'), /json/); assert.doesNotMatch(await response.text(), /PRIVATE_MARKER/);
  }
});

test('web grants preserve subject, reject stale edits, survive restart and revoke immediately', async t => {
  const f = await fixture(t);
  const config = fs.readFileSync(f.config, 'utf8');
  const { csrf } = await f.who('owner');
  const grant = { revision: 0, email: ' LEAD@example.test ', role: 'member' };
  const responses = await Promise.all([f.post('owner', csrf, grant), f.post('owner', csrf, grant)]);
  assert.deepEqual(responses.map(r => r.status).sort(), [200, 409]);
  const view = await responses.find(r => r.status === 200).json();
  assert.deepEqual(view, { revision: 1, grants: [member, { email: manager.email, role: 'member' }] });
  assert.deepEqual(await (await f.get('owner', '/api/access')).json(), view);
  assert.equal(JSON.parse(fs.readFileSync(f.file)).grants[1].subject, 'U3');
  assert.equal(fs.statSync(f.file).mode & 0o777, 0o600);
  assert.equal((await f.who('manager')).role, 'member');
  await f.start();
  assert.equal((await f.who('manager')).role, 'member');
  const current = await f.who('owner');
  assert.equal((await f.post('owner', current.csrf, { ...grant, revision: 1, role: null })).status, 200);
  assert.equal((await f.get('manager', '/api/sessions')).status, 403);
  assert.equal((await f.post('owner', current.csrf, { revision: 2, email: 'nobody@example.test', role: 'account_manager' })).status, 200);
  assert.equal((await f.who('unlisted')).role, 'account_manager');
  assert.equal(fs.readFileSync(f.config, 'utf8'), config);
});

test('invalid access file cannot drop the owner pin or reset the roster on write', async t => {
  const f = await fixture(t);
  const { csrf } = await f.who('owner');
  for (const bad of [{ ...initial, grants: [manager, manager] }, { ...initial, admins: [] }, { ...initial, grants: [{ ...member, role: 'admin' }] }, null]) {
    if (bad) f.write(bad); else fs.unlinkSync(f.file);
    assert.equal((await f.get('owner', '/api/access')).status, 503);
    assert.equal((await f.post('owner', csrf, { ...member, revision: 0 })).status, 503);
    assert.equal((await f.get('another', '/api/whoami')).status, 503);
  }
});

test('without deployment-specific settings the issuer admin remains the only default viewer', async t => {
  const f = await fixture(t, { explicit: false });
  assert.equal((await f.get('member', '/')).status, 403);
  const { csrf, role } = await f.who('another');
  assert.equal(role, 'admin');
  assert.equal((await f.post('another', csrf, { revision: 0, ...member })).status, 200);
  assert.equal((await f.who('member')).role, 'member');
});

test('every private API and page denies unauthorized roles before reading the daemon, including HEAD', async t => {
  const f = await fixture(t);
  for (const name of ['member', 'manager']) {
    for (const p of ['/api/access', '/api/dashboard', '/api/users', '/api/health', '/api/keys-usage', '/api/raw', '/api/raw-full',
      '/api/session/' + sid, '/api/session/' + sid + '/requests', '/api/session/' + sid + '/agent/test', '/api/future',
      '/users', '/settings', '/access', '/activity', ...(name === 'member' ? ['/api/control', '/accounts', '/pools'] : [])]) {
      for (const method of ['GET', 'HEAD']) {
        const r = await f.get(name, p + '?anon&aux&v=x&tail=2&id=10&role=admin', { method });
        assert.equal(r.status, 403, name + ' ' + method + ' ' + p);
        assert.equal(r.headers.get('cache-control'), 'no-store');
        assert.doesNotMatch(await r.text(), /PRIVATE_MARKER/);
      }
    }
    assert.equal((await f.get(name, '/')).status, 200);
  }
  assert.ok(!f.calls.some(p => /raw-io|keys|status/.test(p)));
  for (const role of ['owner','manager','member']) assert.equal((await f.get(role, '/tasks')).status,200);
  for (const p of ['/accounts', '/pools']) assert.equal((await f.get('manager', p)).status, 200);
  for (const p of ['/settings', '/access', '/activity', '/users']) assert.equal((await f.get('owner', p)).status, 200);
});

test('team summaries stay anonymous across both cache orders and never trigger raw metadata reads', async t => {
  const f = await fixture(t);
  let publicId;
  for (const name of ['member', 'owner', 'manager', 'member', 'owner']) {
    const r = await f.get(name, '/api/sessions?aux=1&limit=20');
    assert.equal(r.status, 200);
    const body = await r.text();
    assert.doesNotMatch(body, /INJECTION/);
    const list = JSON.parse(body);
    assert.equal(list.sessions.length, 2);
    assert.equal(list.total, 2);
    if (name === 'owner') {
      assert.ok(list.sessions.some(c => c.sid === sid && c.title === canary));
      continue;
    }
    assert.doesNotMatch(body, /PRIVATE_MARKER|another-private|secret@example|11111111-1111|22222222-2222|backfill|host|auxBy|prompt|model|account|branch|file|links/i);
    const finished = list.sessions.find(c => c.requests === 1);
    assert.match(finished.sid, /^[\w-]{12,}$/);
    assert.equal(finished.errors, 1);
    assert.equal(finished.status, 'waiting');
    assert.match(finished.owner.short, /^멤버 /);
    assert.equal(list.users[finished.owner.tenant].name, finished.owner.name);
    assert.equal(list.sessions.filter(c => c.status === 'running').length, 1);
    if (!publicId) {
      publicId = finished.sid;
      await new Promise(resolve => setTimeout(resolve, 1650));
      assert.ok(!f.calls.some(p => p.includes('/raw-io')));
    }
    assert.equal(finished.sid, publicId);
  }
  const one = await (await f.get('member', '/api/sessions?limit=1')).json();
  assert.equal(one.sessions.length, 1); assert.equal(one.total, 2);
  assert.equal((await f.get('member', '/api/sessions?limit=-1')).status, 400);
});

test('flags and the cost in them reach administrators only', async t => {
  const f = await fixture(t);
  const [row] = f.dashboard.activity.completed;
  // Context use is only known for a finished answer from a model with a known window.
  f.models = [{ id: 'known-model', max_context: 200000 }];
  for (let id = 20; id < 23; id++) f.dashboard.activity.completed.push({ ...row, id, model: 'known-model', status: id < 22 ? 400 : 200, cost_usd: 12, tokens: { input: 165000, output: 10 } });
  await f.start(); // a fresh index reads the new rows on its first poll
  const read = async name => (await f.get(name, '/api/sessions')).json();
  const hot = (await read('owner')).sessions.find(c => c.sid === sid);
  assert.deepEqual(hot.flags.map(x => x.id), ['cost', 'errors', 'context']);
  assert.match(hot.flags[0].text, /\$36/);
  for (const name of ['member', 'manager']) {
    const { sessions } = await read(name);
    assert.equal(sessions.length, 2);
    for (const c of sessions) {
      assert.deepEqual(Object.keys(c).sort(),
        ['client', 'errors', 'first_ms', 'inflight', 'last_ms', 'owner', 'requests', 'sid', 'status', 'title']);
    }
    assert.doesNotMatch(JSON.stringify(sessions), /\$|flags|cost|컨텍스트/);
  }
});

test('an unavailable dashboard is never a successful empty list', async t => {
  const f = await fixture(t); f.down = true;
  const r = await f.get('member', '/api/sessions');
  assert.equal(r.status, 502); assert.doesNotMatch(await r.text(), /PRIVATE_MARKER/);
});

test('only same-origin, session-bound, typed writes reach either mutation handler', async t => {
  const f = await fixture(t);
  const { csrf } = await f.who('owner');
  const valid = { ...member, revision: 0 };
  for (const route of ['/api/access', '/api/control/pause-account']) {
    for (const [headers, code] of [[{ origin: 'https://elsewhere.test' }, 403], [{ origin: '' }, 403],
      [{ 'x-llmux-csrf': (await f.who('manager')).csrf }, 403], [{ 'content-type': 'text/plain' }, 415]]) {
      assert.equal((await f.post('owner', csrf, valid, headers, route)).status, code);
    }
    for (const body of ['[', 'null', '[]']) assert.equal((await f.post('owner', csrf, body, {}, route)).status, 400);
    assert.equal((await f.post('owner', csrf, 'x'.repeat(70000), {}, route)).status, 413);
  }
  for (const patch of [{ role: 'admin' }, { subject: 'U1' }, { email: owner.email }, { email: 'not a mailbox' }, { revision: '0' }]) {
    assert.equal((await f.post('owner', csrf, { ...valid, ...patch })).status, 400);
  }
  for (const name of ['member', 'manager']) {
    const token = (await f.who(name)).csrf;
    for (const route of ['/api/access', '/api/control/settings', '/api/control/switch', '/api/control/shutdown']) {
      assert.equal((await f.post(name, token, valid, {}, route)).status, 403);
    }
  }
  assert.deepEqual(JSON.parse(fs.readFileSync(f.file)), initial);
  assert.ok(!f.calls.some(p => !['/llmux/models', '/llmux/dashboard'].includes(p)));
});

test('usage filters stay distinct, admin logs are bounded and credentials masked', async t => {
  const f = await fixture(t);
  for (const models of ['a,b', 'org/model-1.0', 'a,b']) {
    const result = await (await f.get('owner', '/api/keys-usage?window=7d&models=' + encodeURIComponent(models))).json();
    assert.equal(result.models, models);
  }
  await f.get('owner', '/api/users?window=7d&models=a,b');
  assert.equal(f.calls.filter(p => p.startsWith('/llmux/keys/usage?')).length, 2);
  for (const p of ['/api/users', '/api/keys-usage']) {
    assert.equal((await f.get('owner', p + '?models=x%26window=all')).status, 400);
    assert.equal((await f.get('owner', p + '?models=x&models=y')).status, 400);
  }
  const doc = await (await f.get('owner', '/api/dashboard')).json();
  assert.equal(doc.usage_stats.length, 2);
  assert.equal(doc.daily_usage.length, 1); assert.equal(doc.daily_perf.length, 1);
  assert.equal(doc.calendar_day, Math.floor(doc.fetched_at_ms / 86400000) + 1, 'the browser gets the day the daemon calls today');
  assert.equal(doc.windowed[0].requests, 4);
  assert.equal(doc.logs.length, 100); assert.equal(doc.logs[0].text, 'healthy');
  assert.doesNotMatch(JSON.stringify(doc.logs), /raw-secret|proxy-key-for-tests|<script>|PRIVATE_MARKER/);
});

test('shared UI modules stay same origin and revalidate, even when a module is missing', async t => {
  const f = await fixture(t);
  const loaded = await f.get('member', '/ui/resource-picker.js');
  assert.equal(loaded.status, 200); assert.match(loaded.headers.get('cache-control'), /no-cache|no-store/);
  const missing = await f.get('owner', '/ui/missing.js');
  assert.equal(missing.status, 404); assert.equal(missing.headers.get('location'), null);
});

test('local sessions require the loopback host and their own CSRF cookie', async t => {
  const f = await fixture(t, { local: true, explicit: false });
  const identity = await f.get(null, '/api/whoami');
  assert.equal(identity.status, 200);
  const { csrf, role, logout } = await identity.json();
  assert.equal(role, 'admin'); assert.equal(logout, null);
  const cookie = identity.headers.get('set-cookie').split(';')[0];
  const body = { revision: 0, ...member };
  assert.equal((await f.post(null, csrf, body)).status, 403);
  assert.equal((await f.post(null, csrf, body, { cookie })).status, 200);
  const rejected = await new Promise((resolve, reject) => {
    http.get(f.root + '/api/whoami', { headers: { host: 'remote.example.test' } }, r => { r.resume(); resolve(r.statusCode); }).on('error', reject);
  });
  assert.equal(rejected, 403);
});

test('account manager controls use server-side identity and invalidate dashboard snapshots', async t => {
  const f = await fixture(t);
  const account = { account: 'seat', paused: true };
  const snapshot = async () => (await (await f.get('owner', '/api/dashboard')).json()).accounts[0];
  assert.equal((await snapshot()).paused, false);
  const { csrf } = await f.who('manager');
  const view = await f.get('manager', '/api/control');
  assert.equal(view.status, 200);
  assert.doesNotMatch(await view.text(), /PRIVATE_MARKER|proxy-key-for-tests|secret@example|11111111-1111/);
  const send = (route, body) => f.post('manager', csrf, body, {}, '/api/control/' + route);
  const paused = await send('pause-account', account);
  assert.equal(paused.status, 200);
  assert.deepEqual(await paused.json(), { ok: true, ...account });
  assert.equal((await snapshot()).paused, true);
  assert.equal((await send('pause-account', { ...account, account: 'missing' })).status, 409);
});

test('shared managers need a helper while legacy desktop login stays bound to the admin session', async t => {
  const f = await fixture(t);
  const managerView = await (await f.get('manager', '/api/control')).json();
  assert.equal(managerView.desktop_login_blocked, true);
  assert.equal((await (await f.get('owner', '/api/control')).json()).desktop_login_blocked, undefined);
  const managerToken = (await f.who('manager')).csrf;
  const denied = await f.post('manager', managerToken, { provider: 'grok' }, {}, '/api/control/login/start');
  assert.equal(denied.status, 503);
  assert.equal((await denied.json()).code, 'login_unavailable');
  assert.ok(!f.calls.some(p => p.includes('/llmux/login/')));
  const { csrf } = await f.who('owner');
  const send = (route, body) => f.post('owner', csrf, body, {}, '/api/control/' + route);
  const started = await send('login/start', { provider: 'grok' });
  assert.equal(started.status, 200);
  const { state } = await started.json();
  f.identities.duplicate = f.identities.owner;
  const other = await f.who('duplicate');
  assert.notEqual(other.csrf, csrf);
  const blocked = await f.post('duplicate', other.csrf, { state }, {}, '/api/control/login/status');
  assert.equal(blocked.status, 403);
  assert.equal((await blocked.json()).code, 'forbidden');
  assert.deepEqual(await (await send('login/status', { state })).json(), { phase: 'pending' });
});

test('identity authority takes precedence over email labels, including explicit unverified claims', async t => {
  const f = await fixture(t);
  f.identities.renamed = me('U1', 'renamed@example.test', 'slack', true);
  assert.equal((await f.who('renamed')).role, 'admin');
  f.identities.member.user.verified_email = false;
  assert.equal((await f.get('member', '/api/whoami')).status, 403);
  f.identities.manager = me('U3', 'changed@example.test', 'google', true);
  assert.equal((await f.who('manager')).role, 'account_manager');
  f.identities.pinSpoof = me('U9', owner.email, 'google', true);
  assert.equal((await f.get('pinSpoof', '/api/whoami')).status, 403);
});

test('remote login requires the original manager, trusted origin and a fresh grant at injection', async t => {
  const f = await fixture(t,{remoteLogin:true});
  f.identities.duplicate = f.identities.manager;
  const {csrf} = await f.who('manager');
  const post = (action,body,headers = {}) => f.post('manager',csrf,body,headers,'/api/control/login/'+action);
  const start = async () => {
    const res = await post('start',{provider:'codex'});
    assert.equal(res.status,200);
    assert.equal(res.headers.get('cache-control'),'no-store');
    const reply = await res.json();
    assert.equal(new URL(reply.authorize_url).hostname,'auth.openai.com');
    return {state:reply.state,callback:'http://localhost:1455/auth/callback?code=PRIVATE_MARKER&state=' + 'S'.repeat(43)};
  };
  const view = await (await f.get('manager','/api/control')).json();
  assert.equal(view.remote_login,true);
  assert.equal(view.desktop_login_blocked,undefined);
  assert.equal((await post('start',{provider:'openrouter'})).status,403);
  const first = await start();
  for (const headers of [{origin:'https://other.example'},{'x-llmux-csrf':'wrong'}]) {
    assert.equal((await post('complete',first,headers)).status,403);
  }
  const other = await f.who('duplicate');
  assert.equal((await f.post('duplicate',other.csrf,first,{},'/api/control/login/complete')).status,403);
  let checks = 0;
  f.onAuth = () => {
    if (++checks === 3) f.write({...initial,revision:1,grants:[member,{...manager,role:'member'}]});
  };
  const blocked = await post('complete',first);
  assert.equal(blocked.status,403);
  assert.doesNotMatch(await blocked.text(),/PRIVATE_MARKER|proxy-key-for-tests/);
  assert.equal(fs.existsSync(f.config+'.committed'),false);
  f.onAuth = undefined;
  f.write({...initial,revision:2});
  const next = await start();
  const done = await post('complete',next);
  assert.equal(done.status,200);
  assert.deepEqual(await done.json(),{phase:'done',account:'kept-label'});
  assert.deepEqual(await (await post('complete',next)).json(),{phase:'done',account:'kept-label'});
  assert.equal(fs.readFileSync(f.config+'.committed','utf8'),'codex');
  assert.equal(f.calls.some(url=>url.includes('/llmux/login/')),false);
});

test('admin activity carries a validated session link without device IDs or untrusted sid fields', async t => {
  const f = await fixture(t);
  f.dashboard.activity.completed[1].sid = 'UNTRUSTED';
  const { activity } = await (await f.get('owner', '/api/dashboard')).json();
  assert.equal(activity.completed[0].sid, sid);
  assert.equal(activity.in_flight[0].sid, sid2);
  assert.equal(activity.completed[1].sid, undefined);
  assert.doesNotMatch(JSON.stringify(activity), /user_id|device_id|INJECTION|UNTRUSTED/);
});

test('managed Responses activity, detail and pagination share only a trusted admin display key', async t => {
  const f = await fixture(t);
  const uuid = 'a1234567-1234-8678-9234-567812345678', key = `c-${uuid}`;
  const pathOf = id => '/api/session/' + id;
  const at = Date.now() - 500;
  const common = { endpoint: 'open_ai', tenant: canary, codex_session_id: uuid, group: 'codex', model: 'gpt-6.3-astra' };
  const turn = { ...common, kind: 'request', msg_kind: 'other', id: 20, at_ms: at, status: 200,
    context_model: 'gpt-6.3-astra[1m]', codex_context_window: 600000, tokens: { input: 499000, output: 1000 },
    priced: false, cost_usd: 0.75 };
  const forged = { ...turn, id: 22, user_id: JSON.stringify({ session_id: key }), sid: key };
  f.dashboard.session_labels[forged.user_id] = 'UNTRUSTED';
  f.dashboard.activity = {
    completed: [{ ...turn, id: 21, at_ms: at + 1, aborted: true, codex_context_window: 0 }, turn, forged,
      { ...turn, id: 23, codex_session_id: undefined, sid: key },
      { ...turn, id: 24, endpoint: 'google', user_id: JSON.stringify({ session_id: uuid }) }],
    in_flight: [{ ...common, kind: 'user', id: 25, started_at_ms: at + 2 }],
  };
  f.raw = { id: turn.id, ts_ms: at, request_body: JSON.stringify({ input: [
    { type: 'message', role: 'user', content: [{ type: 'input_text', text: canary }] },
  ] }) };
  const project = path.join(f.home, 'fixture');
  fs.mkdirSync(project);
  fs.writeFileSync(path.join(project, uuid + '.jsonl'), JSON.stringify({ type: 'ai-title', aiTitle: 'LOCAL_ONLY', entrypoint: 'cli' }));
  const get = async route => {
    const res = await f.get('owner', route);
    assert.equal(res.status, 200, route);
    return res.json();
  };
  const detail = await get(pathOf(key)); // Cold deep link, before a task list or activity poll.
  assert.equal(detail.card.sid, key);
  assert.equal(detail.card.resume, null);
  assert.equal(detail.card.inflight, 1);
  assert.equal(detail.card.context.pct, 500000 / 600000);
  assert.equal(detail.card.costEst, 1.5);
  assert.equal(detail.card.costIncomplete, true);
  assert.equal(detail.overview.instructions[0].cost, 1.5);
  assert.equal(detail.overview.instructions[0].costIncomplete, true);
  assert.equal(detail.chat.source, 'raw-io');
  assert.equal(detail.chat.entries[0].text, canary);
  assert.equal(detail.chat.rawRef.id, turn.id);
  assert.doesNotMatch(JSON.stringify(detail), /LOCAL_ONLY|UNTRUSTED/);
  assert.equal((await get(pathOf(key) + '?v=' + encodeURIComponent(detail.v))).same, true);
  const { activity } = await get('/api/dashboard');
  assert.deepEqual(activity.completed.map(r => r.sid), [key, key, undefined, undefined, uuid]);
  assert.equal(activity.in_flight[0].sid, key);
  assert.doesNotMatch(JSON.stringify(activity), /user_id|codex_session_id/);
  const cards = (await get('/api/sessions')).sessions;
  assert.equal(cards.length, 2);
  assert.deepEqual(cards.find(c => c.sid === key).context, detail.card.context);
  assert.equal(cards.find(c => c.sid === uuid).title, 'LOCAL_ONLY');
  const page = await get(pathOf(key) + '/requests?limit=1');
  assert.equal(page.total, 2);
  assert.equal(page.rows[0].id, 21);
  assert.equal(page.rows[0].cost, 0.75);
  assert.equal(page.rows[0].costIncomplete, true);
  assert.doesNotMatch(JSON.stringify(page.rows), /user_id|codex_session_id|"sid"|client_name|excerpt/);
  assert.equal((await get(`${pathOf(key)}/requests?before=${at + 1}:21`)).rows[0].id, 20);
  assert.equal((await f.get('owner', pathOf(key) + '/agent/test')).status, 404);
  for (const bad of [uuid.toUpperCase(), '-'.repeat(36), 'c-' + 'a'.repeat(36), 'c-' + key, 'c-' + sid2]) {
    for (const suffix of ['', '/requests']) assert.equal((await f.get('owner', pathOf(bad) + suffix)).status, 404);
  }
  for (const role of ['manager', 'member']) {
    const summary = await (await f.get(role, '/api/sessions')).json();
    assert.deepEqual(summary.sessions.map(c => c.client).sort(), ['Antigravity', 'Codex']);
    assert.doesNotMatch(JSON.stringify(summary), /PRIVATE_MARKER|LOCAL_ONLY|a1234567-|context|flags|model|tokens|label|transcript|cost|priced|links/i);
    for (const suffix of ['', '/requests', '/agent/test']) {
      assert.equal((await f.get(role, pathOf(key) + suffix + '?anon')).status, 403);
    }
  }
});

test('manual usage refresh seeds the paired users query and never forwards arbitrary options', async t => {
  const f = await fixture(t);
  let n = 0;
  f.onUsage = () => ++n;
  const query = '?window=7d&models=a,b';
  const read = async route => (await (await f.get('owner', route)).json()).from_ms;
  assert.equal(await read('/api/keys-usage' + query), 1);
  assert.equal(await read('/api/keys-usage' + query + '&refresh=1&ignored=private'), 2);
  assert.equal(await read('/api/users' + query), 2);
  assert.equal(await read('/api/keys-usage' + query), 2);
  assert.equal(n, 2);
  for (const url of f.calls.filter(u => u.startsWith('/llmux/keys/usage?'))) {
    assert.equal(url, '/llmux/keys/usage?window=7d&models=a%2Cb');
  }
});

test('a slow ordinary response cannot replace a newer manual refresh', { timeout: 5000 }, async t => {
  const f = await fixture(t);
  let started, release, calls = 0;
  const pending = new Promise(resolve => { started = resolve; });
  const blocked = new Promise(resolve => { release = resolve; });
  f.onUsage = async () => {
    if (++calls === 1) { started(); await blocked; return 1; }
    return 2;
  };
  const route = '/api/keys-usage?window=24h';
  const old = f.get('owner', route);
  await pending;
  try {
    assert.equal((await (await f.get('owner', route + '&refresh=1')).json()).from_ms, 2);
  } finally { release(); }
  await (await old).json();
  assert.equal((await (await f.get('owner', '/api/users?window=24h')).json()).from_ms, 2);
  assert.equal(calls, 2);
});

test('logs preserve useful diagnostics and remove user names, paths, contacts and tokens', async t => {
  const f = await fixture(t);
  f.dashboard.logs = [
    { level: 'INFO', text: 'slow request client=UserMarker email=owner@example.test /Users/MacMarker/project/config' },
    { level: 'WARN', text: 'retry /home/LinuxMarker/private for U112233AABB (status 429)' },
    { level: 'ERROR', text: 'denied token=SECRET_MARKER' },
  ];
  const { logs } = await (await f.get('owner', '/api/dashboard')).json();
  assert.match(logs[0].text, /slow request/); assert.match(logs[1].text, /status 429/);
  assert.doesNotMatch(JSON.stringify(logs), /UserMarker|MacMarker|LinuxMarker|owner@example|U112233AABB|SECRET_MARKER/);
});

test('work aliases remain stable, marking only unrevoked keys for the verified Google viewer', async t => {
  const f = await fixture(t);
  f.dashboard.client_keys[0].email = 'Member@Example.test';
  f.dashboard.client_keys.push({ id: 'another-private-tenant', email: member.email, revoked_at_ms: 1 });
  f.dashboard.tenant_usage = [{ tenant: 'another-private-tenant', email: member.email }];
  f.identities.manager.user.email = member.email; // untrusted Slack label
  const summary = async name => (await f.get(name, '/api/sessions')).json();
  const own = await summary('member');
  const other = await summary('manager');
  await f.start();
  const restarted = await summary('member');
  for (const c of own.sessions) {
    const stable = restarted.sessions.find(row => row.sid === c.sid);
    assert.equal(stable.title, c.title);
    assert.deepEqual(stable.owner, c.owner);
  }
  assert.doesNotMatch(JSON.stringify([own, other]), /PRIVATE_MARKER|example\.test|another-private-tenant/);
  for (const card of own.sessions) {
    const peer = other.sessions.find(c => c.sid === card.sid);
    assert.match(card.title, /^작업 [A-HJ-NP-Z2-9]{6}$/);
    assert.equal(card.title, peer.title);
    assert.match(card.owner.tenant, /^[\w-]{18}$/);
    assert.equal(card.owner.tenant, peer.owner.tenant);
    assert.match(peer.owner.short, /^멤버 [A-HJ-NP-Z2-9]{5}$/);
    assert.equal(card.owner.short, card.requests === 1 ? '나 · ' + peer.owner.short : peer.owner.short);
    assert.deepEqual(own.users[card.owner.tenant], card.owner);
  }
});

test('a burst of static modules shares the in-flight issuer check but never grants later pages or APIs', async t => {
  const f = await fixture(t);
  let count = 0;
  f.onAuth = async () => { count++; await new Promise(resolve => setTimeout(resolve, 60)); };
  const requests = Array.from({ length: 8 }, () => f.get('member', '/ui/resource-picker.js'));
  const responses = await Promise.all(requests);
  assert.ok(responses.every(r => r.status === 200));
  assert.ok(count < 8, 'issuer checks: ' + count);
  t.diagnostic('8 concurrent module requests, ' + count + ' issuer check(s)');
  f.onAuth = undefined;
  delete f.identities.member;
  assert.equal((await f.get('member', '/api/sessions')).status, 401);
  assert.equal((await f.get('member', '/')).status, 302);
  assert.equal((await f.get('member', '/ui/resource-picker.js')).status, 302);
});

test('explicit SSO rosters require pinned administrator subjects at startup and on every read', async t => {
  const f = await fixture(t);
  const unpinned = { version: 1, revision: 0, grants: [] };
  for (const doc of [{ ...initial, admins: [{ email: owner.email }] }, unpinned]) {
    f.write(doc);
    assert.equal((await f.get('owner', '/api/whoami')).status, 503);
    assert.equal((await f.get('another', '/api/whoami')).status, 503);
    await assert.rejects(f.start(), /stopped before listening/);
    f.write(initial);
    await f.start();
    assert.equal((await f.who('owner')).role, 'admin');
  }
  fs.unlinkSync(f.file);
  await assert.rejects(f.start(), /stopped before listening/);
});

test('terminal bridge failures expire the login return cookie, only the login redirect preserves it', async t => {
  const f = await fixture(t);
  for (const [name, status] of [['another', 403], ['down', 503], ['owner', 302], [null, 302]]) {
    const cookie = (name ? 'soma_dash_token=' + tokenOf(name) + '; ' : '') + 'llmux_next=%2Fusers';
    const r = await f.get(null, '/__llmux/bridge', { headers: { cookie } });
    assert.equal(r.status, status);
    const next = r.headers.get('set-cookie') || '';
    if (name) assert.match(next, /llmux_next=; Path=\/; Max-Age=0; HttpOnly; Secure;/);
    else {
      assert.equal(r.headers.get('location'), '/login');
      assert.match(next, /llmux_next=%2Fusers; Path=\/; Max-Age=900/);
    }
  }
});

function gate() {
  let arrive, release;
  const started = new Promise(resolve => { arrive = resolve; });
  const blocked = new Promise(resolve => { release = resolve; });
  return { started, release, wait: () => { arrive(); return blocked; } };
}

test('no daemon POST after a role is revoked during a slow dashboard read', { timeout: 5000 }, async t => {
  const f = await fixture(t);
  const { csrf } = await f.who('manager');
  const slow = gate();
  f.onDaemon = p => p === '/llmux/dashboard' && slow.wait();
  const pending = f.post('manager', csrf, { account: 'seat', paused: true }, {}, '/api/control/pause-account');
  await slow.started;
  f.write({ ...initial, revision: 1, grants: [member] });
  slow.release();
  assert.equal((await pending).status, 403);
  assert.equal(f.dashboard.accounts[0].paused, false);
  assert.ok(!f.calls.includes('/llmux/pause-account'));
});

test('a changed revision or expired session during key lookup denies a pool write', { timeout: 5000 }, async t => {
  const f = await fixture(t);
  f.keys = [{ id: 'k-one', name: 'One', suspended: false, pools: null }];
  const { csrf } = await f.who('manager');
  for (const status of [403, 401]) {
    const slow = gate();
    f.onDaemon = p => p === '/llmux/keys' && slow.wait();
    const pending = f.post('manager', csrf, { id: 'k-one', pools: [] }, {}, '/api/control/keys/pools');
    await slow.started;
    if (status === 403) f.write({ ...initial, revision: 2 });
    else delete f.identities.manager;
    slow.release();
    assert.equal((await pending).status, status);
    assert.ok(!f.calls.includes('/llmux/keys/pools'));
  }
});

test('polling and validation leave pending dashboard and usage reads intact', { timeout: 6000 }, async t => {
  const f = await fixture(t);
  const { csrf } = await f.who('owner');
  const send = (route, body) => f.post('owner', csrf, body, {}, '/api/control/' + route);
  const dashboard = gate(), usage = gate();
  let count = 0;
  f.onUsage = async () => { await usage.wait(); return ++count; };
  f.onDaemon = p => p === '/llmux/dashboard' && dashboard.wait();
  const data = f.get('owner', '/api/dashboard');
  const totals = f.get('owner', '/api/keys-usage');
  await Promise.all([dashboard.started, usage.started]);
  try {
    const { state } = await (await send('login/start', { provider: 'grok' })).json();
    for (let i = 0; i < 3; i++) assert.equal((await (await send('login/status', { state })).json()).phase, 'pending');
    assert.equal((await send('login/cancel', { state })).status, 200);
    assert.equal((await send('pause-account', { account: 'seat', paused: 'yes' })).status, 400);
  } finally { dashboard.release(); usage.release(); }
  assert.equal((await data).status, 200);
  assert.equal((await (await totals).json()).from_ms, 1);
  assert.equal(f.calls.filter(p => p === '/llmux/dashboard').length, 1);
  assert.equal((await send('reset-credits', { account: 'seat' })).status, 200);
  assert.equal((await (await f.get('owner', '/api/keys-usage')).json()).from_ms, 1);
  assert.equal(count, 1);
});

test('completed login and uncertain writes still invalidate cached dashboard and usage snapshots', async t => {
  const f = await fixture(t);
  const { csrf } = await f.who('owner');
  const send = (route, body) => f.post('owner', csrf, body, {}, '/api/control/' + route);
  let count = 0;
  f.onUsage = () => ++count;
  const usage = async () => (await (await f.get('owner', '/api/keys-usage')).json()).from_ms;
  const paused = async () => (await (await f.get('owner', '/api/dashboard')).json()).accounts[0].paused;
  const { state } = await (await send('login/start', { provider: 'grok' })).json();
  assert.equal(await usage(), 1);
  assert.equal(await paused(), false);
  f.dashboard.accounts[0].paused = true;
  f.login = { phase: 'done', account: 'seat' };
  assert.equal((await (await send('login/status', { state })).json()).phase, 'done');
  assert.equal(await usage(), 2);
  assert.equal(await paused(), true);
  f.lostReceipt = true;
  assert.equal((await send('pause-account', { account: 'seat', paused: false })).status, 503);
  assert.equal(await usage(), 3);
  assert.equal(await paused(), false);
});

test('the final subscription type check cannot outlive local authorization', { timeout: 10000 }, async t => {
  const f = await fixture(t);
  const { csrf } = await f.who('manager');
  for (const grants of [[member], initial.grants]) {
    f.write(initial);
    const slow = gate();
    let reads = 0;
    f.onDaemon = p => p === '/llmux/dashboard' && ++reads === 2 && slow.wait();
    const pending = f.post('manager', csrf, { account: 'seat', paused: true }, {}, '/api/control/pause-account');
    await slow.started;
    f.write({ ...initial, revision: 1, grants });
    slow.release();
    assert.equal((await pending).status, 403);
    assert.equal(f.dashboard.accounts[0].paused, false);
    assert.ok(!f.calls.includes('/llmux/pause-account'));
  }
});

test('pending sensitive reads recheck local access without a second issuer request', { timeout: 10000 }, async t => {
  const f = await fixture(t);
  f.dashboard.activity.completed[0].status = 200; // eligible for the raw detail fallback
  const removed = { ...initial, revision: 1, admins: [{ email: 'other@example.test', subject: 'U4' }], grants: [member] };
  for (const [who, path, boundary] of [
    ['owner', '/api/dashboard', '/llmux/dashboard'],
    ['owner', '/api/keys-usage', '/llmux/keys/usage'],
    ['manager', '/api/control', '/llmux/keys'],
    ['owner', '/api/raw-full?id=10&at_ms=123', '/llmux/raw-io'],
    ['owner', '/api/session/' + sid, '/llmux/raw-io'],
  ]) {
    f.write(initial);
    const slow = gate();
    let checks = 0;
    f.onAuth = () => { checks++; };
    f.onDaemon = p => p === boundary && slow.wait();
    const pending = f.get(who, path);
    await slow.started;
    f.write(removed);
    slow.release();
    const response = await pending;
    assert.equal(response.status, 403, path);
    assert.doesNotMatch(await response.text(), /PRIVATE_MARKER|seat/);
    assert.equal(checks, 1, path);
  }
});

test('automatic web returns never carry through SSO and require the original session to register', async t => {
  const f=await fixture(t,{remoteLogin:true,publicOrigin:'https://dash.example.test'});
  const {csrf}=await f.who('manager');
  const post=(action,body,h={})=>f.post('manager',csrf,body,h,'/api/control/login/'+action);
  const {state,authorize_url}=await (await post('start',{provider:'gemini',flow:'browser'})).json();
  const path='/oauth/gemini?code=PRIVATE_MARKER&state='+new URL(authorize_url).searchParams.get('state');
  for(const who of [null,'member','owner']) {
    const r=await f.get(who,path);
    assert.equal(r.status,400);
    assert.equal(r.headers.get('location'),null);
    assert.equal(r.headers.get('cache-control'),'no-store');
    assert.doesNotMatch(await r.text(),/PRIVATE_MARKER|callback=/);
  }
  assert.equal((await f.get('manager',path,{method:'HEAD'})).status,400);
  const success=await f.get('manager',path);
  assert.equal(success.status,200);
  assert.ok(success.headers.get('content-security-policy').includes("default-src 'none'"));
  const html=await success.text();
  assert.match(html,/history.replaceState/);
  // An ordinary manually opened browser tab may refuse window.close().
  // Do not race the registering status POST with a stale Accounts reload.
  const code=html.match(/<script nonce="[^"]+">([\s\S]+?)<\/script>/)[1];
  for (const throws of [false,true]) {
    const events=[];
    const window={close(){events.push('close');if(throws)throw new Error('unavailable');}};
    const history={replaceState(_s,_t,path){events.push(path);}};
    const location={replace(){events.push('navigation');}};
    runInNewContext(code,{window,history,location,setTimeout:fn=>fn()});
    assert.deepEqual(events,['/accounts','close']);
    assert.match(html,/원래 계정/);
  }
  assert.doesNotMatch(html,/PRIVATE_MARKER|<script src=/);
  assert.equal((await f.get('manager',path)).status,400);
  assert.equal(fs.existsSync(f.config+'.committed'),false);
  assert.equal((await post('status',{state},{origin:'https://foreign.test'})).status,403);
  assert.equal((await (await post('status',{state})).json()).phase,'done');
  assert.equal(fs.readFileSync(f.config+'.committed','utf8'),'gemini');
  const claude=await (await post('start',{provider:'claude',flow:'code'})).json();
  const body={state:claude.state,code:'PRIVATE_MARKER#'+new URL(claude.authorize_url).searchParams.get('state')};
  assert.equal((await post('code',body,{'x-llmux-csrf':'wrong'})).status,403);
  // The compatibility route still accepts codes, even though the browser uses redirects.
  const expected=body.code.split('#')[1];
  const otherState=(expected[0]==='X'?'Y':'X')+expected.slice(1);
  for (const code of ['private note','https://localhost/callback?code=abc#'+expected,
      'X#'+expected,'code#state',body.code+'#extra','ONE_TIME-CODE#'+otherState,
      'a'.repeat(4097)+'#'+expected,'sk-ant-PRIVATE#'+expected,'ONE_TIME-CODE#undefined']) {
    assert.equal((await post('code',{...body,code})).status,400);
    assert.equal(fs.readFileSync(f.config+'.committed','utf8'),'gemini');
  }
  assert.equal((await (await post('code',body)).json()).phase,'done');
  assert.equal(fs.readFileSync(f.config+'.committed','utf8'),'claude');
});

test('only a transient identity outage is retried on a browser return', async t=>{
  const f=await fixture(t,{remoteLogin:true,publicOrigin:'https://dash.example.test'});
  const {csrf}=await f.who('owner');
  const send=(action,body)=>f.post('owner',csrf,body,{},'/api/control/login/'+action);
  const a=await (await send('start',{provider:'openrouter',flow:'browser'})).json();
  const path=new URL(new URL(a.authorize_url).searchParams.get('callback_url')).pathname+'?code=PRIVATE_MARKER';
  let count=0;
  f.onAuth=()=>{count++;};
  assert.equal((await f.get('unlisted',path)).status,400);
  assert.equal(count,1);
  f.unavailableOnce=true;
  assert.equal((await f.get('owner',path)).status,200);
  assert.equal(count,3);
  assert.equal(fs.existsSync(f.config+'.exchanged'),false);
  assert.equal((await (await send('status',{state:a.state})).json()).phase,'done');
});

test('the subscription menu sees Google readiness without client settings or a path', async t=>{
  const f=await fixture(t,{remoteLogin:true,publicOrigin:'https://dash.example.test'});
  const view=async()=> (await f.get('manager','/api/control')).json();
  assert.equal((await view()).gemini_login,false);
  const config=JSON.parse(fs.readFileSync(f.config,'utf8'));
  config.gemini={client_id:'PRIVATE-client',client_secret:' '};
  fs.writeFileSync(f.config,JSON.stringify(config));
  assert.equal((await view()).gemini_login,false);
  config.gemini.client_secret='PRIVATE-client-secret';
  fs.writeFileSync(f.config,JSON.stringify(config));
  const current=await view();
  assert.equal(current.gemini_login,true);
  assert.doesNotMatch(JSON.stringify(current),/PRIVATE|client_id|client_secret|config\.json/);
});

test('a long-lived approval request rechecks permission on wake and never registers after revocation',async t=>{
  const f=await fixture(t,{remoteLogin:true,publicOrigin:'https://dash.example.test'});
  const save=JSON.parse(fs.readFileSync(f.config,'utf8'));
  fs.writeFileSync(f.config,JSON.stringify({...save,mode:'approval'}));
  const {csrf}=await f.who('manager');
  const post=(action,body)=>f.post('manager',csrf,body,{},'/api/control/login/'+action);
  const {state}=await (await post('start',{provider:'codex',flow:'device'})).json();
  let seen=0;
  const entered=new Promise(resolve=>{f.onAuth=()=>{if(++seen===2)resolve();};});
  const attempt=post('status',{state,wait:true});
  await entered;
  // Wait for the first POST to take ownership, without changing its authority.
  let busy=false;
  for (let n=0;n<20;n++) {
    const other=await post('status',{state,wait:true});
    if(other.status===409){busy=true;break;}
  }
  assert.ok(busy);
  f.write({...initial,revision:1,grants:[member]});
  fs.writeFileSync(f.config+'.approved','codex');
  assert.equal((await attempt).status,403);
  assert.equal(fs.existsSync(f.config+'.committed'),false);
});

test('disconnect releases a pending wait so the original session can recover immediately',{timeout:8500},async t=>{
  const f=await fixture(t,{remoteLogin:true,publicOrigin:'https://dash.example.test'});
  const save=JSON.parse(fs.readFileSync(f.config,'utf8'));
  fs.writeFileSync(f.config,JSON.stringify({...save,mode:'approval'}));
  const {csrf}=await f.who('manager');
  const post=(action,body)=>f.post('manager',csrf,body,{},'/api/control/login/'+action);
  const {state}=await (await post('start',{provider:'codex',flow:'device'})).json();
  let entered;
  const started=new Promise(resolve=>{entered=resolve;});
  let count=0;
  f.onAuth=()=>{if(++count===2)entered();};
  const abort=new AbortController();
  const body={state,wait:true};
  const request=f.get('manager','/api/control/login/status',{
    method:'POST',body:JSON.stringify(body),signal:abort.signal,
    headers:{'content-type':'application/json','x-llmux-csrf':csrf,origin:'https://dash.example.test'}
  });
  const dropped=assert.rejects(request,err=>err.name==='AbortError');
  await started;
  assert.equal((await post('status',body)).status,409);
  abort.abort();
  await dropped;
  await new Promise(resolve=>setTimeout(resolve,100));
  let signal;
  const auth=new Promise(resolve=>{signal=resolve;});
  count=0;
  f.onAuth=()=>{if(++count===2)signal();};
  const next=post('status',body);
  await auth;
  await new Promise(resolve=>setTimeout(resolve,100));
  assert.equal(fs.existsSync(f.config+'.committed'),false);
  fs.writeFileSync(f.config+'.approved','codex');
  const result=await next;
  assert.equal(result.status,200);
  assert.equal((await result.json()).phase,'done');
  assert.equal(fs.readFileSync(f.config+'.committed','utf8'),'codex');
});


test('retired WebUI native relay always terminates without accepting credentials or starting a job',async t=>{
  const f=await fixture(t,{remoteLogin:true,publicOrigin:'https://dash.example.test'});
  for(const action of ['attach','ready','complete','status','cancel']){
    for(const method of ['POST','GET']){
      const response=await fetch(f.root+'/api/islands-login/'+action,{method,
        headers:{origin:'https://dash.example.test','content-type':'application/json'},
        ...(method==='POST'?{body:JSON.stringify({token:'T'.repeat(43),ticket:'T'.repeat(43),port:52345})}:{})});
      assert.equal(response.status,410);
      assert.equal(response.headers.get('cache-control'),'no-store');
      assert.equal(response.headers.get('access-control-allow-origin'),null);
    }
  }
  const {csrf}=await f.who('manager');
  assert.equal((await f.post('manager',csrf,{provider:'claude',flow:'islands'},{},'/api/control/login/start')).status,400);
  assert.equal(fs.existsSync(f.config+'.committed'),false);
});

test('Claude hosted login is an authenticated 422 with no registration or fallback',async t=>{
  const f=await fixture(t,{remoteLogin:true,publicOrigin:'https://dash.example.test'});
  for(const who of ['manager','owner']) {
    const {csrf}=await f.who(who);
    for(const replace of [false,true]) {
      const response=await f.post(who,csrf,{provider:'claude',flow:'browser',...(replace?{replace:true}:{})},{},'/api/control/login/start');
      assert.equal(response.status,422);
      const body=await response.json();
      assert.equal(body.code,'unsupported');
      assert.equal(body.authorize_url,undefined);
      assert.equal(body.state,undefined);
      assert.equal(body.islands_url,undefined);
    }
  }
  assert.equal(fs.existsSync(f.config+'.committed'),false);
});

test('supported hosted return uses the actual web callback page and only the original authorized poll can register',async t=>{
  const f=await fixture(t,{remoteLogin:true,publicOrigin:'https://dash.example.test'});
  const {csrf}=await f.who('manager');
  const post=(action,body)=>f.post('manager',csrf,body,{},'/api/control/login/'+action);
  const started=await post('start',{provider:'gemini',flow:'browser'});
  assert.equal(started.status,200);
  const {state,authorize_url,islands_url}=await started.json();
  assert.equal(islands_url,undefined);
  assert.equal(new URL(authorize_url).searchParams.get('redirect_uri'),'https://dash.example.test/oauth/gemini');
  const path='/oauth/gemini?code=PRIVATE_MARKER&state='+new URL(authorize_url).searchParams.get('state');
  for(const who of [null,'owner','member']){
    const denied=await f.get(who,path);
    assert.equal(denied.status,400);
    assert.equal(denied.headers.get('location'),null);
    assert.doesNotMatch(await denied.text(),/PRIVATE_MARKER/);
  }
  const response=await f.get('manager',path);
  assert.equal(response.status,200);
  assert.equal(response.headers.get('cache-control'),'no-store');
  const html=await response.text();
  assert.doesNotMatch(html,/PRIVATE_MARKER|islands|localhost/);
  assert.match(html,/window.close/);
  assert.equal((await f.get('manager',path)).status,400);
  assert.equal(fs.existsSync(f.config+'.committed'),false);
  const revoked={...initial,revision:1,grants:[member]};
  f.write(revoked);
  assert.equal((await post('status',{state})).status,403);
  assert.equal(fs.existsSync(f.config+'.committed'),false);
});
