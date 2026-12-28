// Deny by default. The web console accepts only the editable controls in
// src/tui/ui.rs::config_rows and the account / pool operations in PRD 30.
const messages = {
  invalid_request: '입력한 값을 확인하세요.',
  forbidden: '이 작업을 수행할 권한이 없습니다.',
  not_found: '지원하지 않는 작업입니다.',
  method: '허용되지 않은 요청 방식입니다.',
  unavailable: '데몬에 연결할 수 없습니다.',
  invalid_response: '데몬에서 변경 결과를 확인할 수 없습니다. 새로고침 후 상태를 확인하세요.',
  stale: '대상이 변경되었습니다. 새로고침 후 다시 선택하세요.',
  duplicate: '이미 사용 중인 이름입니다.',
  login_pending: '이 브라우저에서 진행 중인 로그인이 있습니다.',
  device_unavailable: 'ChatGPT에서 기기 인증을 시작하지 못했습니다. 보안 설정에서 기기 인증을 허용했는지 확인하세요.',
  login_unavailable: '원격 로그인 도우미 설정을 확인하세요.',
  gemini_missing: 'Gemini OAuth 클라이언트를 먼저 설정하세요.',
  bad_callback: '현재 로그인에 맞는 승인 코드가 아닙니다. 다시 시작하세요.',
  login_failed: '공급자 인증에 실패했습니다. 다시 시작하세요.',
  registration_uncertain: '등록 결과를 확인하지 못했습니다. 다시 로그인하기 전에 구독 목록을 확인하세요.',
  login_expired: '로그인 요청이 만료되었습니다. 다시 시작하세요.',
  refused: '데몬이 요청을 거부했습니다.',
  unknown_account: '계정을 찾을 수 없습니다.',
  provider_key_unconfirmed: 'OpenRouter에 키가 생성됐을 수 있습니다. 재시도 전에 사용하지 않는 키를 확인해 폐기하세요.',
  provider_changed: '인증 중 공급자 설정이 변경되었습니다. 서버에 설정을 적용한 후 다시 로그인하세요.',
  upgrade_required: '데몬을 업데이트한 뒤 구독과 풀을 변경할 수 있습니다.',
  unsupported: '이 구독에서 지원하지 않는 작업입니다.',
  busy: '진행 중인 작업이 있습니다.',
  account_changed: '계정의 인증 정보가 변경되었습니다.',
  pending_redemption: '이전에 요청한 리셋 결과가 아직 확정되지 않았습니다.',
  no_credit_available: '사용할 수 있는 리셋 크레딧이 없습니다.',
  switch_refused: '현재 이 계정으로 전환할 수 없습니다.',
  upstream_error: '공급자 응답을 확인할 수 없습니다.',
  uncertain: '리셋 결과가 불확실합니다. 같은 요청 ID로만 다시 시도하세요.',
  persistence_error: '변경 사항을 저장할 수 없습니다.'
};

export function fail(status, code, extra) {
  const error = messages[code];
  throw Object.assign(new Error(error), { status, publicBody: { error, code, ...extra } });
}
export function check(valid) { if (!valid) fail(400, 'invalid_request'); }
export function verify(valid) { if (!valid) fail(502, 'invalid_response'); }
export function fresh(valid) { if (!valid) fail(409, 'stale'); }

export const record = v => !!v && typeof v === 'object' && !Array.isArray(v);
export const label = v => typeof v === 'string' && v.length > 0 && v.length <= 512 &&
  v === v.trim() && !/[\x00-\x1f\x7f]/.test(v);
export const publicLabel = v => label(v) &&
  !/\b(?:bearer\s+|sk-(?:ant-|or-|[a-z0-9]{16})|eyJ[A-Za-z0-9_-]+\.)/i.test(v);
export const containsKey = (value, key) => typeof value === 'string' &&
  (value === key || (key.length >= 8 && value.includes(key)));
