import { icon } from '/ui/icons.js';
import { back,button,esc,field,hint } from './subscription-editor.js';
import { loginCallback,loginLink,loginMethod,poolName,providerID,providers,rosterName,startLogin,subscription } from './subscription-model.js';

// OAuth state stays in this editor closure. The only application navigation is
// a validated provider link. A callback is opaque input sent once in the body.
export function createLogin(page) {
  const {edit,admin} = page;
  const {open,close,commit,drawer,fieldOf,showError} = edit;
  const connected = async (name,owns,warning) => {
    try {
      if (!await page.reload(owns) || !owns()) return;
    } catch {
      if (!owns()) return;
      close();
      page.notice('인증 응답을 받았지만 목록을 읽을 수 없습니다. 새로고침해 연결된 계정을 확인하세요.');
      return;
    }
    const a = page.doc.accounts.find(row => row.name === name);
    if (!a) {
      close();
      page.notice('인증한 계정을 현재 목록에서 찾지 못했습니다. 새로고침하세요.');
      return;
    }
    open('구독 연결 완료',`<strong class="su-name">${esc(a.name)}</strong>
      ${warning === 'project_unresolved' ? hint('Gemini 프로젝트를 아직 확인하지 못했습니다. 첫 요청에서 자동으로 다시 확인합니다.') : ''}
      ${hint('현재 배정 · '+poolName(page.doc,a.pool))}${hint('공용 풀의 구독은 모든 사용자가 쓸 수 있습니다. 특정 사용자에게만 배정하려면 풀을 변경하세요.')}`,
      button('done','닫기')+button('assign','풀 배정','is-primary'),{
        done:close, assign:() => page.pools.assign(a,() => page.account(a.name))
      });
  };

  async function begin(type) {
    const provider = providerID(type);
    const title = providers[type]+' 로그인';
    const choosing = edit.owner();
    const controls = drawer.querySelector('.su-providers');
    controls.disabled = true;
    let started;
    try {
      started = await startLogin(page.doc,admin,type,choosing,
        body => page.post('login/start',body),
        () => edit.review('진행 중인 로그인을 취소할까요?',
          '이 브라우저의 같은 세션에서 시작한 인증이 남아 있습니다. 이전 인증을 취소하고 '+providers[type]+' 로그인을 새로 시작합니다.',
          '취소하고 다시 시작'));
    } finally {
      if (choosing()) controls.disabled = false;
    }
    if (!started) return;
    if (!started.ok || !started.state || started.provider !== provider) throw new Error('인증 요청을 확인하지 못했습니다.');
    const {state} = started;
    // A late start may have allocated a server job even though the initiating
    // drawer is gone. Release only its own handle, without touching the new UI.
    if (!choosing()) {
      await page.post('login/cancel',{state}).catch(() => {});
      return;
    }
    let pending = true, timer, owns;
    function finish() {
      pending = false;
      clearTimeout(timer);
    }
    async function cancel() {
      if (!pending) return;
      finish();
      const closed = edit.owner();
      try {
        const response = await page.post('login/cancel',{state});
        if (!closed() || !await page.reload(closed) || !closed()) return;
        if (response.cancelled !== true) page.notice('이미 종료된 인증입니다. 구독 목록을 확인하세요.');
      } catch {
        if (closed()) page.notice('인증 취소 결과를 확인하지 못했습니다. 새로고침하고 계정 목록을 확인하세요.');
      }
    }
    function expired(message) {
      if (!owns()) return;
      finish();
      open(title,hint(message || '인증 요청이 만료되었습니다.'),button('done','닫기')+button('new','다시 시작','is-primary'),
        {done:close,new:() => choose(type)});
    }
    async function done(result) {
      if (!owns() || !pending) return;
      if (result?.phase !== 'done' || !result.account) return expired('로그인에 실패했습니다. 새로 시작하세요.');
      finish();
      open(title,hint('연결된 계정을 확인하고 있습니다.'),button('cancel','닫기'),{cancel:close},cancel);
      await connected(result.account,edit.owner(),result.warning);
    }
    const link = (url,text) => `<a class="ui-btn is-primary" autofocus target="_blank" rel="noopener noreferrer" referrerpolicy="no-referrer" href="${esc(loginLink(provider,url))}">${text} ${icon('external')}</a>`;
    const cancelButton = button('cancel','로그인 취소');
    if (started.authorize_url) {
      let authorize;
      try { authorize = link(started.authorize_url,'인증 페이지 열기'); }
      catch (err) { await cancel(); throw err; }
      open(title,`<div>${authorize}</div>
        ${hint('새 탭에서 인증한 뒤 주소창의 http://localhost: 로 시작하는 주소 전체를 복사하세요. 연결 오류가 표시되어도 주소를 사용할 수 있습니다.')}
        ${field('인증 후 이동한 주소','<input type="password" class="ui-input" name="callback" autocomplete="off" spellcheck="false" placeholder="http://localhost:…">')}
        ${provider === 'openrouter' ? hint('인증을 완료하면 OpenRouter에 키가 생성됩니다. 연결이 중단되면 다시 시도하기 전에 OpenRouter에서 미사용 키를 확인해 폐기하세요.') : ''}
        ${hint('인증 주소는 한 번만 사용할 수 있습니다. 다른 사람에게 공유하지 마세요.')}`,
        cancelButton+button('complete','연결 완료','is-primary'),{
          cancel:close,complete:async () => {
            const input = fieldOf('callback');
            const raw = input.value.trim();
            input.value = '';
            const callback = loginCallback(raw);
            try {
              await done(await page.post('login/complete',{state,callback}));
            } catch (err) {
              if (!owns() || !pending) return;
              if (err.status === 404 || err.status === 410) return expired(err.message);
              if (err.status && err.status < 500) throw err;
              // A lost completion response does not imply a failed login.
              // Recover the receipt without ever replaying the callback.
              const status = await page.post('login/status',{state}).catch(()=>null);
              if (status?.phase === 'done') return done(status);
              throw new Error('연결 결과를 확인하지 못했습니다. 다시 인증하기 전에 구독 목록을 새로고침하세요.');
            }
          }
        },cancel);
      owns = edit.owner();
      return;
    }
    let previous;
    async function poll() {
      if (!owns() || !pending) return;
      try {
        const result = await page.post('login/status',{state});
        if (!owns() || !pending) return;
        if (result.phase !== 'pending') return await done(result);
        if (provider === 'grok' && result.verification_uri && result.user_code && result.user_code !== previous) {
          const verification = link(result.verification_uri,'기기 인증 페이지 열기');
          const device = drawer.querySelector('.su-device');
          device.innerHTML = `${hint('다음 코드를 인증 페이지에 입력하세요.')}
            <code class="su-code">${esc(result.user_code)}</code>${verification}`;
          device.querySelector('a').focus();
          previous = result.user_code;
        }
        timer = setTimeout(poll,1800);
      } catch (err) {
        if (!owns() || !pending) return;
        if ([403,404,410].includes(err.status)) return expired(err.message);
        showError('인증 상태를 확인하지 못했습니다. 다시 조회하거나 로그인을 취소하세요.');
        drawer.querySelector('[data-su="poll"]').hidden = false;
      }
    }
    open(title,`<div class="su-device" role="status">${hint(provider === 'grok' ? '기기 인증 코드를 요청하고 있습니다.' :
      '데몬이 실행 중인 기기의 브라우저에서 인증하세요. 완료되면 이 화면에 연결된 계정이 표시됩니다.')}</div>`,
      cancelButton+'<button type="button" class="ui-btn" data-su="poll" hidden>상태 다시 조회</button>',{
        cancel:close,poll:el => {el.hidden = true; return poll();}
      },cancel);
    owns = edit.owner();
    void poll();
  }

  function apiKey() {
    if (!admin) return;
    open('Anthropic API 키 추가',`
      ${field('계정 이름','<input name="name" class="ui-input" maxlength="489" autocomplete="off" autofocus>')}
      ${field('API 키','<input name="secret" type="password" class="ui-input" maxlength="512" autocomplete="new-password" spellcheck="false">')}
      ${hint('이미 사용 중인 이름으로는 추가할 수 없습니다. 구버전 데몬은 이름 뒤에 ~와 임의의 22자를 붙여 저장합니다.')}
      ${hint('키는 전송하는 즉시 입력창에서 지웁니다.')}`,
      back()+button('save-key','API 키 추가','is-primary'),{
        back:() => choose(), 'save-key':async () => {
          const name = fieldOf('name').value.trim();
          if (/~[A-Za-z0-9_-]{22}$/.test(name)) throw new Error('이름 끝의 ~와 22자는 구버전 계정 구분용으로 예약되어 있습니다.');
          if (!name || name.length > 489 || page.doc.accounts.some(a => a.name === name || rosterName(a) === name)) throw new Error('사용 중이지 않은 계정 이름을 입력하세요.');
          const input = fieldOf('secret');
          const api_key = input.value.trim();
          input.value = '';
          if (!api_key || /\s/.test(api_key) || name.includes(api_key)) throw new Error('API 키를 확인하고 다시 입력하세요.');
          await commit('add-account',{name,api_key},'API 키 계정을 추가했습니다.',reply => page.account(reply.name));
        }
      });
  }

  function choose(previous,goBack) {
    const available = ['oauth','codex','grok','gemini','openrouter','apikey'].filter(type => admin || subscription(type));
    const first = available.includes(previous) ? previous : 'oauth';
    const label = type => type === 'apikey' ? 'Anthropic API 키' : providers[type];
    open(previous ? '다시 로그인' : '구독 추가',`<fieldset class="su-providers"><legend>공급자</legend>
      ${available.map(type => `<label>
        <input type="radio" name="provider" value="${type}"${type === first ? ' checked' : ''}>
        <span class="su-logo">${window.X.mark(providerID(type))}</span><strong>${label(type)}</strong>
        ${icon('check')}</label>`).join('')}</fieldset>
      <div class="su-instructions" role="status"></div>`,
      (goBack ? back() : button('cancel','취소')) + button('start','로그인 시작','is-primary'),{
        cancel:close,back:goBack,start:() => selected() === 'apikey' ? apiKey() : begin(selected())
      },undefined,true);
    const selected = () => drawer.querySelector('[name="provider"]:checked').value;
    function update() {
      const provider = selected();
      const method = loginMethod(page.doc,admin,provider);
      const key = method === 'key';
      const start = drawer.querySelector('[data-su="start"]');
      start.disabled = method === 'blocked';
      start.textContent = key ? '키 입력' : '로그인 시작';
      if (start.disabled) {
        drawer.querySelector('.su-instructions').innerHTML =
          '<p class="su-login-note">이 서버에는 웹 로그인 도우미가 설정되지 않았습니다. 관리자에게 서버의 원격 로그인 설정을 요청하세요. 설정이 끝나면 목록을 새로고침한 뒤 다시 시도하세요.</p>';
        return;
      }
      const location = provider === 'grok' ? '이 브라우저에서 인증 페이지를 열고 일회용 코드를 입력합니다.'
        : page.doc.remote_login ? '이 브라우저에서 로그인한 후 마지막에 이동한 주소를 붙여 넣습니다.'
        : '데몬이 실행 중인 기기의 브라우저가 열립니다. 해당 기기에 접근할 수 있어야 합니다.';
      drawer.querySelector('.su-instructions').innerHTML = key ? hint('Anthropic API 키를 데몬에 등록합니다.') :
        hint(location) + (provider === 'gemini' ? '<p class="su-warning">Gemini는 데몬에 OAuth 설정이 필요합니다. 제3자 도구를 통한 Antigravity 이용은 계정 정지 위험이 있습니다.</p>' : '') +
        (provider === 'openrouter' ? hint('OpenRouter에서 API 키를 발급합니다.') : '') +
        hint('공급자에서 로그인한 계정이 연결됩니다. 기존 계정이면 인증을 갱신하고 새 계정이면 공용 풀에 추가합니다.');
    }
    drawer.querySelector('.su-providers').onchange = update;
    update();
  }
  return choose;
}
