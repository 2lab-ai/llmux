// Optional browser contract. Run with the pinned UI_DIST, Playwright and
// its browsers installed. Network traffic is confined to these fixtures.
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {fileURLToPath} from 'node:url';
import {join} from 'node:path';
import {setTimeout as delay} from 'node:timers/promises';
import {modelMarkShim} from '../lib/uishim.mjs';

const browserKit = await import(process.env.PLAYWRIGHT_MODULE || 'playwright');
const ui = process.env.UI_DIST || fileURLToPath(new URL('../ui-dist/',import.meta.url));
const app = fileURLToPath(new URL('../public/',import.meta.url));
const base = 'https://web.example.test';
const sites = {codex:'https://auth.openai.com/codex/device', grok:'https://accounts.x.ai/device'};
const timeLimit = 8000;
const assets = new Map();
async function asset(p) {
  if (!assets.has(p)) {
    const contents = p === '/ui/llmux-model-mark.js'
      ? modelMarkShim(await readFile(join(ui,'index.js'),'utf8'))
      : await readFile(p.startsWith('/ui/') ? join(ui,p.slice(4)) : join(app,p.slice(1)));
    assets.set(p,contents);
  }
  return assets.get(p);
}

async function exercise(engine,name,provider,mobile) {
  const ctx = await engine.newContext({
    locale:'ko-KR',reducedMotion:'reduce', serviceWorkers:'block',
    viewport:mobile ? {width:390,height:844} : {width:1320,height:874},
    ...(mobile ? {isMobile:true,hasTouch:true} : {})
  });
  let approved=false, registrations=0, reads=0, extra=0;
  const errors=[];
  const tab=await ctx.newPage();
  tab.setDefaultTimeout(timeLimit);
  tab.on('pageerror',e=>errors.push(e.name));
  const auth={isAdmin:false,role:'account_manager',user:{name:'Tester'},csrf:'test-session'};
  const rows=[{name:'initial',type:'oauth',pool:'shared',healthy:true,status:'ok'}];
  const view={remote_login:true,browser_login:true,accounts:rows,pools:[{name:'shared'}],keys:[],default_pools:[]};
  const state='A'.repeat(43);
  const device={verification_uri:sites[provider],user_code:'ABCD-1234'};
  await ctx.exposeBinding('__transfer',()=>{extra++;});
  await ctx.addInitScript(()=>{
    // Never supply input on behalf of the user, including a clipboard read.
    if(navigator.clipboard) Object.defineProperty(navigator.clipboard,'readText',{value:async()=>{await window.__transfer();throw new Error()}});
    addEventListener('paste',()=>window.__transfer(),true);
  });
  await ctx.route('**/*',async route=>{
    const req=route.request(), u=new URL(req.url()), path=u.pathname;
    const json = data => route.fulfill({json:data});
    try {
      if (u.origin===base) {
        if (path==='/api/whoami') return json(auth);
        if (path==='/api/control') {reads++;return json(view);}
        if (path.startsWith('/api/control/login/')) {
          assert.equal(req.method(),'POST');
          assert.equal(req.headers()['x-llmux-csrf'],auth.csrf);
          const body=req.postDataJSON();
          if(path.endsWith('/start')) {
            assert.deepEqual(body,{provider,flow:'device'});
            return json({ok:true,provider,flow:'device',state,...device});
          }
          assert.equal(body.state,state);
          if (path.endsWith('/cancel')) return json({ok:true,cancelled:true});
          assert.ok(path.endsWith('/status'));
          if(body.wait)for(let n=0;n<100&&!approved;n++) await delay(20);
          if(!approved) return json({phase:'pending',...device});
          if(!rows.some(row=>row.name==='new-seat')){
            registrations++;
            rows.push({name:'new-seat',type:provider,pool:'shared',healthy:true,status:'ok'});
          }
          return json({phase:'done',account:'new-seat'});
        }
        if(path==='/favicon.ico')return route.fulfill({status:204});
        const file=path==='/accounts'?'/app.html':path;
        assert.match(file,/^\/(ui\/)?[\w.-]+\.(?:js|css|html|svg|png)$/);
        const type={js:'text/javascript',css:'text/css',html:'text/html',svg:'image/svg+xml',png:'image/png'}[file.split('.').at(-1)];
        return route.fulfill({body:await asset(file),contentType:type+'; charset=utf-8',headers:{'referrer-policy':'no-referrer','x-frame-options':'DENY'}});
      }
      if(req.url()===sites[provider])return route.fulfill({contentType:'text/html',body:
        '<!doctype html><title>Test issuer</title><button onclick="fetch(\'/approve\',{method:\'POST\'})">Approve</button>'});
      if(u.origin===new URL(sites[provider]).origin && path==='/approve' && req.method()==='POST'){
        approved=true;
        return route.fulfill({status:204});
      }
      throw new Error('unexpected navigation');
    }catch(e){
      if (!ctx.pages().length) return;
      errors.push([path,e.name]);
      await route.abort().catch(()=>{});
    }
  });
  try{
    await tab.goto(base+'/accounts');
    await tab.locator('button[data-su="account"]').first().waitFor();
    if (mobile) {
      await tab.getByRole('searchbox').fill('initial');
      await tab.locator('.su-tools select').selectOption('oauth');
    }
    await tab.locator('button[data-su="add"]').first().click();
    assert.equal(await tab.locator('iframe[title="구독 로그인 창 제어"]').count(),1);
    const waiting=ctx.waitForEvent('page',{timeout:timeLimit});
    await tab.locator('[data-su="login-'+provider+'"]').click();
    const popup=await waiting;
    popup.setDefaultTimeout(timeLimit);
    const approve=popup.getByRole('button',{name:'Approve'});
    await approve.waitFor();
    const directOpener=await popup.evaluate(()=>window.opener!==null && window.opener===window.opener.top);
    assert.equal(directOpener,false,'the provider must never receive the main window as its direct opener');
    assert.equal(registrations,0);
    assert.equal(await tab.locator('button[data-target="new-seat"]').count(),0);
    // Final operator action. Everything below this line is observation.
    await approve.click();
    const until=Date.now()+timeLimit;
    while(Date.now()<until && (!popup.isClosed() || reads<2 || await tab.locator('ui-drawer[open],ui-drawer dialog[open]').count() || !await tab.locator('.su-arrived:focus').count()))await delay(50);
    const observed=await tab.evaluate(()=>({
      shown:document.visibilityState==='visible',focused:document.hasFocus(),rowFocused:document.activeElement?.dataset.target==='new-seat',path:location.pathname,
      rows:document.querySelectorAll('[data-target="new-seat"][data-su="account"]').length,
      modal:document.querySelectorAll('ui-drawer[open],ui-dialog[open]').length
    }));
    assert.equal(await tab.locator('iframe[title="구독 로그인 창 제어"]').count(),0);
    const result={approved,registrations,extra,returned:popup.isClosed()&&ctx.pages().length===1&&ctx.pages()[0]===tab,...observed,errors};
    console.log(name,mobile?'touch':'desktop',provider,JSON.stringify(result));
    assert.deepEqual(result,{approved:true,registrations:1,extra:0,returned:true,shown:true,focused:true,rowFocused:true,path:'/accounts',rows:1,modal:0,errors:[]});
    if(process.env.SHOT_DIR)await tab.screenshot({path:join(process.env.SHOT_DIR,name+'-'+provider+(mobile?'-mobile':'')+'.png')});
  }finally{await ctx.close();}
}

for(const name of process.argv.slice(2).length ? process.argv.slice(2) : ['chromium','webkit','firefox']){
  const engine=await (browserKit.default || browserKit)[name].launch({
    headless:process.env.HEADED!=='1',
    // Playwright disables Chromium popup blocking by default. Exercise
    // the browser's own transient activation rules on a normal click.
    ...(name==='chromium'?{
      ignoreDefaultArgs:['--disable-popup-blocking'],
      ...(process.env.CHROME_CHANNEL==='chrome'?{channel:'chrome'}:{})
    }:{})
  });
  try{
    for(const mobile of name==='firefox'?[false]:[false,true]){
      for (const provider of ['codex','grok']) await exercise(engine,name,provider,mobile);
    }
  }finally{await engine.close();}
}
