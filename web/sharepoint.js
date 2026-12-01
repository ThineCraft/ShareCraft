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
    setUpBy: tenant.set_up_by === 'signin' ? 'signin' : 'manual',
    checkPending: tenant.check_pending === true,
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

/** The question before a tenant is removed. A connection made by sign-in also leaves its app in Entra. */
export const removeTenantQuestion = (name, setUpBy = 'manual') =>
  `Remove the Microsoft 365 connection ${name}? Its client secret is deleted here. Nothing in Microsoft 365 is changed.${
    setUpBy === 'signin' ? ' The app ShareCraft in Microsoft Entra stays. Delete it there if you no longer need it.' : ''
  }`;

/** The sentence for an answer to a settings change; the server's own sentence where it gives one. */
export function microsoftErrorText(code, data) {
  const message = typeof data?.message === 'string' ? data.message.trim() : '';
  switch (code) {
    case 'invalid_name':
      return 'Give the connection a name of 1 to 80 characters.';
    case 'invalid_request':
      return 'Check the address, the application (client) id and the client secret. The id looks like 00000000-0000-0000-0000-000000000000.';
    case 'signin_busy':
      return 'Another Microsoft sign-in is in progress. Wait for it, or cancel it.';
    case 'signin_unavailable':
      return 'Signing in to Microsoft to set things up is not available here. Set it up by hand.';
    case 'signin_finished':
      return 'That sign-in has finished already.';
    case 'origin_not_https':
      return NOT_HTTPS_NOTICE;
    case 'address_not_registered':
      return ADDRESS_NOT_REGISTERED;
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

/** The sentence for a refused sign-in start: `invalid_request` there is about the sign-in, not the hand form. */
export function signinStartErrorText(code, data) {
  if (code === 'invalid_request') return 'That sign-in cannot be started or continued. Start again.';
  return microsoftErrorText(code, data);
}

/** `text` in pieces, each date (`2027-01-31`) marked so that it is never broken at its hyphens. */
export function dateParts(text) {
  return String(text ?? '')
    .split(/(\d{4}-\d{2}-\d{2})/)
    .filter((piece) => piece !== '')
    .map((piece) => ({ text: piece, nowrap: /^\d{4}-\d{2}-\d{2}$/.test(piece) }));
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

// ---- setting up by one administrator sign-in ----
// The page shows the sign-in's progress and nothing else of it: never a token, a secret, a code or a
// key id. The server's answers carry none.

/** Who may sign in to set up (design section 16, "Ready"). */
export const SIGNIN_WHO =
  'Sign in as a Global Administrator, or as a Privileged Role Administrator who is also a Cloud Application Administrator. To approve a library in the same step, also be a SharePoint Administrator and a member of its site.';

export const SIGNIN_UNVERIFIED =
  "You will see that ShareCraft Setup is unverified. That is expected until ThineCraft finishes Microsoft's publisher check.";

/** Who may sign in to grant access to a site. */
export const GRANT_WHO = 'You sign in as a SharePoint Administrator who is a member of the site.';

/** Said under "Read and write" in Grant access and setup. */
export const ACCESS_WRITE_NOTE =
  'ShareCraft will be able to change files in this site. Each library is still read-only until an administrator switches it.';

/** What the access choice is sent as: `read_write`, or `read` for anything else. */
const accessOf = (access) => (access === 'read_write' ? 'read_write' : 'read');

/** The body that starts a Grant access run. */
export function grantBody(tenant, address, access = 'read') {
  return { purpose: 'grant', tenant, address, access: accessOf(access) };
}

/** The body that starts a setup run; empty fields are left out. */
export function setupBody({ address, name = '', library = '', access = 'read' }) {
  const body = { purpose: 'setup', address, access: accessOf(access) };
  if (name) body.name = name;
  if (library) body.library = library;
  return body;
}

/** What a waiting run says; the server says the same (D120). */
export const SIGNIN_WAITING = 'Waiting for you to sign in to Microsoft in the other tab.';

/** The link shown when the browser refused to open the sign-in tab (D123). */
export const OPEN_SIGNIN_LINK = 'Open the Microsoft sign-in';

/** Shown, with the sign-in buttons and the setup command disabled, on an http address Microsoft cannot return to (D121). */
export const NOT_HTTPS_NOTICE =
  'Microsoft only sends sign-ins back to https addresses or to this computer. Open ShareCraft at its https address to use these, or set it up by hand below.';

/** The server's 409 address_not_registered (D117), shown beside Make a new setup client. */
export const ADDRESS_NOT_REGISTERED = 'ShareCraft Setup does not know this address yet. Make a new setup command from this address.';

/** Whether Microsoft can send a sign-in back to this page's origin: https, or http on this computer (D121). */
export function originAllowsMicrosoftSignin(origin) {
  let url;
  try {
    url = new URL(String(origin));
  } catch {
    return false;
  }
  if (url.protocol === 'https:') return true;
  return url.protocol === 'http:' && (url.hostname === 'localhost' || url.hostname === '127.0.0.1');
}

/** How long a brand-new ShareCraft Setup needs before Microsoft knows it (D122). */
export const PUBLISH_SECONDS = 90;

/** Whole seconds until Microsoft has published ShareCraft Setup, registered at registeredAt; 0 once it has, or when unknown. */
export function publishSecondsLeft(registeredAt, now = Date.now()) {
  if (typeof registeredAt !== 'string' || registeredAt === '') return 0;
  const start = new Date(registeredAt).getTime();
  const from = new Date(now).getTime();
  if (Number.isNaN(start) || Number.isNaN(from)) return 0;
  return Math.max(0, Math.ceil((start + PUBLISH_SECONDS * 1000 - from) / 1000));
}

/** The sentence while ShareCraft Setup is being published (D122). */
export const publishingLine = (seconds) => `Microsoft is publishing ShareCraft Setup. Set up with Microsoft is ready in ${seconds} ${seconds === 1 ? 'second' : 'seconds'}.`;

/** The sentence a hand-made connection gets for Renew; the server answers the same. */
export const RENEW_BY_HAND = 'This connection was set up by hand. Renew its secret in Microsoft Entra.';

/** Whole minutes from `now` to `expiresAt` (a date, a time in milliseconds or text), never below 0. */
export function minutesLeft(expiresAt, now = Date.now()) {
  const end = new Date(expiresAt).getTime();
  const from = new Date(now).getTime();
  if (Number.isNaN(end) || Number.isNaN(from)) return 0;
  return Math.max(0, Math.floor((end - from) / 60000));
}

/** The organisation's name from an address (`contoso.sharepoint.com`, a page of it, or `contoso`). */
export function organisationOf(text) {
  const typed = typeof text === 'string' ? text.trim() : '';
  if (typed === '') return '';
  let host = typed;
  try {
    host = new URL(/^[a-z][a-z0-9+.-]*:\/\//i.test(typed) ? typed : `https://${typed}`).hostname;
  } catch {
    host = typed.split('/')[0];
  }
  return host.toLowerCase().replace(/\.sharepoint\.com$/, '').replace(/-admin$/, '');
}

const STEP_LABELS = {
  setup: {
    app: 'Made the app ShareCraft',
    permission: 'Gave it permission to read chosen sites',
    secret: 'Added a client secret',
    connection: 'Saved the connection',
    library: 'Approve the library',
    check: 'Checking the app can sign in',
  },
  grant: {
    site: 'Found the site',
    grant: 'Gave ShareCraft read access',
    approve: 'Approved the library',
  },
  renew: {
    app: 'Found the app',
    secret: 'Added a new client secret',
    prove: 'Checked the new secret signs in',
    commit: 'Switched to the new secret',
    remove_old: 'Removed the old secret',
  },
};

const STEP_MARKS = { done: 'Done', current: 'Now', waiting: 'Not yet', failed: 'Stopped' };

/** The steps of a run as rows: a label, the server's state and a word for it (never colour alone). */
export function stepRows(purpose, steps, signedInAs) {
  const labels = STEP_LABELS[purpose] ?? {};
  return (Array.isArray(steps) ? steps : []).map((step) => {
    const label =
      step.key === 'signed_in'
        ? typeof signedInAs === 'string' && signedInAs !== ''
          ? `Signed in as ${signedInAs}`
          : 'Signed in'
        : (labels[step.key] ?? String(step.key ?? '').replaceAll('_', ' '));
    return { label, state: step.state, mark: STEP_MARKS[step.state] ?? 'Not yet' };
  });
}

/** Which panel a run's answer needs. */
export function signinPanel(run) {
  if (run === null || typeof run !== 'object') return 'none';
  switch (run.state) {
    case 'waiting':
      return 'waiting';
    case 'working':
      return 'working';
    case 'done':
      return run.check_pending ? 'done_pending' : 'done';
    case 'failed':
    case 'cancelled':
    case 'expired':
      return 'failed';
    default:
      return 'none';
  }
}

/** Whether a stopped run is a reason to open "Set it up by hand": Conditional Access, an unverified app, or no setup app to sign in to. */
export function opensManual(run) {
  return run?.reason === 'conditional_access' || run?.reason === 'unverified' || run?.reason === 'app_missing';
}

/** What the page says when it can no longer reach the server about a run. */
export const LOST_TOUCH = 'ShareCraft lost touch with this sign-in. Reload the page to see where it got to.';

/** Milliseconds to wait before the next poll after `failures` failures in a row: 3, 6, 12, then 30 s. */
export function pollDelay(failures) {
  const n = Math.max(0, Math.floor(Number(failures) || 0));
  return [3000, 6000, 12000][n] ?? 30000;
}

/** Whether polls have failed for about two minutes, since `since`, and the page should stop. */
export const pollGivesUp = (since, now) => now - since >= 120000;

/** Whether a grant run ended with the library approved, so the request for the site is no longer needed. The server's flag, never its sentence. */
export const grantApproved = (run) => run?.purpose === 'grant' && run?.state === 'done' && run?.library_approved === true;

/** "By sign-in" or "By hand": how a connection was set up. */
export const setUpByText = (setUpBy) => (setUpBy === 'signin' ? 'By sign-in' : 'By hand');

const PANEL_TITLES = {
  setup: 'Setting up with Microsoft',
  grant: 'Granting access with Microsoft',
  renew: 'Renewing the secret with Microsoft',
};

const DONE_DEFAULT = {
  setup: (organisation) => `Connected to ${organisation}. ShareCraft signed in as its own app. Approve a library next.`,
  grant: () => 'Access is granted and the library is approved.',
  renew: () => 'The secret is renewed.',
};

/**
 * What the panel for a run shows, as plain data the page draws and the tests read.
 */
export function signinView(run, ctx = {}) {
  const kind = signinPanel(run);
  if (kind === 'none') return null;
  const purpose = run.purpose ?? 'setup';
  const organisation = ctx.organisation || 'your organisation';
  const view = {
    kind,
    title: PANEL_TITLES[purpose] ?? PANEL_TITLES.setup,
    status: '',
    ok: true,
    steps: [],
    buttons: [],
    openManual: false,
    focus: 'status',
  };
  const message = typeof run.message === 'string' ? run.message.trim() : '';
  const cancel = { action: 'cancel', label: 'Cancel' };
  if (kind === 'waiting') {
    view.status = message || SIGNIN_WAITING;
    view.buttons = [cancel];
    return view;
  }
  view.steps = stepRows(purpose, run.steps, run.signed_in_as);
  if (kind === 'working') {
    view.status = message;
    view.buttons = [cancel];
    view.focus = null;
    return view;
  }
  if (kind === 'done' || kind === 'done_pending') {
    view.status = message || DONE_DEFAULT[purpose]?.(organisation) || '';
    // Done with something left to do (a library not approved, an old secret left) is not drawn as
    // a success. The server says which; the sentence is never read.
    view.ok = run.outcome === 'complete';
    view.steps = [];
    view.buttons = [{ action: 'dismiss', label: 'Close' }];
    return view;
  }
  // Stopped, cancelled or ran out.
  view.ok = false;
  view.status = message || 'The sign-in did not finish. Nothing more was changed.';
  view.openManual = opensManual(run);
  if (purpose === 'setup') {
    if (run.can_continue === true) view.buttons.push({ action: 'continue', label: 'Continue setup' });
    view.buttons.push({ action: 'dismiss', label: 'Start again' });
  } else {
    view.buttons.push({ action: 'dismiss', label: 'Close' });
  }
  return view;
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

const SIZE_UNITS = ['B', 'kB', 'MB', 'GB', 'TB'];

/** The unit (an index into SIZE_UNITS) that `bytes` is best said in. */
function sizeUnit(bytes) {
  let unit = 0;
  let value = bytes;
  while (value >= 1000 && unit < SIZE_UNITS.length - 1) {
    value /= 1000;
    unit += 1;
  }
  return unit;
}

/** `bytes` in `unit`, with one decimal below ten and none above: "4.0", "52". */
function sizeIn(bytes, unit) {
  const value = bytes / 1000 ** unit;
  return unit === 0 || value >= 10 ? String(Math.round(value)) : value.toFixed(1);
}

/** Bytes in plain words, as "4.0 GB" or "52 MB". */
function sizeText(bytes) {
  const unit = sizeUnit(bytes);
  return `${sizeIn(bytes, unit)} ${SIZE_UNITS[unit]}`;
}

/**
 * What a read-and-write library says of holding its files: progress until every file is held,
 * then that it is ready for an outage. Empty when the server did not count (read only).
 */
export function sharePointHolding(holding) {
  if (holding === null || typeof holding !== 'object') return '';
  const files = Number(holding.files);
  const held = Number(holding.files_held);
  const bytes = Number(holding.bytes);
  const bytesHeld = Number(holding.bytes_held);
  const versions = Number(holding.version_bytes);
  if (![files, held, bytes, bytesHeld, versions].every(Number.isFinite)) return '';
  if (holding.ready === true || held >= files) {
    return `Ready for an outage. Files ${sizeText(bytes)}, versions ${sizeText(versions)}.`;
  }
  const unit = sizeUnit(bytes);
  return `Holding files: ${held.toLocaleString('en-GB')} of ${files.toLocaleString('en-GB')} (${sizeIn(bytesHeld, unit)} of ${sizeIn(bytes, unit)} ${SIZE_UNITS[unit]})`;
}

const WEEKDAYS = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'];
const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
const twoDigits = (n) => String(n).padStart(2, '0');

/**
 * When a library went away, in local time: "Tue 14:02" within the last six days, else
 * "20 Nov 07:00". Empty for a time that does not parse.
 */
export function awayWhen(iso, now = Date.now()) {
  const at = new Date(typeof iso === 'string' ? iso : NaN);
  const current = new Date(now);
  if (!Number.isFinite(at.getTime()) || !Number.isFinite(current.getTime())) return '';
  const clock = `${twoDigits(at.getHours())}:${twoDigits(at.getMinutes())}`;
  const days = (current.getTime() - at.getTime()) / 86_400_000;
  return days < 6 ? `${WEEKDAYS[at.getDay()]} ${clock}` : `${at.getDate()} ${MONTHS[at.getMonth()]} ${clock}`;
}

/** The first sentence of an away library, by why SharePoint stopped taking its changes. */
const AWAY_WORDS = {
  unreachable: "SharePoint can't be reached",
  throttled: 'SharePoint asked ShareCraft to slow down',
  sign_in: "Microsoft 365 stopped accepting ShareCraft's sign-in",
  forbidden: "ShareCraft's app lost its write access to this site",
};

/**
 * What a read-and-write library says while SharePoint does not take its changes: why and since
 * when, how many changes wait, and that editing carries on. A strict setting turned on in
 * SharePoint has the server's own sentence, which says what to do. Empty when it is not away.
 */
export function awayText(source, now = Date.now()) {
  if (source?.mode !== 'read_write' || source.write_state !== 'away') return '';
  const count = Number(source.writes?.saving);
  const waiting = Number.isFinite(count) && count > 0 ? `${count.toLocaleString('en-GB')} ${count === 1 ? 'change' : 'changes'} waiting.` : '';
  const strict = typeof source.write_error === 'string' ? source.write_error.trim() : '';
  if (!Object.hasOwn(AWAY_WORDS, source.away_reason) && strict !== '') return [strict, waiting].filter(Boolean).join(' ');
  const why = AWAY_WORDS[source.away_reason] ?? AWAY_WORDS.unreachable;
  const when = awayWhen(source.away_since, now);
  return [`${why}${when ? ` since ${when}` : ''}.`, waiting, 'Editing carries on.'].filter(Boolean).join(' ');
}

/**
 * What a SharePoint file with a change queued for SharePoint says: "Waiting to go to SharePoint",
 * with SharePoint's reason when it gave one (who has the file checked out). Empty when nothing
 * waits, or when the change failed (the failed banner says that).
 */
export function fileWaitingText(external) {
  if (external?.waiting !== true) return '';
  if (typeof external.failed === 'string' && external.failed.trim() !== '') return '';
  const why = typeof external.waiting_reason === 'string' ? external.waiting_reason.trim() : '';
  return why ? `Waiting to go to SharePoint. ${why}` : 'Waiting to go to SharePoint';
}

/**
 * The headline, supporting sentence and tone of a SharePoint library; `age` is the check's age
 * text. A read-and-write library never says it cannot be changed; while SharePoint does not take
 * its changes it leads with that (awayText).
 */
export function sharePointSummary(source, age = '', now = Date.now()) {
  const state = source?.state;
  const why = typeof source?.last_error === 'string' ? source.last_error.trim() : '';
  const sentence = why !== '' && /[.!?]$/.test(why);
  const writable = source?.mode === 'read_write';
  const readOnly = writable ? '' : ` ${READ_ONLY}`;
  const lastUpdate = writable ? 'Files shown are from the last update.' : LAST_UPDATE;
  if (source?.approved === false) {
    return { headline: WITHDRAWN, detail: LAST_UPDATE, tone: 'attention' };
  }
  // Stopped for a reason of the server's: a refused sign-in, a refusal from SharePoint, a
  // connected folder that is gone, or an approval withdrawn. Its own sentence says which.
  if (state === 'not_connected') {
    return { headline: sentence ? why : NOT_CONNECTED, detail: LAST_UPDATE, tone: 'attention' };
  }
  const away = awayText(source, now);
  if (away !== '') {
    const holding = sharePointHolding(source.holding);
    return { headline: away, detail: holding || lastUpdate, tone: 'attention' };
  }
  if (state === 'ok') {
    const holding = writable ? sharePointHolding(source.holding) : '';
    if (holding !== '') {
      // Holding never blocks editing: the library is open while it fills.
      return {
        headline: `Shows the files in ${source.library_name ?? 'a SharePoint library'}.`,
        detail: `${age ? `Checked ${age}. ` : ''}${holding}`,
        tone: 'ok',
      };
    }
    return {
      headline: `Shows the files in ${source.library_name ?? 'a SharePoint library'}.`,
      detail: writable
        ? `${age ? `Checked ${age}. ` : ''}Changes you make here are saved to SharePoint.`
        : `${age ? `Checked ${age}. ` : ''}Files open from SharePoint when you ask for them.${readOnly}`,
      tone: 'ok',
    };
  }
  if (state === 'connecting') {
    return { headline: 'Connecting…', detail: `Files will appear after the first listing.${readOnly}`, tone: 'working' };
  }
  if (state === 'syncing') return { headline: 'Updating…', detail: lastUpdate, tone: 'working' };
  if (state === 'rate_limited') {
    return { headline: 'Waiting for SharePoint. It asked ShareCraft to slow down.', detail: lastUpdate, tone: 'attention' };
  }
  return { headline: sentence ? why : UNREACHABLE, detail: lastUpdate, tone: 'attention' };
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

// ---- setting up with a one-line command (the Microsoft 365 setup command) ----

export const SETUP_COMMAND_INTRO =
  'ShareCraft needs a setup app registered in your Microsoft organisation first. Make a command, run it in PowerShell and sign in as an administrator.';

export const SETUP_SAVED_LINES = ['Set-ExecutionPolicy -Scope Process -ExecutionPolicy Bypass', '.\\sharecraft-setup.ps1'];

export const SETUP_POLICY_NOTE =
  'This lets scripts run in this PowerShell window only. It needs no administrator rights and ends when you close the window.';

export const SETUP_ONE_LINE_NOTE = "The one-line command above is not stopped by PowerShell's script policy.";

export const SETUP_COMMAND_EXPIRED = 'This setup command expired. Make a new one.';
/** Shown when another command (made in another tab or window) took the place of this page's. */
export const SETUP_COMMAND_REPLACED = 'This setup command was replaced. Make a new one.';
/** Shown while Set up with Microsoft waits for the server (a brand-new setup client can take a minute). */
export const SIGNIN_START_PENDING = 'Starting the sign-in.';

const SETUP_COMMAND_STATES = {
  waiting: 'Waiting for the command',
  fetched: 'The script was fetched. Finish the Microsoft sign-in.',
  done: 'ShareCraft Setup is ready.',
  expired: SETUP_COMMAND_EXPIRED,
  replaced: SETUP_COMMAND_REPLACED,
};

/** "5 minutes left" for the command's code; empty once it has run out. */
export function commandMinutesText(expiresAt, now = Date.now()) {
  const minutes = minutesLeft(expiresAt, now);
  if (minutes <= 0) return 'Less than a minute left.';
  return minutes === 1 ? '1 minute left.' : `${minutes} minutes left.`;
}

/**
 * What the command panel shows for a state answer: the sentence for the state, whether the
 * command lines are still worth showing, and whether polling should go on. A code past its end is
 * expired even if the server has not said so yet.
 */
export function setupCommandView(answer, expiresAt, now = Date.now()) {
  let state = typeof answer?.state === 'string' ? answer.state : 'waiting';
  const end = new Date(expiresAt).getTime();
  if (state !== 'done' && !Number.isNaN(end) && end <= new Date(now).getTime()) state = 'expired';
  if (!(state in SETUP_COMMAND_STATES)) state = 'waiting';
  return {
    state,
    status: SETUP_COMMAND_STATES[state],
    showLines: state === 'waiting' || state === 'fetched',
    polling: state === 'waiting' || state === 'fetched',
    ok: state !== 'expired' && state !== 'replaced',
    minutes: state === 'waiting' || state === 'fetched' ? commandMinutesText(expiresAt, now) : '',
  };
}

/** The organisation of the saved setup client: its tenant id, as no name is known. */
export const setupClientOrganisation = (client) => (typeof client?.tenant_id === 'string' ? client.tenant_id : '');
