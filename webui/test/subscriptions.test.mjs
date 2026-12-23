import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { mkdtemp,rm,writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { runInNewContext } from 'node:vm';

// public/*.js are browser ES modules. Node 20 may still default .js to CJS here.
const url = new URL('../public/subscription-model.js', import.meta.url);
const model = await import('data:text/javascript;base64,' + readFileSync(url).toString('base64'));
const { accountsHTML, accountList, poolOptions, assignment, orderedPools, limits, loginLink,
  resetTime, resetCredits, usableCredits, refreshFailures, quotaValue } = model;

function loadCore() {
  const ctx = {
    location: { search: '', pathname: '/', origin: 'http://localhost' },
    localStorage: { getItem: () => null, setItem: () => {} },
    document: { getElementById: () => null, addEventListener: () => {} },
    URLSearchParams, Date, Math, JSON, setTimeout, clearTimeout,
  };
  ctx.window = ctx;
  for (const file of ['core', 'provider']) {
    runInNewContext(readFileSync(new URL(`../public/${file}.js`, import.meta.url), 'utf8'), ctx);
  }
  return ctx.X;
}

const X = loadCore();
const now = 2000000000;
const base = { type:'oauth', healthy:true, status:'ok', pool:'shared', paused:false,
  seven_day:{ utilization:0.36, resets_at:now + 8000 } };
const doc = {
  accounts:[
    { ...base, name:'acct10', order:1, plan:{ label:'max5', account_type:'team' } },
    { ...base, name:'acct2', order:2, plan:{ label:'Pro', account_type:'personal' } },
    { ...base, name:'<img onerror="no">', type:'codex', pool:'key:a', paused:true },
    { ...base, name:'limited', type:'grok', limits:{ seven_day_max:0.25 } },
    { ...base, name:'key-account', type:'apikey' },
    { ...base, name:'other-key', type:'openrouter' }
  ],
  keys:[{ id:'a', name:'팀원', suspended:true, pools:[] },
    { id:'b', name:'팀원', suspended:false, pools:null }],
  pools:[{ name:'key:a' },{ name:'shared' },{ name:'team-a' },{ name:'team-b' }],
  default_pools:['team-b'],
  select_params:{ seven_day_max:0.9 },
};

test('the roster preserves account IDs, plan, team vs personal, status and weekly remaining', () => {
  const html = accountsHTML(doc, {admin:true}, X);
  assert.match(html,/max5/);
  assert.match(html,/팀/);
  assert.match(html,/개인/);
  assert.match(html,/일시정지/);
  assert.match(html,/64%/);
  assert.match(html,/&lt;img onerror=&quot;no&quot;&gt;/);
  assert.doesNotMatch(html,/<img/);
  assert.match(html,/key-account/);
  const limited = accountsHTML(doc, {admin:false}, X);
  assert.doesNotMatch(limited,/key-account|other-key|max5|Pro/);
  assert.match(limited,/acct10/);
});

test('natural and selection order, account overrides, provider and case-insensitive search survive filtering', () => {
  const names = options => accountList(doc, {admin:true,...options}).map(a => a.name);
  assert.deepEqual(names({sort:'name',query:'ACCT'}), ['acct2','acct10']);
  assert.deepEqual(names({sort:'order',query:'acct'}), ['acct10','acct2']);
  assert.deepEqual(names({provider:'grok',fold:true}), []);
  assert.deepEqual(names({query:'팀원'}), ['<img onerror="no">']);
  assert.equal(doc.accounts[0].name,'acct10');
});

test('weekly quota distinguishes zero, unknown and expired, reset time supports UTC and countdown', () => {
  assert.equal(quotaValue(null,'used',now),null);
  assert.equal(quotaValue({resets_at:now+1},'remaining',now),null);
  assert.equal(quotaValue({utilization:1,resets_at:now+1},'remaining',now),0);
  assert.equal(quotaValue({utilization:1,resets_at:now},'remaining',now),100);
  assert.equal(quotaValue(base.seven_day,'used',now),36);
  assert.equal(resetTime(null,'utc',now),'—');
  assert.match(resetTime(now+7200,'countdown',now),/2시간/);
  assert.match(resetTime(now,'utc',now),/03:33 UTC/);
});

test('assignment includes unallocated and suspended keys by ID, validates duration and stale targets', () => {
  const options = poolOptions(doc);
  assert.deepEqual(options.map(o => o.value),['shared','key:a','key:b','team-a','team-b']);
  assert.match(options[1].detail,/정지/);
  assert.notEqual(options[1].detail, options[2].detail);
  assert.deepEqual(assignment(doc, 'acct2','shared'),{account:'acct2',pool:'shared'});
  assert.deepEqual(assignment(doc, 'acct2','key:b','reset'),{account:'acct2',pool:'key:b',until:'reset'});
  assert.deepEqual(assignment(doc, 'acct2','team-b',now+1,now),{account:'acct2',pool:'team-b',until:now+1});
  for (const until of [now,NaN,now+30*86400+1]) assert.throws(()=>assignment(doc,'acct2','key:b',until,now));
  assert.throws(()=>assignment(doc,'acct2','shared','reset'));
  assert.throws(()=>assignment(doc,'acct2','key:gone'));
  assert.throws(()=>assignment(doc,'gone','key:b'));
});

test('null inherits the default pool order and an explicit empty set bypasses every extra pool', () => {
  assert.deepEqual(orderedPools(doc,'a',null),{id:'a',pools:null});
  assert.deepEqual(orderedPools(doc,'a',[]),{id:'a',pools:[]});
  assert.deepEqual(orderedPools(doc,null,['team-b','team-a']),{pools:['team-b','team-a']});
  for (const bad of [['team-a','team-a'],['gone'],['shared'],['key:b']]) assert.throws(()=>orderedPools(doc,'a',bad));
  assert.throws(()=>orderedPools(doc,'missing',null));
  assert.throws(()=>orderedPools(doc,null,null));
});

test('account limits replace both percentages and a blank inherits, distinct from zero', () => {
  assert.deepEqual(limits('acct2','1',''),{account:'acct2',seven_day_max:0.01,fable_weekly_max:null});
  assert.deepEqual(limits('acct2','0','99.5'),{account:'acct2',seven_day_max:0,fable_weekly_max:0.995});
  for (const bad of ['NaN','101','-1']) assert.throws(()=>limits('acct2',bad,''));
});

test('only validated provider authorization and device links become clickable', () => {
  assert.equal(loginLink('grok','https://accounts.x.ai/device'), 'https://accounts.x.ai/device');
  assert.equal(loginLink('codex','https://auth.openai.com/oauth/authorize?state=x'),
    'https://auth.openai.com/oauth/authorize?state=x');
  for (const link of ['javascript:alert(1)','http://x.ai','https://x.ai.example.test/',
      'https://x.ai@other.test/', 'https://bad@x.ai/','https://x.ai:5555/']) {
    assert.throws(()=>loginLink('grok',link));
  }
  assert.throws(()=>loginLink('gemini','https://auth.openai.com/oauth/authorize'));
});

test('refresh surfaces partial failures and rejects empty or malformed acknowledgments', () => {
  assert.deepEqual(refreshFailures({ok:false,results:[{account:'a',ok:true},{account:'b',ok:false}]}),['b']);
  assert.throws(()=>refreshFailures({}));
  assert.throws(()=>refreshFailures({ok:true,results:[{account:'b',ok:false}]}));
});

const credit = {id:'c',status:'available',reset_type:'codex_rate_limits'};
const available = {account:'a',available_count:1,applicable_available_count:0,redeemable:true,credits:[credit]};
test('a new credit needs known supply, supported type and explicit eligibility', () => {
  assert.deepEqual(usableCredits(available),[credit]);
  for (const patch of [{available_count:undefined},{available_count:0},{redeemable:false},
    {credits:[{...credit,status:'spent'}]}, {credits:[{...credit,reset_type:'unknown'}]}]) {
    assert.deepEqual(usableCredits({...available,...patch}),[]);
  }
});

test('uncertain, unreadable and pending credit attempts are retried only explicitly, under the same account and ID', async () => {
  const receipts = resetCredits();
  const attempts = [];
  async function attempt(reply,id) {
    return receipts.consume(available,id,async body => {
      attempts.push(body);
      if (reply instanceof Error) throw reply;
      return {...reply, request_id:body.redeem_request_id};
    });
  }
  const fail = body => Object.assign(new Error('no reply'),{body});
  await assert.rejects(attempt(new Error('lost'),'c'));
  assert.equal(attempts.length,1);
  assert.equal(attempts[0].credit_id,'c');
  assert.equal(attempts[0].confirm,true);
  assert.equal(receipts.pending({account:'b'}),undefined);
  await assert.rejects(attempt({}));
  assert.deepEqual(attempts[1], attempts[0]);
  await assert.rejects(attempt(fail({code:'pending_redemption',pending_request_id:'server-id',pending_credit_id:'stored'})));
  await assert.rejects(attempt(fail({code:'uncertain',request_id:'server-id'})));
  const retry = {account:'a',confirm:true,credit_id:'stored',redeem_request_id:'server-id'};
  assert.deepEqual(attempts[3], retry);
  await attempt({outcome:'reset', windows_reset:1, usage_control:{pending_request_id:'server-id'}});
  await attempt({outcome:'already_redeemed',windows_reset:1});
  assert.deepEqual(attempts[4],retry);
  assert.deepEqual(attempts[5],retry);
  assert.equal(receipts.pending(available),undefined);
  await attempt({outcome:'no_credit',windows_reset:0});
  assert.equal('credit_id' in attempts[6],false);
  assert.notEqual(attempts[6].redeem_request_id, 'server-id');
});

test('a daemon pending receipt takes priority even after closing the editor and losing the displayed balance', async () => {
  const receipts = resetCredits();
  const data = { account:'a',available_count:0, pending_request_id:'existing' };
  await receipts.consume(data, undefined, async body => {
    assert.deepEqual(body,{account:'a',confirm:true,redeem_request_id:'existing'});
    return { outcome:'nothing_to_reset',request_id:'existing',windows_reset:0 };
  });
  await assert.rejects(receipts.consume({account:'a',available_count:0},undefined,()=>assert.fail('no new spend')));
});

test('a successful transport alone cannot confirm an account mutation or a stale assignment', () => {
  const body = {account:'acct2',pool:'shared'};
  assert.equal(model.verified('pools/assign',body,{ok:true,entry:body},doc),true);
  for (const reply of [{},{ok:true},{ok:true,entry:{...body,pool:'dev'}}]) {
    assert.equal(model.verified('pools/assign',body,reply,doc),false);
  }
  const moved = {...body,pool:'team-b'};
  assert.equal(model.verified('pools/assign',moved,{ok:true,entry:moved},doc),false);
  const key = {id:'a',pools:null};
  assert.equal(model.verified('keys/pools',key,{ok:true,entry:key},doc),false);
  const changed = {account:'acct2',paused:true};
  assert.equal(model.verified('pause-account',changed,{ok:true,...changed},doc),false);
  assert.equal(model.verified('remove-account',{name:'gone'},{ok:true,name:'gone',removed:true},doc),true);
  assert.equal(model.verified('remove-account',{name:'acct2'},{ok:true,name:'acct2',removed:true},doc),false);
  assert.equal(model.verified('switch',{account:'acct2'},{ok:true,current:'other'},doc),false);
  assert.equal(model.verified('unsupported',{},{ok:true},doc),false);
});

test('an unobserved week is labelled once, and a known value without a reset keeps its percentage', () => {
  const html = seven_day => accountsHTML({...doc, accounts:[{...base,name:'claude:studio',seven_day}]},{admin:true},X);
  assert.match(html(null),/주간 사용량 미수집/);
  assert.doesNotMatch(html(null),/리셋 미정|—/);
  assert.match(html({utilization:0.25}),/75%/);
  assert.match(html({utilization:0.25}),/리셋 미정/);
  assert.doesNotMatch(html({utilization:0.25}),/미수집/);
});

test('only a redundant provider prefix can be collapsed, and the action target and detail retain the whole name', () => {
  const row = {...base,name:'claude:studio@example.test'};
  const html = name => accountsHTML({...doc,accounts:[{...row,name}]},{admin:true},X);
  assert.match(html(row.name),/data-target="claude:studio@example.test"/);
  assert.match(html(row.name),/claude:<\/span>studio@example.test/);
  assert.match(model.accountLabel(row,true,X),/>claude:studio@example.test</);
  assert.match(html('personal:studio@example.test'),/>personal:studio@example.test</);
});

test('manager and admin agree on effective weekly limits and blocked selection without sharing diagnostics', async () => {
  const {readControl} = await import('../lib/control-view.mjs');
  const hidden = 'private diagnostics';
  const rows = [
    { ...base,name:'override',limits:{seven_day_max:0.01,fable_weekly_max:0.25},blocked:hidden },
    { ...base,name:'inherited',blocked:hidden },
    { ...base,name:'zero',limits:{seven_day_max:0},blocked:hidden },
    { ...base,name:'held',status:'active',limits:{seven_day_max:0.9},blocked:hidden },
    { ...base,name:'at-limit',limits:{seven_day_max:0.36},blocked:null },
    { ...base,name:'full',limits:{seven_day_max:1},seven_day:{...base.seven_day,utilization:1} },
    { ...base,name:'malformed',limits:{seven_day_max:hidden},blocked:hidden }
  ];
  const data = {
    '/llmux/dashboard':{accounts:rows,pools:[],select_params:{seven_day_max:0.3}},
    '/llmux/keys':{keys:[]},'/llmux/status':{default_pools:[]},'/llmux/models':{models:[]}
  };
  const read = admin => readControl(async path => data[path],admin,null,'test-admin-secret');
  const admin = await read(true), manager = await read(false);
  assert.equal(admin.accounts[0].blocked,hidden);
  assert.equal(admin.accounts[0].limits.seven_day_max,0.01);
  assert.doesNotMatch(JSON.stringify(manager),/private diagnostics|"blocked"|limits|select_params|fable_weekly_max/);
  assert.deepEqual(manager.accounts.map(a => a.effective_seven_day_max),[0.01,0.3,0,0.9,0.36,1,null]);
  assert.deepEqual(manager.accounts.map(a => a.selection_blocked),[true,true,true,true,false,false,true]);
  for (const view of [manager,admin]) {
    const statuses = view.accounts.slice(0,6).map(a => model.accountStatus(a,view)[1]);
    assert.deepEqual(statuses,['한도 도달','한도 도달','한도 도달','선택 제외','사용 가능','사용 가능']);
    const visible = model.accountList(view,{admin:view===admin,fold:true}).map(a => a.name);
    assert.deepEqual(visible.filter(n => n!=='malformed'),['at-limit','full','held']);
  }
});

test('a blocked shared desktop never starts a provider job, including Grok', async () => {
  const doc = {desktop_login_blocked:true};
  for (const type of ['oauth','codex','grok','gemini']) {
    assert.equal(model.loginMethod(doc,false,type),'blocked');
    assert.equal(await model.startLogin(doc,false,type,() => true,() => assert.fail('blocked job')),null);
  }
  assert.equal(model.loginMethod({},true,'codex'),'desktop');
  for(const type of ['gemini','openrouter']) assert.equal(model.loginMethod({remote_login:true,browser_login:false},true,type),'blocked');
  assert.equal(model.loginMethod({remote_login:true,browser_login:false},false,'oauth'),'code');
  assert.equal(model.loginMethod({remote_login:true,browser_login:false},false,'codex'),'device');
  assert.equal(model.loginMethod({remote_login:true},false,'oauth'),'code');
  assert.equal(model.loginMethod({remote_login:true},false,'codex'),'device');
  assert.equal(model.loginMethod({remote_login:true},false,'gemini'),'browser');
  assert.equal(model.loginMethod({remote_login:true,gemini_login:false},false,'gemini'),'blocked');
  assert.equal(model.loginMethod({remote_login:true},true,'openrouter'),'browser');
  assert.equal(model.loginMethod({remote_login:true},false,'grok'),'device');
});

test('remote Claude always uses the manual code method, never the hosted return', async () => {
  for(const admin of [false,true]) for(const browser_login of [false,true]) {
    const doc={remote_login:true,browser_login};
    assert.equal(model.loginMethod(doc,admin,'oauth'),'code');
    const sent=[];
    const started=await model.startLogin(doc,admin,'oauth',()=>true,async body=>{sent.push(body);return {state:'new'};},
      ()=>assert.fail('nothing to replace'));
    assert.deepEqual(started,{state:'new'});
    assert.deepEqual(sent,[{provider:'claude'}]);
  }
  assert.equal(model.loginMethod({},true,'oauth'),'desktop','local Claude login is preserved');
});

test('only an owned pending login can be explicitly replaced, never automatically or after leaving the editor', async () => {
  const fixture = {remote_login:true};
  const problem = (code,status=409) => Object.assign(new Error('rejected'), {body:{code},status});
  for (const [code,status] of [['busy',409],['stale',409],['login_pending',503]]) {
    await assert.rejects(model.startLogin(fixture,false,'gemini',() => true,async () => {
      throw problem(code,status);
    },() => assert.fail('must not offer replacement')),err => err.status === status);
  }
  for (const decision of ['accept','cancel','leave']) {
    let active = true;
    const sent = [];
    const result = await model.startLogin(fixture,false,'gemini',() => active,async body => {
      sent.push(body);
      if (!body.replace) throw problem('login_pending');
      return {state:'new'};
    },async () => {
      if (decision === 'leave') active = false;
      return decision !== 'cancel';
    });
    assert.deepEqual(sent,decision === 'accept' ? [{provider:'gemini'},{provider:'gemini',replace:true}] : [{provider:'gemini'}]);
    assert.deepEqual(result,decision === 'accept' ? {state:'new'} : null);
  }
});

test('only the current hosted code can leave the browser, never other clipboard contents', () => {
  const expected='S'.repeat(43);
  const ok='ONE_TIME-CODE#'+expected;
  assert.equal(model.claudeCode(' '+ok+'\n',expected),ok);
  for (const other of ['private note','https://localhost/callback?code=abc#'+expected,'X#'+expected,
      'code#state',ok+'#extra','ONE_TIME-CODE#'+'Q'.repeat(43), 'a'.repeat(4097)+'#'+expected,
      'sk-ant-PRIVATE#'+expected,'ONE_TIME-CODE#undefined']) {
    assert.equal(model.claudeCode(other,expected),null);
  }
  assert.equal(model.claudeCode(ok,undefined),null);
});

test('only a strict legacy random suffix is abbreviated in the roster, never in actions', () => {
  const id = 'claude:worker@example.test~abcdeFGHIJ0123456789_-';
  const a = {...base,name:id};
  assert.equal(model.rosterName(a),'claude:worker@example.test');
  for (const name of [id+'extra',id.slice(0,-1),id.replace('claude:','codex:'),id.replace('@','-'),id.replace('~','-')]) {
    assert.equal(model.rosterName({...a,name}),name);
  }
  const html = accountsHTML({...doc,accounts:[a]},{admin:true},X);
  assert.ok(html.includes(`data-target="${id}"`));
  assert.ok(html.includes(`title="${id}"`));
  assert.ok(model.accountLabel(a,true,X).includes('>'+id+'<'));
});

test('pending reset assignments survive new requests without exposing the settings or hidden accounts', async t => {
  const {readControl} = await import('../lib/control-view.mjs');
  const dir = await mkdtemp(join(tmpdir(),'subscriptions-'));
  t.after(() => rm(dir,{recursive:true,force:true}));
  const config = join(dir,'config.json'), secret = 'synthetic-admin-secret';
  const saved = {proxy:{api_key:secret,port:5678},account_pools:{
    waiting:{pool:'key:a',until_source:'reset',note:'PRIVATE'},
    resolved:{pool:'key:a',until_source:'reset',until:now+1234},
    fixed:{pool:'dev'},
    moved:{pool:'team-b',until_source:'reset'},
    unexpected:{pool:'dev',until_source:'future-kind'},
    race:{pool:'dev',until:now+1234},
    PRIVATE:{pool:'dev',until_source:'reset'}
  }};
  await writeFile(config,JSON.stringify(saved));
  const dashboard = {config_path:config,
    accounts:[
      {...base,name:'waiting',pool:'key:a'},
      {...base,name:'resolved',pool:'key:a',pool_until:now+1234},
      ...['fixed','moved','unexpected','race','missing'].map(name=>({...base,name,pool:'dev'})),
      {...base,name:'public'},
      {...base,name:'PRIVATE',type:'apikey',pool:'dev'}
    ],pools:[{name:'dev',members:['fixed','PRIVATE']},{name:'key:a',members:['waiting','resolved']}]
  };
  const data = {'/llmux/dashboard':dashboard,'/llmux/keys':{keys:doc.keys},'/llmux/status':{default_pools:[]},'/llmux/models':{models:[]}};
  const read = (admin=false,key=secret) => readControl(async path => data[path],admin,config,key);
  for (const admin of [false,true,false]) {
    const view = await read(admin);
    const [pending,resolved,fixed,...others] = view.accounts;
    assert.equal(pending.pool_pending_reset,true);
    assert.equal(model.loanDuration(pending),'reset');
    assert.match(accountsHTML(view,{admin},X),/리셋 시각 확인 중/);
    assert.equal(model.loanDuration(resolved),'date');
    assert.equal(resolved.pool_until,now+1234);
    assert.equal(fixed.pool_pending_reset,false);
    assert.equal(model.loanDuration(fixed),'always');
    assert.deepEqual(others.slice(0,4).map(a=>a.pool_pending_reset),[null,null,null,null]);
    assert.equal(model.loanDuration(others[0]),'');
    assert.equal(model.loanDuration(others[4]),'always');
    assert.doesNotMatch(JSON.stringify(view),/until_source|account_pools|synthetic-admin-secret|config\.json/);
    if (admin) assert.equal(view.saved_settings.proxy_port,5678);
    else assert.doesNotMatch(JSON.stringify(view),/PRIVATE|saved_settings|proxy_port/);
  }
  assert.equal((await read(false,'different-admin-key')).accounts[0].pool_pending_reset,null);
  dashboard.config_path = config+'.other';
  assert.equal((await read()).accounts[0].pool_pending_reset,null);
  dashboard.config_path = config;
  await writeFile(config,'not json');
  assert.equal((await read()).accounts[0].pool_pending_reset,null);
  saved.account_pools.waiting = {pool:'key:a'};
  await writeFile(config,JSON.stringify(saved));
  assert.equal((await read()).accounts[0].pool_pending_reset,false);
});

test('loan receipts distinguish reset pending, a newly resolved deadline and permanent reassignment', () => {
  const row = {...base,name:'a',pool:'key:a'};
  const body = {account:'a',pool:'key:a',until:'reset'};
  const reply = {ok:true,entry:{account:'a',pool:'key:a',until_source:'reset'}};
  const state = patch => ({...doc,accounts:[{...row,...patch}]});
  assert.equal(model.verified('pools/assign',body,reply,state({pool_pending_reset:true})),true);
  assert.equal(model.verified('pools/assign',body,reply,state({pool_pending_reset:false})),false);
  assert.equal(model.verified('pools/assign',body,reply,state({pool_until:now+3600})),true);
  const fixed = {account:'a',pool:'key:a'};
  assert.equal(model.verified('pools/assign',fixed,{ok:true,entry:fixed},state({pool_pending_reset:true})),false);
  assert.equal(model.verified('pools/assign',fixed,{ok:true,entry:fixed},state({pool_pending_reset:false})),true);
  assert.equal(model.loanDuration(row),'');
  assert.equal(model.loanDuration({...row,pool_pending_reset:null}),'');
});

test('API key display shortens the legacy suffix and readback requires the full stored ID', () => {
  const id = '운영 계정~ABCDEFGHIJKLMNOPQRSTUV';
  const account = {name:id,type:'apikey'};
  const body = {name:'운영 계정'};
  const reply = {ok:true,added:true,name:id,type:'apikey'};
  const roster = {accounts:[account],pools:[]};
  assert.equal(model.rosterName(account),body.name);
  assert.equal(model.verified('add-account',body,reply,roster),true);
  assert.equal(model.verified('add-account',body,reply,{...roster,accounts:[{...account,...body}]}),false);
  assert.equal(model.verified('add-account',body,{...reply,type:'oauth'},roster),false);
  assert.equal(model.verified('add-account',{name:'다른 계정'},reply,roster),false);
  const html = accountsHTML({...doc,accounts:[{...base,...account}]},{admin:true},X);
  assert.ok(html.includes('data-target="'+id+'"'));
  assert.ok(model.accountLabel(account,true,X).includes('>'+id+'<'));
  for (const name of ['short~abc',id.slice(0,-1),id+'!']) {
    assert.equal(model.rosterName({...account,name}),name);
  }
  assert.equal(model.verified('add-account',body,{...reply,...body},{...roster,accounts:[{...account,...body}]}),true);
});

function loadAccountEditor() {
  // Exercise the actual drawer actions with an in-memory editor. Replace the
  // browser-only UI imports, keeping the production limit conversion intact.
  const source = readFileSync(new URL('../public/subscription-account.js', import.meta.url),'utf8')
    .replace(/^import [^;]+;/gm,'').replace(/^export /gm,'');
  const blank = () => '';
  return runInNewContext(source+'\ncreateAccount', {
    ...model, window:{X}, esc:X.esc, back:blank, button:blank, field:(_label,html)=>html, hint:text=>text, item:blank, option:(_value,text)=>text
  });
}

test('account limit review distinguishes the two zero ceilings and recommends pausing for a hard stop', async () => {
  const createAccount = loadAccountEditor();
  async function review(week,fable) {
    let actions, message;
    const edit = {
      open:(_title,_content,_footer,events) => { actions = events; },
      fieldOf:name => ({value:{week,fable}[name],reportValidity:() => true}),
      review:(_title,description) => { message = description; return false; }
    };
    createAccount({doc,admin:true,edit,options:{}},resetCredits()).account('acct2');
    actions.limits();
    await actions['apply-limits']();
    return message;
  }
  const week = await review('0','');
  assert.match(week,/0%를 초과/);
  assert.doesNotMatch(week,/0%여도/);
  for (const value of ['','0']) {
    const fable = await review(value,'0');
    assert.match(fable,/유효한 Fable.*0%여도.*선택되지/);
    assert.match(fable,/기록이 없거나 만료.*선택될 수/);
    assert.match(fable,/일시정지/);
  }
  assert.match(week,/일시정지/);
  assert.doesNotMatch(await review('1',''),/일시정지/);
});

test('a pre-spend refusal releases only a newly created request, never an older pending receipt', async () => {
  const rejected = (status,code) => Object.assign(new Error(code),{status,body:{code}});
  for (const [status,code] of [[409,'no_credit_available'],[409,'busy'],[409,'stale'],[409,'account_changed'],
    [400,'invalid_request'],[404,'unknown_account'],[422,'unsupported'],[500,'persistence_error']]) {
    const receipts = resetCredits();
    const send = async () => { throw rejected(status,code); };
    await assert.rejects(receipts.consume(available,'c',send));
    assert.equal(receipts.pending(available),undefined,code);
    receipts.pending({account:'a',pending_request_id:'held',pending_credit_id:'prior'});
    await assert.rejects(receipts.consume(available,'c',send));
    assert.deepEqual(receipts.pending(available),{redeem_request_id:'held',credit_id:'prior'},code);
  }
  for (const error of [new Error('lost'), rejected(409,undefined), rejected(502,'no_credit_available'),
    rejected(502,'upstream_error'), rejected(500,'unknown'), rejected(502,'uncertain')]) {
    const receipts = resetCredits();
    let request;
    await assert.rejects(receipts.consume(available,'c',async body => { request = body; throw error; }));
    await assert.rejects(receipts.consume(available,'c',async () => { throw rejected(409,'no_credit_available'); }));
    assert.deepEqual(receipts.pending(available),{redeem_request_id:request.redeem_request_id,credit_id:'c'});
  }
});

test('a rejected c1 can be replaced by c2 after a fresh read and explicit confirmation', async () => {
  const requests = [];
  const receipts = resetCredits();
  let actions,content,selection='c1';
  const page = {admin:true,doc,options:{},alive:()=>true,reload:async()=>true,
    edit:{
      open:(_title,html,_footer,events) => { content=html;actions=events; },
      fieldOf:() => ({value:selection,selectedOptions:[{textContent:selection}]}),
      review:async () => true
    },
    post:async (path,body) => {
      if (path === 'reset-credits') return {...available,account:'acct2',credits:[{...credit,id:selection}]};
      assert.equal(path,'reset-credits/consume');
      requests.push(body);
      if (requests.length===1) throw Object.assign(new Error('unavailable'),{status:409,body:{code:'no_credit_available'}});
      return {outcome:'reset',request_id:body.redeem_request_id,windows_reset:1};
    }
  };
  loadAccountEditor()(page,receipts).account('acct2');
  await actions.credits();
  await actions.consume();
  assert.equal(requests.length,1);
  assert.equal(requests[0].credit_id,'c1');
  assert.doesNotMatch(content,/미확정|기존 요청/);
  assert.match(content,/다시 조회/);
  selection='c2';
  await actions.reread();
  assert.equal(requests.length,1);
  assert.match(content,/c2/);
  assert.doesNotMatch(content,/c1|미확정/);
  await actions.consume();
  assert.equal(requests.length,2);
  assert.equal(requests[1].credit_id,'c2');
  assert.notEqual(requests[1].redeem_request_id,requests[0].redeem_request_id);
});

function loginDrawer({admin=false,readText,provider='gemini',afterStart,blocked=false,holdStart,focusDenied=false,state='S'.repeat(43),Clock=Date}={}) {
  const source=readFileSync(new URL('../public/subscription-login.js',import.meta.url),'utf8')
    .replace(/^import [^;]+;/gm,'').replace(/^export /gm,'');
  const listeners=new Map(), calls=[], sent=[], fields=new Map(), timers=[];
  const opened=[],revealed=[],frames=[],handoffs=[],focused=[];
  const popup={closed:false,document:{documentElement:{},body:{style:{}}},location:{replace(link){opened.push(link);}},close(){this.closed=true;},focus(){focused.push('focus');if(focusDenied)throw new Error('Focus denied');}};
  const window={location:{origin:'https://console.example',assign:uri=>handoffs.push(uri)},X:{mark:()=>''},open:()=>{opened.push('popup');popup.closed=false;return blocked?null:popup;},
    addEventListener:(k,fn)=>listeners.set(k,fn),removeEventListener:k=>listeners.delete(k)};
  const document={
    createElement:name=>{
      assert.equal(name,'iframe');
      const frame={contentWindow:{open:window.open,location:{href:'about:blank'}},remove(){this.removed=true;}};
      frames.push(frame);
      return frame;
    },body:{append(){}}
  };
  const createLogin=runInNewContext(source+'\ncreateLogin',{
    ...model, window, URL, Date:Clock, navigator:{clipboard:{readText}},document,
    clearTimeout(){},setTimeout:(fn,ms)=>{fn.ms=ms;return timers.push(fn);},icon:()=>'',hint:v=>v,field:(_,html)=>html,button:(k)=>k,esc:X.esc,back:()=>''
  });
  const elem=key=>{
    if(!fields.has(key))fields.set(key,{hidden:true,click(){handoffs.push(this.href);},lastElementChild:{},setAttribute(){},focus(){},parentElement:{prepend(){}},classList:{toggle(){}}});
    return fields.get(key);
  };
  const drawer={open:true,querySelector:elem};
  let generation=0;
  const edit={drawer,open:(title,body,footer,events,dismiss)=>{generation++;Object.assign(drawer,{title,body,footer,events,dismiss});},
    owner:()=>{const id=generation;return ()=>id===generation;},fieldOf:elem,showError:message=>{drawer.error=message;},
    close(){generation++;drawer.dismiss?.();}};
  const doc={accounts:[{name:'connected'}],remote_login:true,browser_login:true};
  createLogin({admin,edit,doc,revealAccount:account=>revealed.push(account.name),reload:async()=>{calls.push('reload');return true;},
    post:async (path,body)=>{
      calls.push(path);
      sent.push({path,...body});
      if(path==='login/start' && holdStart) await holdStart;
      if(path==='login/start' && body.flow==='device') return {provider,ok:true,state:'private-handle',flow:'device',
        verification_uri:'https://auth.openai.com/codex/device',user_code:'TEST-1234'};
      if(path==='login/start') return {provider:body.provider,ok:true,state:'private-handle',flow:body.flow,
        authorize_url:{claude:'https://claude.ai/oauth/authorize?state='+state,
          gemini:'https://accounts.google.com/o/oauth2/v2/auth?state='+state}[body.provider] || 'https://openrouter.ai/auth'};
      if(afterStart) return afterStart(path,body);
      if(path==='login/code'){
        assert.equal(body.code,'ONE_TIME-CODE#'+state);
        return {phase:'done',account:'connected'};
      }
      if(path==='login/status') return {phase:'pending',authorize_url:'https://accounts.google.com/o/oauth2/v2/auth?state='+state};
      throw new Error('Unexpected operation');
    }
  })();
  return {calls,sent,drawer,listeners,elem,timers,opened,popup,frames,revealed,handoffs,focused};
}

const settle=()=>new Promise(resolve=>setImmediate(resolve));
const claudeCode='ONE_TIME-CODE#'+'S'.repeat(43);
function paste(f,value) {
  const input=f.elem('paste-code');
  input.value=value;
  input.oninput();
  assert.equal(input.value,'','the field never keeps what was pasted');
  return input;
}

test('the picker offers Claude as a manual connection, apart from the providers that return by themselves',()=>{
  for(const admin of [false,true]) {
    const picker=loginDrawer({admin}).drawer.body;
    const button=/<button[^>]+data-su="login-oauth"[^>]*>.*?<\/button>/.exec(picker)[0];
    assert.doesNotMatch(button,/ disabled/);
    assert.match(button,/Claude 로그인/);
    assert.match(button,/수동 코드 입력 · 자동 복귀 미지원/);
    const section=label=>picker.split('<div class="su-login-section">').find(part=>part.startsWith('<h3>'+label+'</h3>'));
    assert.ok(section('수동 연결').includes(button));
    assert.ok(!section('구독 로그인').includes('login-oauth'));
    for(const name of ['codex','grok','gemini']) assert.ok(section('구독 로그인').includes('login-'+name));
    assert.doesNotMatch(picker,/웹 로그인 미지원|Islands|클립보드|서버 브라우저/);
  }
});

test('Claude opens its own window and starts one code login with the field in the drawer',async()=>{
  for(const focusDenied of [false,true]) {
    const f=loginDrawer({focusDenied});
    await f.drawer.events['login-oauth']();
    assert.deepEqual(f.sent,[{path:'login/start',provider:'claude',flow:'code'}]);
    assert.equal(f.opened[0],'popup');
    assert.equal(new URL(f.opened[1]).origin,'https://claude.ai');
    assert.equal(f.focused.length,2);
    assert.equal(f.popup.closed,false);
    assert.match(f.drawer.body,/Claude 코드 연결/);
    assert.match(f.drawer.body,/name="paste-code"/);
    assert.match(f.elem('.su-auto-message').textContent,/일회용 코드를 아래에 붙여넣으세요/);
    assert.deepEqual(f.handoffs,[]);
    assert.doesNotMatch(f.drawer.body,/data-islands-link|name="callback"|localhost|llmux-islands:/);
  }
});

test('manual Claude login never reads the clipboard or captures paste outside its own input',async()=>{
  let reads=0;
  const f=loginDrawer({readText:async()=>{reads++;return claudeCode;}});
  await f.drawer.events['login-oauth']();
  await settle();
  assert.equal(f.listeners.size,0,'no page-wide paste or focus listener');
  assert.deepEqual(f.calls,['login/start'],'nothing is sent or polled before a paste');
  paste(f,claudeCode);
  await settle();
  assert.deepEqual(f.revealed,['connected']);
  assert.equal(reads,0);
});

test('a Claude code is accepted only when its state matches this attempt',async()=>{
  const f=loginDrawer();
  await f.drawer.events['login-oauth']();
  for(const other of ['sensitive unrelated text','ONE_TIME-CODE','ONE_TIME-CODE#'+'Q'.repeat(43),claudeCode+'x',
      'https://platform.claude.com/oauth/code/callback?code=ONE_TIME-CODE&state='+'S'.repeat(43)]) {
    f.drawer.error='';
    paste(f,other);
    assert.match(f.drawer.error,/이번 로그인에서 받은 일회용 코드/);
  }
  await settle();
  assert.deepEqual(f.calls,['login/start'],'no other text leaves the browser');
  paste(f,' '+claudeCode+'\n');
  f.elem('paste-code').oninput();
  await settle();
  assert.deepEqual(f.sent.filter(row=>row.path==='login/code'),[{path:'login/code',state:'private-handle',code:claudeCode}]);
  assert.deepEqual(f.calls,['login/start','login/code','reload']);
  assert.deepEqual(f.revealed,['connected']);
});

test('a lost Claude response reads the receipt and never submits the code twice',async()=>{
  for(const lost of [new Error('disconnected'),...[504,408,429].map(status=>Object.assign(new Error('gateway'),{status}))]) {
    const f=loginDrawer({afterStart:async path=>{
      if(path==='login/code') throw lost;
      return {phase:'done',account:'connected'};
    }});
    await f.drawer.events['login-oauth']();
    const input=paste(f,claudeCode);
    await settle();
    assert.equal(input.disabled,true);
    const retry=f.timers.at(-1);
    assert.equal(retry.ms,1000);
    await retry();
    await settle();
    assert.deepEqual(f.calls,['login/start','login/code','login/status','reload']);
    assert.equal(f.sent[2].wait,undefined,'the code flow cannot hold a status request');
    assert.equal(f.sent[2].state,f.sent[1].state);
    assert.deepEqual(f.revealed,['connected']);
  }
});

test('an undelivered or expired Claude code is left to the operator, never sent again by the page',async()=>{
  const receipt=[{phase:'pending'},Object.assign(new Error('expired'),{status:410})];
  for(const reply of receipt) {
    const f=loginDrawer({afterStart:async path=>{
      if(path==='login/code') throw new Error('disconnected');
      if(reply instanceof Error) throw reply;
      return reply;
    }});
    await f.drawer.events['login-oauth']();
    const input=paste(f,claudeCode);
    await settle();
    const before=f.timers.length;
    await f.timers.at(-1)();
    await settle();
    assert.equal(f.timers.length,before,'no further request is scheduled');
    assert.equal(f.calls.filter(path=>path==='login/code').length,1);
    assert.deepEqual(f.revealed,[]);
    if(reply instanceof Error) {
      assert.match(f.drawer.body,/등록 결과가 불확실합니다/);
      assert.equal(f.drawer.events.new,undefined,'an uncertain result offers the roster, not a restart');
    } else {
      assert.equal(input.disabled,false);
      assert.match(f.drawer.error,/인증 코드가 전달되지 않았습니다/);
    }
  }
});

test('a refused Claude code ends the attempt, and an uncertain one sends the operator to the roster',async()=>{
  for(const [error,text,restart] of [
    [Object.assign(new Error('인증이 거부되었습니다'),{status:410}),/인증이 거부되었습니다/,true],
    [Object.assign(new Error('등록 결과가 불확실합니다'),{status:502,body:{code:'registration_uncertain'}}),/등록 결과가 불확실합니다/,false],
  ]) {
    const f=loginDrawer({afterStart:async()=>{throw error;}});
    await f.drawer.events['login-oauth']();
    const before=f.timers.length;
    paste(f,claudeCode);
    await settle();
    assert.match(f.drawer.body,text);
    assert.equal(typeof f.drawer.events.new==='function',restart);
    assert.deepEqual(f.calls.filter(path=>path.startsWith('login/')),['login/start','login/code'],'no status poll, no second code');
    assert.equal(f.timers.length,before);
    assert.deepEqual(f.revealed,[]);
  }
});

test('a Claude code pasted after the deadline says so even when the expiry timer is late',async()=>{
  let now=1_000_000;
  const f=loginDrawer({Clock:{now:()=>now}});
  await f.drawer.events['login-oauth']();
  now+=300_001; // the laptop slept: the clock moved, the timer did not
  paste(f,claudeCode);
  await settle();
  assert.match(f.drawer.body,/로그인 시간이 지났습니다/);
  assert.equal(typeof f.drawer.events.new,'function');
  assert.deepEqual(f.calls,['login/start'],'an expired code is not sent');
});

test('a Claude login page without a usable state is never opened',async()=>{
  for(const state of ['','short','!'.repeat(43)]) {
    const f=loginDrawer({state,afterStart:async()=>({ok:true,cancelled:true})});
    await f.drawer.events['login-oauth']();
    await settle();
    assert.match(f.drawer.body,/로그인 화면을 열 수 없습니다/);
    assert.deepEqual(f.opened,['popup'],'the blank popup never navigates');
    assert.deepEqual(f.calls,['login/start','login/cancel']);
  }
});

test('cancelling a Claude login ends the attempt and ignores a late code',async()=>{
  const f=loginDrawer({afterStart:async()=>({ok:true,cancelled:true})});
  await f.drawer.events['login-oauth']();
  f.drawer.events.cancel();
  paste(f,claudeCode);
  await settle();
  assert.deepEqual(f.calls,['login/start','login/cancel','reload']);
  assert.deepEqual(f.revealed,[]);
});

test('subscription actions are role specific and input never exposes a redirect URL',async()=>{
  for(const admin of [false,true]){
    const {drawer}=loginDrawer({admin});
    for(const name of ['oauth','codex','grok','gemini']) assert.equal(typeof drawer.events['login-'+name],'function');
    for(const name of ['openrouter','apikey']) assert.equal(!!drawer.events['login-'+name],admin);
    for(const name of ['gemini','oauth']) {
      const f=loginDrawer({admin});
      await f.drawer.events['login-'+name]();
      assert.doesNotMatch(f.drawer.body,/input[^>]+name="callback"|localhost|llmux-islands:/);
    }
  }
});

test('a supported hosted provider opens a standard popup and reveals the account without native app or clipboard actions',async()=>{
  let reads=0,accept;
  const approval=new Promise(resolve=>{accept=resolve;});
  const f=loginDrawer({readText:async()=>{reads++;return 'never read';},afterStart:()=>approval});
  assert.doesNotMatch(f.drawer.body,/Islands/);
  await f.drawer.events['login-gemini']();
  assert.equal(f.listeners.has('paste'),false);
  assert.equal(f.listeners.has('focus'),true);
  assert.doesNotMatch(f.drawer.body,/name="paste-code"|클립보드|data-islands-link/);
  assert.equal(f.handoffs.length,0);
  assert.equal(f.opened[0],'popup');
  assert.equal(new URL(f.opened[1]).origin,'https://accounts.google.com');
  assert.deepEqual(f.calls,['login/start','login/status']);
  accept({phase:'done',account:'connected'});
  await new Promise(resolve=>setImmediate(resolve));
  assert.deepEqual(f.revealed,['connected']);
  assert.deepEqual(f.calls,['login/start','login/status','reload']);
  assert.equal(reads,0);
});

test('provider popup requests focus without treating browser focus restrictions as a login failure',async()=>{
  for(const focusDenied of [false,true]) {
    const f=loginDrawer({focusDenied});
    await f.drawer.events['login-gemini']();
    assert.equal(f.focused.length,2);
    assert.equal(new URL(f.opened[1]).origin,'https://accounts.google.com');
    assert.deepEqual(f.calls,['login/start','login/status']);
    assert.equal(f.popup.closed,false);
  }
});

test('device approval returns to the verified row after exactly one outstanding status call',async()=>{
  let accept;
  const approval=new Promise(r=>{accept=r;});
  const f=loginDrawer({provider:'codex',afterStart:(path,body)=>{
    assert.equal(path,'login/status');
    assert.equal(body.wait,true);
    return approval;
  }});
  assert.equal(f.frames.length,1,'the controller must exist before the click');
  await f.drawer.events['login-codex']();
  assert.equal(f.frames.length,1);
  const frame=f.frames[0];
  assert.equal(frame.hidden,true);
  assert.equal(frame.src,undefined);
  assert.doesNotMatch(frame.sandbox,/escape-sandbox|top-navigation/);
  assert.equal(f.popup.closed,false);
  assert.equal(f.revealed.length,0);
  assert.deepEqual(f.calls,['login/start','login/status']);
  accept({phase:'done',account:'connected'});
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(f.popup.closed,true);
  assert.equal(frame.removed,true);
  assert.deepEqual(f.calls,['login/start','login/status','reload']);
  assert.deepEqual(f.revealed,['connected']);
  assert.equal(f.listeners.size,0);
});

test('cancel discards the sign-in window and ignores a late response',async()=>{
  let resolve;
  const wait=new Promise(r=>{resolve=r;});
  const f=loginDrawer({provider:'codex',afterStart:path=>path==='login/status'?wait:{ok:true,cancelled:true}});
  await f.drawer.events['login-codex']();
  f.drawer.events.cancel();
  resolve({phase:'done',account:'connected'});
  await new Promise(r=>setImmediate(r));
  assert.equal(f.frames[0].removed,true);
  assert.equal(f.popup.closed,true);
  assert.deepEqual(f.revealed,[]);
  assert.deepEqual(f.calls,['login/start','login/status','login/cancel','reload']);
});

test('expired receipt after a lost OpenRouter response reloads the roster and keeps the key warning',async()=>{
  let polls=0;
  const f=loginDrawer({admin:true,provider:'openrouter',afterStart:async()=>{
    if (++polls===1) throw new Error('disconnected');
    throw Object.assign(new Error('expired'),{status:410});
  }});
  await f.drawer.events['login-openrouter']();
  await new Promise(resolve=>setImmediate(resolve));
  await f.timers.pop()();
  await new Promise(resolve=>setImmediate(resolve));
  assert.deepEqual(f.calls,['login/start','login/status','login/status','reload']);
  assert.match(f.drawer.body,/OpenRouter/);
  assert.equal(f.drawer.events.new,undefined);
});

test('a provider click reserves the popup before start and exposes a validated link if blocked',async()=>{
  for(const blocked of [false,true]){
    let release;
    const holdStart=new Promise(resolve=>{release=resolve;});
    const f=loginDrawer({blocked,holdStart,readText:async()=>''});
    const pending=f.drawer.events['login-gemini']();
    assert.deepEqual(f.opened,['popup']);
    assert.deepEqual(f.calls,['login/start']);
    release();
    await pending;
    await new Promise(resolve=>setImmediate(resolve));
    const link=f.elem('[data-login-link]');
    assert.equal(link.hidden,false);
    assert.equal(new URL(link.href).hostname,'accounts.google.com');
    assert.equal(f.elem('.su-popup-blocked').hidden,!blocked);
    assert.deepEqual(f.opened,blocked?['popup']:['popup',link.href]);
  }
});

test('return and commit can finish past five minutes without the drawer swallowing a receipt',async()=>{
  let release;
  const wait=new Promise(resolve=>{release=resolve;});
  const f=loginDrawer({admin:true,provider:'openrouter',afterStart:()=>wait});
  await f.drawer.events['login-openrouter']();
  assert.deepEqual(f.calls,['login/start','login/status']);
  f.timers.find(fn=>fn.ms===300000)();
  const grace=f.timers.at(-1);
  assert.ok(grace.ms>=30000);
  release({phase:'done',account:'connected'});
  await new Promise(resolve=>setImmediate(resolve));
  await grace();
  assert.deepEqual(f.revealed,['connected']);
  assert.deepEqual(f.calls,['login/start','login/status','reload']);
});

test('an actionable OpenRouter conflict is retained next to the unused key reminder',async()=>{
  const f=loginDrawer({admin:true,provider:'openrouter',afterStart:async()=>{
    throw Object.assign(new Error('등록 이름 중복'),{status:409,body:{code:'duplicate',check_provider_key:true}});
  }});
  await f.drawer.events['login-openrouter']();
  await new Promise(resolve=>setImmediate(resolve));
  assert.deepEqual(f.calls,['login/start','login/status','reload']);
  assert.match(f.drawer.body,/등록 이름 중복/);
  assert.match(f.drawer.body,/OpenRouter/);
  assert.equal(f.drawer.events.new,undefined);
});

test('a blocked retry lets a real link open, a successful controlled retry suppresses double launch',async()=>{
  for(const blocked of [false,true]){
    const f=loginDrawer({blocked});
    await f.drawer.events['login-gemini']();
    await new Promise(resolve=>setImmediate(resolve));
    const anchor=f.elem('[data-login-link]');
    let stopped=false;
    anchor.onclick({preventDefault(){stopped=true;}});
    assert.equal(stopped,!blocked);
    assert.equal(new URL(anchor.href).hostname,'accounts.google.com');
    assert.match(f.drawer.body,/target="_blank" rel="noopener noreferrer"/);
    assert.equal(f.opened.filter(e=>e==='popup').length,2);
  }
});

test('a proxy timeout falls back to short status posts for the original attempt',async()=>{
  const bodies=[];
  const f=loginDrawer({provider:'codex',afterStart:async(path,body)=>{
    bodies.push(body);
    if(bodies.length===1)throw Object.assign(new Error('timeout'),{status:504});
    return {phase:'done',account:'connected'};
  }});
  await f.drawer.events['login-codex']();
  await new Promise(resolve=>setImmediate(resolve));
  await f.timers.pop()();
  assert.equal(bodies.length,2);
  assert.equal(bodies[0].wait,true);
  assert.equal(bodies[1].wait,undefined);
  assert.equal(bodies[1].state,bodies[0].state);
  assert.deepEqual(f.revealed,['connected']);
});

test('OpenRouter cancellation that loses to commit recovers the one receipt and refreshes the account',async()=>{
  let resolve, polls=0;
  const first=new Promise(r=>{resolve=r;});
  const f=loginDrawer({admin:true,provider:'openrouter',afterStart:async path=>{
    if(path==='login/cancel') throw Object.assign(new Error('key warning'),{status:409,
      body:{code:'provider_key_unconfirmed',saving:true}});
    if(++polls===1) return first;
    return {phase:'done',account:'connected'};
  }});
  await f.drawer.events['login-openrouter']();
  f.drawer.events.cancel();
  await new Promise(r=>setImmediate(r));
  resolve({phase:'done',account:'connected'});
  await new Promise(r=>setImmediate(r));
  assert.deepEqual(f.calls,['login/start','login/status','login/cancel','login/status','reload']);
  assert.deepEqual(f.revealed,['connected']);
});
