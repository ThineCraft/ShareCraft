// The choice made after the check of a list's column edits: a new type for this list, or an update of
// the list's type that every list using it follows. The words here come from the check's real counts.

import { h, showMessage } from './common.js';

const number = (count, language = 'en') => new Intl.NumberFormat(language).format(count);
const plural = (count, one, many, language) => `${number(count, language)} ${count === 1 ? one : many}`;

/** The name a new type for the list starts with. */
export const defaultTypeName = (typeName, siteName) => `${typeName} (${siteName || 'copy'})`;

/**
 * What the dialog shows, from the check's answer: the new type's starting name, and the update choice,
 * greyed with the check's reason when the person may not make it.
 */
export function saveDialogModel(check, { siteName = '', language = 'en' } = {}) {
  const type = check.type;
  return {
    newType: {
      label: 'Make a new type for this list',
      name: defaultTypeName(type.name, siteName),
      disabled: false,
    },
    update: {
      label: `Update the type ‘${type.name}’`,
      disabled: type.can_update !== true,
      reason: type.can_update === true ? null : (type.reason ?? 'You can’t change this type.'),
      counts: countsText(check, language),
    },
  };
}

/**
 * "N lists and M items use it. K values in Amount will not convert." and the same for each rule the
 * edits turn on. A count that stopped at the limit says that the rest were not counted.
 */
export function countsText(check, language = 'en') {
  const { lists, items } = check.type;
  const sentences = [`${plural(lists, 'list', 'lists', language)} and ${plural(items, 'item', 'items', language)} use it.`];
  for (const conversion of check.conversions ?? []) {
    if (conversion.unconvertible === 0) continue;
    const values = plural(conversion.unconvertible, 'value', 'values', language);
    sentences.push(conversion.counted
      ? `${values} in ${conversion.name} will not convert.`
      : `At least ${values} in ${conversion.name} will not convert. The rest were not counted.`);
  }
  for (const rule of check.rules ?? []) {
    if (rule.breaking === 0) continue;
    const many = plural(rule.breaking, 'item', 'items', language);
    const sentence = rule.rule === 'required'
      ? `${many} ${rule.breaking === 1 ? 'has' : 'have'} no value in ${rule.name}, which would be required.`
      : `${many} ${rule.breaking === 1 ? 'repeats' : 'repeat'} a value in ${rule.name}.`;
    sentences.push(rule.counted ? sentence : `${sentence} The rest were not counted.`);
  }
  for (const group of check.groups ?? []) {
    if (group.extra === 0) continue;
    const many = plural(group.extra, 'item', 'items', language);
    const sentence = `${many} ${group.extra === 1 ? 'has' : 'have'} more than one entry in ${group.name}; only the first stays, and the others are flagged.`;
    sentences.push(group.counted ? sentence : `At least ${sentence} The rest were not counted.`);
  }
  for (const moved of check.moves ?? []) {
    if (!moved.differing) continue;
    const many = plural(moved.differing, 'item', 'items', language);
    const sentence = `${many} ${moved.differing === 1 ? 'has' : 'have'} different values of ${moved.name} in more than one entry; only the first entry’s value stays, and the others are flagged.`;
    sentences.push(moved.counted ? sentence : `At least ${sentence} The rest were not counted.`);
  }
  return sentences.join(' ');
}

/** The items the check names, for "Show them": `{list, item, title, column, value}`. */
export function sampleRows(check) {
  const rows = [];
  const add = (entries, column) => {
    for (const entry of entries ?? []) {
      rows.push({ list: entry.list, item: entry.item, title: entry.title ?? '', column, value: entry.value ?? null });
    }
  };
  for (const conversion of check.conversions ?? []) add(conversion.sample, conversion.name);
  for (const rule of check.rules ?? []) add(rule.sample, rule.name);
  for (const group of check.groups ?? []) add(group.sample, group.name);
  for (const moved of check.moves ?? []) add(moved.sample, moved.name);
  return rows;
}

const valueText = (value) => (value === null || value === undefined ? 'empty' : typeof value === 'string' ? value : JSON.stringify(value));

/**
 * Shows the dialog for the check's answer. `submit(save)` sends the choice (`{new_type: {name}}` or
 * `{update_type: {}}`) and resolves to `{ ok: true }` or `{ ok: false, message }`; the dialog stays open
 * with the message on a refusal. Resolves to true when it was saved, false when the dialog was left.
 */
