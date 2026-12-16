import { display, edit, resetKey, rows, saveSettings, sections, timingLabel } from './settings-model.js';
import { renderKeyRoles } from './settings-keys.js';
import { renderAccess } from './settings-access.js';

function editor(row) {
  const { esc } = window.X;
  const label = `aria-label="${esc(row.label)}"`;
  if (row.type === 'segment') return '<ui-segmented lang="ko"></ui-segmented>';
  if (row.type === 'switch') return `<label class="ui-switch"><input type="checkbox" role="switch" ${label}><span></span></label>`;
  if (row.type === 'select') {
    const choices = [...row.options];
    if (!choices.some(o => o.value === row.input)) choices.unshift({ value: row.input, label: row.input });
    return `<select class="ui-input" ${label}>${choices.map(o =>
      `<option value="${esc(o.value)}">${esc(o.label)}</option>`).join('')}</select>`;
  }
  if (row.type === 'url') return `<input type="url" class="ui-input is-block" ${label} maxlength="512"
    autocomplete="off" spellcheck="false" autocapitalize="none">`;
  return `<div class="cfg-number"><input type="number" class="ui-input" ${label} min="${row.min}" max="${row.max}"
    inputmode="${row.decimal ? 'decimal' : 'numeric'}" step="${row.decimal ? 'any' : '1'}">${row.unit}</div>`;
}

function reviewMarkup(changes) {
  const { esc } = window.X;
  return Object.entries(timingLabel).map(([timing, label]) => {
    const group = changes.filter(c => c.row.timing === timing);
    if (!group.length) return '';
    return `<div class="cfg-review-group"><h3>${label}</h3>${group.map(({row, value, warning}) =>
      `<div class="cfg-change"><b>${esc(row.label)}</b>
        <div class="cfg-diff"><span>${esc(display(row, row.saved ?? row.active))}</span>
          <span>→</span><strong>${esc(display(row,value))}</strong></div>
        ${warning ? `<p>${esc(warning)}</p>` : ''}</div>`).join('')}
      ${timing === 'Restart' ? '<p class="ui-notice">설정만 저장합니다. 데몬은 자동으로 재시작되지 않습니다.</p>' : ''}</div>`;
  }).join('');
}

