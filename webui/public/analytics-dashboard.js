import { icon } from '/ui/icons.js';
import { calendarOf, cleanLogs, costOf, dailyRates, dailyUsage, dates, heatmap, ledger, ledgerCost, levels, modelKey, performanceRows, spans, todayOf, tokens } from './analytics-data.js';
import { X, E, counts, tokenCount, money, stamp, modelLabel, empty, rate, option, dayLabel } from './analytics-format.js';

const heading = (title, note = '') => `<div class="an-line"><h2>${E(title)}</h2><span>${E(note)}</span></div>`;
const select = (id, label, options) => `<select class="ui-input" id="${id}" aria-label="${label}">${options}</select>`;
const note = text => `<p class="an-note">${E(text)}</p>`;
const group = model => `<span>${modelLabel(model)}<small>${E(model.group)}</small></span>`;
const compact = value => `<span title="${counts(value)}">${X.n(value)}</span>`;
const tokenTypes = m => `입력 ${tokenCount(m.tokens_in, m.missing?.input)} · 출력 ${tokenCount(m.tokens_out, m.missing?.output)} · 캐시 읽기 ${counts(m.cache_read)} · 쓰기 ${counts(m.cache_creation)}`;

function segmented(root, label, choices, value, change) {
  const control = root.querySelector('ui-segmented');
  control.data = { value: String(value), label, options: choices.map(([value, label]) => ({ value: String(value), label })) };
  control.addEventListener('ui-change', event => change(event.detail.value));
}

function modelDetail(row) {
  const list = values => (values ?? []).map(v => v.label + ' ' + counts(v.requests) + '건').join(', ') || '—';
  return `<details class="an-model"><summary>
    <span>${modelLabel(row)} <small>${E(row.group)}</small></span>
    <span>${counts(row.requests)}건</span><span>${money(costOf(row), row.priced === false, row.group_rate)}</span>
    </summary><div class="an-inset">
    <div>성공 ${counts(row.ok)}건 · 오류 ${counts(row.errors)}건 · 실행 중 ${counts(row.in_flight)}건</div>
    ${note(tokenTypes(row))}
    <div>마지막 사용 ${E(stamp(row.last_used_ms))}</div>
    <div>추론 강도 ${E(list(row.efforts))}</div>
    <div>엔드포인트 ${E(list(row.endpoints))}</div>
    ${(row.accounts || []).map(a => `<div class="an-pair"><span>${E(a.name)}<small>입력 ${counts(a.tokens_in)} · 출력 ${counts(a.tokens_out)}</small></span><span>${counts(a.requests)}건</span></div>`).join('')}
    </div></details>`;
}

