// A hyphenated id written as a bare word (bin-link) is a subtraction to JavaScript:
// it parses, and throws only when the line runs. That broke Delete once.
import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';
import { test } from 'node:test';

const REGEX_AFTER_WORD = /(?:^|[^\w$.])(?:return|typeof|case|delete|void|throw|new|in|of|yield|await|else|do|instanceof)$/;

// The source with comments, strings, regex literals and template text blanked.
// Line breaks and ${ } expressions are kept.
function codeOnly(source) {
  const out = source.split('');
  const blank = (from, to) => {
    for (let i = from; i < to; i += 1) if (out[i] !== '\n') out[i] = ' ';
  };
  // Open braces; true marks the one that resumes a template literal.
  const braces = [];
  let i = 0;

  // The end of a quoted string or regex that starts at `from`.
  const closing = (from, quote) => {
    let inClass = false;
    for (let j = from + 1; j < source.length && source[j] !== '\n'; j += 1) {
      if (source[j] === '\\') j += 1;
      else if (quote === '/' && source[j] === '[') inClass = true;
      else if (source[j] === ']') inClass = false;
      else if (source[j] === quote && !inClass) return j + 1;
    }
    throw new Error(`unclosed ${quote} at offset ${from}`);
  };

  const template = (from) => {
    for (let j = from; j < source.length; j += 1) {
      if (source[j] === '\\') j += 1;
      else if (source[j] === '`') {
        blank(from, j);
        return j + 1;
      } else if (source[j] === '$' && source[j + 1] === '{') {
        blank(from, j);
        braces.push(true);
        return j + 2;
      }
    }
    throw new Error(`unclosed template at offset ${from}`);
  };

  const regexMayStart = (at) => {
    const before = out.slice(Math.max(0, at - 200), at).join('').trimEnd();
    return before === '' || /[(,=:[!&|?{};+\-*%<>~^}]$/.test(before) || REGEX_AFTER_WORD.test(before);
  };

  while (i < source.length) {
    const c = source[i];
    if (c === '/' && source[i + 1] === '/') {
      const end = source.indexOf('\n', i);
      const to = end < 0 ? source.length : end;
      blank(i, to);
      i = to;
    } else if (c === '/' && source[i + 1] === '*') {
      const end = source.indexOf('*/', i + 2);
      assert.ok(end >= 0, `unclosed comment at offset ${i}`);
      blank(i, end + 2);
      i = end + 2;
    } else if (c === "'" || c === '"' || (c === '/' && regexMayStart(i))) {
      const end = closing(i, c);
      blank(i + 1, end - 1);
      i = end;
    } else if (c === '`') {
      i = template(i + 1);
    } else if (c === '{') {
      braces.push(false);
      i += 1;
    } else if (c === '}') {
      i = braces.pop() ? template(i + 1) : i + 1;
    } else {
      i += 1;
    }
  }
  assert.equal(braces.length, 0, 'unbalanced braces');
  return out.join('');
}

// Both sides of the hyphen need two characters, so a-b arithmetic is left alone.
const BARE = /(?<![\w$.-])[a-z][a-z0-9]+(?:-[a-z][a-z0-9]+)+(?![\w$])/g;

const bareNames = (source) => codeOnly(source)
  .split('\n')
  .flatMap((line, n) => (line.match(BARE) ?? []).map((name) => `${n + 1}: ${name}`));

test('the scan skips strings, templates, comments and regexes', () => {
  const skipped = [
    "$('bin-link').href = \"more-button\"; // bin-link",
    '/* more-button */ const x = `bin-link ${y ? `a-b more-button` : \'\'} more-button`;',
    'const re = /bin-link[/]more-button/g; return /more-button/.test(s);',
  ].join('\n');
  assert.deepEqual(bareNames(skipped), []);
});

test('the scan finds a hyphenated id used as a value', () => {
  assert.deepEqual(
    bareNames('go(bin-link.offsetParent ? bin-link : more-button);\nx = `${bin-link}`;'),
    ['1: bin-link', '1: bin-link', '1: more-button', '2: bin-link'],
  );
});

test('no page script names a hyphenated id as a bare word', () => {
  const here = new URL('./', import.meta.url);
  const scripts = readdirSync(here).filter((f) => f.endsWith('.js') && !f.endsWith('.min.js'));
  assert.ok(scripts.length > 0);
  const found = scripts.flatMap((file) => {
    try {
      return bareNames(readFileSync(new URL(file, here), 'utf8')).map((hit) => `${file}:${hit}`);
    } catch (error) {
      throw new Error(`${file}: ${error.message}`);
    }
  });
  assert.deepEqual(found, []);
});
