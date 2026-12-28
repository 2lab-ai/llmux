/* Formatting and common presentation helpers. API access belongs to the signed-in page context. */
(function () {
  'use strict';
  const X = window.X = {};

  // Replace innerHTML only when it changed, so clicks and text selection survive polling.
  X.setHTML = (el, html) => { if (el && el._x !== html) { el._x = html; el.innerHTML = html; } };

  /* ---------- format ---------- */
  X.esc = (s) => String(s ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
  X.n = (v) => { if (v == null || isNaN(v)) return '—'; const a = Math.abs(v); return a >= 1e9 ? (v / 1e9).toFixed(1) + 'G' : a >= 1e6 ? (v / 1e6).toFixed(1) + 'M' : a >= 1e3 ? (v / 1e3).toFixed(1) + 'k' : String(Math.round(v)); };
  X.usd = (v) => v == null || isNaN(v) ? '—' : v >= 1000 ? '$' + X.n(v) : v >= 1 ? '$' + Number(v).toFixed(2) : '$' + Number(v).toFixed(3);
  X.count = (tokens, side) => tokens?.missing?.[side] ? undefined : tokens?.[side];
  X.incompleteCost = '일부 비용 미포함';
  // Missing usage or rates make zero an unknown, not a free request.
  X.groupRate = '모델별 단가가 없어 같은 계열이나 공급자의 기본 단가를 적용한 금액이 포함됩니다.';
  X.partialUsd = (amount, incomplete, groupRate) => {
    if (!Number.isFinite(amount) || amount < 0 || (incomplete && !amount)) return '—';
    const text = amount > 0 && amount < 0.001 ? '<$0.001' : X.usd(amount);
    return (groupRate ? '≈' : '') + text + (incomplete ? '+?' : '');
  };
  X.requestCost = r => X.partialUsd(r.cost_usd, r.priced === false, r.group_rate);
  X.costMetric = (amount, incomplete, hint, groupRate) => ({
    key: 'cost', label: incomplete ? '추정 비용 (일부)' : '추정 비용', format: 'usd',
    value: incomplete && !amount ? null : amount, hint: groupRate ? [incomplete && X.incompleteCost, X.groupRate].filter(Boolean).join(' · ') : incomplete ? X.incompleteCost : hint,
  });
  X.dur = (secs) => { if (secs == null || isNaN(secs)) return '—'; secs = Math.max(0, Math.round(secs)); const d = Math.floor(secs / 86400), h = Math.floor(secs % 86400 / 3600), m = Math.floor(secs % 3600 / 60), s = secs % 60; return d ? `${d}d ${h}h` : h ? `${h}h ${m}m` : m ? `${m}m ${s}s` : `${s}s`; };
  X.ms = (v) => v == null || isNaN(v) ? '—' : v >= 60000 ? X.dur(v / 1000) : v >= 1000 ? (v / 1000).toFixed(1) + 's' : Math.round(v) + 'ms';
  X.time = (ms) => { if (!ms) return ''; const d = new Date(ms); return [d.getHours(), d.getMinutes(), d.getSeconds()].map(x => String(x).padStart(2, '0')).join(':'); };
  X.when = (ms) => { if (!ms) return '—'; const d = new Date(ms), now = new Date(); return d.toDateString() === now.toDateString() ? X.time(ms).slice(0, 5) : `${d.getMonth() + 1}/${d.getDate()} ${X.time(ms).slice(0, 5)}`; };
  X.clean = (t) => String(t || '').replace(/<speaker>[^<]*<\/speaker>/g, '').replace(/<\/?[a-z_-]+(\s[^>]*)?>/gi, ' ').replace(/\s+/g, ' ').trim();
  /* ---------- provider marks left of model names ----------
   * The drawings are @2lab.ai/ui's model marks, loaded by app.js from /ui/llmux-model-mark.js (X.setMarks, or
   * X.marksFailed when the load fails); the provider is X.providerOf (provider.js). Until the marks load, or if they
   * cannot, names stay plain. When they arrive, component watchers still on the page run once and `llmux-marks`
   * tells the page to repaint its light-DOM views. */
  let MARKS = null, SETTLED = false;
  const waiting = new Map(); // host → run, only while the load is pending; hosts that left the page are dropped
  const settle = (mod) => {
    SETTLED = true; MARKS = mod;
    if (mod) for (const [host, run] of waiting) if (host.isConnected) run();
    waiting.clear();
    if (mod) document.dispatchEvent(new Event('llmux-marks'));
  };
  X.setMarks = (mod) => settle(mod && typeof mod.modelMarkSvg === 'function' ? mod : null);
  X.marksFailed = () => settle(null);
  const markSvg = (v) => MARKS.modelMarkSvg(v).replace('<svg ', '<svg width="100%" height="100%" ');
  const markHue = (v) => (MARKS.MODEL_MAKER_COLOR || {})[v] || '';
  // A Claude Code placeholder in the model slot (`<synthetic>`, its own error and interrupt notes) is not a model.
  const markable = (model) => MARKS && X.providerOf && model && !/^<[^>]*>$/.test(String(model).trim());
  // Light DOM: styled by .mm in core.css.
  X.mark = (model, group) => {
    if (!markable(model)) return '';
    const v = X.providerOf(model, group), hue = markHue(v), who = X.providerName(v);
    return `<span class="mm" data-vendor="${X.esc(v)}"${hue ? ` style="--mm-hue:${X.esc(hue)}"` : ''}${who ? ` title="${X.esc(who)}"` : ''} aria-hidden="true">${markSvg(v)}</span>`;
  };
  // Inside a component's shadow root, where core.css does not reach: the same mark, with its layout inline.
  X.markNode = (model, group) => {
    const html = X.mark(model, group); if (!html) return null;
    const el = document.createRange().createContextualFragment(html).firstElementChild;
    el.className = 'lx-mm';
    el.style.cssText += ';display:inline-block;width:1.05em;height:1.05em;vertical-align:-0.17em;margin-right:0.3em;flex:none;color:var(--mm-hue,currentColor)';
    return el;
  };
  // Keep marks in a component that renders its own text (ui-task-runs, ui-context-window, ui-conversation):
  // `apply(shadowRoot)` adds the marks that are missing, after the first render and after every re-render.
  X.watchMarks = (host, apply) => {
    if (SETTLED && !MARKS) return; // the marks will never come: names stay plain, nothing to watch
    const start = () => {
      const root = host.shadowRoot; if (!root) return;
      // MutationObserver already batches a render into one callback; apply() adds only missing marks, so its own
      // insertions trigger one more pass that changes nothing.
      const run = () => { if (MARKS) apply(root); };
      new MutationObserver(run).observe(root, { childList: true, subtree: true, characterData: true });
      if (MARKS) { run(); return; }
      if (SETTLED) return;
      for (const h of waiting.keys()) if (!h.isConnected) waiting.delete(h);
      waiting.set(host, run);
    };
    if (host.shadowRoot) start(); else customElements.whenDefined(host.localName).then(() => requestAnimationFrame(start));
  };
  // Put `node` in front of the first occurrence of `text` inside `el` (splitting the text node it sits in).
  X.insertBefore = (el, text, node) => {
    if (!el || !node || !text) return false;
    const walk = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
    for (let t = walk.nextNode(); t; t = walk.nextNode()) {
      const i = t.data.indexOf(text); if (i < 0) continue;
      const rest = i > 0 ? t.splitText(i) : t;
      rest.parentNode.insertBefore(node, rest);
      return true;
    }
    return false;
  };
  X.short = (acct) => !acct ? '—' : acct.includes(':') ? acct.slice(acct.indexOf(':') + 1) : acct;
  X.group = (acct) => (acct || '').split(':')[0];

  X.md = function (src) {
    const parts = String(src || '').split(/```/);
    return parts.map((p, i) => {
      if (i % 2) { const nl = p.indexOf('\n'); return `<pre class="x-code">${X.esc(nl >= 0 ? p.slice(nl + 1) : p)}</pre>`; }
      return X.esc(p)
        .replace(/^### (.*)$/gm, '<b>$1</b>').replace(/^## (.*)$/gm, '<b>$1</b>').replace(/^# (.*)$/gm, '<b>$1</b>')
        .replace(/\*\*([^*]+)\*\*/g, '<b>$1</b>').replace(/`([^`\n]+)`/g, '<code>$1</code>')
        .replace(/^(\s*)[-*] /gm, '$1• ');
    }).join('');
  };

  /* ---------- chat (Claude Code transcript look) ---------- */
  const toolName = (n) => { if (!n) return 'tool'; if (n.startsWith('mcp__')) { const p = n.split('__'); return `${p[1]}·${p.slice(2).join('_')}`; } return n; };
  X.metric = (r) => !r ? '' : `<span class="x-metric" title="llmux request #${X.esc(r.id)} · ${X.esc(r.account || '')}">${X.esc(X.short(r.account))} · ${X.ms(r.duration_ms)} · ${X.n(X.count(r.tokens, 'output'))} out · ${X.esc(X.requestCost(r))}</span>`;

  X.renderChat = function (entries, opt = {}) {
    const showMeta = !!opt.showMeta, showThinking = opt.showThinking !== false;
    const out = [];
    for (const e of entries) {
      if (e.kind === 'meta' && !showMeta) continue;
      if (e.kind === 'user') out.push(`<div class="x-msg x-user"><span class="x-gl">›</span><div class="x-body">${X.esc(e.text)}${e.more ? `<span class="x-more">… +${X.n(e.more)} chars</span>` : ''}</div><span class="x-ts">${X.time(e.ts)}</span></div>`);
      else if (e.kind === 'agentmsg') out.push(`<div class="x-msg x-meta"><span class="x-gl">⇄</span><div class="x-body">${X.esc(e.text.slice(0, 400))}${e.text.length > 400 || e.more ? '…' : ''}</div></div>`);
      else if (e.kind === 'meta') out.push(`<div class="x-msg x-meta"><span class="x-gl">·</span><div class="x-body">${X.esc(e.text.slice(0, 300))}${e.text.length > 300 || e.more ? '…' : ''}</div></div>`);
      else if (e.kind === 'assistant') out.push(`<div class="x-msg x-asst"><span class="x-gl x-dot">⏺</span><div class="x-body">${X.md(e.text)}${e.more ? `<span class="x-more">… +${X.n(e.more)} chars</span>` : ''}</div><span class="x-ts">${X.time(e.ts)}${e.req ? '<br>' + X.metric(e.req) : ''}</span></div>`);
      else if (e.kind === 'thinking' && showThinking) out.push(`<details class="x-msg x-think"><summary><span class="x-gl">✻</span> Thinking… <span class="x-dim">${X.n(e.chars)} chars</span></summary><div class="x-body x-dim">${X.esc(e.text)}${e.more ? '…' : ''}</div></details>`);
      else if (e.kind === 'tool') {
        const res = e.result ? e.result.text : null;
        const lines = res ? res.split('\n') : [];
        const head = lines.slice(0, opt.resultLines || 4).join('\n');
        const isAgent = e.name === 'Agent' || e.name === 'Task';
        const st = e.is_error ? 'x-err' : res == null ? 'x-pending' : '';
        out.push(`<div class="x-msg x-tool ${st}" data-tool="${X.esc(e.id)}"><span class="x-gl x-dot">⏺</span><div class="x-body"><b>${X.esc(toolName(e.name))}</b>(<span class="x-arg">${X.esc(e.summary)}</span>)${e.edit ? ` <span class="x-diff">+${X.esc(e.edit.added)} −${X.esc(e.edit.removed)}</span>` : ''}
          ${isAgent && opt.agentLink ? ` <a class="x-agent" data-agent-tool="${X.esc(e.id)}">open subagent ›</a>` : ''}
          ${res != null ? `<div class="x-res"><span class="x-elbow">⎿</span><pre>${X.esc(head) || '(출력 없음)'}${lines.length > (opt.resultLines || 4) || e.result.more ? `\n<span class="x-dim">… +${lines.length - (opt.resultLines || 4) > 0 ? lines.length - (opt.resultLines || 4) + ' lines' : ''}${e.result.more ? ' ' + X.n(e.result.more) + ' chars' : ''}</span>` : ''}</pre></div>` : `<div class="x-res"><span class="x-elbow">⎿</span><span class="x-dim">실행 중…</span></div>`}
        </div><span class="x-ts">${X.time(e.ts)}${e.req ? '<br>' + X.metric(e.req) : ''}</span></div>`);
      }
    }
    return out.join('') || '<div class="x-empty">아직 기록이 없습니다.</div>';
  };

  X.toast = function (msg) {
    let el = document.getElementById('x-toast');
    if (!document.getElementById('bar')) return;
    if (!el) {
      el = document.createElement('div');
      el.id = 'x-toast';
      el.setAttribute('role', 'status');
      el.setAttribute('popover', 'manual');
    }
    // A drawer uses a native modal dialog. Its feedback belongs in the
    // same top layer rather than behind the scrim.
    const host = document.querySelector('#raw-sheet[open]') || document.querySelector('#panel[open]') || document.body;
    if (host !== el.parentElement) host.append(el);
    el.textContent = msg;
    el.showPopover?.();
    el.classList.add('on');
    clearTimeout(el._t);
    el._t = setTimeout(() => el.remove(), 2800);
  };
  X.copy = async function (text, label = '텍스트') {
    try { await navigator.clipboard.writeText(String(text)); }
    catch { X.toast('복사하지 못했습니다. 브라우저의 클립보드 권한을 확인해 주세요.'); return false; }
    X.toast(label + ' 복사 완료');
    return true;
  };

  /* Labels for the daemon's `auth_failure.cause` ids (src/auth_cause.rs). */
  X.AUTH_CAUSE = {
    login_expired: ['Login expired', 'sign in again'],
    login_rotated: ['Login rotated', 'sign in again'],
    login_revoked: ['Login revoked', 'sign in again'],
    refresh_rejected: ['Refresh rejected', 'sign in again'],
    client_rejected: ['OAuth client rejected', 'update llmux'],
    token_rejected: ['Token rejected', 'sign in again'],
    key_rejected: ['Key rejected', 'add a valid key'],
    account_rejected: ['Account rejected', 'check the account, then sign in again'],
    access_suspended: ['Access suspended', 'resolve with the provider, then sign in again'],
    usage_forbidden: ['Usage forbidden', 'sign in again'],
    provider_error: ['Provider error', 'check the daemon log, then sign in again'],
  };

  /* ---------- Accounts view (with management actions) ---------- */
  // The window in which `llmux status` lists a login as expiring
  // (LOGIN_EXPIRY_WARN in src/scheduler/select.rs). A refresh cannot extend the
  // sign-in, so the fix is a new login before it ends.
  X.LOGIN_EXPIRY_WARN_S = 5 * 86400;
  X.accountState = function (a, p) {
    const s = baseState(a, p);
    if (s[0] === 'error' || !a.login_expires_at_ms) return s;
    const loginLeft = a.login_expires_at_ms / 1000 - Date.now() / 1000;
    if (loginLeft > X.LOGIN_EXPIRY_WARN_S) return s;
    const ends = loginLeft > 0 ? 'login ends in ' + X.dur(loginLeft) : 'login ended';
    return [s[0], s[1] + ' · ' + ends + ' · sign in again', 'warn'];
  };
  function baseState(a, p) {
    const now = Date.now() / 1000;
    const w7 = a.seven_day && a.seven_day.resets_at > now ? a.seven_day.utilization : a.seven_day ? 0 : null;
    if (a.paused) return ['paused', 'Paused', 'mute'];
    if (!a.healthy) {
      // The daemon's classified cause (`auth_failure.cause`) names the fix;
      // older daemons send none and keep the generic label.
      const cause = a.auth_failure && X.AUTH_CAUSE[a.auth_failure.cause];
      const code = a.auth_failure_status ? ' ' + a.auth_failure_status : '';
      if (cause) return ['error', cause[0] + code + ' · ' + cause[1], 'bad'];
      return ['error', a.auth_failure_status ? 'Sign-in failed' + code : 'Unhealthy', 'bad'];
    }
    if (a.cooldown_until && a.cooldown_until > now) return ['cool', 'Cooling ' + X.dur(a.cooldown_until - now), 'warn'];
    if (w7 != null && w7 >= p.seven_day_max) return ['spent', '7d used up', 'warn'];
    if (a.status === 'active') return ['active', 'Serving', 'good'];
    return ['ok', 'Ready', 'ok'];
  }
  /* Plan and personal / team per account (`.prd/25`, amended 2026-11-16),
     from the daemon's `plan` object. Only Claude OAuth and Codex carry plans
     (`has_plan` in src/tui/view.rs): `-` elsewhere, `?` until the daemon has
     read it. Returns [plan, type, hover detail]. */
  X.PLAN_KINDS = ['oauth', 'codex'];
  X.accountPlan = function (a) {
    if (!X.PLAN_KINDS.includes(a.type)) return ['-', '-', ''];
    const p = a.plan || {};
    const detail = [
      p.organization_type && 'org ' + p.organization_type,
      p.rate_limit_tier && 'tier ' + p.rate_limit_tier,
      p.seat_tier && 'seat ' + p.seat_tier,
      p.plan_type && 'plan_type ' + p.plan_type,
      p.plan_name && 'named "' + p.plan_name + '"',
    ].filter(Boolean).join(' · ');
    return [p.label || '?', p.account_type || '?', detail];
  };
})();
