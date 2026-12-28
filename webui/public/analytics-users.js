import { icon } from '/ui/icons.js';
import '/ui/sparkline.js';
import { statusName, validSid } from './shell.js';
import { X, E, counts, tokenCount, money, stamp, modelLabel, empty } from './analytics-format.js';
import { usagePaths, windows, keyOverview, hourlyBars, costOf } from './analytics-data.js';

const partialTrend = u => u.hourly?.some(h => h.costIncomplete);
const tokenMetric = (value, partial) => ({ key: 'tokens', format: 'tokens',
  label: partial ? '입출력 토큰 (일부)' : '입출력 토큰', value: partial && !value ? null : value });
const person = u => u.short || u.name || u.tenant;
const retired = r => `데몬 시작 이후 이전 키로 요청 ${counts(r.requests)}건이 들어왔습니다. 마지막 요청은 ${stamp(r.last_ms)}입니다. 이 사용자의 집계에 포함됩니다. 해당 클라이언트의 키를 교체해 주세요.`;

function userRow(u, index) {
  const live = u.live ?? {};
  const waiting = (live.waiting || 0) + (live.stalled || 0);
  const origins = Object.entries(u.origins || {}).map(([label, count]) => label + ' ' + count).join(' · ');
  const status = (count, label, tone) => count ? `<span class="ui-status is-pill" data-tone="${tone}">${label} ${counts(count)}</span>` : '';
  return `<button type="button" class="an-row an-person" data-key-index="${index}" aria-haspopup="dialog">
    <span class="an-ident"><span class="ui-avatar" data-hue="${Number(u.hue ?? 7)}">${E(person(u).slice(0, 1).toUpperCase())}</span>
      <span><strong>${E(person(u))}</strong>${u.suspended ? ' <b class="bad">정지됨</b>' : ''}
      ${u.retired ? ` <b class="warn" title="${E(retired(u.retired))}">이전 키 사용 중</b>` : ''}
      <small>${E(u.email || (u.tenant === 'local' ? '이 기기에서 키 없이 보낸 요청' : u.tenant))}</small></span></span>
    <span class="an-now">${status(live.running, '실행', 'run')}${status(waiting, '대기', 'wait')}${status(live.flagged, '주의', 'fail')}
      <small>${E(origins || '최근 24시간 세션 없음')}</small></span>
    <span class="an-cost">${money(costOf(u.usage), u.usage?.priced === false, u.usage?.group_rate)}</span>
    <span class="an-req">${counts(u.usage?.requests)}<span class="phone-unit"> 요청</span>${u.usage?.errors ? `<small class="bad">오류 ${counts(u.usage.errors)}</small>` : ''}</span>
    <ui-sparkline lang="ko"></ui-sparkline>
    <span class="an-last" title="${E(stamp(u.last_ms))}">${E(X.when(u.last_ms))}</span>
    <span class="an-caret">${icon('chevron-right', { size: 14 })}</span>
  </button>`;
}

