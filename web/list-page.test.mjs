import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

const html = readFileSync(new URL('./list.html', import.meta.url), 'utf8');

test('the list page names a version of its script and styles, so that it never gets older ones', () => {
  assert.match(html, /<script type="module" src="\.\/list\.js\?v=\d+"><\/script>/);
  assert.match(html, /<link rel="stylesheet" href="\.\/style\.css\?v=\d+">/);
});
