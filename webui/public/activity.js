import { icon } from '/ui/icons.js';
import { activityRows, pageOf, requestOrigin, sessionIdOf } from './shell.js';

const X = window.X;
const E = X.esc;
const $ = id => document.getElementById(id);
const kinds = { user: '지시', sdk: 'SDK', subagent: '에이전트', count: '토큰 계산', title: '제목', status: '상태',
  other: '응답', suggest: '입력 제안', progress: '진행 요약', compact: '압축', security: '안전 검토', summary: '요약', quota: '한도', recap: '요약', audit: '감사' };
const statusOf = row => row.live ? '실행 중' : row.aborted || row.status === 499 ? '중단' : row.status ?? '—'; // 499: the client hung up
const kindOf = row => kinds[row.msg_kind] || row.msg_kind || row.kind_detail || '요청';
const rawAvailable = r => !r.live && Number.isSafeInteger(r.id) && Number.isSafeInteger(r.at_ms);
const time = r => X.time(r.at);
const keyOf = r => String(r.id) + ':' + r.at;
const who = r => r.client_name || r.tenant || '—';

function copyText(rows) {
  return rows.map(r => [time(r), '#' + r.id, requestOrigin(r), kindOf(r), r.model, r.account, who(r), statusOf(r),
    X.ms(r.duration), X.n(X.count(r.tokens, 'output')), X.requestCost(r)].join('\t')).join('\n');
}

function requestRow(row, index, expanded) {
  const status = row.live ? 'running' : row.status >= 400 || row.aborted ? 'failed' : 'done';
  const raw = rawAvailable(row);
  // The detail controls occupy a sibling row. A page index can move on every poll.
  const target = part => `data-request-target="${E(keyOf(row))}:${part}"`;
  const sid = sessionIdOf(row);
  const label = `요청 #${row.id}${expanded ? ' 접기' : ' 펼치기'}`;
  const state = `<span class="req-state" data-state="${status}">${E(statusOf(row))}</span>`;
  const fields = [
    ['유형', kindOf(row)], ['경로', [row.method, row.path].filter(Boolean).join(' ')],
    ['모델', row.model], ['계정', row.account], ['요청자', who(row)], ['첫 바이트', X.ms(row.ttfb_ms)],
    ['첫 토큰', X.ms(row.ttft_ms)], ['입력', X.n(X.count(row.tokens, 'input'))], ['출력', X.n(X.count(row.tokens, 'output'))],
    ['캐시 읽기', X.n(row.tokens?.cache_read)], ['캐시 쓰기', X.n(row.tokens?.cache_creation)],
    ['예상 비용', row.live ? null : X.requestCost(row)], ['입력 미리보기', row.excerpt],
  ];
  return `<tr class="req-row" data-index="${index}" data-id="${E(row.id)}" data-open="${expanded}">
    <td class="req-time"><button class="req-toggle" type="button" aria-label="${E(label)}" aria-expanded="${expanded}" ${target('expand')} data-expand="${index}">${icon(expanded ? 'chevron-down' : 'chevron-right', { size: 14 })}${E(time(row))}</button></td>
    <td class="req-code">${state}</td>
    <td class="req-model" title="${E(row.model)}">${X.mark(row.model, row.group)}${E(row.model || '—')}</td>
    <td class="req-kind">${E(kindOf(row))}</td>
    <td class="req-origin">${requestOrigin(row)}</td>
    <td class="req-person" title="${E(who(row))}">${E(who(row))}</td>
    <td class="req-account" title="${E(row.account)}">${E(X.short(row.account))}</td>
    <td class="req-duration">${X.ms(row.duration)}</td>
    <td class="req-output">${X.n(X.count(row.tokens, 'output'))}<span class="phone-unit"> 토큰</span></td>
    <td class="req-cost">${E(X.requestCost(row))}</td>
    <td class="req-raw">${raw ? `<button type="button" class="ui-btn is-quiet" aria-label="요청 #${row.id} 원문" ${target('raw')} data-raw="${index}">원문</button>` : ''}</td>
  </tr>${expanded ? `<tr class="req-detail"><td colspan="11">
    <div class="req-detail-head"><strong>요청 #${E(row.id)}</strong>
      ${sid ? `<button class="ui-btn" type="button" ${target('task')} data-task="${E(sid)}">작업 보기</button>` : ''}
      <button class="ui-btn" type="button" ${target('copy')} data-copy-row="${index}">${icon('copy')}행 복사</button>
    </div>
    <dl>${fields.filter(([name, value]) => value && (value !== '—' || name === '예상 비용')).map(([name, value]) => `<div><dt>${name}</dt><dd>${E(value)}</dd></div>`).join('')}</dl>
    ${row.priced === false ? `<p class="hint">${X.incompleteCost} · ${row.cost_usd > 0 ? '+?는 확인된 금액만 더한 값입니다.' : '비용을 알 수 없습니다.'}</p>` : ''}
    ${row.live ? '<p class="hint">요청이 끝나면 원문을 확인할 수 있습니다.</p>' : ''}
  </td></tr>` : ''}`;
}

