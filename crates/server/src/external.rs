//! First-use reads of share-backed files, their scan gate, and the bounded content cache.

use std::io::{self, ErrorKind, Read as _};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use collab_core::ids::{DocId, NodeId};
use records::{
    ExternalItem, GraphKind, GraphState, GraphTag, NewEvent, ScanState, SharePath,
    SharePointVersion, SourceKind, SourceMode, Unavailable, approved_root, external_tag, graph_tag,
    graph_tag_parts, object_tag,
};
use revisions::{BlobError, BlobRef};
use serde_json::json;
use time::OffsetDateTime;

use crate::AppState;
use crate::blobs::{Blobs, CacheEviction, ChannelReader, Held};
use crate::graph::{Download, Graph, GraphError, GraphVersion};
use crate::quickxor::QuickXor;
use crate::s3::{S3Error, S3Target, StoreFailure};
use crate::share::{Flight, FsKind, FsStat, ShareFs};

pub const SHARE_READS: usize = 4;
pub const READ_WAIT: Duration = Duration::from_secs(20);
pub const SCAN_WAIT: Duration = Duration::from_secs(20);
pub const STAT_WAIT: Duration = Duration::from_secs(5);
pub const OPERATION_WAIT: Duration = Duration::from_secs(30);
pub const OFFLINE_FOR: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalError {
    Gone,
    Denied,
    Offline,
    Changing,
    TooLarge,
    Busy,
    NotApproved,
    Held(ScanState),
    Failed,
    /// The S3 object is in an archive storage class and not restored; it is never requested.
    Archived,
    /// The library's monthly read budget is used up and the content is not in the cache.
    OverBudget,
    /// SharePoint says the file is locked or checked out; it is asked again at the next read.
    Locked,
    /// SharePoint marked the file as malware; it is never downloaded.
    Flagged,
}

pub struct Ready {
    pub blob: BlobRef,
    pub held: Held,
    pub revision: String,
}

#[derive(Clone, Copy)]
enum FsError {
    Gone,
    Denied,
    Offline,
    Escaped,
    Failed,
}

struct ReadLease {
    _read: tokio::sync::OwnedSemaphorePermit,
    _flight: Arc<Flight>,
}

struct LeaseReader {
    requests: mpsc::Sender<ReadRequest>,
    timeout: Duration,
}

impl io::Read for LeaseReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let (reply, answer) = mpsc::sync_channel(1);
        self.requests
            .send(ReadRequest {
                length: buf.len(),
                reply,
            })
            .map_err(|_| io::Error::other("file share reader stopped"))?;
        match answer.recv_timeout(self.timeout) {
            Ok(Ok(bytes)) => {
                let length = bytes.len();
                buf.get_mut(..length)
                    .ok_or_else(|| io::Error::other("file share reader returned too much"))?
                    .copy_from_slice(&bytes);
                Ok(length)
            }
            Ok(Err(error)) => Err(io::Error::new(error.kind(), ShareReaderError(error))),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(io::Error::new(
                ErrorKind::TimedOut,
                ShareReaderError(io::Error::new(
                    ErrorKind::TimedOut,
                    "file share read timed out",
                )),
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(io::Error::other("file share reader stopped"))
            }
        }
    }
}

struct ReadRequest {
    length: usize,
    reply: mpsc::SyncSender<io::Result<Vec<u8>>>,
}

impl LeaseReader {
    fn new(mut inner: Box<dyn io::Read + Send>, lease: Arc<ReadLease>, timeout: Duration) -> Self {
        let (requests, work) = mpsc::channel::<ReadRequest>();
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            while let Ok(request) = work.recv() {
                let mut bytes = vec![0; request.length];
                let result = inner.read(&mut bytes).map(|length| {
                    bytes.truncate(length);
                    bytes
                });
                if request.reply.send(result).is_err() {
                    break;
                }
            }
        });
        Self { requests, timeout }
    }
}

#[derive(Debug)]
struct ShareReaderError(io::Error);

impl std::fmt::Display for ShareReaderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("file share reader failed")
    }
}

impl std::error::Error for ShareReaderError {}

struct ApprovedItem {
    item: ExternalItem,
    root_path: PathBuf,
    file_path: PathBuf,
    cache_max: u64,
}

/// Materialises one live external document. Ordinary and GitHub documents answer `None`. A
/// document with a change waiting to be written is its staged content, held and through the
/// scan gate, without asking the store (also a new file the store does not have yet).
pub async fn materialise(state: &AppState, node: NodeId) -> Result<Option<Ready>, ExternalError> {
    if let Some(pending) = state
        .db()
        .pending_write(node)
        .await
        .map_err(database_failed)?
    {
        let held = state
            .blobs()
            .hold_stored(pending.blob)
            .await
            .ok_or(ExternalError::Failed)?;
        scan_gate(state, &pending.blob.sha256).await?;
        return Ok(Some(Ready {
            blob: pending.blob,
            held,
            revision: pending.revision,
        }));
    }
    let Some(item) = state
        .db()
        .external_item(node)
        .await
        .map_err(database_failed)?
    else {
        return Ok(None);
    };
    match item.kind {
        SourceKind::Share => {
            let Some(approved) = approved_item(state, node).await? else {
                return Ok(None);
            };
            // A share known to be offline answers at once, before waiting behind a read of
            // this file that may be stuck in the operating system.
            remembered_refusal(&approved.item)?;
            if state.shares().offline(approved.item.library) {
                return cached_while_offline(state, &approved.item).await.map(Some);
            }
            // The file's single flight is waited for no longer than a read turn: a read that
            // is stuck keeps it until the operating system gives up. Meanwhile a cached copy
            // is served, or the answer is busy.
            let Some(flight) = state.shares().flight_within(node).await else {
                return match serve_cached(state, &approved.item).await? {
                    Some(ready) => Ok(Some(ready)),
                    None => Err(ExternalError::Busy),
                };
            };
            materialise_share(state, node, Arc::new(flight)).await
        }
        // Never through the share path: a SharePoint item has no share location, and
        // `approved_item` refuses an empty one.
        SourceKind::SharePoint => {
            let flight = Arc::new(state.shares().flight(node).await);
            materialise_graph(state, node, flight).await.map(Some)
        }
        SourceKind::S3 => {
            let flight = Arc::new(state.shares().flight(node).await);
            materialise_s3(state, node, flight).await.map(Some)
        }
        // A read-and-write GitHub library holds every file's current content (GitHub track):
        // served from the content store, never fetched.
        SourceKind::Github => {
            let Some(sha256) = item.sha256 else {
                return Ok(None);
            };
            let blob = revisions::BlobRef {
                sha256,
                size: item.size,
            };
            let held = state
                .blobs()
                .hold_stored(blob)
                .await
                .ok_or(ExternalError::Failed)?;
            Ok(Some(Ready {
                blob,
                held,
                revision: item.revision,
            }))
        }
    }
}

