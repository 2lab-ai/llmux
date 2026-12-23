import { icon } from '/ui/icons.js';
import { back,button,esc,field,hint } from './subscription-editor.js';
import '/ui/copy-field.js';
import { claudeCode,loginLink,loginMethod,providerID,providers,rosterName,startLogin,subscription } from './subscription-model.js';

// A device approval ends on the provider's origin. Give the popup a blank
// opener with no UI, scripts or data of its own. Its sandbox is inherited by
// the new top-level window. In particular, never allow navigation of the
// Accounts tab or escape from the sandbox. No provider is loaded in a frame.
// Detaching its opener entirely would also prevent close() in WebKit/Blink.
function deviceController() {
  const frame = document.createElement('iframe');
  frame.hidden = true;
  frame.title = '구독 로그인 창 제어';
  frame.referrerPolicy = 'no-referrer';
  frame.sandbox = 'allow-popups allow-same-origin allow-forms allow-scripts';
  document.body.append(frame);
  return frame;
}

function approvalWindow(device,frame) {
  let win, launched = false;
  function dispose() {
    try {
      // HTTPS providers have a self-closing callback. Never try to navigate
      // their detached window or read a cross-origin page after launch.
      if (win && (!launched || device) && !win.closed) win.close();
    } catch { /* The provider may have isolated the browsing context. */ }
    win = undefined;
  }
  try {
    const owner = device ? frame?.contentWindow : window;
    if (device && owner?.location.href !== 'about:blank') return null;
    win = owner?.open('about:blank','_blank','popup,width=560,height=760');
    if (!win) { dispose(); return null; }
    if (!device) win.opener = null;
    win.document.title = 'llmux · 로그인';
    win.document.documentElement.lang = 'ko';
    win.document.body.textContent = '로그인 페이지를 열고 있습니다…';
    win.document.body.style.cssText = 'font:15px system-ui;text-align:center;padding-top:25vh;color-scheme:light dark';
    try { win.focus(); } catch { /* Focus remains a browser preference. */ }
  } catch { dispose(); return null; }
  return {
    dispose,
    navigate(link) {
      if (launched || !win || win.closed) return false;
      try {
        win.location.replace(link);
        launched = true;
        try { win.focus(); } catch { /* A focus restriction must not cancel sign-in. */ }
        return true;
      } catch { dispose(); return false; }
    }
  };
}

