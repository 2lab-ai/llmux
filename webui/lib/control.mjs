// Web console management boundary (PRD 30). Authentication, CSRF and body
// limits live in server.mjs. Authorization and validation are per operation.
import { randomBytes } from 'node:crypto';
import { createRemoteLogin } from './remote-login.mjs';
import { isDeepStrictEqual } from 'node:util';
import { check, containsKey, fail, fresh, identifier, isSubscription, label, legacyLabel, namedPool, operation, publicLabel,
  record, settings, validRevision, verify } from './control-schema.mjs';
import { accounts, codexModels, creditFields, liveKeys, poolRows, readControl, usageFields, warnings } from './control-view.mjs';

const daemonErrors = new Set(['invalid_request','unknown_account','unsupported','busy','account_changed',
  'no_credit_available','switch_refused','upstream_error','persistence_error']);

function daemonRequest(daemon, key, { authorizeWrite, beforePost }) {
  return async function request(path, body, expectedAccount) {
    const consume = path === '/llmux/reset-credits/consume';
    const uncertain = () => fail(502, 'uncertain', {request_id:body.redeem_request_id});
    // The web caller must still have the same grant after any roster or
    // catalog reads. A preflight rejection is not an uncertain redemption.
    if (body && authorizeWrite && !await authorizeWrite()) fail(403, 'forbidden');
    if (expectedAccount) {
      // Bind the confirmed row to its process-scoped revision. An older
      // daemon accepts unknown JSON fields, so require explicit support.
      const latest = await request('/llmux/dashboard');
      if (latest.guarded_writes !== true) fail(503,'upgrade_required');
      fresh(accounts(latest).some(row => row.name === expectedAccount.name &&
        row.type === expectedAccount.type && row.revision === expectedAccount.revision));
      body = {...body, expected_type:expectedAccount.type, expected_revision:expectedAccount.revision};
    }
    // No await between this local grant check and dispatch. The account
    // type lookup above may have outlasted the caller's authorization.
    if (body) beforePost?.();
    let response;
    try {
      response = await fetch(daemon + path, {
        method: body ? 'POST' : 'GET', redirect:'manual', signal:AbortSignal.timeout(60000),
        headers: { 'x-api-key':key, 'content-type':'application/json' },
        body:body ? JSON.stringify(body) : undefined
      });
    } catch {
      if (consume) uncertain();
      fail(503, 'unavailable');
    }
    const data = await response.json().catch(() => null);
    // Mutation acknowledgments, device codes and redemption IDs are tiny.
    // Fail closed on credential echoes before decoding even an error reply.
    if ((body || path.includes('?')) && containsKey(JSON.stringify(data), key)) {
      if (consume) uncertain();
      fail(502, 'invalid_response');
    }
    if (response.status !== 200) {
      const code = data?.error?.type;
      if (consume && response.status === 409 && code === 'pending_redemption' && identifier(data.pending_request_id)) {
        const pending = {pending_request_id:data.pending_request_id};
        if (identifier(data.pending_credit_id)) pending.pending_credit_id = data.pending_credit_id;
        fail(409, code, pending);
      }
      if (consume && (code === 'uncertain' || !daemonErrors.has(code))) uncertain();
      verify(response.status >= 400);
      if (response.status === 409 && (path === '/llmux/add-account' || path === '/llmux/pools')) fail(409,'duplicate');
      if (response.status === 409 && expectedAccount) fail(409,'stale');
      if (response.status === 401 || response.status === 403) fail(503,'unavailable');
      fail(response.status, daemonErrors.has(code) ? code : 'refused');
    }
    if (consume && !record(data)) uncertain();
    verify(record(data));
    return data;
  };
}

function settingsReceipt(body, reply) {
  const expected = Object.keys(body);
  const matches = (fields, restart) => Array.isArray(fields) && new Set(fields).size === fields.length &&
    isDeepStrictEqual(new Set(fields), new Set(expected.filter(k => !!settings[k][2] === restart)));
  verify(reply.ok === true && matches(reply.applied, false) && matches(reply.restart_required, true));
  const result = { ok:true, applied:reply.applied, restart_required:reply.restart_required };
  if ('email_anonymous' in body) verify(reply.email_anonymous === body.email_anonymous);
  if (typeof reply.email_anonymous === 'boolean') result.email_anonymous = reply.email_anonymous;
  return result;
}

