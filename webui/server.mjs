// llmux web dashboard — zero-dependency server (spec: .prd/30-web-console.md).
// Serves ./public, @2lab.ai/ui from UI_DIST at /ui/*, and JSON views over the daemon's admin API.
// The admin key is read from ~/.config/llmux.json on the server side only; it is
// never sent to the browser. Binds only to the hosts in BIND (no 0.0.0.0).
import { islands } from './lib/islands.mjs';
import { authorize, createRoster, fail, publicRoster } from './lib/access.mjs';
import { createControl } from './lib/control.mjs';
import { fail as controlError } from './lib/control-schema.mjs';
import http from 'node:http';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { SessionIndex, requestPage, rowSession, validSid, validUuid } from './lib/sessions.mjs';
import { modelMarkShim } from './lib/uishim.mjs';
import { parseResponse, recoverMessages } from './lib/transcript.mjs';
import { buildOverview } from './lib/overview.mjs';

const ROOT = path.join(path.dirname(fileURLToPath(import.meta.url)), 'public');
const PORT = Number(process.env.PORT || 4780);
const BIND = (process.env.BIND || '127.0.0.1').split(',').map(s => s.trim()).filter(Boolean);
const DAEMON = process.env.LLMUX_URL || 'http://127.0.0.1:3456';
const CFG = process.env.LLMUX_CONFIG || path.join(os.homedir(), '.config', 'llmux.json');
const HOST = os.hostname().replace(/\.local$/, '');
const KEEP_DAYS = 90;
const AUTH = process.env.AUTH === 'soma';
const LOOPBACK = new Set(['127.0.0.1', '::1', 'localhost']);
if ((process.env.AUTH && !AUTH) || (!AUTH && BIND.some(h => !LOOPBACK.has(h)))) {
  console.error('A remote web console requires AUTH=soma'); process.exit(2);
}

if (BIND.some(h => h === '0.0.0.0' || h === '::')) { console.error('refusing to bind a wildcard address'); process.exit(2); }

function serverConfig() {
  try { return JSON.parse(fs.readFileSync(CFG, 'utf8')); } catch { return null; }
}

function adminKey() {
  return serverConfig()?.proxy?.api_key || null;
}

// Match the helper's client lookup without returning credentials or a path.
function hasGoogleClient() {
  const saved = serverConfig()?.gemini;
  return ['client_id','client_secret'].every(field =>
    [process.env['LLMUX_GEMINI_'+field.toUpperCase()],saved?.[field]].some(value =>
      typeof value === 'string' && value.trim().length > 0));
}

function stripReq(row) {
  const { user_id, codex_session_id, sid: ignored, ...r } = row;
  const sid = rowSession(row)?.sid;
  if (sid) r.sid = sid;
  if (r.excerpt) r.excerpt = String(r.excerpt).slice(0, 160);
  return r;
}