export function paintKeys(root, keys, users) {
  const summary = keyOverview(keys, users);
  const { used, idle } = summary;
  const people = [...used, ...idle];
  const health = keys.health || {};
  const warnings = [
    summary.costIncomplete && `키별 사용량: ${X.incompleteCost}. +?는 확인된 금액만 합산한 값이고 —는 확인된 금액이 없다는 뜻입니다.`,
    users.some(partialTrend) && `최근 24시간 추이: ${X.incompleteCost}.`,
    health.importing && `기록을 가져오는 중입니다 (${counts(health.import_pct)}%). 현재 수치는 일부 기록만 포함합니다.`,
    health.dropped && `저장 대기열에서 누락된 기록 ${counts(health.dropped)}건`,
    health.errors && `저장 오류 ${counts(health.errors)}건`,
  ].filter(Boolean);
  root.innerHTML = `${warnings.length ? `<p class="ui-notice" data-tone="wait">${warnings.join(' ')}</p>` : ''}
    <ui-stat-strip lang="ko"></ui-stat-strip>
    <div class="an-charts"><ui-bar-chart lang="ko"></ui-bar-chart><ui-compact-breakdown lang="ko"></ui-compact-breakdown></div>
    <div class="an-line"><h2>키별 사용량</h2><span>키 ${people.filter(u => !u.system).length}개 · ${E(windows[keys.window])} · ${E(keys.models.join(', ') || '모든 모델')}</span></div>
    <div class="an-row an-head" aria-hidden="true"><span>사용자</span><span>현재 작업</span><span>추정 비용</span><span>요청</span><span>24시간 추이</span><span>마지막 활동</span></div>
    ${used.map(userRow).join('') || '<p class="an-empty">선택한 조건에 해당하는 사용 기록이 없습니다. 기간이나 모델을 변경해 보세요.</p>'}
    ${idle.length ? `<details><summary>사용 기록 없는 키 ${idle.length}개</summary>${idle.map((u, i) => userRow(u, used.length + i)).join('')}</details>` : ''}
    <p class="an-note">키별 토큰은 입력과 출력의 합입니다. 비용은 API 단가 추정치입니다. 현재 작업과 24시간 추이는 기간·모델 필터와 별개입니다.</p>`;
  root.querySelector('ui-stat-strip').data = { layout: 'cards', metrics: [
    X.costMetric(summary.cost, summary.costIncomplete, null, summary.group_rate),
    { key: 'requests', label: '요청', value: summary.requests },
    tokenMetric(summary.tokens, summary.tokensIncomplete),
    { key: 'errors', label: '오류', value: summary.errors },
    { key: 'keys', label: '사용한 키', value: summary.activeKeys },
    { key: 'run', label: '지금 실행 중', value: summary.running },
  ] };
  root.querySelector('ui-compact-breakdown').data = {
    title: summary.costIncomplete ? '키별 비용 비중 (일부)' : '키별 비용 비중', unit: 'usd', maxRows: 5,
    error: summary.costIncomplete && !summary.cost ? '확인된 금액이 없습니다.' : undefined,
    parts: used.map(u => ({ key: u.tenant, label: person(u) + (u.usage.priced === false ? ' +?' : ''), value: costOf(u.usage) })),
    totalLabel: windows[keys.window], footer: null, emptyText: '집계된 비용이 없습니다.' };
  root.querySelector('ui-bar-chart').data = { title: '최근 24시간 추정 비용 · 모든 모델', format: 'usd',
    ...hourlyBars(users), height: 210, empty: '최근 24시간 세션 기록이 없습니다.' };
  for (const row of root.querySelectorAll('[data-key-index]')) {
    const user = people[row.dataset.keyIndex];
    row.querySelector('ui-sparkline').data = { values: (user.hourly || []).map(h => h.costIncomplete && !h.cost ? null : h.cost), min: 0,
      label: '모든 모델 최근 24시간 추정 비용' + (partialTrend(user) ? ` · ${X.incompleteCost}` : ''), tone: 'accent', area: true };
  }
  return people;
}

