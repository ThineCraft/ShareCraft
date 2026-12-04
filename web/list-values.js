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

const names = (value, property) => {
  const entries = Array.isArray(value) ? value : [value];
  return entries.map((entry) => entry?.[property] ?? '').filter(Boolean).join(', ');
};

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
      return new Intl.NumberFormat(locale, {
        style: 'currency',
        currency: kind.code,
        currencyDisplay: 'code',
        ...decimalOptions(kind.decimals),
      }).format(value);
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

const numberValue = (text, kind) => {
  if (!/^[+-]?(?:\d+(?:\.\d*)?|\.\d+)$/.test(text)) return { ok: false, reason: 'Enter a number.' };
  const fraction = text.split('.')[1] ?? '';
  if (Number.isInteger(kind.decimals) && fraction.length > kind.decimals) {
    return { ok: false, reason: `Use at most ${kind.decimals} decimal places.` };
  }
  const value = Number(text);
  if (!Number.isFinite(value)) return { ok: false, reason: 'Enter a finite number.' };
  if (kind.min !== null && kind.min !== undefined && value < Number(kind.min)) return { ok: false, reason: `Enter ${kind.min} or more.` };
  if (kind.max !== null && kind.max !== undefined && value > Number(kind.max)) return { ok: false, reason: `Enter ${kind.max} or less.` };
  if (kind.kind === 'currency') {
    const integerDigits = text.replace(/^[+-]/, '').split('.')[0].replace(/^0+/, '').length || 1;
    if (integerDigits > 15) return { ok: false, reason: 'Enter no more than 15 digits before the decimal point.' };
  }
  return { ok: true, value: text };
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
      return text.length <= kind.max_length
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