/// The file-share arm of `materialise`: approved root and paths, `stat`, the lease-guarded read
/// and the second `stat`, then the shared tail.
async fn materialise_share(
    state: &AppState,
    node: NodeId,
    flight: Arc<Flight>,
) -> Result<Option<Ready>, ExternalError> {
    let approved = approved_item(state, node)
        .await?
        .ok_or(ExternalError::Gone)?;
    let item = approved.item;
    let root_path = approved.root_path;
    let file_path = approved.file_path;
    remembered_refusal(&item)?;

    if state.shares().offline(item.library) {
        return cached_while_offline(state, &item).await.map(Some);
    }

    // Signed in first with the server's stored login, if it has one, for the stat and the open.
    let location = SharePath::parse(&item.location).map_err(|_| ExternalError::NotApproved)?;
    if let Err(failure) = state.share_logins().ensure(state, &location).await {
        return login_refusal(state, &item, failure).await;
    }
    let fs = state.shares().fs();
    let mut first = timed_stat(Arc::clone(&fs), root_path.clone(), file_path.clone(), None).await;
    // A refusal with a stored login may be a stale connection, but only when the share's root
    // is refused too: one file the account may not read says nothing about the connection,
    // which other reads of the share go on using. Then sign in again once, stat once more,
    // then report.
    if matches!(first, Err(FsError::Denied))
        && matches!(
            timed_stat(Arc::clone(&fs), root_path.clone(), root_path.clone(), None).await,
            Err(FsError::Denied)
        )
        && crate::share::signed_in_again(state, &location)
            .await
            .unwrap_or(false)
    {
        first = timed_stat(Arc::clone(&fs), root_path.clone(), file_path.clone(), None).await;
    }
    let first = match first {
        Ok(stat) => stat,
        Err(FsError::Offline) => {
            state.shares().mark_offline(item.library, OFFLINE_FOR);
            return cached_while_offline(state, &item).await.map(Some);
        }
        Err(error) => return stat_refusal(state, &item, error).await,
    };
    if first.kind != FsKind::File {
        mark_gone_and_wake(state, &item).await?;
        return Err(ExternalError::Gone);
    }

    let observed_tag = external_tag(first.size, first.mtime_ns);
    if observed_tag != item.tag {
        let _changed = state
            .db()
            .set_external_stat(node, &item.tag, first.size, first.mtime_ns)
            .await
            .map_err(database_failed)?;
        state.sources().wake(item.library);
    }

    let approved = approved_item(state, node)
        .await?
        .ok_or(ExternalError::Gone)?;
    let item = approved.item;
    let cache_max = approved.cache_max;
    remembered_refusal(&item)?;
    if let Some(ready) = serve_cached(state, &item).await? {
        return Ok(Some(ready));
    }

    if first.size > state.config().max_file_bytes || first.size > cache_max / 2 {
        state
            .db()
            .set_external_unavailable(node, &item.tag, Some(Unavailable::TooLarge))
            .await
            .map_err(database_failed)?;
        return Err(ExternalError::TooLarge);
    }
    let read = state
        .shares()
        .read_turn()
        .await
        .ok_or(ExternalError::Busy)?;
    let approved = approved_item(state, node)
        .await?
        .ok_or(ExternalError::Gone)?;
    let mut item = approved.item;
    let mut root_path = approved.root_path;
    let mut file_path = approved.file_path;
    let mut cache_max = approved.cache_max;
    remembered_refusal(&item)?;
    let lease = Arc::new(ReadLease {
        _read: read,
        _flight: Arc::clone(&flight),
    });

    let mut attempt = 0;
    let mut cas_retried = false;
    let (held, old_hash) = loop {
        match canonical(
            Arc::clone(&fs),
            root_path.clone(),
            file_path.clone(),
            Some(Arc::clone(&lease)),
            state.shares().operation_timeout(),
        )
        .await
        {
            Ok(_) => {}
            Err(error) => {
                return stat_refusal(state, &item, error).await;
            }
        }
        let before = match timed_stat(
            Arc::clone(&fs),
            root_path.clone(),
            file_path.clone(),
            Some(Arc::clone(&lease)),
        )
        .await
        {
            Ok(stat) if stat.kind == FsKind::File => stat,
            Ok(_) => {
                mark_gone_and_wake(state, &item).await?;
                return Err(ExternalError::Gone);
            }
            Err(error) => return stat_refusal(state, &item, error).await,
        };
        let before_tag = external_tag(before.size, before.mtime_ns);
        if before_tag != item.tag {
            let _ = state
                .db()
                .set_external_stat(node, &item.tag, before.size, before.mtime_ns)
                .await
                .map_err(database_failed)?;
            state.sources().wake(item.library);
            item = state
                .db()
                .external_item(node)
                .await
                .map_err(database_failed)?
                .ok_or(ExternalError::Gone)?;
            if item.tag != before_tag {
                if attempt == 1 {
                    return Err(ExternalError::Changing);
                }
                attempt += 1;
                continue;
            }
        }
        if before.size > state.config().max_file_bytes || before.size > cache_max / 2 {
            state
                .db()
                .set_external_unavailable(node, &item.tag, Some(Unavailable::TooLarge))
                .await
                .map_err(database_failed)?;
            return Err(ExternalError::TooLarge);
        }
        let approved = approved_item(state, node)
            .await?
            .ok_or(ExternalError::Gone)?;
        remembered_refusal(&approved.item)?;
        if approved.root_path != root_path
            || approved.file_path != file_path
            || approved.item.tag != item.tag
        {
            item = approved.item;
            root_path = approved.root_path;
            file_path = approved.file_path;
            cache_max = approved.cache_max;
            continue;
        }
        item = approved.item;
        cache_max = approved.cache_max;
        if before.size > state.config().max_file_bytes || before.size > cache_max / 2 {
            state
                .db()
                .set_external_unavailable(node, &item.tag, Some(Unavailable::TooLarge))
                .await
                .map_err(database_failed)?;
            return Err(ExternalError::TooLarge);
        }
        let old_hash = item.sha256;
        let reader = match open(
            Arc::clone(&fs),
            root_path.clone(),
            file_path.clone(),
            Some(Arc::clone(&lease)),
            state.shares().operation_timeout(),
        )
        .await
        {
            Ok(reader) => reader,
            Err(FsError::Gone) => {
                mark_gone_and_wake(state, &item).await?;
                return Err(ExternalError::Gone);
            }
            Err(FsError::Escaped) => {
                escape_event(state, &item);
                mark_gone_and_wake(state, &item).await?;
                return Err(ExternalError::Gone);
            }
            Err(FsError::Denied) => {
                state
                    .db()
                    .set_external_unavailable(node, &item.tag, Some(Unavailable::Denied))
                    .await
                    .map_err(database_failed)?;
                return Err(ExternalError::Denied);
            }
            Err(FsError::Offline) => {
                state.shares().mark_offline(item.library, OFFLINE_FOR);
                return Err(ExternalError::Offline);
            }
            Err(FsError::Failed) => return Err(ExternalError::Failed),
        };
        let reader = Box::new(LeaseReader::new(
            reader,
            Arc::clone(&lease),
            state.shares().operation_timeout(),
        ));
        let held = match state.blobs().write_reader(reader, before.size).await {
            Ok(held) => held,
            Err(BlobError::TooLarge { .. }) if attempt == 0 => {
                attempt += 1;
                continue;
            }
            Err(error) => {
                if let Some(error) = reader_error(&error) {
                    return stat_refusal(state, &item, error).await;
                }
                return Err(blob_failed(error));
            }
        };
        let after = match timed_stat(
            Arc::clone(&fs),
            root_path.clone(),
            file_path.clone(),
            Some(Arc::clone(&lease)),
        )
        .await
        {
            Ok(stat) => stat,
            Err(error) => {
                discard(state, held).await;
                return stat_refusal(state, &item, error).await;
            }
        };
        let torn = held.blob().size != before.size
            || after.kind != FsKind::File
            || after.size != before.size
            || after.mtime_ns != before.mtime_ns;
        if torn {
            discard(state, held).await;
            if attempt == 1 {
                return Err(ExternalError::Changing);
            }
            attempt += 1;
            continue;
        }

        if let Some(revision) = pin_and_record(state, &item, &held).await? {
            item.revision = revision;
            break (held, old_hash);
        }

        discard(state, held).await;
        state.sources().wake(item.library);
        if cas_retried {
            return Err(ExternalError::Changing);
        }
        cas_retried = true;
        let approved = approved_item(state, node)
            .await?
            .ok_or(ExternalError::Gone)?;
        remembered_refusal(&approved.item)?;
        item = approved.item;
        root_path = approved.root_path;
        file_path = approved.file_path;
        cache_max = approved.cache_max;
    };
    drop(lease);

    finish_read(state, &item, held, old_hash).await.map(Some)
}

