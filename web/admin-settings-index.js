// Every setting and admin task an administrator may look for, with where it lives: the command
// palette (Ctrl K, "Search or jump to…") finds them by their name or by the words people use
// for them ("password", "virus", "SharePoint"), and opens the page at that very setting, which is
// then marked for a moment. Pure data and one pure function, tested.

/** `{ key, label, section, href, keywords }`, administrators only. */
export const ADMIN_SETTINGS = Object.freeze([
  { key: 'anyone-links', label: 'Links for anyone', section: 'Sharing settings', href: '/sharing.html#anyone-links', keywords: 'public anonymous share link guests external' },
  { key: 'max-days', label: 'Longest a link for anyone may last', section: 'Sharing settings', href: '/sharing.html#max-days', keywords: 'expiry expire days link lifetime' },
  { key: 'desktop-sync', label: 'Desktop sync (DriveCraft)', section: 'Sharing settings', href: '/sharing.html#desktop-sync', keywords: 'drivecraft sync computers pc switch off on devices keys' },
  { key: 'regional', label: 'Default language and time zone', section: 'Sharing settings', href: '/sharing.html#regional', keywords: 'locale region timezone clock date format' },
  { key: 'blocked', label: 'Blocked file types', section: 'File safety', href: '/sharing.html#files', keywords: 'exe extensions forbidden uploads dangerous' },
  { key: 'scanner', label: 'Malware scanner', section: 'File safety', href: '/sharing.html#scanner', keywords: 'virus antivirus icap scan av threats' },
  { key: 'scan-existing', label: 'Scan existing files', section: 'File safety', href: '/sharing.html#scan-existing', keywords: 'scan old files rescan unscanned' },
  { key: 's3', label: 'S3 storage', section: 'Connected storage', href: '/sharing.html#s3', keywords: 'amazon minio bucket object storage endpoint' },
  { key: 'shares', label: 'File shares', section: 'Connected storage', href: '/sharing.html#shares', keywords: 'smb unc network folder windows server nas' },
  { key: 'logins', label: 'Logins for file servers', section: 'Connected storage', href: '/sharing.html#logins-heading', keywords: 'smb credentials password username share account' },
  { key: 'm365', label: 'Microsoft 365 and SharePoint', section: 'Connected storage', href: '/sharing.html#m365', keywords: 'sharepoint office onedrive microsoft graph tenant entra azure' },
  { key: 'microsoft-signin', label: 'Microsoft sign-in (single sign-on)', section: 'Sharing settings', href: '/sharing.html#microsoft-signin', keywords: 'entra azure sso single sign-on work school account tenant' },
  { key: 'global-nav', label: 'Global navigation', section: 'Sharing settings', href: '/sharing.html#global', keywords: 'menu top bar links header navigation' },
  { key: 'add-person', label: 'Add a person', section: 'People', href: '/people.html', keywords: 'new user account invite create' },
  { key: 'disabled-people', label: 'Disabled accounts', section: 'People', href: '/people.html?show=disabled', keywords: 'blocked suspended users' },
  { key: 'never-signed-in', label: 'People who never signed in', section: 'People', href: '/people.html?show=never', keywords: 'unused accounts inactive' },
  { key: 'inactive-people', label: 'Inactive people', section: 'People', href: '/people.html?show=inactive', keywords: 'stale dormant accounts unused' },
  { key: 'administrators', label: 'Administrators', section: 'People', href: '/people.html?show=admins', keywords: 'admins roles privileged' },
  { key: 'reset-password', label: 'Set a new password for someone', section: 'People', href: '/people.html', keywords: 'reset forgot password locked out recovery' },
  { key: 'sign-ins', label: 'Sign-in history', section: 'Activity log', href: '/activity-log.html?filter=sign_in', keywords: 'login logon failed attempts lockout security' },
  { key: 'audit', label: 'Who changed what', section: 'Activity log', href: '/activity-log.html', keywords: 'audit history events log changes' },
  { key: 'groups', label: 'Groups', section: 'Groups', href: '/groups.html', keywords: 'teams members' },
  { key: 'roles', label: 'Roles and permissions', section: 'Roles', href: '/roles.html', keywords: 'permission levels access rights' },
  { key: 'columns-types', label: 'Columns and content types', section: 'Lists', href: '/types.html', keywords: 'lists fields schema reusable columns types groups' },
  { key: 'sites', label: 'All sites', section: 'Sites', href: '/admin-sites.html', keywords: 'archive delete restore quota storage' },
  { key: 'templates', label: 'Site templates', section: 'Templates', href: '/templates.html', keywords: 'import package template' },
  { key: 'brand', label: 'Brand centre', section: 'Brand centre', href: '/brand-centre.html', keywords: 'theme colours colors logo fonts' },
  { key: 'quarantine', label: 'Quarantine', section: 'Quarantine', href: '/quarantine.html', keywords: 'infected threats virus held release' },
  { key: 'requests', label: 'Requests for access', section: 'Access requests', href: '/requests.html', keywords: 'approve decline permission ask' },
  { key: 'report', label: 'Configuration report', section: 'Overview', href: '/admin-report.html', keywords: 'audit print pdf export summary handover documentation' },
  { key: 'setup-guide', label: 'Getting started guide', section: 'Overview', href: '/admin.html?setup=1', keywords: 'setup onboarding first steps checklist begin' },
  { key: 'import-people', label: 'Import people from CSV', section: 'People', href: '/people.html?import=1', keywords: 'bulk upload csv spreadsheet many users accounts' },
  { key: 'signed-in-now', label: 'Who is online now', section: 'People', href: '/people.html?show=online', keywords: 'signed in sessions active logged in devices sign out everywhere' },
  { key: 'live-activity', label: 'Watch activity live', section: 'Activity log', href: '/activity-log.html?live=1', keywords: 'live real time stream tail monitor now' },
  { key: 'sign-in-heatmap', label: 'When people sign in', section: 'Activity log', href: '/activity-log.html?filter=sign_in#heatmap', keywords: 'heatmap hours busiest times attack night' },
  { key: 'settings-history', label: 'Settings history', section: 'Activity log', href: '/activity-log.html?filter=settings', keywords: 'who changed setting configuration audit' },
  { key: 'roles-matrix', label: 'Compare roles', section: 'Roles', href: '/roles.html#matrix-heading', keywords: 'matrix permissions table glance difference' },
  { key: 'storage-attention', label: 'Connected libraries out of step', section: 'Connected libraries', href: '/storage.html?show=attention', keywords: 'sync failed broken storage s3 share sharepoint github overdue unreachable' },
  { key: 'storage-csv', label: 'Download connected libraries', section: 'Connected libraries', href: '/storage.html', keywords: 'export download spreadsheet storage list inventory' },
  { key: 'storage-writable', label: 'Libraries that write back to storage', section: 'Connected libraries', href: '/storage.html?show=writable', keywords: 'read write two way changes saved s3 sharepoint' },
  { key: 'storage-activity', label: 'Connected storage activity', section: 'Activity log', href: '/activity-log.html?filter=storage', keywords: 'sync history storage events failures' },
  { key: 'm365-secret', label: 'Renew the Microsoft 365 secret', section: 'Sharing settings', href: '/sharing.html#m365', keywords: 'client secret expiry expires entra azure renew sharepoint' },
  { key: 'quarantine-threats', label: 'Threats in quarantine', section: 'Quarantine', href: '/quarantine.html?show=threats', keywords: 'infected found held' },
  { key: 'empty-groups', label: 'Empty groups', section: 'Groups', href: '/groups.html?show=empty', keywords: 'unused no members clean up tidy' },
  { key: 'group-members-csv', label: 'Download group members', section: 'Groups', href: '/groups.html', keywords: 'export download who is in membership list' },
]);

/** The palette group of these, shown only while something is typed. */
export function settingsGroup() {
  return {
    id: 'settings',
    heading: 'Admin centre',
    limit: 6,
    searchOnly: true,
    items: ADMIN_SETTINGS.map((setting) => ({
      key: `setting:${setting.key}`,
      kind: 'action',
      label: setting.label,
      detail: setting.section,
      href: setting.href,
      keywords: `${setting.keywords} ${setting.section}`,
    })),
  };
}
