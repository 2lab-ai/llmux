import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { once } from 'node:events';
import { spawn } from 'node:child_process';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

test('Islands presents its own key only, with a fixed namespace and no browser cookie fallback', async t=>{
  const dir=await mkdtemp(path.join(os.tmpdir(),'llmux-test-native-'));
  const cfg=path.join(dir,'config.json');
  await writeFile(cfg, JSON.stringify({proxy:{api_key:'PRIVATE-web-admin'}}));
  await writeFile(cfg+'.roster',JSON.stringify({version:1,revision:1,admins:[{email:'lead@example.test',subject:'U1'}],grants:[]}));
  const key='lmk-'+'w'.repeat(43);
  const seen=[];let typed=true;
  const daemon=http.createServer((req,res)=>{
    if(!req.url.startsWith('/llmux/islands/')){res.writeHead(403);res.end();return;}
    seen.push({url:req.url,method:req.method,authenticated:req.headers['x-api-key']===key,cookie:req.headers.cookie});
    if(typed)res.setHeader('x-llmux-islands','subscriptions-v1');
    res.writeHead(200,{'content-type':'application/json'});
    res.end(JSON.stringify(typed?{access_role:'account_manager',accounts:[]}:{private:'PRIVATE'}));
  });
  daemon.listen(0,'127.0.0.1');await once(daemon,'listening');
  const reserve=http.createServer();reserve.listen(0,'127.0.0.1');await once(reserve,'listening');
  const port=reserve.address().port;reserve.close();await once(reserve,'close');
  const base='http://127.0.0.1:'+port;
  const child=spawn(process.execPath,[fileURLToPath(new URL('../server.mjs',import.meta.url))],{
    env:{HOME:dir,PORT:String(port),AUTH:'soma',PUBLIC_ORIGIN:'https://dashboard.example.test',
      BIND:'127.0.0.1',LLMUX_WEBUI_ACCESS_FILE:cfg+'.roster',LLMUX_CONFIG:cfg,
      LLMUX_URL:'http://127.0.0.1:'+daemon.address().port,TRANSCRIPT_ROOTS:dir,LLMUX_ACTIVITY:cfg+'.none'},
    stdio:['ignore','pipe','pipe']});
  t.after(async()=>{child.kill();daemon.closeAllConnections();daemon.close();await rm(dir,{recursive:true,force:true})});
  await Promise.race([once(child.stdout,'data'),once(child,'exit').then(()=>{throw Error('server unavailable')})]);
  const request=(route,headers={},body)=>fetch(base+'/llmux/'+route,{
    method:body?'POST':'GET',redirect:'manual',
    headers:{'x-api-key':key,'x-forwarded-proto':'https','x-forwarded-host':'dashboard.example.test','content-type':'application/json',...headers},body:body&&JSON.stringify(body)
  });
  const r=await request('dashboard');
  assert.equal(r.status,200);
  assert.equal((await r.json()).access_role,'account_manager');
  assert.equal(r.headers.get('cache-control'),'no-store');
  assert.deepEqual(seen,[{url:'/llmux/islands/dashboard',method:'GET',authenticated:true,cookie:undefined}]);
  for(const h of [{'x-api-key':''},{cookie:'llmux_sso=issuer'},{authorization:'Bearer fake'},{origin:'https://untrusted.test'},{'x-forwarded-host':'other.test'},{'x-forwarded-proto':'http'}]){
    assert.ok([401,403].includes((await request('dashboard',h)).status));
  }
  for(const action of ['keys/new','keys/role','keys/rotate','shutdown','settings','raw-io','inject-account','add-account']){
    assert.ok([403,404,405].includes((await request(action,{},{})).status));
  }
  assert.equal(seen.length,1);
  assert.equal((await request('dashboard',{'x-forwarded-host':'dashboard.example.test:443'})).status,200);
  assert.equal((await request('dashboard',{'x-forwarded-host':'dashboard.example.test:444'})).status,403);
  typed=false;
  const miss=await request('dashboard');
  assert.equal(miss.status,502);
  assert.doesNotMatch(await miss.text(),/PRIVATE/);
});