/// The S3 arm of `materialise`: `HEAD`, then one whole-object `GET` with `If-Match` on the ETag
/// just seen, streamed into the content store, then the shared tail. An archived object is
/// never asked for; a body that is not exactly the object is never kept.
async fn materialise_s3(
    state: &AppState,
    node: NodeId,
    flight: Arc<Flight>,
) -> Result<Ready, ExternalError> {
    let _flight = flight;
    let s3 = state.s3();
    let mut item = current_item(state, node).await?;
    // The settings are read again: an endpoint no longer approved refuses even cached content.
    let mut target = s3_target(state, item.library).await?;
    s3_remembered_refusal(&item)?;
    let mut changed_retried = false;
    let mut cas_retried = false;
    loop {
        if let Some(reason) = s3_paused(state, item.library).await? {
            return s3_from_cache(state, &item, reason).await;
        }

        let key = format!("{}{}", target.prefix(), item.repository_path);
        let head = match tokio::time::timeout(STAT_WAIT, s3.head(&target, &key)).await {
            Ok(Ok(head)) => head,
            Ok(Err(error)) => return s3_refusal(state, &item, error).await,
            Err(_) => return s3_refusal(state, &item, S3Error::TimedOut).await,
        };
        let archived = archived_class(head.class.as_deref()) && !head.restored;
        let tag = object_tag(head.size, head.modified_s, &head.etag, archived);
        if tag != item.tag {
            let _moved = state
                .db()
                .set_external_seen(node, &item.tag, &tag, head.size)
                .await
                .map_err(database_failed)?;
            state.sources().wake(item.library);
            item = current_item(state, node).await?;
        }
        if archived {
            return Err(ExternalError::Archived);
        }
        if item.tag != tag {
            // Someone else moved the tag meanwhile: look again once.
            if changed_retried {
                return Err(ExternalError::Changing);
            }
            changed_retried = true;
            continue;
        }
        s3_remembered_refusal(&item)?;
        if let Some(version) = head.version.as_deref()
            && item.version.as_deref() != Some(version)
        {
            let _ = state
                .db()
                .set_external_version(node, &tag, Some(version))
                .await
                .map_err(database_failed)?;
        }
        if let Some(ready) = serve_cached(state, &item).await? {
            s3.count_cache_hit(item.library);
            return Ok(ready);
        }

        let cache_max = cache_max_bytes(state).await?;
        if head.size > state.config().max_file_bytes || head.size > cache_max / 2 {
            state
                .db()
                .set_external_unavailable(node, &item.tag, Some(Unavailable::TooLarge))
                .await
                .map_err(database_failed)?;
            return Err(ExternalError::TooLarge);
        }

        let permit = s3.read_turn().await.ok_or(ExternalError::Busy)?;
        // The wait may have been long: the approval, the item and the budget are read again.
        target = s3_target(state, item.library).await?;
        item = current_item(state, node).await?;
        s3_remembered_refusal(&item)?;
        if item.unavailable == Some(Unavailable::Archived) {
            return Err(ExternalError::Archived);
        }
        if item.tag != tag {
            drop(permit);
            if changed_retried {
                return Err(ExternalError::Changing);
            }
            changed_retried = true;
            continue;
        }
        if let Some(reason) = s3_paused(state, item.library).await? {
            drop(permit);
            return s3_from_cache(state, &item, reason).await;
        }
        let old_hash = item.sha256;
        let key = format!("{}{}", target.prefix(), item.repository_path);
        let (answer, body) = match s3.get(&target, &key, &head.etag, None).await {
            Ok(got) => got,
            Err(S3Error::Precondition) => {
                // Replaced since the `HEAD`: look again once.
                drop(permit);
                if changed_retried {
                    return Err(ExternalError::Changing);
                }
                changed_retried = true;
                continue;
            }
            Err(error) => return s3_refusal(state, &item, error).await,
        };
        if answer.size != head.size || body.length() != Some(head.size) {
            return Err(ExternalError::Changing);
        }
        let held = match crate::s3::store_body(state.blobs(), body, head.size).await {
            Ok(held) => held,
            Err(StoreFailure::Torn) => return Err(ExternalError::Changing),
            Err(StoreFailure::Stream(error)) => {
                eprintln!("sharecraft-server: an S3 read stopped part way: {error}");
                s3.mark_offline(item.library, OFFLINE_FOR);
                return Err(ExternalError::Offline);
            }
            Err(StoreFailure::Store(error)) => return Err(blob_failed(error)),
        };
        if held.blob().size != head.size {
            discard(state, held).await;
            return Err(ExternalError::Changing);
        }
        if let Some(revision) = pin_and_record(state, &item, &held).await? {
            item.revision = revision;
            drop(permit);
            return finish_read(state, &item, held, old_hash).await;
        }
        // The listing moved the tag while the bytes were coming: they are not this item's.
        discard(state, held).await;
        drop(permit);
        state.sources().wake(item.library);
        if cas_retried {
            return Err(ExternalError::Changing);
        }
        cas_retried = true;
        item = current_item(state, node).await?;
        s3_remembered_refusal(&item)?;
    }
}

/// How many times in all a SharePoint download is tried when its stream breaks.
const DOWNLOAD_TRIES: u32 = 3;
/// Pieces of a download waiting for the store, at most.
const DOWNLOAD_QUEUE: usize = 2;

/// Where the library of a SharePoint item is read from.
struct GraphPlace {
    /// The connection the library's approval belongs to.
    tenant: uuid::Uuid,
    graph: Arc<Graph>,
    drive: String,
    state: GraphState,
}

/// The SharePoint arm of `materialise`: the item is asked of Graph (which also says whether it
/// changed, is gone, locked or flagged), then its bytes are downloaded from the address Graph
/// gave, streamed into the content store while SHA-256 and QuickXorHash are worked out
/// together. Bytes that are not the size and the QuickXorHash SharePoint reported are never
/// kept. The download address lives in a local variable of this read: it is never stored,
/// logged or sent anywhere but to its own host without a token.
async fn materialise_graph(
    state: &AppState,
    node: NodeId,
    flight: Arc<Flight>,
) -> Result<Ready, ExternalError> {
    let _flight = flight;
    let mut item = current_item(state, node).await?;
    let mut changed_retried = false;
    let mut cas_retried = false;
    loop {
        remembered_refusal(&item)?;
        let mut place = graph_place(state, &item).await?;
        // The table's row is looked at on every read, with the cache or without: what the
        // library no longer lists (flagged, restricted) is not opened through a stale node.
        graph_row_refusal(state, &item, &place.state).await?;
        if state.shares().offline(item.library) {
            return cached_unless_flagged(state, &item).await;
        }
        let remote_id = item.remote_id.clone().ok_or(ExternalError::Failed)?;
        // A refused sign-in may be another front end's renewal of the secret (design D98): the
        // connection is read again and the request repeated once with a rebuilt client.
        let asked = state
            .graphs()
            .with_rebuild(state, place.tenant, Arc::clone(&place.graph), |graph| {
                let (drive, id) = (place.drive.clone(), remote_id.clone());
                async move { graph.item(&drive, &id).await }
            })
            .await;
        let (seen, url) = match asked {
            Ok((graph, found)) => {
                place.graph = graph;
                found
            }
            Err(error) => return graph_refusal(state, &item, error).await,
        };
        if seen.deleted || seen.kind != GraphKind::File {
            mark_gone_and_wake(state, &item).await?;
            return Err(ExternalError::Gone);
        }
        if seen.flagged {
            state
                .db()
                .set_external_unavailable(node, &item.tag, Some(Unavailable::Flagged))
                .await
                .map_err(database_failed)?;
            state.sources().wake(item.library);
            return Err(ExternalError::Flagged);
        }
        if seen.own_permissions && !place.state.show_restricted {
            // Restricted in SharePoint since the listing: not noted on the item, which shows
            // again as soon as the administrator allows it.
            state.sources().wake(item.library);
            return Err(ExternalError::Denied);
        }
        if item.unavailable == Some(Unavailable::Flagged) {
            // SharePoint now says the file is clean: the note is lifted.
            state
                .db()
                .set_external_unavailable(node, &item.tag, None)
                .await
                .map_err(database_failed)?;
            item.unavailable = None;
        }
        let tag = graph_tag(&seen);
        if tag != item.tag {
            // The file is not what the listing says: the library is looked at again, and this
            // read goes on with the file as it is now.
            let _moved = state
                .db()
                .set_graph_seen(
                    node,
                    &item.tag,
                    &tag,
                    seen.size,
                    seen.mtime_ns.unwrap_or_default(),
                )
                .await
                .map_err(database_failed)?;
            state.sources().wake(item.library);
            item = current_item(state, node).await?;
            if item.tag != tag {
                if changed_retried {
                    return Err(ExternalError::Changing);
                }
                changed_retried = true;
                continue;
            }
        }
        remembered_refusal(&item)?;
        if let Some(ready) = serve_cached(state, &item).await? {
            return Ok(ready);
        }

        let cache_max = cache_max_bytes(state).await?;
        // A library connected read and write holds every file, so the cache's size does not
        // limit a file there: the organisation's largest file does.
        let read_write = state
            .db()
            .source_of(item.library)
            .await
            .map_err(database_failed)?
            .is_some_and(|(config, _)| config.mode == SourceMode::ReadWrite);
        if item.size > state.config().max_file_bytes || (!read_write && item.size > cache_max / 2) {
            state
                .db()
                .set_external_unavailable(node, &item.tag, Some(Unavailable::TooLarge))
                .await
                .map_err(database_failed)?;
            return Err(ExternalError::TooLarge);
        }
        let Some(url) = url else {
            eprintln!(
                "sharecraft-server: SharePoint gave no download address for node {}",
                node.0
            );
            return Err(ExternalError::Failed);
        };

        let permit = state
            .shares()
            .read_turn()
            .await
            .ok_or(ExternalError::Busy)?;
        // The wait may have been long: the approval and the item are read again.
        let place = graph_place(state, &item).await?;
        item = current_item(state, node).await?;
        remembered_refusal(&item)?;
        graph_row_refusal(state, &item, &place.state).await?;
        if item.tag != tag {
            drop(permit);
            if changed_retried {
                return Err(ExternalError::Changing);
            }
            changed_retried = true;
            continue;
        }

        let old_hash = item.sha256;
        let mut stale = false;
        let mut result = download_checked(state, &place.graph, &item, &url, &mut stale).await;
        if stale && result.is_err() {
            // The pre-authenticated address was refused (it may have expired): one fresh one.
            // The item may have changed since it was looked at a moment ago: it is judged
            // again as at the first look, and a refusal answers as that refusal does.
            match place.graph.item(&place.drive, &remote_id).await {
                Ok((again, _)) if again.deleted || again.kind != GraphKind::File => {
                    mark_gone_and_wake(state, &item).await?;
                    return Err(ExternalError::Gone);
                }
                Ok((again, _)) if again.flagged => {
                    state
                        .db()
                        .set_external_unavailable(node, &item.tag, Some(Unavailable::Flagged))
                        .await
                        .map_err(database_failed)?;
                    state.sources().wake(item.library);
                    return Err(ExternalError::Flagged);
                }
                Ok((again, _)) if again.own_permissions && !place.state.show_restricted => {
                    state.sources().wake(item.library);
                    return Err(ExternalError::Denied);
                }
                Ok((again, Some(url))) if graph_tag(&again) == item.tag => {
                    let mut ignored = false;
                    result = download_checked(state, &place.graph, &item, &url, &mut ignored).await;
                }
                Ok(_) => {}
                Err(GraphError::NotFound) => {
                    mark_gone_and_wake(state, &item).await?;
                    return Err(ExternalError::Gone);
                }
                // Any other trouble keeps the first answer.
                Err(_) => {}
            }
        }
        let held = match result {
            Ok(held) => held,
            Err(error) => {
                drop(permit);
                return Err(error);
            }
        };
        if let Some(revision) = pin_and_record(state, &item, &held).await? {
            item.revision = revision;
            drop(permit);
            return finish_read(state, &item, held, old_hash).await;
        }
        // The listing moved the tag while the bytes were coming: they are not this item's.
        discard(state, held).await;
        drop(permit);
        state.sources().wake(item.library);
        if cas_retried {
            return Err(ExternalError::Changing);
        }
        cas_retried = true;
        item = current_item(state, node).await?;
    }
}

