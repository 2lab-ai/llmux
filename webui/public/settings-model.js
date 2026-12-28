// Browser-side ConfigAction projection. Keep runtime, restart values and unsaved input separate.
export const sections = {
  scheduler: '스케줄러', providers: 'Codex와 Grok', routing: '모델 라우팅',
  display: '화면 표시', capture: '원문 기록', proxy: '프록시 연결'
};
export const resetKey = 'llmux-reset-format';
const quotaKey = 'llmux-quota-display';
export const timingLabel = { Live: '즉시 적용', Restart: '재시작 후', Session: '이 탭만' };
const options = labels => Object.entries(labels).map(([value, label]) => ({ value, label }));
const segment = labels => ({ type: 'segment', options: options(labels) });
const number = (min, max, unit = '', decimal = false) => ({ type: 'number', min, max, unit, decimal });
const percent = number(0, 100, '%', true);
const next = { timing: 'Restart' };
const url = { ...next, type: 'url' };
const effort = values => [{ value: '', label: '클라이언트 설정 따르기' }, ...values.map(value => ({ value, label: value }))];
const inputValue = (row, value) => row.unit === '%' ? Number((value * 100).toPrecision(14)) : value;
const same = (row, a, b) => a === b || (row.id === 'GradientSpeed' && Math.fround(a) === Math.fround(b));

export function display(row, value) {
  if (value == null) return '확인 불가';
  if (typeof value === 'boolean') return value ? '켬' : '끔';
  if (row.options) return row.options.find(o => o.value === value)?.label ?? value;
  return String(inputValue(row, value)) + (row.unit || '');
}

