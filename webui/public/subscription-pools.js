import { icon } from '/ui/icons.js';
import { back,button,esc,field,hint,item,option } from './subscription-editor.js';
import { accountLabel,assignment,liveKeys,localTime,members,modeName,loanDuration,loanEnd,namedPools,orderedPools,poolName,
  poolOptions,providers } from './subscription-model.js';

const byKey = (doc,id) => liveKeys(doc).find(k => k.id === id);
const poolConfig = (doc,pool) => doc.pools.find(p => p.name === pool);
const route = list => ['전용',...list,'공용'].map(esc).join(`<span class="su-arrow">${icon('chevron-right',{size:12})}</span>`);
const modeSelect = mode => field('계정 선택 방식',`<select class="ui-input" name="mode">
  ${option('','전역 설정 따르기',mode || '')}${option('default','기본 · 한도와 리셋 시각 고려',mode)}
  ${option('round-robin','순환 · 차례대로 사용',mode)}</select>`);
const modeHint = doc => hint('현재 전역 선택 방식은 ' + modeName(doc.select_params?.mode) + '입니다.');
const actions = label => back() + button('apply',label,'is-primary');

export function poolRows(page, named, query) {
  const {doc} = page;
  const q = query.trim().toLowerCase();
  const match = (...parts) => parts.join(' ').toLowerCase().includes(q);
  if (named) {
    const list = namedPools(doc).filter(name => match(name));
    if (!list.length) return `<div class="su-empty">${q ? '일치하는 풀이 없습니다.' : '여러 사용자가 함께 쓸 풀을 만들어 보세요.'}</div>`;
    return `<div class="su-list">
      <div class="su-line su-head su-named"><span>이름 있는 풀 · ${list.length}</span><span>배정된 구독</span><span>검색 대상</span><span>계정 선택</span></div>
      ${list.map(name => {
        const count = doc.keys.filter(k => (k.pools ?? doc.default_pools).includes(name)).length;
        return `<button type="button" class="su-line su-named" data-su="named" data-target="${esc(name)}">
          <span class="su-person">${icon('branch')}<strong>${esc(name)}</strong></span>
          <span>구독 ${members(doc,name).length}개</span><span>사용자 키 ${count}개</span>
          <span>${modeName(poolConfig(doc,name).mode)}</span><span class="su-chevron">${icon('chevron-right')}</span>
        </button>`;
      }).join('')}</div>`;
  }
  const keys = liveKeys(doc).filter(k => match(k.name,k.id,k.email,...(k.pools ?? doc.default_pools)));
  if (!keys.length) return `<div class="su-empty">${q ? '일치하는 사용자가 없습니다.' : '배정할 사용자 키가 없습니다. 데몬에서 클라이언트 키를 발급하면 여기에 표시됩니다.'}</div>`;
  return `<div class="su-list">
    <div class="su-line su-head su-user"><span>사용자 · ${keys.length}</span><span>전용 구독</span><span>풀 검색 순서</span><span>추가 풀</span></div>
    ${keys.map(k => `<button type="button" class="su-line su-user" data-su="key" data-target="${esc(k.id)}">
      <span class="su-person"><span class="su-avatar" aria-hidden="true">${esc(Array.from(k.name)[0])}</span>
        <span class="su-copy"><strong>${esc(k.name)}${k.suspended ? '<span class="su-suspended">키 정지</span>' : ''}</strong>
          <span class="su-meta">${esc(k.email || k.id)}</span></span></span>
      <span class="su-owned"><span>전용 </span>${members(doc,'key:'+k.id).length}개</span>
      <span class="su-route">${route(k.pools ?? doc.default_pools)}</span>
      <span class="su-method">${k.pools == null ? '공통 순서' : k.pools.length ? '직접 지정' : '추가 없음'}</span>
      <span class="su-chevron">${icon('chevron-right')}</span></button>`).join('')}</div>`;
}