function renderConfig(ctx, root, doc, state, current, filterRows) {
  const { esc } = window.X;
  const { edits } = state;
  let storage, reset;
  try { storage = window.sessionStorage; reset = storage.getItem(resetKey); } catch { /* may be disabled */ }
  const content = root.querySelector('.cfg-content');
  const refresh = root.querySelector('[data-reload]');
  content.innerHTML = `<div class="cfg-layout">
    <ui-settings-nav lang="ko"></ui-settings-nav>
    <div class="cfg-main">
      <div class="cfg-notices" role="status"></div>
      <div class="cfg-fields"></div>
    </div></div>
    <div class="cfg-save ui-card" hidden>
      <span role="status"></span>
      <button type="button" class="ui-btn is-quiet" data-discard>모두 취소</button>
      <button type="button" class="ui-btn is-primary" data-review>변경 검토</button>
    </div>
    <ui-dialog lang="ko" heading="변경 검토">
      <div class="cfg-review"></div>
      <button type="button" slot="footer" class="ui-btn" data-close>취소</button>
      <button type="button" slot="footer" class="ui-btn is-primary" data-save>변경 저장</button>
    </ui-dialog>`;
  const find = selector => content.querySelector(selector);
  const nav = find('ui-settings-nav'), fields = find('.cfg-fields'), notices = find('.cfg-notices');
  const bar = find('.cfg-save'), dialog = find('ui-dialog'), review = find('[data-review]'), save = find('[data-save]');
  let definitions, outcome, busy = false;
  const elements = new Map();

  function updateNav() {
    const result = filterRows(fields, state.filter);
    nav.data = {
      ...state.filter, empty: !result.shown, placeholder:'이름 또는 설정 키 검색',
      sections: Object.entries(sections).map(([key, label]) => ({
        id: 'cfg-' + key, label, count: result.sections['cfg-' + key],
        modified: definitions.filter(f => f.section === key && (f.pending || edits.has(f.id))).length
      })).filter(s => s.count)
    };
    const invalid = [...edits.values()].filter(c => c.error);
    bar.hidden = !edits.size;
    bar.querySelector('span').textContent = invalid.length ? `입력 오류 ${invalid.length}개` : `변경 ${edits.size}개`;
    review.textContent = invalid.length ? '오류 확인' : '변경 검토';
    refresh.disabled = busy || (!!edits.size && !outcome?.error && !outcome?.unknown.length);
    refresh.title = refresh.disabled ? '변경 사항을 저장하거나 취소한 뒤 다시 불러오세요.' : '';
  }

  function describe(row) {
    const el = elements.get(row.id);
    const change = edits.get(row.id), hints = [];
    if (row.pending || change) hints.push('사용 중  ' + display(row, row.active));
    if (row.pending) hints.push('저장됨  ' + display(row, row.saved));
    if (row.timing === 'Restart' && row.saved == null) hints.push('저장값 확인 불가');
    if (row.pending && row.id === 'ProxyPort') hints.push('재시작 시 웹 콘솔의 LLMUX_URL도 새 포트에 맞추세요.');
    let status;
    if (change?.error) status = { state:'error', text:change.error };
    else if (!change && outcome?.saved.includes(row.id)) {
      status = { state:'saved', text:row.pending ? '저장됨 · 재시작 대기' : '적용됨' };
    }
    const badge = row.pending ? '재시작 대기' : row.timing === 'Live' ? undefined : timingLabel[row.timing];
    el.data = {
      key:[row.name, row.id, row.action, row.section, sections[row.section], timingLabel[row.timing]].join(' '),
      label: row.label, description: row.description, badge, hints, status,
      modified: row.pending || !!change,
      locked: row.locked ? { reason:row.locked, value:display(row,row.active) } : null
    };
    el.toggleAttribute('data-pending', row.pending);
    el.toggleAttribute('data-dirty', !!change);
    if (row.locked) return;
    const control = el.querySelector('input, select, ui-segmented');
    control.setAttribute('aria-invalid', String(!!change?.error));
    el.querySelector('[data-undo]').hidden = !change;
    if (row.type === 'switch') control.nextElementSibling.textContent = control.checked ? '켬' : '끔';
  }

  function loadField(row) {
    const el = elements.get(row.id);
    if (!row.locked) {
      const control = el.querySelector('input, select, ui-segmented');
      const raw = edits.get(row.id)?.raw ?? row.input;
      if (row.type === 'switch') control.checked = raw;
      else if (row.type === 'segment') control.data = { label:row.label, value:raw, options:row.options };
      else control.value = raw;
    }
    describe(row);
  }

  function paint() {
    definitions = rows(doc, reset);
    const pending = definitions.filter(r => r.pending);
    const issues = outcome?.error || '';
    notices.innerHTML = `${issues ? `<p class="ui-notice" data-tone="fail" role="alert">${esc(issues)}</p>` : ''}
      ${outcome?.unknown.length ? `<p class="ui-notice" data-tone="wait">저장 응답을 받았지만 다음 값을 다시 읽지 못했습니다. ${
        esc(definitions.filter(f => outcome.unknown.includes(f.id)).map(f => f.label).join(', '))}</p>` : ''}
      ${pending.length ? `<details class="cfg-pending"><summary>재시작 대기 ${pending.length}개</summary>
        <p>현재 값은 데몬을 다시 시작할 때까지 유지됩니다.</p>
        ${pending.map(f => `<div><b>${esc(f.label)}</b><span>${esc(display(f, f.active))} → ${esc(display(f, f.saved))}</span></div>`).join('')}
        ${pending.some(f => f.id === 'ProxyPort') ? '<p>포트를 바꿀 때 웹 콘솔의 LLMUX_URL도 변경하세요.</p>' : ''}</details>` : ''}
      ${!doc.saved_settings ? '<p class="ui-notice" data-tone="wait">저장된 설정을 읽을 수 없어 현재 데몬이 사용하는 값만 표시합니다.</p>' : ''}`;
    fields.innerHTML = Object.entries(sections).map(([key, label]) =>
      `<section id="cfg-${key}" aria-labelledby="cfg-title-${key}">
        <h2 id="cfg-title-${key}">${label}</h2>
        <div class="ui-card">${definitions.filter(f => f.section === key).map(row =>
          `<ui-setting-row lang="ko" data-setting="${row.id}">${row.locked ? '' : editor(row) +
            `<button type="button" class="cfg-undo" data-undo aria-label="${esc(row.label)} 변경 취소" hidden>되돌리기</button>`}</ui-setting-row>`
        ).join('')}</div></section>`).join('');
    for (const row of definitions) {
      const el = fields.querySelector(`[data-setting="${row.id}"]`);
      elements.set(row.id, el);
      if (edits.has(row.id)) {
        const next = edit(row, edits.get(row.id).raw);
        if (next) edits.set(row.id, next);
        else edits.delete(row.id);
      }
      loadField(row);
      if (row.locked) continue;
      const control = el.querySelector('input, select, ui-segmented');
      control.addEventListener(row.type === 'segment' ? 'ui-change' : 'input', event => {
        const input = row.type === 'switch' ? control.checked : row.type === 'segment' ? event.detail.value : control.value;
        const change = edit(row, input);
        if (row.type === 'url' && change?.error && !change.raw) control.value = '';
        if (change) edits.set(row.id, change);
        else edits.delete(row.id);
        describe(row);
        updateNav();
      });
      el.querySelector('[data-undo]').onclick = () => {
        edits.delete(row.id);
        loadField(row);
        updateNav();
        control.focus();
      };
    }
    updateNav();
  }

  // Re-read in place so a second outage cannot hide the remaining drafts.
  // paint() revalidates them against the new snapshot and drops matching values.
  refresh.onclick = async () => {
    if (busy) return;
    busy = refresh.disabled = review.disabled = true;
    refresh.setAttribute('aria-busy', 'true');
    let next;
    try { next = await ctx.get('/api/control'); }
    catch {
      if (current()) ctx.toast('현재 값을 불러오지 못했습니다. 연결을 확인하고 다시 시도하세요.');
    } finally {
      busy = review.disabled = false;
      refresh.removeAttribute('aria-busy');
    }
    if (!current()) return;
    if (next) {
      doc = next;
      outcome = undefined;
      paint();
    } else updateNav();
    (refresh.disabled ? review : refresh).focus();
  };

  nav.addEventListener('ui-filter', e => {
    state.filter = e.detail;
    updateNav();
    if (fields.getBoundingClientRect().top < 0) fields.scrollIntoView({ block:'start' });
  });
  find('[data-discard]').onclick = () => {
    edits.clear();
    for (const row of definitions) loadField(row);
    updateNav();
  };
  review.onclick = () => {
    const problem = [...edits.values()].find(c => c.error);
    if (problem) {
      state.filter = {};
      updateNav();
      const el = elements.get(problem.row.id);
      el.scrollIntoView({ block:'center' });
      el.querySelector('input, select')?.focus({ preventScroll:true });
      return;
    }
    find('.cfg-review').innerHTML = reviewMarkup([...edits.values()]);
    dialog.show();
  };
  find('[data-close]').onclick = () => dialog.hide();
  dialog.addEventListener('ui-close', event => { if (busy) event.preventDefault(); });
  dialog.addEventListener('ui-closed', () => find('.cfg-review').replaceChildren());
  save.onclick = async () => {
    if (!current() || busy || !dialog.open) return;
    busy = true;
    save.disabled = find('[data-close]').disabled = true;
    save.textContent = '저장 중…';
    outcome = await saveSettings(ctx, [...edits.values()], storage, current);
    if (!current()) return;
    busy = false;
    save.disabled = find('[data-close]').disabled = false;
    save.textContent = '변경 저장';
    // Once the review bar disappears the kit's old focus target is hidden.
    // Wait for the native modal to close before focusing the new controls.
    dialog.addEventListener('ui-closed', () => {
      if (!current()) return;
      if (outcome.error || outcome.unknown.length) {
        refresh.focus({ preventScroll:true });
        notices.scrollIntoView({ block:'center' });
        return;
      }
      for (const id of outcome.saved) {
        const row = elements.get(id);
        if (!row || row.hidden) continue;
        const control = row.querySelector('input, select') ||
          row.querySelector('ui-segmented')?.shadowRoot?.querySelector('[role="radio"][aria-checked="true"]');
        if (!control) continue;
        row.scrollIntoView({ block:'nearest' });
        control.focus({ preventScroll:true });
        return;
      }
      refresh.focus();
    }, { once:true });
    dialog.hide();
    if (outcome.saved.includes('ResetDisplay')) reset = edits.get('ResetDisplay').value;
    const changed = [...outcome.saved, ...outcome.unknown];
    for (const id of changed) edits.delete(id);
    if (outcome.doc) doc = outcome.doc;
    paint();
    if (outcome.error || outcome.unknown.length) {
      ctx.toast(outcome.error || '저장값을 다시 확인하세요.');
    } else {
      const pending = definitions.filter(f => f.pending && changed.includes(f.id));
      ctx.toast(pending.length ? `저장했습니다. ${pending.length}개는 재시작 후 적용됩니다.` : '변경 사항을 적용했습니다.');
    }
  };
  paint();
}

