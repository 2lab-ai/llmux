import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

// The browser modules are shipped without a Node package.json.
const source = readFileSync(new URL('../public/analytics-data.js', import.meta.url));
const { usagePaths, keyOverview, hourlyBars, dailyUsage, ledger, performanceRows, dailyRates, cleanLogs, heatmap, todayOf, calendarOf } =
  await import('data:text/javascript;base64,' + source.toString('base64'));

test('rolling windows and exact model names reach both readers, refresh only warms the first', () => {
  for (const window of ['all', '1h', '24h', '7d', '14d', '30d', '90d']) {
    assert.deepEqual(usagePaths(window, [], false), ['/api/keys-usage?window=' + window, '/api/users?window=' + window]);
  }
  assert.deepEqual(usagePaths('14d', ['x/z+a', 'alpha', 'alpha'], true), [
    '/api/keys-usage?window=14d&models=alpha%2Cx%2Fz%2Ba&refresh=1',
    '/api/users?window=14d&models=alpha%2Cx%2Fz%2Ba',
  ]);
  assert.throws(() => usagePaths('1d', []));
  assert.throws(() => usagePaths('all', ['a,b']));
  assert.throws(() => usagePaths('all', Array.from({ length: 65 }, (_, i) => 'a' + i)));
});

test('key totals use the filtered store, preserving inactive keys and billable sub-usages with zero requests', () => {
  const users = [{ tenant: 'a', usage: { requests: 90 }, live: { running: 2 }, retired: { requests: 7 } },
    { tenant: 'b', usage: null, live: { running: 3 } }, { tenant: 'local', system: true }];
  const keys = { tenants: [{ tenant: 'a', requests: 4, errors: 1, tokens_in: 30, tokens_out: 10, cost_usd: 1.5 },
    { tenant: 'local', requests: 0, errors: 0, tokens_in: 20, tokens_out: 2, cost_usd: 0.5 }] };
  const result = keyOverview(keys, users);
  assert.equal(result.requests, 4);
  assert.equal(result.errors, 1);
  assert.equal(result.tokens, 62);
  assert.equal(result.cost, 2);
  assert.equal(result.running, 5);
  assert.equal(result.activeKeys, 1);
  assert.deepEqual(result.used.map(u => u.tenant), ['a', 'local']);
  assert.equal(result.used[0].retired.requests, 7);
  assert.equal(result.idle[0].tenant, 'b');
  assert.equal(keyOverview({ tenants: [{ tenant: 'a', requests: 1, tokens_in: 2, tokens_out: 3, errors: 1 }] }, users).cost, null);
});

test('24h estimate aligns by hour and retains the users outside the top six', () => {
  const users = Array.from({ length: 9 }, (_, i) => ({
    tenant: 'k' + i, short: 'User ' + i, hourly: [{ at: 3600000, cost: i + 1 }, { at: 0, cost: 2 }],
  }));
  const { bars } = hourlyBars(users);
  assert.deepEqual(bars.map(b => Object.values(b.values).reduce((a, b) => a + b, 0)), [18, 45]);
  assert.equal(hourlyBars([]).bars.length, 0);
});

const traffic = { group: 'team', model: 'm', requests: 2, tokens_in: 3, tokens_out: 2, cache_read: 10, cache_creation: 1 };
test('day charts end on the day the daemon names, and on the UTC day for an older daemon', () => {
  const at = Date.UTC(2026, 11, 22, 23, 30); // 08:30 on the 23rd at UTC+9
  const utc = Math.floor(at / 86400000);
  assert.equal(todayOf({ fetched_at_ms: at, calendar_day: utc + 1 }), utc + 1);
  assert.equal(todayOf({ fetched_at_ms: at }), utc);
  assert.notEqual(calendarOf({ calendar_day: utc }), calendarOf({}));
  assert.match(calendarOf({}), /UTC/);
});

test('daily chart keeps its bounds and cache, distinguishes gaps from zero and keeps providers distinct', () => {
  const history = [{ ...traffic, day: 10 }, { ...traffic, day: 9, group: 'other' },
    { ...traffic, day: 7, model: 'n' }, { ...traffic, day: 11 }, { ...traffic, day: 3 }];
  const result = dailyUsage(history, 10, 7);
  assert.equal(result.total, 48);
  const focus = result.series.find(s => s.group === 'team' && s.model === 'm');
  assert.deepEqual(focus.values, [null, null, null, 0, null, 0, 16]);
  assert.equal(dailyUsage(history, 10, 7, focus.key).total, 16);
  const cells = heatmap([{ window: '24h', cells: [{ ...traffic, tokens: 16 }, { ...traffic, group: 'other', tokens: 9 }] }], '24h', focus.key);
  assert.equal(cells.length, 1);
  assert.equal(cells[0].group, 'team');
});

