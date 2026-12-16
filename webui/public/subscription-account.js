import { accountLabel,accountStatus,gauge,limits,loanEnd,localTime,outcomes,poolName,refreshFailures,
  resetTime,subscription,usableCredits,quotaValue } from './subscription-model.js';
import { back,button,esc,field,hint,item,option } from './subscription-editor.js';

const percent = value => value == null ? '' : String(Number((value*100).toFixed(8)));
const time = ms => localTime(ms/1000);
const kv = (label,value) => `<dt>${esc(label)}</dt><dd>${esc(value ?? '—')}</dd>`;
const creditName = c => c.title || c.id || (c.reset_type === 'claude_rate_limits' ? 'Claude 리셋' : 'Codex 리셋');

function diagnostics(a) {
  const X = window.X;
  const history = (a.auth_history || []).map(event => `<li>
    <strong>${esc([event.source,event.outcome,event.http_status].filter(Boolean).join(' · '))}</strong>
    <span>${time(event.at_ms)}${event.count > 1 ? ' · '+event.count+'회' : ''}</span>
    <div>${esc([event.reason,event.effect].filter(Boolean).join(' · '))}</div>
    ${event.retry_at_ms ? '다음 시도 '+time(event.retry_at_ms) : ''}</li>`).join('');
  const warn = (a.login_expires_at_ms - Date.now()) / 1000 < X.LOGIN_EXPIRY_WARN_S;
  const [,label] = X.accountState(a,{seven_day_max:1});
  return `${a.blocked ? hint('선택 제한 · '+a.blocked) : ''}
    ${!a.healthy ? hint(label) : warn ? hint('로그인 만료 · '+time(a.login_expires_at_ms)+' · 다시 로그인하세요.') : ''}
    <details class="su-details"><summary>사용량과 인증 이력</summary>
      <dl class="su-data">${kv('처리 중',a.in_flight)}${kv('요청 / 오류',X.n(a.session?.requests)+' / '+X.n(a.session?.errors))}
        ${kv('입력 / 출력 토큰',X.n(a.session?.tokens_in)+' / '+X.n(a.session?.tokens_out))}
        ${kv('데몬 시작 후 요청',X.n(a.totals?.requests))}${kv('사용량 확인',time(a.seven_day?.fetched_at_ms))}
        ${kv('최근 인증 갱신',time(a.last_refresh_ms))}${kv('토큰 만료',time(a.token_expires_at_ms))}
        ${kv('로그인 만료',time(a.login_expires_at_ms))}${kv('최근 리셋',time(a.usage_control?.last_reset_ms))}
      </dl>
      ${a.usage_control?.last_error ? hint(time(a.usage_control.last_error_ms)+' · '+a.usage_control.last_error) : ''}
      ${history ? `<ol class="su-events">${history}</ol>` : hint('기록된 인증 이력이 없습니다.')}
    </details>`;
}

