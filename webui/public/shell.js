// Pure view rules shared by the shell, the task list and the request inspector.
export const pages = {
  accounts: '계정', pools: '사용자별 풀', sessions: '작업', users: '사용량', activity: '요청',
  settings: '설정', access: '웹 접근 권한', keys: 'API 키 권한',
};
export const roles = { admin: '관리자', account_manager: '계정 관리자', member: '일반 멤버' };
export const isAdmin = who => who?.role === 'admin' && who.isAdmin === true;
const validUuid = s => typeof s === 'string' && /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(s);
// Only a server-projected display ID or a link may use the managed prefix.
export const validSid = s => typeof s === 'string' && validUuid(s.replace(/^c-/, ''));

export function viewsFor(who) {
  if (isAdmin(who)) return Object.keys(pages);
  if (who?.role === 'account_manager') return ['accounts', 'pools', 'sessions'];
  return who?.role === 'member' ? ['sessions'] : [];
}

export function destination(who, url) {
  const paths = viewsFor(who);
  let path = url.pathname.replace(/^\/|\/$/g, '');
  if (!path) {
    const taskLink = ['session','layout','user','source','status','sort','aux','anon','shot']
      .some(key => url.searchParams.has(key));
    path = taskLink ? 'sessions' : paths[0];
  }
  if (path === 'tasks') path = 'sessions';
  const view = paths.includes(path) ? path : 'sessions';
  const sid = url.searchParams.get('session');
  return { view, session: isAdmin(who) && validSid(sid) ? sid : null };
}

export function sessionChanged(a, b) {
  return a.role !== b.role || a.isAdmin !== b.isAdmin || a.csrf !== b.csrf ||
    a.user?.email !== b.user?.email || a.user?.slackUserId !== b.user?.slackUserId;
}

const errorNames = {
  400: '입력한 값을 확인해 주세요.', 401: '다시 로그인해 주세요.', 403: '접근 권한이 없습니다.',
  404: '기록을 찾을 수 없습니다.', 409: '정보가 바뀌었습니다. 새로고침 후 다시 시도해 주세요.',
  422: '이 환경에서 지원하지 않는 작업입니다.', 429: '요청이 많습니다. 잠시 후 다시 시도해 주세요.',
  502: '데몬에서 응답을 받지 못했습니다.', 503: '서비스에 연결할 수 없습니다.',
};
function failure(status, body) {
  const hint = typeof body?.code === 'string' && typeof body?.error === 'string' &&
    /^[a-z_]+$/.test(body.code) && !/[<>]/.test(body.error) ? body.error : '';
  const text = typeof hint === 'string' && hint ? hint.slice(0, 240) : errorNames[status] || '응답을 확인할 수 없습니다.';
  return Object.assign(new Error(text), { status, body });
}

