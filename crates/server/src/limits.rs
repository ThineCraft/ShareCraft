//! Limits on the listeners that face the internet with nothing in front: ShareCraft's own HTTPS
//! and the plain-HTTP redirect beside it.
//!
//! A [`Gate`] counts, per client address, the connections open and the TLS handshakes in
//! progress, and everyone's handshakes together; a connection over a limit is closed as soon as
//! it is accepted, and refusals are printed at most once a minute per address. The counts live in
//! a shared map whose entries go once they fall to zero, so the map holds only addresses with a
//! connection open.
//!
//! Every connection admitted is wrapped in [`Limited`], which closes it once no byte has moved
//! either way for [`Limits::idle`]. A long upload or download keeps moving bytes and is never
//! cut off; editing WebSockets are pinged by the server well inside the limit (see `ws`).

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, Sleep};

/// How many connections one listener takes, and how long a connection may stay quiet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// TLS handshakes in progress at once, from everyone.
    pub handshakes: usize,
    /// TLS handshakes in progress at once from one address.
    pub handshakes_per_ip: usize,
    /// Open connections from one address, handshaking or served.
    pub connections_per_ip: usize,
    /// How long a connection may move no byte either way before it is closed.
    pub idle: Duration,
}

impl Limits {
    /// The limits the server serves with.
    pub const SERVING: Limits = Limits {
        handshakes: 256,
        handshakes_per_ip: 16,
        connections_per_ip: 128,
        idle: Duration::from_secs(300),
    };
}

/// Refusals from one address are printed at most this often, as one count.
const REFUSAL_REPORT_EVERY: Duration = Duration::from_secs(60);

/// What one address has open.
#[derive(Default)]
struct Counts {
    connections: usize,
    handshakes: usize,
}

/// The counts of one listener.
#[derive(Default)]
struct Open {
    /// Handshakes in progress, from everyone.
    handshakes: usize,
    /// Per address; an entry goes when both its counts are zero.
    by_ip: HashMap<IpAddr, Counts>,
}

/// Refusals of one address not yet printed, and when it was last printed.
struct Refused {
    since_report: u64,
    last_report: Instant,
}