/// Downloads the bytes of `seen`, the SharePoint item of the file `node` as Graph answered it
/// just now, from `url` (the address that answer gave) into the content store, as a read does:
/// in its turn with the other reads, and checked against `seen`'s size and QuickXorHash. The
/// stored content, held; nothing is recorded on the item. For the version the queue worker keeps
/// before it writes over it (`sharepoint_hold::keep_covered`).
pub(crate) async fn download_seen(
    state: &AppState,
    graph: &Graph,
    node: NodeId,
    seen: &records::GraphItem,
    url: &crate::graph::DownloadUrl,
) -> Result<Held, ExternalError> {
    let mut item = current_item(state, node).await?;
    item.tag = graph_tag(seen);
    item.size = seen.size;
    let permit = state
        .shares()
        .read_turn()
        .await
        .ok_or(ExternalError::Busy)?;
    let mut stale = false;
    let held = download_checked(state, graph, &item, url, &mut stale).await;
    drop(permit);
    held
}

/// The refusals a SharePoint file's History and its versions answer before Graph is asked: a
/// file noted as gone, refused or flagged, or no longer let through by the library's table.
async fn version_place(
    state: &AppState,
    node: NodeId,
) -> Result<(ExternalItem, GraphPlace), ExternalError> {
    let item = current_item(state, node).await?;
    if item.kind != SourceKind::SharePoint {
        return Err(ExternalError::Gone);
    }
    match item.unavailable {
        Some(Unavailable::Gone) => return Err(ExternalError::Gone),
        Some(Unavailable::Denied) => return Err(ExternalError::Denied),
        Some(Unavailable::Flagged) => return Err(ExternalError::Flagged),
        _ => {}
    }
    let place = graph_place(state, &item).await?;
    graph_row_refusal(state, &item, &place.state).await?;
    // SharePoint is asked even when a read found it offline a moment ago: History and its
    // versions are opened by a person, and one request says whether it is back.
    Ok((item, place))
}

/// What a failed request for a file's versions means.
fn version_refusal(state: &AppState, item: &ExternalItem, error: &GraphError) -> ExternalError {
    match error {
        GraphError::Throttled { .. } | GraphError::Offline => {
            state.shares().mark_offline(item.library, OFFLINE_FOR);
            ExternalError::Offline
        }
        // The sign-in is refused: the listing finds that too and marks the library.
        GraphError::Unauthorized => {
            state.sources().wake(item.library);
            ExternalError::Offline
        }
        GraphError::NotFound => ExternalError::Gone,
        GraphError::Forbidden => ExternalError::Denied,
        GraphError::Locked => ExternalError::Locked,
        GraphError::Resync
        | GraphError::Conflict
        | GraphError::NameTaken
        | GraphError::BadName
        | GraphError::TooLarge
        | GraphError::Failed(_) => {
            eprintln!("sharecraft-server: a SharePoint version request failed: {error}");
            ExternalError::Failed
        }
    }
}

/// SharePoint's versions of the file `node` (History, design section 9), asked of Graph now,
/// newest first. A file SharePoint does not have yet (a new file whose change waits) has none.
///
/// # Errors
/// `Offline` while SharePoint cannot be reached; as a read for a file that is gone, refused or
/// flagged.
pub(crate) async fn list_versions(
    state: &AppState,
    node: NodeId,
) -> Result<Vec<GraphVersion>, ExternalError> {
    let (item, place) = version_place(state, node).await?;
    let Some(remote_id) = item.remote_id.clone() else {
        return Ok(Vec::new());
    };
    let asked = state
        .graphs()
        .with_rebuild(state, place.tenant, Arc::clone(&place.graph), |graph| {
            let (drive, id) = (place.drive.clone(), remote_id.clone());
            async move { graph.versions(&drive, &id).await }
        })
        .await;
    asked
        .map(|(_, versions)| versions)
        .map_err(|error| version_refusal(state, &item, &error))
}

/// The bytes of `v`, a version of the file `node` ShareCraft does not hold: downloaded from
/// SharePoint (`/versions/{id}/content`) in its turn with the other reads, exactly the version's
/// size (Graph's version list gives no QuickXorHash; bytes held before must match their
/// SHA-256), pinned in the cache and scanned. In a read-and-write library the version is kept
/// (`opened`), held like any other kept version; in a read-only one nothing is recorded.
///
/// # Errors
/// `Gone` for a version SharePoint does not name; `Offline` while it cannot be reached;
/// `TooLarge` past the largest file; `Held` while the scanner holds it; as a read otherwise.
pub(crate) async fn fetch_version(
    state: &AppState,
    node: NodeId,
    v: &SharePointVersion,
) -> Result<Ready, ExternalError> {
    let (item, place) = version_place(state, node).await?;
    let remote_id = item.remote_id.clone().ok_or(ExternalError::Gone)?;
    let version = v.graph_version.clone().ok_or(ExternalError::Gone)?;
    let read_write = state
        .db()
        .source_of(item.library)
        .await
        .map_err(database_failed)?
        .is_some_and(|(config, _)| config.mode == SourceMode::ReadWrite);
    let cache_max = cache_max_bytes(state).await?;
    if v.size > state.config().max_file_bytes || (!read_write && v.size > cache_max / 2) {
        return Err(ExternalError::TooLarge);
    }
    let permit = state
        .shares()
        .read_turn()
        .await
        .ok_or(ExternalError::Busy)?;
    let opened = state
        .graphs()
        .with_rebuild(state, place.tenant, Arc::clone(&place.graph), |graph| {
            let (drive, id, version) = (place.drive.clone(), remote_id.clone(), version.clone());
            async move { graph.open_version(&drive, &id, &version).await }
        })
        .await;
    let download = match opened {
        Ok((_, download)) => download,
        Err(error) => {
            drop(permit);
            return Err(version_refusal(state, &item, &error));
        }
    };
    let quick = Arc::new(Mutex::new(QuickXor::new()));
    let stored = store_download(state.blobs(), download, v.size, quick).await;
    drop(permit);
    let held = match stored {
        Ok(held) => held,
        Err(DownloadFailure::Broken) => {
            state.shares().mark_offline(item.library, OFFLINE_FOR);
            return Err(ExternalError::Offline);
        }
        Err(DownloadFailure::Torn) => return Err(ExternalError::Failed),
        Err(DownloadFailure::Store(error)) => return Err(blob_failed(error)),
    };
    let blob = held.blob();
    if blob.size != v.size || v.sha256.is_some_and(|sha256| sha256 != blob.sha256) {
        eprintln!(
            "sharecraft-server: a SharePoint version of node {} did not match what was known of it",
            node.0
        );
        discard(state, held).await;
        return Err(ExternalError::Failed);
    }
    let now = OffsetDateTime::now_utc();
    state
        .db()
        .pin_cached(&blob, now)
        .await
        .map_err(database_failed)?;
    state.blobs().claimed().notify_one();
    if read_write {
        state
            .db()
            .hold_version(v.id, &blob, now)
            .await
            .map_err(database_failed)?;
    }
    if let Err(error) = scan_gate(state, &blob.sha256).await {
        drop(held);
        let _ = evict(state).await;
        return Err(error);
    }
    let _ = evict(state).await;
    Ok(Ready {
        blob,
        held,
        revision: v.revision.clone(),
    })
}