export function createActivity(ctx) {
  const root = $('v-activity');
  const filters = { status: '', q: '', sort: 'recent', now: null };
  let active = false, paused = false, revision = 0, pending = false;
  let data, expanded = null, page = 0, size = 25, shown = [];
  root.innerHTML = `
    <header class="page-heading">
      <h1 class="page-title">요청</h1><span class="hint" id="a-rate"></span>
      <div class="page-actions">
        <button type="button" id="a-copy" class="ui-btn" disabled>${icon('copy')}목록 복사</button>
        <button type="button" id="a-pause" class="ui-btn" aria-pressed="false">${icon('pause')}갱신 정지</button>
      </div>
    </header>
    <div class="list-toolbar">
      <div class="list-status" id="a-status" role="group" aria-label="요청 상태">
        ${Object.entries({ all: '전체', running: '실행 중', done: '완료', failed: '오류·중단' }).map(([key, name]) =>
          `<button type="button" data-filter="${key}" aria-pressed="false">${key === 'all' ? '' : '<i aria-hidden="true"></i>'}${name}<span></span></button>`).join('')}
      </div>
      <div class="list-tools">
        <label class="list-find">${icon('search')}<input type="search" id="a-q" class="ui-input" autocomplete="off" placeholder="모델, 계정, 상태 검색" aria-label="요청 검색"></label>
        <select class="ui-input" id="a-sort" aria-label="요청 정렬"><option value="recent">최신순</option><option value="duration">소요 시간순</option><option value="output">출력 토큰순</option><option value="cost">비용순</option></select>
        <select class="ui-input" id="a-size" aria-label="페이지당 요청"><option value="25">25건씩</option><option value="50">50건씩</option><option value="100">100건씩</option></select>
      </div>
    </div>
    <div id="a-error" role="alert" class="list-error" hidden></div>
    <div id="a-empty" class="list-empty" role="status">요청을 불러오는 중…</div>
    <table class="req-table" aria-label="최근 요청" hidden>
      <thead><tr>${['시각','상태','모델','종류','출처','요청자','계정','소요 시간','출력 토큰','예상 비용','원문'].map(name => `<th scope="col">${name}</th>`).join('')}</tr></thead>
      <tbody id="a-rows"></tbody>
    </table>
    <nav class="result-pager" id="a-pages" aria-label="요청 페이지" hidden>
      <button class="ui-btn" type="button" id="a-prev" aria-label="이전 페이지">${icon('chevron-left')}</button>
      <span id="a-count"></span>
      <button class="ui-btn" type="button" id="a-next" aria-label="다음 페이지">${icon('chevron-right')}</button>
    </nav>`;

  function paint() {
    if (!data || !active) return;
    const all = activityRows(data, { ...filters, status: '' });
    const counts = { all: all.length, running: 0, done: 0, failed: 0 };
    for (const r of all) counts[r.live ? 'running' : r.aborted || r.status >= 400 ? 'failed' : 'done']++;
    for (const button of $('a-status').children) {
      const key = button.dataset.filter;
      button.setAttribute('aria-pressed', String(key === (filters.status || 'all')));
      button.querySelector('span').textContent = counts[key].toLocaleString('ko-KR');
    }
    const rows = filters.status ? activityRows(data, filters) : all;
    const slice = pageOf(rows, page, size);
    page = slice.page;
    shown = slice.rows;
    const hasRows = rows.length > 0;
    const rate = data.totals?.rpm_5m;
    $('a-rate').textContent = paused ? X.time(filters.now) + ' 기준' : Number.isFinite(rate) ? `최근 5분 평균 ${rate.toFixed(1)}건/분` : '';
    $('a-copy').disabled = !hasRows;
    $('a-copy').title = `현재 페이지 ${shown.length}건 복사`;
    $('a-pages').hidden = slice.pages < 2;
    $('a-prev').disabled = !page;
    $('a-next').disabled = page + 1 === slice.pages;
    $('a-count').textContent = `${page + 1} / ${slice.pages}`;
    $('a-empty').hidden = hasRows;
    if (!hasRows) $('a-empty').innerHTML = filters.q || filters.status
      ? '조건에 맞는 요청이 없습니다. <button type="button" class="ui-btn" id="a-reset">필터 초기화</button>'
      : '최근 요청이 없습니다. 새 요청이 들어오면 여기에 표시됩니다.';
    root.querySelector('table').hidden = !hasRows;
    const focus = document.activeElement;
    const target = focus?.dataset.requestTarget;
    X.setHTML($('a-rows'), shown.map((row, i) => requestRow(row, i, keyOf(row) === expanded)).join(''));
    if (target && !focus.isConnected) {
      root.querySelector(`[data-request-target="${CSS.escape(target)}"]`)?.focus({ preventScroll:true });
    }
  }

  async function refresh() {
    if (!active || pending || paused || $('raw-sheet').hasAttribute('open') || $('panel').hasAttribute('open')) return;
    const token = ++revision;
    pending = true;
    try {
      const next = await ctx.get('/api/dashboard');
      if (token !== revision || !active || !root.isConnected) return;
      if (!Array.isArray(next.activity?.completed) || !Array.isArray(next.activity?.in_flight)) throw new Error();
      data = next;
      filters.now = Date.now();
      $('a-error').hidden = true;
      paint();
    } catch {
      if (token === revision && active && root.isConnected) {
        if (!data) $('a-empty').hidden = true;
        $('a-error').hidden = false;
        $('a-error').innerHTML = `${data ? '갱신에 실패해 마지막 요청을 표시합니다.' : '요청을 불러오지 못했습니다.'} <button class="ui-btn" type="button" id="a-retry">다시 시도</button>`;
      }
    } finally { if (token === revision) pending = false; }
  }
  function togglePause() {
    paused = !paused;
    pending = false;
    revision++;
    $('a-pause').setAttribute('aria-pressed', String(paused));
    $('a-pause').innerHTML = paused ? icon('play') + '갱신 재개' : icon('pause') + '갱신 정지';
    paint();
    if (!paused) refresh();
  }
  function changed() { page = 0; expanded = null; paint(); }
  function move(delta) {
    page += delta;
    expanded = null;
    paint();
    root.scrollIntoView({ block: 'start' });
    $('a-rows').querySelector('[data-expand]')?.focus({ preventScroll: true });
  }
  $('a-q').addEventListener('input', e => { filters.q = e.target.value; changed(); });
  $('a-sort').addEventListener('change', e => { filters.sort = e.target.value; changed(); });
  $('a-size').addEventListener('change', e => { size = Number(e.target.value); changed(); });
  $('a-copy').addEventListener('click', () => X.copy(copyText(shown), `요청 ${shown.length}건`));
  $('a-prev').addEventListener('click', () => move(-1));
  $('a-next').addEventListener('click', () => move(1));
  $('a-pause').addEventListener('click', togglePause);
  root.addEventListener('keydown', e => {
    if (e.altKey || e.metaKey || e.ctrlKey || e.target.matches('input,select')) return;
    const index = e.target.dataset.expand;
    if (index == null) return;
    const next = { ArrowDown: Number(index) + 1, ArrowUp: Number(index) - 1, Home: 0, End: shown.length - 1 }[e.key];
    if (next != null) {
      e.preventDefault();
      root.querySelector(`[data-expand="${next}"]`)?.focus();
    }
    if (e.key === 'Escape' && expanded) { expanded = null; paint(); }
  });
  root.addEventListener('click', e => {
    const button = e.target.closest('button');
    if (!button) return;
    const { raw, task, copyRow, filter, expand } = button.dataset;
    if (filter) { filters.status = filter === 'all' ? '' : filter; changed(); }
    if (button.id === 'a-reset') { filters.q = filters.status = $('a-q').value = ''; changed(); $('a-q').focus(); }
    if (button.id === 'a-retry') refresh();
    if (raw != null) ctx.openRaw(shown[raw]);
    if (task) ctx.openSession(task);
    if (copyRow != null) X.copy(copyText([shown[copyRow]]), '요청');
    if (expand != null) {
      const key = keyOf(shown[expand]);
      expanded = expanded === key ? null : key;
      paint();
    }
  });
  document.addEventListener('llmux-marks', paint);
  return {
    show() { active = true; paint(); refresh(); },
    hide() { active = pending = false; revision++; },
    refresh,
  };
}
