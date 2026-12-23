import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { ADMIN_SETTINGS } from './admin-settings-index.js';

const html = readFileSync(new URL('./sharing.html', import.meta.url), 'utf8');

const PANELS = {
  general: ['settings', 'regional', 'microsoft-signin'],
  safety: ['files', 'scanner'],
  storage: ['s3', 'shares', 'm365'],
  navigation: ['global'],
};

test('organisation_settings_has_four_tabs_each_controlling_a_panel', () => {
  for (const name of Object.keys(PANELS)) {
    assert.match(html, new RegExp(`role="tab" id="tab-${name}"[^>]*aria-controls="panel-${name}"`));
    assert.match(html, new RegExp(`role="tabpanel" id="panel-${name}" aria-labelledby="tab-${name}"`));
  }
  assert.equal((html.match(/role="tab"/g) ?? []).length, 4);
  assert.equal((html.match(/role="tabpanel"/g) ?? []).length, 4);
  assert.equal((html.match(/role="tab"[^>]*tabindex="0"/g) ?? []).length, 1, 'one tab is in the tab order');
});

test('every_settings_section_sits_in_its_panel', () => {
  const starts = Object.keys(PANELS).map((name) => [name, html.indexOf(`id="panel-${name}"`)]);
  starts.push(['end', html.indexOf('</main>')]);
  starts.forEach(([name], at) => {
    if (name === 'end') return;
    const body = html.slice(starts[at][1], starts[at + 1][1]);
    for (const id of PANELS[name]) assert.ok(body.includes(`id="${id}"`), `${id} is in the ${name} panel`);
  });
});

test('the_tab_script_handles_hash_and_keys', () => {
  const js = readFileSync(new URL('./sharing.js', import.meta.url), 'utf8');
  for (const word of ['hashchange', 'ArrowLeft', 'ArrowRight', "Home:", "End:", 'aria-selected']) assert.ok(js.includes(word), word);
});
test('the_microsoft_sign_in_section_has_its_fields_and_is_in_the_palette', () => {
  for (const id of ['ms-enabled', 'ms-tenant', 'ms-client', 'ms-secret', 'ms-expires', 'ms-hours', 'ms-redirect', 'ms-role', 'ms-outcome']) {
    assert.ok(html.includes(`id="${id}"`), id);
  }
  assert.match(html, /type="password" id="ms-secret"/);
  for (const id of ['ms-redirect', 'ms-role']) assert.ok(html.includes(`data-copy="${id}"`), `${id} has a copy button`);
  const entry = ADMIN_SETTINGS.find((setting) => setting.key === 'microsoft-signin');
  assert.deepEqual(entry, {
    key: 'microsoft-signin',
    label: 'Microsoft sign-in (single sign-on)',
    section: 'Sharing settings',
    href: '/sharing.html#microsoft-signin',
    keywords: 'entra azure sso single sign-on work school account tenant',
  });
});
