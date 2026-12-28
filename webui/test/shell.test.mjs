import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import { recoverMessages } from '../lib/transcript.mjs';

// The WebUI is shipped as browser ES modules even on Node versions that
// default to CommonJS for .js in a tree without a package.json.
const moduleURL = new URL('../public/shell.js', import.meta.url);
const shell = await import('data:text/javascript;base64,' + readFileSync(moduleURL).toString('base64'));
const { destination, viewsFor, taskGroups, taskQuery, readFilters, pageOf, activityRows, validSid,
  sessionIdOf, transport, sessionChanged, sourceOf, boardCard, requestOrigin, taskTime, recentActivity,
  statusGroups, ownerOptions } = shell;
const sid = '10000000-0000-4000-b000-111122223333';
const admin = { role: 'admin', isAdmin: true, user: { name: 'A' }, csrf: 'one' };
const member = { role: 'member', isAdmin: false };
const manager = { ...member, role: 'account_manager' };

test('route + detail permissions agree when restoring history or opening a deep link', () => {
  const url = new URL('https://example.org/activity?session=' + sid);
  assert.deepEqual(destination(admin, url), { view: 'activity', session: sid });
  for (const who of [member, manager, { ...member, isAdmin: true }]) {
    assert.deepEqual(destination(who, url), { view: 'sessions', session: null });
    assert.deepEqual(destination(who, new URL('/?session=' + sid, url)), { view: 'sessions', session: null });
    assert.equal(viewsFor(who).includes('users'), false);
  }
  assert.deepEqual(viewsFor(manager), ['accounts', 'pools', 'sessions']);
  assert.deepEqual(viewsFor(member), ['sessions']);
  assert.deepEqual(viewsFor({ role: 'anonymous' }), []);
  assert.equal(destination(admin, new URL('/?session=../dashboard', url)).session, null);
  assert.equal(destination(admin, new URL('/access', url)).view, 'access');
  assert.equal(sessionChanged(admin, { ...admin, role: 'member' }), true);
  assert.equal(sessionChanged(admin, { ...admin, csrf: 'two' }), true);
  assert.equal(sessionChanged(admin, structuredClone(admin)), false);
});

test('home is accounts for authorized operators and tasks for everyone else', () => {
  const visit = (who, path) => destination(who, new URL(path, 'https://example.org'));
  for (const who of [admin,manager]) {
    assert.equal(visit(who, '/').view, 'accounts');
    assert.equal(visit(who, '/?utm_source=test').view, 'accounts');
    assert.equal(viewsFor(who)[0], 'accounts');
    assert.equal(visit(who, '/accounts').view, 'accounts');
    for (const path of ['/tasks','/?layout=board','/?layout=list','/?aux=1','/?user=somebody','/?session='+sid]) {
      assert.equal(visit(who,path).view,'sessions',path);
    }
  }
  assert.equal(visit(member,'/').view,'sessions');
  assert.equal(visit(admin,'/?anon=1').view,'sessions');
  assert.equal(visit(admin,'/?shot').view,'sessions');
  assert.deepEqual(visit(admin,'/tasks?session='+sid), {view:'sessions',session:sid});
  for (const who of [manager, member]) assert.equal(visit(who,'/tasks?session='+sid).session,null);
});

test('tasks starts in kanban, and list is a stable explicit preference in the URL', () => {
  for (const admin of [true,false]) {
    assert.equal(readFilters(new URLSearchParams(),admin).layout,'board');
    const list=readFilters(new URLSearchParams('layout=list'),admin);
    assert.equal(list.layout,'list');
    assert.equal(readFilters(taskQuery(list),admin).layout,'list');
  }
});

