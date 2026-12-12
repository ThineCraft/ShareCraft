// The table's icons: small outlines drawn with the DOM, so no markup is written as text. Each is
// decorative; the button that holds it carries the name and the tooltip.

const SVG_NS = 'http://www.w3.org/2000/svg';

const PATHS = {
  sort: 'M7 4v16M3 16l4 4 4-4M17 20V4M13 8l4-4 4 4',
  ascending: 'M12 20V4M6 10l6-6 6 6',
  descending: 'M12 4v16M6 14l6 6 6-6',
  filter: 'M3 5h18l-7 8v6l-4 2v-8z',
  chevron: 'M9 6l6 6-6 6',
  edit: 'M4 20l4-1 11-11-3-3L5 16z',
  history: 'M3 12a9 9 0 1 0 3-6.7L3 8M3 3v5h5M12 7v5l3 2',
  pin: 'M9 3h6l-1 6 4 4H6l4-4zM12 13v8',
  delete: 'M4 7h16M9 7V4h6v3M6 7l1 13h10l1-13',
  open: 'M6 9l6 6 6-6',
  drag: 'M5 8h14M5 12h14M5 16h14',
};

/** An icon named `name`, one of the names above. */
export function icon(name) {
  const svg = document.createElementNS(SVG_NS, 'svg');
  svg.setAttribute('viewBox', '0 0 24 24');
  svg.setAttribute('aria-hidden', 'true');
  svg.setAttribute('focusable', 'false');
  svg.setAttribute('class', 'icon');
  svg.setAttribute('fill', 'none');
  svg.setAttribute('stroke', 'currentColor');
  svg.setAttribute('stroke-width', '2');
  svg.setAttribute('stroke-linecap', 'round');
  svg.setAttribute('stroke-linejoin', 'round');
  const path = document.createElementNS(SVG_NS, 'path');
  path.setAttribute('d', PATHS[name]);
  svg.append(path);
  return svg;
}