export function createSettings(ctx) {
  let generation = 0, mounted;
  const state = { edits:new Map(), filter:{} };
  function hide() {
    generation++;
    mounted?.replaceChildren();
    mounted = undefined;
  }
  async function show(view) {
    hide();
    if (!ctx.who?.isAdmin || ctx.who.role !== 'admin' || ctx.preview || !['access', 'settings', 'keys'].includes(view)) return;
    const token = generation;
    const root = mounted = document.getElementById('v-' + view);
    const current = () => token === generation && root.isConnected && ctx.who.isAdmin && ctx.who.role === 'admin';
    root.innerHTML = `<header class="page-heading"><h1 class="page-title">설정</h1>
      <div class="page-actions"><button type="button" data-reload class="ui-btn">새로고침</button>
        ${view === 'access' ? '<button type="button" class="ui-btn is-primary" data-add disabled>권한 추가</button>' : ''}
      </div></header>
      <nav class="subnav" aria-label="설정 메뉴">
        <button type="button" data-view="settings">데몬 설정</button>
        <button type="button" data-view="access">웹 접근 권한</button>
        <button type="button" data-view="keys">API 키 권한</button>
      </nav><div class="cfg-content"><p role="status">불러오는 중…</p></div>`;
    for (const button of root.querySelectorAll('[data-view]')) {
      if (button.dataset.view === view) button.setAttribute('aria-current', 'page');
      button.onclick = () => { if (button.dataset.view !== view) ctx.go(button.dataset.view); };
    }
    root.querySelector('[data-reload]').onclick = () => show(view);
    try {
      const [data, kit] = await Promise.all([
        ctx.get(view === 'access' ? '/api/access' : '/api/control'),
        import('/ui/settings-nav.js'),
        ...['dialog', 'resource-picker', 'setting-row', 'segmented'].map(name => import('/ui/' + name + '.js'))
      ]);
      if (!current()) return;
      if (view === 'settings') renderConfig(ctx, root, data, state, current, kit.applySettingsFilter);
      else if (view === 'keys') renderKeyRoles(ctx, root, data, current);
      else renderAccess(ctx, root, data, current);
    } catch {
      if (current()) root.querySelector('.cfg-content').innerHTML =
        '<p class="ui-notice" data-tone="fail" role="alert">설정을 불러올 수 없습니다. 연결을 확인하고 새로고침하세요.</p>';
    }
  }
  return { show, hide };
}
