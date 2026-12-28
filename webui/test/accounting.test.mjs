import test from 'node:test';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import assert from 'node:assert/strict';
import http from 'node:http';
import { once } from 'node:events';
import { SessionIndex } from '../lib/sessions.mjs';
import { avgPerRequest, rowQuote, solveRates } from '../lib/pricing.mjs';

const model = 'claude-opus-5-5';
const sessionId = '40db15d3-b714-404c-a246-91500216eaf1';
const user_id = JSON.stringify({ session_id: sessionId });
const row = { model, user_id, tenant: 'k', at_ms: 1000, status: 200, msg_kind: 'user' };
const rates = { in: 4e-6, out: 20e-6, cr: 0.2e-6, cc: 5e-6, ce: 8e-6, ws: 0.01 };
const hour = ix => ix.hourly.get('k').get(0);
const close = (a, b) => assert.ok(Math.abs(a - b) < 1e-10, `${a} != ${b}`);

test('a partial main turn keeps its measured cost, not a made-up context or a new rate', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'llmux-partial-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const file = join(dir, 'activity.jsonl');
  const rows = [
    { ...row, id: 1, priced: true, cost_usd: 4, explicit_zeros: true, tokens: { input: 1000000, output: 0 } },
    { ...row, id: 2, at_ms: 2000, priced: false, cost_usd: 0.1, tokens: { input: 0, output: 5000, missing: { input: true } } },
    { ...row, id: 3, at_ms: 3000, priced: false, cost_usd: 0, tokens: { input: 8000, output: 0, missing: { output: true } } },
  ];
  await writeFile(file, rows.map(r => JSON.stringify({ ...r, kind: 'user', ts_ms: r.at_ms })).join('\n'));
  for (const replay of [false, true]) {
    const ix = new SessionIndex();
    ix.setModels([{ id: model, max_context: 1000000 }]);
    ix.rates.set(model, rates);
    if (replay) await ix.loadHistory(file);
    else for (const r of rows) ix.addRow(r);
    const c = ix.card(ix.get(sessionId));
    assert.equal(c.context.used, 1000000);
    assert.equal(c.tokens_in + c.tokens_out, 1013000);
    assert.equal(c.costIncomplete, true);
    close(c.costEst, 4.1);
    close(ix.bucketQuote(hour(ix)).cost, 4.1);
  }
});

test('mixed hour prices only historical counters, including their own sub-usage classes', () => {
  const ix = new SessionIndex();
  const sub_usage = [{ tokens: { input: 2000 }, price_class: { fast: true } }];
  ix.addRow({ ...row, id: 1, cost_usd: 4, tokens: { input: 1e6 }, sub_usage });
  ix.addRow({ ...row, id: 2, cost_usd: 0, tokens: { input: 90000 }, sub_usage });
  ix.addRow({ ...row, id: 3, cost_usd: null, tokens: { input: 1000, output: 300, cache_read: 1000,
    cache_creation: 600, cache_creation_extended: 100, web_search_requests: 2 }, sub_usage });
  ix.addRow({ ...row, id: 4, price_class: { unbilled: true }, tokens: { input: 20000 } });
  // Rates can arrive after history. $4 exact + $0.0335 standard + $0.016 fast.
  ix.rates.set(model, rates);
  ix.rates.set(`${model}|fast`, { ...rates, in: 8e-6 });
  close(ix.bucketQuote(hour(ix)).cost, 4.0495);
  close(ix.card(ix.get(sessionId)).costEst, 4.0495);
});

test('live price supersedes a matching history estimate once, in either arrival order', () => {
  for (const price of [0, 0.5]) for (const historyFirst of [true, false]) {
    const ix = new SessionIndex();
    ix.rates.set(model, rates);
    const hist = { ...row, id: 7, _hist: true, cost_usd: null, tokens: { input: 50000 },
      sub_usage: [{ model, tokens: { output: 2000 } }] };
    const live = { ...row, id: 7, cost_usd: price, tokens: hist.tokens, sub_usage: hist.sub_usage };
    for (const r of historyFirst ? [hist, live, live] : [live, hist, live]) ix.addRow(r);
    const bucket = hour(ix);
    assert.equal(bucket.n, 1);
    assert.equal(ix.rowsFor(sessionId).length, 1);
    close(ix.bucketQuote(bucket).cost, price);
    close(ix.card(ix.get(sessionId)).costEst, price);
  }
});

