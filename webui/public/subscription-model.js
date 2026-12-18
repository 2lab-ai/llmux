// The identity of a selection is always the daemon's account name or key ID.
// A provider label, search result position or masked display text is never a target.
export const providers = {
  oauth:'Claude', codex:'Codex', grok:'Grok', gemini:'Gemini', openrouter:'OpenRouter', apikey:'Anthropic API'
};
export const subscription = type => ['oauth','codex','grok','gemini'].includes(type);
export const providerID = type => type === 'oauth' || type === 'apikey' ? 'claude' : type;
const compare = new Intl.Collator('ko', { numeric:true, sensitivity:'base' }).compare;
const currentTime = () => Math.floor(Date.now()/1000);
const named = p => p.name !== 'shared' && !p.name.startsWith('key:');
export const namedPools = doc => doc.pools.filter(named).map(p => p.name).sort(compare);
export const liveKeys = doc => doc.keys.filter(k => k.revoked_at_ms == null)
  .sort((a,b) => compare(a.name,b.name) || compare(a.id,b.id));
export const members = (doc,pool) => doc.accounts.filter(a => (a.pool || 'shared') === pool);
export const modeName = mode => mode === 'default' ? '기본' : mode === 'round-robin' ? '순환' : '전역 설정';
export const poolName = (doc,pool) => {
  if (!pool || pool === 'shared') return '공용';
  if (!pool.startsWith('key:')) return pool;
  const key = doc.keys.find(k => 'key:'+k.id === pool);
  return key ? key.name + ' 전용' : '지정 사용자 없음';
};

export function poolOptions(doc) {
  return [
    {value:'shared', label:'공용', detail:'모든 사용자가 쓸 수 있습니다.'},
    ...liveKeys(doc).map(k => ({ value:'key:'+k.id, label:k.name, group:'사용자 전용',
      detail:[k.suspended && '정지된 키',k.email,k.id].filter(Boolean).join(' · ') })),
    ...namedPools(doc).map(value => ({value,label:value,group:'이름 있는 풀'}))
  ];
}

export function assignment(doc, account, pool, until, now = currentTime()) {
  if (!doc.accounts.some(a => a.name === account) || !poolOptions(doc).some(o => o.value === pool)) {
    throw new Error('배정 대상을 찾지 못했습니다. 목록을 새로고침하세요.');
  }
  if (until == null) return {account,pool};
  if (pool === 'shared' || (until !== 'reset' && (!Number.isSafeInteger(until) || until <= now || until > now + 30*86400))) {
    throw new Error('종료 시각은 지금부터 30일 이내로 지정하세요.');
  }
  return {account,pool,until};
}

export function orderedPools(doc, id, pools) {
  const names = namedPools(doc);
  if (id != null && !liveKeys(doc).some(k => k.id === id)) throw new Error('사용자 키를 다시 선택하세요.');
  if (id != null && pools === null) return {id,pools};
  if (!Array.isArray(pools) || pools.some(name => !names.includes(name)) || new Set(pools).size !== pools.length) {
    throw new Error('목록을 새로고침하고 추가 풀을 다시 선택하세요.');
  }
  return id == null ? {pools:[...pools]} : {id,pools:[...pools]};
}

export function limits(account, week, fable) {
  const ratio = input => {
    if (!input.trim()) return null;
    const value = Number(input);
    if (!Number.isFinite(value) || value < 0 || value > 100) throw new Error('0~100% 사이의 값을 입력하세요.');
    return value / 100;
  };
  return {account, seven_day_max:ratio(week), fable_weekly_max:ratio(fable)};
}

export function loginMethod(doc,admin,type) {
  if (!admin && (doc.desktop_login_blocked || !subscription(type))) return 'blocked';
  if (type === 'apikey') return 'key';
  if (!doc.remote_login) return type === 'grok' ? 'device' : 'desktop';
  if (type === 'codex' || type === 'grok') return 'device';
  if (type === 'gemini' && doc.gemini_login === false) return 'blocked';
  if (doc.browser_login === false) return 'blocked';
  return type === 'oauth' ? 'islands' : 'browser';
}

