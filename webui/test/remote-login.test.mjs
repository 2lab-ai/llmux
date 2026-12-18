import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtemp, rm, writeFile, readFile } from 'node:fs/promises';
import { once } from 'node:events';
import http from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { createControl } from '../lib/control.mjs';
import { installHelper } from './fixtures/remote-login.mjs';

async function setup(t, options = {}) {
  const dir = await mkdtemp(join(tmpdir(),'webui-login-'));
  const helper = join(dir,'login');
  const configPath = join(dir,'config.json');
  await installHelper(helper);
  const calls = [];
  let keyRequest;
  const server = http.createServer(async (req,res) => {
    calls.push(req.url);
    if (req.url === '/llmux/add-account') {
      let raw='';
      for await (const chunk of req) raw+=chunk;
      keyRequest=JSON.parse(raw);
      res.writeHead(200).end(JSON.stringify({ok:true,name:'sample',type:'apikey',added:true}));
      return;
    }
    if (req.url === '/llmux/dashboard') await delay(10);
    const body = {
      '/llmux/dashboard': {accounts:[],pools:[]},
      '/llmux/keys': {keys:[],guarded_writes:options.guarded !== false},
      '/llmux/status': {default_pools:[]},
      '/llmux/login/start': {ok:true,state:'desktop',provider:'codex'}
    }[req.url];
    res.writeHead(body ? 200 : 404).end(JSON.stringify(body || {}));
  });
  server.listen(0,'127.0.0.1');
  await once(server,'listening');
  t.after(async () => {
    server.closeAllConnections();
    server.close();
    await rm(dir,{recursive:true,force:true});
  });
  const mode = value => writeFile(configPath,JSON.stringify({mode:value}));
  await mode('ok');
  const control = createControl({
    daemon:'http://127.0.0.1:' + server.address().port, configPath, adminKey:()=>'PRIVATE-admin',
    loginHelper:helper, ...options
  });
  const post = (action,body,options = {}) => control({action:'login/' + action, method:'POST', role:'account_manager',
    sessionId:'one', revision:1, authorizeLogin:async () => true, body,...options});
  const start = (provider = 'codex',options) => post('start',{provider},options);
  return {start,post,mode,approve:provider=>writeFile(configPath+'.approved',provider),control,calls,exchanged:()=>readFile(configPath + '.exchanged','utf8'),keyRequest:()=>keyRequest,committed:()=>readFile(configPath + '.committed','utf8')};
}

const callback = 'http://localhost:1455/auth/callback?code=PRIVATE&state=' + 'S'.repeat(43);
async function denied(result, status) {
  await assert.rejects(result, err => {
    if (status) assert.equal(err.status,status);
    assert.ok(err.publicBody?.code);
    assert.doesNotMatch(JSON.stringify(err), /PRIVATE/);
    return true;
  });
}

test('browser handoff is scoped, single-use, has no desktop fallback and never exposes the verifier', async t => {
  const f = await setup(t);
  assert.equal((await f.control({role:'account_manager',method:'GET',action:''})).remote_login,true);
  process.env.LLMUX_TEST_SENTINEL = 'PRIVATE';
  t.after(() => { delete process.env.LLMUX_TEST_SENTINEL; });
  const start = await f.start();
  assert.equal(start.provider,'codex');
  assert.equal(start.ok,true);
  assert.match(start.state,/^[\w-]{32,}$/);
  const {state} = start;
  assert.notEqual(state,new URL(start.authorize_url).searchParams.get('state'));
  assert.doesNotMatch(JSON.stringify(start), /PRIVATE|verifier/);
  await denied(f.post('complete',{state,callback},{sessionId:'two'}),403);
  await denied(f.post('cancel',{state},{sessionId:'two'}),403);
  await denied(f.post('complete',{state,callback},{role:'member'}),403);
  await denied(f.post('complete',{state,callback,daemon:'localhost'}),400);
  await denied(f.post('complete',{state,callback:'PRIVATE\ncommit'}),400);
  let checks = 0;
  const done = await f.post('complete',{state,callback},{authorizeLogin:async () => { checks++; return true; }});
  assert.deepEqual(done,{phase:'done',account:'kept-label'});
  assert.equal(checks,1);
  assert.equal(await f.committed(),'codex');
  assert.deepEqual(await f.post('complete',{state,callback}),done);
  assert.deepEqual(await f.post('status',{state}),done);
  await denied(f.post('status',{state},{sessionId:'two'}),403);
  assert.equal(await f.committed(),'codex');
  const future = Date.now() + 31000;
  t.mock.method(Date,'now',()=>future);
  await denied(f.post('status',{state}),410);
  assert.ok(f.calls.every(path=>!path.includes('login')));
});

