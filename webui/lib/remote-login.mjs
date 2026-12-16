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

function authorizeURL(provider, raw, key) {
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
  verify(redirect.test(uri) && Number(new URL(uri).port) > 0 && !params.has(router ? 'redirect_uri' : 'callback_url'));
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

function startProcess({loginHelper,daemon,configPath},provider,key) {
  // Both ends independently restrict injection to a literal loopback address.
  if (!isAbsolute(loginHelper) || !isAbsolute(configPath) ||
      !/^http:\/\/(?:127\.0\.0\.1|\[::1\]):\d{1,5}\/?$/.test(daemon)) fail(503,'login_unavailable');
  const env = {LLMUX_CONFIG:configPath};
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
      if (value.error === 'provider_changed') fail(412,'provider_changed');
      if (value.error === 'upgrade_required') fail(503,'upgrade_required');
      if (value.error === 'unconfigured') fail(503,'login_unavailable');
      if (value.error === 'gemini_missing') fail(422,'gemini_missing');
      if (value.error === 'duplicate') fail(409,'duplicate');
      if (value.error === 'uncertain') fail(502,'invalid_response');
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
  const ttl = options.loginTimeoutMs ?? 300000;
  function dispose(job) {
    job.proc?.stop();
    delete job.proc;
    delete job.device;
  }
  function stop(job) {
    clearTimeout(job.timer);
    jobs.delete(job.state);
    dispose(job);
  }
  function deviceFailed(job) {
    if (job.busy || !jobs.has(job.state)) return;
    // Retain only the scoped failure flag until the original browser polls.
    job.failed = true;
    dispose(job);
  }
  function active(job) {
    if (Date.now() >= job.deadline) stop(job);
    if (!jobs.has(job.state)) fail(410,'login_expired');
  }
  async function start({body:{provider,replace},sessionId,role,revision},key) {
    const previous = [...jobs.values()].find(job=>job.sessionId === sessionId);
    if (previous) {
      if (previous.committing && !previous.receipt) fail(409,'busy');
      const pending = !previous.receipt && !previous.failed && previous.deadline > Date.now() &&
        previous.role === role && previous.revision === revision;
      if (pending && !replace) fail(409,'login_pending');
      stop(previous);
      if (replace && !pending) fail(409,'stale');
    } else if (replace) fail(409,'stale');
    if (jobs.size >= 8) fail(409,'busy');
    const state = randomBytes(32).toString('base64url');
    const proc = startProcess(options,provider,key);
    const job = {state,sessionId,role,revision,provider,proc,deadline:Date.now()+ttl};
    jobs.set(state,job);
    job.timer = setTimeout(()=>stop(job),Math.min(ttl,30000));
    try {
      const initial = await proc.read();
      active(job);
      const reply = {ok:true,provider,state};
      if (provider === 'grok') {
        verify(Object.keys(initial).length === 2);
        job.device = deviceCode(initial);
        // The token stays in the child until a fresh authorized poll commits.
        proc.read().then(frame => {
          verify(Object.keys(frame).length === 1 && frame.ready === true);
          job.ready = true;
        }).catch(() => deviceFailed(job));
      } else {
        verify(Object.keys(initial).length === 1);
        reply.authorize_url = authorizeURL(provider,initial.authorize_url,key);
      }
      clearTimeout(job.timer);
      job.timer = setTimeout(()=>stop(job),job.deadline-Date.now());
      // A helper that exits early cannot receive another callback.
      proc.closed.then(() => {
        if (job.busy) return;
        if (provider !== 'grok') stop(job);
        else deviceFailed(job);
      });
      return reply;
    } catch (err) {
      stop(job);
      throw err;
    }
  }

  return async function login(input,key) {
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
        if (job.committing) return {ok:true,cancelled:false};
        stop(job);
        return {ok:true,cancelled:true};
      }
      if (job.busy) fail(409,'busy');
      active(job);
      if (action === 'login/status' && !job.ready) return {phase:'pending',...job.device};
      check(job.device ? action === 'login/status' : action === 'login/complete');
      job.busy = true;
      try {
        if (!job.device) {
          job.proc.write(body.callback);
          let frame = await job.proc.read();
          if (job.provider === 'openrouter') {
            verify(Object.keys(frame).length === 1 && frame.authorize_exchange === true);
            if (!await input.authorizeLogin()) fail(403,'forbidden');
            active(job);
            job.proc.write('exchange');
            frame = await job.proc.read();
          }
          verify(Object.keys(frame).length === 1 && frame.ready === true);
        }
        if (!await input.authorizeLogin()) fail(403,'forbidden');
        active(job);
        job.committing = true;
        clearTimeout(job.timer);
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
      } finally { if (!job.receipt) stop(job); }
    } catch (err) {
      // The SSO resolver throws a status-only error (no control DTO).
      if (err.publicBody || [401,403,503].includes(err.status)) throw err;
      fail(503,'login_unavailable');
    }
  };
}
