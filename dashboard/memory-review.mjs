import { escapeHtml as esc } from './board-ui.mjs';

/* Actions offered for each state. Rejecting is always one click to undo. */
const ACTIONS = {
  pending: [['approved', 'Approve'], ['rejected', 'Reject']],
  approved: [['rejected', 'Reject'], ['pending', 'Undo approval']],
  rejected: [['pending', 'Restore'], ['approved', 'Approve']]
};

const time = value => value ? new Date(value).toLocaleString() : 'Time unknown';

export function renderMemoryHtml(memory, note = '') {
  const state = ACTIONS[memory.state] ? memory.state : 'pending';
  const buttons = ACTIONS[state].map(([next, label]) =>
    `<button class="btn btn--quiet" type="button" data-review="${next}">${label}</button>`).join('');
  const reviewed = memory.reviewed_at && state !== 'pending' ? ` · ${state} ${esc(time(memory.reviewed_at))}` : '';
  return `<article class="search-review" data-memory-id="${esc(memory.id)}">
    <div class="search-review__head">
      <p class="eyebrow">${esc(memory.author || 'Unknown author')} · ${esc(time(memory.recorded_at))}${reviewed}</p>
      <span class="review-label review-label--${state}">${state}</span>
    </div>
    <p class="search-review__feedback memory-text">${esc(memory.content)}${memory.truncated ? '…' : ''}</p>
    <div class="memory-actions">${buttons}<span class="panel__note" role="status">${esc(note)}</span></div>
  </article>`;
}

/* What to say after a decision that covered more than one stored copy. */
export function reviewNote(response) {
  const copies = (response.memory_ids || []).length;
  return copies > 1 ? `Applied to ${copies} memories with the same text` : '';
}