test('managed task links restore only for administrators and never come from user metadata', () => {
  const key = 'c-a1234567-1234-8678-9234-567812345678';
  const url = new URL('https://example.org/activity?session=' + key);
  assert.equal(destination(admin, url).session, key);
  for (const who of [member, manager]) assert.equal(destination(who, url).session, null);
  assert.equal(sessionIdOf({ sid: key }), key);
  assert.equal(sessionIdOf({ user_id: JSON.stringify({ session_id: key }) }), null);
  assert.equal(sessionIdOf({ user_id: `session_${key}` }), null);
  assert.equal(sessionIdOf({ user_id: `legacy_session_${sid}` }), sid);
  for (const bad of ['c-' + key, key.toUpperCase(), key + 'a', 'a'.repeat(36), 'c-' + '-'.repeat(36)]) {
    assert.equal(validSid(bad), false);
    assert.equal(sessionIdOf({ sid: bad }), null);
  }
});

test('task list and board show measured context and separate the client from the model', () => {
  const context = { window: {}, icon: () => '', ...shell };
  const source = name => readFileSync(new URL('../public/' + name + '.js', import.meta.url), 'utf8');
  runInNewContext(source('core'), context);
  runInNewContext(source('provider'), context);
  context.window.X.mark = (name, group) => `[${context.window.X.providerOf(name, group)}]`;
  const render = runInNewContext(source('tasks').replace(/^import [^;]+;/gm, '').replace(/^export /gm, '') + '\ntaskRow', context);
  const key = 'c-a1234567-1234-8678-9234-567812345678';
  const row = { sid: key, client: 'Codex', kind: 'Codex', model: 'grok-4.7', group: 'grok', status: 'waiting',
    requests: 2, tokens_in: 900000, tokens_out: 5000, context: { used: 300000, window: 500000, pct: 0.6 } };
  const html = render(row, true, 0);
  assert.ok(html.includes(`data-open-session="${key}"`));
  assert.match(html, /\[openai\]Codex/);
  assert.match(html, /\[grok\]grok-4.7/);
  assert.match(html, /컨텍스트 60%/);
  assert.match(html, /905\.0k/);
  const high = { ...row, costEst: 0.75, costIncomplete: true, context: { used: 550000, window: 500000, pct: 1.1 }, flags: [{ id: 'context', text: '컨텍스트 110%', tone: 'danger' }] };
  assert.match(render(high, true, 0), /\$0\.750\+\? · 일부 비용 미포함/);
  assert.equal(render(high, true, 0).match(/컨텍스트 110%/g).length, 1);
  const card = boardCard(high, true);
  assert.equal(card.contextPct, 110);
  assert.equal(card.contextLevel, 'danger');
  assert.equal(card.lead.glyph, 'openai');
  assert.equal(boardCard({ ...row, kind: 'Antigravity', client: 'Antigravity' }, true).lead.glyph, 'gemini');
  assert.equal(readFilters(new URLSearchParams('source=Antigravity'), true).source, 'Antigravity');
  assert.equal(boardCard(row, false).contextPct, undefined);
  assert.equal(boardCard({ ...row, context: null }, true).contextPct, undefined);
  assert.doesNotMatch(render(high, false, 0), /컨텍스트|data-open-session|grok-4.7|비용|\$/);
});

function detailRenderer() {
  const nodes = new Map();
  const element = () => ({ isConnected: true, show() {}, setAttribute() {}, querySelectorAll: () => [],
    replaceChildren() { this.runs = []; }, append(node) { this.runs.push(...node.data.runs); },
    addEventListener(type, fn) { this[type] = fn; } });
  const get = id => {
    if (!nodes.has(id)) nodes.set(id, element());
    return nodes.get(id);
  };
  const context = { window: {}, document: { getElementById: get, createElement: element, addEventListener() {} }, requestAnimationFrame() {} };
  const source = name => readFileSync(new URL('../public/' + name + '.js', import.meta.url), 'utf8');
  for (const name of ['core', 'ccview']) runInNewContext(source(name), context);
  context.window.X.watchMarks = () => {};
  const create = runInNewContext(source('detail').replace(/^export /gm, '') + '\ncreateDetail', context);
  return { get, create };
}

