// Only this projection crosses the control API boundary. Never spread a daemon
// record, even for admins. In particular, errors can contain upstream bodies.
import { readFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { containsKey, publicLabel as clean, identifier, isSubscription, label, mode, namedPool, poolOrder, record, settings, upstream, validRevision, verify } from './control-schema.mjs';

const bool = v => typeof v === 'boolean';
const numeric = v => Number.isFinite(v);
const list = v => Array.isArray(v) ? v : [];
function pick(source, strings = '', numbers = '', flags = '') {
  const out = {};
  if (!record(source)) return out;
  for (const [fields, test] of [[strings,clean],[numbers,numeric],[flags,bool]]) {
    for (const key of fields.split(' ')) {
      if (key && (test(source[key]) || source[key] === null)) out[key] = source[key];
    }
  }
  return out;
}

function quota(q) {
  if (!record(q)) return null;
  const out = pick(q, '', 'utilization resets_at resets_in_secs fetched_at_ms', 'is_active constraining');
  if (['poll','headers'].includes(q.source)) out.source = q.source;
  if (identifier(q.severity)) out.severity = q.severity;
  return out;
}

export function creditFields(doc) {
  const out = {};
  if (Array.isArray(doc.credits)) out.credits = doc.credits.map(c =>
    pick(c, 'id reset_type status granted_at expires_at title description'));
  if (record(doc.eligibility)) out.eligibility = pick(doc.eligibility,'ineligible_reason weekly_resets_at','','eligible');
  for (const k of ['pending_request_id','pending_credit_id']) {
    if (doc[k] != null) {
      verify(identifier(doc[k]));
      out[k] = doc[k];
    }
  }
  return out;
}
export function usageFields(doc) {
  if (!record(doc)) return {};
  const usage = { ...pick(doc,'','available_resets applicable_resets last_refresh_ms last_error_ms last_reset_ms'),
    ...creditFields(doc) };
  if (doc.last_error) usage.last_error = '사용량을 갱신하지 못했습니다.';
  return { usage_control:usage };
}
export function warnings(doc) {
  const out = {};
  if (doc.refresh_warning) out.refresh_warning = '사용량을 갱신하지 못했습니다.';
  if (doc.applicability_warning) out.applicability_warning = '현재 적용할 수 있는 크레딧 수를 확인하세요.';
  return out;
}

function accountView(row, admin, defaultWeeklyMax) {
  const view = pick(row, 'name type pool pool_label', 'order pool_until cooldown_until', 'healthy paused');
  if (validRevision(row.revision)) view.revision = row.revision;
  if (['active','ok','auth_failed','cooldown'].includes(row.status)) view.status = row.status;
  view.seven_day = quota(row.seven_day);
  view.fable_weekly = quota(row.fable_weekly);
  // Keep the routing status consistent across roles without disclosing a
  // block reason, the original per-account overrides or global settings.
  const ceiling = row.limits?.seven_day_max ?? defaultWeeklyMax;
  view.effective_seven_day_max = numeric(ceiling) && ceiling >= 0 && ceiling <= 1 ? ceiling : null;
  view.selection_blocked = !!row.blocked;
  if (!admin) return view;
  Object.assign(view, pick(row,'blocked cooldown_source',
    'auth_failure_status login_expires_at_ms in_flight token_expires_at_ms last_refresh_ms'), usageFields(row.usage_control));
  if (record(row.auth_failure)) view.auth_failure = pick(row.auth_failure,'cause','at_ms');
  if (record(row.limits)) view.limits = pick(row.limits,'','seven_day_max fable_weekly_max');
  if (record(row.plan)) view.plan = pick(row.plan,'label plan_type account_type rate_limit_tier organization_type plan_name seat_tier');
  view.scoped_limits = list(row.scoped_limits).map(q => ({ ...pick(q,'scope_label'), ...quota(q) }));
  view.totals = pick(row.totals,'','requests input_tokens output_tokens');
  view.session = pick(row.session,'','requests ok errors tokens_in tokens_out');
  view.auth_history = list(row.auth_history).slice(0,64).map(event =>
    pick(event,'source outcome reason effect','first_at_ms at_ms http_status retry_at_ms consecutive_failures count'));
  return view;
}

export function accounts(doc) {
  verify(Array.isArray(doc.accounts));
  const rows = doc.accounts.filter(a => clean(a?.name) && identifier(a.type));
  verify(new Set(rows.map(a => a.name)).size === rows.length);
  return rows;
}

export function liveKeys(doc, includeRole = false) {
  verify(Array.isArray(doc.keys));
  const rows = doc.keys.filter(k => k?.revoked_at_ms == null);
  verify(rows.every(k => identifier(k?.id) && clean(k.name) && bool(k.suspended) && (k.pools == null || poolOrder(k.pools))));
  return rows.map(k => ({
    ...pick(k, 'id name email', '', 'suspended'), pools:k.pools ?? null,
    ...(includeRole && doc.account_management === true && ['admin','default','account_manager'].includes(k.kind)
      ? {role:k.kind} : {})
  }));
}

export function poolRows(doc) {
  verify(Array.isArray(doc.pools) && doc.pools.every(p => clean(p?.name) && Array.isArray(p.members) &&
    (p.mode == null || mode(p.mode))));
  return doc.pools;
}

async function savedSettings(configPath, reportedPath, key, admin, rows) {
  // An absent cutoff can mean a permanent assignment or a pending reset.
  // Match only already-authorized rows and expose a tri-state flag, never
  // the assignment record, another account, or the configuration path.
  const unresolved = rows.filter(a => a.pool && a.pool !== 'shared' && a.pool_until == null);
  for (const row of unresolved) row.pool_pending_reset = null;
  if (!admin && !unresolved.length) return;
  // The daemon never gets to select a local file for the web process to read.
  if (!configPath || !label(reportedPath) || resolve(configPath) !== resolve(reportedPath)) return;
  let config;
  try { config = JSON.parse(await readFile(configPath,'utf8')); } catch { return; }
  if (!label(key) || config?.proxy?.api_key !== key) return;
  const assignments = config.account_pools;
  if (record(assignments)) {
    for (const row of unresolved) {
      if (!Object.hasOwn(assignments,row.name)) continue;
      const saved = assignments[row.name];
      if (!record(saved) || saved.pool !== row.pool || saved.until != null) continue;
      if (saved.until_source === 'reset') row.pool_pending_reset = true;
      else if (saved.until_source == null) row.pool_pending_reset = false;
    }
  }
  if (!admin) return;
  const view = {};
  for (const [field, [path, valid]] of Object.entries(settings)) {
    const value = path.split('.').reduce((obj,k) => obj?.[k],config);
    if (valid(value)) view[field] = value;
  }
  return view;
}

export async function codexModels(request) {
  const catalog = await request('/llmux/models');
  verify(Array.isArray(catalog.models));
  return catalog.models.filter(row => row?.group === 'codex' && identifier(row.id) && /^gpt-/.test(row.id)).map(row => row.id);
}

// A custom deployment may use a secret with no identifying prefix. Check the
// small allowlisted view, not the multi-megabyte dashboard with request data.
function redactKey(view, key) {
  for (const [name, value] of Object.entries(view)) {
    if (containsKey(value, key) || containsKey(name, key)) delete view[name];
    else if (value && typeof value === 'object') redactKey(value, key);
  }
  return view;
}

export async function readControl(request, admin, configPath, key) {
  const [doc, keyData, status] = await Promise.all([
    request('/llmux/dashboard'), request('/llmux/keys'), request('/llmux/status')
  ]);
  const visible = accounts(doc);
  const rows = visible.filter(a => admin || isSubscription(a.type));
  const names = new Set(rows.map(a => a.name));
  const keys = liveKeys(keyData, admin);
  const pools = poolRows(doc)
    .filter(p => p.name === 'shared' || namedPool(p.name) || keys.some(k => p.name === 'key:' + k.id))
    .map(p => ({ name:p.name, mode:p.mode ?? null, members:p.members.filter(name => names.has(name)) }));
  verify(poolOrder(status.default_pools));
  const view = { accounts:rows.map(a => accountView(a,admin,doc.select_params?.seven_day_max)), keys, pools, default_pools:status.default_pools };
  if (doc.guarded_writes !== true) view.upgrade_required = true;
  if (admin && visible.length < doc.accounts.length) view.hidden_accounts = doc.accounts.length - visible.length;
  const [saved, models] = await Promise.all([
    savedSettings(configPath, doc.config_path, key, admin, view.accounts), admin ? codexModels(request) : undefined
  ]);
  if (!admin) return redactKey(view, key);
  view.account_management = keyData.account_management === true;
  if (saved) view.saved_settings = saved;
  view.codex_models = models;
  Object.assign(view, pick(doc,'version current quota_display tui_theme','port refresh_ahead_secs evaluate_tick_secs',
    'email_anonymous tui_effects show_fable_weekly'));
  const lane = /^(?:claude|codex|grok|gemini|openrouter)(?:\/[a-zA-Z0-9_:.\-]+)?$/;
  for (const key of ['current_by_group','current_by_lane']) {
    view[key] = Object.fromEntries(Object.entries(doc[key] || {}).filter(([k,v]) => lane.test(k) && names.has(v)));
  }
  view.select_params = pick(doc.select_params,'mode','seven_day_max fable_weekly_max usage_max_age_secs save_until');
  view.config_facts = pick(doc.config_facts, 'routing_default_group routing_on_empty_group',
    'raw_io_max_body_bytes gradient_speed proxy_max_request_bytes raw_io_bytes activity_log_bytes',
    'routing_enabled raw_io_enabled');
  if (upstream(doc.upstream)) view.upstream = doc.upstream;
  if (upstream(doc.config_facts?.codex_upstream)) view.config_facts.codex_upstream = doc.config_facts.codex_upstream;
  view.codex = pick(doc.codex,'model effort','','available fast');
  view.grok = pick(doc.grok,'model effort','','available');
  return redactKey(view, key);
}
