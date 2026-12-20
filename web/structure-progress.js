// What the list page says while its columns are being changed: the notice about the structure, and the
// text of the chip that finds the items that need correcting.

const number = (count, language = 'en') => new Intl.NumberFormat(language).format(count);

const columnName = (migration) => migration?.name || 'a column';

/**
 * The sentence for the unfinished migrations of a list, as `GET /api/lists/{id}` gives them
 * (`{column, name, state, copied, total}`). The copy tells how far it is; the later steps say what is
 * being done. Empty when nothing is going on.
 */
export function progressText(migrations, language = 'en') {
  if (!Array.isArray(migrations) || migrations.length === 0) return '';
  const sentences = migrations.map((migration) => {
    const name = columnName(migration);
    switch (migration.state) {
      case 'copying':
        // Nothing to copy (no items): there is no progress to show.
        if (!migration.total) return '';
        return `Converting ${name}: ${number(migration.copied, language)} of ${number(migration.total, language)}`;
      case 'indexing':
        return `Preparing the new column ${name}.`;
      case 'switching':
        return `Switching ${name} to its new kind.`;
      case 'dropping':
        return 'Tidying up a column.';
      case 'failed':
        return `Converting ${name} stopped. An administrator can try again from the type.`;
      default:
        return `Changing ${name}.`;
    }
  });
  // A copy that is followed by another sentence ends in a full stop.
  const shown = sentences.filter((text) => text !== '');
  return shown.map((text, index) => (index < shown.length - 1 && !text.endsWith('.') ? `${text}.` : text)).join(' ');
}

/** The notice under the page's crumbs: the progress, or the plain notice, or nothing. */
export function structureStatusText({ pending, migrations } = {}, language = 'en') {
  const progress = progressText(migrations, language);
  if (progress) return progress;
  return pending ? 'Updating structure' : '';
}

/** The text of the chip that shows only the items that need correcting; empty when there are none. */
export function flaggedChipText(count, language = 'en') {
  return count > 0 ? `Needs correcting (${number(count, language)})` : '';
}