/// The bytes of `v`, a version of the SharePoint file `node`, for History's Open and Restore:
/// the held bytes when ShareCraft has them (the version's own, or the file's current bytes when
/// `v` is the version the file is now), through the scan gate; otherwise fetched
/// ([`fetch_version`]). A version a read-and-write library records that is the file's current
/// one is marked as held by those bytes.
///
/// # Errors
/// As [`fetch_version`]; `Held` while the scanner holds held bytes.
pub(crate) async fn version_bytes(
    state: &AppState,
    node: NodeId,
    v: &SharePointVersion,
) -> Result<Ready, ExternalError> {
    let item = current_item(state, node).await?;
    let current = (item.size == v.size && v.modified_ns == Some(item.mtime_ns))
        .then_some(item.sha256)
        .flatten();
    let mut held_bytes = None;
    for (sha256, own) in [(v.sha256, true), (current, false)] {
        let Some(sha256) = sha256 else { continue };
        let blob = BlobRef {
            sha256,
            size: v.size,
        };
        if let Some(held) = state.blobs().hold_stored(blob).await {
            held_bytes = Some((blob, held, own));
            break;
        }
    }
    let Some((blob, held, own)) = held_bytes else {
        return fetch_version(state, node, v).await;
    };
    let now = OffsetDateTime::now_utc();
    state
        .db()
        .pin_cached(&blob, now)
        .await
        .map_err(database_failed)?;
    if !own && v.id != uuid::Uuid::nil() {
        let read_write = state
            .db()
            .source_of(item.library)
            .await
            .map_err(database_failed)?
            .is_some_and(|(config, _)| config.mode == SourceMode::ReadWrite);
        if read_write {
            state
                .db()
                .hold_version(v.id, &blob, now)
                .await
                .map_err(database_failed)?;
        }
    }
    if let Err(error) = scan_gate(state, &blob.sha256).await {
        drop(held);
        return Err(error);
    }
    Ok(Ready {
        blob,
        held,
        revision: v.revision.clone(),
    })
}

/// Downloads `item` from `url` into the content store, checked against the size and the
/// QuickXorHash its tag names. A stream that breaks is started again, three tries in all.
/// Bytes that do not check out are removed again and the answer is `Failed`.
async fn download_checked(
    state: &AppState,
    graph: &Graph,
    item: &ExternalItem,
    url: &crate::graph::DownloadUrl,
    stale: &mut bool,
) -> Result<Held, ExternalError> {
    let expected = match graph_tag_parts(&item.tag, item.size) {
        Some(GraphTag::Quick(hash)) => Some(hash),
        // No hash yet: SharePoint will have one later; only the size can be checked now.
        Some(GraphTag::Modified(_)) => None,
        None => return Err(ExternalError::Failed),
    };
    let mut tries = 0;
    let (held, quick) = loop {
        tries += 1;
        let download = match graph.open_download(url).await {
            Ok(download) => download,
            Err(error) => {
                *stale = matches!(
                    error,
                    GraphError::NotFound | GraphError::Forbidden | GraphError::Unauthorized
                );
                return download_refusal(state, item, error).await;
            }
        };
        let quick = Arc::new(Mutex::new(QuickXor::new()));
        match store_download(state.blobs(), download, item.size, Arc::clone(&quick)).await {
            Ok(held) => break (held, quick),
            Err(DownloadFailure::Broken) if tries < DOWNLOAD_TRIES => {}
            Err(DownloadFailure::Broken) => {
                state.shares().mark_offline(item.library, OFFLINE_FOR);
                return Err(ExternalError::Offline);
            }
            Err(DownloadFailure::Torn) => {
                // The file changed (or was not what SharePoint said) while it was read.
                state.sources().wake(item.library);
                return Err(ExternalError::Failed);
            }
            Err(DownloadFailure::Store(error)) => return Err(blob_failed(error)),
        }
    };
    let got = quick
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .finalize_base64();
    let matches = held.blob().size == item.size && expected.is_none_or(|hash| hash == got);
    if !matches {
        eprintln!(
            "sharecraft-server: a SharePoint download for node {} did not match its size and hash",
            item.node.0
        );
        discard(state, held).await;
        state.sources().wake(item.library);
        return Err(ExternalError::Failed);
    }
    Ok(held)
}

/// What can go wrong between a download's body and the content store.
enum DownloadFailure {
    /// The body stopped coming or the connection failed part way.
    Broken,
    /// The body was shorter or longer than the item's size.
    Torn,
    /// The content store refused it.
    Store(BlobError),
}

/// Streams `download` into the content store through a bounded channel, exactly `size` bytes,
/// working out the QuickXorHash of what goes through. The store reads on a blocking worker; the
/// body is read here. When the store stops early its end of the channel closes and the next
/// send fails, so neither side waits on the other for ever.
async fn store_download(
    blobs: &Arc<Blobs>,
    mut download: Download,
    size: u64,
    quick: Arc<Mutex<QuickXor>>,
) -> Result<Held, DownloadFailure> {
    let (tx, rx) = tokio::sync::mpsc::channel::<io::Result<axum::body::Bytes>>(DOWNLOAD_QUEUE);
    let reader = HashingReader {
        inner: ChannelReader::new(rx),
        remaining: size,
        quick,
    };
    let write = blobs.write_reader(Box::new(reader), size);
    let pump = async move {
        loop {
            match download.chunk().await {
                Ok(Some(piece)) => {
                    if tx.send(Ok(axum::body::Bytes::from(piece))).await.is_err() {
                        return Ok(());
                    }
                }
                Ok(None) => return Ok(()),
                Err(error) => {
                    let _ = tx
                        .send(Err(io::Error::other("the SharePoint download broke")))
                        .await;
                    return Err(error);
                }
            }
        }
    };
    let (written, pumped) = tokio::join!(write, pump);
    match (pumped, written) {
        (Ok(()), Ok(held)) => Ok(held),
        (Err(_), _) => Err(DownloadFailure::Broken),
        (Ok(()), Err(BlobError::TooLarge { .. })) => Err(DownloadFailure::Torn),
        (Ok(()), Err(BlobError::Io(error))) if error.kind() == ErrorKind::UnexpectedEof => {
            Err(DownloadFailure::Torn)
        }
        (Ok(()), Err(error)) => Err(DownloadFailure::Store(error)),
    }
}

/// Reads from the body channel and fails rather than ending before `remaining` bytes, so a
/// body cut short is never placed in the store; every byte read goes through the QuickXorHash.
struct HashingReader {
    inner: ChannelReader,
    remaining: u64,
    quick: Arc<Mutex<QuickXor>>,
}

impl io::Read for HashingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n == 0 && self.remaining > 0 && !buf.is_empty() {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "the SharePoint body ended early",
            ));
        }
        if let Some(read) = buf.get(..n) {
            self.quick
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .update(read);
        }
        self.remaining = self
            .remaining
            .saturating_sub(u64::try_from(n).unwrap_or(u64::MAX));
        Ok(n)
    }
}