test('ledger preserves daemon-local labels, separates granularities and excludes invalid prices before totaling', () => {
  const row = { ...traffic, gran: 'day', bucket: 3, label: '12-31', cost_usd: 2.5, cache_creation_extended: 1 };
  const result = ledger([row, { ...row, priced: false }, { ...row, cost_usd: -2 }, { ...row, gran: 'hour' },
    { ...row, bucket: 4, label: '01-01', cost_usd: null }], 'day');
  assert.equal(result.requests, 8);
  assert.equal(result.tokens, 64);
  assert.equal(result.cost, 2.5);
  assert.equal(result.unpriced, 3);
  assert.deepEqual(result.buckets.map(b => b.label), ['01-01', '12-31']);
  assert.equal(result.buckets[0].cost, null);
  assert.equal(result.buckets[1].rows.length, 3);
});

const perf = { group: 'alpha', model: 'm', fast: false, day: 8, requests: 4, errors: 1, tps_n: 3, output_tokens: 60,
  e2e_ms: 3000, measured_n: 1, measured_output: 30, post_ttft_ms: 40, ttfb_n: 2, ttfb_ms_sum: 80 };
test('performance uses raw sums, separate unknown/normal/fast series and a 50 ms floor for measured output', () => {
  const points = [perf, { ...perf, day: 10, output_tokens: 40, e2e_ms: 1000, post_ttft_ms: 10, ttfb_n: 1, ttfb_ms_sum: 100 },
    { ...perf, fast: true }, { ...perf, fast: null }, { ...perf, fast: undefined }, { ...perf, day: 11 }, { ...perf, day: 3 }];
  const all = performanceRows(points, 10, 7);
  assert.equal(all.length, 3);
  const normal = all.find(s => s.fast === false);
  assert.equal(normal.e2e, 25);
  assert.equal(normal.estimated, 1200);
  assert.equal(normal.ttfb, 60);
  assert.equal(normal.errorRate, 25);
  assert.deepEqual(normal.values, [null, null, null, null, 20, null, 40]);
  assert.equal(all.find(s => s.fast === null).requests, 8);
  const day = performanceRows(points, 10, 7, 8).find(s => s.fast === false);
  assert.equal(day.estimated, null);
  assert.equal(day.e2e, 20);
  assert.equal(performanceRows(points, 10, 7, 9).length, 0);
  const [empty] = performanceRows([{ ...perf, tps_n: 0, ttfb_n: 0, measured_n: 0 }], 10, 7);
  assert.deepEqual([empty.e2e, empty.estimated, empty.ttfb], [null, null, null]);
});

test('display and clipboard share bounded, filtered and redacted log records', () => {
  const lines = Array.from({ length: 125 }, (_, i) => ({ level: 'INFO', text: 'line ' + i }));
  lines.push({ level: 'ERROR', text: 'failed for name@example.org' }, { level: 'WARN', text: 'Authorization: example-value' },
    { level: 'WARN', text: '\u0000' + 'z'.repeat(1600), unknown: 'not for display' });
  const records = cleanLogs(lines);
  assert.equal(records.length, 100);
  assert.doesNotMatch(JSON.stringify(records), /name@|example-value|not for display|\\u0000/);
  assert.ok(records.every(r => r.text.length <= 1000));
  assert.equal(cleanLogs(lines, 'ERROR', 'FAIL').length, 1);
  assert.equal(cleanLogs(lines, '', 'example-value').length, 0);
});

test('provider history groups all fast modes by date while preserving quiet days', () => {
  const groups = performanceRows([perf, { ...perf, fast: true, model: 'n', output_tokens: 120 },
    { ...perf, group: 'other' }], 10, 7, null, true);
  const provider = groups.find(r => r.group === 'alpha');
  assert.equal(groups.length, 2);
  assert.equal(provider.daily[4].e2e, 30);
  assert.equal(provider.daily[4].requests, 8);
  assert.equal(provider.daily[5], null);
});

test('sparse performance bars combine raw durations across models without filling quiet days', () => {
  const points = [perf, { ...perf, model: 'other', e2e_ms: 1000, output_tokens: 40 }, { ...perf, day: 11 }];
  const all = dailyRates(points, 10, 7);
  assert.deepEqual(all.map(r => r?.e2e ?? null), [null, null, null, null, 25, null, null]);
  assert.equal(all[4].samples, 6);
});

test('builtin usage buckets are preserved, but do not count as client keys', () => {
  const tenants = ['unknown', 'legacy', 'local', 'k-a'].map(tenant => ({
    tenant, requests: 1, tokens_in: 3, tokens_out: 5, errors: 0, cost_usd: 0.01,
  }));
  const summary = keyOverview({ tenants }, []);
  assert.equal(summary.activeKeys, 1);
  assert.equal(summary.requests, 4);
  assert.equal(summary.tokens, 32);
  assert.equal(summary.used.length, 4);
});

test('blank or malformed store responses must not be reported as measured zero usage', () => {
  assert.throws(() => keyOverview({ tenants: [{ tenant: 'k-a', requests: 2 }] }, []));
  assert.throws(() => keyOverview({ tenants: [], rows: 7 }, []));
});
