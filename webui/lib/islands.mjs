// The native client uses its existing API address and a single issued key.
// This is a bounded TLS adapter, never a session-to-administrator exchange.
const reads = new Set(['dashboard', 'login/status']);
const writes = new Set(['pause-account','remove-account','pools/assign','keys/pools',
  'login/start','login/complete','login/cancel']);
const loopback = new Set(['127.0.0.1','::1','::ffff:127.0.0.1']);
const issued = /^lmk-[a-zA-Z0-9_-]{43}$/;

// Caddy terminates TLS and replaces these forwarded headers. Keep the
// upstream destination local, and never follow a redirect with a key.
export async function islands(req, url, {origin, daemon, readBody}, send) {
  const error = status => send({ error:{message:'Subscription management unavailable'} }, status);
  const name = url.pathname.slice('/llmux/'.length);
  if (!(req.method === 'GET' ? reads : req.method === 'POST' ? writes : new Set()).has(name)) return error(403);
  const headers = req.headers;
  const authority = headers['x-forwarded-host'] || headers.host;
  const forwarded = 'https://' + authority;
  if (!origin?.startsWith('https://') || !loopback.has(req.socket.remoteAddress) ||
      headers['x-forwarded-proto'] !== 'https' ||
      (forwarded !== origin && !(authority?.endsWith(':443') && forwarded.slice(0,-4) === origin && !/:\d+$/.test(origin))) ||
      !/^http:\/\/(?:127\.0\.0\.1|\[::1\]):\d{1,5}\/?$/.test(daemon) ||
      headers.origin || headers.authorization || headers.cookie || headers['sec-fetch-site']) return error(403);
  const key = headers['x-api-key'];
  if (typeof key !== 'string' || !issued.test(key)) return error(401);
  let suffix = '';
  if (name === 'login/status') {
    const state = url.searchParams.get('state');
    if (url.searchParams.size !== 1 || !/^[a-zA-Z0-9_-]{43}$/.test(state || '')) return error(400);
    suffix = '?state=' + state;
  } else if (url.search) return error(400);
  const body = req.method === 'POST' ? JSON.stringify(await readBody(req)) : undefined;
  if (body && Buffer.byteLength(body) > 16384) return error(413);
  try {
    const response = await fetch(daemon.replace(/\/$/,'') + '/llmux/islands/' + name + suffix, {
      method:req.method, body, redirect:'error', signal:AbortSignal.timeout(45000),
      headers:{'x-api-key':key, 'content-type':'application/json'}
    });
    if (!response.ok) {
      await response.body?.cancel();
      return error([400,401,403,404,409,410,412,422,426,429,503].includes(response.status) ? response.status : 502);
    }
    if (response.headers.get('x-llmux-islands') !== 'subscriptions-v1') {
      await response.body?.cancel();
      return error(502);
    }
    const value = await response.json();
    if (name === 'dashboard' && value.access_role !== 'account_manager') return error(502);
    if (JSON.stringify(value).includes(key)) return error(502);
    return send(value,200);
  } catch { return error(502); }
}