// Reserve 23 UTF-16 code units for the older daemon's random wire suffix.
export const legacyLabel = name => name.replace(/~[A-Za-z0-9_-]{22}$/,'');
const apiLabel = name => publicLabel(name) && name.length <= 489 && legacyLabel(name) === name;
export const identifier = v => label(v) && /^[A-Za-z0-9_.:-]+$/.test(v);
export const validRevision = v => typeof v === 'string' && /^[A-Za-z0-9_-]{43}$/.test(v);
const bool = v => typeof v === 'boolean';
const oneOf = (...values) => v => values.includes(v);
const integer = (min, max) => v => Number.isSafeInteger(v) && v >= min && v <= max;
const fraction = v => Number.isFinite(v) && v >= 0 && v <= 1;
const nullable = valid => v => v === null || valid(v);
export const mode = oneOf('round-robin', 'default');
export const isSubscription = oneOf('oauth', 'codex', 'grok', 'gemini');
export const namedPool = v => label(v) && v.length <= 32 && v !== 'shared' && v !== 'global' &&
  /^[a-z0-9]+(?:-[a-z0-9]+)*$/.test(v);
export const poolOrder = v => Array.isArray(v) && v.every(namedPool) && new Set(v).size === v.length;
const pool = v => namedPool(v) || (label(v) && v.startsWith('key:') && identifier(v.slice(4)));
const target = v => v === 'shared' || pool(v);

