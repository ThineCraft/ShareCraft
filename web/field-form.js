// The form of the item panel: the fields and groups of an item, in the order of its type. Rust keeps the
// form; this module draws it and sends what the person changes. The form is drawn again only when its
// `revision` grows, with every element kept for as long as its field or entry is there. In between, only
// the reasons why values are refused change. The controls are in field-controls.js.

import { h } from './common.js';
import { dragOrder } from './drag-order.js';
import { controlKind, makeControl } from './field-controls.js';
import { addButtonName, entryLabel } from './item-groups.js';
import { childFor, keyed } from './keyed.js';
import { icon } from './table-icons.js';

let lastId = 0;

const placeKey = ({ entry, column }) => `${entry ?? ''}|${column}`;

/**
 * Draws forms in `root`. `send(event)` passes an event to Rust. `format`, `source` and `timeZone` are
 * what item-panel.js was given. Returns:
 *
 * - `draw(panel)`: draws `panel.form`, or takes the form away when it is `null`.
 * - `clear()`: takes the form away, with what is open over it. The next one starts anew.
 * - `commit()`: hands over what is in the control that has the focus, before the form is saved or left.
 * - `unfinished()`: whether a control holds text that was not handed over yet.
 * - `focusFirst()` and `focus(place)`: put the focus in the first field, or in the one at a place.
 *   They return whether there was one.
 */
