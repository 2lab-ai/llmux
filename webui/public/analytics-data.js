// Pure projections of the two independent sources. Keys use rolling SQLite
// windows. Dashboard history is bucketed and may be incomplete.
export const windows = { '1h': '1시간', '24h': '24시간', '7d': '7일', '14d': '14일', '30d': '30일', '90d': '90일', all: '전체 기간' };
export const spans = [7, 14, 30, 90];

export function usagePaths(window, models, refresh = false) {
  const names = [...new Set(models)].sort();
  if (!Object.hasOwn(windows, window) || names.length > 64 || names.join(',').length > 2048 ||
      names.some(m => !/^[A-Za-z0-9][A-Za-z0-9_.:/+\[\]-]{0,127}$/.test(m))) {
    throw new RangeError('선택한 모델을 조회할 수 없습니다. 모델 수와 이름을 확인해 주세요.');
  }
  const query = new URLSearchParams({ window });
  if (names.length) query.set('models', names.join(','));
  return ['/api/keys-usage?' + query + (refresh ? '&refresh=1' : ''), '/api/users?' + query];
}

const sum = (rows, read) => rows.reduce((total, row) => total + read(row), 0);
const groupBy = (rows, read) => {
  const groups = new Map();
  for (const row of rows) {
    const key = read(row);
    if (!groups.has(key)) groups.set(key, []);
    groups.get(key).push(row);
  }
  return groups;
};
export const modelKey = r => JSON.stringify([r.group, r.model]);
export const tokens = r => r.tokens_in + r.tokens_out + (r.cache_read ?? 0) + (r.cache_creation ?? 0);
// Keys and models report the known subtotal directly. Only ledger rows from
// older daemons may carry an unsupported number when priced is false.
export const costOf = row => Number.isFinite(row?.cost_usd) && row.cost_usd >= 0 ? row.cost_usd : null;
export const ledgerCost = row => row.priced === false && row.rate_known !== true ? null : costOf(row);

function subtotal(rows, read) {
  let cost = null, unpriced = 0, group_rate = false;
  for (const row of rows) {
    const amount = read(row);
    if (amount !== null) cost = (cost ?? 0) + amount;
    if (amount > 0 && row.group_rate) group_rate = true;
    if (amount === null || row.priced === false) unpriced++;
  }
  return { cost, unpriced, group_rate };
}

export function keyOverview(keys, users) {
  if (keys.tenants.some(row => typeof row.tenant !== 'string' ||
      ![row.requests, row.errors, row.tokens_in, row.tokens_out].every(n => Number.isFinite(n) && n >= 0)) ||
      (keys.rows != null && keys.rows !== sum(keys.tenants, t => t.requests))) {
    throw new TypeError('Incomplete key usage');
  }
  const system = id => ['local', 'legacy', 'unknown'].includes(id);
  const people = new Map(users.map(u => [u.tenant, { ...u, system: u.system || system(u.tenant), usage: null }]));
  for (const usage of keys.tenants) {
    const person = people.get(usage.tenant) ?? { tenant: usage.tenant, system: system(usage.tenant) };
    const name = person.name === person.tenant ? usage.name || person.name : person.name || usage.name;
    people.set(usage.tenant, { ...person, name, email: person.email || usage.email, usage });
  }
  const rows = [...people.values()].sort((a, b) => costOf(b.usage) - costOf(a.usage) || b.last_ms - a.last_ms);
  const used = [], idle = [];
  for (const row of rows) {
    const r = row.usage;
    (r && (r.requests || r.tokens_in || r.tokens_out || r.cost_usd || r.models?.length) ? used : idle).push(row);
  }
  const { cost, unpriced, group_rate } = subtotal(keys.tenants, costOf);
  return {
    used, idle,
    activeKeys: used.filter(u => !u.system).length,
    running: sum(rows, u => u.live?.running ?? 0),
    requests: sum(keys.tenants, t => t.requests),
    errors: sum(keys.tenants, t => t.errors),
    tokens: sum(keys.tenants, t => t.tokens_in + t.tokens_out),
    tokensIncomplete: keys.tenants.some(t => t.missing?.input || t.missing?.output),
    cost: keys.tenants.length ? cost : 0, costIncomplete: unpriced > 0, group_rate,
  };
}

// Session buckets have no model dimension. Include the long tail as one
// series instead of dropping its contribution from the stacked chart.
export function hourlyBars(users) {
  const hours = new Map();
  const ranked = users.filter(u => u.hourly?.some(h => h.req || h.cost))
    .sort((a, b) => sum(b.hourly, h => h.cost) - sum(a.hourly, h => h.cost));
  const series = ranked.slice(0, 5).map((u, i) => ({ key: 'p' + i, label: u.short || u.name || u.tenant }));
  if (ranked.length > 5) series.push({ key: 'p5', label: '그 외 ' + (ranked.length - 5) + '명' });
  ranked.forEach((u, i) => {
    const key = 'p' + Math.min(i, 5);
    for (const h of u.hourly) {
      if (!hours.has(h.at)) hours.set(h.at, { values: {}, requests: 0, errors: 0 });
      const hour = hours.get(h.at);
      if (Number.isFinite(h.cost) && (!h.costIncomplete || h.cost > 0)) hour.values[key] = (hour.values[key] || 0) + h.cost;
      hour.requests += h.req || 0;
      hour.errors += h.err || 0;
      hour.incomplete ||= h.costIncomplete;
      hour.group_rate ||= h.group_rate;
    }
  });
  const bars = [...hours].sort(([a], [b]) => a - b).map(([at, h]) => {
    const date = new Date(at);
    const label = date.getHours() + '시';
    const title = (date.getMonth() + 1) + '/' + date.getDate() + ' ' + label + ' · 요청 ' + h.requests + '건 · 오류 ' + h.errors + '건' +
      (h.incomplete ? ' · 일부 비용 미포함' : '') + (h.group_rate ? ' · 공급자 기본 단가 포함' : '');
    return { key: String(at), label, title, values: h.values, value: h.values.p0 ?? null };
  });
  return { bars, series: series.length > 1 ? series : undefined };
}