export function createPools(page) {
  const {admin,edit} = page;
  const {drawer,open,close,review,commit,fieldOf} = edit;

  function assign(a,goBack,selected) {
    const doc = page.doc;
    let pool = selected ?? a.pool ?? 'shared';
    const options = poolOptions(doc);
    const initial = loanDuration(a);
    const start = a.pool_until ? new Date(a.pool_until*1000) : null;
    const local = start ? new Date(+start - start.getTimezoneOffset()*60000).toISOString().slice(0,19) : '';
    open('풀 배정',`${accountLabel(a,admin,window.X)}
      ${hint('현재 배정 · ' + poolName(doc,a.pool) + (loanEnd(a) ? ' · '+loanEnd(a) : ''))}
      <ui-resource-picker lang="ko"></ui-resource-picker>
      <div class="su-duration">
        ${field('배정 기간',`<select class="ui-input" name="duration">
          ${initial ? '' : '<option value="" selected disabled>배정 기간 선택</option>'}
          ${option('always','기한 없음',initial)}${option('reset','주간 리셋 1시간 전까지',initial)}
          ${option('date','종료 시각 지정',initial)}</select>`)}
        <div class="su-end" hidden>${field('종료 시각 · 내 기기 기준',`<input class="ui-input" type="datetime-local" step="1" name="until" value="${local}">`)}</div>
      </div>
      <p class="su-note" role="status"></p>`,
      back() + button('apply-assignment','배정 검토','is-primary'),{
        back:goBack,
        'apply-assignment':async () => {
          const value = pool === 'shared' ? 'always' : fieldOf('duration').value;
          if (!value) throw new Error('배정 기간을 선택하세요.');
          const input = fieldOf('until').value;
          // Reuse the exact instant if the wall time did not change (including
          // during a daylight-saving overlap or with a non-zero seconds field).
          const at = start && input === original ? a.pool_until : new Date(input).getTime()/1000;
          const until = value === 'date' ? at : value === 'reset' ? 'reset' : undefined;
          const body = assignment(doc,a.name,pool,until);
          if (until === 'reset') {
            const left = (a.seven_day?.resets_at || 0) - Date.now()/1000;
            if (left > 0 && left <= 3600) throw new Error('주간 리셋까지 1시간 이하로 남았습니다. 다른 종료 시각을 선택하세요.');
          }
          const target = options.find(o => o.value === pool);
          const name = poolName(doc,pool) + (pool.startsWith('key:') ? ' (' + target.detail + ')' : '');
          const duration = until === 'reset' ? '주간 리셋 1시간 전까지' : until ? localTime(until)+'까지' : '기한 없음';
          if (await review('풀 배정을 변경할까요?',`${a.name}\n${poolName(doc,a.pool)} → ${name}\n${duration}\n\n${description()}`,'배정 적용')) {
            await commit('pools/assign',body,'풀 배정을 변경했습니다.');
          }
        }
      });
    const original = fieldOf('until').value;
    const picker = drawer.querySelector('ui-resource-picker');
    picker.data = { label:'배정 대상', value:pool, options, searchable:true, placeholder:'사용자, 키 ID, 풀 이름 검색' };
    const description = () => {
      if (pool === 'shared') return '전용·임시 배정을 해제합니다. 일시정지 상태는 그대로 유지됩니다.';
      if (!fieldOf('duration').value) return '기존 배정 기간을 확인할 수 없습니다. 적용할 기간을 직접 선택하세요.';
      const note = pool.startsWith('key:') ? '이 사용자 키만 이 구독을 쓸 수 있습니다.' : '검색 순서에 이 풀이 포함된 사용자만 쓸 수 있습니다.';
      return note + (fieldOf('duration').value === 'always' ? '' : ' 배정이 끝나면 공용 풀에서 일시정지됩니다. 다시 쓰려면 재개하세요.');
    };
    function update() {
      drawer.querySelector('.su-duration').hidden = pool === 'shared';
      drawer.querySelector('[data-su="apply-assignment"]').disabled = pool !== 'shared' && !fieldOf('duration').value;
      drawer.querySelector('.su-end').hidden = fieldOf('duration').value !== 'date';
      drawer.querySelector('[role="status"]').textContent = description();
    }
    picker.addEventListener('ui-change',e => {pool = e.detail.value; update();});
    fieldOf('duration').onchange = update;
    update();
  }

  function chooseSubscription(pool,goBack) {
    const doc = page.doc;
    const options = doc.accounts.map(a => ({value:a.name,label:a.name,group:providers[a.type],
      detail:(a.paused ? '일시정지 · ' : '')+poolName(doc,a.pool)}));
    if (!options.length) {
      open('구독 배정',hint('연결된 구독이 없습니다. 먼저 구독을 연결한 다음 배정하세요.'),
        back()+button('connect','구독 추가','is-primary'),{back:goBack,connect:() => page.add()});
      return;
    }
    open(poolName(doc,pool) + ' · 구독 배정','<ui-resource-picker lang="ko"></ui-resource-picker>',
      actions('기간 선택'),{ back:goBack,apply:() => {
        const account = doc.accounts.find(a => a.name === picker.value);
        if (!account) throw new Error('배정할 구독을 선택하세요.');
        assign(account,() => chooseSubscription(pool,goBack),pool);
      } });
    const picker = drawer.querySelector('ui-resource-picker');
    picker.data = {label:'배정할 구독',options,searchable:true,placeholder:'구독 계정 검색'};
  }

  function order(key) {
    const doc = page.doc;
    const list = [...(key?.pools ?? doc.default_pools)];
    const names = namedPools(doc);
    const inherited = () => !!fieldOf('inherit')?.checked;
    const target = key ? key.name+' ('+key.id+')' : '공통 순서를 따르는 모든 사용자';
    function paint(focus) {
      const chosen = inherited() ? doc.default_pools : list;
      const remaining = names.filter(name => !chosen.includes(name));
      const mounted = drawer.querySelector('.su-ordered');
      mounted.innerHTML = `<p class="su-route" aria-live="polite">${route(chosen)}</p>
        ${inherited() ? '' : `<ol class="su-steps">${list.map((name,i) =>
          `<li><span>${esc(name)}</span>${[['up','위로','chevron-up',i===0],['down','아래로','chevron-down',i===list.length-1],['drop','빼기','minus',false]]
          .map(([id,label,symbol,disabled]) => `<button type="button" class="ui-icon-btn" aria-label="${esc(name)} ${label}" data-index="${i}" data-move="${id}"${disabled?' disabled':''}>${icon(symbol)}</button>`).join('')}</li>`).join('')}</ol>
          ${remaining.length ? `<div class="su-inline">
            <select class="ui-input" name="extra" aria-label="추가할 풀">${remaining.map(name => option(name,name)).join('')}</select>
            ${button('append','추가','','plus')}</div>` : ''}
          ${!names.length ? hint(admin ? '이름 있는 풀을 먼저 만들어 주세요.' : '추가할 풀이 없습니다. 관리자에게 풀 생성을 요청하세요.') : ''}`}`;
      if (focus) (mounted.querySelector(focus+':not(:disabled)') || mounted.querySelector('[data-move]:not(:disabled),select') || fieldOf('inherit'))?.focus();
    }
    open(key ? '사용자별 추가 풀' : '공통 추가 풀 순서',`<strong>${esc(target)}</strong>
      ${hint('전용 풀을 먼저 찾고, 사용할 수 있는 구독이 없으면 아래 순서대로 검색합니다. 마지막은 항상 공용 풀입니다.')}
      ${key ? `<label class="su-check"><input type="checkbox" name="inherit"${key.pools == null ? ' checked':''}>공통 순서 따르기</label>` : ''}
      <div class="su-ordered"></div>
      ${key ? hint('공통 순서를 끄고 목록을 비우면 전용 풀과 공용 풀만 사용합니다.') : ''}`,
      back()+button('apply-order','순서 검토','is-primary'),{
        back:key ? () => user(key.id) : close,
        append:() => { list.push(fieldOf('extra').value); paint('select'); },
        'apply-order':async () => {
          const body = orderedPools(doc,key?.id,inherited() ? null : list);
          const path = ['전용',...(body.pools ?? doc.default_pools),'공용'].join(' → ');
          if (await review('검색 순서를 저장할까요?',target+'\n'+(inherited() ? '공통 순서 따르기\n' : '')+path,'순서 저장')) {
            await commit(key ? 'keys/pools' : 'pools/default',body,'풀 검색 순서를 저장했습니다.',key ? () => user(key.id) : undefined);
          }
        }
      });
    if (key) fieldOf('inherit').onchange = () => paint();
    drawer.querySelector('.su-ordered').onclick = e => {
      const control = e.target.closest('button[data-move]');
      if (!control || edit.busy) return;
      const i = Number(control.dataset.index), op = control.dataset.move;
      const [name] = list.splice(i,1);
      const next = op === 'up' ? i-1 : i+1;
      if (op !== 'drop') list.splice(next,0,name);
      paint(`[data-index="${op === 'drop' ? Math.min(i,list.length-1) : next}"][data-move="${op}"]`);
    };
    paint();
  }

  function mode(pool,goBack) {
    if (!admin) return;
    const name = poolName(page.doc,pool);
    open('계정 선택 방식',`<strong>${esc(name)}</strong>${modeSelect(poolConfig(page.doc,pool)?.mode)}${modeHint(page.doc)}`,
      actions('변경 검토'),{back:goBack,apply:async () => {
        const mode = fieldOf('mode').value || null;
        if (await review('선택 방식을 변경할까요?',name+' ('+pool+')\n'+modeName(mode),'변경 적용')) {
          await commit('pools/mode',{pool,mode},'계정 선택 방식을 변경했습니다.',goBack);
        }
      }});
  }

  function create() {
    if (!admin) return;
    open('이름 있는 풀 추가',field('풀 이름','<input autofocus name="name" class="ui-input" maxlength="32" autocomplete="off" placeholder="team-a">') +
      hint('영문 소문자와 숫자, 단어 사이의 하이픈만 사용하세요. 최대 32자입니다.') + modeSelect(null) + modeHint(page.doc),
      button('cancel','취소')+button('create','풀 추가','is-primary'),{
        cancel:close,create:async () => {
          const name = fieldOf('name').value.trim(), mode = fieldOf('mode').value || null;
          if (!/^[a-z0-9]+(-[a-z0-9]+)*$/.test(name) || ['shared','global'].includes(name)) throw new Error('풀 이름을 확인하세요. shared와 global은 예약된 이름입니다.');
          if (namedPools(page.doc).includes(name)) throw new Error('같은 이름의 풀이 있습니다.');
          if (await review('풀을 추가할까요?',name+' · '+modeName(mode)+'\n구독 배정과 사용자별 순서 설정은 별도로 진행합니다.','풀 추가')) {
            await commit('pools',{name,mode},'풀을 추가했습니다.',() => named(name));
          }
        }});
  }

  function user(id) {
    const key = byKey(page.doc,id);
    if (!key) throw new Error('사용자 키를 찾지 못했습니다. 목록을 새로고침하세요.');
    details('key:'+id,key);
  }
  function named(pool) {
    if (admin && namedPools(page.doc).includes(pool)) details(pool);
  }
  function details(pool,key) {
    const doc = page.doc, name = poolName(doc,pool);
    const goBack = () => key ? user(key.id) : named(pool);
    const rows = members(doc,pool);
    const joined = doc.keys.filter(k => (k.pools ?? doc.default_pools).includes(pool));
    const referenced = !key && (rows.length || joined.length || doc.default_pools.includes(pool));
    open(key ? '사용자별 풀' : '이름 있는 풀',`
      <div class="su-copy"><strong class="su-name">${esc(name)}</strong>
        <span class="su-meta">${key ? esc([key.email,key.id,key.suspended && '키 정지'].filter(Boolean).join(' · ')) : '사용자 키 '+joined.length+'개에서 검색'}</span></div>
      <div class="su-group">
        ${key ? item('order','추가 풀 순서',(key.pools == null ? '공통 순서 · ' : '')+['전용',...(key.pools ?? doc.default_pools),'공용'].join(' → '),'list') : ''}
        ${admin ? item('mode','계정 선택 방식',modeName(poolConfig(doc,pool)?.mode),'settings') : ''}
      </div>
      <div class="su-inline"><strong>배정된 구독 ${rows.length}개</strong>${button('link','구독 배정','is-sm','plus')}</div>
      ${rows.length ? `<div class="su-group">${rows.map(a => `<button type="button" class="su-item" data-su="member" data-target="${esc(a.name)}">
        ${accountLabel(a,admin,window.X)}${icon('chevron-right')}</button>`).join('')}</div>` : hint('아직 배정된 구독이 없습니다.')}
      ${key ? hint('배정은 이 사용자의 클라이언트 키에 적용됩니다. 웹 접근 권한은 바뀌지 않습니다.') :
        hint('이 풀을 사용하려면 공통 순서나 사용자별 추가 풀에 포함하세요.')+
        (joined.length ? hint('검색 대상 · '+joined.map(k => k.name).join(', ')) : '') +
        (referenced ? hint('풀을 삭제하려면 먼저 배정된 구독과 검색 순서에서 이 풀을 빼세요.') : '')}`,
      !key && admin ? button('remove','풀 삭제','is-danger','trash') : button('done','닫기'),{
        done:close,link:() => chooseSubscription(pool,goBack),order:() => order(key),mode:() => mode(pool,goBack),
        member:el => page.account(el.dataset.target,goBack),
        remove:async () => {
          if (key || !admin || referenced) return;
          if (await review('풀을 삭제할까요?',name+' 풀의 선택 방식과 정의를 지웁니다.','풀 삭제',true)) {
            await commit('pools/remove',{name:pool,confirm:true},'풀을 삭제했습니다.');
          }
        }
      });
    if (referenced) drawer.querySelector('[data-su="remove"]').disabled = true;
  }

  return {assign,user,named,create,defaults:() => order(null)};
}
