// Per-model token rates recovered from the daemon's own priced aggregates.
// `usage_stats` rows (hour/day × model) carry tokens and the daemon-computed `cost_usd`, which is linear:
//   cost = in·a + out·b + cache_read·c + short writes·d + extended writes·e + web_search_requests·f
// (#278: the extended-TTL writes — Anthropic 1h, OpenAI 12h — are the `cache_creation_extended` part of
// `cache_creation`, the short-TTL writes the rest; `d` and `e` are both absolute write rates and `f` is
// the per-search fee.) Solving those rows by least squares gives the rates the daemon used (overrides
// included), so history rows that carry tokens but no cost can be priced without copying src/pricing.rs.
// Price classes (#278): a row's `price_classes` shares (long context, Fast, US-only inference, dated
// rates, an unbilled refusal) carry their own tokens and cost. The standard remainder (row minus shares) solves under the
// model's key and each priced share under `model|<class>`; a history row (or sub-usage) is priced with
// the rates of its own `price_class`, and an unbilled refusal costs nothing.

/** The extended (`ext`) and short (`short`) parts of a row's cache writes — disjoint counts, so a model
 *  whose writes are all one TTL still has independent columns. */
function writes(cc, ext) {
  const total = cc || 0;
  const extended = Math.min(ext || 0, total);
  return { short: total - extended, extended };
}

// One solver column per rate: its key in the rate object, its count on a `usage_stats` row, and the
// unit it is solved in (millions of tokens, thousands of searches) so the normal equations stay well
// conditioned.
const COLS = [
  { key: 'in', get: r => r.tokens_in || 0, scale: 1e-6 },
  { key: 'out', get: r => r.tokens_out || 0, scale: 1e-6 },
  { key: 'cr', get: r => r.cache_read || 0, scale: 1e-6 },
  { key: 'cc', get: r => writes(r.cache_creation, r.cache_creation_extended).short, scale: 1e-6 },
  { key: 'ce', get: r => writes(r.cache_creation, r.cache_creation_extended).extended, scale: 1e-6 },
  { key: 'ws', get: r => r.web_search_requests || 0, scale: 1e-3 },
];

/** Stable key of a price class: '' for the standard class (absent / `{}`). */
export function classKey(c) {
  if (!c) return '';
  return [c.long_context && 'long_context', c.fast && 'fast', c.us_inference && 'us_inference', c.rates_from && `rates_from=${c.rates_from}`, c.unbilled && 'unbilled']
    .filter(Boolean).join(',');
}

// Historical model labels can occur on several providers with different
// tariffs. Old documents with no group retain their original lookup key.
const modelKey = (model, group) => group ? JSON.stringify([group, model]) : model;
const rateKey = (model, c, group) => {
  const k = classKey(c), id = modelKey(model, group);
  return k ? `${id}|${k}` : id;
};

// A share's `tokens` (activity shape) under the usage-row column names.
const SHARE_FIELD = { tokens_in: 'input', tokens_out: 'output', cache_read: 'cache_read', cache_creation: 'cache_creation', cache_creation_extended: 'cache_creation_extended', web_search_requests: 'web_search_requests' };

/** One usage row as solver samples (usage-row shape plus a `key`): its standard remainder under the
 *  model, each priced share under its class. An unbilled share costs 0 and is not solved. */
function samples(u) {
  const all = (u.price_classes || []).filter(s => s && s.class);
  const std = { key: modelKey(u.model, u.group), cost_usd: (u.cost_usd || 0) - all.reduce((a, s) => a + (s.cost_usd || 0), 0) };
  for (const [f, t] of Object.entries(SHARE_FIELD)) std[f] = (u[f] || 0) - all.reduce((a, s) => a + ((s.tokens || {})[t] || 0), 0);
  const out = [std];
  for (const s of all) {
    if (s.class.unbilled) continue;
    const x = { key: rateKey(u.model, s.class, u.group), cost_usd: s.cost_usd || 0 };
    for (const [f, t] of Object.entries(SHARE_FIELD)) x[f] = (s.tokens || {})[t] || 0;
    out.push(x);
  }
  return out;
}

