import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

const html = readFileSync(new URL('./list.html', import.meta.url), 'utf8');

test('the list page names a version of its script and styles, so that it never gets older ones', () => {
  assert.match(html, /<script type="module" src="\.\/list\.js\?v=\d+"><\/script>/);
  assert.match(html, /<link rel="stylesheet" href="\.\/style\.css\?v=\d+">/);
});

test('why the items could not be read is between the pager and the items', () => {
  const places = [...html.matchAll(/id="((?:pager|problem|cards|table)-root)"/g)].map(([, id]) => id);
  assert.deepEqual(places, ['pager-root', 'problem-root', 'cards-root', 'table-root']);
});