test('Grok exposes only a device link and user code, registration waits for an authorized poll', async t => {
  const f = await setup(t);
  const {state,authorize_url} = await f.start('grok');
  assert.equal(authorize_url,undefined);
  assert.deepEqual(await f.post('status',{state}),{phase:'pending',verification_uri:'https://accounts.x.ai/device',user_code:'ABCD-1234'});
  await denied(f.post('complete',{state,callback}),400);
  await delay(160);
  await assert.rejects(f.committed(),{code:'ENOENT'});
  await denied(f.post('status',{state},{sessionId:'two'}),403);
  assert.deepEqual(await f.post('status',{state}),{phase:'done',account:'kept-label'});
  assert.deepEqual(f.calls,['/llmux/keys']);
});

test('role and grant changes invalidate pending logins and OpenRouter is admin only', async t => {
  const f = await setup(t);
  await denied(f.start('openrouter'),403);
  const admin = {role:'admin'};
  const {state} = await f.start('openrouter',admin);
  await denied(f.post('complete',{state,callback}),403);
  await denied(f.post('complete',{state,callback},admin),410);
  const second = await f.start();
  await denied(f.post('complete',{state:second.state,callback},{revision:3}),403);
  const third = await f.start();
  await denied(f.post('complete',{state:third.state,callback},{authorizeLogin:async () => false}),403);
  await assert.rejects(f.committed(),{code:'ENOENT'});
});

test('cancellation wins while authorization is being rechecked and a callback can never run twice', async t => {
  const f = await setup(t);
  const {state} = await f.start();
  let unblock, signal;
  const entered = new Promise(resolve=>{signal=resolve;});
  const paused = new Promise(resolve=>{unblock=resolve;});
  const attempt = f.post('complete',{state,callback},{authorizeLogin:() => {signal();return paused;}});
  await Promise.race([entered,attempt]);
  await denied(f.post('complete',{state,callback}),409);
  assert.deepEqual(await f.post('cancel',{state}),{ok:true,cancelled:true});
  unblock(true);
  await denied(attempt,410);
  await denied(f.post('complete',{state,callback}),410);
  await assert.rejects(f.committed(),{code:'ENOENT'});
});

test('malformed, unsafe, missing or timing-out helpers cannot open the daemon browser', async t => {
  const f = await setup(t);
  for (const mode of ['code','missing','bad','flood','evil','leak','echo','error','early']) {
    await f.mode(mode);
    await denied(f.start());
  }
  assert.deepEqual(f.calls,[]);
  const stalled = await setup(t,{loginTimeoutMs:150});
  await stalled.mode('hang');
  await denied(stalled.start());
  for (const options of [{loginHelper:'/missing/webui-login'}, {loginHelper:'relative'}, {daemon:'https://127.0.0.1@host.example'}]) {
    const failed = await setup(t,options);
    await denied(failed.start(),503);
    assert.deepEqual(failed.calls,[]);
  }
});

test('expired jobs and credential-shaped replies never report a successful login', async t => {
  const f = await setup(t);
  const {state} = await f.start();
  const future = Date.now() + 300001;
  t.mock.method(Date,'now',()=>future);
  await denied(f.post('complete',{state,callback}),410);
  await f.mode('token');
  const next = await f.start();
  await denied(f.post('complete',{state:next.state,callback}));
});

test('pending remote login can only be replaced explicitly in its own session before commit', async t => {
  const f = await setup(t,{loginTimeoutMs:20000});
  const {state} = await f.start();
  await assert.rejects(f.start(),err=>err.status===409 && err.publicBody?.code==='login_pending');
  await denied(f.post('start',{provider:'codex',replace:false}),400);
  await denied(f.post('start',{provider:'codex',replace:true},{sessionId:'two'}),409);
  const next = await f.post('start',{provider:'grok',replace:true});
  assert.notEqual(next.state,state);
  await denied(f.post('complete',{state,callback}),410);
  assert.deepEqual(await f.post('cancel',{state:next.state}),{ok:true,cancelled:true});
  await assert.rejects(f.committed(),{code:'ENOENT'});

  const desktop = await setup(t,{loginHelper:null});
  await denied(desktop.post('start',{provider:'codex',replace:true}),503);
  await denied(desktop.post('start',{provider:'codex',replace:true},{role:'admin'}),400);
  assert.deepEqual(desktop.calls,[]);
});

test('replacement cannot interrupt registration once the helper receives commit', async t => {
  const f = await setup(t,{loginTimeoutMs:20000});
  await f.mode('slow');
  const {state} = await f.start();
  const attempt = f.post('complete',{state,callback});
  for (let i=0;i<100 && !await f.committed().catch(()=>false);i++) await delay(10);
  assert.equal(await f.committed(),'codex');
  const result = await Promise.allSettled([f.post('start',{provider:'codex',replace:true}),attempt]);
  assert.deepEqual(result[1].value,{phase:'done',account:'kept-label'});
  assert.equal(result[0].reason.status,409);
  assert.equal(result[0].reason.publicBody.code,'busy');
});

