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
