// A small page for node tests of modules that draw: elements with attributes, children, events that
// bubble, and the keyboard focus. It copies the one browser habit these modules must cope with:
// taking the focused element out of the page, or moving it, takes the focus away and fires `blur`.
// Nothing is laid out, so widths are given by the test. This file holds no tests of its own; its
// name keeps it out of the package.

const COMPOUND = /^([a-z0-9]+)?((?:\.[\w-]+|\[[\w-]+(?:=[^\]]*)?\])*)$/i;

function matches(element, selector) {
  return selector.split(',').some((part) => {
    const found = COMPOUND.exec(part.trim());
    if (!found) throw new Error(`the stand-in cannot read the selector ${part}`);
    const [, tag, rest] = found;
    if (tag && element.tagName !== tag.toUpperCase()) return false;
    return (rest.match(/\.[\w-]+|\[[^\]]*\]/g) ?? []).every((piece) => {
      if (piece.startsWith('.')) return element.classList.contains(piece.slice(1));
      const [name, value] = piece.slice(1, -1).split('=');
      return element.hasAttribute(name)
        && (value === undefined || element.getAttribute(name) === value.replaceAll('"', ''));
    });
  });
}

const attributeOf = (key) => `data-${key.replace(/[A-Z]/g, (letter) => `-${letter.toLowerCase()}`)}`;

class Node {
  parentElement = null;

  get isConnected() {
    let at = this;
    while (at.parentElement) at = at.parentElement;
    return at === globalThis.document?.body;
  }

  remove() {
    const parent = this.parentElement;
    if (!parent) return;
    const active = globalThis.document.activeElement;
    const focused = this.contains(active) ? active : null;
    parent.childNodes.splice(parent.childNodes.indexOf(this), 1);
    this.parentElement = null;
    if (focused) focused.blur();
  }

  contains(other) {
    for (let at = other; at; at = at.parentElement) if (at === this) return true;
    return false;
  }
}

class Text extends Node {
  constructor(text) {
    super();
    this.textContent = text;
  }
}

class Element extends Node {
  constructor(tag) {
    super();
    this.tagName = tag.toUpperCase();
    this.attributes = new Map();
    this.childNodes = [];
    this.listeners = new Map();
    this.style = {};
    this.value = '';
    this.readOnly = false;
    this.dataset = new Proxy({}, {
      get: (_, key) => this.getAttribute(attributeOf(key)) ?? undefined,
      set: (_, key, value) => {
        this.setAttribute(attributeOf(key), value);
        return true;
      },
      deleteProperty: (_, key) => {
        this.removeAttribute(attributeOf(key));
        return true;
      },
    });
    const names = () => new Set((this.getAttribute('class') ?? '').split(' ').filter(Boolean));
    this.classList = {
      contains: (name) => names().has(name),
      toggle: (name, on) => {
        const set = names();
        if (on) set.add(name);
        else set.delete(name);
        this.setAttribute('class', [...set].join(' '));
      },
      add: (name) => this.classList.toggle(name, true),
      remove: (name) => this.classList.toggle(name, false),
    };
  }

  setAttribute(name, value) {
    if (name === 'style') throw new Error('no style attribute is ever set');
    this.attributes.set(name, String(value));
  }

  getAttribute(name) {
    return this.attributes.get(name) ?? null;
  }

  hasAttribute(name) {
    return this.attributes.has(name);
  }

  removeAttribute(name) {
    this.attributes.delete(name);
  }

  get hidden() {
    return this.hasAttribute('hidden');
  }

  set hidden(on) {
    if (on) this.setAttribute('hidden', '');
    else this.removeAttribute('hidden');
  }

  get title() {
    return this.getAttribute('title') ?? '';
  }

  set title(text) {
    this.setAttribute('title', text);
  }

  set tabIndex(index) {
    this.setAttribute('tabindex', index);
  }

  get children() {
    return this.childNodes.filter((node) => node instanceof Element);
  }

  get firstElementChild() {
    return this.children[0] ?? null;
  }

  get nextElementSibling() {
    const { children } = this.parentElement;
    return children[children.indexOf(this) + 1] ?? null;
  }