test('admin drawer and terminal use the selected window, not session totals or a compaction countdown', async () => {
  const { get, create } = detailRenderer();
  const key = 'c-a1234567-1234-8678-9234-567812345678';
  const parts = { input: 300000, cacheRead: 150000, cacheWrite: 45000, output: 5000 };
  const card = { sid: key, client: 'Codex', model: 'gpt-6.3-astra', tokens_in: 1500000, tokens_out: 5000,
    context: { model: 'gpt-6.3-astra[1m]', parts, used: 500000, window: 600000, pct: 5 / 6 },
    flags: [{ id: 'context', text: '컨텍스트 83%', tone: 'warn' }] };
  const calls = [];
  const detail = create({ get: async path => { calls.push(path); return { card }; } }, () => {}, () => 'host');
  detail.open(key);
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(calls, ['/api/session/' + key]);
  assert.equal(get('p-error').hidden, true);
  assert.match(get('t-ov').innerHTML, /컨텍스트 83%/);
  assert.doesNotMatch(get('t-ov').innerHTML, /곧 자동 압축/);
  assert.deepEqual(structuredClone(get('ov-ctx').data), { model: card.context.model, window: 600000, parts });
  get('p-tabs')['ui-change']({ detail: { value: 'cc' } });
  assert.match(get('p-cc').innerHTML, /Context used \(estimate\): 83%/);
  card.context = null; card.flags = [];
  await detail.refresh(true);
  assert.doesNotMatch(get('p-cc').innerHTML, /Context used|auto-compact/);
  assert.doesNotMatch(get('t-ov').innerHTML, /ui-context-window/);
});

test('admin overview, log, terminal and a loaded request page reflect incomplete and revised quotes', async () => {
  const { get, create } = detailRenderer();
  const partial = { id: 3, at_ms: 3000, cost_usd: 0.75, priced: false, cost: 0.75, costIncomplete: true,
    tokens: { input: 10, output: 0, missing: { output: true } } };
  const rows = [partial, { id: 2, at_ms: 2000, cost: 0, cost_usd: 0, costIncomplete: true, tokens: null },
    { id: 1, at_ms: 1000, cost: 0, cost_usd: 0, costIncomplete: false, tokens: { input: 0, output: 0 } }];
  const instruction = { i: 1, cost: 0.75, costIncomplete: true, requests: 3, tools: {}, toolCount: 0 };
  const card = { sid, costEst: 0.75, costIncomplete: true };
  const chat = { entries: [{ kind: 'assistant', gi: 1, text: 'done', req: partial }] };
  let priceVersion = 'a';
  const detail = create({ get: async path => path.includes('/requests?')
    ? { rows: path.includes('after=') ? [] : rows, total: 3 }
    : { v: priceVersion, priceVersion, card, chat, requestCount: 3, overview: { instructions: [instruction], files: [] } },
  }, () => {}, () => 'host');
  const changeTab = value => get('p-tabs')['ui-change']({ detail: { value } });
  const settle = () => new Promise(resolve => setImmediate(resolve));
  detail.open(sid);
  await settle();
  const metric = () => get('ov-stats').data.metrics.find(m => m.key === 'cost');
  assert.equal(metric().value, 0.75);
  assert.match(metric().label, /일부/);
  assert.match(get('t-ov').innerHTML, /\$0\.750\+\?/);
  changeTab('cc');
  assert.match(get('p-cc').innerHTML, /\$0\.750\+\?/);
  changeTab('log');
  assert.equal(get('p-log').data.groups[0].meta.at(-1).value, '$0.750+?');
  changeTab('req');
  await settle();
  const [part, unknown, free] = get('p-runs').runs;
  assert.equal(part.costUsd, 0.75);
  assert.equal(part.tokens.output, undefined);
  assert.equal(part.tokens.input, 10);
  assert.ok(part.notes.some(n => n.value === '일부 비용 미포함'));
  assert.equal(unknown.costUsd, undefined);
  assert.equal(unknown.tokens, undefined);
  assert.equal(free.costUsd, 0);
  assert.equal(free.tokens.output, 0);
  assert.equal(free.approx, false);
  // A repriced request is behind the 'after' cursor, not a new row.
  priceVersion = 'b';
  rows[1] = { ...rows[1], costIncomplete: false };
  await detail.refresh(true);
  await settle();
  assert.equal(get('p-runs').runs[1].costUsd, 0);
});