export function rows(doc, reset = 'countdown') {
  const { select_params: p = {}, config_facts: f = {}, codex: c = {}, grok: g = {}, codex_models: models = [] } = doc;
  const codex = { action: 'codex', locked: c.available !== true && 'Codex 계정을 먼저 연결하세요.' };
  const grok = { action: 'grok', locked: g.available !== true && 'Grok 계정을 먼저 연결하세요.' };
  const fields = [];
  function add(section, id, name, label, description, active, control = {}) {
    const row = { section, id, name, label, description, active, action: 'settings', timing: 'Live', type: 'switch', ...control };
    if (row.timing === 'Restart') row.saved = doc.saved_settings?.[name];
    row.pending = row.saved != null && !same(row, row.saved, active);
    row.input = inputValue(row, row.saved ?? active);
    if (!row.locked && active == null) row.locked = '현재 값을 읽을 수 없습니다.';
    fields.push(row);
  }

  add('scheduler', 'SchedMode', 'mode', '계정 선택 방식',
    '기본은 남은 한도와 초기화 시각을 고려합니다. 순차는 현재 계정을 쓸 수 없을 때 다음 계정으로 넘어갑니다.',
    p.mode, { ...segment({ default:'기본', 'round-robin':'순차' }), action:'scheduler-mode' });
  add('scheduler', 'Ceiling7d', 'seven_day_max', '주간 사용 한도',
    '계정별 한도가 없을 때 적용할 7일 사용률 상한입니다.', p.seven_day_max, percent);
  add('scheduler', 'CeilingFbl', 'fable_weekly_max', 'Fable 주간 한도',
    'Fable 요청에 별도로 적용할 주간 사용률 상한입니다.', p.fable_weekly_max, percent);
  add('scheduler', 'UsageMaxAge', 'usage_max_age_secs', '사용량 정보 유효 시간',
    '이 시간이 지나면 오래된 사용량 정보로 판단합니다.', p.usage_max_age_secs, number(5, 3600, '초'));

  add('providers', 'CodexModel', 'default_model', 'Codex 기본 모델',
    '요청 모델을 식별할 수 없을 때 사용합니다.', c.model, { ...codex, type:'select',
      options: models.map(value => ({ value, label:value })),
      locked: codex.locked || (!models.length && '선택할 모델을 읽을 수 없습니다.') });
  add('providers', 'CodexEffort', 'reasoning_effort', 'Codex 추론 강도',
    '직접 선택하면 요청에 지정된 추론 강도보다 우선합니다.', c.effort ?? '',
    { ...codex, type:'select', options:effort(['none','minimal','low','medium','high','xhigh','max','ultra','persistent']) });
  add('providers', 'CodexFast', 'fast', 'Codex 빠른 응답',
    '우선 처리 등급으로 요청합니다.', c.fast, codex);
  add('providers', 'CodexUpstream', 'codex_upstream', 'Codex 서버 주소',
    'Codex 요청과 인증 정보를 전달할 주소입니다.', f.codex_upstream, url);
  add('providers', 'GrokEffort', 'reasoning_effort', 'Grok 추론 강도',
    '모델에서 지원하는 범위 안에서 적용합니다.', g.effort ?? '',
    { ...grok, type:'select', options:effort(['none','low','medium','high','xhigh']) });

  add('routing', 'RoutingEnabled', 'routing_enabled', '모델별 라우팅',
    '요청 모델에 맞는 공급자 그룹 안에서 계정을 선택합니다.', f.routing_enabled);
  add('routing', 'RoutingDefaultGroup', 'routing_default_group', '기본 공급자',
    '모델이 지정되지 않았거나 규칙에 맞지 않을 때 사용합니다.', f.routing_default_group,
    { ...next, type:'select', options:options({ claude:'Claude', codex:'Codex', grok:'Grok', openrouter:'OpenRouter', gemini:'Gemini' }) });
  add('routing', 'RoutingOnEmptyGroup', 'routing_on_empty_group', '빈 그룹 처리',
    '선택한 그룹에 계정이 없을 때의 동작입니다.', f.routing_on_empty_group,
    { ...next, ...segment({ error:'오류 반환', fallback:'다른 그룹' }) });

  add('display', 'QuotaFill', 'quota_display', '한도 막대 기준',
    '구독 화면과 터미널에서 막대를 채우는 기준입니다.', doc.quota_display,
    segment({ remaining:'남은 양', used:'사용량' }));
  add('display', 'ResetDisplay', 'reset_format', '한도 초기화 시각',
    '구독 화면에서 남은 시간이나 UTC 시각을 표시합니다.', reset === 'utc' ? 'utc' : 'countdown',
    { ...segment({ countdown:'남은 시간', utc:'UTC 시각' }), action:null, timing:'Session' });
  add('display', 'EmailMask', 'email_anonymous', '이메일 가리기',
    '터미널과 Islands의 화면 표시만 바뀝니다. 저장된 주소는 유지됩니다.', doc.email_anonymous);
  add('display', 'TuiEffects', 'tui_effects', '터미널 효과',
    '터미널 대시보드의 시각 효과를 사용합니다.', doc.tui_effects);
  add('display', 'TuiTheme', 'tui_theme', '터미널 색상 테마',
    '새 테마는 어두운 보라색 바탕을 쓰고, 기존은 터미널 색상을 그대로 씁니다.', doc.tui_theme,
    segment({ new:'새 테마', classic:'기존' }));
  add('display', 'FableWeekly', 'show_fable_weekly', 'Fable 주간 막대',
    '터미널에서 Fable 주간 한도를 따로 표시합니다.', doc.show_fable_weekly);
  add('display', 'GradientSpeed', 'tui_gradient_speed', '그라데이션 속도',
    '터미널 모델 이름의 색상 변화 속도입니다.', f.gradient_speed, { ...next, ...number(0.01, 10, '배', true) });

  add('capture', 'RawIoEnabled', 'raw_io_enabled', '요청·응답 원문 기록',
    '민감한 내용이 포함될 수 있는 본문을 디스크에 저장합니다.', f.raw_io_enabled);
  add('capture', 'RawIoMaxBody', 'raw_io_max_body_bytes', '본문 기록 한도',
    '본문 하나를 기록할 수 있는 최대 크기입니다.', f.raw_io_max_body_bytes, { ...next, ...number(1024, 1073741824, '바이트') });

  add('proxy', 'Upstream', 'upstream', 'Anthropic 서버 주소',
    'Claude 요청과 인증 정보를 전달할 주소입니다.', doc.upstream, url);
  add('proxy', 'ProxyPort', 'proxy_port', '프록시 포트',
    '클라이언트와 웹 콘솔이 데몬에 연결하는 포트입니다.', doc.port, { ...next, ...number(1, 65535) });
  add('proxy', 'ProxyMaxBody', 'proxy_max_request_bytes', '요청 크기 한도',
    '프록시에서 허용하는 요청 하나의 최대 크기입니다.', f.proxy_max_request_bytes, { ...next, ...number(65536, 1073741824, '바이트') });
  return fields;
}