/// Where `item`'s library reads from, and how it is connected now. `NotApproved` when its
/// approval has been withdrawn.
async fn graph_place(state: &AppState, item: &ExternalItem) -> Result<GraphPlace, ExternalError> {
    let db = state.db();
    let connected = db
        .graph_state(item.library)
        .await
        .map_err(database_failed)?
        .ok_or(ExternalError::NotApproved)?;
    let approved = db
        .graph_libraries()
        .await
        .map_err(database_failed)?
        .into_iter()
        .find(|approved| approved.id == connected.approval)
        .ok_or(ExternalError::NotApproved)?;
    let graph = match state.graphs().for_tenant(state, approved.tenant).await {
        Ok(graph) => graph,
        Err(GraphError::NotFound) => return Err(ExternalError::NotApproved),
        Err(error) => {
            eprintln!("sharecraft-server: cannot reach a Microsoft 365 tenant: {error}");
            return Err(ExternalError::Failed);
        }
    };
    Ok(GraphPlace {
        tenant: approved.tenant,
        graph,
        drive: approved.drive_id,
        state: connected,
    })
}

/// Refuses an item the library's table no longer lets through: marked as malware, hidden as
/// restricted while that is not shown, or no longer there. The listing hides these at once, but
/// the node can outlive that for a moment, and its cached content must not be served meanwhile.
async fn graph_row_refusal(
    state: &AppState,
    item: &ExternalItem,
    connected: &GraphState,
) -> Result<(), ExternalError> {
    let id = item.remote_id.as_deref().ok_or(ExternalError::Failed)?;
    let chain = state
        .db()
        .graph_chain(item.library, id)
        .await
        .map_err(database_failed)?;
    let Some(row) = chain.first() else {
        state.sources().wake(item.library);
        return Err(ExternalError::Gone);
    };
    if row.flagged {
        state
            .db()
            .set_external_unavailable(item.node, &item.tag, Some(Unavailable::Flagged))
            .await
            .map_err(database_failed)?;
        state.sources().wake(item.library);
        return Err(ExternalError::Flagged);
    }
    let shown = crate::graph_source::entries_of(
        &chain,
        connected.folder_id.as_deref(),
        connected.show_restricted,
    );
    match shown {
        Ok(built)
            if built
                .entries
                .iter()
                .any(|e| e.remote_id.as_deref() == Some(id)) =>
        {
            Ok(())
        }
        // Restricted, here or above: not noted on the item, which shows again as soon as the
        // administrator allows it.
        Ok(built) if built.gone.contains(id) => Err(ExternalError::Denied),
        _ => {
            state.sources().wake(item.library);
            Err(ExternalError::Gone)
        }
    }
}

/// What a failed Graph request for an item means for the read of it.
async fn graph_refusal(
    state: &AppState,
    item: &ExternalItem,
    error: GraphError,
) -> Result<Ready, ExternalError> {
    match error {
        GraphError::NotFound => {
            mark_gone_and_wake(state, item).await?;
            Err(ExternalError::Gone)
        }
        GraphError::Forbidden => {
            state
                .db()
                .set_external_unavailable(item.node, &item.tag, Some(Unavailable::Denied))
                .await
                .map_err(database_failed)?;
            Err(ExternalError::Denied)
        }
        GraphError::Locked => {
            // Reading a locked file is allowed: a verified copy is still served, unless
            // SharePoint has called it malware.
            if item.unavailable == Some(Unavailable::Flagged) {
                return Err(ExternalError::Flagged);
            }
            if let Some(ready) = serve_cached(state, item).await? {
                return Ok(ready);
            }
            state
                .db()
                .set_external_unavailable(item.node, &item.tag, Some(Unavailable::Locked))
                .await
                .map_err(database_failed)?;
            Err(ExternalError::Locked)
        }
        // The sign-in is refused: the listing finds that too and marks the library not
        // connected.
        GraphError::Unauthorized => {
            state.sources().wake(item.library);
            cached_unless_flagged(state, item).await
        }
        GraphError::Throttled { .. } | GraphError::Offline => {
            state.shares().mark_offline(item.library, OFFLINE_FOR);
            cached_unless_flagged(state, item).await
        }
        // The write refusals never answer a read; they are failures all the same.
        GraphError::Resync
        | GraphError::Conflict
        | GraphError::NameTaken
        | GraphError::BadName
        | GraphError::TooLarge
        | GraphError::Failed(_) => {
            eprintln!("sharecraft-server: a SharePoint read failed: {error}");
            Err(ExternalError::Failed)
        }
    }
}

/// The cached copy for a read that cannot ask SharePoint, unless SharePoint has said the file
/// is malware: that is not forgotten until SharePoint has been asked again.
async fn cached_unless_flagged(
    state: &AppState,
    item: &ExternalItem,
) -> Result<Ready, ExternalError> {
    if item.unavailable == Some(Unavailable::Flagged) {
        return Err(ExternalError::Flagged);
    }
    cached_while_offline(state, item).await
}

/// What a failed start of a download means for the read.
async fn download_refusal(
    state: &AppState,
    item: &ExternalItem,
    error: GraphError,
) -> Result<Held, ExternalError> {
    match error {
        GraphError::Throttled { .. } | GraphError::Offline => {
            state.shares().mark_offline(item.library, OFFLINE_FOR);
            Err(ExternalError::Offline)
        }
        other => {
            eprintln!("sharecraft-server: a SharePoint download failed: {other}");
            Err(ExternalError::Failed)
        }
    }
}

/// Whether an object in `class` must be restored before it can be read.
fn archived_class(class: Option<&str>) -> bool {
    matches!(class, Some("GLACIER" | "DEEP_ARCHIVE"))
}

async fn current_item(state: &AppState, node: NodeId) -> Result<ExternalItem, ExternalError> {
    state
        .db()
        .external_item(node)
        .await
        .map_err(database_failed)?
        .ok_or(ExternalError::Gone)
}

async fn s3_target(state: &AppState, library: NodeId) -> Result<S3Target, ExternalError> {
    match state.s3().target(state, library).await {
        Ok(target) => Ok(target),
        Err(S3Error::AddressRefused) => Err(ExternalError::NotApproved),
        Err(S3Error::BadKeys) => {
            eprintln!("sharecraft-server: the stored S3 key of a library cannot be opened");
            Err(ExternalError::Failed)
        }
        Err(error) => {
            eprintln!("sharecraft-server: cannot read an S3 library's place: {error}");
            Err(ExternalError::Failed)
        }
    }
}

/// The remembered refusals of an S3 item, except archived: the `HEAD` checks that again, since
/// a restored object must become readable.
fn s3_remembered_refusal(item: &ExternalItem) -> Result<(), ExternalError> {
    match item.unavailable {
        Some(Unavailable::Archived) => Ok(()),
        _ => remembered_refusal(item),
    }
}

/// Why no request may be sent for `library` now: its store was found offline recently, or the
/// month's read budget is used up (stored usage plus what is counted and not yet stored).
async fn s3_paused(
    state: &AppState,
    library: NodeId,
) -> Result<Option<ExternalError>, ExternalError> {
    if state.s3().offline(library) {
        return Ok(Some(ExternalError::Offline));
    }
    let budget = state.db().budget(library).await.map_err(database_failed)?;
    let used = state
        .db()
        .usage(library, OffsetDateTime::now_utc().date())
        .await
        .map_err(database_failed)?;
    let unflushed = state.s3().unflushed_usage(library);
    let reads = used.read.saturating_add(unflushed.read);
    let bytes = used.bytes_down.saturating_add(unflushed.bytes_down);
    let over = reads >= budget.read_requests || budget.bytes_down.is_some_and(|max| bytes >= max);
    Ok(over.then_some(ExternalError::OverBudget))
}

/// The answer when no request may be sent: the cached content, else `reason`.
async fn s3_from_cache(
    state: &AppState,
    item: &ExternalItem,
    reason: ExternalError,
) -> Result<Ready, ExternalError> {
    if item.unavailable == Some(Unavailable::Archived) {
        return Err(ExternalError::Archived);
    }
    match serve_cached(state, item).await? {
        Some(ready) => {
            state.s3().count_cache_hit(item.library);
            Ok(ready)
        }
        None => Err(reason),
    }
}

