// node --test webui/test/settings.test.mjs
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { operation, settings } from '../lib/control-schema.mjs';

// The server and tests run without package.json. Load the browser ESM on Node 20 too.
const url = new URL('../public/settings-model.js', import.meta.url);
const model = await import('data:text/javascript;base64,' + readFileSync(url).toString('base64'));
const { rows, edit, saveSettings, grantChange, saveGrant } = model;
const doc = {
  select_params: { mode: 'default', seven_day_max: 0.99, fable_weekly_max: 0.98, usage_max_age_secs: 600 },
  config_facts: { raw_io_enabled: true, raw_io_max_body_bytes: 1048576, routing_enabled: true,
    routing_default_group: 'claude', routing_on_empty_group: 'error', codex_upstream: 'https://one.example.com/v1',
    gradient_speed: 1, proxy_max_request_bytes: 16777216 },
  upstream: 'https://two.example.com', port: 3456, email_anonymous: false, quota_display: 'remaining',
  tui_effects: true, tui_theme: 'new', show_fable_weekly: true, codex_models: ['gpt-a', 'gpt-b'],
  codex: { available: true, fast: true, model: 'gpt-a', effort: 'high' }, grok: { available: true },
  saved_settings: { proxy_port: 3457, routing_default_group: 'claude' }
};
const fields = rows(doc);
const field = id => fields.find(f => f.id === id);
const change = (id, raw) => edit(field(id), raw);
const table = readFileSync(new URL('../../src/settings.rs', import.meta.url), 'utf8');
// Key in the config file -> when a change applies, from the daemon's own table.
const daemon = new Map([...table.matchAll(/^    (now|restart)\(\s*"([\w.]+)"/gm)].map(([, when, key]) => [key, when === 'now' ? 'Live' : 'Restart']));
const keyOf = f => ({ settings: settings[f.name]?.[0], codex: 'codex.' + f.name, grok: 'grok.' + f.name, 'scheduler-mode': 'scheduler.mode' })[f.action];

test('every web control changes a setting the daemon has, with the same apply time', () => {
  assert.ok(daemon.size > 50, 'the table was read');
  assert.equal(fields.length, 24);
  for (const f of fields.filter(f => f.timing !== 'Session')) {
    assert.ok(daemon.has(keyOf(f)), f.id + ' has no setting ' + keyOf(f));
    assert.equal(f.timing, daemon.get(keyOf(f)), f.id);
  }
  assert.deepEqual(fields.filter(f => f.action === 'settings').map(f => f.name).sort(), Object.keys(settings).sort());
  for (const f of fields) {
    assert.ok(!f.locked, f.id);
    assert.equal(edit(f, f.input), null, f.id + ' initial value must be clean');
    if (f.action === 'settings') assert.equal(f.timing === 'Restart', !!settings[f.name][2], f.id);
  }
});

test('saved values survive reload separately from runtime and unavailable readback', () => {
  const port = field('ProxyPort');
  assert.equal(port.active, 3456);
  assert.equal(port.saved, 3457);
  assert.equal(port.pending, true);
  assert.equal(edit(port, '3457'), null);
  assert.equal(edit(port, '3456').value, 3456, 'revert a pending port to the live value');
  assert.equal(field('RoutingDefaultGroup').pending, false);
  assert.equal(field('GradientSpeed').saved, undefined);
  assert.equal(field('GradientSpeed').pending, false);
  assert.equal(rows({ ...doc, port: 3457 }).find(f => f.id === 'ProxyPort').pending, false);
});

test('missing provider, custom model, bypass and all TUI efforts have distinct states', () => {
  const hidden = rows({ ...doc, codex: { available: false }, grok: { available: false } });
  assert.deepEqual(hidden.filter(f => f.locked).map(f => f.id).sort(),
    ['CodexEffort', 'CodexFast', 'CodexModel', 'GrokEffort']);
  const custom = rows({ ...doc, codex: { ...doc.codex, model: 'custom' } }).find(f => f.id === 'CodexModel');
  assert.equal(custom.input, 'custom');
  assert.equal(edit(custom, 'custom'), null);
  assert.ok(edit(custom, 'other').error);
  for (const name of ['Codex', 'Grok']) {
    const efforts = table.split('const ' + name.toUpperCase() + '_EFFORT:')[1].split(']);')[0];
    const values = ['', ...[...efforts.matchAll(/\("([^"]*)"/g)].map(m => m[1])];
    assert.deepEqual(field(name + 'Effort').options.map(o => o.value), values);
  }
  assert.equal(change('CodexEffort', '').value, '');
  assert.equal(field('GrokEffort').input, '');
  assert.equal(change('GrokEffort', 'none').value, 'none');
});

test('the terminal theme offers the two names, and an older daemon leaves it locked', () => {
  const theme = field('TuiTheme');
  assert.equal(theme.label, '터미널 색상 테마');
  assert.deepEqual(theme.options, [{ value:'new', label:'새 테마' }, { value:'classic', label:'기존' }]);
  assert.equal(change('TuiTheme', 'classic').value, 'classic');
  assert.ok(change('TuiTheme', 'dark').error);
  assert.deepEqual(['new','classic','New','',null].map(settings.tui_theme[1]), [true, true, false, false, false]);
  const { tui_theme, ...older } = doc;
  const locked = rows(older).find(f => f.id === 'TuiTheme');
  assert.ok(locked.locked);
  assert.equal(edit(locked, 'classic'), null);
});

test('percentages, bytes, ports and upstream addresses validate before confirmation', () => {
  assert.equal(change('Ceiling7d', '1').value, 0.01);
  assert.equal(change('CeilingFbl', '98.5').value, 0.985);
  assert.match(change('Ceiling7d', '0').warning, /0%/);
  assert.match(change('RawIoEnabled', false).warning, /기록/);
  assert.match(change('RoutingEnabled', false).warning, /요청/);
  assert.match(change('Upstream', 'https://new.example.com').warning, /인증/);
  for (const [id, raw] of [['Ceiling7d',''], ['CeilingFbl',-1], ['Ceiling7d',100.1], ['UsageMaxAge',4],
    ['UsageMaxAge',7.5], ['GradientSpeed',0], ['GradientSpeed',10.1], ['ProxyPort',65536],
    ['ProxyMaxBody',65535], ['RawIoMaxBody',1023], ['RawIoMaxBody',1073741825], ['RoutingDefaultGroup','bad'],
    ['Upstream','http://name:secret@example.com'], ['CodexUpstream','https://host/?secret'], ['Upstream','file:///etc']]) {
    assert.ok(change(id, raw).error, id);
  }
});

test('only changes go to the matching action, one receipt and a fresh read per write', async () => {
  const writes = [], reads = [], storage = new Map([['llmux-quota-display','used']]);
  const ctx = {
    async post(path, body) {
      const action = path.split('/').at(-1);
      operation({ role: 'admin', action, method: 'POST', body });
      writes.push([path, body]);
      if (action === 'settings') return { ok: true, applied: ['quota_display','seven_day_max'], restart_required: ['proxy_port'] };
      if (action === 'scheduler-mode') return { ok: true, mode: body.mode };
      return { ok: true, default_model: 'gpt-b', reasoning_effort: action === 'grok' ? 'none' : null, fast: false, persisted: true };
    },
    async get(path) {
      reads.push(path);
      return { ...doc, select_params: { ...doc.select_params, seven_day_max: 0.01, mode: 'round-robin' },
        quota_display: 'used', saved_settings: { proxy_port: 4567 }, codex: { available: true, model: 'gpt-b', fast: false },
        grok: { available: true, effort: 'none' } };
    }
  };
  const result = await saveSettings(ctx, [
    change('Ceiling7d', '1'), change('QuotaFill', 'used'), change('ProxyPort', '4567'),
    change('SchedMode', 'round-robin'), change('CodexFast', false), change('CodexModel', 'gpt-b'),
    change('CodexEffort', ''), change('GrokEffort', 'none'), change('ResetDisplay', 'utc')
  ], { setItem: (k,v) => storage.set(k,v), removeItem: k => storage.delete(k) });
  assert.deepEqual(writes, [
    ['/api/control/settings', { seven_day_max: 0.01, quota_display: 'used', proxy_port: 4567 }],
    ['/api/control/scheduler-mode', { mode: 'round-robin' }],
    ['/api/control/codex', { fast: false, default_model: 'gpt-b', reasoning_effort: '' }],
    ['/api/control/grok', { reasoning_effort: 'none' }]
  ]);
  assert.deepEqual(reads, Array(4).fill('/api/control'));
  assert.deepEqual([...storage], [['llmux-reset-format', 'utc']]);
  assert.equal(result.saved.length, 9);
  assert.equal(result.failed.length, 0);
  assert.equal(result.doc.port, 3456);
});

test('an empty, wrong or stale acknowledgment never reports success', async () => {
  for (const [action, raw, reply] of [
    ['ProxyPort',1234,{}],
    ['ProxyPort',1234,{ ok:true, applied:['proxy_port'], restart_required:[] }],
    ['ProxyPort',1234,{ ok:true, applied:[], restart_required:['proxy_port'] }],
    ['SchedMode','round-robin',{ ok:true, mode:'default' }],
    ['GrokEffort','medium',{ ok:true, reasoning_effort:'medium', persisted:false }],
    ['CodexEffort','',{ ok:true, reasoning_effort:'high' }]
  ]) {
    const result = await saveSettings({ post: async () => reply, get: async () => doc }, [change(action, raw)]);
    assert.equal(result.saved.length, 0, action);
    assert.equal(result.failed.length, 1, action);
  }
});

test('partial failure keeps the unconfirmed edits, never replays successful actions', async () => {
  let posts = 0;
  const result = await saveSettings({
    post: async () => { if (posts++) throw new Error(); return { ok:true, mode:'round-robin' }; },
    get: async () => ({ ...doc, select_params:{ ...doc.select_params, mode:'round-robin' } })
  }, [change('SchedMode', 'round-robin'), change('CodexFast', false), change('GrokEffort', 'none')]);
  assert.equal(posts, 2);
  assert.deepEqual(result.saved, ['SchedMode']);
  assert.deepEqual(result.failed, ['CodexFast','GrokEffort']);
});

const roster = { revision: 8, grants: [{ email:'person@example.com', role:'account_manager' }] };
test('grant, downgrade and revoke use the reviewed revision and a normalized, non-owner email', () => {
  const prepare = (email, role) => grantChange(roster, email, role, 'owner@example.com');
  assert.deepEqual(prepare(' OTHER@example.com ','member').body, { email:'other@example.com', role:'member', revision:8 });
  assert.equal(prepare('Person@example.com','member').previous, 'account_manager');
  assert.equal(prepare('person@example.com',null).body.role, null);
  for (const [email, role] of [['person@example.com','admin'],['Owner@example.com','member'],
    ['unknown@example.com',null],['a..b@example.com','member'],['person@example.com','account_manager']]) {
    assert.ok(prepare(email, role).error);
  }
});

test('grant writes require a matching new roster and a 409 reload never retries', async () => {
  const { body } = grantChange(roster, 'person@example.com', null);
  const updated = { revision: 9, grants: [] };
  const out = await saveGrant({ post: async () => updated }, body);
  assert.deepEqual(out.roster, updated);
  await assert.rejects(saveGrant({ post: async () => roster }, body));
  const calls = [];
  const conflict = await saveGrant({
    async post(path, b) { calls.push([path,b]); throw Object.assign(new Error(), { status:409 }); },
    async get(path) { calls.push(path); return updated; }
  }, body);
  assert.deepEqual(calls, [['/api/access', body], '/api/access']);
  assert.equal(conflict.conflict, true);
  assert.deepEqual(conflict.roster, updated);
});

test('never retain credentials from an invalid destination in a draft or its error', () => {
  for (const raw of ['https://user:private@host.example.com','https://host.example.com/?key=private']) {
    const draft = change('Upstream', raw);
    assert.ok(draft.error);
    assert.doesNotMatch(JSON.stringify(draft), /private/);
  }
});

test('a confirmed restart write without saved settings cannot be presented as live', async () => {
  const result = await saveSettings({
    post:async () => ({ok:true, applied:[], restart_required:['proxy_port']}),
    get:async () => ({...doc, saved_settings:undefined})
  }, [change('ProxyPort','4444')]);
  assert.deepEqual(result.saved, []);
  assert.deepEqual(result.unknown, ['ProxyPort']);
  assert.equal(result.doc.port,3456);
});

test('a lost view stops queued writes and no tab-only setting goes to the server', async () => {
  const calls = [];
  const result = await saveSettings({
    async post(path) { calls.push(path); return {ok:true, mode:'round-robin'}; },
    async get(path) { calls.push(path); return doc; }
  }, [change('SchedMode','round-robin'), change('EmailMask',true)], null, () => !calls.length);
  assert.deepEqual(calls, ['/api/control/scheduler-mode']);
  assert.deepEqual(result.saved, []);
  const local = await saveSettings({}, [change('ResetDisplay','utc')], { setItem() { throw new Error(); } });
  assert.deepEqual(local.failed, ['ResetDisplay']);
  assert.match(local.error, /저장/);
});

test('missing or malformed readback cannot confirm bypass, nor can an unavailable role list confirm revocation', async () => {
  const result = await saveSettings({
    post:async () => ({ok:true, default_model:'gpt-a', fast:true, reasoning_effort:null}),
    get:async () => ({})
  }, [change('CodexEffort','')]);
  assert.deepEqual(result.saved, []);
  const { body } = grantChange(roster, 'person@example.com', null);
  await assert.rejects(saveGrant({post: async () => ({revision:9, grants:[{email:'person@example.com'}]})}, body));
});

test('only a signed-in SSO administrator with a usable address appears above the web grants', () => {
  const who = { role:'admin', isAdmin:true, logout:'/logout', user:{ email:'Owner@example.com', name:'Admin' } };
  assert.deepEqual(model.signedInAdmin(who), { email:'owner@example.com', name:'Admin' });
  for (const partial of [{logout:null}, {role:'member'}, {isAdmin:false}, {user:{email:null}}]) {
    assert.equal(model.signedInAdmin({ ...who, ...partial }), null);
  }
});

test('zero ceilings describe the distinct weekly (> limit) and observed Fable (>= limit) gates', () => {
  const weekly = change('Ceiling7d', 0).warning;
  assert.match(weekly, /0%를 초과/);
  assert.match(weekly, /일시정지/);
  const fable = change('CeilingFbl', 0).warning;
  assert.match(fable, /Fable/);
  assert.match(fable, /0%여도/);
  assert.equal(change('Ceiling7d', 1).warning, undefined);
});

test('blocked session storage stops subsequent operations without losing earlier confirmations', async () => {
  const paths = [];
  const ctx = {
    async post(path) { paths.push(path); return { ok:true, mode:'round-robin' }; },
    async get() { return { ...doc, select_params:{...doc.select_params,mode:'round-robin'} }; }
  };
  const store = { setItem() { throw new Error('blocked'); } };
  const pending = [change('ResetDisplay', 'utc'), change('CodexFast', false)];
  const first = await saveSettings(ctx, pending, store);
  assert.deepEqual(paths, []);
  assert.deepEqual(first.failed, ['ResetDisplay','CodexFast']);
  const partial = await saveSettings(ctx, [change('SchedMode','round-robin'), ...pending], store);
  assert.deepEqual(paths, ['/api/control/scheduler-mode']);
  assert.deepEqual(partial.saved, ['SchedMode']);
  assert.deepEqual(partial.failed, ['ResetDisplay','CodexFast']);
  assert.deepEqual(partial.unknown, []);
});