const inSpan = (row, today, span) => row.day > today - span && row.day <= today;
export const dates = (today, span) => Array.from({ length: span }, (_, i) => today + 1 - span + i);

// Day rows are keyed by the daemon's local calendar, and the document says
// which day is today on it. An older daemon keyed them by UTC day.
export const todayOf = doc => doc.calendar_day ?? Math.floor((doc.fetched_at_ms || Date.now()) / 86400000);
export const calendarOf = doc => doc.calendar_day == null ? 'UTC 기준' : '데몬 현지 날짜';

export function dailyUsage(rows, today, span, filter = '') {
  const history = rows.filter(r => inSpan(r, today, span));
  const seen = new Set(history.map(r => r.day));
  const series = [];
  for (const [key, group] of groupBy(history, modelKey)) {
    if (filter && key !== filter) continue;
    const values = dates(today, span).map(day => seen.has(day) ? 0 : null);
    for (const row of group) values[row.day - today + span - 1] += tokens(row);
    series.push({ key, group: group[0].group, model: group[0].model, values, total: sum(group, tokens) });
  }
  series.sort((a, b) => b.total - a.total || a.key.localeCompare(b.key));
  return { series, total: sum(series, s => s.total) };
}

export function heatmap(windows, selected, filter = '') {
  const cells = windows.find(w => w.window === selected)?.cells ?? [];
  return cells.filter(c => !filter || modelKey(c) === filter).sort((a, b) => b.tokens - a.tokens);
}

function ledgerTotals(rows) {
  return { tokens: sum(rows, tokens), requests: sum(rows, r => r.requests), ...subtotal(rows, ledgerCost) };
}

export function ledger(history, gran) {
  const rows = history.filter(r => r.gran === gran);
  const buckets = [...groupBy(rows, r => r.bucket)].sort(([a], [b]) => b - a)
    .map(([id, group]) => ({ id, label: group[0].label, rows: group, ...ledgerTotals(group) }));
  return { buckets, ...ledgerTotals(rows) };
}

function rates(rows) {
  const total = key => sum(rows, r => r[key] ?? 0);
  const requests = total('requests'), samples = total('tps_n'), measured = total('measured_n');
  const ms = total('e2e_ms'), post = total('post_ttft_ms'), first = total('ttfb_n');
  const output = total('output_tokens');
  return {
    requests, samples, measured, output, first,
    e2e: samples && ms > 0 ? output * 1000 / ms : null,
    estimated: measured && post >= 50 ? total('measured_output') * 1000 / post : null,
    ttfb: first ? total('ttfb_ms_sum') / first : null,
    errorRate: requests ? total('errors') * 100 / requests : null,
  };
}

export function dailyRates(rows, today, span) {
  const days = groupBy(rows, r => r.day);
  return dates(today, span).map(d => days.has(d) ? rates(days.get(d)) : null);
}

// DailyPerfDoc stores raw sums. A series is identified by all three
// dimensions. Absence of the fast field predates telemetry and is distinct.
export function performanceRows(history, today, span, day = null, byProvider = false) {
  const rows = history.filter(r => inSpan(r, today, span));
  const series = [];
  for (const [key, group] of groupBy(rows, r => byProvider ? r.group : JSON.stringify([r.group, r.model, r.fast ?? null]))) {
    const selected = day == null ? group : group.filter(r => r.day === day);
    if (!selected.length) continue;
    const daily = dailyRates(group, today, span);
    const { model, group: provider, fast = null } = group[0];
    series.push({ key, model, group: provider, fast, ...rates(selected),
      daily, values: daily.map(d => d?.e2e ?? null) });
  }
  return series.sort((a, b) => b.output - a.output || a.key.localeCompare(b.key));
}

export const levels = ['ERROR', 'WARN', 'INFO', 'DEBUG', 'TRACE'];
const sensitive = /authorization|cookie|bearer\s|\btoken\s*[:=]|(?:access|refresh|id)[_-]?token|api[_-]?key|password|secret|credential|(?:^|[^\w-])(?:sk-|lm-|ta-|ghp_|eyJ|xox[baprs]-)/i;
export function cleanLogs(lines, level = '', search = '') {
  const query = search.trim().toLowerCase();
  return lines.slice(-100).map(line => {
    const raw = String(line?.text || '');
    const text = sensitive.test(raw) ? '[redacted]' : raw
      .replace(/[\u0000-\u001f\u007f<>\u202a-\u202e\u2066-\u2069]/g, ' ')
      .replace(/[^\s@]+@[^\s@]+/g, '[계정]')
      .replace(/\/(?:Users|home)\/[^\s/]+/g, '/~')
      .replace(/\b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b/gi, '[세션]')
      .slice(0, 1000);
    return { level: levels.includes(line?.level) ? line.level : 'INFO', text };
  }).filter(r => (!level || r.level === level) && r.text.toLowerCase().includes(query));
}
