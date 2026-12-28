import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { SessionIndex, parseUid, rowSession } from '../lib/sessions.mjs';

const catalog = [
  { id: 'grok-4.7', aliases: ['grok'], max_context: 500000 },
  { id: 'grok-4.7[1m]', max_context: 500000 },
  { id: 'or-free', max_context: 200000 },
  { id: 'gpt-6.3-astra[1m]', aliases: ['astra'], max_context: 1000000, codex_context_window: 872000 },
  { id: 'gpt-6.3-astra', max_context: 272000, codex_context_window: 872000 },
  { id: 'gpt-6.2-sol', aliases: ['sol'], max_context: 500000 },
  { id: 'gpt-6.2-sol[1m]', max_context: 1000000 },
  { id: 'claude-fable-5-2[1m]', aliases: ['fable'], max_context: 1000000 },
  { id: 'claude-opus-4-6[1m]', max_context: 1000000 },
];
const sessionId = 'a1234567-1234-4567-b890-123456789abc';
const user_id = JSON.stringify({ session_id: sessionId });
const row = (id, model, input, extra) => ({ id, user_id, kind: 'request', msg_kind: 'user',
  at_ms: 1000 + id, status: 200, model, tokens: { input }, ...extra });
function card(...completed) {
  const ix = new SessionIndex();
  ix.setModels(catalog);
  ix.ingest({ activity: { completed } });
  return ix.card(ix.sessions.get(sessionId));
}

test('300k of 500k is 60%; neither sub-usages nor earlier turns are current context', () => {
  const c = card(row(1, 'grok-4.7', 100000), row(2, 'grok-4.7', 0, {
    tokens: { input: 10000, cache_read: 245000, cache_creation: 40000, cache_creation_extended: 30000, output: 5000 },
    sub_usage: [{ tokens: { input: 25000, output: 100 } }],
  }));
  assert.equal(c.tokens_in + c.tokens_out, 425100);
  assert.equal(c.context.used, 300000);
  assert.equal(c.context.pct, 0.6);
  assert.deepEqual(c.context.parts, { input: 10000, cacheRead: 245000, cacheWrite: 40000, output: 5000 });
});

test('175k of 200k triggers the warning; crossing capacity does not enlarge it', () => {
  const c = card(row(1, 'openrouter/free', 175000, { group: 'openrouter', context_model: 'or-free' }));
  assert.equal(c.context.pct, 0.875);
  assert.ok(c.flags.some(f => f.id === 'context'));
  assert.equal(card(row(1, 'or-free', 220000)).context.pct, 1.1);
});

test('the latest measured main turn owns model, provider, effort and window after a switch', () => {
  const side = ['count', 'quota', 'subagent', 'title', 'compact', 'recap', 'security', 'suggest', 'progress', 'audit', 'summary', 'status'];
  const c = card(...side.map((msg_kind, i) => row(20 + i, 'astra', 1, { msg_kind })),
    row(10, 'astra', 50, { status: 500 }), row(9, 'astra', 20, { aborted: true }),
    row(8, 'astra', 0), row(7, 'astra', 0, { tokens: null }),
    row(6, 'grok-4.7-build', 300000, { msg_kind: 'other', group: 'grok', effort: 'low' }),
    row(5, 'astra', 1, { at_ms: 1006, msg_kind: 'sdk', group: 'codex' }), row(1, 'astra', 1));
  assert.deepEqual([c.model, c.group, c.effort], ['grok-4.7-build', 'grok', 'low']);
  assert.equal(c.context.pct, 0.6);
  assert.equal(c.mainRequests, 7);
  assert.equal(c.sideRequests, side.length - 1);
  assert.equal(c.subagentRequests, 1);
});

test('variant-aware lookup follows alias ownership without merging twin windows or prices', () => {
  for (const [model, expected] of [[' ASTRA ', 1000000], ['gpt-6.3-astra', 272000], ['sol', 500000],
    ['sol[1M]', 1000000], ['gpt-6.2-sol[1m]', 1000000], ['claude-fable-5-2', 1000000],
    ['grok[1m]', 500000], ['grok-4.7[1m]', 500000], ['grok-4.7-build-fast', 500000], ['claude-opus-4-6[1m]', 1000000]]) {
    assert.equal(card(row(1, model, 10)).context?.window, expected, model);
  }
  const c = card(row(1, 'gpt-6.2-sol', 10), row(2, 'gpt-6.2-sol', 20, { context_model: 'gpt-6.2-sol[1m]' }));
  assert.equal(c.context.window, 1000000);
  assert.deepEqual(c.models, { 'gpt-6.2-sol': 2 });
});