function statistics(root, doc, state, today) {
  const models = new Map();
  for (const row of [...doc.model_usage || [], ...doc.daily_usage || [], ...(doc.windowed || []).flatMap(w => w.cells)]) {
    models.set(modelKey(row), row);
  }
  if (!models.has(state.model)) state.model = '';
  const options = [...models].map(([key, row]) => option(key, row.model + ' · ' + row.group, state.model)).join('');
  root.innerHTML = `<div class="an-tools">${select('an-model', '통계 모델', option('', '모든 모델', state.model) + options)}
      <ui-segmented lang="ko"></ui-segmented></div>
    <div id="an-trend"></div>
    <div class="an-line"><h2>계정별 토큰 분포</h2>
      ${select('an-heat', '히트맵 기간', option('24h', '24시간', state.heat) + option('72h', '72시간', state.heat))}</div>
    <div id="an-cells"></div>
    ${heading('모델별 누적 사용량', '데몬에 남아 있는 전체 기록')}
    <div id="an-models"></div>`;
  const $ = s => root.querySelector(s);
  function trend() {
    const span = state.statsSpan;
    const { series, total } = dailyUsage(doc.daily_usage || [], today, span, state.model);
    const summary = `최근 ${span}일 · ${calendarOf(doc)} · 캐시 포함 ${counts(total)}개`;
    $('#an-trend').innerHTML = heading('일별 토큰', series.length ? summary : '') +
      (series.length ? `<ui-line-chart lang="ko"></ui-line-chart>` +
        (series.length > 4 ? note('상위 4개 모델을 표시합니다. 나머지 ' + (series.length - 4) + '개는 모델 필터로 볼 수 있습니다.') : '')
        : empty('이 기간에 기록된 토큰이 없습니다.'));
    if (series.length) $('ui-line-chart').data = {
      label: '일별 토큰', unit: '토큰', yMin: 0, labels: dates(today, span).map(d => dayLabel(d).slice(5)),
      series: series.slice(0, 4).map((s, i) => ({ id: s.key, values: s.values, style: 'line',
        label: s.model + ' · ' + s.group + (total ? ' (' + (s.total * 100 / total).toFixed(1) + '%)' : ''),
        tone: ['accent', 'done', 'wait', 'muted'][i] })),
    };
  }
  function heat() {
    const cells = heatmap(doc.windowed || [], state.heat, state.model);
    const max = Math.max(1, cells[0]?.tokens || 0);
    $('#an-cells').innerHTML = cells.length ? `<div class="an-heat an-head" aria-hidden="true">
      <span>모델</span><span>구독 계정</span><span>요청</span><span>토큰</span><span>상대 사용량</span></div>` +
      cells.map(cell => `<div class="an-heat">${group(cell)}<span>${E(cell.account)}</span>
        <span><span class="phone-unit">요청 </span>${counts(cell.requests)}건</span>
        <span title="${E(tokenTypes(cell))}">${compact(cell.tokens)}<span class="phone-unit"> 토큰</span></span>
        <span class="an-scale" aria-hidden="true"><span style="width:${100 * Number(cell.tokens) / max}%"></span></span></div>`).join('') +
      note('최근 시간대별 기록을 합산한 추정치입니다. 토큰은 입력·출력과 캐시 읽기·쓰기를 포함합니다.') :
      empty('선택한 시간대에 계정별 사용 기록이 없습니다.');
  }
  function render() {
    trend();
    heat();
    $('#an-models').innerHTML = (doc.model_usage || []).filter(row => !state.model || modelKey(row) === state.model)
      .map(modelDetail).join('') || empty('모델별 기록이 없습니다.');
  }
  $('#an-model').onchange = event => { state.model = event.target.value; render(); };
  $('#an-heat').onchange = event => { state.heat = event.target.value; heat(); };
  segmented(root, '일별 토큰 기간', spans.map(d => [d, d + '일']), state.statsSpan, value => { state.statsSpan = +value; trend(); });
  render();
}

