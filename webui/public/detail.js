// The admin drawer owns its selection, async work and request cursors.
const $ = id => document.getElementById(id);
const X = window.X;
const E = X.esc;
const HOUR = 3600000;
const modelShort = (m) => String(m || '').replace(/^claude-/, '').replace(/-\d{8}$/, '');
const dur = (ms) => (ms == null ? '—' : ms < 60000 ? Math.round(ms / 1000) + '초' : ms < HOUR ? Math.round(ms / 60000) + '분' : ms < 86400000 ? (ms / HOUR).toFixed(1) + '시간' : (ms / 86400000).toFixed(1) + '일');
/** The rule of requestState in shell.js; this file loads without imports. 499: the client hung up. */
const requestFailed = r => r.aborted || (r.status >= 400 && r.status !== 499);
const placeLong = (c, hostName) => {
  if (c.place === 'soma-work') return `soma-work (${hostName() || '호스트'})`;
  if (c.place === 'remote') { const d = c.deviceInfo || {}; return `개인 PC${d.os ? ' · ' + d.os + (d.arch ? ' ' + d.arch : '') : ''}${c.device ? ' · 기기 ' + c.device : ''}`; }
  return `${hostName() || '이 머신'}의 콘솔`;
};
const KIND_LABEL = { user: '지시', other: '응답', sdk: 'SDK', subagent: '서브에이전트', title: '제목', status: '상태 판정', recap: '요약', suggest: '다음 입력 제안', progress: '진행 요약', count: '토큰 계산', compact: '압축', audit: '감사' };
const relPath = (p, cwd) => (cwd && p && p.startsWith(cwd + '/') ? p.slice(cwd.length + 1) : p);
const refOf = (u) => { const m = /github\.com\/([\w.-]+)\/([\w.-]+)\/(pull|issues)\/(\d+)/.exec(u); return m ? `${m[2]}#${m[4]}` : u.replace(/^https?:\/\//, '').slice(0, 30); };
// llmux keeps the start of a body over raw_io.max_body_bytes and cuts its end. A conversation
// rebuilt from it can miss its newest messages, never its first ones.
function recordSource(chat) {
  if (!chat) return '—';
  if (chat.source === 'transcript') return 'Claude Code 기록 파일 (이 호스트)';
  if (chat.source !== 'raw-io') return '없음';
  return `llmux 원문 (가장 최근 요청 #${chat.rawRef ? chat.rawRef.id : ''}${chat.truncated ? ', 뒷부분 잘림' : ''})`;
}


export function createDetail(ctx, onClose, hostName) {
  const panel = $('panel');
  const st = { sel: null, req: newReq() };
  let generation = 0;
  let nextCheck = 0;
  let fetching = false;

  panel.addEventListener('ui-close', onClose);
  $('p-error').addEventListener('click', event => {
    if (event.target.closest('button')) refresh(true);
  });
  document.addEventListener('llmux-marks', () => { if (st.sel && st.detail) paintDetail(); });

  function close() {
    generation++;
    st.sel = null;
    st.detail = null;
    st.agent = null;
    st.req = newReq(st.req.limit);
    reqIO?.disconnect();
    reqIO = null;
    fetching = false;
    panel.hide();
  }

  function open(sid) {
    if (!sid || sid === st.sel) return;
    if (st.sel) close();
    Object.assign(st, { sel: sid, tab: 'ov', ccLimit: 400, turns: 200, ccOpen: new Set(),
      openGroups: new Set(), closedGroups: new Set() });
    // Don't show any part of the previous selection while this one loads.
    $('ph').textContent = '작업 상세';
    $('p-tabs').hidden = true;
    $('p-status').hidden = true;
    $('p-error').hidden = true;
    for (const id of ['p-agent', 'p-cc', 'p-raw', 'p-more', 'p-pager', 'p-runs']) {
      $(id).replaceChildren();
      delete $(id)._x;
    }
    $('t-ov').innerHTML = '<div class="ui-skeleton is-block"></div>';
    panel.show();
    const scroller = reqScroller();
    if (scroller) scroller.scrollTop = 0;
    refresh(true);
  }

  async function refresh(force = false) {
    const sid = st.sel;
    if (!sid || fetching || (!force && Date.now() < nextCheck)) return;
    const version = st.detail?.v;
    const token = ++generation;
    fetching = true;
    try {
      const d = await ctx.get('/api/session/' + sid + (version ? '?v=' + encodeURIComponent(version) : ''));
      if (token !== generation || !panel.isConnected) return;
      $('p-error').hidden = true;
      if (!d.same) {
        if (!d.card && !d.chat?.entries?.length && !d.requestCount) throw new Error('작업 기록이 없습니다.');
        // The 'after' cursor only discovers new requests. A revised quote or
        // estimate can change a row already loaded, even on a hidden tab.
        if (st.detail && st.detail.priceVersion !== d.priceVersion) {
          st.req = { ...newReq(st.req.limit), kind: st.req.kind };
        }
        st.detail = d;
        $('p-tabs').hidden = false;
        $('p-status').hidden = false;
        paintHead(d.card || { title: '작업 기록', sid });
        paintDetail();
      }
    } catch {
      if (token !== generation || !panel.isConnected) return;
      $('p-error').hidden = false;
      $('p-error').innerHTML = '작업 기록을 불러오지 못했습니다. <button class="ui-btn" type="button">다시 시도</button>';
    } finally {
      if (token === generation) {
        fetching = false;
        nextCheck = Date.now() + (['running', 'stalled'].includes(st.detail?.card?.status) ? 5000 : 30000);
      }
    }
  }


  function paintHead(c) {
    const o = c.owner;
    $('ph').innerHTML = `<div class="ph-t"><span class="ph-title" title="${E(c.title)}">${E(c.title)}</span></div>
      <div class="ph-m">${o ? `<span class="ui-owner-badge ownerpill" data-hue="${Number(o.hue ?? 7)}" title="${E(o.name + ' · 키 ' + o.tenant)}">${E(o.short)}</span>` : ''}
      ${c.client !== 'soma-work' ? `<span class="ui-chip is-sm">${E(c.client)}</span>` : ''}<span class="ui-chip is-sm">${E(placeLong(c, hostName))}</span>
      ${c.project ? `<span class="ui-chip is-sm" title="${E(c.cwd || '')}">${E(c.project)}${c.branch && c.branch !== 'HEAD' ? ' · ' + E(c.branch) : ''}</span>` : ''}</div>`;
    const status = { running: 'running', waiting: 'waiting', stalled: 'waiting', idle: 'idle', past: 'done' }[c.status] || 'idle';
    const actions = [{ id: 'sid', label: '세션 ID 복사', tone: 'quiet' }];
    if (c.resume) actions.unshift({ id: 'resume', label: 'claude --resume 복사', primary: true });
    if (c.cwd) actions.push({ id: 'cwd', label: '폴더 경로 복사', tone: 'quiet' });
    $('p-status').data = { status, words: { running: '실행 중', waiting: c.status === 'stalled' ? '도구 응답 대기' : '입력 대기', idle: '쉬는 중', done: '지난 세션', failed: '실패', stopped: '멈춤' }, startedAt: c.first_ms || undefined, endedAt: status === 'running' ? undefined : c.last_ms || undefined, actions };
  }
  $('p-status').addEventListener('ui-action', (e) => {
    const c = st.detail && st.detail.card; if (!c) return;
    const v = { resume: c.resume, sid: c.sid, cwd: c.cwd }[e.detail.id];
    if (v) X.copy(v, '작업 정보');
  });

  function paintDetail() {
    const d = st.detail; if (!d) return;
    const c = d.card || {};
    const ov = d.overview || { instructions: [], files: [], links: [] };
    const subs = (d.chat && d.chat.subagents) || [];
    $('p-tabs').data = {
      tabs: [
        { id: 'ov', label: '개요' },
        { id: 'log', label: '작업 로그', badge: ov.instructions.length || undefined },
        { id: 'conv', label: '대화' },
        { id: 'cc', label: 'Claude Code 화면' },
        { id: 'req', label: '요청', badge: d.requestCount || undefined },
        { id: 'agents', label: '에이전트', badge: subs.length || undefined, disabled: !subs.length },
      ],
      value: st.tab,
      label: '작업 상세',
    };
    paintOverview(d, c, ov);
    if (st.tab === 'log') paintWorkLog(d, ov);
    if (st.tab === 'conv') paintConversation(d, c);
    if (st.tab === 'cc') paintCC();
    if (st.tab === 'req') { if (!st.req.rows.length) loadRequests(); else refreshRequests(); }
    if (st.tab === 'agents') paintAgents(d, c, subs);
  }
  $('p-tabs').addEventListener('ui-change', (e) => { st.tab = e.detail.value; paintDetail(); });

  /* Claude Code screen (ccview.js) */
  function paintCC() {
    const d = st.detail; if (!d) return;
    const c = d.card || {};
    X.setHTML($('p-cc'), X.renderCC((d.chat && d.chat.entries) || [], { cwd: c.cwd, model: c.model, branch: c.branch, version: c.version, status: c.status, context: c.context, open: st.ccOpen, limit: st.ccLimit, agentLink: ((d.chat && d.chat.subagents) || []).length > 0 }));
  }
  $('p-cc').addEventListener('click', (e) => {
    if (e.target.closest('a[href]') || (window.getSelection && String(window.getSelection()).length)) return;
    const ag = e.target.closest('[data-agent-tool]');
    if (ag) { const sub = ((st.detail.chat && st.detail.chat.subagents) || []).find(a => a.toolUseId === ag.dataset.agentTool); st.tab = 'agents'; paintDetail(); if (sub) $('p-tree').dispatchEvent(new CustomEvent('ui-select', { detail: { id: sub.id } })); return; }
    const more = e.target.closest('[data-cc-more]'); if (more) { st.ccLimit += 400; paintCC(); return; }
    const t = e.target.closest('[data-cc-toggle]'); if (!t) return;
    const k = t.dataset.ccToggle; st.ccOpen.has(k) ? st.ccOpen.delete(k) : st.ccOpen.add(k); paintCC();
  });

  function paintOverview(d, c, ov) {
    const m = d.meta || {};
    const tools = ov.instructions.reduce((a, i) => a + Number(i.toolCount), 0);
    const flags = (c.flags || []).map(f => `<div class="ui-notice" data-tone="${f.tone === 'danger' ? 'fail' : 'wait'}"><strong>${E(f.text)}</strong> ${E({ cost: '최근 1시간 비용이 기준($25)을 넘었습니다.', burst: '최근 10분 요청 수가 기준(150)을 넘었습니다.', errors: '최근 30분에 오류·중단이 3건 이상입니다.', stuck: '도구 호출 결과를 10분 넘게 기다리고 있습니다.', long: '마지막 지시 뒤 3시간 넘게 혼자 돌고 있습니다.', context: '사용량이 기록된 최근 메인 응답 기준으로 컨텍스트 창을 80% 이상 사용했습니다. 자동 압축 시점은 클라이언트마다 다릅니다.' }[f.id] || '')}</div>`).join('');
    const accounts = Object.entries(c.accounts || {}).sort((a, b) => b[1] - a[1]);
    const facts = [
      ['사용자', c.owner ? `${c.owner.name}${c.owner.email ? ' · ' + c.owner.email : ''} (키 ${c.owner.tenant})` : '—'],
      ['출처', `${c.client} · ${placeLong(c, hostName)}${c.version ? ' · Claude Code ' + c.version : ''}${m.osVersion ? ' · ' + m.osVersion : ''}`],
      ['작업 폴더', c.cwd || '—'],
      ['브랜치', c.branch || '—'],
      ['모델', { html: c.model ? X.mark(c.model, c.group) + E(`${c.model}${c.effort ? ' · effort ' + c.effort : ''}${m.thinking ? ' · thinking ' + m.thinking : ''}`) : '—' }],
      ['구독 계정', accounts.length ? accounts.slice(0, 4).map(([a, n]) => `${X.short(a)} ${n}`).join(' · ') + (accounts.length > 4 ? ` 외 ${accounts.length - 4}` : '') : '—'],
      m.mcp && m.mcp.length ? ['MCP', m.mcp.join(', ')] : null,
      m.claudeMd && m.claudeMd.length ? ['지침 파일', m.claudeMd.map(p => relPath(p, c.cwd)).join(' · ')] : null,
      ['기록 출처', recordSource(d.chat)],
      ['세션 ID', c.sid],
    ].filter(Boolean);
    const instr = ov.instructions.slice().reverse().map(i => {
      const top = Object.entries(i.tools).sort((a, b) => b[1] - a[1]).slice(0, 4).map(([n, k]) => `${n} ${k}`).join(' · ');
      return `<button type="button" class="ins${i.open && c.status === 'running' ? ' live' : ''}" data-g="${E(i.i)}">
        <span class="ins-n">#${E(i.i)}</span>
        <span class="ins-b"><span class="ins-t">${E(i.text || '(지시 이전 작업)')}</span>
          <span class="ins-m">${i.at ? X.when(i.at) : ''}${i.durationMs != null ? ' · ' + dur(i.durationMs) : ''} · 도구 ${E(i.toolCount)}${top ? ` (${E(top)})` : ''}${i.edits ? ' · 파일 수정 ' + E(i.edits) : ''}${i.agents ? ' · 에이전트 ' + E(i.agents) : ''} · 요청 ${E(i.requests)} · ${E(X.partialUsd(i.cost, i.costIncomplete, i.group_rate))}${i.errors ? ` · <b class="bad">오류 ${E(i.errors)}</b>` : ''}</span>
          ${i.final ? `<span class="ins-f">→ ${E(i.final)}</span>` : ''}</span></button>`;
    }).join('');
    const files = ov.files.slice(0, 40).map(f => `<div class="file"><span class="fp" title="${E(f.path)}">${E(relPath(f.path, c.cwd))}</span><span class="fn">${E(f.edits)}회${f.added || f.removed ? ` <i class="add">+${E(f.added)}</i> <i class="del">−${E(f.removed)}</i>` : ''}</span></div>`).join('');
    const links = [...new Set([...(c.links || []), ...(ov.links || [])])]
      .filter(u => typeof u === 'string' && /^https?:\/\//i.test(u));
    $('t-ov').innerHTML = `${flags}
      <ui-stat-strip id="ov-stats" lang="ko"></ui-stat-strip>
      <div class="ov-grid">
        <div class="ov-l">
          <h4 class="ui-section-head">지시 <span class="ui-count">${ov.instructions.length}</span></h4>
          <div class="inslist">${instr || '<div class="ui-empty">기록된 지시가 없습니다</div>'}</div>
          ${files ? `<h4 class="ui-section-head">바꾼 파일 <span class="ui-count">${ov.files.length}</span></h4><div class="files">${files}</div>` : ''}
        </div>
        <div class="ov-r">
          ${c.context ? '<ui-context-window id="ov-ctx" lang="ko"></ui-context-window>' : ''}
          ${links.length ? `<h4 class="ui-section-head">링크</h4><div class="lks">${links.map(u => `<a class="ui-chip is-sm" href="${E(u)}" target="_blank" rel="noopener noreferrer">${E(refOf(u))}</a>`).join('')}</div>` : ''}
          <h4 class="ui-section-head">정보</h4>
          <dl class="ui-dl">${facts.map(([k, v]) => `<div><dt>${E(k)}</dt><dd>${k === '모델' ? v.html : E(v)}</dd></div>`).join('')}</dl>
        </div>
      </div>`;
    $('ov-stats').data = {
      layout: 'line', label: '작업 통계',
      metrics: [
        X.costMetric(c.costEst, c.costIncomplete, 'llmux 단가로 계산', c.group_rate),
        { key: 'req', label: '요청', value: c.requests, format: 'int', hint: `메인 ${c.mainRequests} · 서브에이전트 ${c.subagentRequests} · 부속 ${c.sideRequests}` },
        { key: 'tok', label: '토큰', value: (c.tokens_in || 0) + (c.tokens_out || 0), format: 'tokens', hint: `출력 ${X.n(c.tokens_out)}` },
        { key: 'ins', label: '지시', value: ov.instructions.filter(i => i.text).length, format: 'int' },
        { key: 'tools', label: '도구 호출', value: tools, format: 'int' },
        { key: 'span', label: '기간', value: c.first_ms && c.last_ms ? c.last_ms - c.first_ms : null, format: 'duration' },
        { key: 'err', label: '오류', value: c.errors, format: 'int' },
      ],
    };
    if (c.context) {
      const el = $('ov-ctx');
      el.data = { model: modelShort(c.context.model || c.model), window: c.context.window, parts: c.context.parts };
      X.watchMarks(el, (root) => {
        const name = root.querySelector('.cw-model');
        if (name && !name.querySelector('.lx-mm')) { const n = X.markNode(c.context.model || c.model, c.group); if (n) name.prepend(n); }
      });
    }
  }
  $('t-ov').addEventListener('click', (e) => {
    const b = e.target.closest('[data-g]'); if (!b) return;
    st.tab = 'log'; st.openGroups.add('g' + b.dataset.g); paintDetail();
    requestAnimationFrame(() => { const g = $('p-log').shadowRoot && $('p-log').shadowRoot.querySelector(`[data-group="g${CSS.escape(b.dataset.g)}"], [data-key="g${CSS.escape(b.dataset.g)}"]`); g && g.scrollIntoView({ block: 'start' }); });
  });

  /* work log: one group per instruction, tool calls as ui-tool-call-card slots */
  // Grouped by the server's instruction number (entry.gi, see lib/overview.mjs) so 개요 and 작업 로그 agree.
  function groupsOf(entries) {
    const groups = new Map();
    for (const e of entries || []) {
      if (e.kind === 'meta' || e.gi == null) continue;
      let g = groups.get(e.gi);
      if (!g) { g = { id: 'g' + e.gi, i: e.gi, text: null, at: e.ts, entries: [] }; groups.set(e.gi, g); }
      if (e.kind === 'user') { if (e.clean) { g.text = e.clean; g.at = e.ts || g.at; } continue; }
      g.entries.push(e);
    }
    return [...groups.values()].sort((a, b) => a.i - b.i);
  }
  const TOOL_ICON = { Bash: 'terminal', Read: 'file', Write: 'edit', Edit: 'edit', MultiEdit: 'edit', NotebookEdit: 'edit', Grep: 'search', Glob: 'search', WebFetch: 'globe', WebSearch: 'globe', Agent: 'agent', Task: 'agent', TodoWrite: 'list' };
  // One instruction can hold thousands of steps (a long Codex run had 11,000, with 4,600 tool calls): drawing them all,
  // each with a tool card, froze the page. The log draws the newest WL_ENTRIES steps of a group and full tool cards for
  // the newest WL_CARDS tools of an open group; the Claude Code screen still has every step.
  const WL_ENTRIES = 400, WL_CARDS = 40;
  function paintWorkLog(d, ov) {
    const entries = (d.chat && d.chat.entries) || [];
    const groups = groupsOf(entries);
    const byI = new Map(ov.instructions.map(i => [i.i, i]));
    const last = groups[groups.length - 1];
    const cards = [];
    const wl = groups.map(g => {
      const info = byI.get(g.i);
      const open = st.openGroups.has(g.id) || (g === last && !st.closedGroups.has(g.id));
      const skipped = Math.max(0, g.entries.length - WL_ENTRIES);
      const shown = skipped ? g.entries.slice(skipped) : g.entries;
      let budget = WL_CARDS;
      const carded = new Set();
      for (let k = shown.length - 1; k >= 0 && budget > 0 && open; k--) if (shown[k].kind === 'tool' && shown[k].name !== 'Agent' && shown[k].name !== 'Task') { carded.add(k); budget--; }
      const items = skipped ? [{ id: g.id + '-skip', kind: 'notice', at: shown[0].ts, text: `앞선 ${skipped.toLocaleString()}개 단계는 줄였습니다 · 전체는 Claude Code 화면에서 볼 수 있습니다` }] : [];
      shown.forEach((e, k) => {
        const id = `${g.id}-${k + skipped}`;
        if (e.kind === 'tool') {
          const status = e.result ? (e.is_error ? 'error' : 'success') : 'running';
          if (e.name === 'Agent' || e.name === 'Task') {
            items.push({ id, kind: 'agent', at: e.ts, agent: { id, name: e.summary || 'agent', status: e.result ? (e.is_error ? 'failed' : 'done') : 'running', startedAt: e.ts, duration: e.done_ts && e.ts ? e.done_ts - e.ts : undefined, activity: e.prompt ? e.prompt.text.slice(0, 160) : undefined } });
          } else {
            items.push({ id, kind: 'tool', at: e.ts, tool: { name: e.name, status, summary: e.summary } });
            if (carded.has(k)) cards.push({ id, data: { id, name: e.name, summary: e.summary, icon: TOOL_ICON[e.name] || (e.name.startsWith('mcp__') ? 'plug' : 'wrench'), status, args: e.edit ? { file: e.summary, lines: e.edit } : e.summary, result: e.result ? e.result.text + (e.result.more ? `\n… (+${e.result.more}자)` : '') : undefined, at: e.ts, duration: e.done_ts && e.ts ? e.done_ts - e.ts : undefined, maxCodeHeight: 320, openOnError: true, note: e.req ? `${X.short(e.req.account)} · ${X.ms(e.req.duration_ms)} · ${X.requestCost(e.req)}` : undefined } });
          }
        } else if (e.kind === 'agentmsg') {
          items.push({ id, kind: 'notice', at: e.ts, text: X.clean(e.text).slice(0, 600) });
        } else if (e.kind === 'assistant') {
          items.push({ id, kind: 'narration', at: e.ts, text: e.text });
        } else if (e.kind === 'thinking') {
          items.push({ id, kind: 'narration', at: e.ts, label: '생각', text: e.text ? e.text + (e.more ? ' …' : '') : `(${X.n(e.chars)}자)` });
        }
      });
      const lastNarr = [...items].reverse().find(x => x.kind === 'narration' && !x.label);
      if (lastNarr && (g !== last || (st.detail.card && st.detail.card.status !== 'running'))) lastNarr.kind = 'final';
      return {
        id: g.id, ref: g.i ? '#' + g.i : undefined, title: g.text ? g.text.slice(0, 160) : '지시 이전 작업', at: g.at, count: g.entries.length, open,
        meta: info ? [info.durationMs != null ? { label: '소요', value: dur(info.durationMs) } : null, { label: '도구', value: String(info.toolCount) }, { label: '요청', value: String(info.requests) }, { label: '비용', value: X.partialUsd(info.cost, info.costIncomplete, info.group_rate) }].filter(Boolean) : undefined,
        entries: g.text ? [{ id: g.id + '-i', kind: 'instruction', at: g.at, text: g.text }, ...items] : items,
      };
    });
    const log = $('p-log');
    log.data = { groups: wl, live: st.detail.card && st.detail.card.status === 'running', emptyText: '기록된 작업이 없습니다', startText: d.chat && d.chat.source === 'raw-io' ? 'llmux 원문에서 다시 만든 기록입니다' : undefined };
    // tool cards for open groups only (hundreds of closed cards would cost more than they show)
    const want = new Set(cards.map(c => c.id)), have = new Map();
    for (const el of [...log.querySelectorAll('ui-tool-call-card')]) { if (want.has(el.dataset.id)) have.set(el.dataset.id, el); else el.remove(); }
    for (const c of cards) {
      let el = have.get(c.id);
      if (!el) { el = document.createElement('ui-tool-call-card'); el.setAttribute('lang', 'ko'); el.slot = 'tool-' + c.id; el.dataset.id = c.id; log.appendChild(el); }
      el.data = c.data;
    }
  }
  $('p-log').addEventListener('ui-toggle', (e) => {
    const id = e.detail && (e.detail.groupId || e.detail.id);
    if (!id || !/^g\d+$/.test(id)) return;
    if (e.detail.open || e.detail.expanded) { st.openGroups.add(id); st.closedGroups.delete(id); }
    else { st.openGroups.delete(id); st.closedGroups.add(id); }
    if (st.detail) paintWorkLog(st.detail, st.detail.overview || { instructions: [] });
  });

  function paintConversation(d, c) {
    const entries = (d.chat && d.chat.entries) || [];
    const turns = [];
    let toolsSince = Object.create(null);
    const flushFacts = () => { const f = Object.entries(toolsSince); toolsSince = Object.create(null); return f.length ? [['도구', f.map(([n, k]) => `${n}${k > 1 ? ' ×' + k : ''}`).join(', ')]] : undefined; };
    entries.forEach((e, k) => {
      if (e.kind === 'user') turns.push({ id: 'u' + k, role: 'user', name: c.owner ? c.owner.short : '사용자', at: e.ts, text: X.clean(e.text) });
      else if (e.kind === 'tool') toolsSince[e.name] = (toolsSince[e.name] || 0) + 1;
      else if (e.kind === 'assistant') {
        const prev = turns[turns.length - 1];
        const facts = flushFacts();
        if (prev && prev.role === 'assistant' && !facts) { prev.markdown += '\n\n' + e.text; return; }
        turns.push({ id: 'a' + k, role: 'assistant', name: modelShort(e.model || c.model) || 'Claude', at: e.ts, markdown: e.text, facts });
      }
    });
    const tail = flushFacts();
    if (tail && c.status === 'running') turns.push({ id: 'p', role: 'pending', name: modelShort(c.model) || 'Claude', progress: { startedAt: c.last_ms || Date.now(), verb: '작업 중' }, facts: tail });
    $('p-conv').data = { turns: turns.slice(-st.turns), hasMore: turns.length > st.turns, assistantName: 'Claude', emptyText: '대화 기록이 없습니다', live: c.status === 'running' };
  }
  $('p-conv').addEventListener('ui-load-older', () => {
    if (!st.detail) return;
    st.turns += 200;
    paintConversation(st.detail, st.detail.card || {});
  });
  // provider mark left of each answer's model name
  X.watchMarks($('p-conv'), (root) => {
    const cc = st.detail && st.detail.card;
    for (const name of root.querySelectorAll('.cv-turn:not([data-role="user"]):not([data-role="system"]) .cv-name')) {
      if (name.querySelector('.lx-mm')) continue;
      const text = name.textContent.trim();
      const n = X.markNode(text, cc && text === modelShort(cc.model) ? cc.group : null);
      if (n) name.prepend(n);
    }
  });

  /* 요청: newest first. The first page loads with the tab; the next older page loads by itself when the end of the
     list scrolls into view (GET /api/session/:sid/requests?before=<cursor>); a running session's new requests are
     put on top (?after=<cursor>). Cursors are "at_ms:id", so rows arriving on top never repeat or skip a row. */
  function newReq(limit) { return { limit: limit || 50, kind: '', total: 0, dropped: 0, rows: [], more: false, busy: '', error: '', gen: 0 }; }
  const cursorOf = (r) => `${r.at_ms}:${r.id}`;
  const reqSeen = (rows) => new Set(rows.map(cursorOf));
  async function fetchReq(sid, q, extra) {
    return ctx.get(`/api/session/${sid}/requests?limit=${q.limit}${q.kind ? '&kind=' + encodeURIComponent(q.kind) : ''}${extra}`);
  }
  // One request at a time per list; a filter change (new gen) or another session drops a late answer.
  async function reqJob(kind, extra, apply) {
    const sid = st.sel, q = st.req; if (!sid || (q.busy && kind !== 'first')) return;
    const gen = kind === 'first' ? ++q.gen : q.gen;
    q.busy = kind; q.error = ''; if (kind !== 'top') paintReqFoot();
    let page = null, err = '';
    try { page = await fetchReq(sid, q, extra); } catch (e) { err = String(e.message || e); }
    if (st.sel !== sid || st.req !== q || q.gen !== gen) return;
    q.busy = '';
    if (err) { if (kind !== 'top') q.error = err; paintReqFoot(); return; }
    apply(page);
    paintReqHead(); paintReqFoot();
    requestAnimationFrame(fillView);
  }
  function loadRequests() {
    const q = st.req; Object.assign(q, { rows: [], total: 0, more: false }); $('p-runs').replaceChildren(); paintReqHead();
    watchReqEnd();
    return reqJob('first', '', (p) => { Object.assign(q, { rows: p.rows, total: p.total, more: p.more, dropped: p.dropped || 0 }); addRuns(p.rows, 'append'); });
  }
  function loadMoreRequests() {
    const q = st.req; if (q.busy || q.error || !q.more || !q.rows.length) return;
    return reqJob('more', '&before=' + encodeURIComponent(cursorOf(q.rows[q.rows.length - 1])), (p) => {
      const seen = reqSeen(q.rows), add = p.rows.filter(r => !seen.has(cursorOf(r)));
      q.rows = q.rows.concat(add); addRuns(add, 'append');
      Object.assign(q, { total: p.total, more: p.more, dropped: p.dropped || 0 });
    }).then(() => { if (st.req === q && !q.more && q.total > q.rows.length) refreshRequests(); }); // at the end, newer requests that came in on top
  }
  function refreshRequests() {
    const q = st.req; if (q.busy || !q.rows.length) return;
    return reqJob('top', '&after=' + encodeURIComponent(cursorOf(q.rows[0])), (p) => {
      if (p.gap) { loadRequests(); return; }
      const seen = reqSeen(q.rows), add = p.rows.filter(r => !seen.has(cursorOf(r)));
      q.total = p.total; if (!add.length) return;
      // Keep what the reader is looking at in place while rows are added above it.
      const b = reqScroller(), h0 = b ? b.scrollHeight : 0;
      q.rows = add.concat(q.rows); addRuns(add, 'prepend');
      if (b && b.scrollTop > 0) b.scrollTop += b.scrollHeight - h0;
    });
  }
  // The drawer body is the scroll box (open shadow root of ui-drawer).
  const reqScroller = () => (panel.shadowRoot && panel.shadowRoot.querySelector('.dr-body')) || null;
  const END_MARGIN = 800;
  let reqIO = null;
  function watchReqEnd() {
    if (reqIO || !('IntersectionObserver' in window)) return;
    reqIO = new IntersectionObserver((es) => { if (st.tab === 'req' && es.some(e => e.isIntersecting)) loadMoreRequests(); }, { root: reqScroller(), rootMargin: `0px 0px ${END_MARGIN}px 0px` });
    reqIO.observe($('p-more'));
  }
  // The observer only reports changes: when a page leaves the end still in view (short rows, tall drawer), go on.
  function fillView() {
    const b = reqScroller(), end = $('p-more');
    if (st.tab !== 'req' || !b || !end.offsetParent) return;
    if (end.getBoundingClientRect().top < b.getBoundingClientRect().bottom + END_MARGIN) loadMoreRequests();
  }
  function paintReqFoot() {
    const q = st.req, left = Math.max(0, q.total - q.rows.length);
    $('p-more').innerHTML = q.error ? `<span class="hint">불러오지 못했습니다 (${E(q.error)})</span><button type="button" class="ui-btn" data-rmore>다시 시도</button>`
      : q.busy === 'first' || q.busy === 'more' ? '<span class="hint"><span class="ui-spinner is-sm" aria-hidden="true"></span> 불러오는 중…</span>'
      : q.more ? `<button type="button" class="ui-btn" data-rmore>${Math.min(q.limit, left).toLocaleString()}건 더 보기</button><span class="hint">남은 요청 ${left.toLocaleString()}건 · 스크롤하면 이어서 불러옵니다</span>`
      : q.total && q.dropped ? `<span class="hint">보관된 최근 요청까지 모두 불러왔습니다 · ${q.rows.length.toLocaleString()}건. ${q.kind ? '이 화면은 세션당 최근 4,000건까지만 보관합니다' : `그보다 오래된 ${E(q.dropped.toLocaleString())}건은 보관하지 않습니다 (세션당 최근 4,000건까지)`}</span>`
      : q.total ? `<span class="hint">마지막 요청까지 모두 불러왔습니다 · ${q.rows.length.toLocaleString()}건</span>`
      : q.gen ? '<span class="hint">이 세션에 기록된 llmux 요청이 없습니다</span>' : '';
  }
  function paintReqHead() {
    const q = st.req;
    const kinds = (st.detail && st.detail.requestKinds) || {};
    $('p-pager').innerHTML = `<span class="hint" aria-live="polite">최신순 · ${q.rows.length.toLocaleString()} / ${E(q.total.toLocaleString())}건 불러옴</span>
      <span class="rv-acts"><select class="ui-select-chip" data-rk aria-label="종류"><option value="">모든 종류 (${Object.values(kinds).reduce((a, b) => a + Number(b), 0)})</option>${Object.entries(kinds).sort((a, b) => b[1] - a[1]).map(([k, n]) => `<option value="${E(k)}" ${q.kind === k ? 'selected' : ''}>${E(KIND_LABEL[k] || k)} (${E(n)})</option>`).join('')}</select>
      <select class="ui-select-chip" data-rl aria-label="한 번에 불러올 개수">${[25, 50, 100, 200].map(n => `<option value="${E(n)}" ${q.limit === n ? 'selected' : ''}>${E(n)}건씩</option>`).join('')}</select></span>`;
  }
  const runOf = (r) => ({
    id: `${r.id}:${r.at_ms}`,
    title: `${KIND_LABEL[r.msg_kind] || r.msg_kind || '요청'} · ${modelShort(r.model)}${r.effort ? ' · ' + r.effort : ''} · #${r.id}`,
    status: requestFailed(r) ? 'failed' : 'done',
    startedAt: r.at_ms - (r.duration_ms || 0), endedAt: r.at_ms, durationMs: r.duration_ms,
    tokens: r.tokens ? { input: X.count(r.tokens, 'input'), output: X.count(r.tokens, 'output'), cacheRead: r.tokens.cache_read, cacheWrite: r.tokens.cache_creation } : undefined,
    costUsd: r.costIncomplete && !r.cost ? undefined : r.cost, approx: r.costIncomplete || r.cost_usd == null || !!r.group_rate,
    canOpen: true,
    notes: [r.group_rate ? { label: '단가', value: X.groupRate } : null, r.costIncomplete ? { label: '비용', value: r.cost ? X.incompleteCost : `— · ${X.incompleteCost}` } : null,
      { label: '계정', value: X.short(r.account) }, { label: '첫 바이트', value: X.ms(r.ttfb_ms) }, r.status >= 400 ? { label: '상태', value: String(r.status) } : null].filter(Boolean),
  });
  // Each loaded page is its own <ui-task-runs>: adding a page draws only that page, never the whole list again
  // (one list of 2,000 rows takes ~270 ms to redraw, which stalls the scroll on every page).
  function addRuns(rows, where) {
    if (!rows.length) return;
    const el = document.createElement('ui-task-runs');
    el.setAttribute('lang', 'ko'); el.setAttribute('flush', '');
    el.data = { title: '', runs: rows.map(runOf), totals: false };
    // provider mark left of the model name in each row title (`${kind} · ${model} · …`)
    const byId = new Map(rows.map(r => [`${r.id}:${r.at_ms}`, r]));
    X.watchMarks(el, (root) => {
      for (const li of root.querySelectorAll('.tr-run[data-id]')) {
        const name = li.querySelector('.tr-name'), r = byId.get(li.dataset.id);
        if (name && r && r.model && !name.querySelector('.lx-mm')) X.insertBefore(name, modelShort(r.model), X.markNode(r.model, r.group));
      }
    });
    $('p-runs')[where](el);
  }
  $('p-pager').addEventListener('change', (e) => {
    if (e.target.matches('[data-rk]')) { st.req.kind = e.target.value; loadRequests(); }
    if (e.target.matches('[data-rl]')) { st.req.limit = Number(e.target.value); loadRequests(); }
  });
  $('p-more').addEventListener('click', (e) => {
    if (!e.target.closest('[data-rmore]')) return;
    st.req.error = ''; if (st.req.rows.length) loadMoreRequests(); else loadRequests();
  });
  $('p-runs').addEventListener('ui-open', (e) => {
    const [id, at] = String(e.detail.id).split(':').map(Number);
    const row = st.req.rows.find(r => r.id === id && r.at_ms === at) || { id, at_ms: at };
    ctx.openRaw(row);
  });

  function paintAgents(d, c, subs) {
    $('p-tree').data = {
      title: '서브에이전트',
      nodes: [{ id: 'main', name: c.title || '메인', status: c.status === 'running' ? 'running' : 'done', model: modelShort(c.model) }]
        .concat(subs.map(a => ({ id: a.id, parentId: 'main', name: a.type || 'agent', role: a.description || undefined, status: 'done', endedAt: a.mtime, summary: a.description || undefined }))),
      density: 'rich',
      selectedId: st.agent || null,
    };
  }
  $('p-tree').addEventListener('ui-select', async (e) => {
    const id = e.detail.id; if (!id || !st.sel) return;
    if (id === 'main') {
      st.agent = null;
      $('p-agent').replaceChildren();
      st.tab = 'conv';
      paintDetail();
      return;
    }
    st.agent = id;
    $('p-agent').innerHTML = '<div class="x-empty">불러오는 중…</div>';
    const sid = st.sel;
    const r = await ctx.get('/api/session/' + sid + '/agent/' + encodeURIComponent(id)).catch(() => null);
    if (st.sel !== sid || st.agent !== id) return;
    $('p-agent').innerHTML = r ? `<div class="x-dim" style="padding:0 0 8px">${E(r.type || '')} · ${E(r.description || '')}</div>` + X.renderChat(r.entries || []) : '<div class="x-empty">기록을 찾을 수 없습니다</div>';
  });

  return { open, close, refresh, get sid() { return st.sel; } };
}