test('the client label follows the protocol but raw Responses uses the public catalog window', () => {
  const turn = { group: 'codex', context_model: 'gpt-6.3-astra[1m]' };
  const via = endpoint => card(row(1, 'gpt-6.3-astra', 750000, { ...turn, endpoint }));
  assert.equal(via('open_ai').context.pct, 0.75);
  assert.ok(!via('open_ai').flags.some(f => f.id === 'context'));
  assert.equal(via('open_ai').kind, 'Codex');
  assert.equal(via('anthropic').context.window, 872000);
  assert.equal(via('anthropic').kind, 'Claude Code');
  const grok = card(row(1, 'grok-4.7', 300000, { group: 'grok', endpoint: 'anthropic' }));
  assert.equal(grok.context.window, 500000);
  assert.equal(via('google').kind, 'Antigravity');
  const alternate = card(row(1, 'grok', 100000, { group: 'grok', endpoint: 'open_ai' }));
  assert.equal(alternate.kind, 'Codex');
  assert.equal(alternate.context.window, 500000);
});

test('Claude Code on a Codex model is full where the backend refuses more, however it was started', () => {
  // Without the settings document of `llmux run` the client assumes 1M; the backend still ends there.
  for (const context_model of ['gpt-6.3-astra', 'gpt-6.3-astra[1m]', 'astra']) {
    const at = input => card(row(1, 'gpt-6.3-astra', input, { group: 'codex', context_model, endpoint: 'anthropic' }));
    assert.equal(at(300000).context.window, 872000, context_model);
    const last = at(910000); // the largest prompt that was accepted
    assert.ok(last.context.pct > 1 && last.flags.some(f => f.id === 'context'), context_model);
  }
});

async function replay(t, ix, turn, kind = 'user') {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'llmux-context-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const file = path.join(dir, 'activity.jsonl');
  fs.writeFileSync(file, JSON.stringify({ ...turn, ts_ms: turn.at_ms, kind }) + '\n');
  await ix.loadHistory(file);
}

test('catalog replacement is atomic and drops old aliases only on success', () => {
  const ix = new SessionIndex();
  ix.setModels(catalog);
  for (const bad of [undefined, {}, [catalog[0], { id: 'sol', aliases: 1 }], [{ id: 'sol', aliases: 'astra' }]]) {
    ix.setModels(bad);
    assert.equal(ix.contextWindow('sol'), 500000);
    assert.equal(ix.contextWindow('astra'), 1000000);
  }
  ix.setModels([{ id: 'grok-4.7', max_context: 400000 }]);
  assert.equal(ix.contextWindow('grok'), null);
  assert.equal(ix.contextWindow('grok-4.7'), 400000);
});

test('a validated picker window survives replay before and after a catalog change', async t => {
  const ix = new SessionIndex();
  await replay(t, ix, row(1, 'gpt-6.3-astra', 300000, { endpoint: 'open_ai', codex_context_window: 600000 }));
  for (const models of [[], catalog, [{ id: 'gpt-6.3-astra', max_context: 272000, codex_context_window: 400000 }]]) {
    ix.setModels(models);
    assert.equal(ix.card(ix.sessions.get(sessionId)).context?.pct, 0.5);
  }
});

test('only the measured picker turn carries its effective cached window, live and on replay', async t => {
  const ix = new SessionIndex();
  ix.setModels(catalog);
  const picker = row(1, 'gpt-6.3-astra', 500000, { endpoint: 'open_ai', group: 'codex',
    context_model: 'gpt-6.3-astra[1m]', codex_context_window: 600000 });
  await replay(t, ix, picker);
  for (const c of [card(picker), ix.card(ix.sessions.get(sessionId))]) {
    assert.equal(c.context.pct, 500000 / 600000);
    assert.ok(c.flags.some(f => f.id === 'context'));
  }
  assert.equal(card(picker, { ...picker, id: 2, codex_context_window: undefined }).context.window, 1000000);
  assert.equal(card({ ...picker, codex_context_window: 872000 }).context.window, 872000);
  assert.equal(card({ ...picker, endpoint: 'anthropic' }).context.window, 872000);
  const opus = card(row(1, 'claude-opus-4-6', 500000, { context_model: 'claude-opus-4-6[1m]' }));
  assert.equal(opus.context.pct, 0.5);
  assert.equal(opus.model, 'claude-opus-4-6');
});