test('Grok denial and unexpected transport exit are sanitized terminal outcomes visible once only to their owner', async t => {
  const f = await setup(t,{loginTimeoutMs:20000});
  for (const mode of ['denied','disconnect']) {
    await f.mode(mode);
    const {state} = await f.start('grok');
    await delay(100);
    await denied(f.post('status',{state},{sessionId:'two'}),403);
    await denied(f.post('complete',{state,callback}),400);
    const result = await f.post('status',{state});
    assert.equal(result.phase,'error');
    assert.equal(typeof result.error,'string');
    assert.doesNotMatch(JSON.stringify(result),/PRIVATE|ABCD|expired/);
    await denied(f.post('status',{state}),410);
  }
  await assert.rejects(f.committed(),{code:'ENOENT'});
});

test('web API key creation is always create-only, including after a slow dashboard read', async t => {
  const f = await setup(t);
  const payload = {name:'sample',api_key:'PRIVATE-key'};
  const post = (body,role) => f.control({action:'add-account',method:'POST',role,body,sessionId:'one'});
  await denied(post(payload,'account_manager'),403);
  await denied(post({...payload,create_only:false},'admin'),400);
  assert.deepEqual(f.calls,[]);
  assert.deepEqual(await post(payload,'admin'),{ok:true,type:'apikey',added:true,name:'sample'});
  const wire=f.keyRequest();
  assert.match(wire.name,/^sample~[A-Za-z0-9_-]{22}$/);
  assert.deepEqual(wire,{...payload,name:wire.name,web_login_name:'sample',create_only:true});
});

test('the helper receives no commit permission on an unguarded daemon',async t=>{
  const f=await setup(t,{guarded:false});
  const {state}=await f.start();
  await denied(f.post('complete',{state,callback}),503);
  await assert.rejects(f.committed(),{code:'ENOENT'});
});

test('OpenRouter must be authorized before minting and again before registration',async t=>{
  const f=await setup(t);
  const admin={role:'admin'};
  const deniedJob=await f.start('openrouter',admin);
  await denied(f.post('complete',{state:deniedJob.state,callback},{...admin,authorizeLogin:async()=>false}),403);
  await assert.rejects(f.exchanged(),{code:'ENOENT'});
  const allowed=await f.start('openrouter',admin);
  let checks=0;
  const done=await f.post('complete',{state:allowed.state,callback},{...admin,authorizeLogin:async()=>{checks++;return true;}});
  assert.equal(checks,2);
  assert.equal(done.phase,'done');
  assert.equal(await f.exchanged(),'openrouter');
  assert.equal(await f.committed(),'openrouter');
});

test('Claude browser start is unsupported before helper launch or job creation',async t=>{
  const dir=await mkdtemp(join(tmpdir(),'webui-unsupported-'));
  t.after(()=>rm(dir,{recursive:true,force:true}));
  const helper=join(dir,'helper'),launched=join(dir,'launched');
  await writeFile(helper,'#!'+process.execPath+'\nrequire("node:fs").writeFileSync('+JSON.stringify(launched)+',"started");\n',{mode:0o700});
  for(const publicOrigin of ['https://dash.example.test','']) {
    const f=await setup(t,{loginHelper:helper,publicOrigin});
    for(const role of ['account_manager','admin']) for(const replace of [false,true]) {
      await assert.rejects(f.post('start',{provider:'claude',flow:'browser',...(replace?{replace:true}:{})},{role}),
        err=>err.status===422 && err.publicBody?.code==='unsupported');
    }
    await assert.rejects(readFile(launched),{code:'ENOENT'});
    assert.ok(f.calls.every(path=>path==='/llmux/keys'),'no daemon mutation');
  }
});

for(const provider of ['gemini','codex','grok']) test('unsupported Claude browser replacement preserves pending '+provider,async t=>{
  const f=await setup(t,{publicOrigin:'https://dash.example.test',loginTimeoutMs:2000});
  await f.mode('approval');
  const a=await f.post('start',{provider,flow:provider==='gemini'?'browser':'device'});
  for(const replace of [false,true]) {
    await assert.rejects(f.post('start',{provider:'claude',flow:'browser',...(replace?{replace:true}:{})}),
      err=>err.status===422 && err.publicBody?.code==='unsupported');
    assert.equal((await f.post('status',{state:a.state})).phase,'pending');
  }
  if(provider==='gemini')await f.control.returnBrowser(googleReturn(a),{sessionId:'one',revision:1,role:'account_manager'});
  else await f.approve(provider);
  assert.equal((await f.post('status',{state:a.state,wait:true})).phase,'done');
  assert.equal(await f.committed(),provider);
});

const authState = start => new URL(start.authorize_url).searchParams.get('state');
const claudeReply = start => ({state:start.state,code:'PRIVATE_MARKER#'+authState(start)});
const googleReturn = start => new URL('https://dash.example.test/oauth/gemini?code=PRIVATE_MARKER&state='+authState(start));

