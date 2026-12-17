import { icon } from '/ui/icons.js';
import { accountsHTML, poolName, providers, resetCredits, rosterName, subscription } from './subscription-model.js';
import { editor,button,esc,field,hint,option } from './subscription-editor.js';
import { createPools,poolRows } from './subscription-pools.js';
import { createAccount } from './subscription-account.js';
import { createLogin } from './subscription-login.js';

const storage = {
  read(key) { try { return sessionStorage.getItem('llmux-'+key); } catch { return null; } },
  write(key,value) {
    try {
      if (value) sessionStorage.setItem('llmux-'+key,value);
      else sessionStorage.removeItem('llmux-'+key);
    } catch { /* Private browsing can disable storage. The tab still works. */ }
  }
};

function preferences(page) {
  const {edit,options} = page;
  const select = (id,title,choices,value) => field(title,`<select class="ui-input" name="${id}">
    ${choices.map(([key,label]) => option(key,label,value)).join('')}</select>`);
  const format = page.doc.quota_display === 'used' ? '사용량' : '잔량';
  edit.open('목록 표시',`${hint('이 탭에서만 적용됩니다.')}
    ${select('quota','주간 한도',[['','기본값 · '+format],['remaining','잔량'],['used','사용량']],options.override)}
    ${select('time','리셋 시각',[['countdown','남은 시간'],['utc','UTC 시각']],options.reset)}
    ${select('sort','공급자 내 정렬',[['name','계정 이름순'],['order','풀별 다음 선택순']],options.sort)}
    ${select('size','목록 간격',[['normal','기본'],['compact','간단히']],options.compact ? 'compact':'normal')}
    <label class="su-check"><input name="fold" type="checkbox"${options.fold ? ' checked':''}>7일 한도에 도달한 계정 숨기기</label>`,
    button('cancel','취소')+button('save-options','적용','is-primary'),{
      cancel:edit.close,'save-options':() => {
        options.override = edit.fieldOf('quota').value;
        options.quota = options.override || page.doc.quota_display || 'remaining';
        options.reset = edit.fieldOf('time').value;
        options.sort = edit.fieldOf('sort').value;
        options.compact = edit.fieldOf('size').value === 'compact';
        options.fold = edit.fieldOf('fold').checked;
        storage.write('quota-display',options.override);
        storage.write('reset-format',options.reset);
        storage.write('account-sort',options.sort);
        storage.write('account-compact',options.compact ? '1':'');
        storage.write('account-fold',options.fold ? '1':'');
        edit.close();
        page.paint();
      }
    });
}