function usageLedger(root, doc, view) {
  const labels = { hour: '시간', day: '일', month: '월' };
  root.innerHTML = `<div class="an-tools"><ui-segmented lang="ko"></ui-segmented>
    <span class="an-muted">데몬 현지 시각</span></div><div id="an-ledger"></div>`;
  function render() {
    const result = ledger(doc.usage_stats || [], view.gran);
    const section = root.querySelector('#an-ledger');
    if (!result.buckets.length) {
      section.innerHTML = empty('이 단위의 사용 기록이 없습니다. 다른 단위로 전환해 보세요.');
      return;
    }
    section.innerHTML = `<ui-stat-strip lang="ko"></ui-stat-strip>
      ${result.unpriced ? `<p class="ui-notice" data-tone="wait">${counts(result.unpriced)}개 항목은 단가나 사용량이 불완전해 확인된 금액만 더했습니다. +?는 일부만 확인된 금액이나 토큰 수입니다.</p>` : ''}
      ${heading(labels[view.gran] + '별 사용량', '표시된 모든 구간의 합계입니다. 토큰에 캐시 읽기와 쓰기를 포함합니다.')}
      <div class="an-ledger-row an-head" aria-hidden="true"><span>구간</span><span>요청</span><span>토큰</span><span>추정 비용</span></div>
      ${result.buckets.map((bucket, index) => `<details${index === 0 ? ' open' : ''}>
        <summary class="an-ledger-row"><span>${icon('chevron-right', {size:14})}${E(bucket.label)}</span>
          <span>${counts(bucket.requests)}건</span><span>${compact(bucket.tokens)}<span class="phone-unit"> 토큰</span></span>
          <span>${money(bucket.cost, bucket.unpriced, bucket.group_rate)}</span></summary>
        ${bucket.rows.map(r => `<div class="an-ledger-row an-ledger-model"><span>${modelLabel(r)} · ${E(r.group)}</span>
          <span>${counts(r.requests)}건</span><span>${compact(tokens(r))}<span class="phone-unit"> 토큰</span></span>
          <span>${money(ledgerCost(r), r.priced === false, r.group_rate)}</span><small>${E(tokenTypes(r))}${r.web_search_requests ? ' · 웹 검색 ' + counts(r.web_search_requests) + '건' : ''}</small></div>`).join('')}
      </details>`).join('')}`;
    section.querySelector('ui-stat-strip').data = { layout: 'cards', metrics: [
      X.costMetric(result.cost, result.unpriced, null, result.group_rate),
      { key: 'req', label: '요청', value: result.requests },
      { key: 'tokens', label: '토큰', format: 'tokens', value: result.tokens },
      { key: 'periods', label: '집계 구간', value: result.buckets.length },
    ] };
  }
  segmented(root, '사용량 집계 단위', Object.entries(labels), view.gran, value => { view.gran = value; render(); });
  render();
}

const fastLabel = fast => fast == null ? 'Fast 미기록' : fast ? 'Fast 켬' : 'Fast 끔';
const seriesLabel = row => [row.model, row.group, fastLabel(row.fast)].join(' · ');

function perfTable(rows) {
  if (!rows.length) return empty('해당 날짜에 측정된 기록이 없습니다.');
  const metric = (value, n, label, unit) => `<span${n < 5 && value != null ? ' class="an-low"' : ''}>
    <small class="phone-unit">${label} </small>${value == null ? '—' : rate(value) + unit}${value != null && n < 5 ? '*' : ''}</span>`;
  return `<div class="an-performance an-head" aria-hidden="true">
    <span>모델 / 일자</span><span>요청</span><span>오류율</span><span>출력 토큰</span>
    <span>전체 t/s</span><span>생성 t/s</span><span>첫 바이트</span><span>실측 / 전체</span></div>` +
    rows.map(({ name, row }) => `<div class="an-performance">
      <span>${name}</span>${row ? `<span>${counts(row.requests)}건</span>
      <span><small class="phone-unit">오류율 </small>${row.errorRate == null ? '—' : rate(row.errorRate) + '%'}</span>
      <span><small class="phone-unit">출력 </small>${compact(row.output)}</span>
      ${metric(row.e2e, row.samples, '전체 t/s', '')}${metric(row.estimated, row.measured, '생성 t/s', '')}
      ${metric(row.ttfb, row.first, '첫 바이트', ' ms')}
      <span><small class="phone-unit">실측 </small>${counts(row.measured)} / ${counts(row.samples)}</span>`
      : '<span class="an-no-sample">—</span>'}</div>`).join('');
}