function consequence(row, value) {
  // select::gate uses > while an observed, unexpired Fable window uses >=.
  if (row.id === 'Ceiling7d' && value === 0) return '사용률이 0%를 초과하면 선택이 제한됩니다. 요청을 완전히 막으려면 구독을 일시정지하세요.';
  if (row.id === 'CeilingFbl' && value === 0) return '유효한 Fable 사용 기록이 있으면 사용률이 0%여도 Fable 요청에 선택되지 않습니다. 기록이 없거나 만료된 계정은 선택될 수 있습니다.';
  if (row.type === 'url') return '재시작하면 인증 정보와 요청이 새 주소로 전송됩니다. 신뢰하는 서버인지 확인하세요.';
  switch (row.id) {
    case 'SchedMode': return '새 요청부터 계정 선택 방식이 바뀝니다. 풀에 따로 지정한 방식이 우선합니다.';
    case 'RawIoEnabled': return value ? '앞으로 요청과 응답 본문이 디스크에 기록됩니다. 원문 조회는 재시작이 필요할 수 있습니다.'
      : '새 요청의 본문 기록을 중지합니다. 기존 기록은 유지됩니다.';
    case 'RoutingEnabled': return '저장하는 즉시 새 요청이 전달되는 공급자가 달라질 수 있습니다.';
    case 'RoutingOnEmptyGroup': if (value === 'fallback') return '다른 공급자에게 요청이 전달될 수 있습니다.'; break;
    case 'ProxyPort': return '재시작할 때 웹 콘솔의 LLMUX_URL과 클라이언트 연결 주소도 새 포트에 맞추세요.';
  }
}