export function filterModels(dialog, keys, apply) {
  const selected = new Set(keys.models);
  const available = [...new Set([...keys.available_models, ...selected])].sort();
  const $ = selector => dialog.querySelector(selector);
  dialog.innerHTML = `<label class="list-find">${icon('search')}<input type="search" id="an-model-search" class="ui-input"
    aria-label="모델 검색" autocomplete="off" placeholder="모델 이름 검색" autofocus></label>
    <div class="an-line"><button type="button" class="ui-btn" id="an-all">전체 선택</button>
    <button type="button" class="ui-btn" id="an-none">선택 해제</button><span id="an-picked" role="status"></span></div>
    <div id="an-options">${available.map((model, i) => `<label><input type="checkbox" value="${i}" ${selected.has(model) ? 'checked' : ''}>
      <span>${modelLabel({ model })}</span></label>`).join('')}</div>
    <p class="an-note" id="an-missing" hidden>검색 결과가 없습니다.</p>
    <p class="an-note">선택을 해제하면 모델 정보가 없는 요청까지 모두 포함합니다.</p>
    <div slot="footer" class="page-actions"><button type="button" class="ui-btn" id="an-cancel">취소</button>
      <button type="button" class="ui-btn is-primary" id="an-apply">적용</button></div>`;
  const boxes = [...dialog.querySelectorAll('[type="checkbox"]')];
  const chosen = () => boxes.filter(b => b.checked).map(b => available[b.value]);
  function update() {
    const list = chosen();
    try {
      usagePaths(keys.window, list);
      $('#an-picked').textContent = list.length ? list.length + '개 선택' : '모든 모델';
      $('#an-apply').disabled = false;
    } catch (e) {
      $('#an-picked').textContent = e.message;
      $('#an-apply').disabled = true;
    }
  }
  const search = $('#an-model-search');
  search.oninput = () => {
    for (const box of boxes) box.parentElement.hidden = !available[box.value].toLowerCase().includes(search.value.trim().toLowerCase());
    $('#an-missing').hidden = boxes.some(box => !box.parentElement.hidden);
  };
  const toggle = checked => { for (const box of boxes) box.checked = checked; update(); };
  $('#an-all').onclick = () => toggle(true);
  $('#an-none').onclick = () => toggle(false);
  $('#an-options').onchange = update;
  $('#an-cancel').onclick = () => dialog.hide();
  $('#an-apply').onclick = () => { dialog.hide(); apply(chosen()); };
  dialog.onkeydown = event => {
    if (event.ctrlKey || event.metaKey || event.altKey || event.isComposing) return;
    const key = event.key;
    if (key === 'Enter' && !event.target.closest('button')) { event.preventDefault(); $('#an-apply').click(); return; }
    if (key === 'ArrowDown' || key === 'ArrowUp') {
      const visible = boxes.filter(box => !box.parentElement.hidden);
      const index = visible.indexOf(event.target);
      event.preventDefault();
      if (key === 'ArrowUp' && index <= 0) search.focus();
      else visible[index + (key === 'ArrowDown' ? 1 : -1)]?.focus();
      return;
    }
    if (event.target === search) return;
    if (key === '/') { event.preventDefault(); search.focus(); }
    if (key === 'a' || key === 'c') { event.preventDefault(); toggle(key === 'a'); }
  };
  update();
  if (!boxes.length) { $('#an-missing').hidden = false; $('#an-missing').textContent = '이 기간에 관측된 모델이 없습니다.'; }
  dialog.show();
}

function sessionRow(row) {
  const tone = row.status === 'running' ? 'run' : ['waiting', 'stalled'].includes(row.status) ? 'wait' : 'done';
  const info = [row.client, row.place === 'remote' ? '개인 PC' : row.place === 'host' ? '이 기기' : row.place,
    row.project, X.when(row.last_ms), X.partialUsd(row.costEst, row.costIncomplete, row.group_rate)].filter(Boolean);
  return `<button type="button" class="an-session" data-open-session="${E(row.sid)}">
    <span class="ui-status is-pill" data-tone="${tone}">${E(statusName(row))}</span><span>
    <strong>${E(row.title || '제목 없는 작업')}</strong><small>${E(info.join(' · '))}</small>
    ${row.flags?.length ? `<small class="warn">${E(row.flags.map(f => f.text).join(' · '))}</small>` : ''}</span>
    ${icon('chevron-right', { size: 14 })}</button>`;
}

function sessionList(cards, u) {
  const mine = cards.filter(c => c.owner?.tenant === u.tenant && validSid(c.sid));
  const active = mine.filter(c => ['running', 'waiting', 'stalled'].includes(c.status));
  const recent = mine.filter(c => !active.includes(c)).slice(0, 12);
  return `<h3>진행 중인 작업 ${active.length}개</h3>${active.map(sessionRow).join('') || empty('진행 중인 작업이 없습니다.')}
    <h3>최근 작업</h3>${recent.map(sessionRow).join('') || empty('최근 작업이 없습니다.')}`;
}

function noteUsage(usage) {
  return `<p class="an-note">성공 ${counts(usage.ok)}건 · 입력 ${tokenCount(usage.tokens_in, usage.missing?.input)} · 출력 ${tokenCount(usage.tokens_out, usage.missing?.output)}</p>`;
}