async function providerSettings(request, action, path, body) {
  const doc = await request('/llmux/dashboard');
  fresh(doc[action]?.available === true);
  if (body.default_model) check((await codexModels(request)).includes(body.default_model));
  const reply = await request(path,body);
  const codex = action === 'codex';
  verify(reply.ok === true && label(reply.default_model) &&
    (reply.reasoning_effort === null || identifier(reply.reasoning_effort)) &&
    (codex ? typeof reply.fast === 'boolean' : reply.persisted === true));
  for (const [k,v] of Object.entries(body)) {
    verify(reply[k] === (k === 'reasoning_effort' && (!v || v === 'unset') ? null : v));
  }
  const result = {ok:true, default_model:reply.default_model, reasoning_effort:reply.reasoning_effort};
  if (codex) result.fast = reply.fast;
  else result.persisted = true;
  return result;
}

function poolTarget(doc, keys, id) {
  if (id.startsWith('key:')) fresh(keys.some(k => 'key:' + k.id === id));
  else if (id !== 'shared') fresh(namedPool(id) && poolRows(doc).some(p => p.name === id));
}

async function poolChange(request, doc, action, path, body, expectedAccount) {
  const keys = body.id || body.pool?.startsWith('key:') ? liveKeys(await request('/llmux/keys')) : [];
  if (body.pool) poolTarget(doc, keys, body.pool);
  if (body.id) fresh(keys.some(k => k.id === body.id));
  for (const pool of body.pools || []) poolTarget(doc,keys,pool);

  let expected;
  let payload = body;
  switch (action) {
    case 'pools':
      if (doc.guarded_writes !== true) fail(503,'upgrade_required');
      if (poolRows(doc).some(p => p.name === body.name)) fail(409, 'duplicate');
      payload = {...body,create_only:true};
      expected = {name:body.name, mode:body.mode ?? null, created:true};
      break;
    case 'pools/remove':
      poolTarget(doc,keys,body.name);
      payload = {name:body.name};
      expected = {name:body.name, removed:true};
      break;
    case 'pools/default': expected = {default_pools:body.pools}; break;
    case 'pools/assign': expected = {account:body.account, pool:body.pool}; break;
    default: expected = body;
  }
  const { ok, entry } = await request(path,payload,expectedAccount);
  verify(ok === true && record(entry) && Object.entries(expected).every(([k,v]) => isDeepStrictEqual(entry[k],v)));
  if (action === 'pools/assign') {
    // A reset-based loan can legitimately have no end yet, until the next poll.
    if (body.until === 'reset') {
      verify(entry.until_source === 'reset' && (entry.until == null || Number.isSafeInteger(entry.until)));
      expected.until_source = 'reset';
    } else {
      verify(entry.until_source == null && (entry.until ?? null) === (body.until ?? null));
    }
    if (entry.until != null) expected.until = entry.until;
  }
  return {ok:true, entry:expected};
}

function provider(doc) {
  return ['claude','oauth','codex','gemini','grok'].includes(doc.provider) ? {provider:doc.provider} : {};
}

async function usage(request, action, path, body, rows) {
  const targets = rows.filter(row => !body.account || row.name === body.account);
  if (action === 'refresh-usage') {
    const names = new Set(targets.filter(row => isSubscription(row.type)).map(row => row.name));
    if (body.account && !names.size) fail(422,'unsupported');
    const reply = await request(path,body);
    verify(Array.isArray(reply.results));
    const results = reply.results.map(row => {
      verify(names.delete(row?.account) && typeof row.ok === 'boolean');
      const result = {account:row.account, ok:row.ok, ...provider(row), ...usageFields(row.usage_control)};
      if (!row.ok) result.error = '사용량을 갱신하지 못했습니다.';
      return result;
    });
    verify(!names.size && reply.ok === results.every(r => r.ok));
    return {ok:reply.ok, results};
  }

  if (!['oauth','codex'].includes(targets[0].type)) fail(422,'unsupported');
  if (action === 'reset-credits') {
    const reply = await request(path + '?account=' + encodeURIComponent(body.account));
    verify(reply.account === body.account && Array.isArray(reply.credits) && typeof reply.redeemable === 'boolean');
    const result = {account:body.account, redeemable:reply.redeemable, ...provider(reply),
      ...creditFields(reply), ...warnings(reply)};
    for (const k of ['available_count','applicable_available_count']) {
      if (Number.isSafeInteger(reply[k]) && reply[k] >= 0) result[k] = reply[k];
    }
    return result;
  }

  // The daemon persists a pending receipt before redemption. One click sends
  // exactly one request. If it could have been spent, preserve the same ID.
  const reply = await request(path,body);
  try {
    verify(['reset','already_redeemed','nothing_to_reset','no_credit','cooldown'].includes(reply.outcome) &&
      reply.request_id === body.redeem_request_id && Number.isSafeInteger(reply.windows_reset));
    const result = {outcome:reply.outcome, request_id:body.redeem_request_id, windows_reset:reply.windows_reset,
      ...warnings(reply), ...usageFields(reply.usage_control)};
    if (reply.credit_id != null) {
      verify(identifier(reply.credit_id) && (!body.credit_id || reply.credit_id === body.credit_id));
      result.credit_id = reply.credit_id;
    }
    return result;
  } catch {
    fail(502, 'uncertain', {request_id:body.redeem_request_id});
  }
}