function performanceView(root, doc, state, today) {
  const history = doc.daily_perf || [];
  root.innerHTML = `<div class="an-tools"><ui-segmented lang="ko"></ui-segmented><span class="an-muted">${calendarOf(doc)}</span></div>
    <div id="an-perf"></div>`;
  const $ = s => root.querySelector(s);
  function render() {
    const span = state.perfSpan;
    const days = dates(today, span);
    const all = performanceRows(history, today, span);
    if (!all.length) { $('#an-perf').innerHTML = empty('이 기간에 기록된 요청 성능이 없습니다.'); return; }
    const providers = performanceRows(history, today, span, null, true);
    if (!providers.some(r => r.group === state.provider)) state.provider = providers[0].group;
    if (!all.some(r => r.key === state.series)) state.series = '';
    if (!days.includes(state.day)) state.day = null;
    const options = option('', '모든 모델과 Fast 설정', state.series) +
      all.map(r => option(r.key, seriesLabel(r), state.series)).join('');
    const dateOptions = option('', '전체 기간', state.day ?? '') +
      [...days].reverse().map(day => option(day, dayLabel(day), state.day)).join('');
    const groups = providers.map(r => option(r.group, r.group, state.provider)).join('');
    $('#an-perf').innerHTML = `<div class="an-line"><h2>일별 처리 속도</h2>${select('an-series', '성능 모델과 Fast 설정', options)}</div>
      <ui-line-chart lang="ko"></ui-line-chart><ui-bar-chart lang="ko" hidden></ui-bar-chart><p id="an-series-note" class="an-note"></p>
      <div class="an-line"><h2>모델별 성능</h2>${select('an-date', '성능 집계일', dateOptions)}</div>
      <div id="an-rates"></div>
      ${note('전체는 요청 시작부터 완료까지의 초당 출력 토큰입니다. 생성은 첫 응답 조각 이후의 실측 시간 합이 50ms 이상일 때만 추정합니다. 별표(*)는 표본 5건 미만입니다.')}
      <div class="an-line"><h2>공급자별 일간 성능</h2>${select('an-provider', '일간 성능 공급자', groups)}</div>
      <div id="an-health"></div>`;

    function drawSeries() {
      const focused = state.series ? all.filter(r => r.key === state.series) : all.slice(0, 4);
      // Disconnected one-day series collapse to tiny dots on a line plot.
      // Show each day's measured aggregate as a bar in that case. Never
      // stack or average rates, and leave days without samples empty.
      const isolated = !focused.some(s => s.values.some((v, i) => v != null && s.values[i + 1] != null));
      const line = $('ui-line-chart'), bars = $('ui-bar-chart');
      line.hidden = isolated;
      bars.hidden = !isolated;
      let caption = !state.series && all.length > 4 ? '출력 토큰이 많은 모델과 Fast 조합 4개를 표시합니다. ' : '';
      if (isolated) {
        const daily = state.series ? focused[0].daily : dailyRates(history, today, span);
        caption = daily.some(d => d?.e2e != null) ? '기록이 없는 날은 비워 둡니다. ' : '';
        bars.data = {
          title: (state.series ? seriesLabel(focused[0]) : '전체 모델') + ' · 초당 출력 토큰',
          height: 148, unit: 't/s', selected: state.day == null ? null : String(state.day),
          empty: '처리 속도를 계산할 표본이 없습니다.',
          bars: daily.map((row, i) => ({ key: String(days[i]), label: dayLabel(days[i]).slice(5),
            title: dayLabel(days[i]) + (row?.e2e == null ? '' : ' · ' + rate(row.e2e) + ' t/s · 표본 ' + counts(row.samples) + '건'),
            value: row?.e2e ?? null })),
        };
      } else line.data = {
        label: '일별 전체 처리 속도', unit: 't/s', yMin: 0, decimals: 1,
        empty: '처리 속도를 계산할 표본이 없습니다.', labels: days.map(d => dayLabel(d).slice(5)),
        series: focused.map((s, i) => ({ id: s.key, label: seriesLabel(s), values: s.values, style: 'line',
          tone: ['accent', 'done', 'wait', 'muted'][i] })),
      };
      const sparse = focused.some(s => s.daily.some(d => d?.e2e != null && d.samples < 5));
      $('#an-series-note').textContent = caption + (sparse ? '표본이 5건 미만인 날이 포함됩니다. ' : '') + '차트에서 날짜를 선택하면 아래 표가 해당 일자로 바뀝니다.';
      const selected = state.day == null ? all : performanceRows(history, today, span, state.day);
      $('#an-rates').innerHTML = perfTable(selected.filter(r => !state.series || r.key === state.series)
        .map(row => ({ name: `${modelLabel(row)}<small>${E(row.group)} · ${fastLabel(row.fast)}</small>`, row })));
    }
    function drawProvider() {
      const data = providers.find(p => p.group === state.provider);
      $('#an-health').innerHTML = perfTable(days.map((d, i) => ({ name: dayLabel(d), row: data.daily[i] })).reverse());
    }
    $('#an-series').onchange = event => { state.series = event.target.value; drawSeries(); };
    $('#an-provider').onchange = event => { state.provider = event.target.value; drawProvider(); };
    $('#an-date').onchange = event => { state.day = event.target.value ? +event.target.value : null; drawSeries(); };
    for (const chart of root.querySelectorAll('ui-line-chart,ui-bar-chart')) chart.addEventListener('ui-select', event => {
      state.day = days[event.detail.index];
      $('#an-date').value = String(state.day);
      drawSeries();
    });
    drawSeries();
    drawProvider();
  }
  segmented(root, '성능 기간', spans.map(d => [d, d + '일']), state.perfSpan, value => {
    state.perfSpan = +value;
    state.day = null;
    render();
  });
  render();
}

