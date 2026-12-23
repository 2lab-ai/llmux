import { icon } from '/ui/icons.js';
import {
  boardCard, bucketOf, clientGlyph, flagsOf, isAdmin, ownerOptions, pageOf, readFilters, sourceOf, statusGroups, statusName, taskGroups, taskQuery, tokenCount, validSid, taskTime, recentActivity,
} from './shell.js';

const X = window.X;
const E = X.esc;
const $ = id => document.getElementById(id);
const kinds = { running: '실행 중', waiting: '대기 중', done: '지난 작업' };
const counts = n => Number(n).toLocaleString('ko-KR');
const fallback = { running: '실행 중인 작업이 없습니다.', waiting: '대기 중인 작업이 없습니다.', done: '지난 작업이 없습니다.' };
const signedTime = ms => new Date(ms).toLocaleString('ko-KR');
function summary(rows, now) {
  const { counts: bins, total } = recentActivity(rows, now);
  const max = Math.max(1, ...bins);
  const bars = bins.map(n => `<i style="height:${n ? Math.round(18 * n / max) : 2}px"${n ? ' class="has-work"' : ''}></i>`).join('');
  return `<span class="task-history" aria-hidden="true">${bars}</span>
    <span>최근 30분<span class="since-label"> 내 활동</span> <strong>${counts(total)}개</strong></span>`;
}

function taskRow(c, admin, now) {
  const bucket = bucketOf(c);
  const title = String(c.title || '제목 없음');
  const owner = c.owner?.short || c.owner?.name || '미지정';
  const hue = Number(c.owner?.hue ?? 7);
  const flags = admin ? flagsOf(c) : [];
  if (admin && c.costIncomplete) flags.unshift({ text: `${X.partialUsd(c.costEst, true, c.group_rate)} · ${X.incompleteCost}`, tone: 'warn' });
  // Keep the session total in its own column. Above 80% the warning already names the fill.
  const fill = admin && c.context && !flags.some(f => f.id === 'context') ? `컨텍스트 ${Math.round(c.context.pct * 100)}%` : '';
  const sub = admin ? [fill, [c.project, c.branch !== 'HEAD' && c.branch].filter(Boolean).join(' / ')].filter(Boolean).join(' · ') : '';
  const start = c.first_ms ? X.when(c.first_ms) + ' 시작' : '';
  const source = sourceOf(c);
  const id = admin && validSid(c.sid) ? c.sid : null;
  const model = c.model?.replace(/^claude-/, '').replace(/-\d{8}$/, '');
  const started = c.first_ms ? '시작 ' + signedTime(c.first_ms) : '';
  const recent = c.last_ms ? '최근 활동 ' + signedTime(c.last_ms) : '';
  return `<li class="task-row task-grid" data-state="${bucket}">
    <span class="task-owner" title="${E(c.owner?.name || owner)}"><span class="ui-owner-badge" data-hue="${hue}">${E(owner)}</span></span>
    <span class="task-title">
      ${id ? `<button type="button" data-open-session="${E(id)}" class="task-link" title="${E(title)}">${E(title)}</button>` : `<span class="task-number">${E(source)} <span>${E(title)}</span></span>`}
      ${!admin && start ? `<span class="task-note">${E(start)}</span>` : ''}
      ${flags.length || sub ? `<span class="task-note">${flags.map(f => `<span class="${f.tone === 'danger' ? 'bad' : 'warn'}">${E(f.text)}</span>`).join(' ')} ${E(sub)}</span>` : ''}
    </span>
    <span class="task-status"><span class="state-icon" aria-hidden="true">${bucket === 'running' ? icon('play') : bucket === 'waiting' ? icon('clock') : icon('archive')}</span>${E(statusName(c))}</span>
    ${admin ? `<span class="task-origin" title="${E(c.kind || source)}">${X.mark(clientGlyph(c))}${E(source)}</span>` : ''}
    ${admin ? `<span class="task-model" title="${E(c.model)}">${X.mark(c.model, c.group)}${E(model || '—')}</span>
      <span class="task-tokens" title="입력 ${counts(c.tokens_in)} / 출력 ${counts(c.tokens_out)}">${X.n(tokenCount(c))}<span class="phone-unit"> 토큰</span></span>` : ''}
    <span class="task-requests"><span class="phone-unit">요청 </span>${counts(c.requests)}<span class="phone-unit">건</span>${c.errors ? `<span class="task-error" title="오류 ${counts(c.errors)}건">${icon('alert', { label: `오류 ${counts(c.errors)}건`, size: 13 })}</span>` : ''}</span>
    <span class="task-recent" title="${E([started, recent].filter(Boolean).join(' / '))}">${E(taskTime(c, now))}</span>
    ${id ? `<span class="task-caret">${icon('chevron-right', { size: 14 })}</span>` : ''}
  </li>`;
}

