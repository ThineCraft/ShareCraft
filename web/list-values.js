const decimalOptions = (decimals) =>
  Number.isInteger(decimals) ? { minimumFractionDigits: decimals, maximumFractionDigits: decimals } : {};

const actualDate = (text) => {
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(text);
  if (!match) return null;
  const [, yearText, monthText, dayText] = match;
  const year = Number(yearText);
  const month = Number(monthText);
  const day = Number(dayText);
  const date = new Date(0);
  date.setUTCFullYear(year, month - 1, day);
  date.setUTCHours(0, 0, 0, 0);
  return date.getUTCFullYear() === year && date.getUTCMonth() === month - 1 && date.getUTCDate() === day ? date : null;
};

const zonedParts = (instant, timeZone) => Object.fromEntries(
  new Intl.DateTimeFormat('en-CA', {
    timeZone,
    calendar: 'iso8601',
    numberingSystem: 'latn',
    hourCycle: 'h23',
    year: 'numeric',
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
  }).formatToParts(instant)
    .filter((part) => part.type !== 'literal')
    .map((part) => [part.type, Number(part.value)]),
);

const pad = (value, width = 2) => String(value).padStart(width, '0');

const wallClock = (parts, milliseconds = 0) =>
  `${pad(parts.year, 4)}-${pad(parts.month)}-${pad(parts.day)}T${pad(parts.hour)}:${pad(parts.minute)}:${pad(parts.second)}`
  + (milliseconds ? `.${pad(milliseconds, 3)}` : '');

const parsedWallClock = (text) => {
  const match = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2})(?::(\d{2})(?:\.(\d{1,3}))?)?$/.exec(text);
  if (!match || !actualDate(`${match[1]}-${match[2]}-${match[3]}`)) return null;
  const parts = {
    year: Number(match[1]),
    month: Number(match[2]),
    day: Number(match[3]),
    hour: Number(match[4]),
    minute: Number(match[5]),
    second: Number(match[6] ?? 0),
    millisecond: Number((match[7] ?? '').padEnd(3, '0')),
  };
  if (parts.hour > 23 || parts.minute > 59 || parts.second > 59) return null;
  return parts;
};

const localEpoch = (parts) => Date.UTC(
  parts.year,
  parts.month - 1,
  parts.day,
  parts.hour,
  parts.minute,
  parts.second,
  parts.millisecond ?? 0,
);

const zoneOffset = (instant, timeZone) => {
  const parts = zonedParts(instant, timeZone);
  const wholeSecond = instant.getTime() - instant.getMilliseconds();
  return localEpoch(parts) - wholeSecond;
};

const isoInstant = (milliseconds) => new Date(milliseconds).toISOString().replace('.000Z', 'Z');

/** Converts a stored UTC instant to the account-zone wall clock used by `datetime-local`. */
export function dateTimeInput(value, timeZone) {
  if (!value) return '';
  const instant = new Date(value);
  if (Number.isNaN(instant.getTime())) return '';
  return wallClock(zonedParts(instant, timeZone), instant.getUTCMilliseconds());
}

/**
 * Converts an account-zone wall clock to UTC. Overlaps choose the earlier instant; gaps move
 * forward by the gap, matching the wall-clock behavior people get from native date controls.
 */
export function dateTimeValue(value, timeZone) {
  if (!value) return '';
  const wanted = parsedWallClock(value);
  if (!wanted) return null;
  const wantedEpoch = localEpoch(wanted);
  const offsets = new Set();
  for (let hours = -48; hours <= 48; hours += 6) {
    const sample = new Date(wantedEpoch + hours * 3_600_000);
    offsets.add(zoneOffset(sample, timeZone));
  }
  const candidates = [...offsets].map((offset) => {
    const instant = wantedEpoch - offset;
    const shown = zonedParts(new Date(instant), timeZone);
    const shownEpoch = localEpoch({ ...shown, millisecond: wanted.millisecond });
    return { instant, difference: shownEpoch - wantedEpoch };
  });
  const exact = candidates.filter((candidate) => candidate.difference === 0).sort((a, b) => a.instant - b.instant);
  if (exact.length) return isoInstant(exact[0].instant);
  const afterGap = candidates.filter((candidate) => candidate.difference > 0)
    .sort((a, b) => a.difference - b.difference || a.instant - b.instant);
  return afterGap.length ? isoInstant(afterGap[0].instant) : null;
}

const names = (value, property) => {
  const entries = Array.isArray(value) ? value : [value];
  return entries.map((entry) => entry?.[property] ?? '').filter(Boolean).join(', ');
};

/** Plain shown text for a scalar or collection of person/lookup display objects. */
export function shownText(value) {
  const entries = Array.isArray(value) ? value : [value];
  return entries
    .map((entry) => {
      if (entry && typeof entry === 'object') return entry.shown ?? entry.name ?? '';
      return entry ?? '';
    })
    .filter((entry) => entry !== '')
    .join(', ');
}

/** Formats one JSON value for a list cell in the viewer's locale and time zone. */
export function formatValue(column, value, locale, timeZone) {
  if (value === null || value === undefined) return '';
  const kind = column.kind;
  switch (kind.kind) {
    case 'text':
      return String(value);
    case 'number':
      return new Intl.NumberFormat(locale, decimalOptions(kind.decimals)).format(value);
    case 'currency':
      try {
        return new Intl.NumberFormat(locale, {
          style: 'currency',
          currency: kind.code,
          currencyDisplay: 'code',
          ...decimalOptions(kind.decimals),
        }).format(value);
      } catch (error) {
        if (!(error instanceof RangeError)) throw error;
        return `${value} ${kind.code}`.trim();
      }
    case 'date': {
      const date = kind.time ? new Date(value) : actualDate(String(value));
      if (!date || Number.isNaN(date.getTime())) return '';
      return new Intl.DateTimeFormat(locale, kind.time
        ? { dateStyle: 'medium', timeStyle: 'short', timeZone }
        : { dateStyle: 'medium', timeZone: 'UTC' }).format(date);
    }
    case 'yes_no':
      return value ? 'Yes' : 'No';
    case 'choice':
      return (Array.isArray(value) ? value : [value]).join(', ');
    case 'person':
      return names(value, 'name');
    case 'lookup':
      return names(value, 'shown');
    default:
      return String(value);
  }
}
