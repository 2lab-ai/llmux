import { icon } from '/ui/icons.js';
import '/ui/drawer.js';
import '/ui/dialog.js';
import '/ui/meter.js';
import '/ui/resource-picker.js';
import { verified } from './subscription-model.js';

export const esc = value => window.X.esc(value);
export const button = (action,label,style = '',symbol = '') =>
  `<button type="button" class="ui-btn ${style}" data-su="${action}">${symbol ? icon(symbol) : ''}${esc(label)}</button>`;
export const back = () => button('back','돌아가기','is-quiet','chevron-left');
export const option = (value,label,selected) =>
  `<option value="${esc(value)}"${selected === value ? ' selected' : ''}>${esc(label)}</option>`;
export const hint = copy => `<p class="su-note">${esc(copy)}</p>`;
export const field = (label,control) => `<label class="su-field"><span>${esc(label)}</span>${control}</label>`;
export const item = (act,label,detail,symbol,style = '') =>
  `<button type="button" class="su-item ${style}" data-su="${act}">
    ${icon(symbol)}<span class="su-copy"><strong>${esc(label)}</strong>${detail ? `<span class="su-meta">${esc(detail)}</span>` : ''}</span>
    ${icon('chevron-right')}</button>`;

export function editor(page) {
  const { root,ctx } = page;
  const drawer = document.createElement('ui-drawer');
  drawer.lang = 'ko';
  drawer.className = 'su-panel';
  drawer.setAttribute('mode','sheet');
  drawer.setAttribute('width','512');
  const dialog = document.createElement('ui-dialog');
  dialog.lang = 'ko';
  dialog.className = 'su-panel';
  dialog.setAttribute('size','sm');
  root.append(drawer,dialog);
  let handlers = {}, operation, dismiss, asking, original, cancellable = false, generation = 0;
  // A single drawer hosts many successive editors. An async response owns
  // only the exact generation from which it started, even across reopen.
  function owner() {
    const version = generation;
    return () => version === generation && page.alive();
  }
  const fieldOf = name => drawer.querySelector(`[name="${name}"]`);
  const showError = message => {
    const box = drawer.querySelector('[role="alert"]');
    if (!drawer.open || !box) return page.notice(message);
    box.textContent = message;
    box.hidden = false;
    box.focus();
  };
  function end() {
    generation++;
    operation = undefined;
    const fn = dismiss;
    dismiss = undefined;
    cancellable = false;
    drawer.querySelectorAll('input[type="password"]').forEach(el => { el.value = ''; });
    handlers = {};
    fn?.();
  }
  // The kit restores the trigger automatically. After a readback created new
  // rows, restore the same stable target (or the search field if it is gone).
  drawer.shadowRoot.addEventListener('close',() => {
    if (drawer.open || !page.alive()) return;
    drawer.replaceChildren();
    if (original?.isConnected) return;
    const next = [...root.querySelectorAll('button[data-su]')].find(el =>
      el.dataset.su === original?.dataset.su && el.dataset.target === original?.dataset.target);
    (next || root.querySelector('[type="search"], .subnav [aria-current]'))?.focus({preventScroll:true});
  },true);
  drawer.addEventListener('ui-close',e => {
    if ((operation && !cancellable) || asking) e.preventDefault();
    else end();
  });
  function close() {
    end();
    drawer.hide();
  }
  function dispose() {
    asking?.(false);
    end();
    dialog.remove();
    drawer.remove();
  }

  function open(title,content,actions,events,onDismiss,allowCancel = !!onDismiss) {
    if (!page.alive()) return;
    generation++;
    const alreadyOpen = drawer.open;
    if (!alreadyOpen) original = document.activeElement;
    handlers = events;
    dismiss = onDismiss;
    cancellable = allowCancel;
    drawer.setAttribute('heading',title);
    drawer.innerHTML = `<div class="su-editor" tabindex="-1">${content}</div>
      <div slot="footer" class="su-footer">
        <div class="su-warning" tabindex="-1" role="alert" hidden></div>
        <div class="su-footer-actions">${actions}</div>
      </div>`;
    if (alreadyOpen) {
      const field = drawer.querySelector('[autofocus]') || drawer.querySelector('.su-editor');
      field.focus({preventScroll:true});
      drawer.querySelector('.su-editor').scrollIntoView({block:'start'});
    } else drawer.show();
  }

  // Only lock the controls that belong to this operation. A successful
  // readback can replace the whole editor before the caller's finally runs.
  function progress(text) {
    const task = operation;
    if (!task?.owns() || cancellable || asking) return;
    if (task.status) {
      task.status.textContent = text;
      return;
    }
    const host = drawer.open ? drawer : root.querySelector('.su-page');
    const controls = [...host.querySelectorAll('button:enabled, input:enabled, select:enabled')];
    const picker = host.querySelector('ui-resource-picker:not([inert])');
    const focus = document.activeElement;
    const box = document.createElement('div');
    box.className = 'su-progress';
    box.tabIndex = -1;
    box.setAttribute('role','status');
    box.innerHTML = '<span class="ui-spinner is-sm is-current" aria-hidden="true"></span><span></span>';
    if (drawer.open) host.querySelector('.su-footer').prepend(box);
    else host.querySelector('.su-tools').after(box);
    task.status = box.lastElementChild;
    task.status.textContent = text;
    if (controls.includes(focus) || focus === picker) box.focus({preventScroll:true});
    for (const control of controls) control.disabled = true;
    if (picker) picker.inert = true;
    task.clear = () => {
      for (const control of controls) control.disabled = false;
      if (picker) picker.inert = false;
      if (document.activeElement === box && focus?.isConnected && task.owns()) focus.focus({preventScroll:true});
      box.remove();
    };
  }

  function review(title,detail,label,danger = false) {
    if (!page.alive() || asking) return Promise.resolve(false);
    dialog.setAttribute('heading',title);
    dialog.innerHTML = `<p class="su-review">${esc(detail)}</p>
      <button slot="footer" type="button" class="ui-btn" data-su="cancel" autofocus>취소</button>
      <button slot="footer" type="button" class="ui-btn is-primary${danger ? ' is-danger' : ''}" data-su="confirm">${esc(label)}</button>`;
    return new Promise(resolve => {
      let accepted = false;
      asking = resolve;
      dialog.onclick = e => {
        const action = e.target.closest('[data-su]')?.dataset.su;
        if (!action || !dialog.open) return;
        accepted = action === 'confirm';
        dialog.hide();
      };
      dialog.addEventListener('ui-closed',() => {
        asking = undefined;
        dialog.replaceChildren();
        if (accepted) progress('변경 중…');
        resolve(accepted && page.alive());
      },{once:true});
      dialog.show();
      // Slotted buttons may become focusable only after the kit opens.
      requestAnimationFrame(() => {
        if (asking === resolve && dialog.open && document.activeElement === dialog &&
            dialog.shadowRoot.activeElement?.getAttribute('part') === 'panel') {
          dialog.querySelector('[autofocus]')?.focus({preventScroll:true});
        }
      });
    });
  }

  async function run(fn,trigger) {
    if (operation || !page.alive()) return;
    const owns = owner();
    const task = operation = {owns};
    trigger?.setAttribute('aria-busy','true');
    const alert = drawer.querySelector('[role="alert"]');
    if (alert) alert.hidden = true;
    try {
      const result = fn();
      if (result?.then && !task.status) progress('조회 중…');
      await result;
    } catch (err) {
      if (!owns()) return;
      const message = err.message || '작업 결과를 확인하지 못했습니다.';
      if (err.body?.code === 'stale' || err.body?.code === 'unknown_account') {
        close();
        page.notice(message);
        await page.reload().catch(() => page.notice('새로고침 후 대상을 다시 선택하세요.'));
      } else showError(message);
    } finally {
      trigger?.removeAttribute('aria-busy');
      task.clear?.();
      if (operation === task) operation = undefined;
    }
  }
  drawer.addEventListener('click',e => {
    const trigger = e.target.closest('[data-su]');
    if (!trigger) return;
    if (operation && cancellable && !asking && trigger.dataset.su === 'cancel') return close();
    const fn = handlers[trigger.dataset.su];
    if (typeof fn === 'function') run(() => fn(trigger),trigger);
  });

  async function commit(action,body,success,after) {
    if (!page.alive()) return;
    progress('변경 중…');
    if (['pause-account','remove-account','pools/assign'].includes(action)) {
      const selected = page.doc.accounts.find(row => row.name === (body.account ?? body.name));
      if (selected?.revision) body = {...body,expected_revision:selected.revision};
    }
    const reply = await page.post(action,body);
    if (!page.alive()) return;
    progress('적용 확인 중…');
    let valid = false;
    try {
      if (await page.reload()) valid = verified(action,body,reply,page.doc);
    } catch { /* Present uncertain readback separately from a rejected write. */ }
    if (!page.alive()) return;
    if (!valid) {
      close();
      page.notice('변경 결과와 현재 상태가 일치하는지 확인하지 못했습니다. 새로고침 후 확인하세요.');
      return;
    }
    if (after) after(reply);
    else close();
    ctx.toast(success);
    if (reply.refresh_warning) page.notice(reply.refresh_warning);
    if (reply.entry?.until_source === 'reset' && page.doc.accounts.find(a => a.name === body.account)?.pool_until == null) {
      page.notice('배정되었습니다. 주간 리셋 시각이 확인되면 종료 시각이 정해집니다.',true);
    }
  }

  return {drawer,fieldOf,open,close,run,review,commit,showError,dispose,owner,get busy(){return !!operation}};
}