test('persisted quotes replay; a current dashboard price replaces them without counting twice', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'llmux-pricing-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const file = join(dir, 'activity.jsonl');
  const stored = { ...row, id: 1, ts_ms: 1000, kind: 'user', priced: true, cost_usd: 3, tokens: { input: 1000 } };
  const missing = { ...stored, id: 2, priced: false, cost_usd: 0 };
  const free = { ...stored, id: 3, cost_usd: 0 };
  await writeFile(file, [stored, missing, free].map(r => JSON.stringify(r)).join('\n'));
  for (const historyFirst of [true, false]) {
    const ix = new SessionIndex();
    ix.rates.set(model, rates);
    if (historyFirst) {
      await ix.loadHistory(file);
      close(ix.bucketQuote(hour(ix)).cost, 3.004);
      close(ix.card(ix.get(sessionId)).costEst, 3.004);
      ix.addRow({ ...stored, tenant: 'other', user_id: null, cost_usd: 9 });
      const other = ix.hourly.get('other').get(0);
      assert.equal(other.n, 1);
      close(ix.bucketQuote(other).cost, 9);
      assert.equal(hour(ix).n, 3);
      close(ix.bucketQuote(hour(ix)).cost, 3.004);
    }
    const live = { ...stored, cost_usd: 0 };
    ix.addRow(live);
    if (!historyFirst) await ix.loadHistory(file);
    ix.addRow(live);
    assert.equal(hour(ix).n, 3);
    assert.equal(ix.rowsFor(sessionId).length, 3);
    close(ix.bucketQuote(hour(ix)).cost, 0.004);
    close(ix.card(ix.get(sessionId)).costEst, 0.004);
  }
});

test('reused request ids never move charges between hours, sessions or tenants', () => {
  const nextId = '40db15d3-b714-404c-a246-91500216eaf2';
  for (const historyFirst of [true, false]) for (const [cost_usd, priced] of [[4, true], [0, true], [2, false]]) {
    const ix = new SessionIndex();
    const hist = { ...row, id: 1, at_ms: 3599999, cost_usd, priced, _hist: true };
    const live = { ...row, id: 1, at_ms: 3600000, cost_usd: 0, priced: true, user_id: JSON.stringify({ session_id: nextId }) };
    const other = { ...live, tenant: 'other', cost_usd: 9, user_id: JSON.stringify({ session_id: '40db15d3-b714-404c-a246-91500216eaf3' }) };
    for (const r of historyFirst ? [hist, live, other] : [other, live, hist]) ix.addRow(r);
    ix.addRow({ ...live, cost_usd: 1 }); // exact timestamp: only the new quote changes
    assert.equal(ix.rowsFor(sessionId).length, 1);
    assert.equal(ix.rowsFor(nextId).length, 1);
    assert.equal(ix.sessions.size, 3);
    assert.equal(ix.card(ix.get(sessionId)).costIncomplete, !priced);
    close(ix.card(ix.get(sessionId)).costEst, cost_usd);
    close(ix.card(ix.get(nextId)).costEst, 1);
    for (const [tenant, h, amount] of [['k', 0, cost_usd], ['k', 1, 1], ['other', 1, 9]]) {
      const bucket = ix.hourly.get(tenant).get(h);
      assert.equal(bucket.n, 1);
      close(ix.bucketQuote(bucket).cost, amount);
    }
  }
});

test('web restart after dashboard eviction keeps the request quote despite a new free rate', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'llmux-quote-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const file = join(dir, 'activity.jsonl');
  const quote = { ...row, id: 11, priced: true, cost_usd: 4, tokens: { input: 1e6 } };
  await writeFile(file, JSON.stringify({ ...quote, ts_ms: row.at_ms, kind: 'user' }));
  for (const completed of [[{ ...quote, kind: 'request' }], []]) {
    const ix = new SessionIndex();
    await ix.loadHistory(file);
    ix.ingest({ activity: { completed }, usage_stats: [{ model, gran: 'hour', priced: true, cost_usd: 0, tokens_in: 1e6 }] });
    assert.equal(ix.rates.get(model).in, 0);
    assert.equal(hour(ix).n, 1);
    close(ix.bucketQuote(hour(ix)).cost, 4);
    close(ix.card(ix.get(sessionId)).costEst, 4);
  }
});

test('a live missing rate removes a stale quote and rebuckets the request once in either order', () => {
  const history = { ...row, id: 8, model: 'vendor/override-only', _hist: true, priced: true, cost_usd: 3, tokens: { input: 1000 } };
  const live = { ...history, _hist: false, priced: false, cost_usd: 0 };
  for (const order of [[history, live], [live, history]]) {
    const ix = new SessionIndex();
    for (const r of [...order, live]) ix.addRow(r);
    const card = () => ix.card(ix.get(sessionId), 2000);
    const bucket = () => ix.usersView(null, [], 2000)[0].hourly.at(-1);
    assert.equal(bucket().req, 1);
    assert.equal(card().requests, 1);
    assert.equal(bucket().costIncomplete, true);
    assert.equal(card().costIncomplete, true);
    close(card().costEst, 0);
    close(bucket().cost, 0);
    ix.rates.set(live.model, rates);
    close(card().costEst, 0.004);
    close(bucket().cost, 0.004);
    ix.addRow({ ...live, priced: true }); // zero override, not a missing quote
    close(card().costEst, 0);
    close(bucket().cost, 0);
    assert.equal(bucket().costIncomplete, false);
    assert.equal(card().costIncomplete, false);
  }
});