export function openSaveDialog({ check, siteName, language = 'en', submit }) {
  const model = saveDialogModel(check, { siteName, language });
  return new Promise((resolve) => {
    const dialog = h('dialog', { class: 'wide-dialog', 'aria-labelledby': 'structure-save-title' });
    const newRadio = h('input', { type: 'radio', name: 'structure-save', id: 'structure-save-new', checked: true });
    const updateRadio = h('input', { type: 'radio', name: 'structure-save', id: 'structure-save-update', disabled: model.update.disabled, 'aria-describedby': 'structure-save-update-note' });
    const name = h('input', { type: 'text', id: 'structure-save-name', maxlength: '120', autocomplete: 'off', value: model.newType.name });
    const reason = h('p', { class: 'meta', id: 'structure-save-update-note' }, model.update.disabled ? model.update.reason : model.update.counts);
    const rows = sampleRows(check);
    const show = h('button', { type: 'button', class: 'plain small', 'aria-expanded': 'false', hidden: rows.length === 0 }, 'Show them');
    const samples = h('ul', { class: 'list', hidden: true, id: 'structure-save-samples', 'aria-label': 'Items that need correcting' },
      ...rows.map((row) => h('li', {}, h('span', { class: 'grow' },
        h('a', { href: `./list.html?id=${encodeURIComponent(row.list)}` }, row.title || 'Untitled item'),
        h('br'),
        h('small', {}, `${row.column}: ${valueText(row.value)}`)))));
    show.setAttribute('aria-controls', 'structure-save-samples');
    const message = h('p', { role: 'alert', class: 'msg' });
    const cancel = h('button', { type: 'button', class: 'plain' }, 'Cancel');
    const save = h('button', { type: 'submit' }, 'Save');

    dialog.append(h('form', { class: 'stack-wide' },
      h('h2', { id: 'structure-save-title' }, 'Save the new columns'),
      h('label', { class: 'check', for: 'structure-save-new' }, newRadio, ` ${model.newType.label}`),
      h('div', { class: 'field' }, h('label', { for: 'structure-save-name' }, 'Name of the new type'), name),
      h('label', { class: 'check', for: 'structure-save-update' }, updateRadio, ` ${model.update.label}`),
      reason,
      model.update.disabled ? null : h('div', {}, show, samples),
      message,
      h('div', { class: 'row end' }, cancel, save)));

    const hint = () => {
      name.disabled = updateRadio.checked;
    };
    newRadio.addEventListener('change', hint);
    updateRadio.addEventListener('change', hint);
    show.addEventListener('click', () => {
      samples.hidden = !samples.hidden;
      show.setAttribute('aria-expanded', String(!samples.hidden));
      show.textContent = samples.hidden ? 'Show them' : 'Hide them';
    });

    // The control that opened the dialog gets the focus back, and what was edited stays.
    const opener = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    let done = false;
    const finish = (saved) => {
      if (done) return;
      done = true;
      if (dialog.open) dialog.close();
      dialog.remove();
      if (opener?.isConnected) opener.focus();
      resolve(saved);
    };
    cancel.addEventListener('click', () => finish(false));
    // Escape closes only this dialog, never the one under it. The key is taken here, so a browser
    // that grouped this dialog with the one under it (opened with no click between) cannot close both.
    dialog.addEventListener('keydown', (event) => {
      if (event.key !== 'Escape' || event.isComposing) return;
      event.preventDefault();
      event.stopPropagation();
      finish(false);
    });
    dialog.addEventListener('cancel', (event) => {
      event.preventDefault();
      // Later, so the dialog under this one still sees it open while the same Escape reaches it.
      setTimeout(() => finish(false), 0);
    });
    dialog.addEventListener('close', () => finish(false));
    dialog.firstElementChild.addEventListener('submit', async (event) => {
      event.preventDefault();
      showMessage(message, '');
      const typed = name.value.trim();
      if (!updateRadio.checked && typed === '') {
        showMessage(message, 'Give the new type a name.');
        name.focus();
        return;
      }
      save.disabled = true;
      const answer = await submit(updateRadio.checked ? { update_type: {} } : { new_type: { name: typed } });
      save.disabled = false;
      if (answer.ok) finish(true);
      else if (answer.leave) finish(false);
      else showMessage(message, answer.message);
    });

    document.body.append(dialog);
    dialog.showModal();
    newRadio.focus();
  });
}