async function rosterChange(request, admin, action, path, body) {
  const doc = await request('/llmux/dashboard');
  const rows = accounts(doc);
  const target = body.account || (action === 'remove-account' && body.name);
  let expectedAccount;
  if (target) {
    const account = rows.find(row => row.name === target);
    fresh(account);
    if (!admin && !isSubscription(account.type)) fail(403, 'forbidden');
    if (['pause-account','remove-account','pools/assign'].includes(action)) {
      if (doc.guarded_writes !== true || !validRevision(account.revision)) fail(503,'upgrade_required');
      fresh(!body.expected_revision || body.expected_revision === account.revision);
      expectedAccount = account;
    }
  }
  if (action === 'pools' || action.startsWith('pools/') || action === 'keys/pools') {
    return poolChange(request, doc, action, path, body, expectedAccount);
  }
  if (action === 'refresh-usage' || action.startsWith('reset-credits')) return usage(request, action, path, body, rows);

  if (action === 'add-account') {
    if (rows.some(row => row.name === body.name || legacyLabel(row.name) === body.name)) fail(409,'duplicate');
    // Older daemons can only upsert by name. Send an independent, unguessable
    // name even if another writer claims the requested label after this GET.
    const fallback = body.name + '~' + randomBytes(16).toString('base64url');
    const reply = await request(path,{...body,name:fallback,web_login_name:body.name,create_only:true});
    if (reply.added === false) fail(409,'duplicate');
    verify(reply.ok === true && reply.type === 'apikey' && reply.added === true &&
      (reply.name === body.name || reply.name === fallback) && publicLabel(reply.name));
    return {ok:true, name:reply.name, type:'apikey', added:true};
  }
  const reply = await request(path,body,expectedAccount);
  verify(reply.ok === true);
  switch (action) {
    case 'remove-account':
      verify(reply.name === body.name && reply.removed === true);
      return {ok:true, name:body.name, removed:true};
    case 'pause-account':
      verify(reply.account === target && reply.paused === body.paused);
      return {ok:true, account:target, paused:body.paused};
    case 'account-limits':
      verify(reply.account === target);
      return {ok:true, account:target};
    case 'switch':
      verify(reply.current === target);
      return {ok:true, current:target, ...warnings(reply)};
  }
}

function grokDeviceCode(reply) {
  const { verification_uri, user_code } = reply;
  verify(label(verification_uri) && !/[\\\s]/.test(verification_uri) && identifier(user_code) && user_code.length <= 64);
  let url;
  try { url = new URL(verification_uri); } catch { fail(502,'invalid_response'); }
  verify(url.protocol === 'https:' && !url.username && !url.password && !url.port &&
    /(^|\.)(x\.ai|grok\.com)$/.test(url.hostname) && !url.hash);
  for (const [k,v] of url.searchParams) verify(['code','user_code','userCode'].includes(k) && v === user_code);
  return {verification_uri, user_code};
}