test('partial main and sub-inference quotes survive replay and live updates without repricing', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'llmux-partial-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const file = join(dir, 'activity.jsonl');
  const main = { ...row, id: 1, priced: false, cost_usd: 4, tokens: { input: 1e6 },
    sub_usage: [{ model: 'unknown', tokens: { output: 1e6 } }] };
  const sub = { ...main, id: 2, model: 'unknown', cost_usd: 2, sub_usage: [{ model, tokens: { output: 1e5 } }] };
  const live = [main, sub].map(r => ({ ...r, kind: 'request' }));
  await writeFile(file, live.map(r => JSON.stringify({ ...r, ts_ms: r.at_ms, kind: 'user' })).join('\n'));
  for (const replay of [false, true]) {
    const ix = new SessionIndex();
    if (replay) await ix.loadHistory(file);
    else ix.ingest({ activity: { completed: live } });
    const check = (cost, incomplete) => {
      const card = ix.card(ix.get(sessionId), 2000);
      const bucket = ix.usersView(null, [card], 2000)[0].hourly.at(-1);
      assert.equal(bucket.req, 2);
      assert.equal(card.requests, 2);
      close(card.costEst, cost);
      close(card.cost1h, cost);
      close(bucket.cost, cost);
      assert.equal(card.costIncomplete, incomplete);
      assert.equal(bucket.costIncomplete, incomplete);
    };
    check(6, true);
    assert.equal(ix.rowsFor(sessionId)[0].priced, false);
    assert.equal(ix.rowsFor(sessionId)[0].cost_usd, 4);
    // The aggregate doesn't say which components were included, even if rates arrive later.
    ix.rates.set(model, rates);
    ix.rates.set('unknown', rates);
    ix.avg.set('unknown', 99);
    close(rowQuote(main, ix.rates, ix.avg).cost, 4);
    close(rowQuote(sub, ix.rates, ix.avg).cost, 2);
    check(6, true);
    ix.addRow({ ...main, priced: true }); // same dollar amount, but now complete
    ix.addRow({ ...main, priced: true });
    assert.equal(ix.get(sessionId).quoteVersion, 1);
    check(6, true);
    ix.addRow({ ...sub, priced: true });
    check(6, false);
    // The daemon may know a component is free without identifying which one.
    ix.addRow({ ...sub, cost_usd: 0 });
    check(4, true);
  }
});

test('a managed picker card refreshes when its quote becomes complete', () => {
  const ix = new SessionIndex();
  const sid = '12345678-1234-8678-9234-567812345678';
  const call = { ...row, id: 15, endpoint: 'open_ai', user_id: null, codex_session_id: sid,
    model: 'gpt-6.3-astra', cost_usd: 4, priced: false, tokens: { input: 500000 },
    sub_usage: [{ model: 'unknown', tokens: { output: 32 } }] };
  ix.addRow({ ...call, _hist: true });
  const s = ix.sessions.get(`c-${sid}`);
  assert.equal(ix.card(s).costIncomplete, true);
  ix.addRow({ ...call, priced: true });
  assert.equal(s.quoteVersion, 1);
  assert.equal(ix.card(s).costIncomplete, false);
  close(ix.card(s).costEst, 4);
  assert.equal(hour(ix).n, 1);
});