export function createSubscriptions(ctx) {
  const admin = ctx.who.role === 'admin' && ctx.who.isAdmin === true;
  const receipts = resetCredits();
  const searches = {accounts:'',users:'',named:''};
  let current, provider = '', selected = 'users';

  function hide() {
    if (!current) return;
    const prev = current;
    current = undefined;
    prev.dispose();
  }

  function show(view) {
    hide();
    const params = new URLSearchParams(location.search);
    if (ctx.preview || params.has('anon') || params.has('shot') || (!admin && ctx.who.role !== 'account_manager')) return;
    const root = document.getElementById('v-'+view);
    const key = view === 'pools' && params.get('key');
    const tab = view === 'accounts' ? 'accounts' : key || !admin ? 'users' : selected;
    const options = {
      admin,query:searches[tab],provider,
      override:storage.read('quota-display') || '',
      reset:storage.read('reset-format') === 'utc' ? 'utc' : 'countdown',
      sort:storage.read('account-sort') === 'order' ? 'order' : 'name',
      fold:storage.read('account-fold') === '1',compact:storage.read('account-compact') === '1'
    };
    const page = { root,ctx,admin,options,alive:() => current === page && root.isConnected,
      post:(action,body) => ctx.post('/api/control/'+action,body),notice,reload,paint,dispose };
    current = page;
    const scope = new AbortController();
    let connectedName;
    const accounts = tab === 'accounts', named = tab === 'named';
    const navigation = (id,text) => `<button type="button" data-su="tab-${id}"${id === tab ? ' aria-current="page"' : ''}>${text}</button>`;
    const symbol = (id,title,glyph) => `<button type="button" class="ui-icon-btn" data-su="${id}" aria-label="${title}" title="${title}">${icon(glyph)}</button>`;
    const tools = accounts ? (admin ? button('refresh-usage','사용량 갱신','','refresh') : '') + button('add','구독 추가','is-primary','plus')
      : named ? button('new-pool','풀 추가','is-primary','plus') : admin ? button('default-order','공통 순서 편집','','list') : '';
    root.innerHTML = `<div class="su-page">
      <header class="page-heading"><h1 class="page-title">계정</h1><div class="page-actions" hidden>${tools}</div></header>
      <nav class="subnav" aria-label="구독 관리">${navigation('accounts','구독 계정')}${navigation('users','사용자별 풀')}${admin ? navigation('named','이름 있는 풀') : ''}</nav>
      <div class="su-alert su-warning" role="alert" hidden><span></span>${symbol('dismiss','안내 닫기','close')}</div>
      <div class="su-connected" hidden>
        <span class="su-copy" role="status"></span>
        ${button('pool-new','풀 배정')}${symbol('close-receipt','연결 안내 닫기','close')}
      </div>
      <div class="su-tools" hidden>
        <label class="su-find">${icon('search')}<input type="search" class="ui-input" autocomplete="off" aria-label="목록 검색"
          value="${esc(options.query)}" placeholder="${accounts ? '계정 또는 배정 대상 검색' : named ? '풀 이름 검색' : '사용자, 키 ID, 풀 검색'}"></label>
        ${accounts ? `<select class="ui-input" aria-label="공급자 필터">${option('','모든 공급자',provider)}
          ${Object.entries(providers).filter(([type]) => admin || subscription(type)).map(([type,label]) => option(type,label,provider)).join('')}</select>` : ''}
        <span class="su-spacer"></span>
        ${accounts ? button('display','표시 설정','is-quiet','settings') : ''}
        ${symbol('reload','목록 새로고침','refresh')}
      </div>
      <div class="su-rows" aria-live="polite"><div class="su-empty"><span class="ui-spinner" aria-hidden="true"></span>구독 정보를 불러오는 중…</div></div>
    </div>`;
    const content = root.querySelector('.su-page');
    const rows = content.querySelector('.su-rows');
    const search = content.querySelector('[type="search"]');
    const filter = content.querySelector('select');
    const alert = content.querySelector('.su-alert');
    const receipt = content.querySelector('.su-connected');
    const edit = page.edit = editor(page);
    const pools = page.pools = createPools(page);
    const accountsUI = createAccount(page,receipts);
    page.account = accountsUI.account;
    page.add = createLogin(page);
    page.revealAccount = (account,warning) => {
      const name = account.name;
      const owned = edit.owner();
      connectedName = name;
      // Keep filters unless one of them would hide the connected account.
      if (accounts && !targetRow()) {
        search.value = searches[tab] = options.query = '';
        filter.value = provider = options.provider = '';
        options.fold = false;
        storage.write('account-fold','');
        paint();
      }
      receipt.hidden = false;
      const status = receipt.querySelector('[role=status]');
      status.replaceChildren();
      const title = document.createElement('strong');
      title.textContent = rosterName(account) + ' 연결 완료';
      const detail = document.createElement('span');
      detail.textContent = '현재 배정 · ' + poolName(page.doc,account.pool) +
        (warning === 'project_unresolved' ? ' · 첫 요청에서 Google 프로젝트를 다시 확인합니다.' : '');
      status.append(title,detail);
      const row = targetRow();
      if (row) row.classList.add('su-arrived');
      const reveal = () => {
        if (!owned() || receipt.hidden || connectedName !== name) return;
        const focus = targetRow() || receipt.querySelector('button');
        focus.focus({preventScroll:true});
        focus.scrollIntoView({block:'nearest',behavior:'instant'});
      };
      // Run after the kit has restored the original trigger and released
      // the modal focus trap. A new editor owns its own focus.
      const modal = edit.drawer.shadowRoot?.querySelector('dialog[open]');
      if (modal) modal.addEventListener('close',reveal,{once:true,signal:scope.signal});
      else requestAnimationFrame(reveal);
    };
    function targetRow() {
      return [...rows.querySelectorAll('[data-su="account"]')].find(row=>row.dataset.target===connectedName);
    }
    function clearReceipt() {
      connectedName = undefined;
      receipt.hidden = true;
      receipt.querySelector('[role=status]').replaceChildren();
      rows.querySelector('.su-arrived')?.classList.remove('su-arrived');
    }
    let sequence = 0;
    function notice(message,info = false) {
      if (!page.alive()) return;
      alert.hidden = !message;
      alert.classList.toggle('su-info',info);
      alert.setAttribute('role',info ? 'status' : 'alert');
      alert.firstElementChild.textContent = message || '';
    }
    function paint() {
      if (!page.alive() || !page.doc) return;
      content.querySelector('.page-actions').hidden = false;
      content.querySelector('.su-tools').hidden = false;
      options.quota = options.override || page.doc.quota_display || 'remaining';
      rows.innerHTML = accounts ? accountsHTML(page.doc,options,window.X,icon('chevron-right'))
        : poolRows(page,named,options.query);
      if (connectedName) {
        if (!page.doc.accounts.some(a=>a.name === connectedName)) clearReceipt();
        else targetRow()?.classList.add('su-arrived');
      }
    }
    async function reload(owns = page.alive) {
      if (!owns()) return false;
      const serial = ++sequence;
      rows.setAttribute('aria-busy','true');
      try {
        const doc = await ctx.get('/api/control');
        if (!owns() || serial !== sequence) return false;
        if (![doc?.accounts,doc?.keys,doc?.pools,doc?.default_pools].every(Array.isArray)) throw new Error('구독 목록을 확인할 수 없습니다.');
        if (!admin) doc.accounts = doc.accounts.filter(a => subscription(a.type));
        if (page.doc && connectedName) clearReceipt();
        page.doc = doc;
        if (doc.upgrade_required) notice('구독과 풀을 안전하게 변경하려면 데몬 업데이트가 필요합니다.');
        else if (doc.hidden_accounts) notice('표시할 수 없는 계정 '+doc.hidden_accounts+'개가 있습니다. CLI에서 이름을 확인하세요.');
        paint();
        return true;
      } catch (err) {
        if (!owns() || serial !== sequence) return false;
        if (!page.doc) rows.innerHTML = `<div class="su-empty">${esc(err.message)}${button('reload','다시 시도')}</div>`;
        else notice('새로고침하지 못했습니다. 이전 목록을 표시합니다.');
        throw err;
      } finally {
        if (serial === sequence) rows.removeAttribute('aria-busy');
      }
    }
    const refresh = async () => {
      if (edit.drawer.open || edit.busy) return;
      const owns = edit.owner();
      const initialKey = !page.doc && key;
      notice('');
      try {
        if (await reload(owns) && owns() && initialKey) pools.user(initialKey);
      } catch (err) { if (owns() && page.doc) notice(err.message); }
    };
    page.refresh = refresh;
    function dispose() {
      scope.abort();
      edit.dispose();
      root.replaceChildren();
    }
    search.oninput = () => {
      searches[tab] = options.query = search.value;
      paint();
    };
    if (filter) filter.onchange = () => { provider = options.provider = filter.value; paint(); };
    function navigate(next) {
      if (next === tab) return;
      if (next === 'accounts') return ctx.go('accounts');
      selected = next;
      if (view !== 'pools') return ctx.go('pools');
      if (params.has('key')) {
        const url = new URL(location.href);
        url.searchParams.delete('key');
        history.replaceState(history.state,'',url);
      }
      show('pools');
      root.querySelector('.subnav [aria-current]')?.focus({preventScroll:true});
    }
    content.onclick = e => {
      const control = e.target.closest('button[data-su]');
      if (!control || edit.busy) return;
      const {su,target} = control.dataset;
      if (su.startsWith('tab-')) return navigate(su.slice(4));
      if (su === 'reload') return refresh();
      if (su === 'close-receipt') return clearReceipt();
      if (su === 'dismiss') return notice('');
      if (!page.doc) return;
      edit.run(() => {
        switch (su) {
          case 'clear':
            search.value = searches[tab] = options.query = '';
            filter.value = provider = options.provider = '';
            options.fold = false;
            storage.write('account-fold','');
            paint();
            search.focus();
            break;
          case 'account': return page.account(target);
          case 'key': return pools.user(target);
          case 'named': return pools.named(target);
          case 'default-order': if (admin) return pools.defaults(); break;
          case 'new-pool': if (admin) return pools.create(); break;
          case 'display': return preferences(page);
          case 'refresh-usage': notice(''); return accountsUI.refresh();
          case 'pool-new': {
            const fresh = page.doc.accounts.find(a=>a.name === connectedName);
            clearReceipt();
            if (fresh) return page.pools.assign(fresh,() => page.account(fresh.name));
            return notice('계정이 변경되었습니다. 목록을 확인하세요.');
          }
          case 'add': clearReceipt(); return page.add();
        }
      },control);
    };
    document.addEventListener('llmux-marks',paint,{signal:scope.signal});
    return refresh();
  }
  return {show,hide,refresh:() => current?.refresh()};
}
