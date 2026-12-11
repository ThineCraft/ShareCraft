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

const dateTime = (text) => {
  const match = /^(\d{4}-\d{2}-\d{2})T\d{2}:\d{2}(?::\d{2}(?:\.\d{1,9})?)?(?:Z|[+-]\d{2}:\d{2})$/.exec(text);
  if (!match || !actualDate(match[1])) return null;
  const date = new Date(text);
  return Number.isNaN(date.getTime()) ? null : date;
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

const decimalParts = (text) => {
  const match = /^([+-]?)(\d*)(?:\.(\d*))?$/.exec(text);
  if (!match || (!match[2] && !match[3])) return null;
  const whole = match[2].replace(/^0+/, '') || '0';
  const fraction = (match[3] ?? '').replace(/0+$/, '');
  const zero = whole === '0' && fraction === '';
  return { negative: match[1] === '-' && !zero, whole, fraction };
};

const canonicalDecimal = (parts, decimals) => {
  const fraction = Number.isInteger(decimals)
    ? parts.fraction.padEnd(decimals, '0')
    : parts.fraction;
  const unsigned = fraction ? `${parts.whole}.${fraction}` : parts.whole;
  return parts.negative ? `-${unsigned}` : unsigned;
};

const compareDecimals = (left, right) => {
  if (left.negative !== right.negative) return left.negative ? -1 : 1;
  const width = Math.max(left.fraction.length, right.fraction.length);
  const magnitude = left.whole.length - right.whole.length
    || left.whole.localeCompare(right.whole)
    || left.fraction.padEnd(width, '0').localeCompare(right.fraction.padEnd(width, '0'));
  return left.negative ? -magnitude : magnitude;
};

const numberValue = (text, kind) => {
  if (!/^[+-]?(?:\d+(?:\.\d*)?|\.\d+)$/.test(text)) return { ok: false, reason: 'Enter a number.' };
  const parts = decimalParts(text);
  if (!parts) return { ok: false, reason: 'Enter a number.' };
  if (Number.isInteger(kind.decimals) && parts.fraction.length > kind.decimals) {
    return { ok: false, reason: `Use at most ${kind.decimals} decimal places.` };
  }
  if (!Number.isInteger(kind.decimals) && parts.fraction.length > 10) {
    return { ok: false, reason: 'Enter no more than 10 digits after the decimal point.' };
  }
  const min = kind.min === null || kind.min === undefined ? null : decimalParts(String(kind.min));
  const max = kind.max === null || kind.max === undefined ? null : decimalParts(String(kind.max));
  if (min && compareDecimals(parts, min) < 0) return { ok: false, reason: `Enter ${kind.min} or more.` };
  if (max && compareDecimals(parts, max) > 0) return { ok: false, reason: `Enter ${kind.max} or less.` };
  if (kind.kind === 'currency') {
    if (parts.whole.length > 15) return { ok: false, reason: 'Enter no more than 15 digits before the decimal point.' };
  }
  return { ok: true, value: canonicalDecimal(parts, kind.decimals) };
};

const selectedValues = (kind, input) => {
  const allowed = new Set(kind.choices.map((choice) => choice.value));
  const values = Array.isArray(input)
    ? input.map(String)
    : allowed.has(input) || !kind.multiple
      ? [input]
      : input.split(',').map((value) => value.trim()).filter(Boolean);
  if (values.some((value) => !allowed.has(value))) return { ok: false, reason: 'Choose a value from the list.' };
  return { ok: true, value: kind.multiple ? values : values[0] };
};

/** Parses one form value into its item-JSON representation, or gives a refusal reason. */
export function parseInput(column, input) {
  const kind = column.kind;
  const text = typeof input === 'string' ? input : input == null ? '' : String(input);
  if (kind.kind !== 'text' && text.trim() === '') return { ok: true, value: null };

  switch (kind.kind) {
    case 'text':
      return [...text].length <= kind.max_length
        ? { ok: true, value: text }
        : { ok: false, reason: `Use ${kind.max_length} characters or fewer.` };
    case 'number':
    case 'currency':
      return numberValue(text.trim(), kind);
    case 'date': {
      const value = text.trim();
      if (kind.time) {
        return dateTime(value) ? { ok: true, value } : { ok: false, reason: 'Enter a real date and time with its time zone.' };
      }
      return actualDate(value) ? { ok: true, value } : { ok: false, reason: 'Enter a real date as YYYY-MM-DD.' };
    }
    case 'yes_no': {
      if (typeof input === 'boolean') return { ok: true, value: input };
      const value = text.trim().toLowerCase();
      if (['true', 'yes', '1'].includes(value)) return { ok: true, value: true };
      if (['false', 'no', '0'].includes(value)) return { ok: true, value: false };
      return { ok: false, reason: 'Choose yes or no.' };
    }
    case 'choice':
      return selectedValues(kind, input);
    case 'person':
      if (input && typeof input === 'object') return { ok: true, value: structuredClone(input) };
      return { ok: false, reason: 'Choose a person.' };
    case 'lookup':
      if (input && typeof input === 'object') return { ok: true, value: structuredClone(input) };
      return { ok: false, reason: 'Choose an item.' };
    default:
      return { ok: false, reason: 'This column kind is not supported.' };
  }
}