export async function startLogin(doc,admin,type,owns,post,confirm) {
  if (!owns() || loginMethod(doc,admin,type) === 'blocked') return null;
  const provider = providerID(type);
  try {
    return await post({provider});
  } catch (err) {
    if (!owns()) return null;
    if (!doc.remote_login || err.status !== 409 || err.body?.code !== 'login_pending') throw err;
    if (!await confirm() || !owns()) return null;
    return post({provider,replace:true});
  }
}

// The provider exposes code#state. Never send a clipboard value, link,
// access token or code belonging to any other login attempt to the server.
export function claudeCode(value, expected) {
  if (typeof value !== 'string' || value.length > 4200 || !/^[a-zA-Z0-9_-]{43}$/.test(expected || '')) return null;
  const match = /^(?!sk-|eyJ)[a-zA-Z0-9._~-]{8,4096}#([a-zA-Z0-9_-]{43})$/.exec(value.trim());
  return match && match[1] === expected ? match[0] : null;
}

// A launch link may target only this console and its single-use native ticket.
export function islandsLink(raw,origin) {
  if (typeof raw !== 'string' || raw.length > 2048 || /[\s\\]/.test(raw)) throw new Error('Islands 연결을 확인할 수 없습니다.');
  const url = new URL(raw);
  const target = new URL(origin);
  if (target.protocol !== 'https:' || target.origin !== origin || url.protocol !== 'llmux-islands:' ||
      url.hostname !== 'web-login' || url.port || url.username || url.password || url.pathname || url.hash ||
      [...url.searchParams.keys()].length !== 2 || url.searchParams.getAll('origin').length !== 1 ||
      url.searchParams.getAll('ticket').length !== 1 || url.searchParams.get('origin') !== origin ||
      !/^[a-zA-Z0-9_-]{43}$/.test(url.searchParams.get('ticket') || '')) {
    throw new Error('Islands 연결을 확인할 수 없습니다.');
  }
  return url.href;
}

export function loginLink(provider, raw) {
  const host = {claude:'claude.ai',codex:'auth.openai.com',gemini:'accounts.google.com',openrouter:'openrouter.ai'};
  const url = new URL(raw);
  const valid = provider === 'grok' ? /(^|\.)(x\.ai|grok\.com)$/.test(url.hostname) : url.hostname === host[provider];
  if (!valid || url.protocol !== 'https:' || url.username || url.password || url.port || url.hash || /[\s\\]/.test(raw)) {
    throw new Error('인증 주소를 확인할 수 없습니다.');
  }
  return url.href;
}

export function refreshFailures(reply) {
  if (!Array.isArray(reply?.results) || reply.results.some(r => !r?.account || typeof r.ok !== 'boolean') ||
      reply.ok !== reply.results.every(r => r.ok)) throw new Error('사용량 갱신 결과를 확인할 수 없습니다.');
  return reply.results.filter(r => !r.ok).map(r => r.account);
}

export function usableCredits(data) {
  if (!data.redeemable || !(data.available_count > 0)) return [];
  return data.credits.filter(c => c.status === 'available' &&
    ['codex_rate_limits','claude_rate_limits'].includes(c.reset_type));
}

export const outcomes = {
  reset:'한도를 리셋했습니다.', already_redeemed:'이미 처리된 요청입니다.',
  nothing_to_reset:'리셋할 한도가 없습니다.', no_credit:'사용할 크레딧이 없습니다.',
  cooldown:'아직 다음 리셋을 할 수 없습니다.'
};

// Typed refusals before the provider call (usage_controls.rs), plus the
// control route's stale-roster check. Unknown failures keep the original ID.
const preSpendRefusal = new Map([
  ['invalid_request',400], ['unknown_account',404], ['unsupported',422],
  ['busy',409], ['account_changed',409], ['no_credit_available',409], ['stale',409],
  ['persistence_error',500]
]);

