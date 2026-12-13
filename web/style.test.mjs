// The design system in style.css (round 18): the tokens exist, no text is smaller than 12 pixels,
// and component colours come from the colour tokens (with the documented exceptions below).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { contrast } from './look.js';

const SOURCE = readFileSync(new URL('./style.css', import.meta.url), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '');

/** Every style rule as { selector, at, declarations: [[property, value]] }; `at` lists the
    enclosing at-rule preludes (media, container), outermost first. */
export function parseRules(css) {
  const rules = [];
  const walk = (text, at) => {
    let i = 0;
    while (i < text.length) {
      const open = text.indexOf('{', i);
      if (open < 0) break;
      const prelude = text.slice(i, open).trim();
      let depth = 1;
      let j = open + 1;
      while (j < text.length && depth) {
        if (text[j] === '{') depth++;
        else if (text[j] === '}') depth--;
        j++;
      }
      const body = text.slice(open + 1, j - 1);
      if (prelude.startsWith('@keyframes')) {
        // frames are not components
      } else if (prelude.startsWith('@')) {
        walk(body, [...at, prelude]);
      } else {
        const declarations = body
          .split(';')
          .map((part) => part.trim())
          .filter(Boolean)
          .map((part) => {
            const colon = part.indexOf(':');
            return [part.slice(0, colon).trim(), part.slice(colon + 1).trim()];
          });
        rules.push({ selector: prelude, at, declarations });
      }
      i = j;
    }
  };
  walk(css, []);
  return rules;
}

const RULES = parseRules(SOURCE);
const ROOT = Object.fromEntries(
  RULES.filter((rule) => rule.selector === ':root' && rule.at.length === 0).flatMap((rule) => rule.declarations),
);

