import { writeFile } from 'node:fs/promises';

// A separate process exercises the real argv/env/stdin/stdout boundary.
// Provider network activity is never needed in this suite.
async function fakeHelper() {
  const { readFileSync, writeFileSync } = await import('node:fs');
  const { createInterface } = await import('node:readline');
  const [provider,daemon] = process.argv.slice(2);
  const path = process.env.LLMUX_CONFIG;
  const { mode } = JSON.parse(readFileSync(path,'utf8'));
  const {randomBytes} = await import('node:crypto');
  const oauthState = randomBytes(32).toString('base64url');
  const send = data => console.log(JSON.stringify(data));
  if (process.argv.length !== 4 || process.env.LLMUX_TEST_SENTINEL || !/^http:\/\/127\.0\.0\.1:\d+$/.test(daemon)) process.exit(1);
  if (mode === 'bad') return console.log('PRIVATE bad reply');
  if (mode === 'flood') return console.log('PRIVATE'.repeat(10000));
  if (mode === 'error') return send({error:'PRIVATE'});
  if (mode === 'hang') return setInterval(() => {},1000);
  console.error('PRIVATE diagnostic');
  const url = new URL(({claude:'https://claude.ai/oauth/authorize',gemini:'https://accounts.google.com/o/oauth2/v2/auth',openrouter:'https://openrouter.ai/auth'})[provider] || 'https://auth.openai.com/oauth/authorize');
  const redirect = provider === 'claude' && process.env.LLMUX_WEBUI_CALLBACK_PORT
    ? 'http://localhost:'+process.env.LLMUX_WEBUI_CALLBACK_PORT+'/callback' : 'http://localhost:1455/auth/callback';
  url.searchParams.set(provider === 'openrouter' ? 'callback_url' : 'redirect_uri',
    process.env.LLMUX_WEBUI_RETURN || (provider === 'openrouter' ? 'http://localhost:50111/callback' : redirect));
  url.searchParams.set('code_challenge','C'.repeat(43));
  url.searchParams.set('code_challenge_method','S256');
  if (provider !== 'openrouter') {
    url.searchParams.set('state',oauthState);
    url.searchParams.set('client_id','public');
    url.searchParams.set('response_type','code');
    url.searchParams.set('scope','openid');
  }
  if (provider === 'claude') url.searchParams.set('code','true');
  if (mode === 'forged') url.searchParams.set('redirect_uri','https://invalid.example/return');
  if (mode === 'code') url.searchParams.set('code','PRIVATE');
  if (mode === 'missing') url.searchParams.delete('client_id');
  if (mode === 'evil') url.hostname = 'auth.openai.com.example.test';
  if (mode === 'leak') url.searchParams.set('code_verifier','PRIVATE');
  if (mode === 'echo') url.searchParams.set('client_id','PRIVATE-admin');
  if (mode === 'early') return send({account:'unexpected'});
  let ready = false, exchanging = false;
  function waitForApproval(ms) {
    if (mode !== 'approval') {
      setTimeout(()=>{ready = true;send({ready:true});},ms);
      return;
    }
    // The test issuer, running outside this process, records its approval.
    const timer=setInterval(()=>{
      try {
        if (readFileSync(path + '.approved','utf8') !== provider) return;
      } catch { return; }
      clearInterval(timer);
      ready=true;
      send({ready:true});
    },25);
  }
  if (process.env.LLMUX_WEBUI_CODEX_DEVICE === '1') {
    send({verification_uri:'https://auth.openai.com/codex/device',user_code:'ABCD-1234'});
    waitForApproval(90);
  } else if (provider === 'grok') {
    send({verification_uri:'https://accounts.x.ai/device',user_code:'ABCD-1234'});
    if (mode === 'denied') return send({error:'PRIVATE upstream body'});
    if (mode === 'disconnect') process.exit(1);
    waitForApproval(100);
  } else send({authorize_url:url.href});
  for await (const line of createInterface({input:process.stdin})) {
    if (!ready) {
      if (provider === 'openrouter' && !exchanging) {
        if (process.env.LLMUX_WEBUI_RETURN && line !== process.env.LLMUX_WEBUI_RETURN+'?code=PRIVATE_MARKER') return send({error:'bad_callback'});
        exchanging = true;
        send({authorize_exchange:true});
        continue;
      }
      if (exchanging) {
        if (line !== 'exchange') process.exit(1);
        writeFileSync(path + '.exchanged',provider);
        if (mode === 'hold-exchange') await new Promise(resolve=>setTimeout(resolve,800));
        if (mode === 'exchange-error') return send({error:'provider'});
      } else if (process.env.LLMUX_WEBUI_RETURN) {
        if (line !== process.env.LLMUX_WEBUI_RETURN+'?code=PRIVATE_MARKER&state='+oauthState) return send({error:'bad_callback'});
      } else if (process.env.LLMUX_WEBUI_CALLBACK_PORT) {
        if (line !== redirect+'?code=PRIVATE_MARKER&state='+oauthState) return send({error:'bad_callback'});
      } else if (!line.startsWith('http://localhost:')) return send({error:'bad_callback'});
      ready = true;
      send({ready:true});
      continue;
    }
    if (line !== 'commit') process.exit(1);
    if (mode === 'duplicate' || mode === 'provider_changed') return send({error:mode});
    writeFileSync(path + '.committed',provider,mode==='approval'?{flag:'a'}:{flag:'w'});
    if (mode === 'drop-receipt') process.exit(0);
    if (mode === 'uncertain') return send({error:'uncertain'});
    if (mode === 'slow') await new Promise(resolve=>setTimeout(resolve,300));
    send({account:mode === 'token' ? 'sk-ant-PRIVATE' : 'kept-label'});
    return;
  }
}

export async function installHelper(path) {
  await writeFile(path, '#!' + process.execPath + '\n(' + fakeHelper.toString() + ')();\n', {mode:0o700});
}