test('filter URLs round-trip public selections and never serialize prompt search or private parameters', () => {
  const f = { user: 'a/b', source: 'Codex', status: 'waiting', sort: 'tokens', layout: 'board', aux: true, q: 'private' };
  const params = taskQuery(f);
  assert.equal(params.has('q'), false);
  assert.equal(params.toString().includes('private'), false);
  assert.deepEqual(readFilters(params, true), { ...f, q: '' });
  const safe = readFilters(new URLSearchParams('user=raw-id&sort=tokens&aux=1&source=secret&status=other'), false);
  assert.equal(safe.sort, 'recent');
  assert.equal(safe.aux, false);
  assert.equal(safe.user, '');
  assert.equal(safe.source, '');
  assert.equal(safe.status, '');
});

const rows = [
  { sid, status: 'waiting', last_ms: 8, tokens_out: 10, requests: 2, client: 'Claude Code' },
  { sid: 'b', status: 'stalled', last_ms: 1, tokens_in: 5, tokens_out: 8, requests: 1, client: 'Codex', owner: { tenant: 'a', name: '지원' } },
  { sid: 'c', status: 'running', last_ms: 4, requests: 3, client: 'Codex', owner: { tenant: 'a', name: '지원' } },
  { sid: 'd', status: 'idle', last_ms: 5, requests: 6, client: 'SDK', title: '돕기' },
  { sid: 'e', status: 'past', last_ms: 9, requests: 1, client: 'Claude Code', place: 'remote', lastPrompt: 'secret' },
];
test('status buckets stay stable, independently sorted, filtered and paginated', () => {
  const group = f => taskGroups(rows, f);
  assert.deepEqual(group({ sort: 'tokens' }).waiting.map(x => x.sid), ['b', sid]);
  assert.deepEqual(group({ sort: 'requests' }).waiting.map(x => x.sid), [sid, 'b']);
  assert.deepEqual(group({}).done.map(x => x.sid), ['e', 'd']);
  assert.deepEqual(group({ user: 'a', source: 'Codex', q: '지원' }).waiting.map(x => x.sid), ['b']);
  assert.deepEqual(group({ user: 'a', source: 'SDK' }).running, []);
  assert.deepEqual(group({ q: 'SECRET' }).done.map(x => x.sid), ['e']);
  assert.equal(sourceOf(rows[4]), 'Claude Code');
  assert.equal(pageOf(rows, 1, 2).rows[0].sid, 'c');
  assert.deepEqual(pageOf(rows, 4, 2), { rows: [rows[4]], page: 2, pages: 3 });
  assert.deepEqual(pageOf([], 2, 2), { rows: [], page: 0, pages: 1 });
});
test('the board never repeats a prompt or carries raw links, device or private descriptions', () => {
  const row = { ...rows[4], title: '작업 123', firstPrompt: 'secret', links: ['javascript:alert(0)'], device: 'secret-device' };
  const card = boardCard(row);
  assert.equal(card.title, '작업 123');
  assert.equal(JSON.stringify(card).includes('secret'), false);
  assert.equal(JSON.stringify(card).includes('javascript:'), false);
});