/// Admits connections to one listener under its [`Limits`].
pub(crate) struct Gate {
    limits: Limits,
    open: Mutex<Open>,
    /// Addresses refused within the last minute; swept as refusals are noted.
    refused: Mutex<HashMap<IpAddr, Refused>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The address `ip` is counted under: an IPv4 address mapped into IPv6 counts as itself.
fn counted(ip: IpAddr) -> IpAddr {
    ip.to_canonical()
}

impl Gate {
    pub(crate) fn new(limits: Limits) -> Arc<Self> {
        Arc::new(Gate {
            limits,
            open: Mutex::new(Open::default()),
            refused: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn limits(&self) -> Limits {
        self.limits
    }

    /// Admits a new connection from `ip`, which starts with a TLS handshake when `handshake`;
    /// `None` (and the refusal noted) when that would pass a limit.
    pub(crate) fn admit(self: &Arc<Self>, ip: IpAddr, handshake: bool) -> Option<Admitted> {
        let ip = counted(ip);
        let admitted = {
            let mut open = lock(&self.open);
            let everyone = open.handshakes;
            let counts = open.by_ip.get(&ip);
            let connections = counts.map_or(0, |c| c.connections);
            let handshakes = counts.map_or(0, |c| c.handshakes);
            let over = connections >= self.limits.connections_per_ip
                || (handshake
                    && (everyone >= self.limits.handshakes
                        || handshakes >= self.limits.handshakes_per_ip));
            if !over {
                let counts = open.by_ip.entry(ip).or_default();
                counts.connections += 1;
                if handshake {
                    counts.handshakes += 1;
                    open.handshakes += 1;
                }
            }
            !over
        };
        if !admitted {
            self.note_refusal(ip, Instant::now());
            return None;
        }
        Some(Admitted {
            connection: ConnectionPermit {
                gate: Arc::clone(self),
                ip,
            },
            handshake: handshake.then(|| HandshakePermit {
                gate: Arc::clone(self),
                ip,
            }),
        })
    }

    /// Takes one from `ip`'s counts: a connection, or a handshake, and the entry once both are
    /// zero.
    fn release(&self, ip: IpAddr, handshake: bool) {
        let mut open = lock(&self.open);
        if handshake {
            open.handshakes = open.handshakes.saturating_sub(1);
        }
        if let Entry::Occupied(mut entry) = open.by_ip.entry(ip) {
            let counts = entry.get_mut();
            if handshake {
                counts.handshakes = counts.handshakes.saturating_sub(1);
            } else {
                counts.connections = counts.connections.saturating_sub(1);
            }
            if counts.connections == 0 && counts.handshakes == 0 {
                entry.remove();
            }
        }
    }

    /// Notes a refusal of `ip` at `now` and prints what is due.
    fn note_refusal(&self, ip: IpAddr, now: Instant) {
        for (ip, count) in self.refusals_due(ip, now) {
            eprintln!("sharecraft-server: refused {count} connections from {ip}: over the limit");
        }
    }

    /// Notes a refusal of `ip` at `now`; returns the counts to print: `ip`'s when its last
    /// report is a minute old or more (or it has none), and those of other addresses left
    /// unprinted for a minute, which are then forgotten.
    fn refusals_due(&self, ip: IpAddr, now: Instant) -> Vec<(IpAddr, u64)> {
        let mut refused = lock(&self.refused);
        let mut due = Vec::new();
        refused.retain(|other, record| {
            if *other == ip
                || now.saturating_duration_since(record.last_report) < REFUSAL_REPORT_EVERY
            {
                return true;
            }
            if record.since_report > 0 {
                due.push((*other, record.since_report));
            }
            false
        });
        match refused.entry(ip) {
            Entry::Vacant(entry) => {
                entry.insert(Refused {
                    since_report: 0,
                    last_report: now,
                });
                due.push((ip, 1));
            }
            Entry::Occupied(mut entry) => {
                let record = entry.get_mut();
                record.since_report += 1;
                if now.saturating_duration_since(record.last_report) >= REFUSAL_REPORT_EVERY {
                    due.push((ip, std::mem::take(&mut record.since_report)));
                    record.last_report = now;
                }
            }
        }
        due
    }
}

/// A connection's place under its [`Gate`]: a [`ConnectionPermit`] held until it closes, and
/// a [`HandshakePermit`] held until its handshake ends, when it has one.
pub(crate) struct Admitted {
    pub(crate) connection: ConnectionPermit,
    pub(crate) handshake: Option<HandshakePermit>,
}

/// One open connection counted against its address; dropping it frees the place.
pub(crate) struct ConnectionPermit {
    gate: Arc<Gate>,
    ip: IpAddr,
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.gate.release(self.ip, false);
    }
}

/// One handshake in progress; dropping it frees the place.
pub(crate) struct HandshakePermit {
    gate: Arc<Gate>,
    ip: IpAddr,
}

impl Drop for HandshakePermit {
    fn drop(&mut self) {
        self.gate.release(self.ip, true);
    }
}

/// A connection that is closed (its reads and writes fail with `TimedOut`) once no byte has
/// moved either way for its idle limit, holding its place under the [`Gate`] until dropped.
pub struct Limited<S> {
    inner: S,
    idle: Idle,
    _permit: ConnectionPermit,
}

impl<S> Limited<S> {
    pub(crate) fn new(inner: S, idle: Duration, permit: ConnectionPermit) -> Self {
        Limited {
            inner,
            idle: Idle::new(idle),
            _permit: permit,
        }
    }

    /// The connection inside.
    pub fn get_ref(&self) -> &S {
        &self.inner
    }
}

/// The idle timer: when a byte last moved, and a timer for each direction, so a reader and a
/// writer in different tasks are each woken.
struct Idle {
    limit: Duration,
    last: Instant,
    read: Pin<Box<Sleep>>,
    write: Pin<Box<Sleep>>,
}

impl Idle {
    fn new(limit: Duration) -> Self {
        let last = Instant::now();
        let deadline = last.checked_add(limit).unwrap_or(last);
        Idle {
            limit,
            last,
            read: Box::pin(tokio::time::sleep_until(deadline)),
            write: Box::pin(tokio::time::sleep_until(deadline)),
        }
    }

    fn moved(&mut self) {
        self.last = Instant::now();
    }

    /// Whether the limit has passed since a byte last moved, as seen by `timer`; if not, `cx`
    /// is woken when it might have.
    fn expired(
        limit: Duration,
        last: Instant,
        timer: &mut Pin<Box<Sleep>>,
        cx: &mut Context<'_>,
    ) -> bool {
        let Some(deadline) = last.checked_add(limit) else {
            return false;
        };
        if timer.deadline() != deadline {
            timer.as_mut().reset(deadline);
        }
        timer.as_mut().poll(cx).is_ready()
    }

    fn read_expired(&mut self, cx: &mut Context<'_>) -> bool {
        Self::expired(self.limit, self.last, &mut self.read, cx)
    }

    fn write_expired(&mut self, cx: &mut Context<'_>) -> bool {
        Self::expired(self.limit, self.last, &mut self.write, cx)
    }
}

fn idle_error() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "the connection was idle too long")
}

impl<S: AsyncRead + Unpin> AsyncRead for Limited<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                if buf.filled().len() > before {
                    this.idle.moved();
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending if this.idle.read_expired(cx) => Poll::Ready(Err(idle_error())),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<S: AsyncWrite + Unpin> Limited<S> {
    /// The outcome of a write that made `polled`, the idle limit applied.
    fn written(
        &mut self,
        polled: Poll<io::Result<usize>>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<usize>> {
        match polled {
            Poll::Ready(Ok(n)) => {
                if n > 0 {
                    self.idle.moved();
                }
                Poll::Ready(Ok(n))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending if self.idle.write_expired(cx) => Poll::Ready(Err(idle_error())),
            Poll::Pending => Poll::Pending,
        }
    }

    /// A flush or shutdown that made `polled`, the idle limit applied.
    fn finished(
        &mut self,
        polled: Poll<io::Result<()>>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        match polled {
            Poll::Pending if self.idle.write_expired(cx) => Poll::Ready(Err(idle_error())),
            other => other,
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Limited<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.inner).poll_write(cx, buf);
        this.written(polled, cx)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.inner).poll_write_vectored(cx, bufs);
        this.written(polled, cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.inner).poll_flush(cx);
        this.finished(polled, cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.inner).poll_shutdown(cx);
        this.finished(polled, cx)
    }
}

/// A plain TCP listener under [`Limits`] (the handshake limits aside, as nothing handshakes):
/// the listener of the HTTPS redirect.
pub(crate) struct LimitedListener {
    tcp: TcpListener,
    gate: Arc<Gate>,
}

impl LimitedListener {
    pub(crate) fn new(tcp: TcpListener, limits: Limits) -> Self {
        LimitedListener {
            tcp,
            gate: Gate::new(limits),
        }
    }
}

impl axum::serve::Listener for LimitedListener {
    type Io = Limited<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, peer) = match self.tcp.accept().await {
                Ok(connection) => connection,
                Err(e) if crate::tls::is_connection_error(&e) => continue,
                Err(e) => {
                    // Out of file handles or similar: wait instead of spinning, as axum does.
                    eprintln!("sharecraft-server: cannot accept a connection: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            // Over a limit: the connection is closed as it is dropped.
            let Some(admitted) = self.gate.admit(peer.ip(), false) else {
                continue;
            };
            let idle = self.gate.limits().idle;
            return (Limited::new(stream, idle, admitted.connection), peer);
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.tcp.local_addr()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    const SMALL: Limits = Limits {
        handshakes: 3,
        handshakes_per_ip: 2,
        connections_per_ip: 3,
        idle: Duration::from_secs(1),
    };

    fn ip(last: u8) -> IpAddr {
        IpAddr::from([10, 0, 0, last])
    }

    #[tokio::test]
    async fn counts_per_address_and_forgets_an_address_with_nothing_open() {
        let gate = Gate::new(SMALL);
        let a = gate.admit(ip(1), true).unwrap();
        let b = gate.admit(ip(1), true).unwrap();
        // A third handshake from the same address is refused; another address may handshake.
        assert!(gate.admit(ip(1), true).is_none());
        let c = gate.admit(ip(2), true).unwrap();
        // Everyone's handshakes are at their limit too.
        assert!(gate.admit(ip(3), true).is_none());
        drop(a.handshake);
        drop(b.handshake);
        // Handshakes done: two connections open, a third may come, a fourth not.
        let d = gate.admit(ip(1), true).unwrap();
        assert!(gate.admit(ip(1), false).is_none());
        drop((a.connection, b.connection, d));
        drop(c);
        assert!(lock(&gate.open).by_ip.is_empty());
        assert_eq!(lock(&gate.open).handshakes, 0);
    }

    #[tokio::test]
    async fn a_mapped_address_counts_as_itself() {
        let gate = Gate::new(SMALL);
        let mapped: IpAddr = "::ffff:10.0.0.1".parse().unwrap();
        let _a = gate.admit(ip(1), false).unwrap();
        let _b = gate.admit(mapped, false).unwrap();
        let _c = gate.admit(ip(1), false).unwrap();
        assert!(gate.admit(mapped, false).is_none());
    }

    #[tokio::test]
    async fn refusals_are_reported_at_most_once_a_minute_per_address() {
        let gate = Gate::new(SMALL);
        let start = Instant::now();
        assert_eq!(gate.refusals_due(ip(1), start), vec![(ip(1), 1)]);
        for _ in 0..4 {
            assert!(
                gate.refusals_due(ip(1), start + Duration::from_secs(10))
                    .is_empty()
            );
        }
        // Another address is reported on its own.
        assert_eq!(
            gate.refusals_due(ip(2), start + Duration::from_secs(20)),
            vec![(ip(2), 1)]
        );
        assert_eq!(
            gate.refusals_due(ip(1), start + Duration::from_secs(60)),
            vec![(ip(1), 5)]
        );
        // A minute on, what ip(2) has left unreported is printed and it is forgotten.
        assert!(
            gate.refusals_due(ip(2), start + Duration::from_secs(30))
                .is_empty()
        );
        let due = gate.refusals_due(ip(3), start + Duration::from_secs(81));
        assert_eq!(due, vec![(ip(2), 1), (ip(3), 1)]);
        assert!(!lock(&gate.refused).contains_key(&ip(2)));
    }
}