// OAuth state stays in this editor closure. The provider
// returns the result. Only this signed-in session can finish registration.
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
    close();
    page.revealAccount(a,warning);
  };

  let waitingPopup, controller;
  function releaseController() {
    controller?.remove();
    controller = undefined;
  }
  function dismissPicker() {
    waitingPopup?.();
    releaseController();
  }
  async function begin(type) {
    const provider = providerID(type);
    const title = providers[type]+' 로그인';
    const method = loginMethod(page.doc,admin,type);
    if (method === 'blocked') return;
    const flow = page.doc.remote_login ? method : null;
    let popup = method === 'desktop' ? null : approvalWindow(method === 'device',controller);
    const choosing = edit.owner();
    const controls = drawer.querySelector('.su-providers');
    controls.disabled = true;
    const closePopup = () => { popup?.dispose(); popup = null; };
    waitingPopup = closePopup;
    let started;
    try {
      started = await startLogin(page.doc,admin,type,choosing,
        body => page.post('login/start',flow ? {...body,flow} : body),
        async () => {
          // Don't trap the operator in a blank popup over the confirmation.
          closePopup();
          const restart = await edit.review('진행 중인 로그인을 취소할까요?',
            '이 브라우저에서 시작한 이전 인증이 남아 있습니다. 해당 인증을 취소한 뒤 '+providers[type]+' 로그인을 시작합니다.',
            '취소하고 다시 시작');
          if (restart && choosing() && method !== 'desktop') popup = approvalWindow(method === 'device',controller);
          return restart;
        });
    } catch (error) {
      closePopup();
      throw error;
    } finally {
      if (waitingPopup === closePopup) waitingPopup = undefined;
      if (choosing()) controls.disabled = false;
    }
    if (!started) { closePopup(); return; }
    if (!started.ok || !started.state || started.provider !== provider ||
        (flow && started.flow !== flow)) {
      closePopup();
      throw new Error('로그인 방법을 확인할 수 없습니다. 페이지를 새로고침하세요.');
    }
    const {state} = started;
    if (!choosing()) {
      closePopup();
      await page.post('login/cancel',{state}).catch(() => {});
      return;
    }
    let pending = true, timer, owns, busy = false, shown = false, failures = 0;
    const deadline = Date.now()+300000;
    let lostReply = false;
    const checkKey = 'OpenRouter에서 발급된 키를 확인하고 사용하지 않는 키만 폐기하세요.';
    const unknown = '등록 결과가 불확실합니다. 다시 로그인하기 전에 구독 목록을 확인하세요.';
    function finish() {
      pending = false;
      clearTimeout(timer);
      clearTimeout(expiry);
      window.removeEventListener('focus',wake);
      closePopup();
      releaseController();
    }
    async function cancel() {
      if (!pending) return;
      finish();
      const closed = edit.owner();
      try {
        const response = await page.post('login/cancel',{state});
        if (!await page.reload(closed) || !closed()) return;
        if (response.cancelled !== true) page.notice('이미 종료된 인증입니다. 구독 목록을 확인하세요.');
      } catch (error) {
        if (!closed()) return;
        if (provider === 'openrouter' && error.body?.code === 'provider_key_unconfirmed' && error.body.saving === true) {
          // Cancellation lost the race with registration. Do not submit
          // another grant. Recover the receipt or keep the key warning.
          for (let n=0;n<12 && closed();n++) {
            try {
              const result = await page.post('login/status',{state});
              if (!closed()) return;
              if (result.phase === 'done' && result.account) {
                await connected(result.account,closed,result.warning);
                return;
              }
              break;
            } catch (err) {
              if (err.body?.code !== 'busy') break;
              await new Promise(resolve=>setTimeout(resolve,1400));
            }
          }
        }
        if (closed()) page.notice(provider === 'openrouter' ? checkKey : '인증 상태를 확인하지 못했습니다. 구독 목록을 새로고침하세요.');
      }
    }
    function expired(message) {
      if (!owns() || !pending) return;
      if (lostReply || provider === 'openrouter') return uncertain(lostReply ? unknown : message);
      finish();
      open(title,hint(message || '인증 요청이 만료되었습니다.'),button('done','닫기')+button('new','다시 시작','is-primary'),
        {done:close,new:() => choose(type)});
    }
    async function done(result) {
      if (!owns() || !pending) return;
      if (result?.phase !== 'done' || !result.account) return expired('로그인을 완료하지 못했습니다. 다시 시도하세요.');
      finish();
      open(title,hint('연결된 계정을 확인하고 있습니다.'),button('cancel','닫기'),{cancel:close});
      await connected(result.account,edit.owner(),result.warning);
    }
    async function uncertain(reason) {
      finish();
      const warning = provider === 'openrouter' && !reason?.includes('OpenRouter') ? hint(checkKey) : '';
      const refreshed = await page.reload(owns).catch(() => false);
      if (owns()) open(title,hint(reason || unknown)+warning+
        (refreshed ? '' : hint('구독 목록을 새로고침한 뒤 연결 여부를 확인하세요.')),
        button('done','목록 확인','is-primary'),{done:close});
    }
    const message = text => { drawer.querySelector('.su-auto-message').textContent = text; };
    const live = text => {
      const box = drawer.querySelector('.su-login-live');
      box.hidden = !text;
      if (text) box.lastElementChild.textContent = text;
    };
    const manual = flow === 'code';
    const waiting = flow === 'browser' || flow === 'device';
    let longPoll = waiting;
    let expected;
    const openAuth = (raw,code) => {
      if (shown) return;
      const link = loginLink(provider,raw);
      if (manual) {
        expected = new URL(link).searchParams.get('state');
        if (!/^[\w-]{43}$/.test(expected || '')) throw new Error('인증 요청을 확인할 수 없습니다.');
      }
      const anchor = drawer.querySelector('[data-login-link]');
      anchor.href = link;
      anchor.hidden = false;
      if (code) {
        const region = drawer.querySelector('ui-copy-field');
        region.setAttribute('value',code);
        region.hidden = false;
      }
      shown = true;
      function launch() {
        const opened = popup?.navigate(link) === true;
        if (!opened) closePopup();
        anchor.textContent = opened ? '로그인 창 다시 열기' : '로그인 창 열기';
        anchor.classList.toggle('is-primary',!opened);
        drawer.querySelector('.su-popup-blocked').hidden = opened;
        if (manual) message('Claude는 승인 결과를 이 화면에 직접 보내지 않습니다. 완료 화면의 일회용 코드를 아래에 붙여넣으세요.');
        else if (code) message('서비스에서 요청하면 아래 기기 코드를 입력하세요. 승인하면 구독이 추가됩니다.');
        else message('서비스에서 승인하면 계정 목록으로 돌아옵니다.');
        return opened;
      }
      anchor.onclick = event => {
        if (!pending || !owns()) { event.preventDefault(); return; }
        if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
        closePopup();
        popup = approvalWindow(method === 'device',controller);
        // A native link may work even when script-created windows are blocked.
        if (launch()) event.preventDefault();
      };
      launch();
    };
    const label = method === 'desktop' ? '이 컴퓨터에서 열린 로그인 창에서 승인하면 계정이 자동으로 추가됩니다.'
      : '로그인 창을 준비하고 있습니다.';
    const providerName = provider === 'codex' ? 'ChatGPT' : providers[type];
    open(title,
      '<div class="su-login-state"><span class="su-login-logo">'+window.X.mark(provider)+'</span>'+
      '<strong>'+esc(providerName)+(manual ? ' 코드 연결' : ' 승인 대기')+'</strong><div role="status" class="su-auto-message">'+esc(label)+'</div></div>'+
      '<ui-copy-field hidden view="block" label="일회용 기기 코드" lang="ko"></ui-copy-field>'+
      '<p class="su-popup-blocked su-note" hidden>새 창이 열리지 않았습니다. 아래 링크로 로그인하세요.</p>'+
      (manual ? field('Claude 일회용 코드','<input class="ui-input" name="paste-code" type="text" placeholder="인증 코드 붙여넣기" autocomplete="off" autocapitalize="none" spellcheck="false" maxlength="4201">') : '')+
      '<div class="su-login-actions"><a class="ui-btn su-open-login" target="_blank" rel="noopener noreferrer" referrerpolicy="no-referrer" data-login-link hidden>로그인 창 열기</a></div>'+
      (provider === 'openrouter' ? '<p class="su-note" data-openrouter-warning>OpenRouter에서 새 키가 발급됩니다. 연결이 중단되면 다시 시도하기 전에 발급 내역을 확인하세요.</p>' : '')+
      '<div class="su-login-live" role="status" hidden><span class="ui-spinner is-sm" aria-hidden="true"></span><span></span></div>',
      button('cancel','로그인 취소')+'<button type="button" class="ui-btn" data-su="poll" hidden>상태 다시 확인</button>',
      {cancel:close, poll:el => {el.hidden = true; return poll();}},cancel);
    owns = edit.owner();
    function wake() {
      if (!owns() || !pending || busy) return;
      clearTimeout(timer);
      void poll();
    }
    // Claude's manual code entry. Never read the system clipboard or handle
    // paste events belonging to any other control in the dashboard.
    if (manual) {
      const input = fieldOf('paste-code');
      input.oninput = () => {
        const code = claudeCode(input.value,expected);
        input.value = '';
        void submitCode(code);
      };
    }
    async function submitCode(code) {
      if (!owns() || !pending || busy) return;
      // Timers stop while a laptop sleeps, so the expiry timer can be late.
      if (Date.now() >= deadline) return timeout();
      if (!code) return showError('이번 로그인에서 받은 일회용 코드를 확인하세요.');
      busy = true;
      drawer.querySelector('[role="alert"]').hidden = true;
      fieldOf('paste-code').disabled = true;
      live('계정을 연결하고 있습니다');
      try {
        await done(await page.post('login/code',{state,code}));
      } catch (err) {
        if (!owns() || !pending) return;
        if (err.body?.code === 'registration_uncertain') return await uncertain(err.message);
        if (err.status >= 400 && err.status < 500 && ![408,429].includes(err.status)) return expired(err.message);
        // If the response was lost, query the receipt before trying again.
        lostReply = true;
        timer = setTimeout(poll,1000);
      } finally { busy = false; }
    }
    async function poll() {
      if (busy || !owns() || !pending) return;
      busy = true;
      try {
        const result = await page.post('login/status',longPoll ? {state,wait:true} : {state});
        if (!owns() || !pending) return;
        if (result.phase !== 'pending') return await done(result);
        if (result.verification_uri && result.user_code) openAuth(result.verification_uri,result.user_code);
        failures = 0;
        lostReply = false;
        drawer.querySelector('[role="alert"]').hidden = true;
        if (manual) {
          live('');
          fieldOf('paste-code').disabled = false;
          return showError('인증 코드가 전달되지 않았습니다. 다시 연결해 주세요.');
        }
        timer = setTimeout(poll,longPoll ? 200 : 1800);
      } catch (err) {
        if (!owns() || !pending) return;
        if (err.body?.code === 'registration_uncertain') return await uncertain(err.message);
        if (err.body?.check_provider_key || err.body?.code === 'provider_key_unconfirmed') return await uncertain(err.message);
        if (['duplicate','upgrade_required'].includes(err.body?.code)) {
          lostReply = false;
          return expired(err.message);
        }
        if ([400,401,403,404,410,412,422].includes(err.status)) return expired(err.message);
        if (!err.status || err.status >= 500 || err.status === 408) {
          lostReply = true;
          // A proxy can time out a held request. Keep the original attempt,
          // retry only its status, and stop asking the server to hold it.
          longPoll = false;
        }
        if (++failures < 4 || err.body?.code === 'busy') timer = setTimeout(poll,2000);
        else {
          live('');
          showError('인증 결과를 확인하지 못했습니다. 로그인 창을 닫기 전에 상태를 다시 확인하세요.');
          drawer.querySelector('[data-su="poll"]').hidden = false;
        }
      } finally { busy = false; }
    }
    const timeout = () => {
      if (!owns() || !pending) return;
      if (busy || lostReply) return uncertain(unknown);
      return expired('로그인 시간이 지났습니다. 구독 목록을 확인한 후 다시 시도하세요.');
    };
    let expiry = setTimeout(() => {
      // A last-second return has 15s to reach a poll, a 15s write
      // window, and a 30s receipt. Do not race those with a restart.
      if (busy || lostReply || waiting) expiry = setTimeout(timeout,75000);
      else timeout();
    },300000);
    try {
      if (started.authorize_url) openAuth(started.authorize_url);
      else if (started.verification_uri && started.user_code) openAuth(started.verification_uri,started.user_code);
    } catch {
      void page.post('login/cancel',{state}).catch(() => {});
      return expired('로그인 화면을 열 수 없습니다. 다시 시도하세요.');
    }
    if (!manual) {
      window.addEventListener('focus',wake);
      live('승인 결과를 기다리고 있습니다');
      // Start before browser throttling can delay a background timer.
      void poll();
    }
  }

  function apiKey() {
    if (!admin) return;
    releaseController();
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
    const available = ['codex','grok','gemini','oauth','openrouter','apikey'].filter(type => admin || subscription(type));
    const captions = {
      oauth:'Claude', codex:'ChatGPT · Codex', grok:'Grok', gemini:'Google · Gemini',
      openrouter:'OpenRouter', apikey:'Anthropic API 키'
    };
    const events = {cancel:close,back:() => { dismissPicker(); goBack?.(); }};
    const row = type => {
      const key = type === 'apikey';
      const method = loginMethod(page.doc,admin,type);
      const label = captions[type]+(key ? ' 추가' : ' 로그인');
      const detail = method === 'blocked' && type === 'gemini' && page.doc.gemini_login === false ? 'Google OAuth 설정 필요'
        : method === 'blocked' ? (page.doc.desktop_login_blocked ? '서버 설정 필요' : 'HTTPS 로그인 설정 필요')
        : key ? '직접 입력' : method === 'code' ? '수동 코드 입력 · 자동 복귀 미지원'
        : method === 'device' ? '기기 승인 후 자동 등록'
        : type === 'openrouter' ? '새 키 발급' : '브라우저에서 승인';
      const action = 'login-'+type;
      events[action] = () => key ? apiKey() : begin(type);
      return '<button type="button" class="su-provider-action" data-su="'+action+'"'+
        (method === 'blocked' ? ' disabled' : '')+(previous === type ? ' autofocus' : '')+'>'+
        '<span class="su-login-logo" aria-hidden="true">'+window.X.mark(providerID(type))+'</span>'+
        '<span class="su-copy"><strong>'+esc(label)+'</strong><span>'+esc(detail)+'</span></span>'+icon('chevron-right')+'</button>';
    };
    const choices = previous && available.includes(previous) ? [previous] : available;
    // Chrome propagates a real click to frames already in the document.
    // Keep this empty frame through retries, then discard it with the editor.
    releaseController();
    if (choices.some(t=>loginMethod(page.doc,admin,t)==='device')) {
      try { controller = deviceController(); } catch { /* Native links still work. */ }
    }
    const group = (list,label) => list.length ? '<div class="su-login-section"><h3>'+label+'</h3><div class="su-login-list">'+list.map(row).join('')+'</div></div>' : '';
    open(previous ? '다시 로그인' : '구독 추가',
      '<p class="su-login-intro">서비스를 선택하면 로그인 창이 열립니다.</p>'+
      '<fieldset class="su-providers"><legend class="su-sr-only">로그인할 서비스</legend>'+
      group(choices.filter(t=>subscription(t) && loginMethod(page.doc,admin,t)!=='code'),'구독 로그인')+
      group(choices.filter(t=>loginMethod(page.doc,admin,t)==='code'),'수동 연결')+
      group(choices.filter(t=>!subscription(t)),'API 키')+'</fieldset>'+
      (page.doc.desktop_login_blocked ? hint('이 서버에 로그인 도우미가 설정되지 않았습니다. 관리자에게 문의하세요.') : '')+
      '<div class="su-login-notes">'+hint('새 구독은 공용 풀에 추가됩니다. 다시 로그인하면 기존 배정을 유지합니다.')+
      (choices.includes('gemini') ? hint('Google은 제3자 도구의 Antigravity 사용을 제한할 수 있습니다.') : '')+'</div>',
      goBack ? back() : button('cancel','닫기'),events,dismissPicker);
  }
  return choose;
}