export function create({ root, send, format, source, timeZone }) {
  const fields = h('div', { class: 'form-scope' });
  const live = h('p', { class: 'visually-hidden form-live', role: 'status' });
  root.replaceChildren(fields, live);

  // What is drawn: the revision with whether it can be changed, and the fields by place, in the order of
  // the form. A field is `{ type, control, show(field), setError(text) }`.
  let drawn = null;
  let shown = new Map();
  // The record of a field's element, and the group as last drawn of a group's element.
  const records = new WeakMap();
  const groups = new WeakMap();

  function clear() {
    drawn = null;
    for (const { control } of shown.values()) control.dispose?.();
    shown = new Map();
    fields.replaceChildren();
    live.textContent = '';
  }

  // What a type change left to correct sits under its field, as a note: `{ column, text }` for each.
  function drawNotes(flags) {
    const notes = new Map((flags ?? []).map(({ column, text }) => [placeKey({ entry: null, column }), text]));
    for (const [key, record] of shown) record.setNote(notes.get(key) ?? null);
  }

  function draw({ form, revision, read_only: readOnly, flags }) {
    if (!form) {
      clear();
      return;
    }
    const now = `${revision} ${readOnly}`;
    if (now === drawn) {
      eachField(form, null, (place, field) => shown.get(placeKey(place))?.setError(field.error));
      drawNotes(flags);
      return;
    }
    drawn = now;
    const before = shown;
    shown = new Map();
    drawScope(fields, form, { entry: null, label: null, readOnly });
    const kept = new Set(shown.values());
    for (const record of before.values()) if (!kept.has(record)) record.control.dispose?.();
    for (const { control } of kept) control.fit?.();
    drawNotes(flags);
  }

  // Calls `visit(place, field)` for every field. The fields of a group that doesn't repeat are at the
  // place of what holds the group.
  function eachField(scope, entry, visit) {
    for (const field of scope.fields) visit({ entry, column: field.column.id }, field);
    for (const group of scope.groups) {
      for (const each of group.entries) eachField(each, group.repeating ? each.key : entry, visit);
    }
  }

  // The fields and groups of an item or an entry. `at` says where that is: `entry` is the key of the
  // nearest entry of a repeating group and `label` its `{ name, index }`, both `null` outside of one.
  // `holder` is the key of the entry that holds the groups.
  function drawScope(element, scope, at, holder = null) {
    const visible = scope.fields.filter((field) => !field.uses.hidden);
    const items = [
      ...visible.map((field) => {
        const type = controlKind(field.column, at.readOnly || field.uses.read_only);
        return { key: `${field.column.id} ${type}`, field, type };
      }),
      ...scope.groups.map((group) => ({ key: `group ${group.id}`, group })),
    ];
    keyed(element, items, (item) => (item.group ? makeGroup(item.group) : makeField(item, at)), (child, item) => {
      if (item.group) drawGroup(child, item.group, at, holder);
      else drawField(child, item.field, at);
    });
  }

  // Fields.

  function makeField({ field, type }, at) {
    const { column, uses } = field;
    lastId += 1;
    const ids = { control: `panel-field-${lastId}`, label: `panel-field-${lastId}-label`, error: `panel-field-${lastId}-error`, note: `panel-field-${lastId}-note` };
    const place = { entry: at.entry, column: column.id };
    const control = makeControl(type, {
      column, ids, format, source, timeZone,
      typed: (text) => send({ event: 'set_typed', place, text }),
      picked: (value) => send({ event: 'set_value', place, value }),
    });

    const fixed = type === 'value';
    const typing = ['INPUT', 'TEXTAREA'].includes(control.target.tagName) && type !== 'switch';
    const required = uses.required && !fixed;
    if (required && typing) control.target.setAttribute('aria-required', 'true');
    const isFor = !fixed && type !== 'choices' ? ids.control : null;
    const label = h(isFor ? 'label' : 'span', { class: 'field-label', for: isFor },
      h('span', { id: ids.label, class: 'field-name' }, column.name),
      required ? h('span', { class: 'field-required', 'aria-hidden': 'true' }, '*') : null,
      // A box says itself that it is required; the other controls can't.
      required && !typing ? h('span', { class: 'visually-hidden' }, 'required') : null,
      uses.read_only && !at.readOnly
        ? h('span', { class: 'field-lock', title: 'This field can’t be changed' }, icon('lock'), h('span', { class: 'visually-hidden' }, 'locked'))
        : null);
    const element = type === 'switch'
      ? h('div', { class: 'panel-field' }, h('div', { class: 'check switch' }, control.element, label))
      : h('div', { class: 'panel-field' }, label, control.element);
    if (type === 'memo') element.classList.add('full');

    let error = null;
    let note = null;
    // The error and the note both describe the control.
    const describe = () => {
      const named = [error && ids.error, note && ids.note].filter(Boolean).join(' ');
      if (named) control.target.setAttribute('aria-describedby', named);
      else control.target.removeAttribute('aria-describedby');
    };
    records.set(element, {
      type,
      control,
      setNote(text) {
        if (!text) {
          note?.remove();
          note = null;
          describe();
          return;
        }
        if (!note) {
          note = h('p', { id: ids.note, class: 'field-note', role: 'note' });
          element.append(note);
          describe();
        }
        if (note.textContent !== text) note.textContent = text;
      },
      setError(text) {
        if ((error?.textContent ?? null) === (text ?? null)) return;
        control.say?.(text);
        if (!text) {
          error.remove();
          error = null;
          control.target.removeAttribute('aria-invalid');
          describe();
          return;
        }
        if (error) {
          error.textContent = text;
          return;
        }
        error = h('p', { id: ids.error, class: 'field-error', role: 'alert' }, text);
        element.append(error);
        control.target.setAttribute('aria-invalid', 'true');
        describe();
      },
    });
    return element;
  }

  function drawField(element, field, at) {
    const record = records.get(element);
    shown.set(placeKey({ entry: at.entry, column: field.column.id }), record);
    record.control.show(field.value);
    record.setError(field.error);
  }

  // Groups.

  function makeGroup(group) {
    lastId += 1;
    const id = `panel-group-${lastId}`;
    const list = h('div', { class: group.repeating ? 'entries' : 'form-scope' });
    const element = h('section', { class: 'entry-group', 'aria-labelledby': id },
      h('div', { class: 'entry-head' }, h('h3', { id }, group.name)), list);
    if (!group.repeating) return element;
    dragOrder(list, {
      handle: '.drag-handle',
      item: '.entry',
      onMove: (from, to) => send({ event: 'move_entry', key: groups.get(element).group.entries[from].key, to }),
      announce: (text) => {
        live.textContent = text;
      },
    });
    return element;
  }

  function drawGroup(element, group, at, holder) {
    groups.set(element, { group, holder });
    const [head, list] = element.children;
    if (!group.repeating) {
      const [only] = group.entries;
      if (only) drawScope(list, only, at, only.key);
      return;
    }
    drawAdd(element, head, group, at);
    const items = group.entries.map((entry, index) => ({ key: entry.key, entry, index }));
    keyed(list, items, ({ key }) => makeEntry(element, key, at.readOnly), (child, { entry, index }) => {
      const name = entryLabel(group.name, index);
      const [line, scope] = child.children;
      child.setAttribute('aria-label', name);
      line.querySelector('.entry-label').textContent = name;
      line.querySelector('.drag-handle')?.setAttribute('aria-label', name);
      line.querySelector('.entry-remove')?.setAttribute('aria-label', `Remove ${name}`);
      // Whether it can be changed is part of how an entry is made.
      if (Boolean(line.querySelector('.entry-remove')) === at.readOnly) line.replaceChildren(...entryLine(element, entry.key, at.readOnly, name));
      drawScope(scope, entry, { entry: entry.key, label: { name: group.name, index }, readOnly: at.readOnly }, entry.key);
    });
  }

  function drawAdd(element, head, group, { label, readOnly }) {
    let add = head.querySelector('.entry-add');
    if (readOnly) {
      add?.remove();
      return;
    }
    if (!add) {
      add = h('button', { type: 'button', class: 'plain small entry-add' }, icon('add'), 'Add');
      add.addEventListener('click', () => addEntry(element));
      head.append(add);
    }
    add.setAttribute('aria-label', addButtonName(group.name, label?.name, label?.index));
  }

  function makeEntry(groupElement, key, readOnly) {
    return h('div', { class: 'entry', role: 'group' },
      h('div', { class: 'entry-head' }, ...entryLine(groupElement, key, readOnly)),
      h('div', { class: 'form-scope' }));
  }

  function entryLine(groupElement, key, readOnly, name = '') {
    const label = h('strong', { class: 'entry-label' }, name);
    if (readOnly) return [label];
    const remove = h('button', { type: 'button', class: 'panel-icon entry-remove', title: 'Remove', 'aria-label': `Remove ${name}` }, icon('delete'));
    remove.addEventListener('click', () => removeEntry(groupElement, key));
    return [
      h('button', { type: 'button', class: 'drag-handle', title: 'Drag to move, or use the arrow keys', 'aria-label': name }, icon('drag')),
      label,
      remove,
    ];
  }

  // Sending draws before it returns, so the focus can go to what is there then.

  function addEntry(element) {
    const { group, holder } = groups.get(element);
    const before = new Set(group.entries.map((entry) => entry.key));
    send({ event: 'add_entry', group: group.id, parent: holder });
    const added = groups.get(element).group.entries.find((entry) => !before.has(entry.key));
    // None was added when the item holds as many as it may. Rust says so.
    if (!added) return;
    const entry = childFor(element.children[1], added.key);
    if (!focusFirst(entry)) entry.querySelector('.entry-remove').focus();
  }

  function removeEntry(element, key) {
    const at = groups.get(element).group.entries.findIndex((entry) => entry.key === key);
    send({ event: 'remove_entry', key });
    const { entries } = groups.get(element).group;
    if (entries.some((entry) => entry.key === key)) return;
    const next = entries[at] ?? entries[at - 1];
    const target = next ? childFor(element.children[1], next.key).querySelector('.entry-remove') : element.querySelector('.entry-add');
    target.focus();
  }

  // The focus.

  const focusControl = ({ control }) => (control.focus ? control.focus() : control.target.focus());

  // Puts the focus in the first field within `element` that can be changed.
  function focusFirst(element = fields) {
    for (const record of shown.values()) {
      if (record.type === 'value' || !element.contains(record.control.target)) continue;
      focusControl(record);
      return true;
    }
    return false;
  }

  return {
    draw,
    clear,
    focusFirst: () => focusFirst(),
    focus(place) {
      const record = shown.get(placeKey(place));
      if (record) focusControl(record);
      return Boolean(record);
    },
    unfinished: () => [...shown.values()].some(({ control }) => control.unfinished?.()),
    commit() {
      for (const { control } of shown.values()) {
        if (control.target === document.activeElement) control.commit?.();
      }
    },
  };
}
