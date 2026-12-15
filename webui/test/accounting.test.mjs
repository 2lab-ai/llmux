import test from 'node:test';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import assert from 'node:assert/strict';
import { SessionIndex } from '../lib/sessions.mjs';
import { avgPerRequest, priceRow, solveRates } from '../lib/pricing.mjs';

const model = 'claude-opus-5-5';
const user_id = JSON.stringify({ session_id: 'session' });
const row = { model, user_id, tenant: 'k', at_ms: 1000, status: 200, msg_kind: 'user' };
const rates = { in: 4e-6, out: 20e-6, cr: 0.2e-6, cc: 5e-6, ce: 8e-6, ws: 0.01 };
const hour = ix => ix.hourly.get('k').get(0);
const close = (a, b) => assert.ok(Math.abs(a - b) < 1e-10, `${a} != ${b}`);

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
  close(ix.bucketCost(hour(ix)), 4.0495);
  close(ix.card(ix.get('session')).costEst, 4.0495);
});

test('live price supersedes a matching history estimate once, in either arrival order', () => {
  for (const price of [0, 0.5]) for (const historyFirst of [true, false]) {
    const ix = new SessionIndex();
    ix.rates.set(model, rates);
    const hist = { ...row, id: 7, _hist: true, cost_usd: null, tokens: { input: 50000 },
      sub_usage: [{ model, tokens: { output: 2000 } }] };
    const live = { ...row, id: 7, at_ms: 1003, cost_usd: price, tokens: hist.tokens, sub_usage: hist.sub_usage };
    for (const r of historyFirst ? [hist, live, live] : [live, hist, live]) ix.addRow(r);
    const bucket = hour(ix);
    assert.equal(bucket.n, 1);
    assert.equal(ix.rowsFor('session').length, 1);
    close(ix.bucketCost(bucket), price);
    close(ix.card(ix.get('session')).costEst, price);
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
      close(ix.bucketCost(hour(ix)), 3.004);
      close(ix.card(ix.get('session')).costEst, 3.004);
      ix.addRow({ ...stored, tenant: 'other', user_id: null, cost_usd: 9 });
      close(ix.bucketCost(hour(ix)), 3.004);
    }
    const live = { ...stored, at_ms: 1005, cost_usd: 0 };
    ix.addRow(live);
    if (!historyFirst) await ix.loadHistory(file);
    ix.addRow(live);
    assert.equal(hour(ix).n, 3);
    assert.equal(ix.rowsFor('session').length, 3);
    close(ix.bucketCost(hour(ix)), 0.004);
    close(ix.card(ix.get('session')).costEst, 0.004);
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
    close(ix.bucketCost(hour(ix)), 4);
    close(ix.card(ix.get('session')).costEst, 4);
  }
});

test('a live missing rate removes a stale quote and rebuckets the request once in either order', () => {
  const history = { ...row, id: 8, model: 'vendor/override-only', _hist: true, priced: true, cost_usd: 3, tokens: { input: 1000 } };
  const live = { ...history, _hist: false, at_ms: 1005, priced: false, cost_usd: 0 };
  for (const order of [[history, live], [live, history]]) {
    const ix = new SessionIndex();
    for (const r of [...order, live]) ix.addRow(r);
    const card = () => ix.card(ix.get('session'), 2000);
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
      const card = ix.card(ix.get('session'), 2000);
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
    assert.equal(ix.rowsFor('session')[0].priced, false);
    assert.equal(ix.rowsFor('session')[0].cost_usd, 4);
    // The aggregate doesn't say which components were included, even if rates arrive later.
    ix.rates.set(model, rates);
    ix.rates.set('unknown', rates);
    ix.avg.set('unknown', 99);
    close(priceRow(main, ix.rates, ix.avg), 4);
    close(priceRow(sub, ix.rates, ix.avg), 2);
    check(6, true);
    ix.addRow({ ...main, priced: true }); // same dollar amount, but now complete
    ix.addRow({ ...main, priced: true });
    assert.equal(ix.get('session').quoteVersion, 1);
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
  const s = ix.sessions.get(sid);
  assert.equal(ix.card(s).costIncomplete, true);
  ix.addRow({ ...call, priced: true });
  assert.equal(s.quoteVersion, 1);
  assert.equal(ix.card(s).costIncomplete, false);
  close(ix.card(s).costEst, 4);
  assert.equal(hour(ix).n, 1);
});

test('a live subtotal replaces only its legacy estimate, leaving free and unquoted rows intact', () => {
  const ix = new SessionIndex();
  ix.rates.set(model, rates);
  const legacy = { ...row, id: 1, _hist: true, tokens: { input: 1e6 } };
  ix.addRow(legacy);
  ix.addRow({ ...legacy, id: 2 });
  ix.addRow({ ...legacy, id: 3, priced: true, cost_usd: 0 });
  close(ix.bucketCost(hour(ix)), 8);
  const partial = { ...legacy, _hist: false, priced: false, cost_usd: 3, sub_usage: [{ model: 'extra', tokens: { input: 100 } }] };
  ix.addRow(partial);
  ix.addRow(partial);
  close(ix.bucketCost(hour(ix)), 7);
  close(ix.card(ix.get('session')).costEst, 7);
  assert.equal(ix.card(ix.get('session')).costIncomplete, true);
  ix.addRow({ ...partial, priced: true, cost_usd: 0 });
  close(ix.bucketCost(hour(ix)), 4);
  assert.equal(ix.card(ix.get('session')).costIncomplete, false);
});

test('missing daemon prices are estimated; explicit zeroes remain authoritative', () => {
  const ix = new SessionIndex();
  const missing = { ...row, id: 1, priced: false, cost_usd: 0, tokens: { input: 10000 } };
  const free = { ...missing, id: 2, priced: true };
  ix.rates.set(model, rates);
  ix.addRow(missing);
  ix.addRow(free);
  close(priceRow(missing, ix.rates), 0.04);
  close(priceRow(free, ix.rates), 0);
  close(ix.bucketCost(hour(ix)), 0.04);
  close(ix.card(ix.get('session')).costEst, 0.04);
  ix.addRow({ ...missing, priced: true });
  close(ix.bucketCost(hour(ix)), 0);
  close(ix.card(ix.get('session')).costEst, 0);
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
  ix.addRow({ ...hist, at_ms: 1002, cost_usd: 0.25 });
  assert.equal(hour(ix).n, 3);
  assert.equal(hour(ix).err, 1);
  close(ix.bucketCost(hour(ix)), 2.25);
});