export function upstream(v) {
  if (!publicLabel(v) || !/^https?:\/\/[^/]/i.test(v) || /[\s\\?#]/.test(v)) return false;
  try {
    const u = new URL(v);
    return !!u.hostname && !u.username && !u.password;
  } catch { return false; }
}

// Path in the persisted config, validator and whether the change awaits a
// restart. One allowlist serves /settings, its receipt and saved_settings.
export const settings = {
  email_anonymous: ['email_anonymous', bool],
  tui_effects: ['tui_effects', bool],
  tui_theme: ['tui_theme', oneOf('classic', 'new')],
  show_fable_weekly: ['show_fable_weekly', bool],
  quota_display: ['quota_display', oneOf('remaining', 'used')],
  routing_enabled: ['routing.enabled', bool],
  raw_io_enabled: ['raw_io.enabled', bool],
  seven_day_max: ['scheduler.seven_day_max', fraction],
  fable_weekly_max: ['scheduler.fable_weekly_max', fraction],
  usage_max_age_secs: ['scheduler.usage_max_age_secs', integer(5, 3600)],
  raw_io_max_body_bytes: ['raw_io.max_body_bytes', integer(1024, 1073741824), true],
  routing_default_group: ['routing.default_group', oneOf('claude','codex','grok','openrouter','gemini'), true],
  routing_on_empty_group: ['routing.on_empty_group', oneOf('error','fallback'), true],
  tui_gradient_speed: ['tui_gradient.speed', v => Number.isFinite(v) && v >= 0.01 && v <= 10, true],
  upstream: ['upstream', upstream, true],
  codex_upstream: ['codex.upstream', upstream, true],
  proxy_port: ['proxy.port', integer(1, 65535), true],
  proxy_max_request_bytes: ['proxy.max_request_bytes', integer(65536, 1073741824), true]
};

const confirmed = v => v === true;
const effort = (...more) => oneOf('', 'unset', 'low', 'medium', 'high', 'xhigh', ...more);
const duration = v => {
  const now = Math.floor(Date.now() / 1000);
  return v === 'reset' || integer(now + 1, now + 30 * 86400)(v);
};

// Required fields are listed by default. Optional fields are explicit.
// Routes are constants, never a browser-supplied suffix interpolated into a URL.
const operations = {
  'settings': ['/llmux/settings', Object.fromEntries(Object.entries(settings).map(([k, [,test]]) => [k,test])), []],
  'scheduler-mode': ['/llmux/scheduler-mode', { mode }],
  'codex': ['/llmux/codex', { fast:bool, default_model:label, reasoning_effort:effort('none','minimal','max','ultra','persistent') }, []],
  'grok': ['/llmux/grok', { reasoning_effort:effort('none') }],
  'add-account': ['/llmux/add-account', { name:apiLabel, api_key: v => label(v) && !/\s/.test(v) }],
  'account-limits': ['/llmux/account-limits', { account:label, seven_day_max:nullable(fraction), fable_weekly_max:nullable(fraction) }],
  'switch': ['/llmux/switch', { account:label }],
  'refresh-usage': ['/llmux/refresh-usage', { account:label }, []],
  'reset-credits': ['/llmux/reset-credits', { account:label }],
  'reset-credits/consume': ['/llmux/reset-credits/consume', { account:label, redeem_request_id:identifier,
    credit_id:identifier, confirm:confirmed }, ['account','redeem_request_id','confirm']],
  'pause-account': ['/llmux/pause-account', { account:label, paused:bool, expected_revision:validRevision }, ['account','paused']],
  'remove-account': ['/llmux/remove-account', { name:label, confirm:confirmed, expected_revision:validRevision }, ['name','confirm']],
  'pools/assign': ['/llmux/pools/assign', { account:label, pool:target, until:nullable(duration), expected_revision:validRevision }, ['account','pool']],
  'keys/role': ['/llmux/keys/role', { id:identifier, role:oneOf('default','account_manager'), expected_role:oneOf('default','account_manager') }],
  'keys/pools': ['/llmux/keys/pools', { id:identifier, pools:nullable(poolOrder) }],
  'pools': ['/llmux/pools', { name:namedPool, mode:nullable(mode) }, ['name']],
  'pools/mode': ['/llmux/pools/mode', { pool, mode:nullable(mode) }],
  'pools/remove': ['/llmux/pools/remove', { name:namedPool, confirm:confirmed }],
  'pools/default': ['/llmux/pools/default', { pools:poolOrder }],
  'login/start': ['/llmux/login/start', { provider:oneOf('claude','codex','grok','gemini','openrouter'), replace:confirmed, flow:oneOf('code','browser','device') }, ['provider']],
  'login/code': [null, {state:identifier, code:v => typeof v === 'string' &&
    /^(?!sk-|eyJ)[a-zA-Z0-9._~-]{8,4096}#[a-zA-Z0-9_-]{43}$/.test(v)}],
  'login/complete': [null, { state:identifier, callback:v => typeof v === 'string' && v.length <= 8192 &&
    /^http:\/\/localhost:\d+\/[^\s\\#\x00-\x1f\x7f]+$/.test(v) }],
  'login/status': ['/llmux/login/status', { state:identifier, wait:confirmed }, ['state']],
  'login/cancel': ['/llmux/login/cancel', { state:identifier }]
};
const managerActions = new Set(['pause-account', 'remove-account', 'pools/assign', 'keys/pools',
  'login/start', 'login/code', 'login/complete', 'login/status', 'login/cancel']);

export function operation({role, action, method, body}) {
  if (role !== 'admin' && role !== 'account_manager') fail(403, 'forbidden');
  if (method === 'GET' && action === '') return;
  if (method !== 'POST' || !action) fail(405, 'method');
  if (typeof action !== 'string' || !Object.hasOwn(operations, action)) fail(404, 'not_found');
  if (role !== 'admin' && !managerActions.has(action)) fail(403, 'forbidden');
  const [path, fields, required = Object.keys(fields)] = operations[action];
  check(record(body) && Object.getPrototypeOf(body) === Object.prototype);
  check(action === 'refresh-usage' || Object.keys(body).length > 0);
  check(required.every(k => Object.hasOwn(body, k)));
  check(Object.entries(body).every(([k, v]) => Object.hasOwn(fields,k) && fields[k](v)));
  if (action === 'login/start' && body.flow) {
    const paths = {code:['claude'],device:['grok','codex'],browser:['claude','openrouter','gemini']};
    check(paths[body.flow].includes(body.provider));
  }
  if (action === 'pools/assign' && body.pool === 'shared') check(body.until == null);
  if (role !== 'admin' && body.provider === 'openrouter') fail(403, 'forbidden');
  return path;
}
