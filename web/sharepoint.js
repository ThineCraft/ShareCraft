// The Microsoft 365 / SharePoint parts of the pages: the pure helpers (the setup steps, the grant
// request, the rows, the sentences). The pages are sharing.js (settings), site.js (connect) and
// library-settings.js and library.js (the source). A client secret never passes through here: the
// server never answers one, only whether it is set and when it ends.

export const SETUP_STEPS = [
  'In Microsoft Entra, create an app registration for ShareCraft. Choose a single tenant.',
  'Add the application permission Sites.Selected for Microsoft Graph.',
  'Grant admin consent for that permission.',
  'Make a client secret. Note the day it ends.',
  'Grant the app read access to each SharePoint site you want to use, with the request shown after you approve a library.',
];

export const SETUP_WARNING =
  'Grant the app access to the whole site. A grant on a single list or library breaks that library\'s inheritance of permissions in SharePoint, so ask for the site only.';

export const SECRET_NOTE = 'The client secret is stored in the secret store and never shown again. Leave it empty to keep the one that is set.';

export const GRANT_HELP =
  'This request gives ShareCraft read access to the site. Send it in Graph Explorer as an administrator who may grant access. Then choose Check.';

export const APPROVE_AGAIN_NOTE =
  'Approving a library again does not reconnect a library that was disconnected. Reconnect it from the site.';

export const CONNECT_SENTENCE =
  'Everyone you give access to this library in ShareCraft can read its files, whatever SharePoint allows them. Folders with their own SharePoint permissions are left out.';

export const CONNECT_HINT =
  'Files stay in SharePoint: ShareCraft reads one when someone opens it. In this release the library is read-only.';

export const SOURCE_INTRO =
  'This library shows the files in a SharePoint library. Files stay in SharePoint and open from there when someone asks for them. In this release the library is read-only.';

export const SOURCE_DISCONNECT =
  'Disconnect this SharePoint library? Its files leave this library and go to the recycle bin without their content. Nothing in SharePoint is changed.';

export const RESTRICTED_LABEL = 'Show folders that have their own SharePoint permissions';

export const RESTRICTED_NOTE =
  'Anyone with access to this library in ShareCraft can then read those folders, whatever SharePoint allows them.';

/** The request to send in Graph Explorer to grant the app read access to a site. Nothing secret. */
export function graphExplorerRequest(siteId, clientId) {
  const body = { roles: ['read'], grantedToIdentities: [{ application: { id: clientId, displayName: 'ShareCraft' } }] };
  return [
    `POST https://graph.microsoft.com/v1.0/sites/${siteId}/permissions`,
    'Content-Type: application/json',
    '',
    JSON.stringify(body, null, 2),
  ].join('\n');
}

/** Whether `text` is the form of an Entra application (client) id. */
export function validClientId(text) {
  return typeof text === 'string' && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(text.trim());
}

/** The date in a secret's end field as `YYYY-MM-DD`, '' for none, or null for something else. */
export function expiryOf(text) {
  const typed = typeof text === 'string' ? text.trim() : '';
  if (typed === '') return '';
  return /^\d{4}-\d{2}-\d{2}$/.test(typed) && !Number.isNaN(new Date(`${typed}T00:00:00Z`).getTime()) ? typed : null;
}

/** The rows of the tenants table. Nothing but the facts the server gave is copied. */
export function tenantRows(tenants, when = (text) => String(text ?? '')) {
  return (Array.isArray(tenants) ? tenants : []).map((tenant) => ({
    id: tenant.id,
    name: tenant.name,
    address: tenant.host,
    clientId: tenant.client_id,
    secret: secretLine(tenant, when),
    warning: typeof tenant.secret_warning === 'string' ? tenant.secret_warning : '',
    libraries: Number(tenant.libraries_using) || 0,
  }));
}

/** "Set. Expires …": what is known of a tenant's secret, never the secret. */
export function secretLine(tenant, when = (text) => String(text ?? '')) {
  if (!tenant?.secret_set) return 'Not set';
  return tenant.secret_expires ? `Set. Expires ${when(tenant.secret_expires)}` : 'Set. No end date recorded';
}

