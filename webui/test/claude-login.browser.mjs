// Browser contract against the real WebUI HTTP server, SSO middleware,
// subscription UI, control handler and callback page. Only external SSO,
// daemon persistence and provider OAuth (including the helper subprocess) are
// synthetic fixtures. Claude is connected by hand with a one-time code and never
// returns to the console; supported hosted callbacks use Gemini. This does not
// prove provider redirect support or a real token exchange.
import assert from 'node:assert/strict';
import http from 'node:http';
import https from 'node:https';
import {spawn,execFileSync} from 'node:child_process';
import {once} from 'node:events';
import {mkdtemp,readFile,writeFile,rm} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {fileURLToPath} from 'node:url';
import {setTimeout as delay} from 'node:timers/promises';
import {installHelper} from './fixtures/remote-login.mjs';

const kit=await import(process.env.PLAYWRIGHT_MODULE || 'playwright');
const ui=process.env.UI_DIST || fileURLToPath(new URL('../ui-dist/',import.meta.url));
const server=fileURLToPath(new URL('../server.mjs',import.meta.url));
const limit=12000;
async function listen(service) {
  service.listen(0,'127.0.0.1');
  await once(service,'listening');
  return service.address().port;
}
async function close(service) {
  service.closeAllConnections();
  await new Promise(resolve=>service.close(resolve));
}
async function capture(page,path) {
  await page.waitForFunction(()=>[...document.querySelectorAll('ui-drawer[open]')].every(drawer=>{
    const panel=drawer.shadowRoot?.querySelector('.dr-panel');
    return panel && getComputedStyle(panel).opacity==='1' && getComputedStyle(panel).transform==='none';
  }),{timeout:5000});
  await page.screenshot({path});
}