// Only the daemon persists pending receipts. Retain the attempted ID in memory
// across editor closes as well, including when no reply at all made it back.
export function resetCredits() {
  const byAccount = new Map();
  function pending(data) {
    const old = byAccount.get(data.account);
    if (data.pending_request_id) {
      const request = data.pending_request_id;
      const credit = data.pending_credit_id ?? (old?.redeem_request_id === request ? old.credit_id : null);
      byAccount.set(data.account, {redeem_request_id:request,...(credit ? {credit_id:credit} : {})});
    }
    return byAccount.get(data.account);
  }
  async function consume(data, credit, send) {
    const account = data.account;
    let attempt = pending(data);
    const fresh = !attempt;
    if (fresh) {
      const choices = usableCredits(data);
      if (!choices.length || (credit && !choices.some(c => c.id === credit))) throw new Error('사용 가능한 크레딧이 없습니다.');
      const id = crypto.randomUUID?.() || Array.from(crypto.getRandomValues(new Uint8Array(16)),
        n => n.toString(16).padStart(2,'0')).join('');
      attempt = {redeem_request_id:id, ...(credit ? {credit_id:credit} : {})};
      byAccount.set(account,attempt);
    }
    let result;
    try {
      result = await send({account,confirm:true,...attempt});
    } catch (err) {
      const body = err.body || {};
      if (body.code === 'pending_redemption') pending({...body,account});
      else if (body.code === 'uncertain' && body.request_id) byAccount.set(account,{...attempt,redeem_request_id:body.request_id});
      else if (fresh && byAccount.get(account) === attempt && !body.pending_request_id &&
          Number.isInteger(err.status) && preSpendRefusal.get(body.code) === err.status) {
        // A refused retry cannot settle an earlier, possibly spent request.
        byAccount.delete(account);
      }
      throw err;
    }
    if (!Object.hasOwn(outcomes,result?.outcome) || result.request_id !== attempt.redeem_request_id ||
        !Number.isSafeInteger(result.windows_reset)) throw new Error('리셋 결과가 미확정입니다. 같은 요청으로 다시 확인하세요.');
    if (result.usage_control?.pending_request_id) pending({...result.usage_control,account});
    else byAccount.delete(account);
    return result;
  }
  return {pending,consume};
}

function utilization(q, now) {
  if (!Number.isFinite(q?.utilization)) return null;
  return q.resets_at != null && q.resets_at <= now ? 0 : q.utilization;
}

export function quotaValue(q, format, now = currentTime()) {
  const used = utilization(q,now);
  if (used == null) return null;
  return Math.round(100 * Math.max(0, Math.min(1, format === 'used' ? used : 1-used)));
}

export function resetTime(at, format, now = currentTime()) {
  if (!Number.isFinite(at)) return '—';
  if (format === 'utc') return new Date(at*1000).toISOString().slice(5,16).replace('T',' ') + ' UTC';
  if (at <= now) return '리셋 시각 지남';
  const seconds = at - now;
  const days = Math.floor(seconds/86400);
  const hours = Math.floor(seconds%86400/3600);
  const minutes = Math.floor(seconds%3600/60);
  if (days) return `${days}일 ${hours}시간 후`;
  if (hours) return `${hours}시간 ${minutes}분 후`;
  return minutes ? `${minutes}분 후` : '1분 이내';
}

export function localTime(seconds) {
  return seconds ? new Date(seconds*1000).toLocaleString('ko-KR',{month:'short',day:'numeric',hour:'2-digit',minute:'2-digit',hourCycle:'h23'}) : '—';
}

export function gauge(q, format, label) {
  const value = quotaValue(q,format);
  if (value == null) return '<span class="su-muted">—</span>';
  const thresholds = format === 'used' ? 'low="65" high="90" optimum="0"' : 'low="11" high="36" optimum="100"';
  return `<span class="su-gauge"><ui-meter lang="ko" bare value="${value}" max="100" ${thresholds} label="${label}"></ui-meter>${value}%</span>`;
}