test('session HTTP poll refreshes on quote-only and estimate-only changes', async t => {
  // Use the real handler on an ephemeral loopback port, without contacting a daemon.
  const request = globalThis.fetch;
  const create = http.createServer;
  let index, server;
  const env = process.env;
  process.env = { BIND: '127.0.0.1', PORT: '0', LLMUX_CONFIG: '/dev/null' };
  t.after(() => { process.env = env; });
  t.mock.method(console, 'log', () => {});
  t.mock.method(globalThis, 'fetch', async () => Response.json({ models: [] }));
  t.mock.method(globalThis, 'setInterval', () => ({ unref() {} }));
  t.mock.method(SessionIndex.prototype, 'loadHistory', async function () { index = this; });
  t.mock.method(SessionIndex.prototype, 'refreshFiles', () => {});
  t.mock.method(http, 'createServer', handler => (server = create(handler)));
  await import('../server.mjs');
  t.after(() => server.close());
  if (!server.listening) await once(server, 'listening');
  const sid = '12345678-1234-8678-9234-567812345678';
  const call = { ...row, id: 25, endpoint: 'open_ai', user_id: null, codex_session_id: sid,
    cost_usd: 0, priced: false, tokens: { input: 1e6 }, sub_usage: [{ model: 'unknown', tokens: { output: 5 } }] };
  const url = `http://127.0.0.1:${server.address().port}/api/session/c-${sid}`;
  const poll = async (v = '') => (await request(`${url}?v=${v}`)).json();
  index.addRow(call);
  index.addRow({ ...row, id: 24, user_id: JSON.stringify({ session_id: sid }), tenant: 'other', cost_usd: 9 });
  const first = await poll();
  assert.equal(first.card.sid, `c-${sid}`);
  assert.equal(first.card.costIncomplete, true);
  assert.equal(first.card.costEst, 0);
  const requests = async () => (await (await request(`${url}/requests`)).json()).rows;
  const firstPage = await requests();
  assert.deepEqual(firstPage.map(r => [r.id, r.cost, r.costIncomplete]), [[25, 0, true]]);
  assert.doesNotMatch(JSON.stringify(firstPage), /user_id|codex_session_id|"sid"/);
  assert.equal((await poll(first.v)).same, true);
  index.addRow({ ...call, priced: true });
  const updated = await poll(first.v);
  assert.ok(updated.priceVersion);
  assert.notEqual(updated.priceVersion, first.priceVersion);
  assert.equal(updated.card.costIncomplete, false);
  assert.equal(updated.card.costEst, 0);
  index.addRow({ ...call, id: 26, sub_usage: [], cost_usd: 0 });
  const unquoted = await poll();
  index.ingest({ usage_stats: [{ gran: 'hour', model, tokens_in: 1e6, cost_usd: 3, priced: true }] });
  const estimated = await poll(unquoted.v);
  assert.equal(estimated.card?.costEst, 3);
  assert.deepEqual((await requests()).map(r => [r.cost, r.costIncomplete]), [[3, true], [0, false]]);
  assert.equal((await poll(estimated.v)).same, true);
  index.addRow({ ...call, id: 26, sub_usage: [], cost_usd: 0, priced: true });
  index.addRow({ ...call, id: 27, sub_usage: [], cost_usd: null, priced: undefined, _hist: true });
  index.ingest({ usage_stats: [] });
  const unknown = await poll();
  assert.equal(unknown.card.costEst, 0);
  assert.equal(unknown.card.costIncomplete, true);
  index.ingest({ usage_stats: [{ gran: 'hour', model, tokens_in: 1e6, cost_usd: 0, rate_known: true, priced: false }] });
  const free = await poll(unknown.v);
  assert.equal(free.card?.costEst, 0);
  assert.equal(free.card.costIncomplete, false);
  assert.equal((await poll(free.v)).same, true);
  assert.deepEqual((await requests()).map(r => [r.id, r.cost, r.costIncomplete]), [[27, 0, false], [26, 0, false], [25, 0, false]]);
  index.setModels([{ id: model, max_context: 2000000 }]);
  const withContext = await poll(free.v);
  assert.equal(withContext.priceVersion, free.priceVersion);
  assert.equal(withContext.card.context.pct, 0.5);
  assert.equal((await poll(withContext.v)).same, true);
  // The two request prices move in opposite directions. Neither a total nor
  // a count of incomplete rows identifies the now stale detail page.
  index.addRow({ ...call, id: 28, model: 'second', sub_usage: [], cost_usd: null, priced: undefined, _hist: true });
  const prices = (a, b) => index.ingest({ usage_stats: [[model, a], ['second', b]].map(([model, cost_usd]) =>
    ({ gran: 'hour', model, tokens_in: 1e6, priced: true, cost_usd })) });
  prices(3, 4);
  const one = await poll();
  assert.equal(one.card.costEst, 7);
  prices(4, 3);
  const swapped = await poll(one.v);
  assert.equal(swapped.card?.costEst, 7);
  assert.notEqual(swapped.priceVersion, one.priceVersion);
  const page = await requests();
  assert.deepEqual(page.filter(r => r.id >= 27).map(r => [r.id, r.cost]), [[28, 3], [27, 4]]);
  prices(4, 3);
  assert.equal((await poll(swapped.v)).same, true);
});

test('a live subtotal replaces only its legacy estimate, leaving free and unquoted rows intact', () => {
  const ix = new SessionIndex();
  ix.rates.set(model, rates);
  const legacy = { ...row, id: 1, _hist: true, tokens: { input: 1e6 } };
  ix.addRow(legacy);
  ix.addRow({ ...legacy, id: 2 });
  ix.addRow({ ...legacy, id: 3, priced: true, cost_usd: 0 });
  close(ix.bucketQuote(hour(ix)).cost, 8);
  const partial = { ...legacy, _hist: false, priced: false, cost_usd: 3, sub_usage: [{ model: 'extra', tokens: { input: 100 } }] };
  ix.addRow(partial);
  ix.addRow(partial);
  close(ix.bucketQuote(hour(ix)).cost, 7);
  close(ix.card(ix.get(sessionId)).costEst, 7);
  assert.equal(ix.card(ix.get(sessionId)).costIncomplete, true);
  ix.addRow({ ...partial, priced: true, cost_usd: 0 });
  close(ix.bucketQuote(hour(ix)).cost, 4);
  assert.equal(ix.card(ix.get(sessionId)).costIncomplete, false);
});

