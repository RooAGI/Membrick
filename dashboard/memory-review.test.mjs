import assert from 'node:assert/strict';
import test from 'node:test';
import { renderMemoryHtml, reviewNote } from './memory-review.mjs';

const memory = { id: 'm"1', state: 'pending', author: 'user', content: '<img src=x onerror=alert(1)>', recorded_at: '2026-12-01T10:00:00Z' };

test('stored text and ids cannot inject markup', () => {
  const html = renderMemoryHtml(memory);
  assert.ok(!html.includes('<img'));
  assert.ok(html.includes('data-memory-id="m&quot;1"'));
});

test('each state offers the other two', () => {
  const offered = state => [...renderMemoryHtml({ ...memory, state }).matchAll(/data-review="(\w+)"/g)].map(match => match[1]).sort();
  assert.deepEqual(offered('pending'), ['approved', 'rejected']);
  assert.deepEqual(offered('approved'), ['pending', 'rejected']);
  assert.deepEqual(offered('rejected'), ['approved', 'pending']);
});

test('a decision covering several copies says so', () => {
  assert.equal(reviewNote({ memory_ids: ['a'] }), '');
  assert.match(reviewNote({ memory_ids: ['a', 'b'] }), /2 memories/);
});