test('only managed base rows use an explicit Codex window above the base default', () => {
  const base = (size, endpoint = 'open_ai') => card(row(1, 'gpt-6.3-astra', 300000,
    { endpoint, group: 'codex', codex_context_window: size }));
  assert.equal(base(500000).context.pct, 0.6);
  assert.ok(!base(500000).flags.some(f => f.id === 'context'));
  assert.equal(base(undefined).context.window, 272000);
  assert.equal(base(500000, 'anthropic').context.window, 872000);
  assert.equal(base(872000).context.window, 872000);
  assert.equal(base('500000').context, null);
  assert.equal(base(Number.MAX_SAFE_INTEGER + 1).context, null);
  assert.equal(base(0).context, null);
});

test('managed Codex threads without user metadata get the same card live and in history', async t => {
  const sid = '12345678-1234-8678-9234-567812345678';
  const turn = row(1, 'gpt-6.3-astra', 500000, { endpoint: 'open_ai', group: 'codex', user_id: undefined,
    codex_session_id: sid, context_model: 'gpt-6.3-astra[1m]', codex_context_window: 600000 });
  const live = new SessionIndex();
  live.ingest({ activity: { in_flight: [turn] } });
  const running = live.card(live.sessions.get(`c-${sid}`));
  assert.equal(running.inflight, 1);
  assert.equal(running.kind, 'Codex');
  assert.equal(running.context, null);
  live.ingest({ activity: { completed: [turn, { ...turn, id: 2, codex_session_id: undefined }] } });
  const history = new SessionIndex();
  await replay(t, history, turn);
  for (const ix of [live, history]) {
    ix.setModels(catalog);
    assert.equal(ix.sessions.size, 1);
    const c = ix.card(ix.sessions.get(`c-${sid}`));
    assert.equal(c.requests, 1);
    assert.equal(c.context.pct, 500000 / 600000);
    assert.equal(c.kind, 'Codex');
    assert.ok(c.flags.some(f => f.id === 'context'));
  }
});

test('metadata and labels cannot join a managed thread, even when the IDs match', () => {
  const ix = new SessionIndex();
  ix.setModels(catalog);
  const id = '12345678-1234-8678-9234-567812345678';
  const managed = row(1, 'gpt-6.3-astra', 150000, { tenant: 'one', user_id: null, endpoint: 'open_ai',
    codex_session_id: id, codex_context_window: 600000 });
  const other = (i, sid) => row(i, 'grok', 300000, { tenant: 'two', user_id: JSON.stringify({ session_id: sid }) });
  const ordinary = other(2, id), reserved = other(3, `c-${id}`);
  ix.ingest({ activity: { completed: [managed, ordinary, reserved], in_flight: [ordinary, reserved] },
    session_labels: { [reserved.user_id]: 'unrelated' } });
  assert.equal(ix.sessions.size, 2);
  const c = ix.card(ix.sessions.get(`c-${id}`));
  assert.deepEqual([c.requests, c.inflight, c.label, c.context.pct, c.owner.tenant], [1, 0, '', 0.25, 'one']);
  assert.equal(ix.card(ix.sessions.get(id)).context.pct, 0.6);
  assert.equal(ix.hourly.get('two').get(0).n, 2);
});

test('only canonical metadata or a proxy-derived Responses key can index a session', () => {
  const id = 'a1234567-1234-8678-9234-567812345678';
  const managed = { endpoint: 'open_ai', codex_session_id: id };
  assert.equal(parseUid(`user_device_session_${id}`).sid, id);
  assert.equal(rowSession({ ...managed, user_id }).sid, sessionId);
  assert.equal(rowSession({ ...managed, user_id: 'bad' }), null);
  assert.equal(rowSession({ ...managed, endpoint: 'google' }), null);
  assert.equal(rowSession({ endpoint: 'open_ai', sid: `c-${id}`, prompt_cache_key: id }), null);
  for (const invalid of [`c-${id}`, id.toUpperCase(), 'a'.repeat(36), 'window', `${id}f`, [id]]) {
    assert.equal(parseUid(JSON.stringify({ session_id: invalid })), null);
    assert.equal(rowSession({ ...managed, codex_session_id: invalid }), null);
    if (typeof invalid === 'string') assert.equal(parseUid(`session_${invalid}`), null);
  }
});