test('Claude explicit code API keeps its official callback, matching code and fresh grant',async t=>{
  const f=await setup(t,{publicOrigin:'https://dash.example.test'});
  const begin=()=>f.post('start',{provider:'claude',flow:'code'});
  const a=await begin();
  assert.equal(a.flow,'code');
  const url=new URL(a.authorize_url);
  assert.equal(url.searchParams.get('redirect_uri'),'https://platform.claude.com/oauth/code/callback');
  const ownerState=url.searchParams.get('state');
  assert.notEqual(ownerState,a.state);
  const reply={state:a.state,code:'PRIVATE_MARKER#'+ownerState};
  assert.deepEqual(await f.post('status',{state:a.state}),{phase:'pending'});
  await denied(f.post('code',reply,{sessionId:'other'}),403);
  await denied(f.post('code',reply,{role:'member'}),403);
  for(const code of [reply.code+'x','PRIVATE_MARKER',callback,'X#'+ownerState,'PRIVATE_MARKER#'+'Q'.repeat(43)]) {
    await denied(f.post('code',{state:a.state,code}),400);
  }
  await denied(f.post('complete',{state:a.state,callback}),400);
  await assert.rejects(f.committed(),{code:'ENOENT'});
  let count=0;
  const result=await f.post('code',reply,{authorizeLogin:async()=>{count++;return true;}});
  assert.deepEqual(result,{phase:'done',account:'kept-label'});
  assert.equal(count,1);
  assert.equal(await f.committed(),'claude');
  assert.deepEqual(await f.post('status',{state:a.state}),result);
  const b=await begin();
  await denied(f.post('code',{...reply,state:b.state}),400);
  await denied(f.post('code',claudeReply(b),{authorizeLogin:async()=>false}),403);
  await denied(f.post('code',{...reply,state:b.state}),410);
  await f.mode('forged');
  await denied(begin());
});

test('Google requires the matching web origin, single-use session and exact state',async t=>{
  const publicOrigin='https://dash.example.test';
  const f=await setup(t,{publicOrigin});
  const begin=()=>f.post('start',{provider:'gemini',flow:'browser'});
  const a=await begin();
  const auth=new URL(a.authorize_url);
  assert.equal(auth.searchParams.get('redirect_uri'),publicOrigin+'/oauth/gemini');
  const url=googleReturn(a);
  const actor={sessionId:'one',revision:1,role:'account_manager'};
  await denied(f.control.returnBrowser(url,{...actor,sessionId:'two'}),403);
  await denied(f.control.returnBrowser(new URL(url+'&state=other'),actor),400);
  await denied(f.control.returnBrowser(new URL(url.href.replace(authState(a),'X'.repeat(43))),actor));
  await f.control.returnBrowser(url,actor);
  await denied(f.control.returnBrowser(url,actor),410);
  await assert.rejects(f.committed(),{code:'ENOENT'});
  await denied(f.post('status',{state:a.state},{revision:7}),403);
  await assert.rejects(f.committed(),{code:'ENOENT'});
  const b=await begin();
  assert.notEqual(authState(a),authState(b));
  await denied(f.control.returnBrowser(url,actor),410);
  await f.control.returnBrowser(googleReturn(b),actor);
  assert.equal((await f.post('status',{state:b.state})).phase,'done');
  assert.equal(await f.committed(),'gemini');
  const c=await begin();
  await f.post('cancel',{state:c.state});
  await denied(f.control.returnBrowser(googleReturn(c),actor),410);
  const d=await begin();
  const now=Date.now()+350000;
  t.mock.method(Date,'now',()=>now);
  await denied(f.control.returnBrowser(googleReturn(d),actor),410);
});

test('Codex device flow shows the approval page, keeps all tokens private and waits for an authorized status read',async t=>{
  const f=await setup(t);
  const a=await f.post('start',{provider:'codex',flow:'device'});
  assert.equal(a.flow,'device');
  assert.equal(a.verification_uri,'https://auth.openai.com/codex/device');
  assert.equal(a.user_code,'ABCD-1234');
  assert.doesNotMatch(JSON.stringify(a),/PRIVATE|device_auth_id|verifier/);
  await delay(160);
  await assert.rejects(f.committed(),{code:'ENOENT'});
  await denied(f.post('status',{state:a.state},{sessionId:'two'}),403);
  assert.equal((await f.post('status',{state:a.state})).phase,'done');
  assert.equal(await f.committed(),'codex');
  await denied(f.post('start',{provider:'claude',flow:'device'}),400);
});