const privateDestination = /[?#]|^[^/]*\/\/[^/]*@|\b(?:sk-(?:ant-|or-|[a-z0-9]{16})|eyJ[a-z0-9_-]+\.)/i;
function validUrl(value) {
  if (value.length > 512 || !/^https?:\/\/[^/]/i.test(value) || /[\s\\]/.test(value)) return false;
  try {
    const u = new URL(value);
    return !!u.hostname && !u.username && !u.password;
  } catch { return false; }
}

export function edit(row, raw) {
  if (row.locked) return null;
  let value = typeof raw === 'string' ? raw.trim() : raw;
  if (value === row.input) return null;
  let error;
  if (row.type === 'number') {
    const n = Number(value);
    if (!/^(?:\d+\.?\d*|\.\d+)$/.test(String(value)) || !Number.isFinite(n) ||
        n < row.min || n > row.max || (!row.decimal && !Number.isInteger(n))) {
      error = row.min.toLocaleString('ko-KR') + '~' + row.max.toLocaleString('ko-KR') +
        (row.unit || '') + ' 범위의 ' + (row.decimal ? '수를' : '정수를') + ' 입력하세요.';
    }
    if (!error && n === row.input) return null;
    value = row.unit === '%' ? n / 100 : n;
  } else if (row.type === 'url') {
    if (privateDestination.test(value)) raw = value = '';
    if (!validUrl(value)) error = '인증 정보, 쿼리, #을 제외한 HTTP 또는 HTTPS 주소를 입력하세요.';
  } else if (row.type === 'switch' ? typeof value !== 'boolean' : !row.options.some(o => o.value === value)) {
    error = '목록에서 선택하세요.';
  }
  return { row, raw, value, error, warning: error ? undefined : consequence(row, value) };
}

function acknowledged(action, batch, reply) {
  if (reply?.ok !== true) return false;
  if (action === 'settings') {
    const matches = (received, timing) => {
      const fields = batch.filter(c => c.row.timing === timing);
      return Array.isArray(received) && received.length === fields.length && fields.every(c => received.includes(c.row.name));
    };
    return matches(reply.applied, 'Live') && matches(reply.restart_required, 'Restart') &&
      batch.every(c => c.row.id !== 'EmailMask' || reply.email_anonymous === c.value);
  }
  if (action === 'grok' && !reply.persisted) return false;
  return batch.every(({ row, value }) => reply[row.name] === (value === '' ? null : value));
}

// Different daemon operations are not one transaction. Stop on the first failure.
// Acknowledged but unreadable writes need verification, not an automatic retry.
export async function saveSettings(ctx, changes, storage, current = () => true) {
  const batches = new Map();
  const result = { saved: [], failed: [], unknown: [] };
  for (const change of changes) {
    if (change.error) throw new Error('입력값을 확인하세요.');
    const action = change.row.action;
    if (!batches.has(action)) batches.set(action, []);
    batches.get(action).push(change);
  }
  for (const [action, batch] of batches) {
    if (!current()) break;
    if (!action) {
      try {
        storage.setItem(resetKey, batch[0].value);
        result.saved.push('ResetDisplay');
      } catch {
        result.error = '이 탭에 표시 방식을 저장할 수 없습니다. 브라우저의 저장소 설정을 확인하세요.';
        break;
      }
      continue;
    }
    const body = Object.fromEntries(batch.map(c => [c.row.name, c.value]));
    try {
      const reply = await ctx.post('/api/control/' + action, body);
      if (!current()) break;
      if (!acknowledged(action, batch, reply)) {
        result.error = '데몬이 변경 결과를 확인해 주지 않았습니다. 현재 값을 다시 확인하세요.';
        break;
      }
      let readback;
      try {
        const doc = await ctx.get('/api/control');
        if (!current()) break;
        readback = rows(doc);
        result.doc = doc;
      } catch { /* The write was acknowledged. Report the unavailable read separately. */ }
      for (const { row, value } of batch) {
        const fresh = readback?.find(f => f.id === row.id);
        const actual = row.timing === 'Restart' ? fresh?.saved : fresh?.active;
        if (actual == null || fresh?.locked) {
          result.unknown.push(row.id);
        } else if (same(row, actual, value)) {
          result.saved.push(row.id);
          if (row.id === 'QuotaFill') {
            try { storage?.removeItem(quotaKey); } catch { /* storage disabled */ }
          }
        } else {
          result.error = '데몬에서 다시 읽은 값이 다릅니다. 변경 내용을 다시 검토하세요.';
        }
      }
      if (!readback || result.error) break;
    } catch (e) {
      result.error = e.body?.error || '변경 결과를 확인할 수 없습니다. 연결을 확인하고 다시 불러오세요.';
      break;
    }
  }
  result.failed = changes.map(c => c.row.id).filter(id => !result.saved.includes(id) && !result.unknown.includes(id));
  return result;
}

export const roles = [
  { value:'member', label:'일반 멤버', detail:'팀 전체의 작업 목록과 진행 상태를 볼 수 있습니다.' },
  { value:'account_manager', label:'계정 관리자', detail:'멤버 권한에 더해 구독을 연결·중지·삭제하고 사용자별 풀을 배정할 수 있습니다.' }
];

export function mailbox(value) {
  if (typeof value !== 'string') return '';
  const email = value.trim().toLowerCase();
  if (email.length > 254 || !/^[a-z0-9_+%.-]{1,64}@[a-z0-9.-]+$/.test(email)) return '';
  const [local, domain] = email.split('@');
  if (local.startsWith('.') || local.endsWith('.') || local.includes('..') || !domain.includes('.')) return '';
  return domain.split('.').every(s => /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/.test(s)) ? email : '';
}

// whoami identifies the current administrator but does not disclose the list of pinned subjects.
export function signedInAdmin(who) {
  const email = mailbox(who?.user?.email);
  if (!email || !who.logout || !who.isAdmin || who.role !== 'admin') return null;
  const name = who.user.name?.trim();
  return { email, name:name && name.toLowerCase() !== email ? name : '' };
}

export function grantChange(roster, value, role, owner) {
  const email = mailbox(value);
  if (!email) return { error:'이메일 주소를 확인하세요.' };
  if (email === mailbox(owner)) return { error:'자신의 관리자 권한은 변경할 수 없습니다.' };
  if (role !== null && !roles.some(r => r.value === role)) return { error:'부여할 역할을 선택하세요.' };
  const previous = roster.grants.find(g => g.email === email)?.role ?? null;
  if (previous === role) return { error:role ? '이미 같은 역할이 있습니다.' : '회수할 권한이 없습니다.' };
  return { previous, body: { email, role, revision:roster.revision } };
}

export async function saveGrant(ctx, body) {
  try {
    const roster = await ctx.post('/api/access', body);
    const target = Array.isArray(roster?.grants) && roster.grants.filter(g => g.email === body.email);
    if (roster?.revision !== body.revision + 1 || !target ||
        (body.role == null ? target.length !== 0 : target.length !== 1 || target[0].role !== body.role)) {
      throw new Error('권한 변경 결과를 확인할 수 없습니다.');
    }
    return { roster };
  } catch (e) {
    if (e.status !== 409 && e.body?.code !== 'stale') throw e;
    return { conflict:true, roster:await ctx.get('/api/access') };
  }
}