const flagged = [
  { sid: 'cost', status: 'running', last_ms: 5, requests: 9, owner: { tenant: 'k2', short: 'dan' },
    flags: [{ id: 'cost', text: '1시간 $31', tone: 'danger' }, { id: 'long', text: '지시 후 4시간째', tone: 'warn' }] },
  { sid: 'calm', status: 'running', last_ms: 4, requests: 2, owner: { tenant: 'k2', short: 'dan' }, flags: [] },
  { sid: 'stuck', status: 'stalled', last_ms: 3, requests: 2, owner: { tenant: 'k1', short: '지원' },
    flags: [{ id: 'stuck', text: '도구 응답 대기', tone: 'warn' }] },
  { sid: 'past', status: 'past', last_ms: 2, requests: 2, owner: { tenant: 'k1', short: '지원' },
    flags: [{ id: 'context', text: '컨텍스트 93%', tone: 'danger' }] },
];
test('board cards show each flag first with its tone, and mark only active work', () => {
  const [cost, calm, stuck, past] = flagged.map(c => boardCard(c, true));
  assert.deepEqual(cost.metrics.slice(0, 2).map(({ text, tone }) => ({ text, tone })),
    [{ text: '1시간 $31', tone: 'danger' }, { text: '지시 후 4시간째', tone: 'warn' }]);
  // The kit tints only the glyph of a warn metric, so a flag without one would read as plain text.
  assert.ok(cost.metrics.slice(0, 2).every(m => m.glyph));
  assert.equal(cost.metrics.at(-1).text, '요청 9건');
  assert.equal(calm.metrics.some(m => m.tone), false);
  assert.deepEqual([cost, calm, stuck, past].map(c => c.attention), [true, false, true, false]);
  // 도구 대기 is already the card's status.
  assert.equal(stuck.statusText, '도구 대기');
  assert.equal(stuck.metrics.some(m => m.tone), false);
  assert.equal(past.metrics[0].text, '컨텍스트 93%');
});

test('주의 shows every flagged active task in its own group, and finished work never counts', () => {
  const ids = groups => Object.entries(groups).map(([key, rows]) => [key, rows.map(c => c.sid)]);
  const groups = taskGroups(flagged, {});
  assert.deepEqual(ids(statusGroups(groups, 'attention')), [['running', ['cost']], ['waiting', ['stuck']]]);
  assert.deepEqual(ids(statusGroups(groups, '')), [['running', ['cost', 'calm']], ['waiting', ['stuck']], ['done', ['past']]]);
  assert.deepEqual(ids(statusGroups(groups, 'running')), [['running', ['cost', 'calm']]]);
  // A group with nothing to look at is left out: its empty text would say that no task is running.
  assert.deepEqual(ids(statusGroups(taskGroups(flagged, { user: 'k1' }), 'attention')), [['waiting', ['stuck']]]);
  assert.deepEqual(ids(statusGroups(taskGroups([flagged[1], flagged[3]], {}), 'attention')), []);
});

test('주의 is kept in the URL for administrators and ignored for everyone else', () => {
  const params = taskQuery(readFilters(new URLSearchParams('status=attention&layout=list'), true));
  assert.equal(params.toString(), 'status=attention&layout=list');
  assert.equal(readFilters(params, true).status, 'attention');
  assert.equal(readFilters(params, false).status, '');
  assert.equal(destination(admin, new URL('/?status=attention', 'https://example.org')).view, 'sessions');
});

test('the owner filter names who has work running, keeps key values and sorts by name', () => {
  const rows = [...flagged, { sid: 'r', status: 'running', owner: { tenant: 'k2', short: 'dan' } }, { sid: 'n', status: 'running' },
    { sid: 'f', status: 'running', owner: { tenant: 'k0', name: '가온' } }];
  assert.deepEqual([...ownerOptions(rows)], [['k0', '가온 · 실행 1'], ['k1', '지원'], ['k2', 'dan · 실행 3']]);
  assert.deepEqual([...ownerOptions([])], []);
});

