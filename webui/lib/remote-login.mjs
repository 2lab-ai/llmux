// One private process per browser handoff. OAuth state and PKCE belong to
// that process. The web state is an unrelated one-time session handle.
import { spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { isAbsolute } from 'node:path';
import { check, containsKey, fail, publicLabel, record, verify } from './control-schema.mjs';

const providers = {
  claude: ['https://claude.ai/oauth/authorize', /^http:\/\/localhost:\d{5}\/callback$/],
  codex: ['https://auth.openai.com/oauth/authorize', /^http:\/\/localhost:145[57]\/auth\/callback$/],
  gemini: ['https://accounts.google.com/o/oauth2/v2/auth', /^http:\/\/localhost:51121\/oauth-callback$/],
  openrouter: ['https://openrouter.ai/auth', /^http:\/\/localhost:\d{5}\/callback$/]
};
const fixed = {
  claude: {code:'true'},
  codex: {originator:'codex_cli_rs',id_token_add_organizations:'true',codex_cli_simplified_flow:'true'},
  gemini: {access_type:'offline',prompt:'consent'},
  openrouter: {}
};
const random = value => typeof value === 'string' && /^[\w-]{43}$/.test(value);

function authorizeURL(provider, raw, key, webReturn) {
  const [endpoint, redirect] = providers[provider];
  verify(typeof raw === 'string' && raw.startsWith(endpoint+'?') && !/[\s\\#]/.test(raw));
  const params = new URL(raw).searchParams;
  const router = provider === 'openrouter';
  const fields = router ? ['callback_url'] : ['client_id','response_type','redirect_uri','scope','state'];
  fields.push('code_challenge','code_challenge_method');
  verify(fields.every(name=>params.has(name)) && (router || params.get('response_type') === 'code'));
  for (const [name,value] of params) {
    // Claude's literal code=true is the only "code" allowed on an outgoing link.
    verify(fields.includes(name) || (Object.hasOwn(fixed[provider],name) && fixed[provider][name] === value));
    verify(params.getAll(name).length === 1 && !containsKey(value,key) && publicLabel(value));
  }
  const uri = params.get(router ? 'callback_url' : 'redirect_uri');
  verify(!params.has(router ? 'redirect_uri' : 'callback_url'));
  if (webReturn) verify(uri === webReturn);
  else verify(redirect.test(uri) && Number(new URL(uri).port) > 0);
  verify(router ? !params.has('state') : random(params.get('state')));
  verify(random(params.get('code_challenge')) && params.get('code_challenge_method') === 'S256');
  return raw;
}

async function* messages(child) {
  let total = 0, text = '';
  for await (const chunk of child.stdout.setEncoding('utf8')) {
    total += Buffer.byteLength(chunk);
    verify(total <= 16384);
    text += chunk;
    while (text.includes('\n')) {
      const end = text.indexOf('\n');
      const frame = JSON.parse(text.slice(0,end));
      text = text.slice(end+1);
      verify(record(frame));
      yield frame;
    }
  }
  verify(!text);
}

function startProcess({loginHelper,daemon,configPath},provider,key,flow,webReturn,callbackPort) {
  // Both ends independently restrict injection to a literal loopback address.
  if (!isAbsolute(loginHelper) || !isAbsolute(configPath) ||
      !/^http:\/\/(?:127\.0\.0\.1|\[::1\]):\d{1,5}\/?$/.test(daemon)) fail(503,'login_unavailable');
  const env = {LLMUX_CONFIG:configPath};
  if (provider === 'codex' && flow === 'device') env.LLMUX_WEBUI_CODEX_DEVICE = '1';
  if (callbackPort) env.LLMUX_WEBUI_CALLBACK_PORT = String(callbackPort);
  else if (webReturn) env.LLMUX_WEBUI_RETURN = webReturn;
  if (provider === 'gemini') {
    for (const name of ['LLMUX_GEMINI_CLIENT_ID','LLMUX_GEMINI_CLIENT_SECRET']) {
      if (process.env[name]) env[name] = process.env[name];
    }
  }
  const child = spawn(loginHelper,[provider,daemon],{shell:false,stdio:['pipe','pipe','ignore'],env});
  const closed = new Promise(resolve => {
    child.once('error',() => resolve(false));
    child.once('close',code => resolve(code === 0));
  });
  child.stdin.on('error',() => child.kill('SIGKILL'));
  const stream = messages(child);
  async function read() {
    const {value} = await stream.next();
    if (!value) fail(503,'login_unavailable');
    verify(!containsKey(JSON.stringify(value),key));
    if (value.error) {
      if (value.error === 'device_unavailable') fail(422,'device_unavailable');
      if (value.error === 'provider_changed') fail(412,'provider_changed');
      if (value.error === 'upgrade_required') fail(503,'upgrade_required');
      if (value.error === 'unconfigured') fail(503,'login_unavailable');
      if (value.error === 'gemini_missing') fail(422,'gemini_missing');
      if (value.error === 'duplicate') fail(409,'duplicate');
      if (value.error === 'uncertain') fail(502,flow ? 'registration_uncertain' : 'invalid_response');
      if (value.error === 'bad_callback') fail(410,'bad_callback');
      fail(410,'login_failed');
    }
    return value;
  }
  return {
    read, closed,
    write:line => child.stdin.write(line+'\n'),
    stop:() => { child.stdin.destroy(); if (child.exitCode === null) child.kill('SIGKILL'); },
    async result() {
      child.stdin.end('commit\n');
      const reply = await read();
      const unresolved = provider === 'gemini' && reply.warning === 'project_unresolved';
      verify(Object.keys(reply).length === (unresolved ? 2 : 1) && publicLabel(reply.account) &&
        (await stream.next()).done && await closed);
      return {phase:'done',account:reply.account,...(unresolved ? {warning:'project_unresolved'} : {})};
    }
  };
}

export function createRemoteLogin(options,deviceCode) {
  const jobs = new Map();
  const origin = options.publicOrigin;
  function browserAvailable() {
    try {
      const parsed = new URL(origin);
      return parsed.protocol === 'https:' && parsed.origin === origin;
    } catch { return false; }
  }
  function secureOrigin() {
    if (!browserAvailable()) fail(503,'login_unavailable');
    return origin;
  }
  const nonce = () => randomBytes(32).toString('base64url');
  function clearReturn(job) {
    delete job.expectedState;
    delete job.webReturn;
    delete job.callback;
  }
  const ttl = Math.min(options.loginTimeoutMs ?? 300000,300000);
  // Keep a single authorized POST in flight while the provider owns focus.
  // No background authority is created. The helper only signals readiness.
  function waitForApproval(job, signal) {
    if (job.wake) fail(409,'busy');
    if (signal?.aborted) fail(410,'login_expired');
    return new Promise(resolve => {
      const wake = () => {
        clearTimeout(timer);
        signal?.removeEventListener('abort',wake);
        delete job.wake;
        resolve();
      };
      const timer = setTimeout(wake,Math.min(options.loginWaitMs ?? 15000,job.deadline-Date.now()));
      job.wake = wake;
      signal?.addEventListener('abort',wake,{once:true});
    });
  }
  function dispose(job) {
    job.wake?.();
    job.proc?.stop();
    delete job.proc;
    delete job.device;
    clearReturn(job);
    delete job.ticket;
    delete job.token;
    delete job.attach;
    delete job.authorizeURL;
    delete job.callbackPort;
  }
  function stop(job) {
    clearTimeout(job.timer);
    jobs.delete(job.state);
    dispose(job);
  }
  function failedAttempt(job) {
    if (job.busy || !jobs.has(job.state)) return;
    // Retain only the scoped failure flag until the original browser polls.
    job.failed = true;
    dispose(job);
  }
  function active(job) {
    if (Date.now() >= job.deadline) stop(job);
    if (!jobs.has(job.state)) fail(410,'login_expired');
  }
  async function start({body:{provider,replace,flow},sessionId,role,revision},key) {
    const previous = [...jobs.values()].find(job=>job.sessionId === sessionId);
    if (previous) {
      if ((previous.committing || previous.exchanging) && !previous.receipt) fail(409,'busy');
      const pending = !previous.receipt && !previous.failed && previous.deadline > Date.now() &&
        previous.role === role && previous.revision === revision;
      if (pending && !replace) fail(409,'login_pending');
      stop(previous);
      if (replace && !pending) fail(409,'stale');
    } else if (replace) fail(409,'stale');
    if (jobs.size >= 8) fail(409,'busy');
    const state = nonce();
    let webReturn;
    if (flow === 'browser') webReturn = secureOrigin() + (provider === 'gemini' ? '/oauth/gemini' : '/oauth/openrouter/'+nonce());
    if (flow === 'code') webReturn = 'https://platform.claude.com/oauth/code/callback';
    if (flow === 'islands') return startIslands({state,sessionId,role,revision,provider,flow},key);
    const proc = startProcess(options,provider,key,flow,webReturn);
    const job = {state,sessionId,role,revision,provider,flow,proc,webReturn,deadline:Date.now()+ttl};
    jobs.set(state,job);
    job.timer = setTimeout(()=>stop(job),Math.min(ttl,30000));
    try {
      const initial = await proc.read();
      active(job);
      const reply = {ok:true,provider,state};
      if (flow) reply.flow = flow;
      if (provider === 'grok' || flow === 'device') {
        verify(Object.keys(initial).length === 2);
        if (provider === 'codex') {
          verify(initial.verification_uri === 'https://auth.openai.com/codex/device' &&
            typeof initial.user_code === 'string' && /^[A-Za-z0-9-]{4,32}$/.test(initial.user_code));
          job.device = {verification_uri:initial.verification_uri,user_code:initial.user_code};
        } else job.device = deviceCode(initial);
        if (flow) Object.assign(reply,job.device);
        // The token stays in the child until a fresh authorized poll commits.
        proc.read().then(frame => {
          verify(Object.keys(frame).length === 1 && frame.ready === true);
          if (!jobs.has(job.state)) return;
          active(job);
          job.ready = true;
          if (job.flow === 'device') allowExchange(job);
          job.wake?.();
        }).catch(() => failedAttempt(job));
      } else {
        verify(Object.keys(initial).length === 1);
        const url = authorizeURL(provider,initial.authorize_url,key,webReturn);
        if (webReturn) job.expectedState = new URL(url).searchParams.get('state');
        reply.authorize_url = url;
      }
      clearTimeout(job.timer);
      job.timer = setTimeout(()=>stop(job),job.deadline-Date.now());
      // A helper that exits early cannot receive another callback.
      proc.closed.then(() => {
        if (job.busy || job.failed) return;
        if (provider !== 'grok' && flow !== 'device') stop(job);
        else failedAttempt(job);
      });
      return reply;
    } catch (err) {
      stop(job);
      throw err;
    }
  }

  // Native capabilities can only deliver a callback to one existing web job.
  // They carry neither a web session nor account-management authority.
  function startIslands(identity,key) {
    const origin = secureOrigin();
    const job = {...identity,ticket:nonce(),deadline:Date.now()+ttl};
    job.attachDeadline = Math.min(job.deadline,Date.now()+60000);
    job.attach = port => startProcess(options,'claude',key,'islands',null,port);
    jobs.set(job.state,job);
    job.timer = setTimeout(()=>stop(job),job.attachDeadline-Date.now());
    const uri = new URL('llmux-islands://web-login');
    uri.searchParams.set('origin',origin);
    uri.searchParams.set('ticket',job.ticket);
    return {ok:true,provider:'claude',flow:'islands',state:job.state,islands_url:uri.href};
  }

  function nativeJob(field,value) {
    check(random(value));
    const job = [...jobs.values()].find(j=>j.flow === 'islands' && j[field] === value);
    if (!job || job.receipt || job.failed) fail(410,'login_expired');
    active(job);
    return job;
  }

  async function islandsLogin(action,body) {
    check(record(body) && Object.getPrototypeOf(body) === Object.prototype);
    const fields = {attach:['ticket','port'],ready:['token'],complete:['token','callback'],status:['token'],
      cancel:Object.hasOwn(body,'ticket') ? ['ticket'] : ['token']}[action];
    if (!fields) fail(404,'not_found');
    check(Object.keys(body).length === fields.length && fields.every(k=>Object.hasOwn(body,k)));
    if (action === 'attach') {
      check(Number.isSafeInteger(body.port) && body.port >= 49152 && body.port <= 65535);
      const job = nativeJob('ticket',body.ticket);
      if (Date.now() >= job.attachDeadline) { stop(job); fail(410,'login_expired'); }
      // Redeem before awaiting the helper so a racing second attach cannot win.
      delete job.ticket;
      clearTimeout(job.timer);
      job.timer = setTimeout(()=>stop(job),Math.min(30000,job.deadline-Date.now()));
      try {
        job.proc = job.attach(body.port);
        delete job.attach;
        const frame = await job.proc.read();
        active(job);
        verify(Object.keys(frame).length === 1);
        job.webReturn = 'http://localhost:'+body.port+'/callback';
        job.authorizeURL = authorizeURL('claude',frame.authorize_url,'',job.webReturn);
        job.expectedState = new URL(job.authorizeURL).searchParams.get('state');
        job.callbackPort = body.port;
        job.token = nonce();
        clearTimeout(job.timer);
        job.timer = setTimeout(()=>stop(job),job.deadline-Date.now());
        job.proc.closed.then(()=>{if (!job.busy && !job.failed) stop(job);});
        return {token:job.token,authorize_url:job.authorizeURL,expires_in:Math.max(1,Math.floor((job.deadline-Date.now())/1000))};
      } catch (error) {
        failedAttempt(job);
        if (error.publicBody) throw error;
        fail(503,'login_unavailable');
      }
    }
    const field = action === 'cancel' && Object.hasOwn(body,'ticket') ? 'ticket' : 'token';
    const job = nativeJob(field,body[field]);
    if (action === 'cancel') {
      if (job.callback || job.busy || job.committing) fail(410,'login_expired');
      stop(job);
      return {ok:true};
    }
    if (action === 'status') return {pending:true};
    if (job.busy || job.callback) fail(410,'login_expired');
    if (action === 'ready') {
      job.nativeReady = true;
      job.wake?.();
      return {ok:true};
    }
    if (!job.nativeReady) fail(410,'login_expired');
    const raw = body.callback;
    check(typeof raw === 'string' && raw.length <= 8192 && !/[\s\\#\u0000-\u001f\u007f\ufffd]/.test(raw));
    let url;
    try { url = new URL(raw); } catch { check(false); }
    const code = url.searchParams.get('code');
    check(raw.startsWith(job.webReturn+'?') && url.origin+url.pathname === job.webReturn && !url.username && !url.password &&
      [...url.searchParams.keys()].length === 2 && url.searchParams.getAll('code').length === 1 &&
      url.searchParams.getAll('state').length === 1 && url.searchParams.get('state') === job.expectedState &&
      code && code.length <= 4096 && !/[\s\u0000-\u001f\u007f\ufffd]/.test(code));
    const callback = job.webReturn+'?'+new URLSearchParams({code,state:job.expectedState});
    clearReturn(job);
    delete job.authorizeURL;
    job.callback = callback;
    job.wake?.();
    allowExchange(job);
    // Receipt is deliberately deferred to an authenticated browser poll.
    return {ok:true};
  }

  // A provider GET may deliver a code but cannot register a subscription.
  // Only the initiating browser's authenticated, CSRF-checked POST can.
  async function returnBrowser(url, actor) {
    if (url.origin !== secureOrigin()) fail(403,'forbidden');
    const params = url.searchParams;
    const google = url.pathname === '/oauth/gemini';
    if (google) check(params.getAll('state').length === 1 && random(params.get('state')));
    else check(!params.has('state'));
    const job = [...jobs.values()].find(j=>j.flow === 'browser' && j.webReturn === url.origin + url.pathname &&
      (!google || params.get('state') === j.expectedState));
    if (!job || job.busy || job.receipt || job.failed || job.callback) fail(410,'login_expired');
    active(job);
    if (job.sessionId !== actor.sessionId || job.role !== actor.role || job.revision !== actor.revision) fail(403,'forbidden');
    if (params.has('error')) {
      failedAttempt(job);
      return false;
    }
    // Once the return matches an authenticated challenge, a malformed
    // grant is terminal in both the popup and the original accounts tab.
    const code = params.get('code');
    const clean = new URLSearchParams({code});
    if (google) clean.set('state',job.expectedState);
    const callback = job.webReturn + '?' + clean;
    if (params.getAll('code').length !== 1 || !code || code.length > 4096 || /[\s\u0000-\u001f\u007f\ufffd]/.test(code) ||
        ['access_token','id_token','refresh_token','code_verifier'].some(field=>params.has(field)) || callback.length > 8192) {
      failedAttempt(job);
      fail(400,'invalid_request');
    }
    clearReturn(job);
    job.callback = callback;
    job.wake?.();
    allowExchange(job);
    return true;
  }

  // Let a matched, single-use grant finish its exchange near expiry.
  // No pending poll or invalid code can prolong an unapproved attempt.
  function allowExchange(job) {
    if (job.deadline - Date.now() >= 25000) return;
    clearTimeout(job.timer);
    job.deadline = Date.now()+25000;
    job.timer = setTimeout(()=>stop(job),25000);
  }

  async function login(input,key) {
    const {sessionId,role,revision,action,body} = input;
    if (!sessionId) fail(403,'forbidden');
    try {
      if (action === 'login/start') return await start(input,key);
      const job = jobs.get(body.state);
      if (!job) fail(410,'login_expired');
      if (job.sessionId !== sessionId) fail(403,'forbidden');
      if (job.role !== role || job.revision !== revision) {
        stop(job);
        fail(403,'forbidden');
      }
      if (body.wait) {
        check(job.flow === 'device' || job.flow === 'browser' || job.flow === 'islands');
        if (!job.ready && !job.callback && !job.receipt && !job.failed && !job.busy &&
            !(job.nativeReady && !job.authorizePublished)) {
          active(job);
          await waitForApproval(job,input.signal);
          active(job);
          if (input.signal?.aborted) fail(410,'login_expired');
          // The response can outlive a changed or revoked SSO grant.
          if (input.authorizeWrite && !await input.authorizeWrite()) fail(403,'forbidden');
          active(job);
          if (input.signal?.aborted) fail(410,'login_expired');
        }
      }
      if (job.receipt) {
        active(job);
        if (action === 'login/cancel') return {ok:true,cancelled:false};
        return job.receipt;
      }
      if (job.failed) {
        active(job);
        check(action === 'login/status' || action === 'login/cancel');
        stop(job);
        if (action === 'login/cancel') return {ok:true,cancelled:false};
        return {phase:'error',error:'로그인에 실패했습니다.'};
      }
      if (action === 'login/cancel') {
        if (job.exchanging) {
          if (!job.committing) stop(job);
          fail(409,'provider_key_unconfirmed',{saving:!!job.committing});
        }
        if (job.committing) return {ok:true,cancelled:false};
        stop(job);
        return {ok:true,cancelled:true};
      }
      if (job.busy) fail(409,'busy');
      active(job);
      if (action === 'login/status' && !job.ready && !job.callback) {
        const authorize = job.nativeReady && job.authorizeURL ? {authorize_url:job.authorizeURL} : {};
        if (job.nativeReady) job.authorizePublished = true;
        return {phase:'pending',...job.device,...authorize};
      }
      if (job.flow === 'code') {
        check(action === 'login/code');
        const [code,state] = body.code.split('#');
        check(state === job.expectedState);
        job.callback = job.webReturn + '?' + new URLSearchParams({code,state});
        allowExchange(job);
      } else check(job.device || job.flow ? action === 'login/status' : action === 'login/complete');
      job.busy = true;
      try {
        if (!job.device) {
          const callback = job.flow ? job.callback : body.callback;
          verify(typeof callback === 'string');
          delete job.callback;
          job.proc.write(callback);
          let frame = await job.proc.read();
          if (job.provider === 'openrouter') {
            verify(Object.keys(frame).length === 1 && frame.authorize_exchange === true);
            if (!await input.authorizeLogin()) fail(403,'forbidden');
            active(job);
            // Legacy clients keep their existing errors and cancellation
            // protocol. Only the web drawer can surface the cleanup warning.
            job.exchanging = job.flow === 'browser';
            job.proc.write('exchange');
            frame = await job.proc.read();
          }
          verify(Object.keys(frame).length === 1 && frame.ready === true);
        }
        if (!await input.authorizeLogin()) fail(403,'forbidden');
        active(job);
        job.committing = true;
        clearTimeout(job.timer);
        // Approval has finished. Bound the write independently, so a
        // successful final-second registration still has a receipt.
        job.deadline = Date.now()+15000;
        job.timer = setTimeout(()=>stop(job),15000);
        const receipt = await job.proc.result();
        active(job);
        // A dropped reply may be retried or polled by the same verified
        // session. Retain only the receipt; do not exchange the code again.
        dispose(job);
        job.receipt = receipt;
        clearTimeout(job.timer);
        job.deadline = Date.now()+30000;
        job.timer = setTimeout(()=>stop(job),30000);
        job.timer.unref();
        return receipt;
      } catch (err) {
        if (job.exchanging) {
          // Keep actionable failure codes for the drawer alongside the
          // possible-key warning. Never turn loss of access into a retry.
          if (['duplicate','provider_changed','upgrade_required','registration_uncertain'].includes(err.publicBody?.code)) {
            fail(err.status,err.publicBody.code,{check_provider_key:true});
          }
          fail([401,403].includes(err.status) ? err.status : 409,'provider_key_unconfirmed');
        }
        if (job.flow && job.committing && (!err.publicBody || ['login_unavailable','invalid_response','login_expired'].includes(err.publicBody.code))) {
          fail(502,'registration_uncertain');
        }
        throw err;
      } finally { if (!job.receipt) stop(job); }
    } catch (err) {
      // The SSO resolver throws a status-only error (no control DTO).
      if (err.publicBody || [401,403,503].includes(err.status)) throw err;
      fail(503,'login_unavailable');
    }
  }
  return Object.assign(login,{returnBrowser,browserAvailable,islandsLogin});
}
