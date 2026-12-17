import { destination, isAdmin, pages, roles, sessionChanged, transport, validSid, viewsFor } from './shell.js';
import { createTasks } from './tasks.js';
import { createActivity } from './activity.js';
import { createDetail } from './detail.js';
import { createSubscriptions } from './subscriptions.js';
import { createSettings } from './settings.js';
import { createAnalytics } from './analytics.js';

const $ = id => document.getElementById(id);
const X = window.X;
const root = document.documentElement;
const scheme = matchMedia('(prefers-color-scheme: dark)');
const previewMode = url => url.searchParams.has('anon') || url.searchParams.has('shot');
const preview = previewMode(new URL(location.href));
const primary = { pools: 'accounts', access: 'settings', keys: 'settings' };
const pathOf = view => view === 'sessions' ? '/tasks' : '/' + view;
const roleDescription = {
  member: '팀 전체의 작업 상태를 볼 수 있습니다.',
  account_manager: '팀 작업을 보고 구독 계정과 사용자별 풀을 관리할 수 있습니다.',
  admin: '작업 상세와 원문을 열고 사용량, 구독, 데몬과 접근 권한을 관리할 수 있습니다.',
};
let principal, api, ctx, tasks, detail, current, view;
let stopped = false, checking = false, lastCheck = 0;
let rawSelection = null, rawId = 0;
const modules = new Map();
const bar = $('bar');

function paintBar() {
  if (stopped || !ctx) return;
  const user = ctx.who.user;
  bar.data = {
    brand: { label: 'llmux', href: '/', mark: true },
    nav: viewsFor(ctx.who).filter(key => !primary[key]).map(key => ({
      id: key, label: pages[key], href: pathOf(key), current: key === (primary[view] || view),
    })),
    status: preview ? { tone: 'idle', label: '미리보기' }
      : { tone: 'done', label: '연결됨', description: '웹 콘솔' },
    account: { name: user?.name || user?.email || roles[ctx.who.role], role: roles[ctx.who.role] },
    theme: root.dataset.theme || (scheme.matches ? 'dark' : 'light'),
  };
  bar.hidden = false;
}
bar.addEventListener('ui-navigate', event => {
  event.preventDefault();
  go(Object.hasOwn(pages, event.detail.id) ? event.detail.id : viewsFor(ctx.who)[0]);
});
bar.addEventListener('ui-theme-change', event => {
  const value = event.detail.theme;
  if (value !== 'light' && value !== 'dark') return;
  root.dataset.theme = value;
  try { localStorage.setItem('llmux-theme', value); } catch {}
  paintBar();
});
scheme.addEventListener('change', paintBar);

bar.addEventListener('ui-account', event => {
  event.preventDefault();
  const { role, user, logout } = ctx.who;
  $('account-name').textContent = user?.name || roles[role];
  $('account-email').textContent = user?.email || '';
  $('account-role').textContent = preview ? '미리보기에서는 작업 상태만 볼 수 있습니다.'
    : roles[role] + ' · ' + roleDescription[role];
  const nav = $('account-links');
  nav.replaceChildren();
  for (const key of ['pools', 'access', 'keys']) {
    if (!modules.has(key)) continue;
    const button = document.createElement('button');
    button.type = 'button';
    button.className = 'ui-btn';
    button.textContent = pages[key];
    button.onclick = () => { $('account').close(); go(key); };
    nav.append(button);
  }
  if (logout) {
    const url = parseURL(logout);
    if (url && url.pathname === '/auth/logout' && (url.protocol === 'https:' || url.origin === location.origin)) {
      const link = document.createElement('a');
      link.href = url.href;
      link.className = 'ui-btn';
      link.textContent = '로그아웃';
      nav.append(link);
    }
  }
  $('account').showModal();
});
function parseURL(value) {
  try { return new URL(value, location.href); } catch { return null; }
}

function routeURL(next) {
  const url = new URL(pathOf(next), location.origin);
  if (next === 'sessions') url.search = tasks.query();
  if (preview) url.searchParams.set('anon', '1');
  return url;
}
function replaceFilters() {
  if (stopped || view !== 'sessions') return;
  const url = routeURL('sessions');
  if (detail?.sid) url.searchParams.set('session', detail.sid);
  history.replaceState(history.state, '', url);
}
function openSession(sid) {
  if (stopped || !detail || !validSid(sid) || detail.sid === sid) return;
  const url = new URL(location.href);
  url.searchParams.set('session', sid);
  history[detail.sid ? 'replaceState' : 'pushState']({ panel: true }, '', url);
  detail.open(sid);
}
function closeSession() {
  if (stopped || !detail?.sid) return;
  detail.close();
  if (history.state?.panel) { history.back(); return; }
  const url = new URL(location.href);
  url.searchParams.delete('session');
  history.replaceState(null, '', url);
}
// A history entry identifies the layer, never its private contents. The
// selected row stays in memory for Forward and is dropped on a new identity.
function openRaw(row) {
  if (stopped || !detail || !Number.isSafeInteger(row?.id) || !Number.isSafeInteger(row.at_ms)) return;
  rawSelection = row;
  history.pushState({ ...history.state, raw: ++rawId }, '', location.href);
  X.openRaw(row, ctx);
}
$('raw-sheet').addEventListener('ui-close', () => {
  if (!stopped && history.state?.raw) history.back();
});