test('missing daemon prices are estimated; explicit zeroes remain authoritative', () => {
  const ix = new SessionIndex();
  const missing = { ...row, id: 1, priced: false, cost_usd: 0, tokens: { input: 10000 } };
  const free = { ...missing, id: 2, priced: true };
  ix.rates.set(model, rates);
  ix.addRow(missing);
  ix.addRow(free);
  close(rowQuote(missing, ix.rates).cost, 0.04);
  close(rowQuote(free, ix.rates).cost, 0);
  close(ix.bucketQuote(hour(ix)).cost, 0.04);
  close(ix.card(ix.get(sessionId)).costEst, 0.04);
  ix.addRow({ ...missing, priced: true });
  close(ix.bucketQuote(hour(ix)).cost, 0);
  close(ix.card(ix.get(sessionId)).costEst, 0);
});

test('a partial hour retains rate evidence for an unquoted request outside the live tail', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'llmux-history-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const file = join(dir, 'activity.jsonl');
  await writeFile(file, JSON.stringify({ ...row, ts_ms: 1000, id: 1, kind: 'user', explicit_zeros: true, tokens: { input: 1e6, output: 0 } }));
  const ix = new SessionIndex();
  await ix.loadHistory(file);
  const check = (sample, usd, incomplete) => {
    ix.ingest({ activity: { completed: [] }, usage_stats: [sample], model_usage: [sample] });
    const card = ix.card(ix.get(sessionId), 2000);
    const bucket = ix.usersView(null, [card], 2000)[0].hourly.at(-1);
    close(card.costEst, usd);
    close(bucket.cost, usd);
    assert.equal(card.costIncomplete, incomplete);
    assert.equal(bucket.costIncomplete, incomplete);
  };
  const first = { model, gran: 'hour', requests: 1, tokens_in: 1e6, cost_usd: 4, priced: true };
  check(first, 4, false);
  const partial = { ...first, requests: 2, tokens_in: 2e6, cost_usd: 8, priced: false, missing: { output: true }, rate_known: true };
  check(partial, 4, false);
  assert.equal(ix.avg.has(model), false, 'an incomplete aggregate is not a per-request average');
  check({ ...partial, rate_known: false }, 0, true);
  check({ ...partial, cost_usd: 0 }, 0, false);
  check({ ...partial, tokens_out: 500 }, 0, true); // one equation cannot determine two rates
  check(partial, 4, false);
});

test('partial hours solve measured classes but cannot establish unseen output rates', () => {
  const ix = new SessionIndex();
  const sample = { model, gran: 'hour', priced: false, rate_known: true, missing: { output: true },
    tokens_in: 3e6, cost_usd: 12, price_classes: [
      { class: { fast: true }, tokens: { input: 1e6 }, cost_usd: 8 },
      { class: { unbilled: true }, tokens: { input: 1e6 }, cost_usd: 0 },
    ] };
  ix.addRow({ ...row, id: 1, tokens: { input: 1e6 }, sub_usage: [{ price_class: { fast: true }, tokens: { input: 1e6 } }] });
  ix.ingest({ usage_stats: [sample] });
  const card = () => ix.card(ix.get(sessionId), 2000);
  close(card().costEst, 12);
  close(ix.bucketQuote(hour(ix)).cost, 12);
  assert.equal(card().costIncomplete, false);
  ix.addRow({ ...row, id: 2, tokens: { output: 1 } });
  close(card().costEst, 12);
  assert.equal(card().costIncomplete, true);
  assert.equal(ix.usersView(null, [card()], 2000)[0].hourly.at(-1).costIncomplete, true);
  assert.equal(solveRates([{ ...sample, rate_known: false }]).size, 0);
});

test('new partial samples cannot erase an independently recoverable rate', () => {
  const input = { model, gran: 'hour', priced: true, rate_known: true, tokens_in: 1e6, cost_usd: 4 };
  const mixed = { ...input, priced: false, missing: { input: true }, tokens_in: 0, tokens_out: 50000, cache_read: 1e6, cost_usd: 1.2 };
  // The day overlaps both hours and adds no independent equation.
  const day = { ...mixed, gran: 'day', tokens_in: 1e6, cost_usd: 5.2 };
  for (const samples of [[input, mixed], [day, mixed, input], [mixed, day, input]]) {
    const ix = new SessionIndex();
    ix.ingest({ usage_stats: samples });
    ix.addRow({ ...row, id: 1, tokens: { input: 1e6 } });
    const card = () => ix.card(ix.get(sessionId), 2000);
    close(card().costEst, 4);
    assert.equal(card().costIncomplete, false);
    ix.addRow({ ...row, id: 2, tokens: { input: 1e6, output: 50000 } });
    close(card().costEst, 8);
    close(ix.bucketQuote(hour(ix)).cost, 8);
    assert.equal(card().costIncomplete, true);
  }
  // The two inseparable columns come before the independently known one.
  const late = solveRates([{ ...mixed, tokens_in: 1e6, cache_read: 0, cost_usd: 5 },
    { ...input, tokens_in: 0, cache_read: 1e6, cost_usd: 0.2 }]).get(model);
  close(late.cr * 1e6, 0.2);
  assert.equal(late.in, undefined);
  assert.equal(late.out, undefined);
});

