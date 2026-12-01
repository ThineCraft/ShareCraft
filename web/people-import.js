// Importing people from a CSV file (People, "Import from CSV"): the file is read in the browser,
// checked row by row against the people who already exist, and shown before anything is made.
// Each new person gets a generated password, to hand over once. Pure and tested: `parseCsv`,
// `importPlan`, `credentialsCsv`.

/**
 * The rows of CSV `text` as arrays of cells: commas, double quotes (with "" inside), CRLF or LF
 * line ends, a byte order mark at the start, and blank lines dropped.
 */
export function parseCsv(text) {
  const source = String(text ?? '').replace(/^﻿/, '');
  const rows = [];
  let row = [];
  let cell = '';
  let quoted = false;
  for (let at = 0; at < source.length; at += 1) {
    const char = source[at];
    if (quoted) {
      if (char === '"' && source[at + 1] === '"') {
        cell += '"';
        at += 1;
      } else if (char === '"') {
        quoted = false;
      } else {
        cell += char;
      }
    } else if (char === '"') {
      quoted = true;
    } else if (char === ',' || char === ';' || char === '\t') {
      row.push(cell);
      cell = '';
    } else if (char === '\n' || char === '\r') {
      if (char === '\r' && source[at + 1] === '\n') at += 1;
      row.push(cell);
      rows.push(row);
      row = [];
      cell = '';
    } else {
      cell += char;
    }
  }
  row.push(cell);
  rows.push(row);
  return rows.map((cells) => cells.map((value) => value.trim())).filter((cells) => cells.some((value) => value !== ''));
}

/** The most people one import makes. */
export const IMPORT_MAX = 500;

const EMAIL = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;

/**
 * What importing `rows` (from parseCsv) would do, given the emails of the people who exist:
 * `{ rows: [{ line, name, email, status, why }], adding }`. The columns are found by a header row
 * naming "email" (and "name"), or else taken as name then email. `status` is 'add', or 'skip'
 * with `why`: no or a malformed email, already a person, twice in the file, or over IMPORT_MAX.
 */
export function importPlan(rows, existingEmails = []) {
  const table = Array.isArray(rows) ? rows : [];
  const header = (table[0] ?? []).map((cell) => cell.toLowerCase());
  const emailAt = header.findIndex((cell) => cell === 'email' || cell === 'e-mail' || cell === 'email address');
  const hasHeader = emailAt >= 0;
  const nameAt = hasHeader ? header.findIndex((cell) => cell === 'name' || cell === 'full name' || cell === 'display name') : 0;
  const emailColumn = hasHeader ? emailAt : 1;
  const known = new Set([...existingEmails].map((email) => String(email).toLowerCase()));
  const seen = new Set();
  const out = [];
  let adding = 0;
  table.slice(hasHeader ? 1 : 0).forEach((cells, index) => {
    const line = index + (hasHeader ? 2 : 1);
    // A single column of addresses also works.
    const email = String((cells.length === 1 ? cells[0] : cells[emailColumn]) ?? '').trim();
    const given = String(cells.length === 1 || nameAt < 0 ? '' : cells[nameAt] ?? '').trim();
    // Without a name, the part of the address before the @ stands in (the name can change later).
    const name = given || (email.includes('@') ? email.split('@')[0] : '');
    const key = email.toLowerCase();
    let why = '';
    if (!email) why = 'no email address';
    else if (!EMAIL.test(email)) why = 'not an email address';
    else if (known.has(key)) why = 'already a person here';
    else if (seen.has(key)) why = 'twice in the file';
    else if (adding >= IMPORT_MAX) why = `more than ${IMPORT_MAX} in one import`;
    if (email) seen.add(key);
    if (!why) adding += 1;
    out.push({ line, name, email, status: why ? 'skip' : 'add', why });
  });
  return { rows: out, adding };
}

/** The people made and their passwords as CSV (UTF-8, CRLF), to hand each their own line. */
export function credentialsCsv(made) {
  const cell = (value) => {
    let text = String(value ?? '');
    if (/^[=+\-@\t\r]/.test(text)) text = `'${text}`;
    return `"${text.replace(/"/g, '""')}"`;
  };
  const rows = [['Name', 'Email', 'Password']];
  for (const person of made ?? []) rows.push([person.name, person.email, person.password]);
  return rows.map((row) => row.map(cell).join(',')).join('\r\n') + '\r\n';
}