export function createControl(options) {
  const {daemon, configPath, adminKey, loginHelper} = options;
  const remote = loginHelper == null ? null : createRemoteLogin(options,grokDeviceCode);
  // The Rust LoginRegistry keeps just one job. sessionId is the server-derived
  // principal + login session binding, never a client-provided field.
  let login;
  const creating = new Set();
  async function loginAction(request, {action, body, sessionId, role, revision}, path) {
    if (action === 'login/complete' || action === 'login/code') fail(410,'login_expired');
    if (!sessionId) fail(403,'forbidden');
    if (role !== 'admin') fail(503,'login_unavailable');
    if (action === 'login/start') {
      check(!body.replace);
      const reply = await request(path,body);
      verify(reply.ok === true && reply.provider === body.provider && identifier(reply.state));
      login = {state:reply.state, provider:body.provider, sessionId, role, revision};
      return {ok:true, state:reply.state, provider:body.provider};
    }
    const owner = login;
    if (!owner || owner.state !== body.state || owner.sessionId !== sessionId || owner.role !== role || owner.revision !== revision) fail(403,'forbidden');
    if (action === 'login/cancel') {
      const reply = await request(path,body);
      verify(reply.ok === true && typeof reply.cancelled === 'boolean');
      if (reply.cancelled && login === owner) login = undefined;
      return {ok:true, cancelled:reply.cancelled};
    }
    let reply;
    try { reply = await request(path + '?state=' + encodeURIComponent(owner.state)); }
    catch (err) {
      if (err.status !== 404) throw err;
      if (login === owner) login = undefined;
      fail(404, 'login_expired');
    }
    fresh(login === owner);
    if (reply.phase === 'pending') {
      const device = owner.provider === 'grok' && reply.verification_uri ? grokDeviceCode(reply) : {};
      return {phase:'pending', ...device};
    }
    verify(reply.phase === 'error' || (reply.phase === 'done' && publicLabel(reply.account)));
    login = undefined;
    return reply.phase === 'done' ? {phase:'done', account:reply.account} : {phase:'error', error:'로그인에 실패했습니다.'};
  }

  async function control(input) {
    const path = operation(input);
    const { action, role, body } = input;
    const admin = role === 'admin';
    let key;
    try { key = await adminKey(); } catch { fail(503, 'unavailable'); }
    if (!label(key)) fail(503,'unavailable');
    const request = daemonRequest(daemon.replace(/\/+$/, ''), key, input);
    switch (action) {
      case '': {
        const view = await readControl(request,admin,configPath,key);
        if (remote) {
          view.remote_login = true;
          view.browser_login = remote.browserAvailable();
        }
        return view;
      }
      case 'keys/role': {
        const directory = await request('/llmux/keys');
        if (directory.account_management !== true) fail(422,'unsupported');
        const current = liveKeys(directory,true).find(k => k.id === body.id);
        fresh(current && current.role === body.expected_role && body.role !== current.role &&
          (!current.suspended || body.role === 'default'));
        const reply = await request(path,body);
        verify(reply.ok === true && reply.id === body.id && reply.role === body.role);
        return {ok:true, id:reply.id, role:reply.role};
      }
      case 'login/code':
      case 'login/complete':
      case 'login/start':
      case 'login/status':
      case 'login/cancel': {
        if (!remote) {
          if (body.flow || body.wait) fail(503, 'login_unavailable');
          return loginAction(request,input,path);
        }
        // Check daemon capability before the last SSO grant check. A
        // pre-upgrade daemon would ignore the browser registration guard.
        return remote({...input,authorizeLogin:async () => {
          if ((await request('/llmux/keys')).guarded_writes !== true) fail(503,'upgrade_required');
          return input.authorizeLogin();
        }},key);
      }
      case 'settings': return settingsReceipt(body,await request(path,body));
      case 'scheduler-mode': {
        const reply = await request(path,body);
        verify(reply.ok === true && reply.mode === body.mode);
        return {ok:true,mode:body.mode};
      }
      case 'codex':
      case 'grok': return providerSettings(request,action,path,body);
      case 'add-account':
      case 'pools': {
        // Both daemon endpoints upsert. Close the window between checking the
        // fresh roster and receiving a reply for duplicate web submissions.
        if (action === 'add-account') check(!body.name.includes(body.api_key) && !containsKey(body.name, key));
        const id = action + '/' + body.name;
        if (creating.has(id)) fail(409, 'duplicate');
        creating.add(id);
        try { return await rosterChange(request, admin, action, path, body); }
        finally { creating.delete(id); }
      }
      default: return rosterChange(request,admin,action,path,body);
    }
  }
  if (remote) {
    control.returnBrowser = remote.returnBrowser;
    control.islandsLogin = remote.islandsLogin;
  }
  return control;
}
