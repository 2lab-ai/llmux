import { icon } from '/ui/icons.js';
import { isAdmin } from './shell.js';
import { usagePaths, windows, cleanLogs } from './analytics-data.js';
import { paintKeys, filterModels, openUser } from './analytics-users.js';
import { dashboard, drawLogs } from './analytics-dashboard.js';
import { X, option } from './analytics-format.js';

const tabs = { keys: '사용자별', stats: '통계', ledger: '기간별', perf: '성능', logs: '로그' };

export function createAnalytics(ctx) {
  const root = document.getElementById('v-users');
  const $ = selector => root.querySelector(selector);
  const view = { gran: 'day', heat: '24h', statsSpan: 7, perfSpan: 7, model: '', series: '', day: null, provider: '',
    level: '', search: '', frozen: false };
  let active = false, generation = 0, pending = false, timer;
  let tab = 'keys', windowKey = '24h', models = [], people = [], keys, doc;
  const live = id => id === generation && active && isAdmin(ctx.who);
  const busyLayer = () => document.querySelector('dialog[open]') || $('#an-picker').open || $('#an-person').open || document.getElementById('panel')?.open;
  const name = () => models.length > 1 ? '모델 ' + models.length + '개' : models[0] || '모든 모델';

  function enter(next) {
    tab = next;
    for (const b of root.querySelectorAll('[data-analytics]')) {
      if (b.dataset.analytics === tab) b.setAttribute('aria-current', 'page');
      else b.removeAttribute('aria-current');
    }
    $('#an-tools').hidden = tab !== 'keys';
    view.frozen = false;
    people = [];
    keys = doc = null;
    $('#an-body').replaceChildren();
    refresh();
  }

  function changeQuery() {
    $('#an-filter').textContent = name();
    $('#an-reset').hidden = !models.length;
    $('#an-body').replaceChildren();
    keys = null;
    $('#an-filter').disabled = true;
    people = [];
    refresh();
  }

  async function refresh(manual = false, poll = false) {
    if (!active || !isAdmin(ctx.who) || (tab === 'logs' && view.frozen)) return;
    const id = ++generation;
    const body = $('#an-body');
    pending = true;
    $('#an-refresh').disabled = true;
    if (!poll) $('#an-status').textContent = '불러오는 중…';
    try {
      let at;
      if (tab === 'keys') {
        // A manual read warms the store cache first. /users then joins its
        // server-side answer with current session metadata for this window.
        const [first, second] = usagePaths(windowKey, models, manual);
        const result = await ctx.get(first);
        if (!live(id)) return;
        if (!Array.isArray(result.tenants) || !Array.isArray(result.available_models) ||
            result.window !== windowKey || !Array.isArray(result.models) ||
            JSON.stringify([...result.models].sort()) !== JSON.stringify([...models].sort())) throw new Error();
        const info = await ctx.get(second);
        if (!live(id)) return;
        if (!Array.isArray(info.users) || info.error || info.window !== windowKey) throw new Error();
        keys = result;
        people = paintKeys(body, result, info.users);
        at = result.generated_ms || info.at;
      } else {
        const result = await ctx.get('/api/dashboard');
        if (!live(id)) return;
        doc = result;
        at = result.fetched_at_ms;
        if (tab === 'logs') {
          // Store and copy only the same bounded redacted form.
          doc = { logs: cleanLogs(result.logs || []) };
          drawLogs(body, doc.logs, view, toggleFreeze);
        } else dashboard(body, tab, result, view);
      }
      $('#an-status').textContent = X.time(at || Date.now()) + ' 기준';
      if (manual) ctx.toast('사용량을 갱신했습니다.');
    } catch {
      if (!live(id)) return;
      $('#an-status').textContent = '';
      if (poll && $('#an-logs')) {
        $('#an-status').textContent = '갱신 실패 · 이전 로그';
        return;
      }
      body.innerHTML = '<div class="list-error" role="alert">사용량을 불러오지 못했습니다. <button type="button" class="ui-btn" id="an-retry">다시 시도</button></div>';
    } finally {
      if (live(id)) {
        pending = false;
        $('#an-refresh').disabled = false;
        $('#an-filter').disabled = !keys;
      }
    }
  }

  function toggleFreeze() {
    view.frozen = !view.frozen;
    generation++;
    pending = false;
    $('#an-refresh').disabled = view.frozen;
    drawLogs($('#an-body'), doc.logs, view, toggleFreeze);
    if (!view.frozen) refresh();
  }

  function handleClick(event) {
    const button = event.target.closest('button');
    if (!button || !active) return;
    const { analytics, keyIndex } = button.dataset;
    if (analytics && analytics !== tab) return enter(analytics);
    if (button.id === 'an-refresh' || button.id === 'an-retry') return refresh(true);
    if (button.id === 'an-reset') { models = []; changeQuery(); return; }
    if (keyIndex != null && people[keyIndex]) return openUser($('#an-person'), people[keyIndex], keys, ctx);
    if (button.id === 'an-filter' && keys) {
      filterModels($('#an-picker'), keys, selected => { models = selected; changeQuery(); });
    }
  }

  function shortcuts(event) {
    if (!active || event.defaultPrevented || event.ctrlKey || event.altKey || event.metaKey || event.isComposing ||
        busyLayer() || event.target.closest('select,input,textarea,[contenteditable]')) return;
    const key = event.key;
    if (key === 'r') $('#an-refresh').click();
    else if (tab === 'keys' && key === 'w') {
      const select = $('#an-window');
      select.selectedIndex = (select.selectedIndex + 1) % select.options.length;
      select.dispatchEvent(new Event('change'));
    }
    else if (tab === 'keys' && key === 'f') $('#an-filter').click();
    else if (tab === 'logs' && (key === 'v' || key === 'Escape' && view.frozen)) $('#an-pause')?.click();
    else return;
    event.preventDefault();
  }

  function show() {
    if (!isAdmin(ctx.who) || active) return;
    active = true;
    root.innerHTML = `<header class="page-heading"><h1 class="page-title">사용량</h1>
      <div class="page-actions"><span id="an-status" role="status"></span>
      <button type="button" id="an-refresh" class="ui-btn" aria-keyshortcuts="r">${icon('refresh')}새로고침</button></div></header>
      <nav class="subnav" aria-label="사용량 보기">${Object.entries(tabs).map(([key, label]) =>
        `<button type="button" data-analytics="${key}">${label}</button>`).join('')}</nav>
      <div class="an-tools" id="an-tools"><select class="ui-input" aria-label="사용량 기간" id="an-window">
        ${Object.entries(windows).map(([k, label]) => option(k, label, windowKey)).join('')}</select>
        <button type="button" class="ui-btn" id="an-filter" aria-keyshortcuts="f" aria-haspopup="dialog" disabled></button>
        <button type="button" class="ui-btn" id="an-reset" hidden>필터 해제</button>
      </div><div id="an-body"></div>
      <ui-dialog id="an-picker" heading="모델 선택" size="sm" lang="ko"></ui-dialog>
      <ui-drawer id="an-person" mode="sheet" width="680" min-width="320" max-width="1040" resizable lang="ko" label="사용자 상세"></ui-drawer>`;
    $('#an-filter').textContent = name();
    $('#an-reset').hidden = !models.length;
    $('#an-window').onchange = event => { windowKey = event.target.value; changeQuery(); };
    root.addEventListener('click', handleClick);
    document.addEventListener('keydown', shortcuts);
    enter(tab);
    timer = setInterval(() => {
      if (tab === 'logs' && !document.hidden && !pending && !view.frozen && !busyLayer() && !window.getSelection()?.toString()) refresh(false, true);
    }, 5000);
  }
  function hide() {
    active = false;
    generation++;
    clearInterval(timer);
    keys = doc = null;
    people = [];
    root.removeEventListener('click', handleClick);
    document.removeEventListener('keydown', shortcuts);
    root.replaceChildren();
  }
  return { show, hide, refresh };
}