test('a cut raw record loses its newest messages, and the detail says so', () => {
  const body = JSON.stringify({ model: 'm', messages: ['첫 지시', '둘째 지시', '새 지시'].map(content => ({ role: 'user', content })) });
  const cut = body.slice(0, body.indexOf('새')) + '…[truncated 20 bytes]'; // bounded_body() in src/proxy/raw_io.rs
  const chat = recoverMessages(cut);
  assert.equal(chat.truncated, true);
  assert.deepEqual(chat.messages.map(m => m.content), ['첫 지시', '둘째 지시']);
  const source = readFileSync(new URL('../public/detail.js', import.meta.url), 'utf8');
  const context = { window: {} };
  runInNewContext(readFileSync(new URL('../public/core.js', import.meta.url), 'utf8'), context);
  const recordSource = runInNewContext(source.replace(/^export /gm, '') + '\nrecordSource', context);
  assert.equal(recordSource({ source: 'raw-io', rawRef: { id: 7 }, truncated: chat.truncated }), 'llmux 원문 (가장 최근 요청 #7, 뒷부분 잘림)');
  assert.equal(recordSource({ source: 'raw-io', rawRef: { id: 7 } }), 'llmux 원문 (가장 최근 요청 #7)');
  const requestFailed = runInNewContext(source.replace(/^export /gm, '') + '\nrequestFailed', { window: context.window });
  for (const r of [{ status: 200 }, { status: 499 }, { status: 502 }, { status: 200, aborted: true }])
    assert.equal(!!requestFailed(r), shell.requestState(r) === 'failed', JSON.stringify(r));
});

test('request filters distinguish inflight, failures, empty results and each ingress', () => {
  const doc = { activity: { in_flight: [{ id: 1, started_at_ms: 100, model: 'Gpt', endpoint: 'google' }],
    completed: [{ id: 2, status: 200, duration_ms: 20, at_ms: 50, endpoint: 'open_ai', tokens: { output: 50 } },
      { id: 3, status: 401, at_ms: 80, duration_ms: 1000, account: 'codex:a', tokens: { output: 10 } },
      { id: 4, status: 200, aborted: true, at_ms: 70, duration_ms: 40 },
      { id: 5, status: 499, at_ms: 40, duration_ms: 40 }] } }; // the client hung up: over, not failed
  const ids = opts => activityRows(doc, opts).map(r => r.id);
  assert.deepEqual(ids({}), [1, 3, 4, 2, 5]);
  assert.deepEqual(ids({ status: 'done' }), [2, 5]);
  assert.deepEqual(ids({ sort: 'output' }), [2, 3, 1, 4, 5]);
  assert.deepEqual(ids({ status: 'failed' }), [3, 4]);
  assert.deepEqual(ids({ status: 'running', q: 'GPT' }), [1]);
  assert.deepEqual(ids({ q: 'nope' }), []);
  assert.deepEqual(ids({ q: 'CODEX:' }), [3]);
  assert.deepEqual(activityRows(doc, {}).map(requestOrigin), ['Google', 'Anthropic', 'Anthropic', 'OpenAI', 'Anthropic']);
  assert.equal(sessionIdOf({ user_id: JSON.stringify({ session_id: sid }) }), sid);
  assert.equal(sessionIdOf({ user_id: 'not valid' }), null);
  assert.equal(sessionIdOf({ user_id: '{"session_id":"../api"}' }), null);
});

test('only same-origin control requests send CSRF, and preview URLs cannot mutate', async () => {
  const calls = [];
  const send = async (url, opts) => { calls.push({ url, ...opts }); return Response.json({ accepted: true }); };
  const api = transport(admin, { send });
  await api.get('/api/sessions');
  assert.equal(calls[0].cache, 'no-store');
  assert.equal(calls[0].headers?.['x-llmux-csrf'], undefined);
  assert.deepEqual(await api.post('/api/control/pools/assign', { pool: 'shared' }), { accepted: true });
  assert.equal(calls[1].headers['x-llmux-csrf'], 'one');
  assert.equal(calls[1].headers['content-type'], 'application/json');
  assert.equal(calls[1].body, '{"pool":"shared"}');
  assert.equal(calls[1].redirect, 'error');
  for (const invalid of ['//example.com/api', '/api/../auth', 'https://example.com/api', '/api/session/x']) {
    await assert.rejects(api.post(invalid, {}));
  }
  await assert.rejects(transport(admin, { send, preview: true }).post('/api/access', {}));
  await assert.rejects(transport(member, { send }).get('/api/dashboard'));
  await assert.rejects(transport(manager, { send }).get('/api/session/' + sid));
  assert.equal(calls.length, 2);
});

