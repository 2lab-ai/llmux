import { icon } from '/ui/icons.js';
import { back,button,esc,field,hint } from './subscription-editor.js';
import '/ui/copy-field.js';
import { claudeCode,loginLink,loginMethod,poolName,providerID,providers,rosterName,startLogin,subscription } from './subscription-model.js';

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
    open('구독 연결 완료',`<strong class="su-name">${esc(a.name)}</strong>
      ${warning === 'project_unresolved' ? hint('Gemini 프로젝트를 아직 확인하지 못했습니다. 첫 요청에서 자동으로 다시 확인합니다.') : ''}
      ${hint('현재 배정 · '+poolName(page.doc,a.pool))}${hint('공용 풀의 구독은 모든 사용자가 쓸 수 있습니다. 특정 사용자에게만 배정하려면 풀을 변경하세요.')}`,
      button('done','닫기')+button('assign','풀 배정','is-primary'),{
        done:close, assign:() => page.pools.assign(a,() => page.account(a.name))
      });
  };

  // Reserve the popup within the click gesture. Detach the opener before
  // crossing origins. Device responses are polled; never inspect its DOM.
  function popupWindow() {
    const win = window.open('about:blank','_blank','popup,width=560,height=760');
    if (win) {
      win.opener = null;
      win.document.title = 'llmux · 로그인';
      win.document.documentElement.lang = 'ko';
      win.document.body.textContent = '로그인 페이지를 열고 있습니다…';
      win.document.body.style.cssText = 'font:15px system-ui;text-align:center;padding-top:25vh;color-scheme:light dark';
    }
    return win;
  }

  let waitingPopup;
  async function begin(type) {
    const provider = providerID(type);
    const title = providers[type]+' 로그인';
    const method = loginMethod(page.doc,admin,type);
    if (method === 'blocked') return;
    const flow = page.doc.remote_login ? method : null;
    let automatic = flow === 'code' && fieldOf('auto-code')?.checked;
    let popup = method === 'desktop' ? null : popupWindow();
    const choosing = edit.owner();
    const controls = drawer.querySelector('.su-providers');
    controls.disabled = true;
    const closePopup = () => { try { if (popup && !popup.closed) popup.close(); } catch {} };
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
          if (restart && choosing() && method !== 'desktop') popup = popupWindow();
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
      window.removeEventListener('paste',paste);
      window.removeEventListener('focus',wake);
      closePopup();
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
    const isClaude = flow === 'code';
    let expected, reading = false, returned = false;
    const openAuth = (raw,code) => {
      if (shown) return;
      const link = loginLink(provider,raw);
      if (isClaude) {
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
      let launched = false;
      try {
        if (popup && !popup.closed) {
          popup.location.replace(link);
          // The provider now owns this window. Safari refuses even a close
          // after the opener is detached. Our own HTTPS returns self-close.
          popup = null;
          launched = true;
        }
      } catch {}
      if (isClaude) {
        message(automatic
          ? 'Claude에서 승인한 뒤 Copy code를 누르고 돌아오세요. 클립보드에서 이번 인증 코드만 한 번 확인합니다.'
          : 'Claude에서 승인한 뒤 Copy code를 누르세요. 이 창에 붙여넣으면 바로 연결됩니다.');
      } else if (code) {
        message('로그인 창에서 요청하면 아래 코드를 입력하세요. 승인하면 계정이 자동으로 추가됩니다.');
      } else message('로그인 창에서 승인을 마치면 계정이 자동으로 추가됩니다.');
      anchor.textContent = launched ? '로그인 창 다시 열기' : '로그인 창 열기';
      if (!launched) {
        automatic = false;
        anchor.classList.add('is-primary');
        if (isClaude) {
          anchor.parentElement.prepend(anchor);
          drawer.querySelector('[data-su="read-code"]').classList.remove('is-primary');
          message('로그인 창을 열고 승인한 뒤 Copy code를 누르세요. 이 창에 붙여넣으면 바로 연결됩니다.');
        }
        drawer.querySelector('.su-popup-blocked').hidden = false;
      }
    };
    const label = method === 'desktop' ? '이 컴퓨터에서 열린 로그인 창에서 승인하면 계정이 자동으로 추가됩니다.'
      : '로그인 창을 준비하고 있습니다.';
    const providerName = provider === 'codex' ? 'ChatGPT' : providers[type];
    open(title,
      '<div class="su-login-state"><span class="su-login-logo">'+window.X.mark(provider)+'</span>'+
      '<strong>'+esc(providerName)+' 승인 대기</strong><div role="status" class="su-auto-message">'+esc(label)+'</div></div>'+
      '<ui-copy-field hidden view="block" label="일회용 기기 코드" lang="ko"></ui-copy-field>'+
      '<p class="su-popup-blocked su-note" hidden>브라우저가 새 창을 차단했습니다. 아래에서 직접 열 수 있습니다.</p>'+
      '<div class="su-login-actions">'+
      (isClaude ? button('read-code','복사한 코드로 연결','is-primary','copy') : '')+
      '<a class="ui-btn su-open-login" target="_blank" rel="noopener noreferrer" referrerpolicy="no-referrer" data-login-link hidden>로그인 창 열기</a></div>'+
      (isClaude ? '<input hidden type="text" inputmode="text" class="ui-input" name="paste-code" aria-label="Claude 일회용 인증 코드 붙여넣기" placeholder="길게 눌러 인증 코드 붙여넣기" autocomplete="off" autocapitalize="none" spellcheck="false" maxlength="4201">' : '')+
      (provider === 'openrouter' ? '<p class="su-note" data-openrouter-warning>OpenRouter에서 새 키가 발급됩니다. 연결이 중단되면 다시 시도하기 전에 발급 내역을 확인하세요.</p>' : '')+
      '<div class="su-login-live" role="status" hidden><span class="ui-spinner is-sm" aria-hidden="true"></span><span></span></div>',
      button('cancel','로그인 취소')+'<button type="button" class="ui-btn" data-su="poll" hidden>상태 다시 확인</button>',
      {cancel:close, poll:el => {el.hidden = true; return poll();}, 'read-code':() => readCode(false)},cancel);
    owns = edit.owner();
    function wake() {
      if (!owns() || !pending || busy) return;
      if (isClaude) {
        if (automatic && !returned && shown && document.hasFocus()) void readCode(true);
      } else { clearTimeout(timer); void poll(); }
    }
    function pasteTarget() {
      const input = fieldOf('paste-code');
      input.hidden = false;
      input.oninput = () => {
        const code = claudeCode(input.value,expected);
        input.value = '';
        void submitCode(code);
      };
      input.focus();
    }
    // No clipboard watcher. Reading is limited to an explicit button or one
    // return to a still-owned, opted-in challenge. Ordinary paste needs neither.
    async function readCode(once) {
      if (!isClaude || reading || busy || !owns() || !pending || Date.now() >= deadline) return;
      reading = true;
      returned = true;
      try {
        const code = claudeCode(await navigator.clipboard.readText(),expected);
        if (code || !once) return submitCode(code);
        if (owns() && pending) message('Claude에서 Copy code를 누르고 이 창에 붙여넣으세요.');
      } catch {
        if (owns() && pending && !busy) {
          message('클립보드를 읽을 수 없습니다. 아래에 인증 코드를 붙여넣으면 연결됩니다.');
          pasteTarget();
        }
      } finally { reading = false; }
    }
    function paste(event) {
      if (!owns() || !pending || !isClaude || busy || !drawer.open) return;
      event.preventDefault();
      returned = true;
      void submitCode(claudeCode(event.clipboardData?.getData('text/plain'),expected));
    }
    async function submitCode(code) {
      if (!owns() || !pending || busy || Date.now() >= deadline) return;
      if (!code) return showError('이번 로그인에서 받은 코드가 아닙니다. Claude 창에서 Copy code를 눌러 주세요.');
      busy = true;
      drawer.querySelector('[role="alert"]').hidden = true;
      drawer.querySelector('[data-su="read-code"]').disabled = true;
      live('계정을 연결하고 있습니다');
      try {
        await done(await page.post('login/code',{state,code}));
      } catch (err) {
        if (!owns() || !pending) return;
        if (err.body?.code === 'registration_uncertain') return await uncertain(err.message);
        if (err.status >= 400 && err.status < 500) return expired(err.message);
        // If the response was lost, query the receipt before trying again.
        lostReply = true;
        timer = setTimeout(poll,1000);
      } finally { busy = false; }
    }
    async function poll() {
      if (busy || !owns() || !pending) return;
      busy = true;
      try {
        const result = await page.post('login/status',{state});
        if (!owns() || !pending) return;
        if (result.phase !== 'pending') return await done(result);
        if (result.verification_uri && result.user_code) openAuth(result.verification_uri,result.user_code);
        failures = 0;
        lostReply = false;
        drawer.querySelector('[role="alert"]').hidden = true;
        if (isClaude) {
          live('');
          drawer.querySelector('[data-su="read-code"]').disabled = false;
          return showError('인증 코드가 전달되지 않았습니다. 다시 연결해 주세요.');
        }
        timer = setTimeout(poll,1800);
      } catch (err) {
        if (!owns() || !pending) return;
        if (err.body?.code === 'registration_uncertain') return await uncertain(err.message);
        if (err.body?.check_provider_key || err.body?.code === 'provider_key_unconfirmed') return await uncertain(err.message);
        if (err.body?.code === 'duplicate') {
          lostReply = false;
          return expired(err.message);
        }
        if ([400,401,403,404,410,412,422].includes(err.status)) return expired(err.message);
        if (!err.status || err.status >= 500) lostReply = true;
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
      if (busy || lostReply || flow === 'browser') expiry = setTimeout(timeout,60000);
      else timeout();
    },300000);
    try {
      if (started.authorize_url) openAuth(started.authorize_url);
      else if (started.verification_uri && started.user_code) openAuth(started.verification_uri,started.user_code);
    } catch {
      void page.post('login/cancel',{state}).catch(() => {});
      return expired('로그인 화면을 열 수 없습니다. 다시 시도하세요.');
    }
    window.addEventListener('focus',wake);
    if (isClaude) {
      window.addEventListener('paste',paste);
      if (!navigator.clipboard?.readText) {
        drawer.querySelector('[data-su="read-code"]').hidden = true;
        pasteTarget();
      }
    } else {
      live('승인 결과를 확인하고 있습니다');
      timer = setTimeout(poll,shown ? 1200 : 0);
    }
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
    const captions = {
      oauth:'Claude', codex:'ChatGPT · Codex', grok:'Grok', gemini:'Google · Gemini',
      openrouter:'OpenRouter', apikey:'Anthropic API 키'
    };
    const events = {cancel:close,back:goBack};
    const row = type => {
      const key = type === 'apikey';
      const method = loginMethod(page.doc,admin,type);
      const label = captions[type]+(key ? ' 추가' : ' 로그인');
      const detail = method === 'blocked' ? (page.doc.desktop_login_blocked ? '서버 설정 필요' : 'HTTPS 로그인 설정 필요')
        : key ? '직접 입력' : method === 'code' ? '승인 후 Copy code'
        : method === 'device' ? '기기 코드로 승인'
        : type === 'openrouter' ? '새 키 발급' : '브라우저에서 승인';
      const action = 'login-'+type;
      events[action] = () => key ? apiKey() : begin(type);
      return '<button type="button" class="su-provider-action" data-su="'+action+'"'+
        (method === 'blocked' ? ' disabled' : '')+(previous === type ? ' autofocus' : '')+'>'+
        '<span class="su-login-logo" aria-hidden="true">'+window.X.mark(providerID(type))+'</span>'+
        '<span class="su-copy"><strong>'+esc(label)+'</strong><span>'+esc(detail)+'</span></span>'+icon('chevron-right')+'</button>';
    };
    const choices = previous && available.includes(previous) ? [previous] : available;
    const group = (list,label) => list.length ? '<div class="su-login-section"><h3>'+label+'</h3><div class="su-login-list">'+list.map(row).join('')+'</div></div>' : '';
    const consent = choices.includes('oauth') && loginMethod(page.doc,admin,'oauth') === 'code' && navigator.clipboard?.readText;
    open(previous ? '다시 로그인' : '구독 추가',
      '<p class="su-login-intro">서비스를 선택하면 로그인 창이 열립니다.</p>'+
      '<fieldset class="su-providers"><legend class="su-sr-only">로그인할 서비스</legend>'+
      group(choices.filter(subscription),'구독 로그인')+
      (consent ? '<label class="su-check su-read-once"><input type="checkbox" name="auto-code">Claude에서 돌아올 때 클립보드에서 인증 코드 한 번 읽기</label>' : '')+
      group(choices.filter(t=>!subscription(t)),'API 키')+'</fieldset>'+
      (page.doc.desktop_login_blocked ? hint('이 서버에 로그인 도우미가 설정되지 않았습니다. 관리자에게 문의하세요.') : '')+
      '<div class="su-login-notes">'+hint('새 구독은 공용 풀에 추가됩니다. 다시 로그인하면 기존 배정을 유지합니다.')+
      (choices.includes('gemini') ? hint('Google은 제3자 도구의 Antigravity 사용을 제한할 수 있습니다.') : '')+'</div>',
      goBack ? back() : button('cancel','닫기'),events,() => waitingPopup?.());
  }
  return choose;
}
