#![forbid(unsafe_code)]
//! The PostgreSQL records: accounts, sessions, documents, roles and access assignments, the
//! revision index, the content store's safety rows and the event log. PostgreSQL never holds
//! document content; Git and the content store do.

mod accounts;
mod adoption;
mod bin;
mod blobs;
mod brand;
mod db;
mod documents;
mod events;
mod explorer;
mod github_writes;
mod graph_setup_commands;
mod graph_signin_callbacks;
mod graph_signins;
mod graph_sources;
mod groups;
mod insights;
mod libraries;
mod links;
mod list_migrations;
mod list_query;
mod list_schema;
mod list_shown;
mod list_tables;
mod list_views;
mod live;
mod microsoft;
mod navigation;
pub mod policies;
mod quotas;
mod requests;
mod revisions;
mod roles;
mod s3_endpoints;
mod scans;
mod scopes;
mod settings;
mod share_paths;
mod share_writes;
mod sharepoint_queue;
mod sites;
mod source_writes;
mod sources;
mod storage_admin;
mod sync;
mod templates;
#[cfg(feature = "test-support")]
pub mod test_support;
mod tree;
mod uploads;

pub use ::revisions::BlobRef;
pub use accounts::{
    AccountError, NewUser, SESSION_LIFETIME, Session, SessionToken, SignInError, SignInFailure,
    SignInMethod, SignedOut, User, check_new_user,
};
pub use adoption::{Adoption, Unplaced};
pub use bin::{BIN_DAYS, BinCursor, BinEntry, BinStage, BinState};
pub use blobs::{BLOB_REFS_DIRTY, BLOB_REFS_UPGRADE, ClaimId, StaleClaim};
pub use brand::{
    BRAND_CENTRE_OWNER, BrandChange, BrandNeeds, LookChange, Pin, org_pins, site_pins,
};
pub use db::{DatabaseFacts, Db, DbError};
pub use documents::{AccessError, Document, Editor, Grant, validate_document_name};
pub use events::{Event, NewEvent};
pub use explorer::{
    AssignmentView, Break, ExplorerFilter, PrincipalView, RestorePreview, UserRef, breaks_csv,
    is_explorer_cursor,
};
pub use github_writes::*;
pub use graph_setup_commands::{CommandState, SetupClient, SetupCommand, UseOutcome};
pub use graph_signin_callbacks::{Delivered, WaitingCallback};
pub use graph_signins::{
    NewSigninRun, RUN_KEEP_DAYS, RUN_STALE_AFTER_MINUTES, STOPPED_PART_WAY, STOPPED_START_AGAIN,
    SigninIds, SigninOutcome, SigninPurpose, SigninRun, SigninState, StraySecret,
};
pub use graph_sources::{
    GRAPH_WITHDRAWN, GraphItem, GraphKind, GraphLibrary, GraphState, GraphTag, GraphTenant,
    MAX_GRAPH_LIBRARIES, MAX_GRAPH_TENANTS, NewGraphLibrary, NewGraphState, NewGraphTenant,
    RenewedSecret, SetUpBy, SetupIds, graph_tag, graph_tag_parts,
};
pub use groups::{Group, SiteGroup};
pub use insights::{
    AccountFigures, EVENT_PAGE_MAX, EventQuery, LoggedEvent, SignInDay, SignInHour,
};
pub use libraries::{
    IMAGE_TYPES, LibraryChange, LibraryKind, LibrarySettings, MAX_LIBRARY_TYPES, TemplateFile,
    is_extension, validate_library_fields, validate_library_settings,
};
pub use links::{AnyoneGrant, Link, LinkError, LinkKind, LinkToken};
pub use list_migrations::{
    ActiveMigration, BatchOutcome, BatchRow, BatchValue, FieldMove, Flag, FlagReason, FlipField,
    FlipSpec, GroupFlip, JobListProgress, JobListState, JobProgress, MigrationLock, MigrationState,
    NewMigration, NextJobList, RowScope, RuleBatch, RuleKind, ScanRow, SourceRow,
    entry_id as flip_entry_id,
};
pub use list_query::{
    FLAGGED_ROWS_SQL, ItemQuery, QueryError, QueryResult, query_now, query_time_zone,
    relative_bounds,
};
pub use list_schema::{ColumnRow, ListRepairState, ListRow, ListSwitch, SwitchJob, TypeRow};
pub use list_shown::{LookupUse, ShownJob, ShownSource};
pub use list_tables::{
    Applied, ColumnMap, DualGroup, DueListItem, GroupMap, GroupRow, ListBinAction, ListBinRow,
    ListItemRepair, ListMap, Location, RowSet, SqlValue, StructureStep, WriteRefused, group_table,
    item_table, needs_column_refill, pg_type,
};
pub use list_views::ViewWriteError;
pub use live::{
    GoneReason, LIVE_CANCEL_BYTES, LIVE_KEEP_DAYS, LiveBehind, LiveCheckpointRow,
    LiveCheckpointWriter, LiveDisputeMark, LiveEntryRow, LiveLoaded, LiveLocal, LiveMediaPut,
    LiveParticipantRow, LiveReturnTombstoneRow, LiveSessionDataRow, LiveSessionRow, LiveSwept,
    MAX_LIVE_MEDIA_BYTES, MAX_UNVERIFIED_CHECKPOINTS, NewLiveCancel, NewLiveChange,
    NewLiveCheckpoint,
};
pub use microsoft::{
    AccountOutcome, EntraIdentity, MicrosoftLink, MicrosoftSignInError, MicrosoftSigninChange,
    MicrosoftSigninSettings, PendingMicrosoftSignin, SecretChange,
};
pub use navigation::{NavViewer, ResolvedItem, ResolvedTarget, SitesMirror};
pub use policies::{
    BLOCKED_FILE_TYPES, FileType, OrgPolicy, PolicyError, check_name, check_size,
    clean_blocked_types,
};
pub use quotas::{QUOTA_WARNING_PERCENT, QuotaError, Reservation, SiteUsage};
pub use requests::{
    AccessRequest, MyRequest, REQUEST_MESSAGE_MAX, REQUESTS_PER_DAY, RequestDecision, RequestError,
};
pub use revisions::{RevisionRecord, RevisionRow};
pub use roles::{Access, Perms, Principal, RoleDef, RoleRef};
pub use s3_endpoints::{
    EndpointRefusal, IpRange, S3_BYTES_DOWN, S3_ENDPOINTS, S3_LIST_REQUESTS, S3_READ_REQUESTS,
    S3Endpoint, S3Settings, address_allowed, aws_endpoint, clean_prefix, find_endpoint,
    prefixes_overlap, s3_location, valid_bucket,
};
pub use scans::{
    DueScan, HeldDocument, ICAP_PORT, MAX_SCAN_DETAIL, Origin, QuarantineEntry, RELEASE_REASON,
    SCANNER_MAX_BYTES, SCANNER_SETTINGS, SCANNER_TIMEOUT_SECONDS, SCANNER_TOO_LARGE,
    SCANNER_UNAVAILABLE, SCANNER_URL, ScanInfo, ScanMark, ScanResult, ScanState, ScannerSettings,
    ScannerUrl, clean_detail, retry_after, valid_scanner_setting,
};
pub use scopes::{ChildSort, Crumb, Cursor, Listed, NodeAccess, SortBy};
pub use settings::{
    ANYONE_LINK_MAX_DAYS, ANYONE_LINKS, DESKTOP_INSTALLER_URL, DESKTOP_SYNC,
    INSTALLER_URL_MAX_CHARS, SharingSettings,
};
pub use share_paths::{
    PathRefusal, SHARE_CACHE_MAX_BYTES, SHARE_LIST_SECONDS, SHARE_ROOTS, ShareLogin, SharePath,
    ShareSettings, approved_root, hidden_by_default, reserved_name, usable_here, usable_on,
    valid_root, windows_safe_name,
};
pub use share_writes::*;
pub use sharepoint_queue::{
    Away, AwayReason, EntryState, FenceMark, Holding, NewOp, NewVersion, OpKind, QueueEntry,
    Queued, QueuedNodes, SharePointVersion, SourceVersion, VersionReason,
};
pub use sites::{
    AdminSite, DEFAULT_LANGUAGE, DEFAULT_TIME_ZONE, GLOBAL_NAVIGATION, NavScope, RegionalDefaults,
    SiteChange, SiteKind, SiteSettings, SiteState, TemplateRow, validate_description,
    validate_language, validate_time_zone,
};
pub use source_writes::{
    COALESCE, Held, NewPendingWrite, OpenMultipart, PendingState, PendingWrite, WriteState,
};
pub use sources::{
    Budget, DEFAULT_SOURCE_MAX_BYTES, DEFAULT_SOURCE_MAX_FILES, ExternalEntry, ExternalItem,
    MAX_POLL_SECONDS, MAX_SOURCE_ERROR_CHARS, MIN_POLL_SECONDS, NewSource, S3Place,
    SOURCE_MAX_BYTES, SOURCE_MAX_FILES, SealedRow, SecretId, SourceChange, SourceConfig,
    SourceItem, SourceItemLocation, SourceKind, SourceLock, SourceMode, SourceState, SourceStatus,
    SourceSyncTransition, StatusUpdate, StoredSecret, TagParts, Tri, Unavailable, Usage,
    Versioning, external_tag, external_tag_parts, new_external_revision, object_tag,
};
pub use storage_admin::{ConnectedLibrary, WaitingChange};
pub use sync::{
    CHANGE_KEEP_DAYS, ChangeKind, ChangePos, ChangeRow, DEVICE_CODE_PREFIX, DEVICE_CODE_SECONDS,
    DEVICE_KEY_DAYS, DEVICE_KEY_PREFIX, DeviceKey, ExternalFacts, ROOM_PASS_PREFIX,
    ROOM_PASS_SECONDS, RoomPass, SyncLibraryFacts, SyncNodeFacts, is_loopback_redirect,
    pkce_challenge,
};
pub use templates::{
    MAX_PACKAGE_BYTES, MAX_TEMPLATE_DEPTH, MAX_TEMPLATE_FOLDERS, MAX_TEMPLATE_LIBRARIES,
    check_template_size, validate_template_body, validate_template_description,
    validate_template_name,
};
pub use tree::{
    Node, NodeChange, NodeKind, NodeRow, NodesApplied, is_format_char, validate_node_name,
};
pub use uploads::{
    NameConflict, NewUpload, UPLOADS_PER_PERSON, UploadError, UploadSession, UploadTarget,
};