// Row-reduce the (at most six) normal equations. A missing pivot leaves a
// free variable. Only expose rates that do not depend on any free variable.
function solve(A, b) {
  const n = b.length;
  // Normalize by column length: a single output token may accompany millions of reads.
  const scale = A.map((row, i) => Math.sqrt(row[i]));
  const M = A.map((row, i) => [...row.map((x, j) => x / scale[i] / scale[j]), b[i] / scale[i]]);
  const pivots = new Map();
  for (let c = 0; c < n; c++) {
    const i = pivots.size;
    let p = i;
    for (let r = i + 1; r < n; r++) if (Math.abs(M[r][c]) > Math.abs(M[p][c])) p = r;
    if (Math.abs(M[p][c]) < 1e-12) continue;
    [M[i], M[p]] = [M[p], M[i]];
    pivots.set(c, i);
    for (let r = 0; r < n; r++) {
      if (r === i) continue;
      const f = M[r][c] / M[i][c];
      for (let k = c; k <= n; k++) M[r][k] -= f * M[i][k];
    }
  }
  const free = b.map((_, j) => j).filter(j => !pivots.has(j));
  // Setting free variables to zero gives a solution for the residual check,
  // not a zero price for any of those counters.
  const fit = b.map((_, j) => {
    const row = M[pivots.get(j)];
    return row ? row[n] / row[j] / scale[j] : 0;
  });
  const known = b.map((_, j) => pivots.has(j) && free.every(k => Math.abs(M[pivots.get(j)][k]) < 1e-10));
  return { fit, known };
}

/** USD per token or search. An unseen column has no rate, not a zero rate.
 *  When only one cache-write TTL was seen, use that rate for the other TTL. */
export function solveRates(usageStats) {
  const byModel = new Map();
  for (const u of usageStats || []) {
    if (!u || (u.gran !== 'hour' && u.gran !== 'day') || u.non_inference_only) continue;
    // A partial subtotal prices exactly its measured counters. Require explicit
    // rate evidence before using it: older daemons used zero for unknown rates.
    if (u.rate_known === false || (u.priced === false && u.rate_known !== true)) continue;
    const allowZero = u.rate_known === true || u.priced === true || (u.price_classes || []).length > 0;
    if (u.cost_usd == null || (!allowZero && !(u.cost_usd > 0))) continue;
    for (const x of samples(u)) {
      if (allowZero ? !(x.cost_usd >= 0) || !COLS.some(c => c.get(x) > 0) : !(x.cost_usd > 0)) continue;
      if (!byModel.has(x.key)) byModel.set(x.key, []);
      byModel.get(x.key).push({ ...x, group_rate: u.group_rate });
    }
  }
  const out = new Map();
  for (const [model, rows] of byModel) {
    const seen = COLS.filter(c => rows.some(r => c.get(r) > 0));
    // All supported rates are nonnegative. A known zero with positive counts
    // therefore fixes those columns at zero, even in an otherwise sparse hour.
    const rate = {};
    for (const c of seen) {
      if (rows.some(r => r.cost_usd === 0 && c.get(r) > 0)) rate[c.key] = 0;
    }
    const live = seen.filter(c => rate[c.key] === undefined);
    const n = live.length;
    const A = Array.from({ length: n }, () => new Array(n).fill(0));
    const b = new Array(n).fill(0);
    for (const r of rows) {
      const x = live.map(c => c.get(r) * c.scale);
      for (let i = 0; i < n; i++) { b[i] += x[i] * r.cost_usd; for (let j = 0; j < n; j++) A[i][j] += x[i] * x[j]; }
    }
    const { fit, known } = solve(A, b);
    // Every rate is absolute, so a negative one is a bad fit, never a discount.
    if (fit.some((v, i) => !Number.isFinite(v) || (known[i] && v < -1e-6))) continue;
    // Accept only an exact-looking fit: the daemon's cost is linear, so the residual must be tiny.
    let err = 0, tot = 0;
    for (const r of rows) {
      const est = live.reduce((a, c, i) => a + c.get(r) * c.scale * fit[i], 0);
      err += Math.abs(est - r.cost_usd); tot += r.cost_usd;
    }
    // An exact zero is valid evidence for a rate in an independent equation.
    if (tot <= 0 ? err > 1e-12 : err / tot > 0.02) continue;
    live.forEach((c, i) => { if (known[i]) rate[c.key] = Math.max(0, fit[i]) * c.scale; });
    if (!Object.keys(rate).length) continue;
    if (!seen.some(c => c.key === 'ce')) rate.ce = rate.cc;
    if (!seen.some(c => c.key === 'cc')) rate.cc = rate.ce;
    if (rows.some(r => r.group_rate)) rate.group_rate = true;
    out.set(model, rate);
  }
  return out;
}

