export const X = window.X;
export const E = X.esc;
export const counts = v => Number.isFinite(v) ? v.toLocaleString('ko-KR') : '—';
export const money = (cost, incomplete, groupRate) => E(X.partialUsd(cost, incomplete, groupRate));
// Aggregate gaps can coexist with counters measured on other requests.
export const tokenCount = (count, missing) => missing ? (count > 0 ? `${counts(count)}+?` : '—') : counts(count);
export const stamp = ms => ms ? new Date(ms).toLocaleString('ko-KR') : '—';
export const modelLabel = row => X.mark(row.model, row.group) + E(row.model || '모델 미상');
export const empty = message => `<p class="an-empty">${E(message)}</p>`;
export const rate = v => Number.isFinite(v) ? v.toLocaleString('ko-KR', { maximumFractionDigits: 2 }) : '—';
export const option = (key, label, value) => `<option value="${E(key)}"${key === value ? ' selected' : ''}>${E(label)}</option>`;
export const dayLabel = day => new Date(day * 86400000).toISOString().slice(0, 10);
