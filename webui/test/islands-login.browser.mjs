// Synthetic issuer + native protocol boundary. Real WebUI/control JS and a
// synthetic helper subprocess. OS dispatch, Swift transport, provider and SSO
// are substituted. The callback HTML/CSP below comes from production Swift.
import assert from 'node:assert/strict';
import http from 'node:http';
import {once} from 'node:events';
import {mkdtemp,readFile,writeFile,rm} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {fileURLToPath} from 'node:url';
import {setTimeout as delay} from 'node:timers/promises';
import {createControl} from '../lib/control.mjs';
import {modelMarkShim} from '../lib/uishim.mjs';
import {installHelper} from './fixtures/remote-login.mjs';

const kit=await import(process.env.PLAYWRIGHT_MODULE || 'playwright');
const ui=process.env.UI_DIST || fileURLToPath(new URL('../ui-dist/',import.meta.url));
const app=fileURLToPath(new URL('../public/',import.meta.url));
const origin='https://console.example';
// Execute the shipped receiver response, including its exact close script
// and CSP. A test-only history/opener workaround must not earn a browser pass.
const nativeSource=await readFile(new URL('../../llmux-islands/LlmuxIslands/Llmux/RemoteAuthorization.swift',import.meta.url),'utf8');
const strings=block=>[...block.matchAll(/"(?:\\.|[^"\\])*"/g)].map(match=>JSON.parse(match[0])).join('');
const popupScript=JSON.parse(nativeSource.match(/static let webPopupScript = ("[^\n]+")/)[1]);
const popupHTML=strings(nativeSource.match(/message = ("<!doctype[^\n]+[\s\S]*?)\n        } else/)[1].replaceAll('\\(webPopupScript)',JSON.stringify(popupScript).slice(1,-1)));
const popupCSP=strings(nativeSource.match(/let policy = ("default-src[^\n]+\n[^\n]+)/)[1]);
const assets=new Map();
async function asset(path) {
  if (!assets.has(path)) assets.set(path,path==='/ui/llmux-model-mark.js'
    ? modelMarkShim(await readFile(join(ui,'index.js'),'utf8'))
    : await readFile(path.startsWith('/ui/')?join(ui,path.slice(4)):join(app,path.slice(1))));
  return assets.get(path);
}
async function listen(server) { server.listen(0,'127.0.0.1'); await once(server,'listening'); return server.address().port; }
async function close(server) { server.closeAllConnections(); await new Promise(resolve=>server.close(resolve)); }
async function capture(page,path) {
  // Wait for the actual drawer/banner transition, not an arbitrary sleep.
  await page.evaluate(async()=>{
    await new Promise(resolve=>requestAnimationFrame(()=>requestAnimationFrame(resolve)));
    await Promise.all(document.getAnimations().filter(animation=>animation.effect?.getComputedTiming().iterations!==Infinity)
      .map(animation=>animation.finished.catch(()=>{})));
  });
  await page.waitForFunction(()=>[...document.querySelectorAll('ui-drawer[open]')].every(drawer=>{
    const panel=drawer.shadowRoot?.querySelector('.dr-panel');
    return panel && getComputedStyle(panel).opacity==='1' && getComputedStyle(panel).transform==='none';
  }),{timeout:5000});
  const surfaces=await page.evaluate(()=>[...document.querySelectorAll('ui-drawer[open]')].map(drawer=>{
    const panel=drawer.shadowRoot.querySelector('.dr-panel'),style=getComputedStyle(panel);
    const dialog=drawer.shadowRoot.querySelector('.dr'),hostStyle=getComputedStyle(drawer),dialogStyle=getComputedStyle(dialog);
    return {opacity:style.opacity,background:style.backgroundColor,transform:style.transform,
      hostOpacity:hostStyle.opacity,dialogOpacity:dialogStyle.opacity,state:dialog.dataset.state,
      rect:panel.getBoundingClientRect().toJSON()};
  }));
  await writeFile(path+'.json',JSON.stringify(surfaces));
  await page.screenshot({path});
}


async function exercise(engine,name,scenario) {
  const dir=await mkdtemp(join(tmpdir(),'islands-browser-'));
  const configPath=join(dir,'config.json'),helper=join(dir,'helper');
  await writeFile(configPath,JSON.stringify({mode:'approval'}));
  await installHelper(helper);
  const daemon=http.createServer((req,res)=>{
    assert.equal(req.url,'/llmux/keys');
    assert.equal(req.headers['x-api-key'],'fixture-admin-key');
    res.writeHead(200,{'content-type':'application/json'}).end(JSON.stringify({keys:[],guarded_writes:true}));
  });
  const port=await listen(daemon);
  const control=createControl({daemon:'http://127.0.0.1:'+port,configPath,loginHelper:helper,
    adminKey:()=> 'fixture-admin-key',publicOrigin:origin,loginWaitMs:200});
  const actor={method:'POST',role:'account_manager',sessionId:'browser-one',revision:1,authorizeLogin:async()=>true,authorizeWrite:async()=>true};
  const call=(action,body)=>control({...actor,action:'login/'+action,body});
  let native,state,firstLaunch,approved=false,callbacks=0,clipboard=0,launches=0;
  const errors=[];
  const callbackServer=http.createServer(async(req,res)=>{
    try {
      assert.ok(native);
      callbacks++;
      res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store',
        'referrer-policy':'no-referrer','x-content-type-options':'nosniff','content-security-policy':popupCSP});
      res.end(popupHTML);
      // The native receiver completes its response before forwarding the
      // validated callback. Closing the popup is not a registration receipt.
      await control.islandsLogin('complete',{token:native.token,callback:'http://localhost:'+callbackPort+req.url});
    } catch { errors.push('native-callback'); res.writeHead(400).end('Failed'); }
  });
  const callbackPort=await listen(callbackServer);
  assert.ok(callbackPort>=49152 && callbackPort<=65535);
  const ctx=await engine.newContext({locale:'ko-KR',reducedMotion:'reduce',serviceWorkers:'block',viewport:{width:1320,height:874}});
  const tab=await ctx.newPage();
  tab.setDefaultTimeout(10000);
  tab.on('pageerror',error=>errors.push(error.name));
  const auth={isAdmin:false,role:'account_manager',user:{name:'Tester'},csrf:'fixture-csrf'};
  const rows=[{name:'initial',type:'oauth',pool:'shared',healthy:true,status:'ok'}];
  const view={remote_login:true,browser_login:true,accounts:rows,pools:[{name:'shared'}],keys:[],default_pools:[]};
  await ctx.exposeBinding('__native',async(_source,raw)=>{
    try {
      launches++;
      if (firstLaunch) assert.equal(raw,firstLaunch);
      firstLaunch=raw;
      if (scenario==='app-blocked' && launches===1) return;
      const uri=new URL(raw);
      assert.equal(uri.protocol,'llmux-islands:');
      assert.equal(uri.searchParams.get('origin'),origin);
      if(process.env.SHOT_DIR && scenario==='normal') {
        await capture(tab,join(process.env.SHOT_DIR,name+'-islands-waiting.png'));
        const waiting=ctx.pages().find(page=>page!==tab);
        if(waiting)await capture(waiting,join(process.env.SHOT_DIR,name+'-islands-popup.png'));
      }
      native=await control.islandsLogin('attach',{ticket:uri.searchParams.get('ticket'),port:callbackPort});
      // The real receiver uses receive(open:) here. Our HTTP receiver is
      // already listening before this ready signal publishes the URL.
      await control.islandsLogin('ready',{token:native.token});
    } catch { errors.push('native-attach'); }
  });
  await ctx.exposeBinding('__clipboard',()=>{clipboard++;});
  await ctx.addInitScript(({blocked})=>{
    // Substitute only the operating-system protocol dispatch. The actual
    // WebUI link is clicked and its server-issued URI reaches the bridge.
    addEventListener('click',event=>{
      const link=event.target.closest?.('a[data-islands-link]');
      if (!link) return;
      event.preventDefault();
      void window.__native(link.href);
    },true);
    if (blocked) {
      const open=window.open.bind(window);
      let first=true;
      window.open=(...args)=>{if(first){first=false;return null;}return open(...args);};
    }
    if(navigator.clipboard)Object.defineProperty(navigator.clipboard,'readText',{value:async()=>{await window.__clipboard();throw new Error();}});
    addEventListener('paste',()=>window.__clipboard(),true);
  },{blocked:scenario==='blocked'});
  await ctx.route('**/*',async route=>{
    const req=route.request(),url=new URL(req.url()),path=url.pathname;
    const json=data=>route.fulfill({json:data});
    try {
      if (url.hostname==='localhost' && +url.port===callbackPort) return route.continue();
      if (url.origin===origin) {
        if(path==='/api/whoami')return json(auth);
        if(path==='/api/control') {
          const saved=await readFile(configPath+'.committed','utf8').catch(()=>null);
          if(saved && !rows.some(row=>row.name==='kept-label'))rows.push({name:'kept-label',type:'oauth',pool:'shared',healthy:true,status:'ok'});
          return json(view);
        }
        if(path.startsWith('/api/control/login/')) {
          assert.equal(req.method(),'POST');
          assert.equal(req.headers()['x-llmux-csrf'],auth.csrf);
          const action=path.slice('/api/control/login/'.length),body=req.postDataJSON();
          if(action==='start')assert.deepEqual(body,{provider:'claude',flow:'islands'});
          try {
            const result=await call(action,body);
            if(action==='start')state=result.state;
            return json(result);
          } catch(error) { return route.fulfill({status:error.status||500,json:error.publicBody||{error:'Failed'}}); }
        }
        if(path==='/favicon.ico')return route.fulfill({status:204});
        const file=path==='/accounts'?'/app.html':path;
        assert.match(file,/^\/(ui\/)?[\w.-]+\.(?:js|css|html|svg|png)$/);
        const type={js:'text/javascript',css:'text/css',html:'text/html',svg:'image/svg+xml',png:'image/png'}[file.split('.').at(-1)];
        return route.fulfill({body:await asset(file),contentType:type+'; charset=utf-8',headers:{'referrer-policy':'no-referrer'}});
      }
      if(url.origin==='https://claude.ai' && path==='/oauth/authorize') {
        assert.equal(req.url(),native.authorize_url);
        return route.fulfill({contentType:'text/html',headers:scenario==='isolated'?{'cross-origin-opener-policy':'same-origin'}:{},
          body:'<!doctype html><title>Test issuer</title><form method="post" action="/approve"><button>Approve</button></form>'});
      }
      if(url.origin==='https://claude.ai' && path==='/approve' && req.method()==='POST') {
        approved=true;
        const authorize=new URL(native.authorize_url);
        const location=authorize.searchParams.get('redirect_uri')+'?'+new URLSearchParams({code:'PRIVATE_MARKER',state:authorize.searchParams.get('state')});
        // The synthetic issuer performs its own normal top-level return.
        // WebKit's test router cannot fulfill HTTP redirects.
        return route.fulfill({contentType:'text/html',body:'<!doctype html><script>location.replace('+JSON.stringify(location)+')</script>'});
      }
      throw new Error('unexpected-route');
    } catch(error) { errors.push(path+':'+error.name); await route.abort().catch(()=>{}); }
  });
  try {
    await tab.goto(origin+'/accounts');
    await tab.locator('button[data-su="account"]').first().waitFor();
    await tab.locator('button[data-su="add"]').first().click();
    assert.match(await tab.locator('[data-su="login-oauth"]').innerText(),/Islands/);
    if(process.env.SHOT_DIR && scenario==='normal')await capture(tab,join(process.env.SHOT_DIR,name+'-islands-picker.png'));
    let popup;
    if(scenario==='blocked') {
      await tab.locator('[data-su="login-oauth"]').click();
      const link=tab.locator('[data-login-link]');
      await link.waitFor({state:'visible'});
      assert.equal(ctx.pages().length,1);
      const opened=ctx.waitForEvent('page');
      await link.click();
      popup=await opened;
    } else {
      const opened=ctx.waitForEvent('page');
      await tab.locator('[data-su="login-oauth"]').click();
      popup=await opened;
    }
    popup.setDefaultTimeout(10000);
    if(scenario==='app-blocked')await popup.getByRole('link',{name:'Islands 열기'}).click();
    await popup.getByRole('button',{name:'Approve'}).waitFor();
    assert.equal(await popup.evaluate(()=>window.opener),null);
    assert.equal(await readFile(configPath+'.committed','utf8').catch(()=>null),null);
    if(scenario==='cancel') {
      await tab.locator('ui-drawer [data-su="cancel"]').click();
      for(let i=0;i<100;i++) {
        const ended=await control.islandsLogin('status',{token:native.token}).then(()=>false,err=>err.status===410);
        if(ended)break;
        await delay(20);
      }
      await assert.rejects(control.islandsLogin('status',{token:native.token}),err=>err.status===410);
      assert.equal(await readFile(configPath+'.committed','utf8').catch(()=>null),null);
      assert.equal(callbacks,0);
      assert.deepEqual(errors,[]);
      console.log(name,scenario,JSON.stringify({cancelled:true,registrations:0,clipboard,launches}));
      return;
    }
    // Final operator action. Only observations follow this approval.
    await popup.getByRole('button',{name:'Approve'}).click();
    const until=Date.now()+10000;
    while(Date.now()<until && (!popup.isClosed() || !await tab.locator('.su-arrived:focus').count()))await delay(50);
    const observed=await tab.evaluate(()=>({shown:document.visibilityState==='visible',focused:document.hasFocus(),
      rowFocused:document.activeElement?.dataset.target==='kept-label',path:location.pathname,
      rows:document.querySelectorAll('[data-target="kept-label"][data-su="account"]').length,
      modal:document.querySelectorAll('ui-drawer[open],ui-dialog[open]').length}));
    const saved=await readFile(configPath+'.committed','utf8');
    const result={approved,registrations:saved==='claude'?1:0,callbacks,clipboard,launches,
      returned:popup.isClosed()&&ctx.pages().length===1,...observed,errors};
    console.log(name,scenario,JSON.stringify(result));
    assert.deepEqual(result,{approved:true,registrations:1,callbacks:1,clipboard:0,launches:scenario==='app-blocked'?2:1,returned:true,
      shown:true,focused:true,rowFocused:true,path:'/accounts',rows:1,modal:0,errors:[]});
    if(process.env.SHOT_DIR)await capture(tab,join(process.env.SHOT_DIR,name+'-islands-'+scenario+'.png'));
  } finally {
    if(state)await call('cancel',{state}).catch(()=>{});
    await ctx.close();
    await close(callbackServer);await close(daemon);
    await rm(dir,{recursive:true,force:true});
  }
}
for(const name of process.argv.slice(2).length?process.argv.slice(2):['chromium','webkit','firefox']) {
  const engine=await (kit.default||kit)[name].launch({headless:true,
    ...(name==='chromium'?{ignoreDefaultArgs:['--disable-popup-blocking']}:{})});
  try {for(const scenario of ['normal','isolated','blocked','app-blocked','cancel'])await exercise(engine,name,scenario);}
  finally {await engine.close();}
}