/** Average cost per request per model — the fallback when a model's rates cannot be solved. A row's
 *  `sub_cost_usd` (#278: advisor / compaction / billed fallback work other requests ran on this
 *  model) is not any of its requests' cost, so it is left out of the average. */
export function avgPerRequest(modelUsage, defaults = new Set()) {
  const m = new Map();
  for (const u of modelUsage || []) {
    const requests = u.requests - (u.non_inference_requests || 0);
    if (!(requests > 0) || u.priced === false || u.cost_usd == null) continue;
    const own = u.cost_usd - (u.sub_cost_usd || 0);
    if (own > 0 || (own === 0 && u.priced === true)) {
      const key = modelKey(u.model, u.group);
      m.set(key, own / requests);
      if (u.group_rate) defaults.add(key);
    }
  }
  return m;
}

// A solved zero applies only to the columns that were observed. Keep the
// known subtotal if some other column could not be recovered.
function countQuote(t, r) {
  const w = writes(t.cache_creation, t.cache_creation_extended);
  let cost = 0, costIncomplete = false;
  const add = (n, rate) => {
    if (!n) return;
    if (rate == null) costIncomplete = true;
    else cost += n * rate;
  };
  add(t.input, r.in);
  add(t.output, r.out);
  add(t.cache_read, r.cr);
  add(w.short, r.cc);
  add(w.extended, r.ce);
  add(t.web_search_requests, r.ws);
  return { cost, costIncomplete };
}

/** The solved rates for `model` in price class `cls`: the class's own, else the model's standard
 *  rates (an estimate below the real class price), else none. */
export function ratesFor(rates, model, cls, group) {
  if (!rates) return null;
  const scoped = rates.get(rateKey(model, cls, group)) || rates.get(modelKey(model, group));
  if (scoped || !group) return scoped || null;
  return rates.get(rateKey(model, cls)) || rates.get(model) || null;
}

// No counters means no basis for a per-request average (e.g. a failed dispatch).
export function hasUsage(t) {
  return !!(t && (t.input || t.output || t.cache_read || t.cache_creation || t.web_search_requests));
}

// A bucket combines counters only within one (group, model, class, request vs sub-usage).
// Sub-usages have no requests of their own and never take a per-request average.
export function estimateTokens(model, t, cls, rates, avg, requests, defaults, group) {
  if (!hasUsage(t) || cls?.unbilled || cls?.non_inference) return { cost: 0, costIncomplete: false };
  const r = ratesFor(rates, model, cls, group);
  if (r) {
    const quote = countQuote(t, r);
    if (r.group_rate && quote.cost > 0) quote.group_rate = true;
    return quote;
  }
  const scoped = modelKey(model, group);
  const key = avg?.has(scoped) ? scoped : model;
  const unit = requests ? avg?.get(key) : null;
  return { cost: (unit ?? 0) * requests, costIncomplete: unit == null, group_rate: unit > 0 && !!defaults?.has(key) };
}

// A partial quote is a subtotal, not permission to price every component again.
// A partial measurement may include a known zero. Never estimate over that subtotal.
// With sub-usages even a zero can include an explicitly free component.
export function reportedCost(row) {
  if (row.priced === false && row.cost_usd === 0 && !row.sub_usage?.length && !row.tokens?.missing) return null;
  return row.cost_usd ?? null;
}