test('OpenRouter returns to the authenticated origin and cannot skip grant checks or inject another callback',async t=>{
  const f=await setup(t,{publicOrigin:'https://dash.example.test'});
  const admin={role:'admin'};
  const a=await f.post('start',{provider:'openrouter',flow:'browser'},admin);
  const callbackURL=new URL(new URL(a.authorize_url).searchParams.get('callback_url'));
  assert.equal(callbackURL.origin,'https://dash.example.test');
  assert.match(callbackURL.pathname,/^\/oauth\/openrouter\/[\w-]{43}$/);
  const path=callbackURL.pathname;
  const url=new URL(callbackURL+'?code=PRIVATE_MARKER');
  const actor={sessionId:'one',revision:1,role:'admin'};
  await denied(f.control.returnBrowser(url,{...actor,sessionId:'two'}),403);
  await denied(f.control.returnBrowser(new URL(path+'?code=n','https://bad.example'),actor),403);
  await f.control.returnBrowser(url,actor);
  await denied(f.control.returnBrowser(url,actor),410);
  await assert.rejects(f.committed(),{code:'ENOENT'});
  let checks=0;
  assert.equal((await f.post('status',{state:a.state},{...admin,authorizeLogin:async()=>{checks++;return true;}})).phase,'done');
  assert.equal(checks,2);
  assert.equal(await f.committed(),'openrouter');
});

test('approval immediately before expiry gets the full commit window and one reusable receipt',async t=>{
  const f=await setup(t,{loginTimeoutMs:6000});
  await f.mode('slow');
  t.mock.timers.enable({apis:['Date','setTimeout'],now:Date.now()});
  const start=await f.post('start',{provider:'claude',flow:'code'});
  const {state}=start;
  const completion=f.post('code',claudeReply(start),{authorizeLogin:async()=>{t.mock.timers.tick(4600);return true;}});
  for(let i=0;i<100&&!await f.committed().catch(()=>false);i++)await delay(10);
  assert.equal(await f.committed(),'claude');
  t.mock.timers.tick(2900);
  const receipt=await completion;
  assert.deepEqual(receipt,{phase:'done',account:'kept-label'});
  assert.deepEqual(await f.post('status',{state}),receipt);
  assert.deepEqual(await f.post('cancel',{state}),{ok:true,cancelled:false});
});

test('a denied browser authorization ends the job with no exchange or registration',async t=>{
  const f=await setup(t,{publicOrigin:'https://dash.example.test'});
  const actor={role:'admin',sessionId:'one',revision:1};
  const a=await f.post('start',{provider:'openrouter',flow:'browser'},actor);
  const deniedURL=new URL(new URL(a.authorize_url).searchParams.get('callback_url')+'?error=access_denied');
  assert.equal(await f.control.returnBrowser(deniedURL,actor),false);
  await denied(f.control.returnBrowser(deniedURL,actor),410);
  assert.equal((await f.post('status',{state:a.state},actor)).phase,'error');
  await assert.rejects(f.committed(),{code:'ENOENT'});
  await assert.rejects(f.exchanged(),{code:'ENOENT'});
});

for(const mode of ['uncertain','drop-receipt']) test('uncertain registration never writes twice · '+mode,async t=>{
  const f=await setup(t);
  await f.mode(mode);
  const start=await f.post('start',{provider:'claude',flow:'code'});
  const {state}=start;
  const submit=()=>f.post('code',claudeReply(start));
  await assert.rejects(submit(),err=>err.status===502 && err.publicBody?.code==='registration_uncertain');
  assert.equal(await f.committed(),'claude');
  await denied(submit(),410);
  assert.deepEqual(f.calls,['/llmux/keys']);
});

test('a matched malformed return fails in the drawer, without letting another session cancel',async t=>{
  const f=await setup(t,{publicOrigin:'https://dash.example.test'});
  const actor={role:'account_manager',sessionId:'one',revision:1};
  for(const extra of ['&code=duplicate','&access_token=bad','']) {
    const a=await f.post('start',{provider:'gemini',flow:'browser'});
    const url=new URL(googleReturn(a)+extra);
    if (!extra) url.searchParams.delete('code');
    await denied(f.control.returnBrowser(url,{...actor,sessionId:'two'}),403);
    await denied(f.control.returnBrowser(url,actor),400);
    assert.equal((await f.post('status',{state:a.state})).phase,'error');
    await denied(f.control.returnBrowser(googleReturn(a),actor),410);
  }
  await assert.rejects(f.committed(),{code:'ENOENT'});
});

test('a timely authenticated HTTPS return can reach the next authorized poll',async t=>{
  const f=await setup(t,{publicOrigin:'https://dash.example.test',loginTimeoutMs:6000});
  const actor={role:'account_manager',sessionId:'one',revision:1};
  t.mock.timers.enable({apis:['Date','setTimeout'],now:Date.now()});
  const a=await f.post('start',{provider:'gemini',flow:'browser'});
  t.mock.timers.tick(4800);
  await f.control.returnBrowser(googleReturn(a),actor);
  t.mock.timers.tick(3000);
  assert.equal((await f.post('status',{state:a.state})).phase,'done');
  assert.equal(await f.committed(),'gemini');
});

test('losing permission after an OpenRouter exchange denies the write and warns of a possible unused key',async t=>{
  const f=await setup(t,{publicOrigin:'https://dash.example.test'});
  const actor={role:'admin',sessionId:'one',revision:1};
  const a=await f.post('start',{provider:'openrouter',flow:'browser'},actor);
  const link=new URL(a.authorize_url).searchParams.get('callback_url');
  await f.control.returnBrowser(new URL(link+'?code=PRIVATE_MARKER'),actor);
  let checks=0;
  await assert.rejects(f.post('status',{state:a.state},{...actor,authorizeLogin:async()=>++checks===1}),
    err=>err.status===403 && err.publicBody?.code==='provider_key_unconfirmed');
  assert.equal(checks,2);
  assert.equal(await f.exchanged(),'openrouter');
  await assert.rejects(f.committed(),{code:'ENOENT'});
});