export function createAccount(page,receipts) {
  const {admin,edit} = page;
  const {drawer,open,close,review,commit,fieldOf} = edit;
  async function refresh(name,show) {
    if (!admin) return;
    const reply = await page.post('refresh-usage',name ? {account:name} : {});
    const failures = refreshFailures(reply);
    if (!await page.reload()) return;
    if (show) show();
    if (failures.length) edit.showError('사용량 갱신 실패 · '+failures.join(', '));
    else page.ctx.toast(`구독 ${reply.results.length}개의 사용량을 갱신했습니다.`);
  }

  function changeLimits(a,show) {
    const input = (label,name,key) => {
      const global = percent(page.doc.select_params?.[key]);
      return field(label+' (%)',`<input type="number" name="${name}" class="ui-input" inputmode="decimal" min="0" max="100" step="any"
        value="${percent(a.limits?.[key])}" placeholder="전역 설정${global ? ' · '+global+'%' : ''}">`);
    };
    open('계정별 사용 한도',`${accountLabel(a,true,window.X)}
      ${input('7일 전체','week','seven_day_max')}${input('Fable 주간','fable','fable_weekly_max')}
      ${hint('비워 둔 항목은 전역 설정을 따릅니다. 1은 1%, 100은 100%입니다.')}${button('inherit','두 한도 모두 전역 설정 따르기','is-quiet')}`,
      back()+button('apply-limits','한도 검토','is-primary'),{
        back:show,inherit:() => { fieldOf('week').value = ''; fieldOf('fable').value = ''; },
        'apply-limits':async () => {
          const week = fieldOf('week'), fable = fieldOf('fable');
          if (!week.reportValidity() || !fable.reportValidity()) return;
          const body = limits(a.name,week.value,fable.value);
          const label = n => n == null ? '전역 설정' : percent(n)+'%';
          const warnings = [];
          if (body.seven_day_max === 0) warnings.push('7일 사용률이 0%를 초과하면 선택이 제한됩니다.');
          if (body.fable_weekly_max === 0) warnings.push('유효한 Fable 사용 기록이 있으면 사용률이 0%여도 Fable 요청에 선택되지 않습니다. 기록이 없거나 만료된 계정은 선택될 수 있습니다.');
          const zero = warnings.length > 0;
          if (zero) warnings.push('요청을 완전히 막으려면 구독을 일시정지하세요.');
          const message = `${a.name}\n7일 전체 · ${label(body.seven_day_max)}\nFable 주간 · ${label(body.fable_weekly_max)}` +
            (zero ? '\n\n'+warnings.join('\n') : '');
          if (await review('사용 한도를 적용할까요?',message,'한도 적용',zero)) await commit('account-limits',body,'사용 한도를 변경했습니다.',show);
        }
      });
  }

  async function credits(a,show) {
    const data = await page.post('reset-credits',{account:a.name});
    if (!page.alive()) return;
    if (data?.account !== a.name || !Array.isArray(data.credits)) throw new Error('크레딧을 확인하지 못했습니다.');
    const valid = usableCredits(data);
    const retry = receipts.pending(data);
    const allowed = retry || valid.length;
    const warning = data.applicability_warning || (data.applicable_available_count === 0 && '지금 적용 가능한 크레딧이 0개입니다. 리셋이 적용되지 않을 수 있습니다.');
    const list = data.credits.map(c => `<li>${esc(creditName(c))}
      <span>${esc(c.status === 'available' ? '보유' : c.status || '상태 미확인')}${c.expires_at ? ' · '+time(Date.parse(c.expires_at))+' 만료' : ''}</span>
      ${c.description ? hint(c.description) : ''}</li>`).join('');
    const choices = valid.filter(c => c.id && /^[A-Za-z0-9_.:-]+$/.test(c.id));
    const label = retry ? '같은 요청으로 재시도' : '크레딧 사용';
    open('리셋 크레딧',`${accountLabel(a,true,window.X)}
      <dl class="su-data">${kv('보유',data.available_count)}${kv('지금 적용 가능',data.applicable_available_count)}
        ${data.eligibility?.ineligible_reason ? kv('제한 사유',data.eligibility.ineligible_reason) : ''}</dl>
      ${retry ? '<p class="su-warning">이전 요청이 미확정입니다. 같은 요청으로만 다시 시도할 수 있습니다.</p>' : ''}
      ${warning ? `<p class="su-warning">${esc(warning)}</p>` : ''}
      ${list ? `<ul class="su-events">${list}</ul>` : ''}
      ${!retry && choices.length ? field('사용할 크레딧',`<select class="ui-input" name="credit">
        ${option('','자동 선택 · 만료 임박 순')}${choices.map(c => option(c.id,creditName(c))).join('')}</select>`) : ''}
      ${allowed ? '' : hint('지금 사용할 수 있는 리셋 크레딧이 없습니다.')}`,
      back()+button('reread','다시 조회')+(allowed ? button('consume',label,'is-primary') : ''),{
        back:show,reread:() => credits(a,show),
        consume:async () => {
          const credit = retry ? undefined : fieldOf('credit')?.value;
          const summary = retry ? '새 크레딧을 선택하지 않고 이전 요청을 다시 보냅니다.' :
            (fieldOf('credit')?.selectedOptions[0]?.textContent || '자동 선택')+'\n리셋 크레딧 1개를 사용합니다. 사용 후에는 되돌릴 수 없습니다.';
          if (!await review(label+' 요청을 보낼까요?',a.name+'\n'+summary+(warning ? '\n'+warning : ''),label,true)) return;
          let result;
          try {
            result = await receipts.consume(data,credit,body => page.post('reset-credits/consume',body));
          } catch (err) {
            if (!page.alive()) return;
            const next = receipts.pending({account:a.name})
              ? '크레딧을 다시 조회한 뒤 기존 요청으로 재시도하세요. 창을 닫아도 미확정 요청은 취소되지 않습니다.'
              : '크레딧을 사용하지 않았습니다. 목록을 다시 조회한 뒤 사용할 크레딧을 선택하세요.';
            open('리셋 결과 확인',`<strong>${esc(a.name)}</strong>${hint(err.message)}${hint(next)}`,
              back()+button('reread','다시 조회','is-primary'),{back:show,reread:() => credits(a,show)});
            return;
          }
          if (!page.alive()) return;
          const read = await page.reload().catch(() => false);
          if (!page.alive()) return;
          const alerts = [result.refresh_warning,result.applicability_warning,
            result.usage_control?.pending_request_id && '아직 처리 결과가 확정되지 않았습니다.',!read && '계정 목록을 새로고침하지 못했습니다.'].filter(Boolean);
          open('리셋 결과',`<strong>${esc(outcomes[result.outcome])}</strong>${hint(a.name)}
            <dl class="su-data">${kv('리셋된 한도',result.windows_reset)}${kv('남은 크레딧',result.usage_control?.available_resets)}</dl>
            ${alerts.map(hint).join('')}`,button('done','닫기')+button('reread','다시 조회'),{done:close,reread:() => credits(a,show)});
        }
      });
  }

  function account(name,goBack) {
    const doc = page.doc;
    const a = doc.accounts.find(row => row.name === name);
    if (!a || (!admin && !subscription(a.type))) throw new Error('구독을 찾지 못했습니다. 목록을 새로고침하세요.');
    const show = () => account(name,goBack);
    const [tone,state] = accountStatus(a,doc);
    const pause = a.paused ? '재개' : '일시정지';
    const q = page.options.quota;
    const quota = (label,w) => quotaValue(w,q) == null && !w?.resets_at
      ? hint(subscription(a.type) ? label+' 사용량 미수집' : label+' 사용량 미제공')
      : `<div class="su-reading"><span>${esc(label)} ${q === 'used' ? '사용량' : '잔량'}</span>
      ${gauge(w,q,esc(label))}<span class="su-meta">${w?.resets_at ? resetTime(w.resets_at,page.options.reset) : '리셋 미정'}</span></div>`;
    const canReset = ['oauth','codex'].includes(a.type);
    if (admin && a.usage_control?.pending_request_id) receipts.pending({...a.usage_control,account:name});
    const resetInfo = receipts.pending({account:name}) ? '미확정 요청 있음' :
      a.usage_control?.available_resets != null ? '보유 '+a.usage_control.available_resets+'개' : '보유량 확인';
    const other = admin ? (a.scoped_limits || []).filter(w => !/fable/i.test(w.scope_label)) : [];
    open('구독 관리',`<div class="su-inline su-identity">${accountLabel(a,admin,window.X)}
        <span class="su-state" data-tone="${tone}">${state}</span></div>
      <div class="su-readings">${quota('7일',a.seven_day)}${a.fable_weekly ? quota('Fable',a.fable_weekly) : ''}
        ${other.map(w => quota(w.scope_label,w)).join('')}</div>
      ${a.cooldown_until ? hint('대기 종료 · '+localTime(a.cooldown_until)) : ''}
      <div class="su-group">
        ${item('assign','풀 배정',poolName(doc,a.pool)+(loanEnd(a) ? ' · '+loanEnd(a) : ''),'branch')}
        ${item('pause',pause,a.paused ? '다시 선택할 수 있도록 허용' : '배정은 유지하고 새 요청 중지',a.paused ? 'play':'pause')}
        ${a.type !== 'apikey' ? item('relogin','다시 로그인','공급자 계정 인증','shield') : ''}
      </div>
      ${admin ? `<div class="su-group">
        ${item('switch','지금 사용','현재 풀에서 최대 5분간 우선 선택','target')}
        ${item('limits','사용 한도','7일 전체와 Fable 한도 설정','settings')}
        ${subscription(a.type) ? item('refresh-one','사용량 갱신','이 구독만 다시 조회','refresh') : ''}
        ${canReset ? item('credits','리셋 크레딧',resetInfo,'undo') : ''}
      </div>${diagnostics(a)}` : ''}`,
      (goBack ? back() : '')+button('remove','구독 제거','is-danger','trash'),{
        back:goBack,
        assign:() => page.pools.assign(a,show),
        relogin:() => page.add(a.type,show),
        pause:async () => {
          if (await review('구독을 '+pause+'할까요?',name+'\n'+(a.paused ? '현재 배정된 풀에서 다시 사용할 수 있습니다.' :
            '새 요청을 받지 않고 풀 배정과 사용 한도를 유지합니다.'),pause)) {
            await commit('pause-account',{account:name,paused:!a.paused},'구독을 '+pause+'했습니다.',show);
          }
        },
        remove:async () => {
          const impact = '연결과 풀 배정, 일시정지 상태, 계정별 한도가 함께 삭제됩니다. 공급자 구독과 결제는 유지됩니다.';
          if (await review('구독 연결을 제거할까요?',name+'\n\n'+impact,'구독 제거',true)) {
            await commit('remove-account',{name,confirm:true},'구독 연결을 제거했습니다.');
          }
        },
        ...(admin ? {
          switch:async () => {
            if (a.paused) throw new Error('일시정지를 해제한 후 선택하세요.');
            if (await review('이 구독을 지금 사용할까요?',name+'\n같은 공급자와 풀에서 최대 5분간 우선 사용합니다. 한도에 도달하면 자동으로 전환됩니다.','지금 사용')) {
              await commit('switch',{account:name},'수동 선택을 적용했습니다.',show);
            }
          },
          limits:() => changeLimits(a,show),
          'refresh-one':() => refresh(name,show),
          credits:() => credits(a,show)
        } : {})
      });
  }
  return {account,refresh};
}
