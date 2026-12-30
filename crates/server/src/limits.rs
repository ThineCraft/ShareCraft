//! Limits on the listeners that face the internet with nothing in front: ShareCraft's own HTTPS
//! and the plain-HTTP redirect beside it.
//!
//! A [`Gate`] counts, per client address (an IPv6 one by its network of 64 bits), the
//! connections open and the TLS handshakes in progress, and everyone's handshakes together; a
//! connection over a limit is closed as soon as it is accepted, and refusals are printed at most
//! once a minute per address, up to 4096 addresses remembered, the rest counted in one line. The counts live in a shared map whose entries go once they fall to zero, so the map
//! holds only addresses with a connection open.
//!
//! Every connection admitted is wrapped in [`Limited`], which closes it once no byte has moved
//! either way for [`Limits::idle`]. A long upload or download keeps moving bytes and is never
//! cut off; editing WebSockets are pinged by the server well inside the limit (see `ws`).

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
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

/// Addresses whose refusals are remembered one by one; refusals from addresses beyond these are
/// counted together, so many addresses cannot grow the memory without end.
const REFUSED_CAP: usize = 4096;

/// The remembered refusals are looked through for reports at most this often, not on every
/// refusal.
const SWEEP_EVERY: Duration = Duration::from_secs(1);

/// Refusals of one address not yet printed, and when it was last printed.
struct Refused {
    since_report: u64,
    last_report: Instant,
}

/// The refusals of one listener not yet printed.
#[derive(Default)]
struct Refusals {
    /// Addresses refused within the last minute, at most [`REFUSED_CAP`].
    by_ip: HashMap<IpAddr, Refused>,
    /// When `by_ip` was last looked through.
    last_sweep: Option<Instant>,
    /// Addresses refused while `by_ip` was full, at most [`REFUSED_CAP`] of them, and their
    /// refusals since the first of them.
    others: HashSet<IpAddr>,
    others_refused: u64,
    others_since: Option<Instant>,
}

/// A line to print about refusals.
#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    /// This many from one address (an IPv6 one standing for its network of 64 bits).
    Address(IpAddr, u64),
    /// This many from this many addresses not remembered one by one (at least as many when
    /// the count reached [`REFUSED_CAP`]).
    Others { connections: u64, addresses: usize },
}

impl Refusal {
    fn message(&self) -> String {
        let connections = |count: u64| {
            if count == 1 {
                "1 connection".to_owned()
            } else {
                format!("{count} connections")
            }
        };
        match self {
            Refusal::Address(ip, count) => format!(
                "refused {} from {}: over the limit",
                connections(*count),
                shown(*ip)
            ),
            Refusal::Others {
                connections: count,
                addresses,
            } => {
                let at_least = if *addresses >= REFUSED_CAP {
                    "at least "
                } else {
                    ""
                };
                let plural = if *addresses == 1 { "" } else { "es" };
                format!(
                    "refused {} from {at_least}{addresses} other address{plural}: over the limit",
                    connections(*count)
                )
            }
        }
    }
}

/// Admits connections to one listener under its [`Limits`].
pub(crate) struct Gate {
    limits: Limits,
    open: Mutex<Open>,
    /// Refusals not yet printed.
    refused: Mutex<Refusals>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The address `ip` is counted under: an IPv4 address mapped into IPv6 counts as itself, and
/// an IPv6 address as its network of 64 bits, which one host is often given whole.
fn counted(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !u128::from(u64::MAX))),
        v4 => v4,
    }
}

/// How a counted address is printed: an IPv6 one with its `/64`.
fn shown(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("{v6}/64"),
    }
}