const exhausted = (a,doc) => {
  const used = utilization(a.seven_day,currentTime());
  // The scheduler compares with a strict >. Preserve the 0% override.
  const ceiling = a.effective_seven_day_max ?? a.limits?.seven_day_max ?? doc.select_params?.seven_day_max ?? 1;
  return used !== null && used > ceiling;
};
export function accountStatus(a,doc) {
  if (a.paused) return ['mute','일시정지'];
  if (a.healthy === false || a.status === 'auth_failed') return ['bad','인증 확인'];
  if (a.pool_until && a.pool_until <= currentTime()) return ['warn','배정 만료'];
  if (a.cooldown_until > currentTime()) return ['warn','대기 중'];
  if (exhausted(a,doc)) return ['warn','한도 도달'];
  if (a.selection_blocked ?? !!a.blocked) return ['warn','선택 제외'];
  if (a.status === 'active' || Object.values(doc.current_by_lane || {}).includes(a.name)) return ['good','사용 중'];
  return ['ready','사용 가능'];
}

export function accountList(doc, {admin,query,provider,sort,fold}) {
  const q = query?.trim().toLowerCase();
  const types = Object.keys(providers);
  return doc.accounts.filter(a => (admin || subscription(a.type)) && (!provider || a.type === provider) &&
    (!fold || !exhausted(a,doc)) && (!q || [a.name,providers[a.type],poolName(doc,a.pool)].join(' ').toLowerCase().includes(q)))
    .sort((a,b) => types.indexOf(a.type) - types.indexOf(b.type) ||
      (sort === 'order' && (compare(a.pool || 'shared',b.pool || 'shared') || (a.order ?? Infinity) - (b.order ?? Infinity))) ||
      compare(a.name,b.name));
}

// A legacy daemon stores the random safety suffix. Shorten list text only.
// Verification, details and every later operation use the complete daemon ID.
export function rosterName(a) {
  if (a.type === 'apikey') return a.name.replace(/~[A-Za-z0-9_-]{22}$/,'');
  const match = /^(claude|codex|grok|gemini):[^\s:@~]+@[^\s:@~]+\.[^\s:@~]+~[A-Za-z0-9_-]{22}$/.exec(a.name);
  return match && subscription(a.type) && match[1] === providerID(a.type) ? a.name.slice(0,-23) : a.name;
}

// A resolved end is a fixed instant even if it originally came from a
// weekly reset. Never turn an unreadable existing assignment into "forever".
export function loanDuration(a) {
  if (a.pool_until != null) return 'date';
  if (!a.pool || a.pool === 'shared' || a.pool_pending_reset === false) return 'always';
  return a.pool_pending_reset === true ? 'reset' : '';
}
export function loanEnd(a) {
  const mode = loanDuration(a);
  if (mode === 'date') return localTime(a.pool_until)+'까지';
  if (mode === 'reset') return '리셋 시각 확인 중';
  return mode === '' ? '배정 기간 미확인' : '';
}

export function accountLabel(a,admin,X,inList = false) {
  const prefix = providerID(a.type) + ':';
  const shown = inList ? rosterName(a) : a.name;
  const name = inList && shown.startsWith(prefix) && shown.length > prefix.length
    ? `<span class="su-prefix">${X.esc(prefix)}</span>${X.esc(shown.slice(prefix.length))}` : X.esc(shown);
  const identifier = shown === a.name ? '' : `<span class="su-sr-only">${X.esc(a.name.slice(-23))}</span>`;
  const [plan,kind,detail] = admin ? X.accountPlan(a) : [];
  const type = kind === 'personal' ? '개인' : kind === 'team' ? '팀' : '';
  const parts = [providers[a.type], plan && !['-','?'].includes(plan) && plan,type].filter(Boolean);
  return `<span class="su-person"><span class="su-logo">${X.mark(providerID(a.type))}</span>
    <span class="su-copy"><strong title="${X.esc(a.name)}">${name}${identifier}</strong>
    <span class="su-meta" title="${X.esc(detail)}">${X.esc(parts.join(' · '))}</span></span></span>`;
}