export async function openUser(drawer, u, keys, ctx) {
  const usage = u.usage;
  const identity = ['키 ' + u.tenant, u.email, u.kind, u.created_at_ms && '발급 ' + stamp(u.created_at_ms), u.suspended && '정지됨'].filter(Boolean);
  const modelRows = [...(usage?.models || [])].sort((a, b) => costOf(b) - costOf(a));
  const origins = Object.entries(u.origins || {}).map(([name, value]) => name + ' ' + value).join(' · ');
  const sessions = document.createElement('div');
  sessions.innerHTML = '<p role="status">작업을 불러오는 중…</p>';
  drawer.setAttribute('heading', u.name || person(u));
  drawer.innerHTML = `<div class="an-detail"><p class="an-note">${E(identity.join(' · '))}</p>
    ${u.retired ? `<p class="ui-notice" data-tone="wait">${E(retired(u.retired))}</p>` : ''}
    <h3>${E(windows[keys.window])} 사용량</h3>
    <p class="an-note">${E(keys.models.join(', ') || '모든 모델')}${usage?.first_ms ? ' · ' + E(stamp(usage.first_ms)) + ' – ' + E(stamp(usage.last_ms)) : ''}</p>
    <ui-stat-strip lang="ko"></ui-stat-strip>
    ${usage ? noteUsage(usage) : ''}
    <div id="an-sessions"></div>
    <h3>모델별 사용량</h3>
    ${modelRows.map(m => `<div class="an-pair"><span>${modelLabel(m)}
      <small>${E(m.group)} · 입력 ${tokenCount(m.tokens_in, m.missing?.input)} · 출력 ${tokenCount(m.tokens_out, m.missing?.output)} · 캐시 읽기 ${counts(m.cache_read)} · 쓰기 ${counts(m.cache_creation)}</small>
      </span><span>${money(costOf(m), m.priced === false, m.group_rate)}<small>${counts(m.requests)}건</small></span></div>`).join('') || empty('선택한 조건에 해당하는 기록이 없습니다.')}
    <h3>최근 24시간 · 모든 모델</h3><p class="an-note">세션 ${counts(u.live?.today)}개 ${E(origins)}</p>
    <ui-bar-chart lang="ko"></ui-bar-chart>
    <h3>사용한 구독 계정</h3>
    ${(u.accounts ?? []).map(a => `<div class="an-pair"><span>${E(a.name)}</span><span>${counts(a.n)}건</span></div>`).join('') || empty('최근 24시간 사용 기록이 없습니다.')}
    </div><button type="button" slot="footer" id="an-owner" class="ui-btn is-primary">이 사용자의 작업 보기</button>`;
  drawer.querySelector('#an-sessions').replaceWith(sessions);
  drawer.querySelector('ui-stat-strip').data = { layout: 'cards', metrics: [
    X.costMetric(costOf(usage), usage?.priced === false, null, usage?.group_rate),
    { key: 'requests', label: '요청', value: usage?.requests },
    { key: 'errors', label: '오류', value: usage?.errors },
    tokenMetric(usage ? usage.tokens_in + usage.tokens_out : null, usage?.missing?.input || usage?.missing?.output),
  ] };
  drawer.querySelector('ui-bar-chart').data = { title: '시간대별 추정 비용' + (partialTrend(u) ? ` · ${X.incompleteCost}` : ''), format: 'usd', ...hourlyBars([u]), height: 128 };
  drawer.querySelector('#an-owner').onclick = () => { drawer.hide(); ctx.showOwner(u.tenant); };
  sessions.onclick = event => {
    const button = event.target.closest('[data-open-session]');
    if (!button) return;
    drawer.hide();
    ctx.openSession(button.dataset.openSession);
  };
  drawer.show();
  try {
    const list = await ctx.get('/api/sessions?limit=10000');
    if (!drawer.open || !sessions.isConnected) return;
    sessions.innerHTML = sessionList(list.sessions, u);
    if (list.sessions.length < list.total) {
      sessions.insertAdjacentHTML('beforeend', '<p class="an-note">최근 작업 10,000개 안에서 찾은 결과입니다.</p>');
    }
  } catch {
    if (drawer.open && sessions.isConnected) sessions.innerHTML = '<p role="alert">작업을 불러오지 못했습니다. 창을 다시 열어 주세요.</p>';
  }
}