function go(next) {
  if (stopped || !modules.has(next)) return;
  const url = routeURL(next);
  if (location.href !== url.href) history.pushState(null, '', url);
  renderRoute();
}
function renderRoute() {
  if (stopped || !ctx) return;
  const url = new URL(location.href);
  if (previewMode(url) !== preview) { stop(); location.replace('/'); return; }
  const next = destination(ctx.who, url);
  X.closeRaw();
  if (detail?.sid && detail.sid !== next.session) detail.close();
  if (next.view !== view) {
    const target = modules.get(next.view);
    if (target !== current) current?.hide();
    const hadView = !!view;
    current = target;
    view = next.view;
    for (const key of Object.keys(pages)) $('v-' + key).hidden = key !== view;
    document.title = 'llmux · ' + pages[view];
    paintBar();
    current.show(view);
    if (hadView) {
      scrollTo(0, 0);
      $('main').focus({ preventScroll: true });
    }
  } else if (view === 'sessions') tasks.restore();
  if (url.pathname !== pathOf(view) || (url.searchParams.has('session') && !next.session)) {
    const canonical = routeURL(view);
    if (next.session) canonical.searchParams.set('session', next.session);
    history.replaceState(null, '', canonical);
  }
  if (next.session) detail?.open(next.session);
  if (history.state?.raw && history.state.raw === rawId && rawSelection) X.openRaw(rawSelection, ctx);
}
addEventListener('popstate', renderRoute);

function stop(status) {
  if (stopped) return;
  stopped = true;
  // A provider may have minted a long-lived key before access changed.
  // Leave only a generic reminder when destroying the authenticated UI.
  const checkProvider = !!document.querySelector('ui-drawer[open] [data-openrouter-warning]');
  api?.close();
  current?.hide();
  detail?.close();
  X.closeRaw();
  // Drop light and shadow roots together, including inactive views, hidden
  // forms, modal dialogs, toasts and overlays in body. Never reload a 403.
  const screen = document.createElement('main');
  screen.id = 'main';
  screen.innerHTML = '<div class="access-message" role="alert"><h1 class="page-title"></h1><a class="ui-btn is-primary" href="/"></a></div>';
  screen.querySelector('h1').textContent = status === 401 ? '로그인이 만료되었습니다.'
    : status === 403 ? '접근 권한이 변경되었습니다.' : '로그인 상태를 확인할 수 없습니다.';
  if (checkProvider) {
    const warning = document.createElement('p');
    warning.id = 'key-warning';
    warning.textContent = 'OpenRouter에서 새로 발급된 키가 있는지 확인하고 사용하지 않는 키만 폐기하세요.';
    screen.querySelector('h1').after(warning);
  }
  screen.querySelector('a').textContent = status === 401 ? '로그인' : '다시 확인';
  document.title = 'llmux';
  document.body.replaceChildren(screen);
  modules.clear();
  current = tasks = detail = ctx = api = principal = rawSelection = null;
}

function mount(who) {
  principal = who;
  const effective = preview ? { role: 'member', isAdmin: false, user: { name: '미리보기' } } : who;
  api = transport(effective, { onDenied: stop, preview });
  ctx = {
    who: effective, get: api.get, post: api.post, go, openSession, openRaw, preview,
    toast: message => { if (!stopped) X.toast(message); },
    showOwner: tenant => {
      if (stopped) return;
      tasks.selectOwner(tenant);
      go('sessions');
    },
  };
  tasks = createTasks(ctx, replaceFilters);
  modules.set('sessions', tasks);
  if (viewsFor(effective).includes('accounts')) {
    const subscriptions = createSubscriptions(ctx);
    modules.set('accounts', subscriptions);
    modules.set('pools', subscriptions);
  }
  if (isAdmin(effective)) {
    detail = createDetail(ctx, closeSession, () => tasks?.host());
    modules.set('activity', createActivity(ctx));
    modules.set('users', createAnalytics(ctx));
    const settings = createSettings(ctx);
    modules.set('settings', settings);
    modules.set('access', settings);
    modules.set('keys', settings);
  }
  $('gate').hidden = true;
  renderRoute();
}

// Re-check before starting the first poll, after returning to the tab and
// periodically even when the current view has no network traffic.
async function identify() {
  if (checking || stopped) return;
  checking = true;
  try {
    const r = await fetch('/api/whoami', { cache: 'no-store', redirect: 'error', signal: AbortSignal.timeout(12000) });
    if (stopped) return;
    if (!r.ok) { stop(r.status); return; }
    const next = await r.json();
    if (stopped) return;
    if (!viewsFor(next).length) { stop(403); return; }
    if (principal && sessionChanged(principal, next)) {
      stop(403);
      if (!$('key-warning')) location.replace('/');
      return;
    }
    lastCheck = Date.now();
    if (!principal) mount(next);
  } catch { stop(503); }
  finally { checking = false; }
}

async function tick() {
  if (stopped || document.hidden || checking) return;
  if (Date.now() - lastCheck >= 10000) await identify();
  if (stopped || document.hidden) return;
  if (current === tasks || view === 'activity') current?.refresh();
  if (!$('raw-sheet').hasAttribute('open')) detail?.refresh();
}
addEventListener('focus', () => { if (!document.hidden) identify(); });
document.addEventListener('visibilitychange', () => { if (!document.hidden) identify(); });
addEventListener('pagehide', event => { if (event.persisted) stop(); });
addEventListener('pageshow', event => { if (event.persisted) location.reload(); });
import('/ui/llmux-model-mark.js').then(X.setMarks, X.marksFailed);
identify();
setInterval(tick, 3000);