test('a free multi-counter override is evidence only for the measured columns', () => {
  const ix = new SessionIndex();
  const sample = { model, gran: 'hour', tokens_in: 1e6, cache_read: 200000,
    priced: false, missing: { output: true }, rate_known: true, cost_usd: 0 };
  ix.ingest({ usage_stats: [sample] });
  ix.addRow({ ...row, id: 1, tokens: { input: 112, cache_read: 87 } });
  const card = () => ix.card(ix.get(sessionId), 2000);
  assert.equal(card().costEst, 0);
  assert.equal(card().costIncomplete, false);
  ix.addRow({ ...row, id: 2, tokens: { output: 1 } });
  assert.equal(card().costIncomplete, true);
  // A newly observed independent output rate does not change the free sides.
  ix.ingest({ usage_stats: [sample, { ...sample, tokens_in: 1e6, tokens_out: 10, cost_usd: 0.0002 }] });
  close(card().costEst, 0.00002);
  assert.equal(card().costIncomplete, false);
});

test('local and native counts never supply or dilute an inference average, including advisor-only work', () => {
  const sample = { model, requests: 3, non_inference_requests: 2, priced: true, cost_usd: 6, sub_cost_usd: 2 };
  assert.equal(avgPerRequest([sample]).get(model), 4);
  assert.equal(avgPerRequest([{ ...sample, requests: 2, cost_usd: 2 }]).size, 0);
  assert.equal(avgPerRequest([{ ...sample, requests: 2, cost_usd: 0, sub_cost_usd: 0 }]).size, 0);
  const ix = new SessionIndex();
  ix.ingest({ model_usage: [sample] });
  ix.addRow({ ...row, id: 1, tokens: { input: 1 }, sub_usage: [{ tokens: { input: 1 } }] });
  const card = ix.card(ix.get(sessionId), 2000);
  close(card.costEst, 4);
  assert.equal(card.costIncomplete, true);
  const bucket = ix.usersView(null, [card], 2000)[0].hourly.at(-1);
  close(bucket.cost, 4);
  assert.equal(bucket.costIncomplete, true);
});

test('model averages and hourly solver distinguish unknown rates from free rates', () => {
  const rows = [
    { model: 'unknown', priced: false, cost_usd: 0.1 },
    { model: 'legacy', cost_usd: 0 },
    { model: 'free', priced: true, cost_usd: 0 },
  ].map(r => ({ ...r, gran: 'hour', tokens_in: 1e6, requests: 1 }));
  const avg = avgPerRequest(rows), solved = solveRates(rows);
  assert.deepEqual([...avg], [['free', 0]]);
  assert.deepEqual([...solved.keys()], ['free']);
  assert.equal(solved.get('free').in, 0);
});

test('no session: charge averages only on unpriced requests with usage, never sub-inferences', () => {
  const ix = new SessionIndex();
  ix.avg.set(model, 2);
  const hist = { ...row, id: 1, user_id: null, tokens: { input: 42 }, sub_usage: [{ tokens: { input: 5 } }] };
  ix.addRow(hist);
  ix.addRow({ ...hist, id: 2, status: 502, tokens: null });
  ix.addRow({ ...hist, id: 3 });
  ix.addRow({ ...hist, cost_usd: 0.25 });
  assert.equal(hour(ix).n, 3);
  assert.equal(hour(ix).err, 1);
  close(ix.bucketQuote(hour(ix)).cost, 2.25);
});

test('unquoted dispatched failures stay incomplete across replay until a matching live quote arrives', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'llmux-unmeasured-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const file = join(dir, 'activity.jsonl');
  const failed = { ...row, kind: 'user', id: 1, ts_ms: row.at_ms, account: 'fixture', group: 'claude',
    tokens: null, method: 'POST', path: '/v1/messages', status: 502 };
  await writeFile(file, JSON.stringify(failed));
  const ix = new SessionIndex();
  await ix.loadHistory(file);
  ix.ingest({ activity: { completed: [] }, model_usage: [{ model, price_class: {}, requests: 1, cost_usd: 9, priced: true }] });
  const check = incomplete => {
    const card = ix.card(ix.get(sessionId), 2000);
    const bucket = ix.usersView(null, [card], 2000)[0].hourly.at(-1);
    assert.deepEqual([card.costEst, card.costIncomplete, card.requests], [0, incomplete, 1]);
    assert.deepEqual([bucket.cost, bucket.costIncomplete, bucket.req], [0, incomplete, 1]);
  };
  check(true);
  ix.addRow({ ...failed, priced: false, cost_usd: 0 });
  check(true);
  ix.addRow({ ...failed, priced: true, cost_usd: 0 });
  check(false);
});