test('role loss closes sensitive surfaces once and rejects any late successful result', async () => {
  let closed = 0, finish;
  const send = path => path === '/api/sessions'
    ? new Promise(resolve => { finish = resolve; })
    : Response.json({ error: 'forbidden' }, { status: 403 });
  const api = transport(admin, { send, onDenied: () => { closed++; } });
  const slow = api.get('/api/sessions');
  await assert.rejects(api.get('/api/dashboard'), { status: 403 });
  assert.equal(closed, 1);
  finish(Response.json({ sessions: ['private'] }));
  await assert.rejects(slow);
  await assert.rejects(api.get('/api/dashboard'));
  assert.equal(closed, 1);
});
test('errors preserve structured information without echoing non-JSON responses', async () => {
  const conflict = transport(admin, { send: () => Response.json({ error: { type: 'busy' } }, { status: 409 }) });
  await assert.rejects(conflict.post('/api/control/switch', {}), err => err.status === 409 && err.body.error.type === 'busy');
  const broken = transport(admin, { send: () => new Response('secret', { status: 502 }) });
  await assert.rejects(broken.get('/api/dashboard'), err => err.status === 502 && !err.message.includes('secret'));
  const empty = transport(admin, { send: () => new Response('') });
  await assert.rejects(empty.post('/api/control/switch', {}));
});

test('live duration uses session start, waiting and archived work use last activity', () => {
  const now = 100000000;
  const row = { first_ms: now - 5600000, last_ms: now - 200000 };
  assert.equal(taskTime({ ...row, status: 'running' }, now), '1시간 33분째');
  assert.equal(taskTime({ ...row, status: 'idle' }, now), '3분 전');
  assert.equal(taskTime({ ...row, status: 'waiting' }, now), '3분 전');
  assert.equal(taskTime({ status: 'running', first_ms: now - 3000 }, now), '방금 시작');
  assert.equal(taskTime({ status: 'running' }, now), '—');
});

test('the live summary counts distinct tasks by last activity, not total requests', () => {
  const now = 3600000;
  const rows = [{ last_ms: now, requests: 100 }, { last_ms: now - 10000 },
    { last_ms: now - 60000 }, { last_ms: now - 1799999 }, { last_ms: now - 1800000 }, { last_ms: null }];
  const { counts, total } = recentActivity(rows, now);
  assert.equal(total, 4);
  assert.equal(counts.length, 30);
  assert.deepEqual(counts.slice(-3), [0, 1, 2]);
  assert.equal(counts[0], 1);
});

test('controlled Korean errors retain retry guidance and unstructured input never becomes an error message', async () => {
  const send = () => Response.json({ code: 'busy', error: '진행 중인 작업이 있습니다.' }, { status: 409 });
  await assert.rejects(transport(admin, { send }).post('/api/control/switch', {}), { message: '진행 중인 작업이 있습니다.' });
  const unknown = () => Response.json({ error: '<img src=x onerror=alert(1)>secret' }, { status: 500 });
  await assert.rejects(transport(admin, { send: unknown }).get('/api/dashboard'), err => !err.message.includes('secret'));
});