/// What an S3 failure means for the read of `item`.
async fn s3_refusal(
    state: &AppState,
    item: &ExternalItem,
    error: S3Error,
) -> Result<Ready, ExternalError> {
    match error {
        S3Error::Unreachable | S3Error::TimedOut | S3Error::Throttled => {
            state.s3().mark_offline(item.library, OFFLINE_FOR);
            s3_from_cache(state, item, ExternalError::Offline).await
        }
        S3Error::NotFound => {
            mark_gone_and_wake(state, item).await?;
            Err(ExternalError::Gone)
        }
        S3Error::Denied => {
            state
                .db()
                .set_external_unavailable(item.node, &item.tag, Some(Unavailable::Denied))
                .await
                .map_err(database_failed)?;
            Err(ExternalError::Denied)
        }
        // The listing finds these too and marks the library not connected.
        S3Error::BadKeys | S3Error::NoBucket | S3Error::WrongRegion | S3Error::ClockSkew => {
            state.sources().wake(item.library);
            Err(ExternalError::Offline)
        }
        S3Error::AddressRefused => Err(ExternalError::NotApproved),
        S3Error::Archived => Err(ExternalError::Archived),
        S3Error::Precondition | S3Error::Unsupported | S3Error::Malformed | S3Error::Other => {
            eprintln!("sharecraft-server: an S3 read failed: {error}");
            Err(ExternalError::Failed)
        }
    }
}

async fn cache_max_bytes(state: &AppState) -> Result<u64, ExternalError> {
    let settings = state.db().share_settings().await.map_err(database_failed)?;
    Ok(state.shares().cache_max_bytes(settings.cache_max_bytes))
}

/// Pins the stored bytes and records them on the item with the compare-and-set on its tag.
/// `None` means the compare-and-set was lost: the caller discards the bytes and decides what next.
async fn pin_and_record(
    state: &AppState,
    item: &ExternalItem,
    held: &Held,
) -> Result<Option<String>, ExternalError> {
    let blob = held.blob();
    let now = OffsetDateTime::now_utc();
    state
        .db()
        .pin_cached(&blob, now)
        .await
        .map_err(database_failed)?;
    state.blobs().claimed().notify_one();
    state
        .db()
        .set_external_content(item.node, &item.tag, &blob.sha256, now)
        .await
        .map_err(database_failed)
}

/// Everything after the bytes are stored and recorded: the changed-content event, the scan gate
/// and eviction. `item` carries the revision the record returned.
async fn finish_read(
    state: &AppState,
    item: &ExternalItem,
    held: Held,
    old_hash: Option<[u8; 32]>,
) -> Result<Ready, ExternalError> {
    let blob = held.blob();
    if old_hash.is_some_and(|old| old != blob.sha256) {
        if matches!(item.kind, SourceKind::S3 | SourceKind::SharePoint) {
            eprintln!(
                "sharecraft-server: content changed without a new listing tag for node {}",
                item.node.0
            );
        } else {
            eprintln!(
                "sharecraft-server: share content changed without a new stat for node {}",
                item.node.0
            );
        }
        state.events().emit(NewEvent {
            kind: "source.content_changed",
            actor: None,
            subject: None,
            document: Some(DocId(item.node.0)),
            node: Some(item.library),
            detail: json!({ "path": item.repository_path }),
        });
    }
    if let Err(error) = scan_gate(state, &blob.sha256).await {
        drop(held);
        let _ = evict(state).await;
        return Err(error);
    }
    let _ = evict(state).await;
    Ok(Ready {
        blob,
        held,
        revision: item.revision.clone(),
    })
}

async fn approved_item(
    state: &AppState,
    node: NodeId,
) -> Result<Option<ApprovedItem>, ExternalError> {
    let Some(item) = state
        .db()
        .external_item(node)
        .await
        .map_err(database_failed)?
    else {
        return Ok(None);
    };
    let settings = state.db().share_settings().await.map_err(database_failed)?;
    let location = SharePath::parse(&item.location).map_err(|_| ExternalError::NotApproved)?;
    let root = approved_root(&location, &settings.roots)
        .cloned()
        .ok_or(ExternalError::NotApproved)?;
    // In a read-and-write library a file is read where the share has it (`remote_id`, its path
    // there), which a queued rename has not moved yet.
    let on_share = item.remote_id.as_deref().unwrap_or(&item.repository_path);
    let file = location
        .join(on_share)
        .map_err(|_| ExternalError::NotApproved)?;
    // A library connected read and write holds every file, so the cache's size does not limit
    // a file there: the organisation's largest file does.
    let read_write = state
        .db()
        .source_of(item.library)
        .await
        .map_err(database_failed)?
        .is_some_and(|(config, _)| config.mode == SourceMode::ReadWrite);
    let cache_max = if read_write {
        u64::MAX
    } else {
        state.shares().cache_max_bytes(settings.cache_max_bytes)
    };
    Ok(Some(ApprovedItem {
        item,
        root_path: root.to_path_buf(),
        file_path: file.to_path_buf(),
        cache_max,
    }))
}

fn remembered_refusal(item: &ExternalItem) -> Result<(), ExternalError> {
    match item.unavailable {
        Some(Unavailable::Gone) => Err(ExternalError::Gone),
        Some(Unavailable::Denied) => Err(ExternalError::Denied),
        Some(Unavailable::TooLarge) => Err(ExternalError::TooLarge),
        // Only an S3 item can be archived; the S3 arm checks it again with a `HEAD`.
        Some(Unavailable::Archived) => Err(ExternalError::Archived),
        // Locked and flagged are only noted: SharePoint is asked again at every read, which
        // finds the file open again, or still marked, and never downloads a marked file.
        Some(Unavailable::Locked | Unavailable::Flagged) | None => Ok(()),
    }
}

async fn serve_cached(
    state: &AppState,
    item: &ExternalItem,
) -> Result<Option<Ready>, ExternalError> {
    let Some(sha256) = item.sha256 else {
        return Ok(None);
    };
    let now = OffsetDateTime::now_utc();
    if !state
        .db()
        .touch_cached(&sha256, now)
        .await
        .map_err(database_failed)?
    {
        return Ok(None);
    }
    let blob = BlobRef {
        sha256,
        size: item.size,
    };
    let Some(held) = state.blobs().hold_stored(blob).await else {
        state
            .db()
            .unpin_cached(&sha256)
            .await
            .map_err(database_failed)?;
        return Ok(None);
    };
    if let Err(error) = scan_gate(state, &sha256).await {
        drop(held);
        let _ = evict(state).await;
        return Err(error);
    }
    Ok(Some(Ready {
        blob,
        held,
        revision: item.revision.clone(),
    }))
}

async fn cached_while_offline(
    state: &AppState,
    item: &ExternalItem,
) -> Result<Ready, ExternalError> {
    let Some(sha256) = item.sha256 else {
        return Err(ExternalError::Offline);
    };
    let blob = BlobRef {
        sha256,
        size: item.size,
    };
    let Some(held) = state.blobs().hold_stored(blob).await else {
        return Err(ExternalError::Offline);
    };
    state
        .db()
        .pin_cached(&blob, OffsetDateTime::now_utc())
        .await
        .map_err(database_failed)?;
    if let Err(error) = scan_gate(state, &sha256).await {
        drop(held);
        let _ = evict(state).await;
        return Err(error);
    }
    Ok(Ready {
        blob,
        held,
        revision: item.revision.clone(),
    })
}

async fn scan_gate(state: &AppState, sha256: &[u8; 32]) -> Result<(), ExternalError> {
    let deadline = tokio::time::Instant::now() + SCAN_WAIT;
    loop {
        match state
            .db()
            .availability(sha256)
            .await
            .map_err(database_failed)?
        {
            None => return Ok(()),
            Some(ScanState::Pending) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Some(held) => return Err(ExternalError::Held(held)),
        }
    }
}

