// Contract tests use a real HTTP boundary with a disposable, synthetic daemon.
// The fixture deliberately carries private fields on both success and error paths.
import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { once } from 'node:events';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const subscription = { revision:'x'.repeat(43), name: 'sub+one@example.test', type: 'oauth', status: 'active', order: 1,
  healthy: true, paused: false, pool: 'shared', pool_label: 'global',
  seven_day: { utilization: 0.73, resets_at: 2100000000, extra: 'PRIVATE' },
  fable_weekly: null, plan: { label: 'pro', secret: 'PRIVATE' },
  limits: { seven_day_max: 0.9 }, totals: { requests: 4, raw: 'PRIVATE' },
  usage_control: { available_resets: 2, last_error: 'PRIVATE' },
  auth_history: [{ at_ms: 100, outcome: 'success', source: 'login', raw: 'PRIVATE' }],
  token: 'PRIVATE' };
const activeKey = { id: 'k-one', name: 'One', email: 'one@example.test', suspended: true, pools: null };

async function setup(t) {
  const dir = await mkdtemp(join(tmpdir(), 'llmux-control-'));
  const configPath = join(dir, 'config.json');
  const config = { proxy: { api_key: 'PRIVATE-admin', port: 9898, max_request_bytes: 65536 },
    upstream: 'https://new.example.test/api', codex: { upstream: 'https://PRIVATE@example.test' },
    raw_io: { enabled: false, max_body_bytes: 2048 }, scheduler: { seven_day_max: 0.6 },
    routing: { enabled: false, default_group: 'grok', on_empty_group: 'fallback' },
    tui_gradient: { speed: 2 }, accounts: [{ access_token: 'PRIVATE' }] };
  await writeFile(configPath, JSON.stringify(config));
  const dashboard = {
    guarded_writes:true,
    accounts: [structuredClone(subscription), { name: 'private-api', type: 'apikey', pool: 'team-a' },
      { name: 'private-or', type: 'openrouter', pool: 'team-a' }],
    pools: [{ name: 'shared', mode: null, members: [subscription.name] },
      { name: 'team-a', mode: 'round-robin', members: ['private-api', 'private-or'], secret: 'PRIVATE' },
      { name: 'team-b', mode: null, members: [] }],
    config_path: configPath, current: subscription.name, current_by_group: { claude: subscription.name },
    activity: { prompt: 'PRIVATE' }, port: 6789, upstream: 'https://api.example.test',
    select_params: { seven_day_max: 0.6, mode: 'default', raw: 'PRIVATE' },
    config_facts: { routing_enabled: false, routing_default_group: 'claude', credential: 'PRIVATE' },
    tui_effects: true, tui_theme: 'classic', quota_display: 'remaining', email_anonymous: false,
    codex: { available: true, fast: false, model: 'gpt-6.3-astra', token: 'PRIVATE' },
    grok: { available: true, model: 'grok' }
  };
  const keys = [{ ...activeKey, key_prefix: 'PRIVATE', retired_secret: { raw: 'PRIVATE' } },
    { id: 'old', name: 'PRIVATE-revoked', revoked_at_ms: 0, suspended: false }];
  const routes = {
    '/llmux/dashboard': dashboard,
    '/llmux/keys': { keys },
    '/llmux/status': { default_pools: ['team-b'], raw: 'PRIVATE' },
    '/llmux/models': { models: [{ id: 'gpt-6.3-astra', group: 'codex' }, { id: 'PRIVATE', group: 'openrouter' }] }
  };
  const calls = [];
  const server = http.createServer(async (req, res) => {
    let body = '';
    for await (const chunk of req) body += chunk;
    const call = { method: req.method, url: req.url, body: body ? JSON.parse(body) : undefined };
    calls.push(call);
    const route = routes[call.url];
    if (req.headers['x-api-key'] !== 'PRIVATE-admin') return res.writeHead(401).end();
    const response = typeof route === 'function' ? await route(call) : route;
    if (response === 'disconnect') return res.destroy();
    const [status, value, headers] = Array.isArray(response) ? response : [response ? 200 : 404, response];
    res.writeHead(status, { 'content-type': 'application/json', ...headers });
    res.end(typeof value === 'string' ? value : JSON.stringify(value));
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(async () => {
    server.closeAllConnections();
    server.close();
    await rm(dir, { recursive: true, force: true });
  });
  const { createControl } = await import('../lib/control.mjs');
  const options = { daemon: 'http://127.0.0.1:' + server.address().port, adminKey: () => 'PRIVATE-admin', configPath };
  const control = createControl(options);
  const get = (role = 'admin') => control({ method: 'GET', action: '', role, sessionId: 'one' });
  const post = (action, body, role = 'admin', sessionId = 'one') => control({ method: 'POST', action, body, role, sessionId });
  return { get, post, control, routes, dashboard, keys, calls, options, config,
    writes: () => calls.filter(c => c.method === 'POST') };
}

const manager = 'account_manager';
const account = subscription.name;
const noSecret = obj => assert.doesNotMatch(JSON.stringify(obj), /PRIVATE/);
async function refused(promise, status, code) {
  let body;
  await assert.rejects(promise, err => {
    assert.equal(err.status, status);
    assert.equal(typeof err.publicBody.error, 'string');
    if (code) assert.equal(err.publicBody.code, code);
    noSecret(err.publicBody);
    body = err.publicBody;
    return true;
  });
  return body;
}

test('control module exposes the typed operation boundary', async () => {
  const api = await import('../lib/control.mjs').catch(err => {
    if (err.code !== 'ERR_MODULE_NOT_FOUND') throw err;
  });
  assert.equal(typeof api?.createControl, 'function');
});

test('role changes cannot reveal hidden subscriptions, private history or arbitrary nested data', async t => {
  const { get, dashboard } = await setup(t);
  for (const role of [manager, 'admin', manager]) {
    const view = await get(role);
    noSecret(view);
    assert.deepEqual(view.keys, [activeKey]);
    assert.deepEqual(view.default_pools, ['team-b']);
    assert.equal(view.accounts[0].seven_day.utilization, 0.73);
    if (role === manager) {
      assert.deepEqual(Object.keys(view).sort(), ['accounts', 'default_pools', 'keys', 'pools']);
      assert.deepEqual(view.accounts.map(a => a.name), [account]);
      assert.doesNotMatch(JSON.stringify(view), /private-api|private-or|auth_history|usage_control|limits|totals|plan|token/);
      assert.deepEqual(view.pools[1].members, []);
    } else {
      assert.equal(view.accounts.length, 3);
      assert.equal(view.accounts[0].auth_history[0].at_ms, 100);
      assert.equal(view.accounts[0].limits.seven_day_max, 0.9);
      assert.equal(view.accounts[0].usage_control.available_resets, 2);
      assert.equal(view.port, 6789);
      assert.equal(view.saved_settings.proxy_port, 9898);
      assert.equal(view.saved_settings.routing_default_group, 'grok');
      assert.equal(view.saved_settings.tui_gradient_speed, 2);
      assert.equal(view.saved_settings.raw_io_enabled, false);
      assert.equal(view.saved_settings.codex_upstream, undefined);
      assert.equal(view.config_facts.routing_enabled, false);
      assert.equal(view.tui_effects, true);
      assert.equal(view.tui_theme, 'classic');
      assert.ok(view.codex_models.includes('gpt-6.3-astra'));
    }
  }
  dashboard.config_path += '.other';
  assert.equal((await get()).saved_settings, undefined);
});

test('role, method and operation are checked before any daemon activity', async t => {
  const { get, post, control, calls } = await setup(t);
  for (const role of ['member', 'unknown', null]) {
    await refused(get(role), 403);
    await refused(post('pause-account', { account, paused: true }, role), 403);
  }
  for (const action of ['settings', 'scheduler-mode', 'grok', 'codex', 'switch', 'add-account', 'account-limits',
    'refresh-usage', 'reset-credits', 'reset-credits/consume', 'pools', 'pools/mode', 'pools/remove', 'pools/default']) {
    await refused(post(action, {}, manager), 403);
  }
  for (const action of ['shutdown', 'inject-account', 'keys/new', 'keys/rotate', 'keys/remove', 'reset-usage',
    'login/../shutdown', 'settings?', 'constructor', '__proto__']) {
    await refused(post(action, {}), 404);
  }
  await refused(control({ method: 'GET', role: 'admin', action: 'pause-account' }), 405);
  await refused(control({ method: 'HEAD', role: 'admin', action: '' }), 405);
  assert.equal(calls.length, 0);
});

test('fresh roster and strict bodies protect stable account IDs across removal, type changes and collisions', async t => {
  const { post, dashboard, routes, writes } = await setup(t);
  routes['/llmux/pause-account'] = ({body}) => ({ ok: true, ...body, extra: 'PRIVATE' });
  for (const paused of [true, false]) {
    assert.deepEqual(await post('pause-account', {account, paused}, manager), {ok:true, account, paused});
  }
  for (const body of [{account}, {account, paused:1}, {account, paused:true, key:1}, null, [],
    {account:' ' + account, paused:true}, JSON.parse('{"account":"x","paused":true,"__proto__":{}}')]) {
    await refused(post('pause-account', body, manager), 400);
  }
  await refused(post('remove-account', {name:account, confirm:false}, manager), 400);
  for (const name of ['private-api', 'private-or']) {
    await refused(post('remove-account', {name, confirm:true}, manager), 403);
  }
  await refused(post('add-account', {api_key:'PRIVATE'}), 400);
  await refused(post('add-account', {name:account, api_key:'PRIVATE'}), 409);
  dashboard.accounts[0].type = 'apikey';
  await refused(post('pause-account', {account, paused:true}, manager), 403);
  dashboard.accounts.shift();
  await refused(post('pause-account', {account, paused:true}, manager), 409);
  assert.equal(writes().length, 2);
});

test('account writes check acknowledgment identity, both replacement limits and one-time API key privacy', async t => {
  const { post, routes, writes } = await setup(t);
  routes['/llmux/add-account'] = {ok:true,name:'new',type:'apikey',added:true,api_key_masked:'PRIVATE'};
  noSecret(await post('add-account',{name:'new',api_key:'PRIVATE'}));
  routes['/llmux/add-account'].added = false;
  await refused(post('add-account',{name:'new',api_key:'PRIVATE'}), 409);
  routes['/llmux/account-limits'] = {ok:true,account};
  await refused(post('account-limits',{account,seven_day_max:0.1}), 400);
  const limits = {account,seven_day_max:0.01,fable_weekly_max:null};
  await post('account-limits',limits);
  assert.deepEqual(writes().at(-1).body, limits);
  routes['/llmux/switch'] = {ok:true,current:account,refresh_warning:'PRIVATE'};
  const change = await post('switch',{account});
  assert.ok(change.refresh_warning);
  noSecret(change);
  routes['/llmux/remove-account'] = {ok:true,name:account,removed:true};
  assert.equal((await post('remove-account',{name:account,confirm:true},manager)).removed,true);
  routes['/llmux/pause-account'] = {ok:true,account,paused:true};
  await refused(post('pause-account',{account,paused:false}), 502);
  routes['/llmux/remove-account'].name = 'another';
  await refused(post('remove-account',{name:account,confirm:true}), 502);
});

test('daemon outages, malformed success and redirects cannot masquerade as an empty list or completed operation', async t => {
  const { get, post, routes, calls, options } = await setup(t);
  const { createControl } = await import('../lib/control.mjs');
  const unavailable = createControl({ ...options, adminKey: () => null });
  await refused(unavailable({ method:'GET',action:'',role:'admin' }), 503);
  assert.equal(calls.length,0);
  routes['/llmux/dashboard'] = {};
  await refused(get(), 502);
  for (const bad of [{}, {ok:false, mode:'default'}, {ok:true, mode:'round-robin'}, [200,'PRIVATE'],
    [307, {}, {location: '/must-not-follow'}]]) {
    routes['/llmux/scheduler-mode'] = bad;
    await refused(post('scheduler-mode',{mode:'default'}), 502);
  }
  assert.equal(calls.some(c => c.url === '/must-not-follow'), false);
  routes['/llmux/settings'] = [500,{error:{type:'PRIVATE',message:'PRIVATE'}}];
  await refused(post('settings',{tui_effects:false}), 500);
});

test('all eighteen editable fields require the matching live or restart receipt', async t => {
  const { post, routes, writes } = await setup(t);
  const live = { email_anonymous: true, tui_effects: true, tui_theme: 'new', show_fable_weekly: false,
    quota_display:'remaining', routing_enabled: true, raw_io_enabled: false,
    seven_day_max:0, fable_weekly_max:1, usage_max_age_secs:5 };
  const restart = { raw_io_max_body_bytes:1024, routing_default_group:'gemini', routing_on_empty_group:'fallback',
    tui_gradient_speed:0.01, upstream:'https://api.example.test', codex_upstream:'http://localhost:8080/codex',
    proxy_port:65535, proxy_max_request_bytes:1073741824 };
  const body = { ...live, ...restart };
  const receipt = { ok:true, restart_required:Object.keys(restart).reverse(), applied:Object.keys(live), email_anonymous:true };
  routes['/llmux/settings'] = { ...receipt, unknown:'PRIVATE' };
  assert.deepEqual(await post('settings',body), receipt);
  assert.deepEqual(writes()[0].body,body);
  for (const changes of [{applied:[]}, {restart_required:[]}, {email_anonymous:false},
    {applied:receipt.restart_required, restart_required:receipt.applied},
    {applied:[...receipt.applied,'PRIVATE']}]) {
    routes['/llmux/settings'] = {...receipt,...changes};
    await refused(post('settings',body), 502);
  }
  routes['/llmux/settings'] = {ok:true,applied:['raw_io_enabled'],restart_required:[]};
  await post('settings',{raw_io_enabled:true});
  assert.deepEqual(writes().at(-1).body,{raw_io_enabled:true});
});

test('rejects inert fields, coercion, secret URLs and out-of-range values before a write', async t => {
  const { post, writes } = await setup(t);
  for (const body of [{}, {quota_display:null}, {tui_theme:'dark'}, {tui_theme:null}, {raw_io_retention_days:7}, {proxy_port:0}, {proxy_port:65536},
    {proxy_port:'80'}, {proxy_port:88.4}, {raw_io_enabled:1}, {usage_max_age_secs:4}, {usage_max_age_secs:3601},
    {seven_day_max:1.01}, {fable_weekly_max:-0.01}, {raw_io_max_body_bytes:1023}, {proxy_max_request_bytes:65535},
    {tui_gradient_speed:10.1}, {routing_on_empty_group:'fail'}, {routing_default_group:'test'},
    {upstream:'data:text/plain,x'}, {upstream:'https://user:PRIVATE@example.test'}, {codex_upstream:'https://a.test?key=PRIVATE'},
    {tui_effects:false, api_key:'PRIVATE'}, JSON.parse('{"constructor":"value"}')]) {
    await refused(post('settings',body),400);
  }
  assert.equal(writes().length,0);
});

test('scheduler, Codex and Grok pin, effort bypass and availability match TUI actions', async t => {
  const { post, routes, dashboard, writes } = await setup(t);
  routes['/llmux/scheduler-mode'] = {ok:true,mode:'round-robin', secret:'PRIVATE'};
  assert.deepEqual(await post('scheduler-mode',{mode:'round-robin'}),{ok:true,mode:'round-robin'});
  routes['/llmux/codex'] = {ok:true,fast:false,reasoning_effort:'persistent',default_model:'gpt-6.3-astra', secret:'PRIVATE'};
  const update = {fast:false,reasoning_effort:'persistent',default_model:'gpt-6.3-astra'};
  assert.deepEqual(await post('codex', update), {ok:true,...update});
  routes['/llmux/grok'] = {ok:true,reasoning_effort:null,default_model:'grok',persisted:true};
  for (const reasoning_effort of ['', 'unset']) {
    assert.equal((await post('grok',{reasoning_effort})).reasoning_effort,null);
  }
  const before = writes().length;
  for (const [action,body] of [['grok',{reasoning_effort:'max'}],['grok',{default_model:'grok'}],
    ['codex',{default_model:'banana'}],['codex',{reasoning_effort:null}],['codex',{}],
    ['codex',{fast:0}],['scheduler-mode',{mode:'round_robin'}]]) await refused(post(action,body),400);
  dashboard.codex.available = false;
  await refused(post('codex',{fast:true}),409);
  assert.equal(writes().length,before);
  await refused(post('grok',{reasoning_effort:'high'}),502);
  routes['/llmux/grok'].persisted = false;
  await refused(post('grok',{reasoning_effort:''}),502);
});

test('assignment validates current key, subscription, named pool and loan, preserving null versus empty order', async t => {
  const { post, routes, dashboard, writes } = await setup(t);
  const pool = 'key:k-one';
  const until = Math.floor(Date.now()/1000) + 4000;
  dashboard.accounts[0].seven_day.resets_at = until + 3600;
  routes['/llmux/pools/assign'] = ({body}) => ({ok:true, entry:{ ...body, raw:'PRIVATE',
    ...(body.until === 'reset' ? {until_source:'reset',until} : {}) }});
  for (const body of [{account,pool},{account,pool:'team-b',until},{account,pool:'shared'}]) {
    assert.deepEqual(await post('pools/assign',body,manager), {ok:true,entry:body});
  }
  assert.equal((await post('pools/assign',{account,pool,until:'reset'},manager)).entry.until, until);
  routes['/llmux/keys/pools'] = ({body}) => ({ok:true,entry:body});
  for (const pools of [[],null,['team-b','team-a']]) {
    const body = {id:'k-one',pools};
    assert.deepEqual((await post('keys/pools',body,manager)).entry,body);
    assert.deepEqual(writes().at(-1).body,body);
  }
  const before = writes().length;
  for (const body of [{id:'k-one'}, {id:'k-one',pools:['shared']}, {id:'k-one',pools:[pool]},
    {id:'k-one',pools:['team-a','team-a']}]) await refused(post('keys/pools',body,manager),400);
  await refused(post('keys/pools',{id:'old',pools:[]},manager),409);
  await refused(post('pools/assign',{account,pool:'key:old'},manager),409);
  await refused(post('pools/assign',{account,pool:'removed'},manager),409);
  await refused(post('pools/assign',{account:'private-or',pool},manager),403);
  for (const body of [{account,pool,until:1},{account,pool,until:Date.now()},
    {account,pool:'shared',until:'reset'}]) await refused(post('pools/assign',body,manager),400);
  assert.equal(writes().length,before);
  routes['/llmux/keys/pools'] = {ok:true,entry:{id:'k-one', pools:[]}};
  await refused(post('keys/pools',{id:'k-one',pools:null},manager),502);
  routes['/llmux/pools/assign'] = {ok:true,entry:{account,pool}};
  await refused(post('pools/assign',{account,pool,until:'reset'},manager),502);
});

test('pool administration checks collisions, reserved names and confirmation', async t => {
  const { post, routes, writes } = await setup(t);
  for (const name of ['global','shared','key:k-one','A','two--words','x'.repeat(33)]) {
    await refused(post('pools',{name}),400);
  }
  await refused(post('pools',{name:'team-a'}),409);
  await refused(post('pools/remove',{name:'team-a'}),400);
  await refused(post('pools/mode',{pool:'shared',mode:'default'}),400);
  assert.equal(writes().length,0);
  routes['/llmux/pools'] = {ok:true,entry:{name:'new-pool',mode:null,created:true}};
  await post('pools',{name:'new-pool'});
  assert.deepEqual(writes().at(-1).body,{name:'new-pool',create_only:true});
  await refused(post('pools',{name:'new-pool',create_only:false}),400);
  routes['/llmux/pools'] = [409,{error:{type:'duplicate',message:'PRIVATE'}}];
  await refused(post('pools',{name:'new-pool',mode:'default'}),409,'duplicate');
  assert.deepEqual(writes().at(-1).body,{name:'new-pool',mode:'default',create_only:true});
  routes['/llmux/pools/mode'] = {ok:true,entry:{pool:'key:k-one',mode:null}};
  await post('pools/mode',{pool:'key:k-one',mode:null});
  routes['/llmux/pools/default'] = {ok:true,entry:{default_pools:['team-a']}};
  await post('pools/default',{pools:['team-a']});
  routes['/llmux/pools/remove'] = {ok:true,entry:{name:'team-b',removed:true}};
  await post('pools/remove',{name:'team-b',confirm:true});
  assert.deepEqual(writes().at(-1).body,{name:'team-b'});
});

test('refresh returns per-account outcomes and credits queries remain fixed encoded GETs', async t => {
  const { post, routes, calls } = await setup(t);
  routes['/llmux/refresh-usage'] = {ok:false,results:[{account,ok:false,error:'PRIVATE',provider:'claude'}]};
  const response = await post('refresh-usage',{});
  assert.equal(response.ok,false);
  assert.ok(response.results[0].error);
  noSecret(response);
  routes['/llmux/refresh-usage'].results[0].account = 'wrong';
  await refused(post('refresh-usage',{account}),502);
  await refused(post('reset-credits',{account:'private-api'}),422);
  const url = '/llmux/reset-credits?account=sub%2Bone%40example.test';
  routes[url] = {account,provider:'claude',credits:[{id:'c',reset_type:'claude_rate_limits',status:'available',raw:'PRIVATE'}],
    redeemable:true, eligibility:{eligible:true, raw:'PRIVATE'},applicability_warning:'PRIVATE', pending_request_id:'pending'};
  const credits = await post('reset-credits',{account});
  assert.equal(credits.credits[0].id,'c');
  assert.equal(credits.available_count,undefined);
  assert.equal(credits.pending_request_id,'pending');
  noSecret(credits);
  assert.equal(calls.at(-1).method,'GET');
});

test('credit consumption reports ambiguity with the original request ID, never retries or sends a second ID', async t => {
  const { post, routes, writes } = await setup(t);
  const body = {account,confirm:true,redeem_request_id:'request-1'};
  const path = '/llmux/reset-credits/consume';
  await refused(post('reset-credits/consume',{...body,confirm:false}),400);
  assert.equal(writes().length,0);
  for (const error of ['disconnect', [200,'PRIVATE'], {}, {outcome:'reset',request_id:'wrong',windows_reset:1},
    [502, {error:{type:'uncertain',message:'PRIVATE'},request_id:'request-1'}]]) {
    const before = writes().length;
    routes[path] = error;
    const result = await refused(post('reset-credits/consume',body),502,'uncertain');
    assert.equal(result.request_id,'request-1');
    assert.equal(writes().length,before+1);
    assert.deepEqual(writes().at(-1).body,body);
  }
  routes[path] = [409,{error:{type:'pending_redemption',message:'PRIVATE'},pending_request_id:'prior',pending_credit_id:'credit-1'}];
  const pending = await refused(post('reset-credits/consume',body),409,'pending_redemption');
  assert.equal(pending.pending_request_id,'prior');
  assert.equal(pending.pending_credit_id,'credit-1');
  for (const outcome of ['reset','already_redeemed','nothing_to_reset','no_credit','cooldown']) {
    routes[path] = {outcome,request_id:'request-1',windows_reset:1, credit_id:'credit-1',refresh_warning:'PRIVATE',
      usage_control:{pending_request_id:'request-1', pending_credit_id:'credit-1', raw:'PRIVATE'}};
    const result = await post('reset-credits/consume',body);
    assert.equal(result.outcome,outcome);
    assert.equal(result.usage_control.pending_request_id,'request-1');
    noSecret(result);
  }
});

test('daemon login is session-bound, denies API-key providers to managers and sanitizes verification links', async t => {
  const { post, routes, calls } = await setup(t);
  const state = '01TESTSTATE';
  const status = '/llmux/login/status?state=' + state;
  const start = ({body}) => ({ok:true,provider:body.provider,state,token:'PRIVATE'});
  routes['/llmux/login/start'] = start;
  await refused(post('login/start',{provider:'openrouter'},manager),403);
  await refused(post('login/start',{provider:'anthropic'},manager),400);
  await refused(post('login/start',{provider:'claude'},manager,''),403);
  assert.equal(calls.length,0);
  await refused(post('login/start',{provider:'grok'},manager),503,'login_unavailable');
  assert.equal(calls.length,0);
  const started = await post('login/start',{provider:'grok'},'admin');
  assert.deepEqual(started,{ok:true,provider:'grok',state});
  await refused(post('login/status',{state},'admin','two'),403);
  await refused(post('login/cancel',{state:'other'},'admin'),403);
  assert.equal(calls.length,1);
  for (const verification_uri of ['javascript:alert(1)','https://x.ai.example.test/','https://PRIVATE@auth.x.ai/device']) {
    routes[status] = {phase:'pending',verification_uri,user_code:'ABCD-EFGH'};
    await refused(post('login/status',{state},'admin'),502);
  }
  routes[status] = {phase:'pending',verification_uri:'https://x.ai/device?code=ABCD-EFGH',user_code:'ABCD-EFGH'};
  assert.deepEqual(await post('login/status',{state},'admin'),routes[status]);
  assert.equal(calls.at(-1).method,'GET');
  routes[status] = {phase:'done',account,token:'PRIVATE'};
  assert.deepEqual(await post('login/status',{state},'admin'),{phase:'done',account});
  await refused(post('login/status',{state},'admin'),403);
  routes['/llmux/login/cancel'] = {ok:true,cancelled:true};
  for (const provider of ['claude','codex','gemini','openrouter']) {
    const role = 'admin';
    await post('login/start',{provider},role);
    if (provider === 'openrouter') await refused(post('login/status',{state},manager),503);
    assert.equal((await post('login/cancel',{state},role)).cancelled,true);
    await refused(post('login/cancel',{state},role),403);
  }
  await post('login/start',{provider:'claude'},'admin');
  routes[status] = {phase:'error',error:'PRIVATE'};
  const rejected = await post('login/status',{state},'admin');
  assert.equal(rejected.phase,'error');
  noSecret(rejected);
});

test('concurrent same-name creation cannot let a second upsert overwrite the first', async t => {
  const { post, routes, writes } = await setup(t);
  for (const [action, first, second, reply] of [
    ['add-account', {name:'new',api_key:'first'}, {name:'new',api_key:'second'},
      {ok:true,name:'new',type:'apikey',added:true}],
    ['pools', {name:'new'}, {name:'new',mode:'default'},
      {ok:true,entry:{name:'new',mode:null,created:true}}]
  ]) {
    const before = writes().length;
    routes['/llmux/' + action] = reply;
    const results = await Promise.allSettled([post(action, first),post(action, second)]);
    assert.equal(writes().length,before+1);
    assert.equal(results[0].status,'fulfilled');
    assert.equal(results[1].reason.status,409);
  }
});

test('credential-like input and credential echoes in allowed output fields stay private', async t => {
  const { get, post, routes, dashboard, writes } = await setup(t);
  const api_key = 'sk-ant-PRIVATE';
  await refused(post('add-account',{name:api_key,api_key}),400);
  await refused(post('add-account',{name:'PRIVATE-admin',api_key}),400);
  assert.equal(writes().length,0);
  dashboard.accounts[0].auth_history[0].reason = 'error, token = PRIVATE-admin';
  dashboard.upstream = 'https://api.example.test/PRIVATE-admin';
  dashboard.accounts[0].usage_control.credits = [{title:'Bearer PRIVATE'}];
  noSecret(await get());
  routes['/llmux/login/start'] = {ok:true,state:'S1',provider:'claude'};
  routes['/llmux/login/status?state=S1'] = {phase:'done',account:'PRIVATE-admin'};
  await post('login/start',{provider:'claude'},'admin');
  await refused(post('login/status',{state:'S1'},'admin'),502);
});

test('expired login clears ownership and a cancelled-false race still allows the owner to read the result', async t => {
  const { post, routes } = await setup(t);
  routes['/llmux/login/start'] = {ok:true,state:'S1',provider:'claude'};
  routes['/llmux/login/status?state=S1'] = [404,{error:'PRIVATE'}];
  await post('login/start',{provider:'claude'},'admin');
  await refused(post('login/status',{state:'S1'},'admin'),404,'login_expired');
  await refused(post('login/status',{state:'S1'},'admin'),403);
  routes['/llmux/login/cancel'] = {ok:true,cancelled:false};
  routes['/llmux/login/status?state=S1'] = {phase:'done',account};
  await post('login/start',{provider:'claude'},'admin');
  assert.equal((await post('login/cancel',{state:'S1'},'admin')).cancelled,false);
  assert.equal((await post('login/status',{state:'S1'},'admin')).account,account);
});

test('API key creation accepts only the requested name or its own random fallback', async t => {
  const {post, routes, dashboard, writes} = await setup(t);
  const create = name => post('add-account',{name,api_key:'PRIVATE-key'});
  const reply = name => ({ok:true,type:'apikey',name,added:true,api_key_masked:'PRIVATE'});
  routes['/llmux/add-account'] = ({body}) => reply(body.name);
  const stored = await create('studio');
  assert.match(stored.name,/^studio~[A-Za-z0-9_-]{22}$/);
  noSecret(stored);
  assert.equal(writes().at(-1).body.web_login_name,'studio');
  assert.equal(writes().at(-1).body.name,stored.name);
  assert.equal(writes().at(-1).body.create_only,true);
  const again = await create('studio');
  assert.notEqual(again.name,stored.name);
  assert.equal((await create('a'.repeat(489))).name.length,512);
  const count = writes().length;
  await refused(create('a'.repeat(490)),400);
  await refused(create(stored.name),400);
  await refused(post('add-account',{name:'studio',api_key:'PRIVATE-key',web_login_name:'other'}),400);
  dashboard.accounts.push({name:stored.name,type:'apikey'});
  await refused(create('studio'),409,'duplicate');
  assert.equal(writes().length,count);
  routes['/llmux/add-account'] = reply('team~abcdefghijklmnopqrstuv');
  await refused(create('team'),502,'invalid_response');
  routes['/llmux/add-account'] = ({body}) => reply(body.web_login_name);
  assert.deepEqual(await create('team'),{ok:true,name:'team',type:'apikey',added:true});
});

test('manager type is rechecked after authorization and sent only by the server',async t=>{
  const {control,post,dashboard,routes,writes,calls}=await setup(t);
  for (const [action,body,receipt] of [
    ['pause-account',{account,paused:true},{ok:true,account,paused:true}],
    ['remove-account',{name:account,confirm:true},{ok:true,name:account,removed:true}],
    ['pools/assign',{account,pool:'team-b'},{ok:true,entry:{account,pool:'team-b'}}]
  ]) {
    const path='/llmux/'+action;
    routes[path]=receipt;
    await refused(post(action,{...body,expected_type:'oauth'},manager),400);
    const before=writes().length;
    for (const type of ['apikey','codex']) {
      dashboard.accounts[0].type='oauth';
      await refused(control({method:'POST',action,body,role:manager,sessionId:'one',authorizeWrite:async()=>{
        dashboard.accounts[0].type=type;
        return true;
      }}),409,'stale');
      assert.equal(writes().length,before);
    }
    dashboard.accounts[0].type='oauth';
    await post(action,body,manager);
    assert.deepEqual(calls.slice(-2).map(r=>r.url),['/llmux/dashboard',path]);
    assert.deepEqual(writes().at(-1).body,{...body,expected_type:'oauth',expected_revision:subscription.revision});
    await post(action,body);
    assert.deepEqual(writes().at(-1).body,{...body,expected_type:'oauth',expected_revision:subscription.revision});
    routes[path]=[409,{error:{type:'stale',message:'PRIVATE'}}];
    await refused(post(action,body,manager),409,'stale');
  }
});

test('admin changes only the selected default key, with no secret or web grant transfer', async t => {
  const {get,post,routes,keys,writes}=await setup(t);
  const payload={id:'k-one',role:'account_manager',expected_role:'default'};
  keys[0].kind='default'; keys[0].suspended=false;
  keys.push({...keys[0], id:'k-two', name:'Two', kind:'admin'});
  routes['/llmux/keys'].account_management=true;
  routes['/llmux/keys/role']=call=>{
    assert.deepEqual(call.body,payload);
    keys[0].kind='account_manager';
    return {ok:true,id:'k-one',role:'account_manager',secret:'PRIVATE'};
  };
  const list=await get();
  assert.equal(list.account_management,true);
  assert.equal(list.keys[0].role,'default');
  assert.equal(list.keys[1].role,'admin');
  noSecret(list);
  for (const r of ['member','account_manager']) await refused(post('keys/role',payload,r),403);
  await refused(post('keys/role',{...payload,role:'admin'}),400);
  await refused(post('keys/role',{...payload,id:'k-two'}),409);
  await refused(post('keys/role',{...payload,id:'old'}),409);
  keys[0].suspended=true;
  await refused(post('keys/role',payload),409);
  keys[0].suspended=false;
  assert.equal(writes().length,0);
  assert.deepEqual(await post('keys/role',payload),{ok:true,id:'k-one',role:'account_manager'});
  await refused(post('keys/role',payload),409);
  assert.equal(writes().length,1);
  assert.equal((await get()).keys[0].role,'account_manager');
  const limited=await get('account_manager');
  assert.equal(limited.keys[0].role,undefined);
  assert.equal(limited.account_management,undefined);
  assert.equal(keys[1].kind,undefined);
  assert.equal(keys[2].kind,'admin');
});

test('old daemon never receives a key role write and an unexpected acknowledgment fails closed', async t=>{
  const {keys,post,routes,writes}=await setup(t);
  keys[0].kind='default'; keys[0].suspended=false;
  const payload={id:'k-one',role:'account_manager',expected_role:'default'};
  await refused(post('keys/role',payload),422);
  assert.equal(writes().length,0);
  routes['/llmux/keys'].account_management=true;
  routes['/llmux/keys/role']={ok:true,id:'wrong',role:'account_manager'};
  await refused(post('keys/role',payload),502);
});

test('legacy servers cannot upsert a pool or mutate a replacement account through WebUI', async t => {
  const {get,post,dashboard,writes,control}=await setup(t);
  delete dashboard.guarded_writes;
  assert.equal((await get(manager)).upgrade_required,true);
  for (const [action,body] of [['pause-account',{account,paused:true}],['remove-account',{name:account,confirm:true}],
    ['pools/assign',{account,pool:'team-b'}]]) await refused(post(action,body,manager),503,'upgrade_required');
  await refused(post('pools',{name:'other'}),503,'upgrade_required');
  dashboard.guarded_writes=true;
  const body={account,paused:true,expected_revision:'r'.repeat(43)};
  await refused(post('pause-account',body,manager),409,'stale');
  await refused(control({method:'POST',action:'pause-account',role:manager,sessionId:'one',
    body:{...body,expected_revision:subscription.revision},
    authorizeWrite:async()=>{dashboard.accounts[0].revision=body.expected_revision;return true;}}),409,'stale');
  assert.equal(writes().length,0);
});

test('a malformed legacy name is hidden without disabling other accounts', async t=>{
  const {get,dashboard}=await setup(t);
  dashboard.accounts.push({type:'oauth',name:'Bearer PRIVATE'});
  const view=await get();
  assert.equal(view.hidden_accounts,1);
  assert.equal(view.accounts.length,3);
  noSecret(view);
  assert.equal((await get(manager)).accounts.length,1);
});