test('legacy clients retain their error when the registration receipt is uncertain',async t=>{
  const f=await setup(t);
  await f.mode('uncertain');
  const {state}=await f.start();
  await assert.rejects(f.post('complete',{state,callback}),err=>err.status===502 && err.publicBody?.code==='invalid_response');
});

test('return support requires a configured canonical HTTPS origin',async t=>{
  for(const [publicOrigin,enabled] of [['',false],['http://dash.example.test',false],['https://dash.example.test',true]]){
    const f=await setup(t,{publicOrigin});
    const view=await f.control({role:'account_manager',method:'GET',action:''});
    assert.equal(view.browser_login,enabled);
    assert.equal(view.remote_login,true);
  }
});

test('legacy OpenRouter preserves exchange and registration errors and cancellation after commit',async t=>{
  const f=await setup(t);
  const admin={role:'admin'};
  const attempt=async mode=>{
    await f.mode(mode);
    const {state}=await f.start('openrouter',admin);
    return {state,post:()=>f.post('complete',{state,callback},admin)};
  };
  for (const [mode,status,code] of [['exchange-error',410,'login_failed'],['duplicate',409,'duplicate'],['uncertain',502,'invalid_response']]){
    const a=await attempt(mode);
    await assert.rejects(a.post(),err=>err.status===status && err.publicBody?.code===code);
  }
  const slow=await setup(t);
  await slow.mode('slow');
  const {state}=await slow.start('openrouter',admin);
  const final=slow.post('complete',{state,callback},admin);
  for(let i=0;i<100&&!await slow.committed().catch(()=>false);i++)await delay(10);
  assert.equal(await slow.committed(),'openrouter');
  assert.deepEqual(await slow.post('cancel',{state},admin),{ok:true,cancelled:false});
  assert.equal((await final).phase,'done');
});

test('OpenRouter cancellation after exchange warns, stops registration, and preserves actionable errors',async t=>{
  const f=await setup(t,{publicOrigin:'https://dash.example.test'});
  const actor={role:'admin',sessionId:'one',revision:1};
  const begin=async mode=>{
    await f.mode(mode);
    const a=await f.post('start',{provider:'openrouter',flow:'browser'},actor);
    const url=new URL(new URL(a.authorize_url).searchParams.get('callback_url')+'?code=PRIVATE_MARKER');
    await f.control.returnBrowser(url,actor);
    return {state:a.state};
  };
  const a=await begin('hold-exchange');
  const warning=err=>err.status===409 && err.publicBody?.code==='provider_key_unconfirmed';
  const pending=assert.rejects(f.post('status',a,actor),warning);
  for(let i=0;i<100&&!await f.exchanged().catch(()=>false);i++)await delay(10);
  assert.equal(await f.exchanged(),'openrouter');
  await assert.rejects(f.post('cancel',a,actor),warning);
  await pending;
  await assert.rejects(f.committed(),{code:'ENOENT'});
  for(const [mode,status] of [['provider_changed',412],['duplicate',409]]){
    const b=await begin(mode);
    await assert.rejects(f.post('status',b,actor),err=>err.status===status &&
      err.publicBody?.code===mode && err.publicBody.check_provider_key===true);
  }
});

test('Claude code validation depends on the login state, independently of the daemon secret',async t=>{
  const f=await setup(t,{adminKey:()=>'PRIVATE_MARKER'});
  const a=await f.post('start',{provider:'claude',flow:'code'});
  assert.equal((await f.post('code',claudeReply(a))).phase,'done');
  assert.equal(await f.committed(),'claude');
});

test('one waiting device request completes after provider approval without another browser action',{timeout:6000},async t=>{
  const f=await setup(t);
  await f.mode('approval');
  const {state}=await f.post('start',{provider:'codex',flow:'device'});
  const pending=f.post('status',{state,wait:true});
  const second=f.post('status',{state,wait:true});
  await denied(second,409);
  await assert.rejects(f.committed(),{code:'ENOENT'});
  await f.approve('codex');
  const receipt=await pending;
  assert.equal(receipt.phase,'done');
  assert.deepEqual(await f.post('status',{state}),receipt);
  assert.equal(await f.committed(),'codex');
  assert.deepEqual(f.calls,['/llmux/keys']);
});

test('cancelling an outstanding wait wakes it without writing or waiting for the provider',{timeout:6000},async t=>{
  const f=await setup(t);
  await f.mode('approval');
  const {state}=await f.post('start',{provider:'grok',flow:'device'});
  const stopped=denied(f.post('status',{state,wait:true}),410);
  assert.equal((await f.post('cancel',{state})).cancelled,true);
  await stopped;
  await assert.rejects(f.committed(),{code:'ENOENT'});
});

