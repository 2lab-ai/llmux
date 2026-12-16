import { grantChange, mailbox, roles, saveGrant, signedInAdmin } from './settings-model.js';

const roleName = role => roles.find(r => r.value === role)?.label || '권한 없음';
const limits = '두 역할 모두 대화 원문과 요청 상세, 개인별 사용량을 볼 수 없으며 설정과 권한을 변경할 수 없습니다.';

export function renderAccess(ctx, root, roster, current) {
  const { esc } = window.X;
  const owner = mailbox(ctx.who.user?.email);
  const admin = signedInAdmin(ctx.who);
  const add = root.querySelector('[data-add]');
  const container = root.querySelector('.cfg-content');
  const names = new Map();
  let filter = 'all', busy = false;
  container.innerHTML = `${admin ? `<div class="grant-admin">
      <strong>로그인한 관리자</strong><div>${admin.name ? `<b>${esc(admin.name)}</b>` : ''}<span>${esc(admin.email)}</span></div>
    </div>` : ''}
    <div class="grant-tools">
      <input class="ui-input" type="search" aria-label="이름 또는 이메일 검색" placeholder="이름 또는 이메일 검색" autocomplete="off">
      <ui-segmented lang="ko"></ui-segmented>
    </div>
    <p class="ui-notice grant-notice" role="alert" hidden></p>
    <div class="grant-list">
      <div class="grant-heading"><h2>멤버 및 계정 관리자 <span></span></h2></div>
      <ul></ul><p class="grant-empty" hidden></p>
    </div>
    <div class="grant-scope">
      ${roles.map(r => `<div><h3>${r.label}</h3><p>${r.detail}</p></div>`).join('')}
      <div><h3>관리자 전용</h3><p>대화와 요청 상세, 사용량, 설정과 접근 권한을 관리합니다. 관리자 지정은 서버에서만 가능합니다.</p></div>
    </div>
    <ui-dialog lang="ko" class="grant-dialog"></ui-dialog>`;
  const find = selector => container.querySelector(selector);
  const list = find('ul'), search = find('input'), tabs = find('ui-segmented');
  const dialog = find('ui-dialog'), notice = find('.grant-notice');
  const filters = [{ value:'all', label:'전체' }, ...roles.map(({value,label}) => ({value,label}))];
  function paint() {
    const query = search.value.trim().normalize().toLowerCase();
    const shown = roster.grants.filter(g =>
      (filter === 'all' || filter === g.role) &&
      (!query || [g.email, names.get(g.email)].some(s => s?.normalize().toLowerCase().includes(query))));
    tabs.data = { options:filters, value:filter, label:'역할 필터' };
    find('h2 span').textContent = shown.length + '명';
    const empty = find('.grant-empty');
    empty.hidden = !!shown.length;
    empty.textContent = roster.grants.length ? '조건에 맞는 사용자가 없습니다. 검색어나 역할을 바꿔 보세요.'
      : '등록된 사용자가 없습니다. 권한 추가에서 이메일과 역할을 선택하세요.';
    list.innerHTML = shown.map(({email, role}) => {
      const name = names.get(email);
      return `<li data-email="${esc(email)}">
        <div class="grant-identity"><b>${esc(name || email)}</b>${name ? `<span>${esc(email)}</span>` : ''}</div>
        <span class="grant-role">${roleName(role)}</span>
        <div class="grant-actions">
          ${email === owner ? '내 계정' : `<button type="button" data-change aria-label="${esc(email)} 역할 변경" class="ui-btn is-sm">역할 변경</button>
          <button type="button" data-revoke aria-label="${esc(email)} 권한 회수" class="ui-btn is-sm is-quiet">회수</button>`}
        </div></li>`;
    }).join('');
  }

  function editor(grant = {}, initial = {}) {
    dialog.setAttribute('heading', grant.email ? '역할 변경' : '접근 권한 추가');
    dialog.innerHTML = `<div class="grant-form">
      ${grant.email ? `<div class="grant-identity"><b>${esc(grant.email)}</b><span>현재 역할 · ${roleName(grant.role)}</span></div>` :
        `<div><label class="grant-label" for="grant-mail">로그인 이메일</label>
          <input type="email" class="ui-input is-block" id="grant-mail" placeholder="name@example.com" maxlength="254"
            value="${esc(initial.email)}" spellcheck="false" autocomplete="off" autocapitalize="none">
          <p class="grant-hint">이 주소로 Google 로그인을 완료하면 접근할 수 있습니다. 초대 메일은 발송되지 않습니다.</p>
          <details hidden><summary>기존 사용자에서 선택</summary><ui-resource-picker lang="ko" data-people></ui-resource-picker></details></div>`}
      <ui-resource-picker lang="ko" data-role></ui-resource-picker>
      <p class="grant-hint">${limits}</p>
      <p role="alert" class="grant-error" hidden></p>
    </div>
    <button type="button" slot="footer" class="ui-btn" data-close>취소</button>
    <button type="button" slot="footer" class="ui-btn is-primary" data-confirm>권한 검토</button>`;
    const picker = dialog.querySelector('[data-role]');
    picker.data = { options:roles, value:initial.role || grant.role || 'member', label:'부여할 역할', searchable:false };
    const email = dialog.querySelector('input[type=email]');
    const error = dialog.querySelector('.grant-error');
    if (email) {
      suggest();
      email.oninput = () => {
        email.removeAttribute('aria-invalid');
        error.hidden = true;
        const people = dialog.querySelector('[data-people]');
        if (people?.data?.value) people.data = { ...people.data, value:undefined };
      };
      email.onkeydown = e => { if (e.key === 'Enter' && !e.isComposing) dialog.querySelector('[data-confirm]').click(); };
    }
    picker.addEventListener('ui-change', () => { error.hidden = true; });
    dialog.querySelector('[data-close]').onclick = () => dialog.hide();
    dialog.querySelector('[data-confirm]').onclick = () => {
      const change = grantChange(roster, grant.email || email.value, picker.value, owner);
      if (change.error) {
        error.textContent = change.error;
        error.hidden = false;
        if (email && !mailbox(email.value)) {
          email.setAttribute('aria-invalid', 'true');
          email.focus();
        }
        return;
      }
      confirm(change, grant);
    };
    dialog.show();
    if (email) email.focus();
  }

  function suggest() {
    const people = dialog.querySelector('[data-people]');
    if (!people || !names.size) return;
    const existing = new Set(roster.grants.map(g => g.email));
    const choices = [...names].filter(([email]) => !existing.has(email) && email !== owner)
      .map(([email,name]) => ({ value:email, label:name || email, detail:name ? email : undefined }));
    if (!choices.length) return;
    const details = dialog.querySelector('details');
    details.hidden = false;
    people.data = { options:choices, label:'사용자', placeholder:'이름 또는 이메일 검색', searchable:true };
    people.addEventListener('ui-change', e => {
      const input = dialog.querySelector('input[type=email]');
      input.value = e.detail.value;
      input.removeAttribute('aria-invalid');
      dialog.querySelector('.grant-error').hidden = true;
      details.open = false;
      input.focus();
    });
  }

  function confirm({body, previous}, grant) {
    const { email, role } = body;
    const downgrade = previous === 'account_manager' && role === 'member';
    const action = !role ? '권한 회수' : previous ? '역할 변경' : '권한 부여';
    const detail = !role ? '이 사용자는 웹 콘솔에 접근할 수 없게 됩니다. 기존 클라이언트 키와 풀 배정은 유지됩니다.'
      : downgrade ? '이 사용자는 더 이상 구독과 풀을 관리할 수 없습니다. 팀 작업 목록은 계속 볼 수 있습니다.'
      : roles.find(r => r.value === role).detail;
    dialog.setAttribute('heading', action + ' 확인');
    dialog.innerHTML = `<div class="grant-form">
      <div class="grant-identity"><b>${esc(email)}</b><span>${roleName(previous)} → ${roleName(role)}</span></div>
      <p class="ui-notice" ${!role || downgrade ? 'data-tone="wait"' : ''}>${detail}</p>
      ${role ? `<p class="grant-hint">${limits} 클라이언트 키는 변경되지 않습니다.</p>` : ''}
      <p role="alert" class="grant-error" hidden></p>
      </div>
      <button type="button" slot="footer" class="ui-btn" data-back>${role ? '수정' : '취소'}</button>
      <button type="button" slot="footer" class="ui-btn is-primary ${!role ? 'is-danger' : ''}" data-commit>${action}</button>`;
    const back = dialog.querySelector('[data-back]'), save = dialog.querySelector('[data-commit]');
    back.onclick = () => role ? editor(grant, body) : dialog.hide();
    save.onclick = async () => {
      if (!current() || busy || !dialog.open) return;
      busy = save.disabled = back.disabled = true;
      save.textContent = '저장 중…';
      try {
        const result = await saveGrant(ctx, body);
        if (!current()) return;
        roster = result.roster;
        dialog.hide();
        notice.hidden = !result.conflict;
        if (result.conflict) notice.textContent = '다른 변경이 있어 최신 목록을 불러왔습니다. 역할을 확인한 뒤 다시 선택하세요.';
        else {
          if (role && !grant.email) search.value = '';
          if (role && role !== filter) filter = 'all';
          ctx.toast(role ? '접근 권한을 저장했습니다.' : '접근 권한을 회수했습니다.');
        }
        paint();
        const target = [...list.children].find(li => li.dataset.email === email);
        dialog.addEventListener('ui-closed', () => {
          if (!current()) return;
          if (result.conflict) notice.scrollIntoView({ block:'center' });
          (target?.querySelector('[data-change]') || add).focus({ preventScroll:result.conflict });
        }, { once:true });
      } catch (e) {
        if (!current()) return;
        const error = dialog.querySelector('.grant-error');
        error.hidden = false;
        error.textContent = e.status === 400 ? '이메일을 확인하세요. 관리자의 권한은 여기서 변경할 수 없습니다.'
          : '권한 변경을 확인하지 못했습니다. 창을 닫고 최신 목록을 다시 불러오세요.';
        back.disabled = false;
        save.textContent = action;
      } finally { busy = false; }
    };
    dialog.show();
    back.focus();
  }

  add.disabled = false;
  add.onclick = () => editor();
  search.oninput = paint;
  tabs.addEventListener('ui-change', e => { filter = e.detail.value; paint(); });
  list.onclick = event => {
    const button = event.target.closest('button');
    if (!button) return;
    const grant = roster.grants.find(g => g.email === button.closest('li').dataset.email);
    if (!grant || grant.email === owner) return;
    if (button.hasAttribute('data-revoke')) confirm(grantChange(roster, grant.email, null, owner), grant);
    else editor(grant);
  };
  dialog.addEventListener('ui-close', e => { if (busy) e.preventDefault(); });
  dialog.addEventListener('ui-closed', () => dialog.replaceChildren());
  paint();
  // Access management still works when the daemon or its key list is unavailable.
  ctx.get('/api/control').then(({keys}) => {
    if (!current()) return;
    for (const key of keys || []) {
      const email = mailbox(key.email);
      if (email && !names.has(email)) names.set(email, key.name === key.email ? '' : key.name);
    }
    if (names.size) { paint(); suggest(); }
  }).catch(() => {});
}