// The daemon doc is ~2 MB; the drafts need ~15% of it.
function slimLogs(logs, key) {
  return (logs || []).slice(-100).map(line => {
    const level = ['ERROR', 'WARN', 'INFO', 'DEBUG', 'TRACE'].includes(line.level) ? line.level : 'INFO';
    const raw = String(line.text || '').slice(0, 4096);
    const sensitive = /authorization|cookie|bearer\s|\btoken\s*[:=]|(?:access|refresh|id)[_-]?token|api[_-]?key|password|secret|credential|(?:^|[^\w-])(?:sk-|lm-|ta-|ghp_|eyJ|xox[baprs]-)/i;
    const text = (key && raw.includes(key)) || sensitive.test(raw) ? '[redacted]' :
      raw.replace(/[\u0000-\u001f\u007f<>]/g, ' ')
        .replace(/\b(user(?:name|_id)?|client(?:_name)?|account|tenant|owner|email|host)\b["']?\s*[:=]\s*(?:"[^"]*"|'[^']*'|[^\s,;]+)/gi, '$1=[private]')
        .replace(/[^\s@,;()]{1,128}@[^\s@,;()]+/g, '[email]')
        .replace(/(?:\/(?:Users|home|root|private\/tmp|tmp|var\/folders)\/|[A-Za-z]:\\Users\\)[^\s,;]*/gi, '[path]')
        .replace(/\b[UW][A-Z0-9]{8,}\b/g, '[identity]')
        .slice(0, 1000);
    return { level, text };
  });
}

function slim(d, key) {
  const today = d.calendar_day ?? Math.floor(Date.now() / 86400000);
  const hourNow = Math.floor(Date.now() / 3600000);
  return {
    v: 1, host: HOST, fetched_at_ms: Date.now(),
    version: d.version, pid: d.pid, uptime_secs: d.uptime_secs, port: d.port,
    current: d.current, current_by_group: d.current_by_group, upstream: d.upstream, config_path: d.config_path,
    select_params: d.select_params, refresh_ahead_secs: d.refresh_ahead_secs, evaluate_tick_secs: d.evaluate_tick_secs,
    accounts: (d.accounts || []).map(a => ({ ...a, auth_history: (a.auth_history || []).slice(0, 6) })),
    scheduler: d.scheduler, poller: d.poller, totals: d.totals, health: d.health,
    model_usage: (d.model_usage || []).map(m => ({ ...m, accounts: (m.accounts || []).slice(0, 8) })),
    windowed: d.windowed || [], logs: slimLogs(d.logs, key),
    tenant_usage: (d.tenant_usage || []).map(({ email, ...t }) => t),
    activity: {
      in_flight: (d.activity?.in_flight || []).map(stripReq),
      completed: (d.activity?.completed || []).map(stripReq),
    },
    codex: d.codex, grok: d.grok,
    usage_stats: (d.usage_stats || []).filter(u => u.gran === 'month' || (u.gran === 'day' && u.bucket > today - KEEP_DAYS) || (u.gran === 'hour' && u.bucket > hourNow - 72)),
    daily_perf: (d.daily_perf || []).filter(p => p.day > today - KEEP_DAYS),
    daily_usage: (d.daily_usage || []).filter(p => p.day > today - KEEP_DAYS),
    calendar_day: d.calendar_day,
    config_facts: d.config_facts, data_quality: d.data_quality,
    email_anonymous: d.email_anonymous, quota_display: d.quota_display, domain_abbrev: d.domain_abbrev,
    show_fable_weekly: d.show_fable_weekly, events: d.events,
  };
}

// ?anon: same live numbers, identities masked — for screenshots that leave this machine.
// Every e-mail becomes a stable alias (acct-07@x), prompt excerpts and tenant names are dropped.
function anonymize(body) {
  const d = JSON.parse(body);
  const names = [...new Set((d.accounts || []).map(a => a.name))].sort();
  const alias = new Map();
  const emailRe = /[\w.+-]+@[\w.-]+\.[a-z]{2,}/gi;
  const mask = (s) => s.replace(emailRe, (m) => {
    if (!alias.has(m)) alias.set(m, 'acct-' + String(alias.size + 1).padStart(2, '0') + '@x');
    return alias.get(m);
  });
  for (const n of names) mask(n); // aliases follow account order, not traffic order
  const walk = (o) => {
    if (Array.isArray(o)) return o.map(walk);
    if (o && typeof o === 'object') {
      const out = {};
      for (const [k, v] of Object.entries(o)) {
        if (k === 'excerpt' || k === 'config_path') continue;
        if (k === 'client_name' || (k === 'name' && 'tenant' in o)) { out[k] = typeof v === 'string' ? (v === 'local' ? v : 'client') : v; continue; }
        out[mask(k)] = walk(v);
      }
      return out;
    }
    return typeof o === 'string' ? mask(o) : o;
  };
  return JSON.stringify({ ...walk(d), anon: true });
}

const sessions = new SessionIndex({ fetchRaw, host: HOST });
const EMAIL = /[\w.+-]+@[\w.-]+\.[a-z]{2,}/gi;
const maskStr = (str) => str.replace(EMAIL, (m) => 'acct-' + m.length.toString(36) + m.charCodeAt(0).toString(36) + '@x');
const maskDeep = (o) => typeof o === 'string' ? maskStr(o) : Array.isArray(o) ? o.map(maskDeep) : o && typeof o === 'object' ? Object.fromEntries(Object.entries(o).map(([k, v]) => [maskStr(k), maskDeep(v)])) : o;

async function fetchRaw(id, at_ms) {
  if (!Number.isSafeInteger(id) || id < 0 || !Number.isSafeInteger(at_ms) || at_ms <= 0) return null;
  const key = adminKey(); if (!key) return null;
  const r = await fetch(`${DAEMON}/llmux/raw-io?id=${id}&at_ms=${at_ms}`, { redirect: 'error', headers: { 'x-api-key': key }, signal: AbortSignal.timeout(20000) });
  if (!r.ok) return null;
  return r.json();
}
const SECRET_HEADERS = /^(authorization|x-api-key|cookie|set-cookie|proxy-authorization|anthropic-api-key|openai-api-key|chatgpt-account-id)$/i;
function rawSummary(rec) {
  const req = recoverMessages(rec.request_body || '');
  const resp = parseResponse(rec.response_body || '');
  const last = req.messages[req.messages.length - 1];
  const hdr = (h) => (h || []).map(x => Array.isArray(x) ? x : [x.name, x.value]).map(([k, v]) => [k, SECRET_HEADERS.test(k) ? '••••' : String(v).slice(0, 300)]);
  return {
    id: rec.id, ts_ms: rec.ts_ms, group: rec.group, model: rec.model, account: rec.account, status: rec.status, duration_ms: rec.duration_ms,
    request: { bytes: (rec.request_body || '').length, truncated: req.truncated, messages: req.messages.length, tools: req.tools ?? null, last: last ? { role: last.role, content: JSON.stringify(last.content).slice(0, 4000) } : null, headers: hdr(rec.request_headers) },
    response: { bytes: (rec.response_body || '').length, stop: resp.stop, usage: resp.usage, blocks: resp.blocks.map(b => b.type === 'text' ? { type: 'text', text: b.text.slice(0, 4000) } : b.type === 'tool_use' ? { type: 'tool_use', name: b.name, input: JSON.stringify(b.input).slice(0, 1500) } : b.type === 'thinking' ? { type: 'thinking', chars: (b.thinking || '').length } : { type: b.type }), headers: hdr(rec.response_headers) },
  };
}
async function daemonJson(p, timeout = 15000) {
  const r = await fetch(DAEMON + p, { redirect: 'error', headers: { 'x-api-key': adminKey() || '' }, signal: AbortSignal.timeout(timeout) });
  if (!r.ok) throw Object.assign(new Error('daemon answered HTTP ' + r.status), { status: 502 });
  return r.json();
}
const loadModels = () => daemonJson('/llmux/models').then(j => sessions.setModels(j.models)).catch(() => {});
loadModels(); setInterval(loadModels, 10 * 60000).unref();
const kuCache = new Map();
let generation = 0;
function usageQuery(params) {
  const window = params.get('window') || '24h';
  const models = params.get('models') || '';
  if (params.getAll('models').length > 1 || params.getAll('window').length > 1 || !WINDOWS.includes(window) ||
      models.length > 2048 || (models && (models.split(',').length > 64 ||
        models.split(',').some(m => !/^[A-Za-z0-9][A-Za-z0-9_.:/+\[\]-]{0,127}$/.test(m))))) fail(400);
  const query = new URLSearchParams({ window });
  if (models) query.set('models', models);
  return query.toString();
}

async function keysUsage(query, refresh = false) {
  const hit = kuCache.get(query);
  if (!refresh && hit && (!hit.at || Date.now() - hit.at < 15000)) return hit.promise;
  // Replace the entry before awaiting I/O. A late response may settle its
  // original caller but cannot overwrite a newer refresh for the same query.
  const before = generation;
  const entry = { at: 0 };
  entry.promise = daemonJson('/llmux/keys/usage?' + query).then(value => {
    if (generation !== before) return keysUsage(query);
    entry.at = Date.now();
    return value;
  }).catch(err => {
    if (kuCache.get(query) === entry) kuCache.delete(query);
    throw err;
  });
  kuCache.delete(query);
  if (kuCache.size >= 32) kuCache.delete(kuCache.keys().next().value);
  kuCache.set(query, entry);
  return entry.promise;
}

let listCache = { at: 0, key: '', v: null };
function sessionList(aux, queueMeta = true) {
  const key = [aux, queueMeta].join('/');
  if (listCache.v && listCache.key === key && Date.now() - listCache.at < 1500) return listCache.v;
  listCache = { at: Date.now(), key, v: sessions.list({ limit: 100000, aux, queueMeta }) };
  return listCache.v;
}
const WINDOWS = ['1h', '24h', '7d', '14d', '30d', '90d', 'all'];

// Keep the session index warm even when no browser is polling.
setInterval(() => { getDoc().catch(() => {}); }, 2000);
const ACTIVITY = process.env.LLMUX_ACTIVITY || path.join(process.env.XDG_STATE_HOME || path.join(os.homedir(), '.local/state'), 'llmux/activity.jsonl');
sessions.loadHistory(ACTIVITY).catch(() => console.error('[sessions] history unavailable'));

let cache = { at: 0, body: null };
let pending = null;
function invalidate() {
  generation++;
  pending = null;
  cache = { at: 0, body: null };
  listCache.v = null;
  kuCache.clear();
}
async function getDoc() {
  if (cache.body && Date.now() - cache.at < 900) return cache.body;
  if (!pending) {
    const before = generation;
    pending = (async () => {
      const key = adminKey();
      if (!key) fail(503);
      const r = await fetch(DAEMON + '/llmux/dashboard', { redirect: 'error', headers: { 'x-api-key': key }, signal: AbortSignal.timeout(4000) });
      if (!r.ok) fail(502);
      const raw = await r.json();
      if (before !== generation) return getDoc();
      if (!Array.isArray(raw?.activity?.completed) || !Array.isArray(raw.activity.in_flight)) fail(502);
      sessions.ingest(raw);
      // Never use activity labels to infer ownership. Only the current
      // daemon key directory participates in the display-only viewer hint.
      const emails = new Map();
      for (const row of raw.client_keys || []) {
        if (row.revoked_at_ms == null && typeof row.email === 'string' && row.id) {
          emails.set(row.id, row.email.trim().toLowerCase());
        }
      }
      const aliasKey = crypto.createHmac('sha256', key).update('llmux/webui/task-alias/v1').digest();
      cache = { at: Date.now(), body: JSON.stringify(slim(raw, key)), emails, aliasKey };
      listCache.v = null;
      return cache.body;
    })().finally(() => { if (before === generation) pending = null; });
  }
  return pending;
}

const TYPES = { '.html': 'text/html; charset=utf-8', '.js': 'text/javascript; charset=utf-8', '.css': 'text/css; charset=utf-8', '.svg': 'image/svg+xml', '.png': 'image/png', '.json': 'application/json' };
const ADMIN_PAGES = new Set(['/settings', '/access', '/keys', '/activity', '/users']);
const MANAGEMENT_PAGES = new Set(['/accounts', '/pools']);
const MANAGEMENT_ACTIONS = new Set(['login/start', 'login/code', 'login/complete', 'login/status', 'login/cancel', 'pause-account', 'remove-account', 'pools/assign', 'keys/pools']);
const UI_DIST = process.env.UI_DIST || path.join(ROOT, '..', 'ui-dist');

// The SSO bridge and direct requests intentionally resolve against the same
// issuer and the current private file. Neither result is cached across requests.
const SOMA_ME = process.env.SOMA_AUTH_ME || 'http://127.0.0.1:33000/auth/me';
const SSO_ORIGIN = (process.env.SSO_ORIGIN || '').replace(/\/$/, '');
const PUBLIC_ORIGIN = (process.env.PUBLIC_ORIGIN || '').replace(/\/$/, '');
const control = createControl({ daemon: DAEMON, configPath: CFG, adminKey,
  publicOrigin: AUTH ? PUBLIC_ORIGIN : '', loginHelper: process.env.LLMUX_WEBUI_LOGIN_HELPER });
const COOKIE_DOMAIN = process.env.COOKIE_DOMAIN || '';
const ACCESS_FILE = process.env.LLMUX_WEBUI_ACCESS_FILE;
const requireAdmins = AUTH && ACCESS_FILE !== undefined;
const roster = createRoster({ file: ACCESS_FILE || CFG + '.web-access.json', required: ACCESS_FILE !== undefined,
  requireAdmins, configPath: CFG, publicDirs: [ROOT, UI_DIST] });
if (requireAdmins) {
  try {
    if (!ACCESS_FILE.trim()) fail(503);
    roster.read();
  } catch {
    console.error('[llmux-webui] a valid access file with pinned administrator subjects is required');
    process.exit(2);
  }
}
const sec = { 'x-content-type-options': 'nosniff', 'referrer-policy': 'no-referrer', 'cache-control': 'no-store', 'x-frame-options': 'DENY' };
const reason = status => ({
  400: 'invalid request', 401: 'login required', 403: 'forbidden', 404: 'not found',
  405: 'method not allowed', 409: 'conflict', 413: 'body too large', 415: 'JSON required',
  502: 'daemon unavailable', 503: 'access unavailable',
})[status] || 'internal error';
const secret = crypto.randomBytes(32);
const digest = (...parts) => crypto.createHmac('sha256', secret).update(JSON.stringify(parts)).digest('base64url');
const safeNext = n => typeof n === 'string' && n.startsWith('/') && !/[\\\s]|\/\//.test(n) && n.length < 500 ? n : '/';

function cookieOf(req, name) {
  const match = (req.headers.cookie || '').split(';').map(v => v.trim()).filter(v => v.startsWith(name + '='));
  if (match.length !== 1) return null;
  try { return decodeURIComponent(match[0].slice(name.length + 1)); } catch { return null; }
}

// A module graph loads concurrently. Share only outstanding lookups for
// the same static-asset token, never for HTML, API requests or mutations.
const staticChecks = new Map();
async function issuer(token) {
  try {
    const r = await fetch(SOMA_ME, { redirect: 'error', headers: { cookie: 'soma_dash_token=' + encodeURIComponent(token),
      accept: 'application/json' }, signal: AbortSignal.timeout(5000) });
    if (!r.ok) fail([401, 403].includes(r.status) ? r.status : 503);
    return await r.json();
  } catch (err) { fail(err.status || 503); }
}

function assetIssuer(token) {
  if (staticChecks.has(token)) return staticChecks.get(token);
  const pending = issuer(token).finally(() => staticChecks.delete(token));
  staticChecks.set(token, pending);
  return pending;
}

async function identify(req, res, bridge = false, asset = false) {
  let token, actor;
  if (AUTH) {
    token = cookieOf(req, bridge ? 'soma_dash_token' : 'llmux_sso');
    if (!token) fail(401);
    const me = await (asset ? assetIssuer(token) : issuer(token));
    const doc = roster.read();
    actor = { ...authorize(doc, me), doc, me };
  } else {
    if (!LOOPBACK.has(req.socket.remoteAddress) ||
        !/^(?:127\.0\.0\.1|localhost|\[::1\])(?::\d{1,5})?$/.test(req.headers.host || '')) fail(403);
    token = cookieOf(req, 'llmux_local');
    if (!token || !/^[\w-]{43}$/.test(token)) {
      token = crypto.randomBytes(32).toString('base64url');
      res.setHeader('set-cookie', 'llmux_local=' + token + '; Path=/; HttpOnly; SameSite=Strict');
    }
    const doc = roster.read();
    if (doc.admins) fail(403); // never bypass an SSO owner pin via a local bind
    actor = { id: 'local', role: 'admin', user: { name: 'Local', email: null }, doc };
  }
  const sessionId = digest('session', actor.id, token);
  return { ...actor, sessionId, csrf: digest('csrf', sessionId, actor.role) };
}

function redirect(res, location, cookies) {
  res.writeHead(302, { ...sec, location, ...(cookies && { 'set-cookie': cookies }) });
  res.end();
}

const clearNext = 'llmux_next=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Lax';
function bridgeReturn(req, res, next) {
  const token = cookieOf(req, 'soma_dash_token');
  let exp = 0;
  try { exp = JSON.parse(Buffer.from(token.split('.')[1], 'base64url').toString()).exp; } catch {}
  const maxAge = Number.isSafeInteger(exp) && exp > 0 ? Math.max(0, exp - Math.floor(Date.now() / 1000)) : 86400;
  const domain = COOKIE_DOMAIN ? '; Domain=' + COOKIE_DOMAIN : '';
  return redirect(res, PUBLIC_ORIGIN + next, [
    'llmux_sso=' + encodeURIComponent(token) + domain + '; Path=/; Max-Age=' + maxAge + '; HttpOnly; Secure; SameSite=Lax',
    clearNext,
  ]);
}

function checkCsrf(req, actor) {
  const origin = AUTH ? PUBLIC_ORIGIN : 'http://' + req.headers.host;
  if (!origin || req.headers.origin !== origin || req.headers['x-llmux-csrf'] !== actor.csrf) fail(403);
}

async function jsonBody(req, max = 64 * 1024) {
  if (!/^application\/json(?:\s*;\s*charset=utf-8)?$/i.test(req.headers['content-type'] || '')) fail(415);
  if (+req.headers['content-length'] > max) fail(413);
  const chunks = [];
  let size = 0;
  for await (const chunk of req.iterator({ destroyOnReturn: false })) {
    size += chunk.length;
    if (size > max) { req.resume(); fail(413); }
    chunks.push(chunk);
  }
  try {
    const body = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(Buffer.concat(chunks)));
    if (!body || typeof body !== 'object' || Array.isArray(body)) fail(400);
    return body;
  } catch { fail(400); }
}

function bounded(value, fallback, max) {
  if (value === null) return fallback;
  if (!/^\d+$/.test(value) || +value < 1 || +value > max) fail(400);
  return +value;
}

// Never mask or mutate an administrator card. Issue opaque aliases in a fresh
// allowlisted DTO so even newly added session fields are private by default.
function teamList(list, limit, actor) {
  const viewer = actor.me?.user.provider === 'google' && actor.user.email;
  const alias = (kind, id) => crypto.createHmac('sha256', cache.aliasKey).update(JSON.stringify([kind, id])).digest('base64url');
  const code = (id, length) => Array.from(Buffer.from(id, 'base64url').subarray(0, length),
    byte => 'ABCDEFGHJKLMNPQRSTUVWXYZ23456789'[byte & 31]).join('');
  const users = {};
  const number = n => Number.isSafeInteger(n) && n >= 0 ? n : 0;
  const rows = list.cards.slice(0, limit).map(c => {
    const sid = alias('work', c.sid).slice(0, 20);
    let owner = null;
    if (c.owner) {
      const tenant = alias('owner', c.owner.tenant).slice(0, 18);
      const self = viewer && cache.emails.get(c.owner.tenant) === viewer;
      const name = (self ? '나 · 멤버 ' : '멤버 ') + code(tenant, 5);
      owner = users[tenant] ||= { tenant, name, short: name, hue: tenant.charCodeAt(0) % 8 };
    }
    return { sid, title: '작업 ' + code(sid, 6), owner,
      status: ['running', 'waiting', 'stalled', 'idle', 'past'].includes(c.status) ? c.status : 'past',
      client: ['Claude Code', 'Codex', 'Antigravity', 'SDK', 'soma-work', 'soma'].includes(c.client) ? c.client : '기타',
      first_ms: number(c.first_ms) || null, last_ms: number(c.last_ms) || null,
      inflight: number(c.inflight), requests: number(c.requests), errors: number(c.errors) };
  });
  return { at: Date.now(), total: list.total, sessions: rows, users };
}

// Do not redirect a provider code to SSO, serve third-party resources, or
// leave the code in the location bar after visiting a return page.
function returnPage(res, success) {
  const nonce = crypto.randomBytes(24).toString('base64');
  res.writeHead(success ? 200 : 400,{ ...sec, 'content-type':'text/html; charset=utf-8',
    'content-security-policy':"default-src 'none'; base-uri 'none'; frame-ancestors 'none'; script-src 'nonce-"+nonce+"'; style-src 'nonce-"+nonce+"'" });
  res.end(`<!doctype html><html lang="ko"><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
    <title>llmux · 구독 로그인</title><style nonce="${nonce}">body{font:16px/1.6 system-ui;max-width:32em;margin:16vh auto;padding:1em;color-scheme:light dark}h1{font-size:22px}</style>
    <script nonce="${nonce}">history.replaceState(null,"","/accounts");if(window.opener)window.opener=null;${success ? 'try{window.close()}catch{}' : ''}</script>
    <h1>${success ? '승인을 확인하고 있습니다' : '로그인을 완료하지 못했습니다'}</h1>
    <p>${success ? '이 창이 닫히지 않으면 원래 계정 화면에서 연결 결과를 확인하세요.' : '원래 계정 화면으로 돌아가 다시 시도하세요.'}</p></html>`);
}

async function handler(req, res) {
  const url = new URL(req.url, 'http://localhost');
  const p = url.pathname;
  const isApi = p.startsWith('/api/');
  const method = req.method;
  const read = method === 'GET' || method === 'HEAD';
  const pageRoute = p === '/' || p === '/tasks' || ADMIN_PAGES.has(p) || MANAGEMENT_PAGES.has(p);
  const bridge = AUTH && p === '/__llmux/bridge';
  const json = (obj, status = 200) => {
    res.writeHead(status, { ...sec, 'content-type': 'application/json' });
    res.end(method === 'HEAD' ? undefined : JSON.stringify(obj));
  };
  if (p.startsWith('/api/islands-login/')) {
    // Retired WebUI-to-app handoffs terminate old listeners immediately.
    // Ordinary Islands management continues through the /llmux routes.
    req.resume();
    return json({error:'이 로그인 연결은 종료되었습니다. WebUI를 새로고침하세요.',code:'login_expired'},410);
  }
  if (p.startsWith('/oauth/')) {
    if (!AUTH || !control.returnBrowser || method !== 'GET' || url.hash || req.url.length > 8192 ||
        !/^\/oauth\/(?:claude|gemini|openrouter\/[a-zA-Z0-9_-]{43})$/.test(p) || req.url.split('?')[0] !== p)
      return returnPage(res,false);
    try {
      // Retry only the read-only identity lookup. A one-time code must
      // never be redirected through SSO or submitted twice on a retry.
      let actor;
      try { actor = await identify(req,res); }
      catch (error) {
        if (error.status !== 503 || res.destroyed) throw error;
        await new Promise(resolve=>setTimeout(resolve,250));
        actor = await identify(req,res);
      }
      if (res.destroyed) return;
      const incoming = new URL(p + url.search, PUBLIC_ORIGIN);
      const result = await control.returnBrowser(incoming,{role:actor.role,sessionId:actor.sessionId,revision:actor.doc.revision});
      return returnPage(res,result);
    } catch { return returnPage(res,false); }
  }
  if (p.startsWith('/llmux/')) {
    return islands(req,url,{origin:AUTH ? PUBLIC_ORIGIN : '', daemon:DAEMON, readBody:jsonBody},(value,status)=>{
      if (status === 200 && (req.method === 'POST' || value.phase === 'done') &&
          (!p.includes('/login/') || value.phase === 'done')) invalidate();
      return json(value,status);
    });
  }
  const reject = status => {
    if (isApi) return json({ error: reason(status) }, status);
    res.writeHead(status, { ...sec, 'content-type': 'text/html; charset=utf-8' });
    res.end('<!doctype html><meta charset=utf-8><title>llmux</title><p>' +
      (status === 403 ? '이 계정에는 접근 권한이 없습니다.' : status === 503 ? '로그인을 확인할 수 없습니다.' : reason(status)) + '</p>');
  };
  if (p === '/favicon.ico') { res.writeHead(204, sec); return res.end(); }
  // A terminal bridge response must not trap a denied user in the SSO
  // dashboard's cookie-based return loop. Only the /login redirect replaces it.
  if (bridge) res.setHeader('set-cookie', clearNext);
  if (bridge && !read) return reject(405);
  const next = safeNext(url.searchParams.get('next') || cookieOf(req, 'llmux_next'));
  let actor;
  const asset = read && /^\/(?:ui\/)?[A-Za-z0-9_][A-Za-z0-9_.-]*\.(?:js|css|png|svg)$/.test(p);
  try { actor = await identify(req, res, bridge, asset); }
  catch (err) {
    if (err.status === 401 && !isApi && read) {
      if (bridge) return redirect(res, '/login', 'llmux_next=' + encodeURIComponent(next) + '; Path=/; Max-Age=900; HttpOnly; Secure; SameSite=Lax');
      return redirect(res, SSO_ORIGIN + '/__llmux/bridge?next=' + encodeURIComponent(safeNext(p + url.search)));
    }
    return reject(err.status || 503);
  }
  if (bridge) return bridgeReturn(req, res, next);
  const { role, sessionId } = actor;
  const isAdmin = role === 'admin';
  const manage = isAdmin || role === 'account_manager';
  const controlRoute = p === '/api/control' || p.startsWith('/api/control/');
  const action = p.slice('/api/control/'.length);
  if (!isAdmin) {
    if (ADMIN_PAGES.has(p) || (!manage && MANAGEMENT_PAGES.has(p))) return reject(403);
    if (isApi && p !== '/api/whoami' && p !== '/api/sessions' &&
        !(manage && (p === '/api/control' || controlRoute && MANAGEMENT_ACTIONS.has(action)))) return reject(403);
  }
  const mutation = method === 'POST' && (p === '/api/access' || (controlRoute && action));
  if (!read && !mutation) return reject(405);
  if (p === '/api/whoami') return json({ user: actor.user, isAdmin, role, csrf: actor.csrf, logout: AUTH ? SSO_ORIGIN + '/auth/logout' : null });
  const revision = actor.doc.revision;
  // Reuse only this request's verified identity. Read the current local grant
  // synchronously after slow daemon I/O and before releasing data or writing.
  const checkGrant = (write = false) => {
    const doc = roster.read();
    const currentRole = AUTH ? authorize(doc, actor.me).role : (doc.admins ? null : 'admin');
    if (res.destroyed || actor.sessionId !== sessionId || currentRole !== role ||
        (write && doc.revision !== revision)) fail(403);
  };
  const sendProtected = (value, serialized = false) => {
    try { checkGrant(); } catch (err) { return reject(err.status || 503); }
    if (!serialized) return json(value);
    res.writeHead(200, { ...sec, 'content-type': 'application/json' });
    res.end(method === 'HEAD' ? undefined : value);
  };
  if (controlRoute || p === '/api/access') {
    let body;
    if (mutation) {
      if (url.search) return reject(400);
      checkCsrf(req, actor);
      body = await jsonBody(req);
      // A slow request body must not retain a revoked grant or expired token.
      actor = await identify(req, res);
      checkCsrf(req, actor);
      if (actor.role !== role || actor.sessionId !== sessionId ||
          (controlRoute && actor.doc.revision !== revision)) return reject(403);
    }
    if (p === '/api/access') return json(mutation ? roster.change(actor, body) : publicRoster(actor.doc));
    if (!mutation && (p !== '/api/control' || method !== 'GET')) return reject(405);
    if (mutation && !/^[a-z-]+(?:\/[a-z-]+)?$/.test(action)) return reject(404);
    let mayHaveChanged = false;
    try {
      const desktopBlocked = AUTH && role === 'account_manager' && !process.env.LLMUX_WEBUI_LOGIN_HELPER;
      if (desktopBlocked && action.startsWith('login/')) controlError(503, 'login_unavailable');
      // The network check precedes any final account type lookup.
      const authorizeWrite = async () => {
        const current = await identify(req, res);
        checkCsrf(req, current);
        if (res.destroyed || current.sessionId !== sessionId || current.role !== role ||
            current.doc.revision !== revision) return false;
        actor = current;
        return true;
      };
      const beforePost = () => {
        checkGrant(true);
        // Starting and cancelling a login affect the job, not dashboard data.
        // Once a write is attempted, a lost acknowledgment is also dirty.
        mayHaveChanged = action !== 'login/start' && action !== 'login/cancel';
      };
      const authorizeLogin = async () => {
        if (!await authorizeWrite()) return false;
        beforePost();
        return true;
      };
      const waiter = action === 'login/status' && body?.wait === true ? new AbortController() : null;
      if (waiter) {
        if (res.destroyed) return;
        res.once('close',()=>waiter.abort());
      }
      const result = await control({ action, method, body, role, sessionId, revision,
        authorizeWrite, beforePost, authorizeLogin, signal:waiter?.signal });
      if (action === 'login/status' && result.phase === 'done') mayHaveChanged = true;
      if (!action && desktopBlocked) result.desktop_login_blocked = true;
      if (!action && result.remote_login) result.gemini_login = hasGoogleClient();
      return sendProtected(result);
    } catch (err) {
      const status = Number.isInteger(err?.status) && err.status >= 400 && err.status < 600 ? err.status : 502;
      return err?.publicBody ? json(err.publicBody, status) : reject(status);
    } finally { if (mayHaveChanged) invalidate(); }
  }
  const anon = url.searchParams.has('anon');
  const sendJson = (obj, code = 200) => code === 200 ? sendProtected(anon ? maskDeep(obj) : obj) : json(obj, code);
  if (p === '/api/dashboard' || p === '/api/sessions' || p === '/api/users' || p === '/api/keys-usage') {
    const query = p === '/api/users' || p === '/api/keys-usage' ? usageQuery(url.searchParams) : null;
    const limit = p === '/api/sessions' ? bounded(url.searchParams.get('limit'), 600, 10000) : null;
    try {
      if (p === '/api/keys-usage') return sendJson(await keysUsage(query, url.searchParams.get('refresh') === '1'));
      const doc = await getDoc();
      if (p === '/api/dashboard') return sendProtected(anon ? anonymize(doc) : doc, true);
      if (p === '/api/sessions') {
        const r = sessionList(url.searchParams.has('aux'), isAdmin);
        if (!isAdmin) return sendProtected(teamList(r, limit, actor));
        const users = Object.fromEntries([...sessions.users.keys()].map(t => [t, sessions.userOf(t)]));
        return sendJson({ at: Date.now(), host: HOST, backfill: sessions.backfill, total: r.total, auxBy: r.auxBy, users, sessions: r.cards.slice(0, limit) });
      }
      const ku = await keysUsage(query);
      const r = sessionList(false);
      return sendJson({ at: Date.now(), host: HOST, window: url.searchParams.get('window') || '24h', error: null,
        from_ms: ku.from_ms, to_ms: ku.to_ms, auxBy: r.auxBy, users: sessions.usersView(ku, r.cards) });
    } catch (err) { return reject(err.status === 503 ? 503 : 502); }
  }
  const [, sid, resource, agent] = /^\/api\/session\/([^/]+)(?:\/(requests|agent\/([0-9a-z]+)))?$/.exec(p) || [];
  if (sid && !validUuid(sid)) {
    if (!validSid(sid) || agent) return reject(404);
    // An admin deep link can arrive before the first dashboard poll. Only the
    // daemon or history can establish a managed thread, never a file or label.
    if (!sessions.sessions.has(sid)) {
      await getDoc();
      checkGrant();
      if (!sessions.sessions.has(sid)) return reject(404);
    }
  }
  if (sid && !resource) {
    try {
      const s = sessions.sessions.get(sid);
      // Cheap change key: polling a long session re-sends megabytes only when something moved.
      let fsz = 0;
      if (validUuid(sid)) {
        sessions.refreshFiles();
        const f = sessions.files.get(sid);
        try { if (f) fsz = fs.statSync(f).size; } catch {}
      }
      // Two estimates can move in opposite directions without changing the
      // total. Include each unresolved quote in the detail page revision.
      const estimates = [];
      if (s) for (const row of s.rows.values()) {
        if (row.cost_usd != null && row.priced !== false) continue;
        const quote = sessions.quote(row);
        estimates.push([row.id, row.at_ms, quote.cost, quote.costIncomplete, !!quote.group_rate]);
      }
      const priceVersion = `${s?.quoteVersion || 0}:${estimates.length ? digest(estimates) : ''}`;
      const v = `${s ? s.rows.size : 0}:${s ? s.last_ms : 0}:${s ? s.inflight.length : 0}:${fsz}:${sessions.modelRevision}:${priceVersion}`;
      if (url.searchParams.get('v') === v) return sendJson({ same: true, v });
      const chat = await sessions.chat(sid, fetchRaw);
      const card = s ? sessions.card(s) : null;
      const requests = sessions.rowsFor(sid).map(r => ({ ...r, ...sessions.quote(r) }));
      const overview = buildOverview(chat.entries, requests, r => r.cost);
      const tail = bounded(url.searchParams.get('tail'), 0, 5000);
      if (tail) { chat.entries = chat.entries.filter(e => e.kind !== 'meta').slice(-tail); chat.subagents = (chat.subagents || []).slice(-5); }
      const meta = sessions.meta.get(sid) || null;
      const kinds = {}; for (const r of requests) kinds[r.msg_kind || 'other'] = (kinds[r.msg_kind || 'other'] || 0) + 1;
      return sendJson({ v, priceVersion, card, chat, overview, meta: meta && !meta.missing ? { ...meta, prompts: undefined } : null, requestCount: requests.length, requestKinds: kinds });
    } catch (e) { return reject(e.status === 400 ? 400 : 500); }
  }
  // One page of a session's llmux requests, newest first. The 요청 tab loads the next older page with
  // ?before=<cursor> as the list scrolls, and a running session's new requests with ?after=<cursor>.
  if (resource === 'requests') {
    const q = Object.fromEntries(['kind', 'limit', 'before', 'after', 'offset'].map(k => [k, url.searchParams.get(k) || '']));
    const page = requestPage(sessions.rowsFor(sid), q);
    return sendJson({ ...page, dropped: sessions.droppedFor(sid), rows: page.rows.map(r => ({ ...r, ...sessions.quote(r) })) });
  }
  if (agent) {
    const r = sessions.subagentChat(sid, agent);
    return r ? sendJson(r) : sendJson({ error: 'not found' }, 404);
  }
  // The whole raw-io record, verbatim, for the raw viewer (bodies are bounded at capture: raw_io.max_body_bytes).
  if (url.pathname === '/api/raw-full') {
    const id = Number(url.searchParams.get('id')), at = Number(url.searchParams.get('at_ms'));
    const rec = await fetchRaw(id, at).catch(() => null);
    if (!rec) return sendJson({ error: 'raw-io 기록을 찾을 수 없습니다 (보관 기간이 지났거나, 캡처가 꺼져 있거나, 모르는 id)' }, 404);
    const mask = (h) => (h || []).map(x => Array.isArray(x) ? x : [x.name, x.value]).map(([k, v]) => [k, SECRET_HEADERS.test(k) ? '•••redacted' : String(v)]);
    const up = rec.upstream ? { ...rec.upstream, request_headers: rec.upstream.request_headers ? mask(rec.upstream.request_headers) : null, response_headers: rec.upstream.response_headers ? mask(rec.upstream.response_headers) : null } : null;
    return sendJson({ ...rec, request_headers: rec.request_headers ? mask(rec.request_headers) : null,
      response_headers: rec.response_headers ? mask(rec.response_headers) : null, upstream: up,
      port: Number(new URL(DAEMON).port) || 3456 });
  }
  if (url.pathname === '/api/raw') {
    const id = Number(url.searchParams.get('id')), at = Number(url.searchParams.get('at_ms'));
    const rec = await fetchRaw(id, at).catch(() => null);
    return rec ? sendJson(rawSummary(rec)) : sendJson({ error: 'raw-io record not found (archived, capture off, or unknown id)' }, 404);
  }
  if (url.pathname === '/api/health') {
    res.writeHead(200, { ...sec, 'content-type': 'application/json' });
    return res.end(JSON.stringify({ ok: true, host: HOST, daemon: DAEMON, cached_age_ms: cache.at ? Date.now() - cache.at : null }));
  }
  if (isApi) return reject(404);
  // The provider marks drawn left of model names, from @2lab.ai/ui without loading the whole library.
  if (url.pathname === '/ui/llmux-model-mark.js') {
    // Revalidated on every load (ETag): the chunk name changes with each @2lab.ai/ui build, so a cached shim
    // must not outlive an upgrade of UI_DIST.
    return fs.readFile(path.join(UI_DIST, 'index.js'), 'utf8', (err, src) => {
      if (err) return reject(404);
      const body = modelMarkShim(src);
      const etag = '"' + crypto.createHash('sha1').update(body).digest('base64url') + '"';
      const head = { 'x-content-type-options': 'nosniff', 'cache-control': 'no-cache', etag, 'content-type': TYPES['.js'] };
      if (req.headers['if-none-match'] === etag) { res.writeHead(304, head); return res.end(); }
      res.writeHead(200, head);
      res.end(req.method === 'HEAD' ? undefined : body);
    });
  }
  const m = /^\/ui\/([A-Za-z0-9_][A-Za-z0-9_.-]*\.(?:js|css))$/.exec(url.pathname);
  if (m) {
    const f = path.join(UI_DIST, m[1]);
    return fs.readFile(f, (err, buf) => {
      if (err) return reject(404);
      res.writeHead(200, { 'x-content-type-options': 'nosniff', 'cache-control': 'no-cache', 'content-type': TYPES[path.extname(f)] });
      res.end(req.method === 'HEAD' ? undefined : buf);
    });
  }
  const rel = pageRoute ? 'app.html' : url.pathname.replace(/^\/+/, '');
  if (rel === 'app.html') {
    // Check after authentication and authorization, independently of API access.
    const picker = await fs.promises.lstat(path.join(UI_DIST, 'resource-picker.js')).catch(() => null);
    if (!picker?.isFile() || !picker.size) {
      res.writeHead(503, { ...sec, 'content-type': 'text/plain; charset=utf-8' });
      return res.end('UI kit unavailable. Run node webui/prepare-ui.mjs or check UI_DIST.');
    }
  }
  const file = path.normalize(path.join(ROOT, rel));
  if (!file.startsWith(ROOT + path.sep) || !TYPES[path.extname(file)] || path.extname(file) === '.json') { res.writeHead(404, sec); return res.end('not found'); }
  fs.readFile(file, (err, buf) => {
    if (err) { res.writeHead(404, sec); return res.end('not found'); }
    res.writeHead(200, { ...sec, 'content-type': TYPES[path.extname(file)] });
    res.end(req.method === 'HEAD' ? undefined : buf);
  });
}

// Never log the URL, cookies, daemon bodies or thrown credential-bearing messages.
const safe = (req, res) => handler(req, res).catch(err => {
  const code = [400, 401, 403, 404, 405, 409, 413, 415, 500, 502, 503].includes(err?.status) ? err.status : 500;
  if (res.headersSent) return res.end();
  res.writeHead(code, { ...sec, 'content-type': 'application/json' });
  res.end(JSON.stringify({ error: reason(code) }));
});

for (const h of BIND) {
  http.createServer(safe).listen(PORT, h, () => console.log('[llmux-webui] listening on port ' + PORT))
    .on('error', () => { console.error('[llmux-webui] bind failed'); process.exitCode = 2; });
}
