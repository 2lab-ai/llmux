// A grant is attached to one immutable client ID. No key material is needed.
const roles = [
  { value:'default', label:'모델 호출', detail:'모델을 호출할 수 있습니다. 구독은 관리할 수 없습니다.' },
  { value:'account_manager', label:'계정 관리자', detail:'모델 호출 외에 원격 Islands에서 구독을 연결·일시정지·재개·제거하고 사용자에게 배정할 수 있습니다.' }
];
const label = value => roles.find(r => r.value === value)?.label || (value === 'admin' ? '관리자' : '권한 미확인');
const editable = key => key.role === 'account_manager' || (key.role === 'default' && !key.suspended);

export function renderKeyRoles(ctx, root, data, current) {
  const { esc } = window.X;
  const panel = root.querySelector('.cfg-content');
  const reload = root.querySelector('[data-reload]');
  const endpoint = location.protocol === 'https:' ? location.hostname : null;
  let filter = 'all', busy = false;
  panel.innerHTML = `<div class="key-intro">
      <div><h2>Islands 원격 관리</h2>
        <p>같은 이메일로 발급한 키도 각각 권한을 지정합니다. 웹 로그인 권한은 바뀌지 않습니다.</p></div>
      <button class="ui-btn" type="button" data-help>다른 Mac에서 연결</button>
    </div>
    <div class="grant-tools">
      <input class="ui-input" type="search" placeholder="이름, 이메일, 키 ID 검색" aria-label="이름, 이메일, 키 ID 검색">
      <ui-segmented lang="ko"></ui-segmented>
    </div>
    <div role="alert" class="ui-notice grant-notice" hidden></div>
    <div class="grant-list"><div class="grant-heading"><h2>발급된 키 <span></span></h2></div>
      <ul></ul><p class="grant-empty" hidden></p></div>
    <p class="grant-hint key-footnote">기존 관리자 키는 전체 권한이 있어 여기서 변경할 수 없습니다. 사용 중인 키의 권한을 바꿔도 키 값과 사용 기록은 유지됩니다.</p>
    <ui-dialog lang="ko" class="grant-dialog" size-phone="sheet"></ui-dialog>`;
  const find = selector => panel.querySelector(selector);
  const list = find('ul'), query = find('input'), segment = find('ui-segmented');
  const dialog = find('ui-dialog'), notice = find('[role=alert]');
  const byId = id => data.keys.find(k => k.id === id);
  const identity = key => `<div class="grant-identity"><b>${esc(key.name)}</b>
    <span>${key.email ? esc(key.email) + ' · ' : ''}<code>${esc(key.id)}</code>${key.suspended ? ' · 정지됨' : ''}</span></div>`;
  const filters = [{value:'all',label:'전체'},...roles.map(({value,label})=>({value,label}))];
  function paint() {
    const search = query.value.trim().normalize().toLowerCase();
    const keys = data.keys.filter(k => (filter === 'all' || filter === k.role) &&
      (!search || [k.id,k.name,k.email].some(v => v?.normalize().toLowerCase().includes(search))));
    segment.data = {options:filters,label:'키 권한 필터',value:filter};
    find('.grant-heading span').textContent = keys.length+'개';
    list.innerHTML = keys.map(k => `<li data-id="${esc(k.id)}">${identity(k)}
      <span class="grant-role" data-kind="${esc(k.role)}">${label(k.role)}</span>
      <div class="grant-actions">${data.account_management && editable(k)
        ? `<button type="button" class="ui-btn" aria-label="${esc(k.name)} · ${esc(k.id)} 권한 변경" data-change>권한 변경</button>`
        : `<span class="grant-hint">${k.role === 'admin' ? '관리자 전용' : k.suspended ? '정지 중' : '변경 불가'}</span>`}</div></li>`).join('');
    find('.grant-empty').hidden = !!keys.length;
    find('.grant-empty').textContent = data.keys.length ? '일치하는 키가 없습니다.' : '발급된 키가 없습니다. llmux key new 명령으로 키를 발급하세요.';
    if (!data.account_management) {
      notice.hidden = false;
      notice.textContent = '이 데몬은 키별 권한을 지원하지 않습니다. 데몬을 업데이트한 뒤 다시 시도하세요.';
    }
  }
  query.oninput = paint;
  segment.addEventListener('ui-change', e => { filter = e.detail.value; paint(); });
  find('[data-help]').onclick = () => {
    dialog.setAttribute('heading','Islands 연결 방법');
    dialog.innerHTML = `<div class="grant-form">
      <div><b>1. 연결할 키 선택</b><p class="grant-hint">이 목록에서 해당 키에 계정 관리자 권한을 부여하세요. 키 ID는 비밀 키와 다릅니다.</p></div>
      <div><b>2. 다른 Mac의 Islands 열기</b><p class="grant-hint">최신 Islands의 Connection settings에서 HTTPS 호스트와 포트, 발급 당시 보관한 키 값을 입력하세요.</p></div>
      ${endpoint ? `<dl class="ui-dl"><div><dt>호스트</dt><dd>${esc(endpoint)}</dd></div><div><dt>포트</dt><dd>${esc(location.port || '443')}</dd></div></dl>`
        : '<p class="grant-hint">다른 Mac에서는 HTTPS 주소를 사용하세요. 로컬호스트는 원격 주소로 쓸 수 없습니다.</p>'}
      <div><b>3. 구독 관리</b><p class="grant-hint">Usage에서 계정을 추가하거나 구독을 우클릭해 배정, 일시정지, 제거를 실행하세요. 요청 내용과 관리자 설정은 열리지 않습니다.</p></div>
    </div><button type="button" slot="footer" class="ui-btn is-primary">닫기</button>`;
    dialog.querySelector('button').onclick=()=>dialog.hide();
    dialog.show();
  };
  function edit(key) {
    if (!editable(key) || !current() || busy || !data.account_management) return;
    dialog.setAttribute('heading','API 키 권한 변경');
    dialog.innerHTML = `<div class="grant-form">
      ${identity(key)}
      <ui-resource-picker lang="ko"></ui-resource-picker>
      <p class="grant-hint">이 키를 보유한 모든 기기에 즉시 적용됩니다. 요청 상세 열람과 다른 키의 권한 변경은 허용되지 않습니다.</p>
      <p class="ui-notice" data-tone="wait" role="status" hidden></p>
      <p class="grant-error" role="alert" hidden></p></div>
      <button type="button" slot="footer" class="ui-btn" data-close>취소</button>
      <button type="button" slot="footer" class="ui-btn is-primary" data-save disabled>권한 적용</button>`;
    const picker=dialog.querySelector('ui-resource-picker'), save=dialog.querySelector('[data-save]');
    const cancel=dialog.querySelector('[data-close]'), summary=dialog.querySelector('[role=status]');
    const error=dialog.querySelector('[role=alert]');
    picker.data={label:'이 키로 할 수 있는 일',value:key.role,searchable:false,options:roles};
    picker.addEventListener('ui-change',e=>{
      save.disabled = e.detail.value === key.role || busy;
      summary.hidden = save.disabled;
      const promote = e.detail.value === 'account_manager';
      summary.textContent=promote?'이 키로 다른 사용자가 쓰는 구독도 제거할 수 있습니다. 신뢰하는 기기인지 확인하세요.'
        :'이 키의 구독 관리 권한을 회수합니다. 모델 호출은 유지됩니다.';
      save.textContent=promote?'계정 관리 허용':'계정 관리 회수';
    });
    cancel.onclick=()=>dialog.hide();
    save.onclick=async()=>{
      if(busy || !current() || !dialog.open || picker.value===key.role) return;
      const body={id:key.id,role:picker.value,expected_role:key.role};
      busy=save.disabled=cancel.disabled=reload.disabled=true;
      picker.inert=true;
      save.textContent='확인 중…';
      try{
        const ack=await ctx.post('/api/control/keys/role',body);
        if(!current())return;
        const next=await ctx.get('/api/control');
        if(!current())return;
        if(ack.ok!==true || ack.id!==body.id || ack.role!==body.role ||
          next.keys.find(k=>k.id===body.id)?.role!==body.role)throw new Error('권한을 다시 확인하세요.');
        data=next;
        if(filter!==body.role) filter='all';
        notice.hidden=true;
        paint();
        dialog.addEventListener('ui-closed',()=>{
          if(current()) (Array.from(list.children).find(row=>row.dataset.id===body.id)?.querySelector('button') || query).focus();
        },{once:true});
        dialog.hide();
        ctx.toast(key.name+' · '+label(body.role)+' 권한을 적용했습니다.');
      }catch(e){
        if(!current())return;
        error.textContent=e.status===409?'키 상태가 바뀌었습니다. 닫고 새로고침한 뒤 다시 선택하세요.'
          :'변경 결과를 확인할 수 없습니다. 닫고 새로고침해 현재 권한을 확인하세요.';
        error.hidden=false;
        save.hidden=true;
        cancel.textContent='닫기';
      }finally{busy=cancel.disabled=reload.disabled=false;}
    };
    dialog.show();
  }
  dialog.addEventListener('ui-close',e=>{ if(busy)e.preventDefault(); });
  list.onclick=e=>{const row=e.target.closest('[data-change]')?.closest('li');if(row){const k=byId(row.dataset.id);if(k)edit(k)}};
  paint();
}