/** The site's name in a library's address (`team` for .../sites/team/Documents); the host when it names none. */
export function siteNameOf(address) {
  try {
    const url = new URL(address);
    const parts = url.pathname.split('/').filter(Boolean);
    const at = parts.findIndex((part) => part.toLowerCase() === 'sites' || part.toLowerCase() === 'teams');
    const name = at >= 0 ? parts[at + 1] : '';
    return name ? decodeURIComponent(name) : url.host;
  } catch {
    return '';
  }
}

/** The rows of the approved libraries table. The site key Graph uses stays out of sight. */
export function libraryRows(libraries) {
  return (Array.isArray(libraries) ? libraries : []).map((library) => ({
    id: library.id,
    name: library.name,
    site: siteNameOf(library.address) || 'A SharePoint site',
    siteKey: library.site_id,
    address: library.address,
    tenant: library.tenant_name ?? '',
    connected: (Array.isArray(library.connected) ? library.connected : []).map((entry) => ({ id: entry.id, name: entry.name })),
  }));
}

/** "2 libraries", "None" for the ShareCraft libraries connected through an approval. */
export function connectedText(connected) {
  const names = (Array.isArray(connected) ? connected : []).map((entry) => entry.name);
  return names.length === 0 ? 'None' : names.join(', ');
}

/** The question before a library's approval is withdrawn. */
export function withdrawQuestion(name, connected) {
  const count = Array.isArray(connected) ? connected.length : 0;
  return count > 0
    ? `Stop approving ${name}? ${count} ${count === 1 ? 'library reads' : 'libraries read'} from it. They stop opening files at once and keep what they show. Nothing in SharePoint is changed.`
    : `Stop approving ${name}? Nothing in SharePoint is changed.`;
}

/** The question before a tenant is removed. */
export const removeTenantQuestion = (name) =>
  `Remove the Microsoft 365 connection ${name}? Its client secret is deleted here. Nothing in Microsoft 365 is changed.`;

/** The sentence for an answer to a settings change; the server's own sentence where it gives one. */
export function microsoftErrorText(code, data) {
  const message = typeof data?.message === 'string' ? data.message.trim() : '';
  switch (code) {
    case 'invalid_name':
      return 'Give the connection a name of 1 to 80 characters.';
    case 'invalid_request':
      return 'Check the address, the application (client) id and the client secret. The id looks like 00000000-0000-0000-0000-000000000000.';
    case 'secret_store_unavailable':
      return 'The secret store could not be reached. Nothing was saved. Try again in a moment.';
    case 'tenant_in_use':
    case 'tenant_exists':
    case 'library_already_approved':
    case 'tenant_sign_in_failed':
    case 'library_not_found':
    case 'microsoft365_unreachable':
      return message || 'This could not be done. Try again in a moment.';
    default:
      return message;
  }
}

/** What "Check" found, as the one sentence to show. */
export function checkText(answer) {
  if (typeof answer?.message === 'string' && answer.message !== '') return answer.message;
  return answer?.ok ? 'ShareCraft can read this library.' : 'ShareCraft cannot read this library.';
}

/** Whether a check or an approval says the grant is missing, and so the request should be shown. */
export function needsGrant(answer) {
  return (answer?.reason === 'not_granted' || answer?.error === 'library_not_granted') && Boolean(answer?.site_id) && Boolean(answer?.client_id);
}

// ---- the source of a connected library ----

/** The hidden counts in plain words; the keys are the server's, kinds with no count are left out. */
const HIDDEN_WORDS = [
  ['restricted', 'file in a folder with its own SharePoint permissions', 'files in folders with their own SharePoint permissions'],
  ['packages', 'notebook or other package', 'notebooks or other packages'],
  ['flagged', 'file SharePoint marked as unsafe', 'files SharePoint marked as unsafe'],
  ['system', 'temporary lock file', 'temporary lock files'],
  ['types', 'file of a type this library does not take', 'files of types this library does not take'],
  ['names', 'file with a name ShareCraft cannot use', 'files with names ShareCraft cannot use'],
  ['size', 'file that is too large', 'files that are too large'],
  ['long', 'file with a path that is too long', 'files with paths that are too long'],
];