test('one status wait still checks the active grant before a device write',async t=>{
  const f=await setup(t);
  await f.mode('approval');
  const {state}=await f.post('start',{provider:'grok',flow:'device'});
  let checks=0;
  const blocked=denied(f.post('status',{state,wait:true},{authorizeLogin:async()=>{checks++;return false;}}),403);
  await f.approve('grok');
  await blocked;
  assert.equal(checks,1);
  await assert.rejects(f.committed(),{code:'ENOENT'});
});

test('an HTTPS approval only wakes its own waiting status request and is not reusable',{timeout:6000},async t=>{
  const f=await setup(t,{publicOrigin:'https://dash.example.test'});
  const actor={role:'account_manager',sessionId:'one',revision:1};
  const a=await f.post('start',{provider:'gemini',flow:'browser'});
  const pending=f.post('status',{state:a.state,wait:true});
  const url=googleReturn(a);
  await denied(f.control.returnBrowser(url,{...actor,revision:2}),403);
  await assert.rejects(f.committed(),{code:'ENOENT'});
  await f.control.returnBrowser(url,actor);
  assert.equal((await pending).phase,'done');
  await denied(f.control.returnBrowser(url,actor),410);
  assert.equal(await f.committed(),'gemini');
});

test('a bounded wait returns pending and releases its slot, and cannot extend or authorize a job',async t=>{
  const f=await setup(t,{loginWaitMs:70});
  await f.mode('approval');
  const {state}=await f.post('start',{provider:'grok',flow:'device'});
  await denied(f.post('status',{state,wait:false}),400);
  await denied(f.post('status',{state,wait:600000}),400);
  await denied(f.post('status',{state,wait:true},{sessionId:'different'}),403);
  for(let n=0;n<2;n++) assert.equal((await f.post('status',{state,wait:true})).phase,'pending');
  await f.post('cancel',{state});
  await assert.rejects(f.committed(),{code:'ENOENT'});
});

test('a pending wait can never renew an unapproved challenge',async t=>{
  const f=await setup(t,{loginTimeoutMs:10000,loginWaitMs:3500});
  await f.mode('approval');
  t.mock.timers.enable({apis:['Date','setTimeout'],now:Date.now()});
  const {state}=await f.post('start',{provider:'codex',flow:'device'});
  for(let n=0;n<2;n++){
    const p=f.post('status',{state,wait:true});
    await new Promise(resolve=>setImmediate(resolve));
    t.mock.timers.tick(3500);
    assert.equal((await p).phase,'pending');
  }
  const last=denied(f.post('status',{state,wait:true}),410);
  await new Promise(resolve=>setImmediate(resolve));
  t.mock.timers.tick(3001);
  await last;
  await denied(f.post('status',{state}),410);
  await assert.rejects(f.committed(),{code:'ENOENT'});
});

test('cancellation during OpenRouter registration warns until a saved receipt is available',async t=>{
  const f=await setup(t,{publicOrigin:'https://dash.example.test'});
  const actor={role:'admin',sessionId:'one',revision:1};
  await f.mode('slow');
  const a=await f.post('start',{provider:'openrouter',flow:'browser'},actor);
  const url=new URL(new URL(a.authorize_url).searchParams.get('callback_url')+'?code=PRIVATE_MARKER');
  await f.control.returnBrowser(url,actor);
  const body={state:a.state};
  const finish=f.post('status',body,actor);
  for(let n=0;n<100&&!await f.committed().catch(()=>false);n++) await delay(10);
  assert.equal(await f.committed(),'openrouter');
  const cancellation=f.post('cancel',body,actor);
  await assert.rejects(cancellation,err=>err.status===409 && err.publicBody?.code==='provider_key_unconfirmed' && err.publicBody.saving===true);
  const result=await finish;
  assert.equal(result.phase,'done');
  assert.deepEqual(await f.post('status',body,actor),result);
  assert.equal((await f.post('cancel',body,actor)).cancelled,false);
});

test('a disconnect during the final identity lookup leaves the approval for a live request',{timeout:6000},async t=>{
  const f=await setup(t);
  await f.mode('approval');
  const {state}=await f.post('start',{provider:'codex',flow:'device'});
  const abort=new AbortController();
  const blocked=denied(f.post('status',{state,wait:true},{
    signal:abort.signal,authorizeWrite:async()=>{abort.abort();return true;}
  }),410);
  await f.approve('codex');
  await blocked;
  await assert.rejects(f.committed(),{code:'ENOENT'});
  assert.equal((await f.post('status',{state})).phase,'done');
  assert.equal(await f.committed(),'codex');
});