async function coverageFile(t) {
  const dir = await mkdtemp(join(tmpdir(), 'llmux-zero-defaults-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  return join(dir, 'activity.jsonl');
}

test('legacy zero defaults stay uncertain after history load unless the writer recorded coverage', async t => {
  const file = await coverageFile(t);
  const tokens = { input: 0, output: 0 };
  const old = { ...row, kind: 'user', id: 1, ts_ms: row.at_ms, account: 'fixture', group: 'claude',
    tokens, method: 'POST', path: '/v1/messages', status: 502 };
  for (const [extra, gap] of [[{}, true], [{ explicit_zeros: true }, false],
    [{ tokens: { input: 5, output: 1 }, sub_usage: [{ tokens }] }, true],
    [{ path: '/v1/messages/count_tokens' }, false], [{ price_class: { unbilled: true } }, false]]) {
    await writeFile(file, JSON.stringify({ ...old, ...extra }));
    const ix = new SessionIndex();
    ix.rates.set(model, rates);
    await ix.loadHistory(file);
    const card = ix.card(ix.get(sessionId), 2000);
    assert.deepEqual([card.costIncomplete, ix.bucketQuote(hour(ix)).costIncomplete], [gap, gap]);
    const saved = [...ix.get(sessionId).rows.values()][0];
    assert.deepEqual((saved.sub_usage?.[0] ?? saved).tokens.missing, gap ? { input: true, output: true } : undefined);
  }
});

test('one-sided legacy zeros keep the measured subtotal but not a complete price or context', async t => {
  const file = await coverageFile(t);
  const inputOnly = { input: 1e6, output: 0 };
  const outputOnly = { input: 0, output: 50000 };
  const legacy = { ...row, ts_ms: row.at_ms, id: 1, kind: 'user', group: 'claude' };
  for (const [fields, usd, missing, partial] of [
    [{ tokens: inputOnly }, 4, { output: true }, true],
    [{ tokens: outputOnly }, 1, { input: true }, true],
    [{ tokens: { ...outputOnly, cache_read: 1e6 } }, 1.2, { input: true }, true],
    [{ tokens: inputOnly, sub_usage: [{ tokens: outputOnly }] }, 5, { output: true }, true],
    [{ tokens: inputOnly, sub_usage: [{ tokens: { ...outputOnly, missing: { input: true } } }] }, 5, undefined, true],
    [{ tokens: inputOnly, explicit_zeros: true }, 4, undefined, false],
    [{ tokens: inputOnly, cost_usd: 3, priced: true }, 3, { output: true }, false],
    [{ tokens: { input: 0, output: 0, missing: { output: true } } }, 0, { output: true }, true],
  ]) {
    await writeFile(file, JSON.stringify({ ...legacy, ...fields }));
    const ix = new SessionIndex();
    ix.setModels([{ id: model, max_context: 1e6 }]);
    ix.rates.set(model, rates);
    await ix.loadHistory(file);
    const card = ix.card(ix.get(sessionId));
    const bucket = ix.bucketQuote(hour(ix));
    const [saved] = ix.rowsFor(sessionId);
    close(card.costEst, usd);
    close(bucket.cost, usd);
    assert.deepEqual([card.costIncomplete, bucket.costIncomplete], [partial, partial]);
    assert.deepEqual(saved.tokens.missing, missing);
    if (fields.sub_usage) assert.deepEqual(saved.sub_usage[0].tokens.missing, { input: true });
    assert.equal(!!card.context, !missing);
  }
});

test('unquoted activity cannot inherit another provider’s average or model rate', () => {
  const shared = { gran: 'hour', model: 'unlisted', requests: 1, tokens_in: 1e6, group_rate: true, priced: true, rate_known: true };
  const samples = [{ ...shared, group: 'claude', cost_usd: 5 }, { ...shared, group: 'grok', cost_usd: 2 }];
  for (const rows of [samples, [...samples].reverse()]) {
    for (const solve of [true, false]) {
      const ix = new SessionIndex();
      ix.ingest({ model_usage: rows, usage_stats: solve ? rows : [] });
      const charge = { ...row, model: shared.model, tokens: { input: 1e6, output: 0 } };
      ix.addRow({ ...charge, id: 1, group: 'claude' });
      ix.addRow({ ...charge, id: 2, group: 'grok' });
      ix.addRow({ ...charge, id: 3, group: 'openrouter' });
      ix.addRow({ ...charge, id: 4 }); // no safe choice for older history
      ix.addRow({ ...charge, id: 5, group: 'grok', sub_usage: [{ tokens: charge.tokens }] });
      const amounts = ix.rowsFor(sessionId).sort((a, b) => a.id - b.id).map(r => ix.quote(r));
      assert.deepEqual(amounts.map(r => r.cost), [5, 2, 0, 0, solve ? 4 : 2]);
      assert.deepEqual(amounts.map(r => r.costIncomplete), [false, false, true, true, !solve]);
      assert.deepEqual(amounts.map(r => !!r.group_rate), [true, true, false, false, true]);
      assert.equal(ix.bucketQuote(hour(ix)).cost, solve ? 11 : 9);
      assert.equal(ix.card(ix.get(sessionId), 2000).costEst, solve ? 11 : 9);
    }
  }
});

test('a provider-wide price stays distinct from a model rate across matching quote updates', () => {
  const ix = new SessionIndex();
  const base = { ...row, model: 'claude-future-9', id: 1, tokens: { input: 1e6, output: 0 }, cost_usd: 5, priced: true, group_rate: true };
  ix.addRow({ ...base, _hist: true });
  const check = (estimated, value) => {
    const c = ix.card(ix.get(sessionId), 2000), b = ix.bucketQuote(hour(ix));
    assert.deepEqual([c.costEst, b.cost, c.costIncomplete, b.costIncomplete], [value, value, false, false]);
    assert.deepEqual([!!c.group_rate, !!b.group_rate], [estimated, estimated]);
  };
  check(true, 5);
  ix.addRow({ ...base, group_rate: false });
  check(false, 5);
  ix.addRow({ ...base });
  check(true, 5);
  ix.addRow({ ...base, group_rate: false, cost_usd: 0 });
  check(false, 0);
});

test('legacy estimates carry the provider default through nested usage, averages and history', async () => {
  const ix = new SessionIndex();
  const model = 'claude-future-9';
  const usage = { gran: 'hour', model, tokens_in: 1e6, cost_usd: 5, group_rate: true, priced: true, requests: 1 };
  const original = { ...row, id: 1, tokens: { input: 1e6, output: 0 }, model };
  ix.addRow(original);
  for (const gran of [null, 'hour']) {
    ix.ingest({ model_usage: [usage], usage_stats: gran ? [usage] : [] });
    const card = ix.card(ix.get(sessionId), 2000), bucket = ix.bucketQuote(hour(ix));
    assert.deepEqual([card.costEst, card.group_rate, bucket.cost, bucket.group_rate], [5, true, 5, true]);
  }
  ix.addRow({ ...row, id: 2, price_class: { non_inference: true }, sub_usage: [original] });
  assert.equal(ix.bucketQuote(hour(ix)).cost, 10);
  assert.equal(ix.quote(ix.rowsFor(sessionId).find(r => r.id === 2)).group_rate, true);
  ix.ingest({ model_usage: [{ ...usage, group_rate: false }], usage_stats: [] });
  assert.equal(ix.card(ix.get(sessionId)).group_rate, false);
  assert.equal(ix.bucketQuote(hour(ix)).group_rate, false);
});

test('missing historical usage stays separate from a measured zero, a free count and a priced advisor', () => {
  const dispatched = { ...row, id: 1, group: 'claude', account: 'fixture', method: 'POST', path: '/v1/messages', tokens: null };
  for (const [extra, expected, gap] of [
    [{}, 0, true], [{ tokens: {} }, 0, true], [{ tokens: { input: 0, output: 0 } }, 0, false],
    [{ path: '/v1/messages/count_tokens?beta=1' }, 0, false],
    [{ path: '/v1beta/models/argon:countTokens?alt=json' }, 0, false],
    [{ path: '/v1beta/v1beta/models/models%2Fneon%3AcountTokens' }, 0, false],
    [{ path: '/v1beta/models/x:generateContent?method=:countTokens' }, 0, true],
    [{ path: '/v1beta/models/%FF:countTokens' }, 0, true],
    [{ path: '/v1beta/models/:countTokens' }, 0, true],
    [{ path: '/v1beta/models/x:countTokens', method: 'GET' }, 0, true],
    [{ path: '/v1/messages?count_tokens' }, 0, true],
    [{ method: 'GET', path: '/v1/messages/count_tokens' }, 0, true],
    [{ price_class: { non_inference: true } }, 0, false],
    [{ price_class: { unbilled: true } }, 0, false],
    [{ account: null, group: null, status: 400 }, 0, false],
    [{ account: null, group: 'claude', status: 502 }, 0, true],
    [{ tokens: { input: 1000, output: 0, missing: { output: true } } }, 0.004, true],
    [{ tokens: { input: 0, output: 0, missing: { input: true } } }, 0, true],
    [{ sub_usage: [{ model, tokens: { input: 1e6, output: 0 } }] }, 4, true],
    [{ tokens: { input: 1e6 }, sub_usage: [{ model, tokens: { input: 0, output: 0, missing: { output: true } } }] }, 4, true],
  ]) {
    const ix = new SessionIndex();
    ix.rates.set(model, rates);
    ix.avg.set(model, 13);
    ix.addRow({ ...dispatched, ...extra, _hist: true });
    const card = ix.card(ix.get(sessionId), 2000);
    const bucket = ix.bucketQuote(hour(ix));
    assert.deepEqual([card.costEst, card.costIncomplete, bucket.cost, bucket.costIncomplete], [expected, gap, expected, gap], JSON.stringify(extra));
  }
});