/// Evicts cold cache pins until the configured byte bound is met. Held content is re-pinned.
pub async fn evict(state: &AppState) -> usize {
    let settings = match state.db().share_settings().await {
        Ok(settings) => settings,
        Err(error) => {
            eprintln!("sharecraft-server: cannot read share cache settings: {error}");
            return 0;
        }
    };
    let maximum = state.shares().cache_max_bytes(settings.cache_max_bytes);
    let mut removed = 0;
    let mut held_seen = std::collections::HashSet::new();
    loop {
        let bytes = match state.db().cached_bytes().await {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("sharecraft-server: cannot count share cache bytes: {error}");
                return removed;
            }
        };
        if bytes <= maximum {
            return removed;
        }
        let cold = match state.db().coldest_cached(100).await {
            Ok(cold) => cold,
            Err(error) => {
                eprintln!("sharecraft-server: cannot list share cache entries: {error}");
                return removed;
            }
        };
        if cold.is_empty() {
            return removed;
        }
        let mut progress = false;
        let mut new_held = false;
        for blob in cold {
            match state.blobs().evict_cached(state.db(), blob).await {
                Ok(CacheEviction::Held) => {
                    new_held |= held_seen.insert(blob.sha256);
                }
                Ok(CacheEviction::Removed) => {
                    progress = true;
                    removed += 1;
                }
                Ok(CacheEviction::Missing) => progress = true,
                Err(error) => eprintln!("sharecraft-server: cannot evict cached content: {error}"),
            }
            if state
                .db()
                .cached_bytes()
                .await
                .is_ok_and(|bytes| bytes <= maximum)
            {
                return removed;
            }
        }
        if !progress && !new_held {
            eprintln!(
                "sharecraft-server: share cache remains over its limit because every entry is held"
            );
            return removed;
        }
    }
}

async fn discard(state: &AppState, held: Held) {
    let blob = held.blob();
    let already_cached = state
        .db()
        .touch_cached(&blob.sha256, OffsetDateTime::now_utc())
        .await
        .unwrap_or(false);
    if already_cached {
        drop(held);
        return;
    }
    if let Err(error) = state
        .db()
        .pin_cached(&blob, OffsetDateTime::now_utc())
        .await
    {
        eprintln!("sharecraft-server: cannot register discarded share content: {error}");
        drop(held);
        return;
    }
    drop(held);
    if let Err(error) = state.db().unpin_cached(&blob.sha256).await {
        eprintln!("sharecraft-server: cannot unpin discarded share content: {error}");
        return;
    }
    if let Err(error) = state
        .blobs()
        .erase_if_unreferenced(state.db(), &blob.sha256)
        .await
    {
        eprintln!("sharecraft-server: cannot erase discarded share content: {error}");
    }
}

async fn timed_stat(
    fs: Arc<dyn ShareFs>,
    root: PathBuf,
    file: PathBuf,
    hold: Option<Arc<ReadLease>>,
) -> Result<FsStat, FsError> {
    let task = tokio::task::spawn_blocking(move || {
        let _hold = hold;
        fs.stat(&root, &file)
    });
    match tokio::time::timeout(STAT_WAIT, task).await {
        Ok(Ok(Ok(stat))) => Ok(stat),
        Ok(Ok(Err(error))) => Err(classify(&error)),
        Ok(Err(error)) => {
            eprintln!("sharecraft-server: share stat task failed: {error}");
            Err(FsError::Failed)
        }
        Err(_) => Err(FsError::Offline),
    }
}

async fn canonical(
    fs: Arc<dyn ShareFs>,
    root: PathBuf,
    file: PathBuf,
    hold: Option<Arc<ReadLease>>,
    timeout: Duration,
) -> Result<PathBuf, FsError> {
    let task = tokio::task::spawn_blocking(move || {
        let _hold = hold;
        fs.canonical(&root, &file)
    });
    match tokio::time::timeout(timeout, task).await {
        Ok(Ok(result)) => result.map_err(|error| classify(&error)),
        Ok(Err(error)) => {
            eprintln!("sharecraft-server: share canonical task failed: {error}");
            Err(FsError::Failed)
        }
        Err(_) => Err(FsError::Offline),
    }
}

async fn open(
    fs: Arc<dyn ShareFs>,
    root: PathBuf,
    file: PathBuf,
    hold: Option<Arc<ReadLease>>,
    timeout: Duration,
) -> Result<Box<dyn io::Read + Send>, FsError> {
    let task = tokio::task::spawn_blocking(move || {
        let _hold = hold;
        fs.open(&root, &file)
    });
    match tokio::time::timeout(timeout, task).await {
        Ok(Ok(result)) => result.map_err(|error| classify(&error)),
        Ok(Err(error)) => {
            eprintln!("sharecraft-server: share open task failed: {error}");
            Err(FsError::Failed)
        }
        Err(_) => Err(FsError::Offline),
    }
}

fn classify(error: &io::Error) -> FsError {
    if error.to_string() == "path refused" {
        return FsError::Escaped;
    }
    match error.kind() {
        ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::InvalidInput => FsError::Gone,
        ErrorKind::PermissionDenied => FsError::Denied,
        ErrorKind::TimedOut
        | ErrorKind::ConnectionAborted
        | ErrorKind::ConnectionReset
        | ErrorKind::NotConnected
        | ErrorKind::HostUnreachable
        | ErrorKind::NetworkUnreachable
        | ErrorKind::NetworkDown
        | ErrorKind::StaleNetworkFileHandle => FsError::Offline,
        _ if host_down(error) => FsError::Offline,
        _ => {
            eprintln!("sharecraft-server: file share read failed: {error}");
            FsError::Failed
        }
    }
}

/// Whether the error is Linux's `EHOSTDOWN`, which a CIFS mount answers when the server
/// behind it has gone; the standard library gives it no kind of its own.
fn host_down(error: &io::Error) -> bool {
    cfg!(target_os = "linux") && error.raw_os_error() == Some(112)
}

fn reader_error(error: &BlobError) -> Option<FsError> {
    let BlobError::Io(error) = error else {
        return None;
    };
    error
        .get_ref()
        .and_then(|source| source.downcast_ref::<ShareReaderError>())
        .map(|source| classify(&source.0))
}

async fn stat_refusal(
    state: &AppState,
    item: &ExternalItem,
    error: FsError,
) -> Result<Option<Ready>, ExternalError> {
    match error {
        FsError::Gone | FsError::Escaped => {
            if matches!(error, FsError::Escaped) {
                escape_event(state, item);
            }
            mark_gone_and_wake(state, item).await?;
            Err(ExternalError::Gone)
        }
        FsError::Denied => {
            state
                .db()
                .set_external_unavailable(item.node, &item.tag, Some(Unavailable::Denied))
                .await
                .map_err(database_failed)?;
            Err(ExternalError::Denied)
        }
        FsError::Offline => {
            state.shares().mark_offline(item.library, OFFLINE_FOR);
            cached_while_offline(state, item).await.map(Some)
        }
        FsError::Failed => Err(ExternalError::Failed),
    }
}

/// The answer when signing in to the share of `item` failed. Nothing about the file is
/// remembered: the login, not the file, is at fault.
async fn login_refusal(
    state: &AppState,
    item: &ExternalItem,
    failure: crate::share_login::LoginFailure,
) -> Result<Option<Ready>, ExternalError> {
    use crate::share_login::LoginFailure;
    match failure {
        LoginFailure::Refused => Err(ExternalError::Denied),
        LoginFailure::Unreachable => {
            state.shares().mark_offline(item.library, OFFLINE_FOR);
            cached_while_offline(state, item).await.map(Some)
        }
        LoginFailure::Conflict
        | LoginFailure::SecretStoreUnavailable
        | LoginFailure::SecretLost
        | LoginFailure::Other(_) => Err(ExternalError::Failed),
    }
}

async fn mark_gone_and_wake(state: &AppState, item: &ExternalItem) -> Result<(), ExternalError> {
    state
        .db()
        .set_external_unavailable(item.node, &item.tag, Some(Unavailable::Gone))
        .await
        .map_err(database_failed)?;
    state.sources().wake(item.library);
    Ok(())
}

fn escape_event(state: &AppState, item: &ExternalItem) {
    state.events().emit(NewEvent {
        kind: "source.escape_refused",
        actor: None,
        subject: None,
        document: Some(DocId(item.node.0)),
        node: Some(item.library),
        detail: json!({ "path": item.repository_path }),
    });
}

fn database_failed(error: impl std::fmt::Display) -> ExternalError {
    eprintln!("sharecraft-server: external content database failure: {error}");
    ExternalError::Failed
}

fn blob_failed(error: BlobError) -> ExternalError {
    match error {
        BlobError::TooLarge { .. } => ExternalError::Changing,
        BlobError::Io(error) => {
            eprintln!("sharecraft-server: cannot store external content: {error}");
            ExternalError::Failed
        }
        BlobError::Mismatch | BlobError::Missing(_) => {
            eprintln!("sharecraft-server: cannot store external content: {error}");
            ExternalError::Failed
        }
    }
}