  get textContent() {
    return this.childNodes.map((node) => node.textContent).join('');
  }

  set textContent(text) {
    this.replaceChildren(...(text === '' ? [] : [String(text)]));
  }

  set innerHTML(_) {
    throw new Error('innerHTML is never used');
  }

  append(...nodes) {
    for (const node of nodes) this.insertBefore(node, null);
  }

  insertBefore(given, before) {
    const node = given instanceof Node ? given : new Text(String(given));
    node.remove();
    this.childNodes.splice(before ? this.childNodes.indexOf(before) : this.childNodes.length, 0, node);
    node.parentElement = this;
  }

  replaceChildren(...nodes) {
    for (const child of [...this.childNodes]) child.remove();
    this.append(...nodes);
  }

  closest(selector) {
    for (let at = this; at; at = at.parentElement) if (matches(at, selector)) return at;
    return null;
  }

  querySelectorAll(selector) {
    return this.children.flatMap((child) => [
      ...(matches(child, selector) ? [child] : []),
      ...child.querySelectorAll(selector),
    ]);
  }

  querySelector(selector) {
    return this.querySelectorAll(selector)[0] ?? null;
  }

  /** A copy with all its children, without listeners, as the browser makes it. */
  cloneNode() {
    const copy = new Element(this.tagName);
    for (const [name, value] of this.attributes) copy.setAttribute(name, value);
    copy.append(...this.childNodes.map((node) => (node instanceof Text ? node.textContent : node.cloneNode())));
    return copy;
  }

  getBoundingClientRect() {
    return { width: 0 };
  }

  addEventListener(type, listener) {
    this.listeners.set(type, [...(this.listeners.get(type) ?? []), listener]);
  }

  /** Sends an event from this element up to the document. Returns the event. */
  fire(type, fields = {}) {
    const event = {
      type,
      target: this,
      button: 0,
      defaultPrevented: false,
      preventDefault() {
        this.defaultPrevented = true;
      },
      ...fields,
    };
    const path = [];
    for (let at = this; at; at = at.parentElement) path.push(at);
    path.push(globalThis.document);
    for (const at of type === 'blur' ? [this] : path) {
      for (const listener of at.listeners.get(type) ?? []) listener(event);
    }
    return event;
  }

  get focusable() {
    return this.isConnected
      && !this.closest('[hidden]')
      && (['BUTTON', 'INPUT', 'SELECT'].includes(this.tagName) || this.hasAttribute('tabindex'));
  }

  /** Opens a dialog. Closing it gives the focus back to what had it. */
  showModal() {
    this.open = true;
    this.before = globalThis.document.activeElement;
  }

  close() {
    this.open = false;
    this.before.focus();
    this.fire('close');
  }

  focus() {
    const active = globalThis.document.activeElement;
    if (!this.focusable || active === this) return;
    active.blur();
    globalThis.document.activeElement = this;
  }

  blur() {
    if (globalThis.document.activeElement !== this) return;
    globalThis.document.activeElement = globalThis.document.body;
    this.fire('blur');
  }

  /** A press of the main button: it moves the focus, as a real one does, and then clicks. */
  press() {
    this.pressDown();
    this.pressUp();
  }

  pressDown() {
    this.fire('pointerdown');
    this.mouseDown();
  }

  pressUp() {
    this.fire('pointerup');
    this.mouseUp();
  }

  /** The second half of a press. After a finger's it comes once the finger is up. */
  mouseDown() {
    this.fire('mousedown');
    const target = this.closest('button, input, select, [tabindex]');
    if (target) target.focus();
    else globalThis.document.activeElement.blur();
  }

  mouseUp() {
    this.fire('mouseup');
    this.fire('click');
  }
}

/** Puts a new, empty page in place as `document` and returns it. */
export function standInPage() {
  const body = new Element('body');
  const page = {
    body,
    activeElement: body,
    fonts: new Element('fonts'),
    listeners: new Map(),
    createElement: (tag) => new Element(tag),
    createElementNS: (_, tag) => new Element(tag),
    addEventListener: body.addEventListener,
  };
  globalThis.document = page;
  return page;
}