test('the design tokens are all on :root', () => {
  const expected = {
    '--text-xs': '12px', '--text-sm': '13px', '--text-md': '14px', '--text-lg': '17px', '--text-xl': '20px', '--text-2xl': '26px',
    '--space-1': '4px', '--space-2': '8px', '--space-3': '12px', '--space-4': '16px', '--space-5': '24px', '--space-6': '32px', '--space-7': '48px',
    '--radius-sm': '6px', '--radius-md': '10px', '--radius-lg': '14px', '--radius-pill': '999px',
    '--control-sm': '32px', '--control': '36px', '--control-touch': '44px',
    '--dur-fast': '120ms', '--dur': '200ms',
  };
  for (const [name, value] of Object.entries(expected)) assert.equal(ROOT[name], value, name);
  for (const name of ['--leading-tight', '--leading-snug', '--leading', '--ease', '--text-reading']) assert.ok(ROOT[name], name);
  // shadows read in dark mode: each one has a light and a dark colour
  for (const name of ['--shadow-1', '--shadow-2', '--shadow-3']) assert.match(ROOT[name] ?? '', /light-dark\(/, name);
  // reduced motion stops every transition and animation that uses the durations
  const reduced = RULES.filter((rule) => rule.selector === ':root' && rule.at.some((at) => /prefers-reduced-motion:\s*reduce/.test(at)));
  const still = Object.fromEntries(reduced.flatMap((rule) => rule.declarations));
  assert.equal(still['--dur'], '0s');
  assert.equal(still['--dur-fast'], '0s');
  // the colour tokens keep their meaning
  assert.equal(ROOT['--accent'], '#3156c9');
  assert.match(ROOT['--stop-ink'], /^light-dark\(/);
});

/** The size in pixels of a font-size value, or null when it is relative (em, %, inherit). */
function pixels(value) {
  const token = /^var\((--text-[\w-]+)\)/.exec(value);
  if (token) return Number.parseFloat(ROOT[token[1]]);
  const px = /^(\d+(?:\.\d+)?)px/.exec(value);
  return px ? Number(px[1]) : null;
}

test('no text is smaller than 12 pixels, and every size comes from the type scale', () => {
  const small = [];
  const loose = [];
  for (const rule of RULES) {
    for (const [property, value] of rule.declarations) {
      if (property !== 'font-size' && property !== 'font') continue;
      if (property === 'font' && /^(inherit|initial|unset)$/.test(value)) continue;
      const size = pixels(value);
      if (size !== null && size < 12) small.push(`${rule.selector} ${property}:${value}`);
      if (!/^var\(--text-/.test(value) && !/^(inherit|1em|100%)/.test(value)) loose.push(`${rule.selector} ${property}:${value}`);
    }
  }
  assert.deepEqual(small, []);
  assert.deepEqual(loose, []);
});

// Colours written as literals on purpose. Each needs a reason.
const COLOUR_EXCEPTIONS = [
  // a site's image band: a fixed dark shade keeps white titles at 4.5:1 on any picture
  /^\.site-header\[data-background=image\]( :focus-visible)?$/,
  // the ShareCraft wordmark is the product's own mark, the same on every site and in both modes
  /^\.wordmark-(tile|line|dot)$/,
  // initials on the site's light accent: white passes on every accent a theme may have
  /^\.site-mark\.initials$/,
  // the viewer's dark stage and the checkerboard behind transparent pictures stay dark/light in both modes
  /^\.pv:is\(\[data-kind=image\],\[data-kind=video\]\) \.pv-(main|edge)(:hover)?$/,
  /^\.pv\[data-kind=video\] \.pv-caption \.meta$/,
  /^\.pv-stage img$/,
  /^\.pv-media video$/,
  // modal backdrops and the image band's shade are plain black glass
  /::backdrop$/,
  /^\.band-shade$/,
];
// Values that are not colours of their own: keywords, system colours, inheriting.
const KEYWORDS = /^(transparent|currentColor|inherit|initial|unset|none|Canvas|CanvasText|Highlight|ButtonText|ButtonFace|GrayText)$/i;

test('component colours come from the colour tokens', () => {
  const literal = [];
  for (const rule of RULES) {
    if (rule.at.some((at) => /forced-colors/.test(at))) continue;
    if (COLOUR_EXCEPTIONS.some((pattern) => pattern.test(rule.selector))) continue;
    for (const [property, value] of rule.declarations) {
      if (!/^(color|background|background-color|border-color|fill|stroke|outline-color|accent-color)$/.test(property)) continue;
      if (KEYWORDS.test(value) || value.includes('var(')) continue;
      literal.push(`${rule.selector} { ${property}:${value} }`);
    }
  }
  assert.deepEqual(literal, []);
});

test('raised surfaces use the elevation tokens', () => {
  const raw = [];
  for (const rule of RULES) {
    if (rule.selector === ':root' || COLOUR_EXCEPTIONS.some((pattern) => pattern.test(rule.selector))) continue;
    for (const [property, value] of rule.declarations) {
      if (property !== 'box-shadow' || /inset|var\(--shadow-|^none$/.test(value)) continue;
      // rings (a spread with no blur) are focus and selection marks, not elevation
      if (/^0 0 0 /.test(value)) continue;
      raw.push(`${rule.selector} { box-shadow:${value} }`);
    }
  }
  assert.deepEqual(raw, []);
});

test('buttons have the three looks, a danger modifier and the sizes', () => {
  const selectors = RULES.map((rule) => rule.selector);
  assert.ok(selectors.includes('button,.button'), 'primary');
  assert.ok(selectors.some((s) => /\.secondary/.test(s) && /\.plain/.test(s)), 'secondary, with .plain as its alias');
  assert.ok(selectors.some((s) => /\.ghost/.test(s)), 'ghost');
  assert.ok(selectors.some((s) => /\.danger\b/.test(s) && /button/.test(s)), 'danger');
  const coarse = RULES.filter((rule) => rule.selector === ':root' && rule.at.some((at) => /pointer:\s*coarse/.test(at)));
  assert.ok(coarse.length, 'touch sizes on coarse pointers');
  assert.ok(selectors.some((s) => s.startsWith('.card,') && /\.site-card/.test(s) && /\.library-card/.test(s) && /\.link-card/.test(s) && /\.bin-list/.test(s) && /\.recent-file/.test(s)), 'one card surface');
});

test('nested folders stay indented in the folder tree and the permission map (round 23 check)', () => {
  const rules = parseRules(SOURCE);
  // The round-12 folder tree indents each row by its --level (tree.js sets it per row).
  const treeRow = rules.find((rule) => rule.selector === '.tree-row' && rule.at.length === 0);
  assert.ok(treeRow, 'a .tree-row rule');
  const padding = treeRow.declarations.find(([property]) => property === 'padding' || property === 'padding-left');
  assert.match(padding?.[1] ?? '', /var\(--level/);
  // Nothing may override that indent with !important (round 22 removed such a rule).
  for (const rule of rules) {
    if (!/\.tree-row/.test(rule.selector)) continue;
    for (const [property, value] of rule.declarations) {
      if (/^padding/.test(property)) assert.doesNotMatch(value, /!important/, `${rule.selector} { ${property}: ${value} }`);
    }
  }
  // The permission map indents nested groups, and its step outranks the plain tree group reset.
  const group = rules.find((rule) => rule.selector === '.pmap-tree .pmap-group');
  assert.match(group?.declarations.find(([property]) => property === 'padding-left')?.[1] ?? '', /var\(--pmap-step\)/);
  const reset = rules.findIndex((rule) => rule.selector.includes('[role=tree] [role=group]'));
  assert.ok(reset >= 0 && reset < rules.indexOf(group), 'the map indent comes after the tree reset');
});

test('mega menu columns are banded like the dropdowns, in light and dark', () => {
  const rules = parseRules(SOURCE);
  const banded = (selector) =>
    rules.some(
      (rule) =>
        rule.at.length === 0 &&
        rule.selector.split(',').map((s) => s.trim()).includes(selector) &&
        rule.declarations.some(([property, value]) => property === 'background' && value === 'var(--band)'),
    );
  assert.ok(banded('.navbar .sub li:nth-child(even)'));
  assert.ok(banded('.navbar .mega-panel li:nth-child(even)'));
  // The band is a mix of the text colour, so it follows the light and dark text colours.
  const band = rules.find((rule) => rule.selector === ':root' && rule.declarations.some(([p]) => p === '--band'));
  assert.match(band.declarations.find(([p]) => p === '--band')[1], /var\(--text\)/);
});

test('a paper page has fixed colours, the same as look.js, and a grain that never prints', async () => {
  const { PAPER } = await import('./look.js');
  const paper = RULES.filter((rule) => rule.selector === '[data-page=paper]' && rule.at.length === 0);
  assert.equal(paper.length, 1, 'one [data-page=paper] rule');
  const set = Object.fromEntries(paper[0].declarations);
  const pair = (key) => `light-dark(${PAPER.light[key]},${PAPER.dark[key]})`;
  for (const [token, key] of [['--bg', 'bg'], ['--paper', 'paper'], ['--sheet', 'paper'], ['--text', 'text'], ['--muted', 'muted'], ['--champagne', 'champagne']]) {
    assert.equal(set[token], pair(key), token);
  }
  // The grain on a page is one fixed layer behind everything that never takes a click.
  const grain = RULES.find((rule) => rule.selector === 'html[data-page=paper] body::before' && rule.at.length === 0);
  assert.ok(grain, 'a grain layer on the page');
  const layer = Object.fromEntries(grain.declarations);
  assert.equal(layer.position, 'fixed');
  assert.equal(layer['pointer-events'], 'none');
  // In a preview panel or a card picture the same grain sits inside the element.
  assert.ok(RULES.some((rule) => rule.selector === '[data-page=paper]:not(html)::before'), 'a grain layer in a panel');
  // The current link, across the top or in the left column, is underlined in champagne.
  const current = RULES.find((rule) => rule.selector.startsWith('[data-page=paper]') && /\.navbar/.test(rule.selector) && /\.sitenav/.test(rule.selector) && /aria-current/.test(rule.selector));
  assert.match(Object.fromEntries(current?.declarations ?? [])['box-shadow'] ?? '', /var\(--champagne\)/, 'champagne on the current link');
  // Printing leaves the grain out.
  const print = RULES.filter((rule) => rule.at.some((at) => /^@media print/.test(at)) && /data-page=paper/.test(rule.selector));
  assert.ok(print.some((rule) => Object.fromEntries(rule.declarations).display === 'none'), 'no grain in print');
  // No image, filter or address anywhere in the paper rules.
  for (const rule of RULES.filter((r) => /data-page=paper/.test(r.selector))) {
    for (const [property, value] of rule.declarations) assert.doesNotMatch(value, /url\(/, `${rule.selector} { ${property} }`);
  }
});
test('inside a paper page, a plain preview or card picture shows the plain colours', () => {
  // Change the look sits on the site's own page, which may be paper; a Plain draft must still look plain.
  const plain = RULES.find((rule) => rule.at.length === 0 && /^\[data-page=paper\] :is\(/.test(rule.selector) && /\.look-preview/.test(rule.selector) && /\.page-art/.test(rule.selector) && /\.tc-mini/.test(rule.selector) && /:not\(\[data-page=paper\]\)/.test(rule.selector));
  assert.ok(plain, 'a rule giving plain previews and pictures the plain colours');
  const set = Object.fromEntries(plain.declarations);
  for (const token of ['--bg', '--paper', '--sheet', '--text', '--muted']) assert.equal(set[token], ROOT[token], token);
});

// The colours of text on the parts of the list page that have a background of their own, in every
// built-in theme. The values are the ones in style.css, and the themes' are those the Rust code gives.
const THEMES = JSON.parse(readFileSync(new URL('./look-vectors.json', import.meta.url), 'utf8')).built_in_themes;
const PAPER_TOKENS = Object.fromEntries(RULES.find((rule) => rule.selector === '[data-page=paper]' && rule.at.length === 0).declarations);
const ALL_ROOT = Object.fromEntries(
  RULES.filter((rule) => rule.selector === ':root' && rule.at.length === 0).flatMap((rule) => rule.declarations),
);

/** The parts of `a,b(c,d)` between its outer commas. */
function outerParts(text) {
  const parts = [''];
  let depth = 0;
  for (const letter of text) {
    if (letter === '(') depth += 1;
    if (letter === ')') depth -= 1;
    if (letter === ',' && depth === 0) parts.push('');
    else parts[parts.length - 1] += letter;
  }
  return parts.map((part) => part.trim());
}

/** A colour of style.css as `{ r, g, b, a }`, with the tokens in `tokens`, in `mode` light or dark. */
function colourOf(text, tokens, mode) {
  const read = (part) => colourOf(part, tokens, mode);
  if (text === 'transparent') return { r: 0, g: 0, b: 0, a: 0 };
  if (/^#[0-9a-f]{3}$/i.test(text)) return read(text.replace(/[0-9a-f]/gi, '$&$&'));
  if (/^#[0-9a-f]{6}$/i.test(text)) {
    const [r, g, b] = [1, 3, 5].map((at) => Number.parseInt(text.slice(at, at + 2), 16));
    return { r, g, b, a: 1 };
  }
  const black = /^rgb\(0 0 0\/(\.\d+)\)$/.exec(text);
  if (black) return { r: 0, g: 0, b: 0, a: Number(black[1]) };
  const [, name, inner] = /^([\w-]+)\((.*)\)$/.exec(text) ?? [];
  if (name === 'var' && tokens[inner]) return read(tokens[inner]);
  if (name === 'light-dark') return read(outerParts(inner)[mode === 'light' ? 0 : 1]);
  if (name === 'color-mix') {
    const [space, first, second] = outerParts(inner);
    const [, one, percent] = /^(.*) (\d+)%$/.exec(first) ?? [];
    assert.ok(space === 'in srgb' && one, `cannot read ${text}`);
    const [from, to, share] = [read(one), read(second), Number(percent) / 100];
    const a = from.a * share + to.a * (1 - share);
    const part = (key) => (from[key] * from.a * share + to[key] * to.a * (1 - share)) / a;
    return { r: part('r'), g: part('g'), b: part('b'), a };
  }
  throw new Error(`cannot read the colour ${text}`);
}

const over = (top, under) => Object.fromEntries(
  ['r', 'g', 'b'].map((key) => [key, top[key] * top.a + under[key] * (1 - top.a)]),
);

/** What the last rule outside media queries with exactly this selector gives for `property`. */
function declared(selector, property) {
  const values = RULES.filter((rule) => rule.at.length === 0 && rule.selector === selector)
    .flatMap((rule) => rule.declarations.filter(([name]) => name === property));
  assert.ok(values.length, `${selector} { ${property} }`);
  return values.at(-1)[1];
}

/** What the button `selector` has over its background in `state` (`:hover` or `:active`), as a list of
    none or one colour: every button gets a shadow that fills it, unless its own rule takes that away. */
function shade(selector, state) {
  const own = RULES.filter((rule) => rule.at.length === 0
    && [`${selector}${state}`, `${selector}:is(:hover,:active)`].includes(rule.selector))
    .flatMap((rule) => rule.declarations.filter(([name]) => name === 'box-shadow'));
  const value = own.at(-1)?.[1] ?? declared(`button${state},.button${state}`, 'box-shadow');
  if (value === 'none') return [];
  const [, colour] = /^inset 0 0 0 99px (.+)$/.exec(value) ?? [];
  assert.ok(colour, `cannot read the shadow ${value}`);
  return [colour];
}

/** The lowest contrast of `ink` on the backgrounds `layers`, the undermost first, and where that is. */
function lowestContrast(ink, layers) {
  const found = [];
  for (const theme of THEMES) {
    for (const [page, own] of [['plain', {}], ['paper', PAPER_TOKENS]]) {
      for (const mode of ['light', 'dark']) {
        const { accent, accent_ink: accentInk } = theme.resolved[mode];
        const tokens = { ...ALL_ROOT, ...own, '--accent': accent, '--accent-ink': accentInk };
        const ground = layers.reduce((under, layer) => over(colourOf(layer, tokens, mode), under), { r: 0, g: 0, b: 0 });
        const ratio = contrast(over(colourOf(ink, tokens, mode), ground), ground);
        found.push({ ratio, where: `${theme.name}, ${page}, ${mode}` });
      }
    }
  }
  assert.equal(found.length, 28);
  return found.sort((one, other) => one.ratio - other.ratio)[0];
}

test('the number of a row reads on every row of the list table, in every built-in theme', () => {
  const ink = declared('.flex-table .link-button', 'color');
  const table = declared('.list-scroll', 'background');
  const band = declared('table.banded tbody tr:nth-child(even)', 'background');
  const open = declared('table.flex-table>tbody>tr:is(.just-changed,.open-row)>td', 'background');
  // A row under the pointer looks like any other. When that changes, it belongs among the rows below.
  assert.deepEqual(RULES.filter(({ selector }) => /(flex-table|banded)[^,]*tr[^,]*:hover/.test(selector)), []);
  for (const [row, layers] of [['plain', [table]], ['banded', [table, band]], ['open', [table, open]], ['banded and open', [table, band, open]]]) {
    for (const [state, over] of [['', []], ...[':hover', ':active'].map((each) => [each, shade('.flex-table .link-button', each)])]) {
      const { ratio, where } = lowestContrast(ink, [...layers, ...over]);
      assert.ok(ratio >= 4.5, `${row} row, button${state}: ${ratio.toFixed(2)} in ${where}`);
    }
  }
});

test('“(default)” reads in the view menu, also in the entry under the pointer or with the focus', () => {
  const ink = declared('.view-menu .meta', 'color');
  const menu = declared('.menu,.list .menu', 'background');
  const chosen = declared('.menu [role=menuitemradio]:hover,.menu [role=menuitemradio]:focus', 'background');
  const entries = [
    ['plain', [menu]],
    ['focused', [menu, chosen]],
    ...[':hover', ':active'].map((state) => [state, [menu, chosen, ...shade('.view-menu [role=menuitemradio]', state)]]),
  ];
  for (const [entry, layers] of entries) {
    const { ratio, where } = lowestContrast(ink, layers);
    assert.ok(ratio >= 4.5, `${entry} entry: ${ratio.toFixed(2)} in ${where}`);
  }
});