impl Gate {
    pub(crate) fn new(limits: Limits) -> Arc<Self> {
        Arc::new(Gate {
            limits,
            open: Mutex::new(Open::default()),
            refused: Mutex::new(Refusals::default()),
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
        for refusal in self.refusals_due(ip, now) {
            eprintln!("sharecraft-server: {}", refusal.message());
        }
    }

    /// Notes a refusal of `ip` at `now`; returns the lines to print: `ip`'s when its last
    /// report is a minute old or more (or it has none); at most once a second, those of other
    /// addresses left unprinted for a minute, which are then forgotten; and, a minute after the
    /// first of them, the count of refusals from addresses not remembered one by one.
    fn refusals_due(&self, ip: IpAddr, now: Instant) -> Vec<Refusal> {
        let mut guard = lock(&self.refused);
        let refused = &mut *guard;
        let mut due = Vec::new();
        let sweep = refused
            .last_sweep
            .is_none_or(|last| now.saturating_duration_since(last) >= SWEEP_EVERY);
        if sweep {
            refused.last_sweep = Some(now);
            refused.by_ip.retain(|other, record| {
                if *other == ip
                    || now.saturating_duration_since(record.last_report) < REFUSAL_REPORT_EVERY
                {
                    return true;
                }
                if record.since_report > 0 {
                    due.push(Refusal::Address(*other, record.since_report));
                }
                false
            });
            if refused
                .others_since
                .is_some_and(|since| now.saturating_duration_since(since) >= REFUSAL_REPORT_EVERY)
            {
                due.push(Refusal::Others {
                    connections: std::mem::take(&mut refused.others_refused),
                    addresses: refused.others.len(),
                });
                refused.others.clear();
                refused.others_since = None;
            }
        }
        let full = refused.by_ip.len() >= REFUSED_CAP;
        match refused.by_ip.entry(ip) {
            Entry::Vacant(_) if full => {
                if refused.others.len() < REFUSED_CAP {
                    refused.others.insert(ip);
                }
                refused.others_refused += 1;
                refused.others_since.get_or_insert(now);
            }
            Entry::Vacant(entry) => {
                entry.insert(Refused {
                    since_report: 0,
                    last_report: now,
                });
                due.push(Refusal::Address(ip, 1));
            }
            Entry::Occupied(mut entry) => {
                let record = entry.get_mut();
                record.since_report += 1;
                if now.saturating_duration_since(record.last_report) >= REFUSAL_REPORT_EVERY {
                    due.push(Refusal::Address(
                        ip,
                        std::mem::take(&mut record.since_report),
                    ));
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

    fn address(ip: IpAddr, count: u64) -> Refusal {
        Refusal::Address(ip, count)
    }

    #[tokio::test]
    async fn refusals_are_reported_at_most_once_a_minute_per_address() {
        let gate = Gate::new(SMALL);
        let start = Instant::now();
        assert_eq!(gate.refusals_due(ip(1), start), vec![address(ip(1), 1)]);
        for _ in 0..4 {
            assert!(
                gate.refusals_due(ip(1), start + Duration::from_secs(10))
                    .is_empty()
            );
        }
        // Another address is reported on its own.
        assert_eq!(
            gate.refusals_due(ip(2), start + Duration::from_secs(20)),
            vec![address(ip(2), 1)]
        );
        assert_eq!(
            gate.refusals_due(ip(1), start + Duration::from_secs(60)),
            vec![address(ip(1), 5)]
        );
        // A minute on, what ip(2) has left unreported is printed and it is forgotten.
        assert!(
            gate.refusals_due(ip(2), start + Duration::from_secs(30))
                .is_empty()
        );
        let due = gate.refusals_due(ip(3), start + Duration::from_secs(81));
        assert_eq!(due, vec![address(ip(2), 1), address(ip(3), 1)]);
        assert!(!lock(&gate.refused).by_ip.contains_key(&ip(2)));
    }

    // Final review I2 (S4 item 1): one IPv6 network of 64 bits counts as one address, as a
    // single host may hold all of it.
    #[tokio::test]
    async fn an_ipv6_network_counts_as_one_address() {
        let gate = Gate::new(SMALL);
        let one: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let two: IpAddr = "2001:db8:1:2:ffff:ffff:ffff:fffe".parse().unwrap();
        let elsewhere: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        let _a = gate.admit(one, false).unwrap();
        let _b = gate.admit(two, false).unwrap();
        let _c = gate.admit(one, false).unwrap();
        assert!(gate.admit(two, false).is_none());
        let _d = gate.admit(elsewhere, false).unwrap();
        assert_eq!(counted(two), "2001:db8:1:2::".parse::<IpAddr>().unwrap());
        assert_eq!(shown(counted(two)), "2001:db8:1:2::/64");
        assert_eq!(shown(ip(1)), "10.0.0.1");
    }

    // Final review I2 (S4 item 2): refusals from many addresses neither sweep the whole map
    // on each refusal nor grow it without end; those beyond the cap are counted together.
    #[tokio::test]
    async fn refusals_from_many_addresses_are_capped_and_counted_together() {
        let gate = Gate::new(SMALL);
        let start = Instant::now();
        let many = |n: u32| IpAddr::from(std::net::Ipv4Addr::from(0x0b00_0000 + n));
        for n in 0..u32::try_from(REFUSED_CAP).unwrap() {
            assert_eq!(gate.refusals_due(many(n), start), vec![address(many(n), 1)]);
        }
        // Beyond the cap: not remembered one by one, nothing printed yet.
        for n in 0..10 {
            let extra = many(1_000_000 + n);
            assert!(gate.refusals_due(extra, start).is_empty());
            assert!(gate.refusals_due(extra, start).is_empty());
        }
        assert_eq!(lock(&gate.refused).by_ip.len(), REFUSED_CAP);
        // Swept at most once a second: half a second on, nothing is due.
        assert!(
            gate.refusals_due(many(0), start + Duration::from_millis(500))
                .is_empty()
        );
        // A minute on, the remembered ones are printed and forgotten, and the others counted
        // in one line.
        let due = gate.refusals_due(ip(1), start + Duration::from_secs(61));
        assert!(due.contains(&address(many(0), 1)), "{due:?}");
        assert!(
            due.contains(&Refusal::Others {
                connections: 20,
                addresses: 10,
            }),
            "{due:?}"
        );
        assert!(due.contains(&address(ip(1), 1)), "{due:?}");
        assert_eq!(lock(&gate.refused).by_ip.len(), 1);
    }

    // Final review I2 (S4 item 6): the counts read as English.
    #[test]
    fn refusals_read_plainly() {
        assert_eq!(
            address(ip(1), 1).message(),
            "refused 1 connection from 10.0.0.1: over the limit"
        );
        assert_eq!(
            address(ip(1), 5).message(),
            "refused 5 connections from 10.0.0.1: over the limit"
        );
        assert_eq!(
            Refusal::Others {
                connections: 1,
                addresses: 1
            }
            .message(),
            "refused 1 connection from 1 other address: over the limit"
        );
        assert_eq!(
            Refusal::Others {
                connections: 7,
                addresses: 3
            }
            .message(),
            "refused 7 connections from 3 other addresses: over the limit"
        );
    }
}