test('a partial price stays visible on the board without marking a known zero incomplete', () => {
  const partial = { costEst: 0.75, costIncomplete: true, flags: [{ id: 'cost', text: '1시간 $25' }] };
  const card = boardCard(partial, true);
  assert.equal(card.costUsd, 0.75);
  assert.ok(card.metrics.some(m => m.text === '일부 비용 미포함'));
  const unknown = boardCard({ ...partial, costEst: 0 }, true);
  assert.equal(unknown.costUsd, undefined);
  assert.ok(unknown.metrics.some(m => m.text.includes('—')));
  for (const restricted of [boardCard(partial), boardCard(partial, false)]) {
    assert.equal(restricted.costUsd, undefined);
    assert.doesNotMatch(JSON.stringify(restricted), /비용|0\.75|\$25|costUsd/);
  }
  const free = boardCard({ costEst: 0, costIncomplete: false }, true);
  assert.equal(free.costUsd, 0);
  assert.ok(!free.metrics.some(m => m.text === '일부 비용 미포함'));
});

test('the board says when a cost uses a default rate, to administrators only', () => {
  const says = (card, admin) => boardCard(card, admin).metrics.some(m => m.text === '기본 단가 포함');
  const estimate = { costEst: 5, group_rate: true };
  assert.equal(says(estimate, true), true);
  assert.equal(says({ ...estimate, group_rate: false }, true), false);
  assert.equal(says({ ...estimate, costEst: 0 }, true), false);
  assert.doesNotMatch(JSON.stringify(boardCard(estimate, false)), /단가|costUsd/);
});

function requestRenderer() {
  // Exercise the actual row renderer without loading the browser-only icon bundle.
  const source = readFileSync(new URL('../public/activity.js', import.meta.url), 'utf8');
  const context = { window:{}, icon:() => '', requestOrigin, requestState: shell.requestState, sessionIdOf };
  runInNewContext(readFileSync(new URL('../public/core.js', import.meta.url), 'utf8'), context);
  return runInNewContext(source.replace(/^import .*;$/gm, '').replace(/^export /gm, '') + '\n({requestRow, copyText})', context);
}

test('the request table and copied rows distinguish partial prices, unknowns and measured zero', () => {
  const { requestRow, copyText } = requestRenderer();
  for (const [priced, cost_usd, tokens, output, cost] of [
    [false, 0.5, { input: 120, output: 0, missing: { output: true } }, '—', '$0.500+?'],
    [false, 0.1, { input: 0, output: 2, missing: { input: true } }, '2', '$0.100+?'],
    [false, 0, null, '—', '—'],
    [true, 0, null, '—', '$0.000'],
    [true, 0, { input: 0, output: 0 }, '0', '$0.000'],
  ]) {
    const row = { id: 4, at: 1000, at_ms: 1000, status: 200, priced, cost_usd, tokens };
    const html = requestRow(row, 0, true);
    assert.ok(html.includes(`<td class="req-cost">${cost}</td>`));
    assert.ok(html.includes(`<td class="req-output">${output}<`));
    if (tokens?.missing?.input) assert.doesNotMatch(html, /<dt>입력<\/dt>/);
    if (tokens?.missing?.output) assert.doesNotMatch(html, /<dt>출력<\/dt>/);
    if (tokens?.input === 0 && !tokens.missing) assert.ok(html.includes('<dt>입력</dt><dd>0</dd>'));
    assert.ok(copyText([row]).endsWith(`\t${output}\t${cost}`));
  }
});

test('request actions keep distinct focus targets when polling changes row order and duration', () => {
  const { requestRow: render } = requestRenderer();
  const row = { id:4, at:1000, at_ms:1000, sid, status:200, duration:30 };
  const targets = (record, index) => [...render(record, index, true).matchAll(/<button [^>]+>/g)]
    .map(([button]) => button.match(/data-request-target="([^"]+)"/)?.[1]);
  const first = targets(row, 0);
  assert.equal(first.length, 4);
  assert.ok(first.every(Boolean), 'expand, raw, open task and copy all need a focus target');
  assert.equal(new Set(first).size, 4);
  assert.deepEqual(targets({ ...row, duration:90 }, 3), first);
  const reused = targets({ ...row, at:5000, at_ms:5000 }, 0);
  assert.ok(!reused.some(key => first.includes(key)), 'request IDs may recur after restart');
});