/** One plain line for each kind of hidden item the server counted. */
export function sharePointHiddenLines(hiddenBy) {
  if (hiddenBy === null || typeof hiddenBy !== 'object') return [];
  const lines = [];
  for (const [key, one, many] of HIDDEN_WORDS) {
    const count = Number(hiddenBy[key]);
    if (Number.isFinite(count) && count > 0) lines.push(`${count.toLocaleString('en-GB')} ${count === 1 ? one : many}`);
  }
  return lines;
}

const READ_ONLY = 'This library cannot be changed here.';
const LAST_UPDATE = `Files shown are from the last update. ${READ_ONLY}`;
const UNREACHABLE = 'SharePoint could not be reached. Files already opened still open; others will not until it is back.';
const NOT_CONNECTED = 'This library has stopped reading from SharePoint. Ask an administrator.';
const WITHDRAWN ='This library is no longer approved, so its files cannot be opened. Ask an administrator.';

/** The headline, supporting sentence and tone of a SharePoint library; `age` is the check's age text. */
export function sharePointSummary(source, age = '') {
  const state = source?.state;
  const why = typeof source?.last_error === 'string' ? source.last_error.trim() : '';
  const sentence = why !== '' && /[.!?]$/.test(why);
  if (source?.approved === false) {
    return { headline: WITHDRAWN, detail: LAST_UPDATE, tone: 'attention' };
  }
  // Stopped for a reason of the server's: a refused sign-in, a refusal from SharePoint, a
  // connected folder that is gone, or an approval withdrawn. Its own sentence says which.
  if (state === 'not_connected') {
    return { headline: sentence ? why : NOT_CONNECTED, detail: LAST_UPDATE, tone: 'attention' };
  }
  if (state === 'ok') {
    return {
      headline: `Shows the files in ${source.library_name ?? 'a SharePoint library'}.`,
      detail: `${age ? `Checked ${age}. ` : ''}Files open from SharePoint when you ask for them. ${READ_ONLY}`,
      tone: 'ok',
    };
  }
  if (state === 'connecting') {
    return { headline: 'Connecting…', detail: `Files will appear after the first listing. ${READ_ONLY}`, tone: 'working' };
  }
  if (state === 'syncing') return { headline: 'Updating…', detail: LAST_UPDATE, tone: 'working' };
  if (state === 'rate_limited') {
    return { headline: 'Waiting for SharePoint. It asked ShareCraft to slow down.', detail: LAST_UPDATE, tone: 'attention' };
  }
  return { headline: sentence ? why : UNREACHABLE, detail: LAST_UPDATE, tone: 'attention' };
}

/**
 * What the file details say of a SharePoint file: who has it checked out, in a plain sentence,
 * and the file's page in SharePoint (only an https address; the server gives it to the library's
 * owners only). Each is empty when not known.
 */
export function sharePointFileNote(external) {
  const who = typeof external?.checked_out_by === 'string' ? external.checked_out_by.trim() : '';
  let url = '';
  try {
    const parsed = new URL(typeof external?.sharepoint_url === 'string' ? external.sharepoint_url : '');
    if (parsed.protocol === 'https:') url = parsed.href;
  } catch {
    url = '';
  }
  return { checkedOut: who ? `Checked out in SharePoint by ${who}.` : '', url, linkText: 'Open in SharePoint' };
}

/** The mark of an unavailable SharePoint file, never colour alone. */
export const SHAREPOINT_UNAVAILABLE_TEXT = {
  gone: 'Not in SharePoint',
  denied: 'Access refused',
  offline: 'SharePoint not reachable',
  changing: 'Changing, try again',
  too_large: 'Too large to open',
  not_approved: 'Library not approved',
  locked: 'Locked in SharePoint',
  flagged: 'Marked unsafe by SharePoint',
};