// A transport belongs to exactly one verified identity. Revocation invalidates
// reads already underway as well as callbacks that retained the old context.
export function transport(who, { send = fetch, onDenied, preview = false } = {}) {
  const scope = new AbortController();
  const close = () => scope.abort();
  const ensureOpen = () => { if (scope.signal.aborted) throw failure(401); };
  async function request(path, method, value) {
    ensureOpen();
    const write = method === 'POST';
    if (!/^\/api\/[a-z0-9/-]+(?:\?[^#]*)?$/i.test(path)) throw failure(400);
    const endpoint = path.split('?')[0];
    const control = endpoint === '/api/control' || endpoint.startsWith('/api/control/');
    const canManage = who?.role === 'account_manager' && control;
    if ((!isAdmin(who) && !canManage && endpoint !== '/api/sessions') ||
        (preview && endpoint !== '/api/sessions') ||
        (write && (preview || !who?.csrf || !(control || endpoint === '/api/access')))) throw failure(403);

    const options = { method, signal: scope.signal, credentials: 'same-origin', redirect: 'error', cache: 'no-store' };
    if (write) {
      options.headers = { 'content-type': 'application/json', 'x-llmux-csrf': who.csrf };
      options.body = JSON.stringify(value);
    }
    const response = await send(path + (preview ? (path.includes('?') ? '&anon' : '?anon') : ''), options);
    const body = await response.json().catch(() => null);
    ensureOpen();
    if (response.status === 401 || response.status === 403) {
      close();
      onDenied?.(response.status);
    }
    if (!response.ok || !body || typeof body !== 'object') throw failure(response.status, body);
    return body;
  }
  return { get: path => request(path, 'GET'), post: (path, value) => request(path, 'POST', value), close };
}

const sources = ['Claude Code', 'Codex', 'Antigravity', 'soma-work', 'soma', 'SDK', '기타'];
export const sourceOf = row => sources.includes(row.client) ? row.client : '기타';
// Session origin follows the client protocol, not the provider mark beside the model.
export const clientGlyph = c => c.kind === 'Codex' ? 'openai' : c.kind === 'Antigravity' ? 'gemini' : c.kind ? 'claude' : undefined;
const pick = (value, list, fallback = '') => list.includes(value) ? value : fallback;
export function readFilters(params, admin) {
  const user = params.get('user') || '';
  return {
    user: admin || /^[a-zA-Z0-9_-]{18}$/.test(user) ? user : '',
    source: pick(params.get('source'), admin ? [...sources, 'remote', 'host'] : sources),
    status: pick(params.get('status'), ['running', 'waiting', 'done', ...(admin ? ['attention'] : [])]),
    sort: pick(params.get('sort'), admin ? ['tokens', 'requests'] : ['requests'], 'recent'),
    layout: pick(params.get('layout'), ['list'], 'board'),
    aux: admin && params.get('aux') === '1',
    q: '',
  };
}

// Prompt searches stay in memory, never in a URL or browser history.
export function taskQuery(f) {
  const params = new URLSearchParams();
  for (const key of ['user', 'source', 'status']) if (f[key]) params.set(key, f[key]);
  if (f.sort !== 'recent') params.set('sort', f.sort);
  if (f.layout === 'list') params.set('layout', 'list');
  if (f.aux) params.set('aux', '1');
  return params;
}

export const tokenCount = c => (Number(c.tokens_in) || 0) + (Number(c.tokens_out) || 0);
export const bucketOf = c => c.status === 'running' ? 'running'
  : c.status === 'waiting' || c.status === 'stalled' ? 'waiting' : 'done';
export const statusName = c => ({ running: '실행 중', waiting: '입력 대기', stalled: '도구 대기', idle: '유휴', past: '지난 작업' }[c.status] || '지난 작업');
// Flags come with administrator cards only: some name a cost, and the member summary has no such field.
// They ask for a look while the work is active. The status already says 도구 대기, so 'stuck' adds no text.
export const needsLook = c => bucketOf(c) !== 'done' && c.flags?.length > 0;
export const flagsOf = c => (c.flags || []).filter(f => f.id !== 'stuck');
const flagGlyphs = { long: 'clock', context: 'context' };
const matches = (fields, q) => fields.some(value => String(value ?? '').normalize().toLowerCase().includes(q));

export function taskGroups(rows, filters) {
  const groups = { running: [], waiting: [], done: [] };
  const q = filters.q?.trim().normalize().toLowerCase();
  for (const c of rows) {
    if (filters.user && c.owner?.tenant !== filters.user) continue;
    if (filters.source && sourceOf(c) !== filters.source && c.place !== filters.source) continue;
    if (q && !matches([c.title, c.cwd, c.branch, c.firstPrompt, c.lastPrompt, c.owner?.name,
      c.sid, c.model, c.client, c.owner?.short], q)) continue;
    groups[bucketOf(c)].push(c);
  }
  const rank = filters.sort === 'tokens' ? tokenCount : filters.sort === 'requests' ? c => c.requests : c => c.last_ms;
  for (const rows of Object.values(groups)) rows.sort((a, b) => rank(b) - rank(a) || b.last_ms - a.last_ms);
  return groups;
}

// The groups a status choice shows. 주의 keeps each flagged task in its own group and leaves out
// a group without one, whose empty text would say that nothing is running.
export function statusGroups(groups, status) {
  if (status !== 'attention') return status ? { [status]: groups[status] } : groups;
  return Object.fromEntries(Object.entries(groups)
    .map(([key, rows]) => [key, rows.filter(needsLook)]).filter(([, rows]) => rows.length));
}

// Key values with display names, sorted by name. A running count follows the name.
export function ownerOptions(rows) {
  const owners = new Map();
  for (const { owner, status } of rows) {
    if (!owner?.tenant) continue;
    const running = (owners.get(owner.tenant)?.running || 0) + (status === 'running');
    owners.set(owner.tenant, { name: String(owner.short || owner.name), running });
  }
  return new Map([...owners].sort((a, b) => a[1].name.localeCompare(b[1].name, 'ko'))
    .map(([tenant, { name, running }]) => [tenant, running ? `${name} · 실행 ${running}` : name]));
}

export function pageOf(rows, index, size) {
  const pages = Math.max(1, Math.ceil(rows.length / size));
  const page = Math.min(pages - 1, Math.max(0, index || 0));
  return { rows: rows.slice(page * size, (page + 1) * size), page, pages };
}

export function boardCard(c, admin = false) {
  const owner = c.owner;
  const glyph = admin && clientGlyph(c);
  const context = admin && c.context;
  return {
    id: c.sid, title: c.title, status: bucketOf(c), statusText: statusName(c), since: (c.status === 'running' ? c.first_ms : c.last_ms) || undefined,
    badge: owner ? { text: owner.short || owner.name, hue: owner.hue ?? 7, title: owner.name } : undefined,
    lead: glyph ? { glyph, title: c.kind } : undefined,
    attention: !!admin && needsLook(c),
    // The board tints only the glyph of a warning, so every one carries a glyph.
    // The context ring already shows its number and tone.
    metrics: [
      ...(admin && c.costIncomplete ? [{ text: c.costEst > 0 ? '일부 비용 미포함' : '비용 — · 일부 비용 미포함', tone: 'warn', glyph: 'issue' }] : []),
      ...(admin && c.group_rate && c.costEst > 0 ? [{ text: '기본 단가 포함' }] : []),
      ...(admin ? flagsOf(c) : []).filter(f => !context || f.id !== 'context')
        .map(f => ({ text: f.text, tone: f.tone === 'danger' ? 'danger' : 'warn', glyph: flagGlyphs[f.id] || 'issue' })),
      { text: sourceOf(c) }, { text: `요청 ${c.requests}건` },
    ],
    ...(context && {
      contextPct: Math.round(context.pct * 100),
      contextLevel: c.flags?.find(f => f.id === 'context')?.tone || '',
      titles: { context: `최근 메인 응답 기준 ${context.used.toLocaleString('ko-KR')} / ${context.window.toLocaleString('ko-KR')} 토큰` },
    }),
    details: [c.first_ms && `시작  ${new Date(c.first_ms).toLocaleString('ko-KR')}`,
      c.last_ms && `최근 활동  ${new Date(c.last_ms).toLocaleString('ko-KR')}`,
      c.errors && `오류 ${c.errors}건`].filter(Boolean),
    rows: ['usage'], ...(admin && { costUsd: c.costIncomplete && !c.costEst ? undefined : c.costEst }),
  };
}

// Endpoint origin is independent of the model that eventually served a request.
export const requestOrigin = r => r.endpoint === 'google' ? 'Google' : r.endpoint === 'open_ai' ? 'OpenAI' : 'Anthropic';
export function sessionIdOf(row) {
  if (row.user_id == null) return validSid(row.sid) ? row.sid : null;
  if (typeof row.user_id !== 'string') return null;
  let sid;
  try { sid = JSON.parse(row.user_id)?.session_id; }
  catch { sid = /(?:^|_)session_([0-9a-f-]{36})$/.exec(row.user_id)?.[1]; }
  return validUuid(sid) ? sid : null;
}

/** 499: the client hung up before it got an answer. Nothing failed. */
export const requestState = r => r.live ? 'running' : r.aborted || (r.status >= 400 && r.status !== 499) ? 'failed' : 'done';

export function activityRows(doc, filters) {
  const q = filters.q?.trim().normalize().toLowerCase();
  const rows = [];
  for (const [items, live] of [[doc.activity.in_flight, true], [doc.activity.completed, false]]) {
    for (const r of items) {
      const status = requestState({ ...r, live });
      if (filters.status && filters.status !== status) continue;
      if (q && !matches([r.id, r.model, r.account, r.msg_kind, r.kind, r.client_name, r.tenant, r.status,
        r.path, requestOrigin(r)], q)) continue;
      const at = live ? r.started_at_ms : r.at_ms;
      rows.push({ ...r, live, at, duration: live ? (filters.now ?? Date.now()) - at : r.duration_ms });
    }
  }
  const rank = filters.sort === 'output' ? r => r.tokens?.output || 0 : filters.sort === 'duration' ? r => r.duration
    : filters.sort === 'cost' ? r => r.cost_usd || 0 : r => r.at;
  return rows.sort((a, b) => rank(b) - rank(a) || b.at - a.at || b.id - a.id);
}

// Report elapsed time only while a task is running. Waiting/idle activity
// describes the last observation, not a measured wait start or completion.
export function taskTime(row, now) {
  const live = row.status === 'running';
  const baseline = live ? row.first_ms : row.last_ms;
  if (!baseline) return '—';
  const seconds = Math.max(0, (now - baseline) / 1000);
  if (seconds < 10) return live ? '방금 시작' : '방금';
  const minutes = Math.floor(seconds / 60);
  const hours = Math.floor(minutes / 60);
  const days = Math.floor(hours / 24);
  const label = days ? days + '일' : hours ? hours + '시간' + (live && minutes % 60 ? ' ' + (minutes % 60) + '분' : '')
    : minutes ? minutes + '분' : Math.floor(seconds) + '초';
  return label + (live ? '째' : ' 전');
}

export function recentActivity(rows, now) {
  const counts = Array(30).fill(0);
  let total = 0;
  for (const row of rows) {
    if (!row.last_ms) continue;
    const age = Math.max(0, Math.floor((now - row.last_ms) / 60000));
    if (age < counts.length) { counts[counts.length - 1 - age]++; total++; }
  }
  return { counts, total };
}
