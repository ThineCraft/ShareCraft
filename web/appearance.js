// Light or dark, as this viewer chose it: System (follow the device), Light or Dark. Loaded as a
// plain (not module) script in the <head> of every page, so it runs before the page is drawn and
// there is no flash of the wrong colours. The choice is kept per browser in localStorage; style.css
// colours everything with light-dark(), so setting color-scheme on <html> is all it takes.
// Editors inside file.html are separate documents and keep following the device.
//
// The page's scripts change it through `globalThis.sharecraftAppearance.set(choice)`.
(function () {
  'use strict';
  var KEY = 'sharecraft-appearance';
  var CHOICES = ['system', 'light', 'dark'];

  /** `stored` if it is a known choice, else 'system'. */
  function normalise(stored) {
    return CHOICES.indexOf(stored) >= 0 ? stored : 'system';
  }

  /**
   * The choice (`system`, `light` or `dark`; anything else counts as `system`) and the scheme it
   * shows (`light` or `dark`), given whether the device prefers dark.
   */
  function resolveAppearance(stored, systemPrefersDark) {
    var choice = normalise(stored);
    var scheme = choice === 'system' ? (systemPrefersDark ? 'dark' : 'light') : choice;
    return { choice: choice, scheme: scheme };
  }

  function read() {
    try {
      return normalise(globalThis.localStorage.getItem(KEY));
    } catch (e) {
      return 'system';
    }
  }

  var media = null;
  try {
    media = globalThis.matchMedia('(prefers-color-scheme: dark)');
  } catch (e) {
    media = null;
  }

  var current = read();

  function apply(choice) {
    var result = resolveAppearance(choice, Boolean(media && media.matches));
    var root = globalThis.document && globalThis.document.documentElement;
    if (root) {
      // Through CSSOM, which the page's Content-Security-Policy allows (a style attribute would not be).
      if (result.choice === 'system') root.style.removeProperty('color-scheme');
      else root.style.setProperty('color-scheme', result.scheme);
      root.setAttribute('data-appearance', result.scheme);
    }
    return result;
  }

  function set(choice) {
    current = normalise(choice);
    try {
      if (current === 'system') globalThis.localStorage.removeItem(KEY);
      else globalThis.localStorage.setItem(KEY, current);
    } catch (e) {
      // not kept (private window, blocked storage): it still applies to this page
    }
    return apply(current);
  }

  apply(current);
  if (media && media.addEventListener) {
    media.addEventListener('change', function () {
      if (current === 'system') apply(current);
    });
  }
  // Another tab of this browser changed it.
  if (globalThis.addEventListener) {
    globalThis.addEventListener('storage', function (event) {
      if (event.key !== KEY && event.key !== null) return;
      current = read();
      apply(current);
    });
  }

  // Motion (flee.js): Lively, Calm or Off, kept like the appearance; with no choice, Lively unless
  // the device asks for reduced motion. Shown on <html data-motion>.
  var MOTION_KEY = 'sharecraft-motion';
  var MOTIONS = ['lively', 'calm', 'off'];
  var reducedMedia = null;
  try {
    reducedMedia = globalThis.matchMedia('(prefers-reduced-motion: reduce)');
  } catch (e) {
    reducedMedia = null;
  }

  function readMotion() {
    try {
      var stored = globalThis.localStorage.getItem(MOTION_KEY);
      return MOTIONS.indexOf(stored) >= 0 ? stored : null;
    } catch (e) {
      return null;
    }
  }

  function motionNow() {
    var stored = readMotion();
    if (stored) return stored;
    return reducedMedia && reducedMedia.matches ? 'off' : 'lively';
  }

  function applyMotion() {
    var root = globalThis.document && globalThis.document.documentElement;
    var motion = motionNow();
    if (root) root.setAttribute('data-motion', motion);
    return motion;
  }

  function setMotion(choice) {
    try {
      if (MOTIONS.indexOf(choice) >= 0) globalThis.localStorage.setItem(MOTION_KEY, choice);
      else globalThis.localStorage.removeItem(MOTION_KEY);
    } catch (e) {
      // not kept: it still applies to this page
    }
    return applyMotion();
  }

  applyMotion();
  if (reducedMedia && reducedMedia.addEventListener) reducedMedia.addEventListener('change', applyMotion);
  if (globalThis.addEventListener) {
    globalThis.addEventListener('storage', function (event) {
      if (event.key === MOTION_KEY || event.key === null) applyMotion();
    });
  }

  // The side this page comes in from (flee.js keeps it for one change of page): read here, in
  // the head, because 'pagereveal' comes before the page's modules run. Motion Off drops the
  // crossfade altogether.
  var direction = null;
  try {
    direction = globalThis.sessionStorage.getItem('sharecraft-direction');
    globalThis.sessionStorage.removeItem('sharecraft-direction');
  } catch (e) {
    direction = null;
  }
  if (globalThis.addEventListener) {
    globalThis.addEventListener('pagereveal', function (event) {
      var transition = event.viewTransition;
      if (!transition) return;
      transition.ready.catch(function () {});
      transition.finished.catch(function () {});
      if (motionNow() === 'off') return transition.skipTransition();
      // Back and Forward in the browser: back comes in from the left, forward from the right.
      // The stored side is for the first arrival only; a page shown again from memory goes by
      // whether it was reached with Back or Forward.
      var side = direction;
      direction = null;
      var nav = globalThis.navigation;
      if (!side && nav) side = traverseDirection(nav.activation, nav.currentEntry ? nav.currentEntry.index : -1);
      if (side && transition.types) transition.types.add(side);
    });
  }

  /**
   * The side a page reached with Back or Forward comes in from ('up' for back, 'deeper' for
   * forward), from the Navigation API's activation; null for any other arrival.
   */
  function traverseDirection(activation, currentIndex) {
    if (!activation || activation.navigationType !== 'traverse' || !activation.from) return null;
    // The arrival's own entry may read -1; the current entry is the same place.
    var to = activation.entry && activation.entry.index >= 0 ? activation.entry.index : currentIndex;
    if (!(activation.from.index >= 0) || !(to >= 0)) return null;
    return activation.from.index > to ? 'up' : 'deeper';
  }

  globalThis.sharecraftMotion = { KEY: MOTION_KEY, CHOICES: MOTIONS.slice(), get: motionNow, set: setMotion, traverseDirection: traverseDirection };

  globalThis.sharecraftAppearance = {
    KEY: KEY,
    CHOICES: CHOICES.slice(),
    resolveAppearance: resolveAppearance,
    get: function () {
      return current;
    },
    set: set,
  };
})();