function freeCount(row) {
  if (row.method !== 'POST' || typeof row.path !== 'string' || hasUsage(row.tokens)) return false;
  const path = row.path.split('?', 1)[0];
  if (path === '/v1/messages/count_tokens') return true;
  const target = /^\/v1beta(?:\/v1beta)?\/models\/(.+)$/.exec(path);
  if (!target) return false;
  try {
    const decoded = decodeURIComponent(target[1]).replace(/^models\//, '');
    return decoded.endsWith(':countTokens') && !!decoded.slice(0, -':countTokens'.length).trim();
  } catch { return false; }
}

// Only freshly parsed JSONL needs this: old writers defaulted each counter
// independently. A saved quote still owns its price.
export function restoreLegacyZeros(row) {
  const marked = ({ tokens: t }) => t?.missing?.input === true || t?.missing?.output === true;
  if (row.explicit_zeros === true || marked(row) || row.sub_usage?.some(marked)) return;
  const restore = ({ tokens: t, price_class: cls }) => {
    if (!t || cls?.unbilled || cls?.non_inference) return;
    if (t.input === 0 || t.output === 0) {
      t.missing = {};
      if (t.input === 0) t.missing.input = true;
      if (t.output === 0) t.missing.output = true;
    }
  };
  if (!freeCount(row)) restore(row);
  for (const sub of row.sub_usage || []) restore(sub);
}

// A quote supersedes the measurement fallback. Pre-quote history needs the
// same exclusions as the daemon: a count or pre-routing rejection is free,
// but a dispatched failure without counters supplies no basis for an average.
export function incompleteMeasurement(row, cost) {
  if (row.priced === false) return true;
  if (cost != null) return false;
  const missing = ({ tokens: t, price_class: cls }) => !cls?.non_inference && !cls?.unbilled &&
    (t?.missing?.input || t?.missing?.output || (!hasUsage(t) && !(t?.input === 0 && t?.output === 0)));
  if (row.sub_usage?.some(missing)) return true;
  if (!missing(row)) return false;
  const rejected = row.group == null && row.account == null && row.tokens == null && !row.sub_usage?.length &&
    row.status >= 400 && row.status < 600;
  return !freeCount(row) && !rejected;
}

/** Cost of one activity row: the daemon's own number when it has one (it already includes the
 *  row's sub-usages), else priced from tokens — the request's own at its model's rates plus each
 *  sub-usage (#278: advisor / compaction / billed fallback attempt) at its own model's rates. A
 *  sub-usage on a model with no solved rate adds nothing (a per-request average would overcount). */
export function rowQuote(row, rates, avg, defaults) {
  const cost = reportedCost(row);
  const costIncomplete = incompleteMeasurement(row, cost);
  if (cost != null) return { cost, costIncomplete, group_rate: row.group_rate === true };
  const quote = estimateTokens(row.model, row.tokens, row.price_class, rates, avg, 1, defaults, row.group);
  quote.costIncomplete ||= costIncomplete;
  for (const s of row.sub_usage || []) {
    const sub = estimateTokens(s.model || row.model, s.tokens, s.price_class, rates, avg, 0, defaults, row.group);
    quote.cost += sub.cost;
    quote.costIncomplete ||= sub.costIncomplete;
    if (sub.group_rate) quote.group_rate = true;
  }
  return quote;
}

export function priceRow(row, rates, avg) {
  return rowQuote(row, rates, avg).cost;
}

/** One row's token classes with its sub-usages added — what a per-request or per-session TOTAL
 *  token figure counts. The row's own `tokens` (its top-level columns) stay as they are. */
export function rowTokens(row) {
  const out = { input: 0, output: 0, cache_read: 0, cache_creation: 0 };
  for (const t of [row.tokens, ...(row.sub_usage || []).map(s => s.tokens)]) {
    if (!t) continue;
    for (const k of Object.keys(out)) out[k] += t[k] || 0;
  }
  return out;
}