export function dashboard(root, tab, doc, state) {
  if (tab === 'stats') statistics(root, doc, state, todayOf(doc));
  if (tab === 'ledger') usageLedger(root, doc, state);
  if (tab === 'perf') performanceView(root, doc, state, todayOf(doc));
}

export function drawLogs(root, lines, view, toggleFreeze) {
  const $ = s => root.querySelector(s);
  if (!$('#an-logs')) {
    const filters = option('', '모든 수준', view.level) + levels.map(level => option(level, level, view.level)).join('');
    root.innerHTML = `<div class="an-tools">${select('an-level', '로그 수준', filters)}
      <label class="list-find">${icon('search')}<input type="search" id="an-search" class="ui-input"
        aria-label="로그 검색" autocomplete="off" placeholder="로그 검색" value="${E(view.search)}"></label>
      <button type="button" class="ui-btn" id="an-pause" aria-keyshortcuts="v"></button>
      <button type="button" class="ui-btn" id="an-copy">${icon('copy')}목록 복사</button></div>
      <p class="an-note" id="an-log-count"></p><div id="an-logs"></div>`;
  }
  const pause = $('#an-pause');
  pause.setAttribute('aria-pressed', String(view.frozen));
  pause.innerHTML = view.frozen ? icon('play') + '갱신 재개' : icon('pause') + '갱신 정지';
  pause.onclick = toggleFreeze;

  function paint() {
    const records = cleanLogs(lines, view.level, view.search).reverse();
    const lineText = row => row.level + '  ' + row.text;
    $('#an-log-count').textContent = `최근 ${lines.length}건 중 ${records.length}건 · 최신순 · ${view.frozen ? '갱신 정지' : '5초마다 갱신'}`;
    $('#an-copy').disabled = !records.length;
    $('#an-copy').onclick = () => X.copy(records.map(lineText).join('\n'), '로그 ' + records.length + '건');
    const container = $('#an-logs');
    const focus = document.activeElement?.dataset?.copyLog;
    X.setHTML(container, records.map((r, i) => `<div class="an-log">
      <span data-level="${r.level}">${r.level}</span><code>${E(r.text)}</code>
      <button class="ui-icon-btn" type="button" data-copy-log="${i}" aria-label="로그 ${i + 1}행 복사">${icon('copy')}</button>
    </div>`).join('') || empty(lines.length ? '조건과 일치하는 로그가 없습니다.' : '아직 로그가 없습니다.'));
    if (focus != null) container.querySelector('[data-copy-log="' + Number(focus) + '"]')?.focus({ preventScroll: true });
    container.onclick = event => {
      const row = event.target.closest('[data-copy-log]');
      if (row) X.copy(lineText(records[row.dataset.copyLog]), '로그');
    };
  }
  $('#an-level').onchange = event => { view.level = event.target.value; paint(); };
  $('#an-search').oninput = event => { view.search = event.target.value; paint(); };
  paint();
}