async function exercise(engine,name,scenario) {
  const dir=await mkdtemp(join(tmpdir(),'claude-webui-browser-'));
  const config=join(dir,'config.json'),access=config+'.web-access.json',helper=join(dir,'helper');
  await writeFile(config,JSON.stringify({proxy:{api_key:'fixture-admin-key'},mode:'approval',gemini:{client_id:'fixture-client',client_secret:'fixture-secret'}}));
  await writeFile(access,JSON.stringify({version:1,revision:0,
    admins:[{email:'owner@example.test',subject:'U1'}],
    grants:[{email:'manager@example.test',subject:'U3',role:'account_manager'}]}));
  await installHelper(helper);
  const errors=[];
  let output='',child,ctx,gateway,closing=false,approved=false,callbacks=0,clipboard=0,starts=0,cancels=0,rosters=0,statusReads=0,codes=0;
  let callback,callbackStatus,claudeState;
  const saved=()=>readFile(config+'.committed','utf8').catch(()=>null);
  const service=http.createServer(async(req,res)=>{
    const path=new URL(req.url,'http://localhost').pathname;
    const json=(status,body)=>res.writeHead(status,{'content-type':'application/json'}).end(JSON.stringify(body));
    if(path==='/auth/me')return req.headers.cookie==='soma_dash_token=test-manager'
      ? json(200,{user:{slackUserId:'U3',email:'manager@example.test',name:'Tester',provider:'google'},isAdmin:false,csrfToken:'upstream-only'})
      : json(401,{});
    if(req.headers['x-api-key']!=='fixture-admin-key')return json(401,{});
    if(path==='/llmux/keys')return json(200,{keys:[],guarded_writes:true});
    if(path==='/llmux/status')return json(200,{default_pools:[]});
    if(path==='/llmux/models')return json(200,{models:[]});
    if(path==='/llmux/dashboard') {
      const rows=[{name:'initial',type:'oauth',pool:'shared',healthy:true,status:'ok',revision:'R'.repeat(43)}];
      if(await saved())rows.push({...rows[0],name:'kept-label',type:'gemini'});
      return json(200,{guarded_writes:true,accounts:rows,pools:[{name:'shared',members:rows.map(row=>row.name)}]});
    }
    errors.push('unexpected-daemon:'+path);
    return json(404,{});
  });
  const daemon='http://127.0.0.1:'+await listen(service);
  try {
    const reservation=http.createServer(),port=await listen(reservation);
    await close(reservation);
    const root='http://127.0.0.1:'+port;
    const key=join(dir,'tls.key'),cert=join(dir,'tls.crt');
    execFileSync('openssl',['req','-x509','-newkey','rsa:2048','-nodes','-keyout',key,'-out',cert,
      '-subj','/CN=localhost','-days','1'],{stdio:'ignore'});
    // A real local HTTPS proxy preserves the browser's Cookie, Origin and
    // navigation behavior. WebKit route interception omits its Cookie header,
    // so a route.fulfill bridge would not exercise the same HTTP contract.
    gateway=https.createServer({key:await readFile(key),cert:await readFile(cert)},async(req,res)=>{
      const path=new URL(req.url,'https://localhost').pathname;
      try {
        const chunks=[];
        for await(const chunk of req)chunks.push(chunk);
        const incoming=Buffer.concat(chunks);
        if(path==='/api/control/login/start') {
          starts++;
          assert.deepEqual(JSON.parse(incoming),scenario==='claude'?{provider:'claude',flow:'code'}:{provider:'gemini',flow:'browser'});
        }
        if(path==='/api/control/login/cancel')cancels++;
        if(path==='/api/control/login/status')statusReads++;
        if(path==='/api/control/login/code')codes++;
        if(path==='/api/control')rosters++;
        if(path==='/oauth/gemini') {assert.equal(approved,true);callbacks++;}
        assert.ok(!path.startsWith('/api/islands-login/'));
        const headers={...req.headers};
        for(const key of ['host','connection','content-length','accept-encoding'])delete headers[key];
        const response=await fetch(root+req.url,{method:req.method,headers,
          body:['GET','HEAD'].includes(req.method)?undefined:incoming,redirect:'manual'});
        const returned=Object.fromEntries(response.headers);
        for(const key of ['connection','content-length','content-encoding','transfer-encoding','keep-alive'])delete returned[key];
        const body=Buffer.from(await response.arrayBuffer());
        if(path==='/oauth/gemini') {
          callbackStatus=response.status;
          assert.equal(returned['cache-control'],'no-store');
          assert.match(returned['content-security-policy'],/default-src 'none'/);
          assert.doesNotMatch(body.toString(),/PRIVATE_MARKER/);
          assert.ok(!body.includes(callback.searchParams.get('state')));
        }
        res.writeHead(response.status,returned).end(body);
      } catch(error) {
        if(!closing)errors.push(path+':'+error.name);
        res.writeHead(500).end('Test proxy failure');
      }
    });
    const origin='https://127.0.0.1:'+await listen(gateway);
    child=spawn(process.execPath,[server],{env:{HOME:dir,PORT:String(port),BIND:'127.0.0.1',
      LLMUX_CONFIG:config,LLMUX_URL:daemon,UI_DIST:ui,TRANSCRIPT_ROOTS:dir,LLMUX_ACTIVITY:join(dir,'empty.jsonl'),
      LLMUX_WEBUI_ACCESS_FILE:access,LLMUX_WEBUI_LOGIN_HELPER:helper,
      AUTH:'soma',SOMA_AUTH_ME:daemon+'/auth/me',SSO_ORIGIN:daemon,PUBLIC_ORIGIN:origin}});
    await new Promise((resolve,reject)=>{
      const timer=setTimeout(()=>reject(new Error('WebUI startup timeout')),5000);
      child.stderr.on('data',data=>{output+=data;});
      child.stdout.on('data',data=>{output+=data;if(data.includes('[llmux-webui]')){clearTimeout(timer);resolve();}});
      child.once('exit',()=>{clearTimeout(timer);reject(new Error('WebUI stopped before listening'));});
    });
    ctx=await engine.newContext({ignoreHTTPSErrors:true,locale:'ko-KR',reducedMotion:'reduce',serviceWorkers:'block',viewport:{width:1320,height:874}});
    await ctx.addCookies([{name:'llmux_sso',value:'test-manager',url:origin,secure:true,httpOnly:true,sameSite:'Lax'}]);
    const tab=await ctx.newPage();
    tab.setDefaultTimeout(limit);
    ctx.on('page',page=>page.on('pageerror',error=>errors.push(error.name)));
    tab.on('pageerror',error=>errors.push(error.name));
    await ctx.exposeBinding('__clipboard',()=>{clipboard++;});
    await ctx.addInitScript(({blocked})=>{
      const open=window.open.bind(window);
      window.__loginPopupAttempts=0;
      window.open=(...args)=>{
        window.__loginPopupAttempts++;
        if(blocked && window.__loginPopupAttempts===1)return null;
        return open(...args);
      };
      if(navigator.clipboard)Object.defineProperty(navigator.clipboard,'readText',{value:async()=>{await window.__clipboard();throw new Error();}});
      addEventListener('paste',()=>window.__clipboard(),true);
    },{blocked:scenario==='blocked'});
    await ctx.route('**/*',async route=>{
      const req=route.request(),url=new URL(req.url()),path=url.pathname;
      try {
        if(url.origin===origin)return await route.continue();
        if(url.origin==='https://claude.ai' && path==='/oauth/authorize') {
          assert.equal(url.searchParams.get('redirect_uri'),'https://platform.claude.com/oauth/code/callback');
          assert.equal(url.searchParams.get('code_challenge_method'),'S256');
          claudeState=url.searchParams.get('state');
          assert.match(claudeState,/^[\w-]{43}$/);
          // The provider shows the code on its own page. It never navigates to the console.
          return await route.fulfill({contentType:'text/html',body:'<!doctype html><title>Test Claude</title><h1>One-time code</h1>'});
        }
        if(url.origin==='https://accounts.google.com' && path==='/o/oauth2/v2/auth') {
          assert.equal(url.searchParams.get('redirect_uri'),origin+'/oauth/gemini');
          assert.equal(url.searchParams.get('code_challenge_method'),'S256');
          assert.match(url.searchParams.get('state'),/^[\w-]{43}$/);
          callback=new URL(url.searchParams.get('redirect_uri'));
          callback.searchParams.set('code','PRIVATE_MARKER');
          callback.searchParams.set('state',url.searchParams.get('state'));
          return await route.fulfill({contentType:'text/html',headers:scenario==='isolated'?{'cross-origin-opener-policy':'same-origin'}:{},
            body:'<!doctype html><title>Test subscription provider</title><form action="/approve" method="post"><button>Approve</button></form>'});
        }
        if(url.origin==='https://accounts.google.com' && path==='/approve' && req.method()==='POST') {
          assert.ok(callback);
          approved=true;
          // The provider returns itself after approval. No test step copies
          // a callback into the app. HTML navigation also works in WebKit,
          // whose route fulfillment does not accept synthetic 303 responses.
          return await route.fulfill({contentType:'text/html',body:'<!doctype html><title>Approved</title><script>location.replace('+JSON.stringify(callback.href)+')</script>'});
        }
        throw new Error('unexpected-route');
      } catch(error) {
        if(closing)return;
        errors.push(path+':'+error.name);
        await route.abort().catch(()=>{});
      }
    });
    await tab.goto(origin+'/accounts');
    await tab.locator('button[data-su="account"]').first().waitFor();
    await tab.locator('button[data-su="add"]').first().click();
    assert.doesNotMatch(await tab.locator('ui-drawer.su-panel').innerText(),/Islands|클립보드|서버 브라우저/);
    const manual=tab.locator('[data-su="login-oauth"]');
    assert.equal(await manual.isVisible(),true);
    assert.match(await manual.innerText(),/수동 코드 입력 · 자동 복귀 미지원/);
    for(const provider of ['oauth','codex','grok','gemini'])assert.equal(await tab.locator('[data-su="login-'+provider+'"]').isEnabled(),true);
    assert.equal(await tab.evaluate(()=>window.__loginPopupAttempts),0);
    assert.equal(starts,0);
    if(scenario==='claude') {
      if(process.env.SHOT_DIR)await capture(tab,join(process.env.SHOT_DIR,name+'-claude-picker.png'));
      const waiting=ctx.waitForEvent('page',{timeout:limit});
      await manual.click();
      const popup=await waiting;
      await popup.getByRole('heading',{name:'One-time code'}).waitFor({timeout:limit});
      assert.equal(await popup.evaluate(()=>window.opener),null);
      const input=tab.locator('ui-drawer input[name="paste-code"]');
      await input.waitFor();
      assert.equal(await input.isEnabled(),true);
      assert.equal(await tab.locator('.su-popup-blocked').isVisible(),false);
      assert.match(await tab.locator('.su-auto-message').innerText(),/일회용 코드를 아래에 붙여넣으세요/);
      if(process.env.SHOT_DIR)await capture(tab,join(process.env.SHOT_DIR,name+'-claude-code.png'));
      // A code from any other attempt is refused in the page and never sent.
      await input.fill('PRIVATE_MARKER#'+'Q'.repeat(43));
      await tab.locator('ui-drawer [role="alert"]',{hasText:'이번 로그인에서 받은 일회용 코드'}).waitFor();
      assert.equal(await input.inputValue(),'');
      const cancelled=tab.waitForResponse(response=>response.url()===origin+'/api/control/login/cancel');
      await tab.locator('ui-drawer [data-su="cancel"]').click();
      const reply=await cancelled;
      assert.equal(reply.status(),200);
      assert.equal((await reply.json()).cancelled,true);
      await tab.locator('ui-drawer[open]').waitFor({state:'detached'});
      const result={popups:await tab.evaluate(()=>window.__loginPopupAttempts),starts,codes,statusReads,cancels,callbacks,clipboard,
        registered:await saved(),rows:await tab.locator('[data-target="kept-label"]').count(),errors};
      console.log(name,scenario,JSON.stringify(result));
      assert.deepEqual(result,{popups:1,starts:1,codes:0,statusReads:0,cancels:1,callbacks:0,clipboard:0,registered:null,rows:0,errors:[]});
      return;
    }
    let popup;
    if(scenario==='blocked') {
      await tab.locator('[data-su="login-gemini"]').click();
      await tab.locator('.su-popup-blocked:not([hidden])').waitFor();
      const waiting=ctx.waitForEvent('page',{timeout:limit});
      await tab.locator('[data-login-link]').click();
      popup=await waiting;
    } else {
      const waiting=ctx.waitForEvent('page',{timeout:limit});
      await tab.locator('[data-su="login-gemini"]').click();
      popup=await waiting;
    }
    popup.setDefaultTimeout(limit);
    const approve=popup.getByRole('button',{name:'Approve'});
    await approve.waitFor();
    assert.equal(await popup.evaluate(()=>window.opener),null);
    assert.equal(await saved(),null);
    assert.equal(starts,1);
    if(scenario==='cancel') {
      const cancelled=tab.waitForResponse(response=>response.url()===origin+'/api/control/login/cancel');
      await tab.locator('ui-drawer [data-su="cancel"]').click();
      assert.equal((await cancelled).status(),200);
    }
    // Final operator action. Only observations follow this approval.
    await approve.click();
    if(scenario==='cancel') {
      await popup.getByRole('heading',{name:'로그인을 완료하지 못했습니다'}).waitFor();
      assert.equal(callbackStatus,400);
      assert.equal(await popup.evaluate(()=>location.pathname+location.search),'/accounts');
      assert.equal(await saved(),null);
      assert.equal(await tab.locator('[data-target="kept-label"]').count(),0);
      assert.equal(cancels,1);
      assert.deepEqual(errors,[]);
      console.log(name,scenario,JSON.stringify({cancelled:true,registrations:0,callbacks,clipboard}));
      return;
    }
    const until=Date.now()+limit;
    while(Date.now()<until && (!popup.isClosed() || !await tab.locator('.su-arrived:focus').count()))await delay(50);
    const observed=await tab.evaluate(()=>({shown:document.visibilityState==='visible',focused:document.hasFocus(),
      rowFocused:document.activeElement?.dataset.target==='kept-label',path:location.pathname,
      rows:document.querySelectorAll('[data-target="kept-label"][data-su="account"]').length,
      modal:document.querySelectorAll('ui-drawer[open],ui-dialog[open]').length}));
    assert.equal(await saved(),'gemini','exactly one persisted registration');
    assert.ok(rosters>=2);
    const result={approved,registrations:1,callbacks,callbackStatus,clipboard,starts,
      returned:popup.isClosed()&&ctx.pages().length===1,...observed,errors};
    console.log(name,scenario,JSON.stringify(result));
    assert.deepEqual(result,{approved:true,registrations:1,callbacks:1,callbackStatus:200,clipboard:0,starts:1,returned:true,
      shown:true,focused:true,rowFocused:true,path:'/accounts',rows:1,modal:0,errors:[]});
    if(process.env.SHOT_DIR)await capture(tab,join(process.env.SHOT_DIR,name+'-gemini-'+scenario+'.png'));
  } finally {
    closing=true;
    if(child?.exitCode===null && !child.signalCode){child.kill();await once(child,'exit');}
    if(ctx)await ctx.close();
    if(gateway)await close(gateway);
    await close(service);
    await rm(dir,{recursive:true,force:true});
    assert.doesNotMatch(output,/PRIVATE_MARKER|upstream-only|fixture-admin-key|test-manager/);
    for(const state of [callback?.searchParams.get('state'),claudeState])if(state)assert.ok(!output.includes(state));
  }
}
for(const name of process.argv.slice(2).length?process.argv.slice(2):['chromium','webkit','firefox']) {
  const engine=await (kit.default||kit)[name].launch({headless:process.env.HEADED!=='1',
    ...(name==='chromium'?{ignoreDefaultArgs:['--disable-popup-blocking'],
      ...(process.env.CHROME_CHANNEL==='chrome'?{channel:'chrome'}:{})}:{})});
  try {for(const scenario of ['claude','normal','isolated','blocked','cancel'])await exercise(engine,name,scenario);}
  finally {await engine.close();}
}