function pageLinks(key, page, pages) {
  if (pages < 2) return '';
  return `<nav class="result-pager" aria-label="${kinds[key]} 페이지">
    <button class="ui-btn" type="button" aria-label="${kinds[key]} 이전 페이지" data-page="${key}" data-dir="-1" ${!page ? 'disabled' : ''}>${icon('chevron-left')}</button>
    <span>${page + 1} / ${pages}</span>
    <button class="ui-btn" type="button" aria-label="${kinds[key]} 다음 페이지" data-page="${key}" data-dir="1" ${page + 1 === pages ? 'disabled' : ''}>${icon('chevron-right')}</button>
  </nav>`;
}

// Preview mode is deliberately conservative even against an administrator
// response. It never paints a title, prompt, identity, model or device.
function sample(rows) {
  return rows.map(({ status, client, last_ms, first_ms, requests, errors }, i) => ({
    sid: 'work-' + i, title: '작업 ' + (i + 1), status, client, last_ms, first_ms, requests, errors,
  }));
}

export function createTasks(ctx, onFilter) {
  const root = $('v-sessions');
  const admin = isAdmin(ctx.who);
  let filters = readFilters(new URLSearchParams(location.search), admin);
  let data, active = false, pending = false, revision = 0, limit = 600;
  let positions = {}, archiveOpen = null;
  const query = () => taskQuery(filters).toString();
  root.classList.toggle('team-only', !admin);
  root.innerHTML = `
    <header class="page-heading">
      <h1 class="page-title">작업</h1>
      <div id="s-summary" class="task-summary" title="최근 30분에 활동한 작업 수입니다. 각 막대는 마지막 활동 시각을 분 단위로 묶어 표시합니다."></div>
      <div class="page-actions"><ui-segmented id="s-layout" lang="ko"></ui-segmented></div>
    </header>
    <div id="s-toolbar" class="list-toolbar">
      <div class="list-status" id="s-status" role="group" aria-label="작업 상태">
        ${Object.entries({ all: '전체', ...kinds, ...(admin && { attention: '주의' }) }).map(([key, name]) =>
          `<button type="button" data-filter="${key}" aria-pressed="false"${key === 'attention' ? ' hidden' : ''}>${key === 'all' ? '' : '<i aria-hidden="true"></i>'}${name}<span></span></button>`).join('')}
      </div>
      <div class="list-tools">
        <label class="list-find">${icon('search')}<input class="ui-input" id="s-q" type="search" autocomplete="off" aria-label="작업 검색" placeholder="${admin ? '제목, 폴더, 지시 검색' : '작업 번호, 담당자 검색'}"></label>
        <select class="ui-input" id="s-user" aria-label="담당자"><option value="">담당자</option></select>
        <select class="ui-input" id="s-origin" aria-label="출처"><option value="">출처</option></select>
        <select class="ui-input" id="s-sort" aria-label="정렬">
          <option value="recent">최신순</option>${admin ? '<option value="tokens">토큰순</option>' : ''}<option value="requests">요청순</option>
        </select>
      </div>
    </div>
    <div id="s-error" role="alert" class="list-error" hidden></div>
    <div id="s-list" aria-busy="true"><div class="ui-skeleton is-block"></div></div>
    <ui-agent-inbox id="board" lang="ko" view="board" hidden></ui-agent-inbox>
    <div id="s-board-pages" hidden></div>
    <footer class="list-footer" id="s-footer"></footer>`;
  const board = $('board');
  const list = $('s-list');
  const select = (id, options, value, label) => {
    const element = $(id);
    const entries = [['', label], ...(value && !options.has(value) ? [[value, '목록에 없음']] : []), ...options];
    // Running counts change between polls. Relabel in place so an open menu keeps its choices.
    const same = entries.length === element.length && entries.every(([key], i) => element.options[i].value === key);
    if (!same) element.replaceChildren(...entries.map(([key]) => new Option('', key)));
    entries.forEach(([, name], i) => { if (element.options[i].textContent !== name) element.options[i].textContent = name; });
    element.value = value;
  };
  function controls() {
    if ($('s-q').value !== filters.q) $('s-q').value = filters.q;
    $('s-sort').value = filters.sort;
    $('s-layout').data = { label: '보기 방식', value: filters.layout, options: [
      { value: 'board', icon: 'board', label: '칸반' }, { value: 'list', icon: 'list', label: '목록' },
    ] };
    if (!data) return;
    const sources = new Map();
    for (const row of data.sessions) {
      const source = sourceOf(row);
      sources.set(source, source);
      if (admin && row.place === 'remote') sources.set('remote', '개인 PC');
      if (admin && row.place === 'host') sources.set('host', '이 호스트');
    }
    const byName = (a, b) => String(a[1]).localeCompare(b[1], 'ko');
    select('s-user', ownerOptions(data.sessions), filters.user, '담당자');
    select('s-origin', new Map([...sources].sort(byName)), filters.source, '출처');
    $('s-user').hidden = ctx.preview;
  }

  function paint() {
    if (!data || !active) return;
    const grouped = taskGroups(data.sessions, filters);
    const now = data.at || Date.now();
    X.setHTML($('s-summary'), summary(Object.values(grouped).flat(), now));
    const size = groups => Object.values(groups).reduce((n, rows) => n + rows.length, 0);
    const total = size(grouped);
    const flagged = size(statusGroups(grouped, 'attention'));
    const expanded = filters.status === 'done' || (archiveOpen ?? (!grouped.running.length && !grouped.waiting.length));
    const showBoard = filters.layout === 'board';
    for (const button of $('s-status').children) {
      const key = button.dataset.filter;
      button.setAttribute('aria-pressed', String(key === (filters.status || 'all')));
      button.querySelector('span').textContent = counts(key === 'all' ? total : key === 'attention' ? flagged : grouped[key].length);
      if (key === 'attention') button.hidden = !flagged && filters.status !== key;
    }
    const shown = statusGroups(grouped, filters.status);
    const visible = size(shown);
    const boardPages = $('s-board-pages');
    board.hidden = boardPages.hidden = !showBoard || !visible;
    list.hidden = !board.hidden;
    const links = [];
    const columns = [];
    let html = '';
    if (visible && !showBoard) {
      html = `<div class="task-head task-grid" aria-hidden="true">
        <span class="task-owner">담당자</span><span class="task-title">${admin ? '작업 이름' : '출처 및 작업 번호'}</span>
        <span class="task-status">상태</span>${admin ? '<span class="task-origin">출처</span>' : ''}
        ${admin ? '<span class="task-model">모델</span><span class="task-tokens">토큰</span>' : ''}
        <span class="task-requests">요청</span><span class="task-recent">경과 / 최근 활동</span>
      </div>`;
    }
    for (const [key, rows] of Object.entries(shown)) {
      const section = pageOf(rows, positions[key], showBoard ? 8 : 12);
      positions[key] = section.page;
      const pagination = pageLinks(key, section.page, section.pages);
      if (showBoard) {
        columns.push({ id: key, label: kinds[key], emptyText: fallback[key], cards: section.rows.map(c => {
          const card = boardCard(c, admin);
          if (admin && c.model) card.metrics.push({ text: String(c.model), glyph: X.providerOf(c.model, c.group), effort: c.effort || undefined });
          return card;
        }) });
        if (pagination) links.push(`<div>${kinds[key]} ${pagination}</div>`);
        continue;
      }
      if (!rows.length) continue;
      if (key === 'done' && !filters.status) {
        html += `<button type="button" id="s-archive" aria-expanded="${expanded}">${icon(expanded ? 'chevron-down' : 'chevron-right')}지난 작업 <span>${counts(rows.length)}</span></button>`;
        if (!expanded) continue;
      }
      html += `<ul class="task-group" aria-label="${kinds[key]}" data-group="${key}">${section.rows.map(c => taskRow(c, admin, now)).join('')}</ul>${pagination}`;
    }
    if (!visible) {
      html = data.sessions.length ? `<div class="list-empty"><strong>조건에 맞는 작업이 없습니다.</strong><button type="button" class="ui-btn" data-clear>필터 초기화</button></div>`
        : '<div class="list-empty"><strong>아직 작업이 없습니다.</strong>llmux를 통해 첫 요청을 보내면 이곳에 표시됩니다.</div>';
    }
    if (showBoard && visible) {
      board.data = { columns, openLabel: admin ? '작업 상세' : false, load: 'ready',
        announce: { needs: grouped.waiting.length, running: grouped.running.length } };
      X.setHTML(boardPages, links.join(''));
    }
    const focused = document.activeElement;
    const id = focused?.dataset.openSession;
    const wasArchive = focused?.id === 's-archive';
    X.setHTML(list, html);
    if (id && !focused.isConnected) list.querySelector(`[data-open-session="${CSS.escape(id)}"]`)?.focus({ preventScroll: true });
    if (wasArchive && !focused.isConnected) $('s-archive')?.focus({ preventScroll: true });
    const aux = filters.user ? data.auxBy?.[filters.user] : Object.values(data.auxBy || {}).reduce((n, v) => n + Number(v), 0);
    const more = data.total > data.sessions.length;
    X.setHTML($('s-footer'), `
      ${admin && (aux || filters.aux) ? `<label><input type="checkbox" id="s-aux" ${filters.aux ? 'checked' : ''}> 제목·요약 등 자동 호출 ${counts(aux || 0)}건 포함</label>` : ''}
      ${more ? `<span>전체 ${counts(data.total)}건 중 최근 ${counts(data.sessions.length)}건 기준</span>${limit < 10000 ? '<button class="ui-btn" type="button" data-older>이전 작업 불러오기</button>' : ''}` : ''}`);
  }

  async function refresh() {
    if (!active || pending || $('panel').hasAttribute('open')) return;
    pending = true;
    const token = ++revision;
    try {
      const next = await ctx.get(`/api/sessions?limit=${limit}${filters.aux ? '&aux=1' : ''}`);
      if (!active || token !== revision || !root.isConnected) return;
      if (!Array.isArray(next.sessions)) throw new Error();
      data = ctx.preview ? { total: next.total, sessions: sample(next.sessions) } : next;
      $('s-error').hidden = true;
      controls();
      paint();
    } catch {
      if (active && token === revision && root.isConnected) {
        $('s-error').hidden = false;
        $('s-error').innerHTML = `${data ? '작업을 갱신하지 못해 마지막 목록을 표시합니다.' : '작업 목록을 불러오지 못했습니다.'} <button class="ui-btn" type="button" data-retry>다시 시도</button>`;
        if (!data) list.replaceChildren();
      }
    } finally {
      if (token === revision) {
        pending = false;
        list.setAttribute('aria-busy', 'false');
      }
    }
  }
  function refetch() {
    revision++;
    pending = false;
    refresh();
  }
  function change(values) {
    const wasAux = filters.aux;
    filters = { ...filters, ...values };
    positions = {};
    archiveOpen = null;
    controls();
    paint();
    onFilter();
    if (filters.aux !== wasAux) refetch();
  }
  function restore() {
    const next = readFilters(new URLSearchParams(location.search), admin);
    if (taskQuery(next).toString() === query()) return;
    const reload = next.aux !== filters.aux;
    filters = next;
    positions = {};
    archiveOpen = null;
    controls();
    paint();
    if (reload) refetch();
  }
  root.addEventListener('input', e => { if (e.target.id === 's-q') change({ q: e.target.value }); });
  root.addEventListener('change', e => {
    const field = { 's-user': 'user', 's-origin': 'source', 's-sort': 'sort' }[e.target.id];
    if (field) change({ [field]: e.target.value });
    if (e.target.id === 's-aux') change({ aux: e.target.checked });
  });
  root.addEventListener('click', e => {
    const button = e.target.closest('button');
    if (!button) return;
    const { openSession, page, dir, filter } = button.dataset;
    if (openSession) ctx.openSession(openSession);
    if (filter) change({ status: filter === 'all' ? '' : filter });
    if (button.hasAttribute('data-clear')) { change(readFilters(new URLSearchParams(), admin)); $('s-q').focus(); }
    if (button.hasAttribute('data-retry')) refresh();
    if (button.hasAttribute('data-older')) { limit = Math.min(10000, limit * 2); refetch(); }
    if (button.id === 's-archive') { archiveOpen = button.getAttribute('aria-expanded') !== 'true'; paint(); }
    if (page) {
      positions[page] += Number(dir);
      paint();
      const group = list.querySelector(`[data-group="${page}"]`);
      const anchor = !list.hidden && group ? group : board;
      anchor.scrollIntoView({ block: 'start' });
      const target = anchor.querySelector('[data-open-session]') || root.querySelector(`[data-page="${page}"]:not(:disabled)`);
      target?.focus({ preventScroll: true });
    }
  });
  $('s-layout').addEventListener('ui-change', e => change({ layout: e.detail.value }));
  board.addEventListener('ui-open', e => { if (admin) ctx.openSession(e.detail.cardId); });
  document.addEventListener('llmux-marks', paint);
  return {
    query, restore, refresh, host: () => data?.host,
    selectOwner: tenant => change({ ...readFilters(new URLSearchParams(), admin), user: tenant || '' }),
    show() { active = true; restore(); controls(); paint(); refresh(); },
    hide() { active = false; revision++; pending = false; },
  };
}