export function accountsHTML(doc, options, X, chevron = '') {
  const { admin,quota,reset,compact } = options;
  const label = '7일 ' + (quota === 'used' ? '사용량' : '잔량');
  const list = accountList(doc,options);
  if (!list.length) {
    return doc.accounts.length
      ? '<div class="su-empty">조건에 맞는 구독이 없습니다.<button type="button" class="ui-btn" data-su="clear">필터 초기화</button></div>'
      : '<div class="su-empty">연결된 구독이 없습니다.<button type="button" class="ui-btn" data-su="add">첫 구독 추가</button></div>';
  }
  const rows = list.map(a => {
    const [tone,state] = accountStatus(a,doc);
    const quotaAt = a.seven_day?.resets_at;
    const fable = doc.show_fable_weekly && a.fable_weekly;
    const unknown = quotaValue(a.seven_day,quota) == null;
    const noTime = !Number.isFinite(quotaAt);
    const blank = subscription(a.type) ? '주간 사용량 미수집' : '주간 사용량 미제공';
    const reading = unknown ? `<span class="su-muted">${blank}</span>` : gauge(a.seven_day,quota,label);
    return `<button type="button" class="su-line su-account" data-su="account" data-target="${X.esc(a.name)}">
      ${accountLabel(a,admin,X,true)}
      <span class="su-state" data-tone="${tone}">${state}</span>
      <span class="su-quota${unknown && noTime ? ' su-unread' : ''}">${reading}${fable && !compact && quotaValue(fable,quota) != null ? `<span class="su-meta">Fable ${quotaValue(fable,quota)}%</span>` : ''}</span>
      ${unknown && noTime ? '' : `<span class="su-reset" title="${noTime ? '' : localTime(quotaAt)}">${noTime ? '리셋 미정' : resetTime(quotaAt,reset)}</span>`}
      <span class="su-copy su-pool"><span>${X.esc(poolName(doc,a.pool))}</span>
        ${loanEnd(a) ? `<span class="su-meta">${loanEnd(a)}</span>` : ''}</span>
      <span class="su-chevron">${chevron}</span>
    </button>`;
  }).join('');
  return `<div class="su-list${compact ? ' is-compact' : ''}">
    <div class="su-line su-head su-account" aria-hidden="true"><span>구독 계정 · ${list.length}</span><span>상태</span><span>${label}</span><span>리셋</span><span>배정 대상</span></div>
    ${rows}</div>`;
}

// Verify the action's receipt and the fresh roster. A manual selection can move
// again during readback, so its receipt pins the target and the roster is live.
export function verified(action, body, reply, doc) {
  if (reply?.ok !== true) return false;
  const {account, name, pool, mode, pools, id, until} = body;
  const row = doc.accounts.find(a => a.name === (account ?? name));
  const target = doc.pools.find(p => p.name === (pool ?? name));
  const entry = reply.entry;
  const same = (a,b) => JSON.stringify(a) === JSON.stringify(b);
  switch (action) {
    case 'remove-account': return reply.name === name && reply.removed === true && !row;
    case 'add-account': return reply.added === true && reply.type === 'apikey' && typeof reply.name === 'string' &&
      (reply.name === name || rosterName(reply) === name) &&
      doc.accounts.some(a => a.type === 'apikey' && a.name === reply.name);
    case 'pause-account': return reply.account === account && reply.paused === body.paused && row?.paused === body.paused;
    case 'switch': return !!row && reply.current === account;
    case 'account-limits': return !!row && reply.account === account &&
      ['seven_day_max','fable_weekly_max'].every(k => (row.limits?.[k] ?? null) === body[k]);
    case 'pools/assign': return !!row && entry?.account === account && entry.pool === pool && (row.pool || 'shared') === pool &&
      (until === 'reset' ? entry.until_source === 'reset' : (entry.until ?? null) === (until ?? null)) &&
      (until === 'reset' && entry.until == null
        ? row.pool_until != null || row.pool_pending_reset !== false
        : (entry.until ?? null) === (row.pool_until ?? null) && !row.pool_pending_reset);
    case 'keys/pools': return entry?.id === id && same(entry.pools,pools) && same(doc.keys.find(k => k.id === id)?.pools,pools);
    case 'pools/default': return same(entry?.default_pools,pools) && same(doc.default_pools,pools);
    case 'pools/mode': return entry?.pool === pool && entry.mode === mode && (target?.mode ?? null) === mode;
    case 'pools': return entry?.name === name && entry.created === true && !!target && (target.mode ?? null) === mode;
    case 'pools/remove': return entry?.name === name && entry.removed === true && !target;
    default: return false;
  }
}