test('no managed card, chat or subagent lookup ever consults a local transcript', async () => {
  const ix = new SessionIndex();
  const id = 'a1234567-1234-8678-9234-567812345678', sid = `c-${id}`;
  ix.addRow(row(1, 'astra', 1, { user_id: null, endpoint: 'open_ai', codex_session_id: id }));
  ix.refreshFiles = () => assert.fail('should not scan transcripts');
  ix.files = { get: () => assert.fail('should not look up transcripts') };
  assert.equal(ix.card(ix.sessions.get(sid)).transcript, null);
  assert.equal((await ix.chat(sid, async () => null)).source, 'none');
  const chat = await ix.chat(sid, async () => ({ request_body: JSON.stringify({ input: 'hi' }) }));
  assert.equal(chat.source, 'raw-io');
  assert.equal(chat.entries[0].text, 'hi');
  assert.equal(ix.subagentChat(sid, 'agent'), null);
});

test('a refusal or malformed usage does not replace the last measured turn', () => {
  const measured = row(1, 'grok', 300000, { endpoint: 'google' });
  for (const extra of [{ price_class: { unbilled: true } }, { status: 302 }, { status: '200' }, { status: 200.5 },
    { tokens: { input: 0, output: 1, missing: { input: true } } }, { tokens: { input: 1, output: 0, missing: { output: true } } },
    { tokens: { input: 1, output: -1 } },
    { tokens: { input: 1, cache_creation: '2' } }, { tokens: { input: 0, output: 0 } }]) {
    const c = card(measured, row(2, 'astra', 500000, { endpoint: 'open_ai', ...extra }));
    assert.equal(c.context.pct, 0.6);
    assert.equal(c.kind, 'Antigravity');
  }
});

test('in-flight labels apply before completion and never replace a measured main turn', () => {
  const ix = new SessionIndex();
  ix.setModels(catalog);
  const running = endpoint => ({ id: 2, user_id, endpoint, kind: 'user', started_at_ms: 2000 });
  for (const [endpoint, kind] of [['google', 'Antigravity'], ['anthropic', 'Claude Code'], ['open_ai', 'Codex']]) {
    ix.ingest({ activity: { in_flight: [running(endpoint)] } });
    assert.equal(ix.card(ix.sessions.get(sessionId)).kind, kind);
  }
  ix.ingest({ activity: { in_flight: [running('open_ai')], completed: [row(1, 'grok', 300000, { endpoint: 'anthropic' })] } });
  const c = ix.card(ix.sessions.get(sessionId));
  assert.equal(c.kind, 'Claude Code');
  assert.equal(c.context.pct, 0.6);
});

test('missing data never invents a window or borrows a prior model’s capacity', () => {
  for (const model of [null, '', 'grok-4.7-builder', 'unknown[1m]', 'claude-opus-4-6', 'sol[1m][1m]']) {
    assert.equal(card(row(1, 'grok', 5000), row(2, model, 200000)).context, null, String(model));
  }
  for (const extra of [{ status: 429 }, { aborted: true }, { tokens: null }, { tokens: {} }, { msg_kind: 'recap' }]) {
    assert.equal(card(row(1, 'grok', 1000, extra)).context, null);
  }
  const ix = new SessionIndex();
  ix.addRow(row(1, 'sol', 200000));
  ix.setModels(catalog);
  for (const max_context of [null, 0, -1, '500000']) {
    ix.setModels([{ id: 'sol', max_context }]);
    assert.equal(ix.card(ix.sessions.get(sessionId)).context, null);
  }
});

test('history restores the selected variant independently of the canonical served id', async t => {
  const ix = new SessionIndex();
  ix.setModels(catalog);
  await replay(t, ix, row(1, 'gpt-6.3-astra', 150000, { context_model: 'gpt-6.3-astra[1m]' }), 'sdk');
  assert.equal(ix.card(ix.sessions.get(sessionId)).context.pct, 0.15);
});