test('a timely device grant outlives its original timeout during identity lookup',{timeout:6000},async t=>{
  const f=await setup(t,{loginTimeoutMs:10000});
  await f.mode('approval');
  t.mock.timers.enable({apis:['Date','setTimeout'],now:Date.now()});
  const {state}=await f.post('start',{provider:'codex',flow:'device'});
  t.mock.timers.tick(9500);
  let calls=0;
  const pending=f.post('status',{state,wait:true},{authorizeWrite:async()=>{
    calls++;
    t.mock.timers.tick(1500);
    return true;
  }});
  await f.approve('codex');
  assert.equal((await pending).phase,'done');
  assert.equal(calls,1);
  assert.equal(await f.committed(),'codex');
});


const browserActor={sessionId:'one',role:'account_manager',revision:1};

test('supported hosted browser approval returns directly to the console and commits once through the current session',async t=>{
  const f=await setup(t,{publicOrigin:'https://dash.example.test'});
  await f.mode('approval');
  const a=await f.post('start',{provider:'gemini',flow:'browser'});
  assert.equal(a.flow,'browser');
  assert.equal(a.islands_url,undefined);
  const authorize=new URL(a.authorize_url);
  assert.equal(authorize.origin,'https://accounts.google.com');
  assert.equal(authorize.searchParams.get('redirect_uri'),'https://dash.example.test/oauth/gemini');
  assert.notEqual(authState(a),a.state);
  assert.deepEqual(await f.post('status',{state:a.state}),{phase:'pending'});
  await denied(f.control.returnBrowser(googleReturn(a),{...browserActor,sessionId:'other'}),403);
  await denied(f.control.returnBrowser(new URL(googleReturn(a)+'&state=other'),browserActor),400);
  await denied(f.control.returnBrowser(new URL(googleReturn(a).href.replace(authState(a),'X'.repeat(43))),browserActor),410);
  assert.equal(await f.control.returnBrowser(googleReturn(a),browserActor),true);
  await denied(f.control.returnBrowser(googleReturn(a),browserActor),410);
  await assert.rejects(f.committed(),{code:'ENOENT'});
  await denied(f.post('status',{state:a.state},{sessionId:'other'}),403);
  let checks=0;
  const done=await f.post('status',{state:a.state},{authorizeLogin:async()=>{checks++;return true;}});
  assert.deepEqual(done,{phase:'done',account:'kept-label'});
  assert.deepEqual(await f.post('status',{state:a.state}),done);
  assert.equal(checks,1);
  assert.equal(await f.committed(),'gemini');
});

test('supported hosted browser callbacks cannot outlive cancellation or current grant checks',async t=>{
  const f=await setup(t,{publicOrigin:'https://dash.example.test'});
  const begin=()=>f.post('start',{provider:'gemini',flow:'browser'});
  const a=await begin();
  await f.post('cancel',{state:a.state});
  await denied(f.control.returnBrowser(googleReturn(a),browserActor),410);
  const b=await begin();
  await f.control.returnBrowser(googleReturn(b),browserActor);
  await denied(f.post('status',{state:b.state},{revision:2}),403);
  await denied(f.post('status',{state:b.state}),410);
  const c=await begin();
  await f.control.returnBrowser(googleReturn(c),browserActor);
  await denied(f.post('status',{state:c.state},{authorizeLogin:async()=>false}),403);
  await assert.rejects(f.committed(),{code:'ENOENT'});
  await denied(f.post('status',{state:c.state}),410);
  const d=await begin();
  const future=Date.now()+300001;
  t.mock.method(Date,'now',()=>future);
  await denied(f.control.returnBrowser(googleReturn(d),browserActor),410);
});

test('supported hosted browser rejects credential-shaped and duplicate callback fields and reports denial without registration',async t=>{
  const f=await setup(t,{publicOrigin:'https://dash.example.test'});
  const begin=()=>f.post('start',{provider:'gemini',flow:'browser'});
  for(const extra of ['&code=second','&access_token=PRIVATE','&code_verifier=PRIVATE']){
    const a=await begin();
    await denied(f.control.returnBrowser(new URL(googleReturn(a)+extra),browserActor),400);
    assert.equal((await f.post('status',{state:a.state})).phase,'error');
  }
  const a=await begin();
  assert.equal(await f.control.returnBrowser(new URL('https://dash.example.test/oauth/gemini?error=access_denied&state='+authState(a)),browserActor),false);
  assert.equal((await f.post('status',{state:a.state})).phase,'error');
  await assert.rejects(f.committed(),{code:'ENOENT'});
});

test('supported hosted browser receives bounded exchange grace after a valid final-second approval',async t=>{
  const f=await setup(t,{publicOrigin:'https://dash.example.test',loginTimeoutMs:10000});
  const now=Date.now();
  const a=await f.post('start',{provider:'gemini',flow:'browser'});
  let clock=now+9900;
  t.mock.method(Date,'now',()=>clock);
  await f.control.returnBrowser(googleReturn(a),browserActor);
  clock=now+10500;
  assert.deepEqual(await f.post('status',{state:a.state}),{phase:'done',account:'kept-label'});
  assert.equal(await f.committed(),'gemini');
});
