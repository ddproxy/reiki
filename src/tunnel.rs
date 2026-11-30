//! A CONNECT-only forward proxy. Bytes are copied in both directions without being read,
//! so the client's own TLS session reaches the destination untouched.

use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream, lookup_host};
use tokio::sync::watch;

use crate::config::TunnelConfig;
use crate::intercept::{InterceptAuth, InterceptPlan, Interceptor, Prefixed};

const MAX_REQUEST_HEAD: usize = 8 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
/// An opaque tunnel is closed after this long, so idle ones cannot hold a slot forever.
const MAX_TUNNEL_LIFETIME: Duration = Duration::from_secs(3600);
/// Most tunnels one peer address may hold open at once.
const MAX_TUNNELS_PER_PEER: usize = 64;
/// No bytes in either direction for this long makes a tunnel idle at stop.
const IDLE_AFTER: Duration = Duration::from_secs(1);

/// One entry of the destination allowlist.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    host: Host,
    port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Host {
    Any,
    Exact(String),
    /// `*.example.com`: any subdomain, not the apex.
    Suffix(String),
}

impl Rule {
    /// `host`, `host:port`, `[ipv6]:port`, `*.host` or `*`; the port defaults to 443.
    fn parse(text: &str) -> Option<Self> {
        // Whitespace and a trailing dot are almost always typos, and can never match a CONNECT
        // target as written.
        if text.is_empty() || text.chars().any(char::is_whitespace) || text.ends_with('.') {
            return None;
        }
        let (host, port) = split_host_port(text, Some(443))?;
        let host = match host.as_str() {
            "" => return None,
            "*" => Host::Any,
            h if h.starts_with("*.") && h.len() > 2 => Host::Suffix(h[1..].to_owned()),
            h if h.contains('*') => return None,
            h => Host::Exact(h.to_owned()),
        };
        Some(Self { host, port })
    }

    fn allows(&self, host: &str, port: u16) -> bool {
        self.port == port
            && match &self.host {
                Host::Any => true,
                Host::Exact(h) => h == host,
                Host::Suffix(suffix) => host.len() > suffix.len() && host.ends_with(suffix),
            }
    }
}

/// Checks an allowlist entry without building the tunnel.
pub fn valid_rule(text: &str) -> bool {
    Rule::parse(text).is_some()
}

/// True when the allowlist `entries` permit `host:port`.
pub fn allowed(entries: &[String], host: &str, port: u16) -> bool {
    entries
        .iter()
        .filter_map(|e| Rule::parse(e))
        .any(|r| r.allows(host, port))
}

/// The part of the tunnel policy a reload can replace while connections are open.
struct Policy {
    rules: Vec<Rule>,
    /// The `allow` entries as written, to describe what a reload changed.
    allow: Vec<String>,
    connect_timeout: Duration,
    allow_loopback: bool,
    deny_private: bool,
    close_idle_on_stop: bool,
}

impl Policy {
    fn from_config(config: &TunnelConfig) -> Self {
        Self {
            rules: config.allow.iter().filter_map(|r| Rule::parse(r)).collect(),
            allow: config.allow.clone(),
            connect_timeout: Duration::from_secs(config.connect_timeout_secs),
            allow_loopback: config.allow_loopback,
            deny_private: config.deny_private,
            close_idle_on_stop: config.close_idle_on_stop,
        }
    }
}

pub struct Tunnel {
    policy: RwLock<Arc<Policy>>,
    interceptor: Option<Arc<Interceptor>>,
    /// Fixed at startup: changing it needs a restart so open tunnels keep one cut deadline.
    drain: Duration,
}

/// A validated change to the tunnel, ready to apply without any further failure.
pub struct TunnelPlan {
    policy: Arc<Policy>,
    intercept: Option<InterceptPlan>,
    /// What changes, such as `tunnel allow +2/-0`.
    pub changed: Vec<String>,
    /// Settings that differ from the running tunnel but cannot be applied live.
    pub restart_needed: Vec<String>,
}

impl Tunnel {
    pub fn new(config: &TunnelConfig) -> Self {
        Self {
            policy: RwLock::new(Arc::new(Policy::from_config(config))),
            interceptor: None,
            drain: Duration::from_secs(config.stop_drain_timeout_secs),
        }
    }

    /// Answers CONNECT requests for the interceptor's hosts itself instead of copying bytes.
    #[must_use]
    pub fn with_interceptor(mut self, interceptor: Arc<Interceptor>) -> Self {
        self.interceptor = Some(interceptor);
        self
    }

    fn policy(&self) -> Arc<Policy> {
        let guard = self.policy.read().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&guard)
    }

    /// Checks `config` against the running tunnel and describes what a reload would change, with the listen address and interception add or remove needing a restart.
    pub fn plan_reload(&self, config: &TunnelConfig) -> Result<TunnelPlan, String> {
        let current = self.policy();
        let next = Arc::new(Policy::from_config(config));
        let mut changed = Vec::new();
        let added = next
            .allow
            .iter()
            .filter(|a| !current.allow.contains(a))
            .count();
        let removed = current
            .allow
            .iter()
            .filter(|a| !next.allow.contains(a))
            .count();
        if added + removed > 0 {
            changed.push(format!("tunnel allow +{added}/-{removed}"));
        }
        if current.deny_private != next.deny_private {
            changed.push(format!("tunnel deny_private {}", next.deny_private));
        }
        if current.allow_loopback != next.allow_loopback {
            changed.push(format!("tunnel allow_loopback {}", next.allow_loopback));
        }
        if current.connect_timeout != next.connect_timeout {
            changed.push("tunnel connect_timeout_secs".to_owned());
        }
        if current.close_idle_on_stop != next.close_idle_on_stop {
            changed.push(format!(
                "tunnel close_idle_on_stop {}",
                next.close_idle_on_stop
            ));
        }
        let mut restart_needed = Vec::new();
        if self.drain != Duration::from_secs(config.stop_drain_timeout_secs) {
            restart_needed.push("tunnel.stop_drain_timeout_secs".to_owned());
        }
        let intercept = match (&self.interceptor, &config.intercept) {
            (Some(running), Some(wanted)) => {
                let plan = running.plan_reload(wanted)?;
                changed.extend(plan.changed.iter().cloned());
                Some(plan)
            }
            (None, None) => None,
            (Some(_), None) => {
                restart_needed.push("tunnel.intercept removed".to_owned());
                None
            }
            (None, Some(_)) => {
                restart_needed.push("tunnel.intercept added".to_owned());
                None
            }
        };
        Ok(TunnelPlan {
            policy: next,
            intercept,
            changed,
            restart_needed,
        })
    }

    /// Swaps in a plan from [`Tunnel::plan_reload`]. Open tunnels keep running.
    pub fn apply_reload(&self, plan: TunnelPlan) {
        *self.policy.write().unwrap_or_else(PoisonError::into_inner) = plan.policy;
        if let (Some(interceptor), Some(plan)) = (&self.interceptor, plan.intercept) {
            interceptor.apply_reload(plan);
        }
    }

    fn allows(&self, host: &str, port: u16) -> bool {
        self.policy().rules.iter().any(|r| r.allows(host, port))
    }

    /// Keeps an allowed name from being pointed back at this machine's own services.
    fn reachable(&self, addr: &SocketAddr) -> bool {
        let policy = self.policy();
        outbound_address_allowed(addr, policy.allow_loopback, policy.deny_private)
    }
}

/// Reusable check for every outbound socket Reiki opens, tunnel or direct: private ranges are
/// optional, but local, link-local, metadata and transition addresses are never destinations
/// unless loopback was explicitly allowed.
pub fn outbound_address_allowed(
    addr: &SocketAddr,
    allow_loopback: bool,
    deny_private: bool,
) -> bool {
    if deny_private && private_ip(addr.ip()) {
        return false;
    }
    if allow_loopback && addr.ip().is_loopback() {
        return true;
    }
    let local = match addr.ip() {
        IpAddr::V4(v4) => local_v4(v4),
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xffc0) == 0xfe80
                || seg == [0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254]
                || embedded_v4s(&seg).into_iter().flatten().any(local_v4)
        }
    };
    !local
}

fn private_v4(v4: std::net::Ipv4Addr) -> bool {
    let [a, b, c, _] = v4.octets();
    v4.is_private()
        || (a == 100 && b & 0xc0 == 64)
        // Benchmarking (198.18.0.0/15) and the IETF protocol block (192.0.0.0/24).
        || (a == 198 && b & 0xfe == 18)
        || (a == 192 && b == 0 && c == 0)
}

/// RFC 1918, shared address space, local addresses and IPv6 unique-local, including IPv4 forms
/// embedded in IPv6.
fn private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => private_v4(v4),
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            (seg[0] & 0xfe00) == 0xfc00
                || embedded_v4s(&seg)
                    .into_iter()
                    .flatten()
                    .any(|v4| private_v4(v4) || local_v4(v4))
        }
    }
}

/// Cloud metadata endpoints outside the link-local range.
fn metadata_v4(v4: std::net::Ipv4Addr) -> bool {
    matches!(v4.octets(), [100, 100, 100, 200] | [168, 63, 129, 16])
}

fn local_v4(v4: std::net::Ipv4Addr) -> bool {
    metadata_v4(v4)
        || v4.is_loopback()
        || v4.is_unspecified()
        || v4.is_link_local()
        || v4.is_multicast()
        || v4.octets()[0] == 0
}

fn v4_from_segments(high: u16, low: u16) -> std::net::Ipv4Addr {
    let [a, b] = high.to_be_bytes();
    let [c, d] = low.to_be_bytes();
    std::net::Ipv4Addr::new(a, b, c, d)
}

/// The IPv4 addresses carried by the compatibility and transition forms this proxy recognises.
/// IPv4-mapped/compatible and NAT64 carry one; 6to4 one; Teredo carries the server and the client
/// (the client is inverted in the last 32 bits).
fn embedded_v4s(seg: &[u16; 8]) -> [Option<std::net::Ipv4Addr>; 2] {
    if (seg[..5] == [0; 5] && (seg[5] == 0 || seg[5] == 0xffff))
        || (seg[0] == 0x64 && seg[1] == 0xff9b && seg[2..6] == [0; 4])
    {
        [Some(v4_from_segments(seg[6], seg[7])), None]
    } else if seg[0] == 0x2002 {
        [Some(v4_from_segments(seg[1], seg[2])), None]
    } else if seg[0] == 0x2001 && seg[1] == 0 {
        [
            Some(v4_from_segments(seg[2], seg[3])),
            Some(v4_from_segments(!seg[6], !seg[7])),
        ]
    } else {
        [None, None]
    }
}

/// Most tunnels open at once; further connections are dropped until one closes.
const MAX_TUNNELS: usize = 512;

/// Stop phases broadcast to every open tunnel. Idle ones close on `Stopping`; active ones get
/// until `Cut` to finish, then their copy future is dropped and the socket closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Running,
    Stopping,
    Cut,
}

/// Elapsed milliseconds from one fixed monotonic start. Activity timestamps and the idle
/// comparison share this clock, so a wall-clock step cannot close an active tunnel or keep an
/// idle one alive.
#[derive(Clone, Copy)]
struct Clock {
    start: Instant,
}

impl Clock {
    fn now() -> Self {
        Self {
            start: Instant::now(),
        }
    }

    #[cfg(test)]
    fn at(start: Instant) -> Self {
        Self { start }
    }

    fn millis(self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn idle_since(self, last: u64) -> bool {
        idle_after(last, self.millis())
    }
}

fn idle_after(last: u64, now: u64) -> bool {
    now.saturating_sub(last) >= IDLE_AFTER.as_millis() as u64
}

/// Activity and directional byte counts for one tunnel. They live outside the copy future, so a
/// shutdown cut still reports the bytes that actually moved before cancellation.
#[derive(Default)]
struct Traffic {
    last: AtomicU64,
    bytes_up: AtomicU64,
    bytes_down: AtomicU64,
    target: std::sync::OnceLock<(String, u16)>,
}

impl Traffic {
    fn new(clock: Clock) -> Self {
        Self {
            last: AtomicU64::new(clock.millis()),
            ..Self::default()
        }
    }

    fn set_target(&self, host: String, port: u16) {
        let _ = self.target.set((host, port));
    }

    fn touch(&self, clock: Clock) {
        self.last.store(clock.millis(), Ordering::Relaxed);
    }

    fn add_up(&self, count: usize) {
        self.bytes_up.fetch_add(count as u64, Ordering::Relaxed);
    }

    fn add_down(&self, count: usize) {
        self.bytes_down.fetch_add(count as u64, Ordering::Relaxed);
    }

    fn totals(&self) -> (u64, u64) {
        (
            self.bytes_up.load(Ordering::Relaxed),
            self.bytes_down.load(Ordering::Relaxed),
        )
    }
}

/// Which side of a tunnel a read or write belongs to. Only the client side counts bytes: the
/// upstream side sees the same traffic and would double it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Counting {
    Client,
    ActivityOnly,
}

/// Updates activity, and byte counts on the client side, as data actually moves through a tunnel.
struct Tracked<S> {
    inner: S,
    traffic: Arc<Traffic>,
    clock: Clock,
    counting: Counting,
}

impl<S> Tracked<S> {
    fn client(inner: S, traffic: Arc<Traffic>, clock: Clock) -> Self {
        Self {
            inner,
            traffic,
            clock,
            counting: Counting::Client,
        }
    }

    fn activity_only(inner: S, traffic: Arc<Traffic>, clock: Clock) -> Self {
        Self {
            inner,
            traffic,
            clock,
            counting: Counting::ActivityOnly,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Tracked<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let polled = Pin::new(&mut this.inner).poll_read(cx, buf);
        let moved = buf.filled().len().saturating_sub(before);
        if moved > 0 {
            this.traffic.touch(this.clock);
            if this.counting == Counting::Client {
                this.traffic.add_up(moved);
            }
        }
        polled
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Tracked<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(written)) = polled
            && written > 0
        {
            this.traffic.touch(this.clock);
            if this.counting == Counting::Client {
                this.traffic.add_down(written);
            }
        }
        polled
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Ends a tunnel's copy when it is idle at the start of a stop, or when the drain is over.
async fn stop_watcher(
    mut phase: watch::Receiver<Phase>,
    traffic: Arc<Traffic>,
    close_idle: bool,
    clock: Clock,
) {
    while phase.changed().await.is_ok() {
        match *phase.borrow() {
            Phase::Running => {}
            Phase::Stopping if close_idle => {
                if clock.idle_since(traffic.last.load(Ordering::Relaxed)) {
                    return;
                }
            }
            Phase::Stopping => {}
            Phase::Cut => return,
        }
    }
}

/// The end of the drain. Watched around the whole handler, including its setup phases, so a
/// socket is never left open by a handler that has not finished its CONNECT head.
async fn cut_watcher(mut phase: watch::Receiver<Phase>) {
    while phase.changed().await.is_ok() && *phase.borrow() != Phase::Cut {}
}

fn log_closed(host: &str, port: u16, started: Instant, traffic: &Traffic) {
    let (up, down) = traffic.totals();
    tracing::info!(
        %host,
        port,
        bytes_up = up,
        bytes_down = down,
        millis = started.elapsed().as_millis() as u64,
        "tunnel closed"
    );
}

/// A cut can land before the CONNECT head names a destination; the byte totals are still known.
fn log_cut(peer: SocketAddr, started: Instant, traffic: &Traffic) {
    let (up, down) = traffic.totals();
    let millis = started.elapsed().as_millis() as u64;
    match traffic.target.get() {
        Some((host, port)) => log_closed(host, *port, started, traffic),
        None => tracing::info!(
            %peer,
            bytes_up = up,
            bytes_down = down,
            millis,
            "tunnel closed before the destination was chosen"
        ),
    }
}

/// Serves CONNECT requests until the listener fails.
pub async fn serve(listener: TcpListener, tunnel: Arc<Tunnel>) {
    let drain = tunnel.drain;
    serve_until(listener, tunnel, crate::lifecycle::stopped(), drain).await;
}

/// Same as [`serve`], with the stop signal and drain time supplied so tests can drive a stop
/// without touching process-global state.
pub async fn serve_until(
    listener: TcpListener,
    tunnel: Arc<Tunnel>,
    stop: impl Future<Output = ()> + Send + 'static,
    drain: Duration,
) {
    let (phase_tx, phase_rx) = watch::channel(Phase::Running);
    let sender = phase_tx.clone();
    let phases = tokio::spawn(async move {
        stop.await;
        sender.send_replace(Phase::Stopping);
        tokio::time::sleep(drain).await;
        sender.send_replace(Phase::Cut);
    });

    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_TUNNELS));
    let peers: Arc<std::sync::Mutex<std::collections::HashMap<IpAddr, usize>>> = Arc::default();
    loop {
        let mut stopping = phase_rx.clone();
        let accepted = tokio::select! {
            _ = stopping.changed() => {
                if *stopping.borrow() != Phase::Running {
                    break;
                }
                continue;
            }
            accepted = listener.accept() => accepted,
        };
        let Ok((stream, peer)) = accepted else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
            tracing::warn!(%peer, "tunnel is at its connection limit, refusing a connection");
            refuse(stream);
            continue;
        };
        let Some(guard) = PeerGuard::enter(&peers, peer.ip()) else {
            tracing::warn!(%peer, "peer holds too many tunnels, refusing a connection");
            refuse(stream);
            continue;
        };
        let tunnel = Arc::clone(&tunnel);
        let phase = phase_rx.clone();
        let clock = Clock::now();
        tokio::spawn(async move {
            let _slot = slot;
            let _guard = guard;
            let close_idle = tunnel.policy().close_idle_on_stop;
            let started = Instant::now();
            let traffic = Arc::new(Traffic::new(clock));
            let outcome = tokio::select! {
                () = cut_watcher(phase.clone()) => {
                    log_cut(peer, started, &traffic);
                    return;
                }
                result = handle(
                    stream,
                    &tunnel,
                    phase,
                    close_idle,
                    Arc::clone(&traffic),
                    clock,
                    started,
                ) => result,
            };
            if let Err(error) = outcome {
                tracing::debug!(%peer, %error, "tunnel connection ended with an error");
            }
        });
    }
    // Idle tunnels have already closed; active ones keep copying until the phase task cuts them
    // at the end of the drain. Waiting on the slots bounds the whole stop to the drain time.
    drop(listener);
    let all = u32::try_from(MAX_TUNNELS).unwrap_or(u32::MAX);
    let _ = tokio::time::timeout(drain, slots.acquire_many(all)).await;
    phase_tx.send_replace(Phase::Cut);
    phases.abort();
}

/// Counts one open tunnel for a peer address and releases it on drop.
struct PeerGuard {
    peers: Arc<std::sync::Mutex<std::collections::HashMap<IpAddr, usize>>>,
    ip: IpAddr,
}

impl PeerGuard {
    fn enter(
        peers: &Arc<std::sync::Mutex<std::collections::HashMap<IpAddr, usize>>>,
        ip: IpAddr,
    ) -> Option<Self> {
        let mut map = peers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = map.entry(ip).or_insert(0);
        if *count >= MAX_TUNNELS_PER_PEER {
            return None;
        }
        *count += 1;
        Some(Self {
            peers: Arc::clone(peers),
            ip,
        })
    }
}

impl Drop for PeerGuard {
    fn drop(&mut self) {
        let mut map = self
            .peers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(count) = map.get_mut(&self.ip) {
            *count -= 1;
            if *count == 0 {
                map.remove(&self.ip);
            }
        }
    }
}

/// Answers a refused connection with a 503 without holding up the accept loop.
fn refuse(mut stream: TcpStream) {
    tokio::spawn(async move {
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            respond(&mut stream, "503 Service Unavailable", "too many tunnels"),
        )
        .await;
    });
}

async fn handle(
    mut client: TcpStream,
    tunnel: &Tunnel,
    phase: watch::Receiver<Phase>,
    close_idle: bool,
    traffic: Arc<Traffic>,
    clock: Clock,
    started: Instant,
) -> io::Result<()> {
    let Some((target, rest, proxy_authorization)) = read_connect(&mut client).await? else {
        return respond(&mut client, "400 Bad Request", "expected a CONNECT request").await;
    };
    let Some((host, port)) = split_target(&target) else {
        return respond(&mut client, "400 Bad Request", "bad CONNECT target").await;
    };
    if !tunnel.allows(&host, port) {
        tracing::warn!(%host, port, "tunnel refused a destination that is not allowed");
        return respond(&mut client, "403 Forbidden", "destination not allowed").await;
    }
    traffic.set_target(host.clone(), port);

    if let Some(interceptor) = tunnel
        .interceptor
        .as_ref()
        .filter(|i| port == 443 && i.handles(&host))
    {
        // The login throttle is keyed by client address. If the socket has no peer, refuse
        // instead of granting an unthrottled credential check.
        let peer = match client.peer_addr() {
            Ok(addr) => addr.ip(),
            Err(error) => {
                tracing::warn!(%host, %error, "cannot read the tunnel peer; refusing");
                return respond(
                    &mut client,
                    "400 Bad Request",
                    "cannot determine client address",
                )
                .await;
            }
        };
        let target = match interceptor.authorize(&host, proxy_authorization.as_deref(), Some(peer))
        {
            InterceptAuth::Authorized(target) => target,
            InterceptAuth::Refused => {
                let message = "a stream token is required";
                let response = format!(
                    "HTTP/1.1 407 Proxy Authentication Required\r\nproxy-authenticate: Basic realm=\"reiki\"\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{message}",
                    message.len()
                );
                client.write_all(response.as_bytes()).await?;
                return client.shutdown().await;
            }
            InterceptAuth::Throttled(wait) => return throttled(&mut client, wait).await,
        };
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        traffic.touch(clock);
        tracing::info!(%host, "tunnel intercepting");
        let stream = Tracked::client(Prefixed::new(rest, client), Arc::clone(&traffic), clock);
        let watcher = stop_watcher(phase, Arc::clone(&traffic), close_idle, clock);
        let served = tokio::time::timeout(MAX_TUNNEL_LIFETIME, async {
            tokio::select! {
                () = interceptor.serve(&host, target, stream) => (),
                () = watcher => (),
            }
        })
        .await;
        if served.is_err() {
            tracing::debug!(%host, port, "tunnel lifetime reached");
        }
        log_closed(&host, port, started, &traffic);
        return Ok(());
    }

    let upstream = tokio::time::timeout(
        tunnel.policy().connect_timeout,
        connect(tunnel, &host, port),
    )
    .await;
    let mut upstream = match upstream {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            tracing::warn!(%host, port, %error, "tunnel could not connect");
            return respond(&mut client, "502 Bad Gateway", "could not connect").await;
        }
        Err(_) => {
            tracing::warn!(%host, port, "tunnel connect timed out");
            return respond(&mut client, "504 Gateway Timeout", "connect timed out").await;
        }
    };

    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    traffic.touch(clock);
    if !rest.is_empty() {
        if let Err(error) = upstream.write_all(&rest).await {
            tracing::debug!(%host, port, %error, "tunnel early payload failed");
            log_closed(&host, port, started, &traffic);
            return Ok(());
        }
        traffic.add_up(rest.len());
    }
    let mut client = Tracked::client(client, Arc::clone(&traffic), clock);
    let mut upstream = Tracked::activity_only(upstream, Arc::clone(&traffic), clock);
    let copied = tokio::time::timeout(MAX_TUNNEL_LIFETIME, async {
        tokio::select! {
            copied = copy_bidirectional(&mut client, &mut upstream) => copied,
            () = stop_watcher(phase, Arc::clone(&traffic), close_idle, clock) => Ok((0, 0)),
        }
    })
    .await
    .unwrap_or_else(|_| Err(io::Error::other("tunnel lifetime reached")));
    if let Err(error) = &copied {
        tracing::debug!(%host, port, %error, "tunnel copy ended with an error; byte counts are still known");
    }
    log_closed(&host, port, started, &traffic);
    Ok(())
}

async fn connect(tunnel: &Tunnel, host: &str, port: u16) -> std::io::Result<TcpStream> {
    let mut last = None;
    for addr in lookup_host((host, port)).await? {
        if !tunnel.reachable(&addr) {
            last = Some(std::io::Error::other(
                "destination resolves to a local address",
            ));
            continue;
        }
        match TcpStream::connect(addr).await {
            Ok(stream) => return Ok(stream),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("no address for host")))
}

async fn respond(client: &mut TcpStream, status: &str, message: &str) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{message}",
        message.len()
    );
    client.write_all(response.as_bytes()).await?;
    client.shutdown().await
}

/// The CONNECT equivalent of the client listener's login backoff response.
async fn throttled(client: &mut TcpStream, wait: Duration) -> std::io::Result<()> {
    let seconds = wait
        .as_secs()
        .saturating_add(u64::from(wait.subsec_nanos() > 0))
        .max(1);
    let message = "too many failed logins";
    let response = format!(
        "HTTP/1.1 429 Too Many Requests\r\nretry-after: {seconds}\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{message}",
        message.len()
    );
    client.write_all(response.as_bytes()).await?;
    client.shutdown().await
}

/// The CONNECT target, the bytes that arrived after the head, and its `Proxy-Authorization`.
type ConnectHead = (String, Vec<u8>, Option<String>);

/// Reads the request head. Returns the CONNECT target and any bytes that arrived after the head.
async fn read_connect(client: &mut TcpStream) -> std::io::Result<Option<ConnectHead>> {
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];
    let deadline = tokio::time::Instant::now() + HEAD_TIMEOUT;
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > MAX_REQUEST_HEAD {
            return Ok(None);
        }
        let n = match tokio::time::timeout_at(deadline, client.read(&mut chunk)).await {
            Ok(result) => result?,
            Err(_) => return Ok(None),
        };
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..end]);
    let mut parts = head.lines().next().unwrap_or_default().split_whitespace();
    match (parts.next(), parts.next(), parts.next()) {
        (Some(method), Some(target), Some(version))
            if method.eq_ignore_ascii_case("CONNECT") && version.starts_with("HTTP/1.") =>
        {
            let proxy_authorization = head.lines().skip(1).find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("proxy-authorization")
                    .then(|| value.trim().to_owned())
            });
            Ok(Some((
                target.to_owned(),
                buf[end..].to_vec(),
                proxy_authorization,
            )))
        }
        _ => Ok(None),
    }
}

/// `host:port` with an optional bracketed IPv6 host, lowercased and canonicalized.
fn split_target(target: &str) -> Option<(String, u16)> {
    split_host_port(target, None)
}

/// Splits `host`, `host:port`, `[ipv6]:port` or a bare IPv6 literal. A bare IPv6 literal with no
/// brackets keeps `default_port`, because an unbracketed trailing `:port` is ambiguous.
pub(crate) fn split_host_port(text: &str, default_port: Option<u16>) -> Option<(String, u16)> {
    use std::net::Ipv6Addr;
    let text = text.to_ascii_lowercase();
    if let Some(rest) = text.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let host = host.parse::<Ipv6Addr>().ok()?.to_string();
        let port = match tail {
            "" => default_port?,
            tail => tail.strip_prefix(':')?.parse().ok()?,
        };
        return Some((host, port));
    }
    if let Some((host, port)) = text.rsplit_once(':')
        && let Ok(port) = port.parse::<u16>()
        && !host.is_empty()
        && !host.contains(':')
    {
        return Some((host.to_owned(), port));
    }
    if let Some(port) = default_port
        && !text.is_empty()
        && !text.contains(':')
    {
        return Some((text, port));
    }
    let host = text.parse::<Ipv6Addr>().ok()?.to_string();
    Some((host, default_port?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tunnel(allow: &[&str]) -> Tunnel {
        tunnel_with(allow, false)
    }

    fn tunnel_with(allow: &[&str], deny_private: bool) -> Tunnel {
        Tunnel {
            policy: RwLock::new(Arc::new(Policy {
                rules: allow.iter().map(|r| Rule::parse(r).unwrap()).collect(),
                allow: allow.iter().map(|r| (*r).to_owned()).collect(),
                connect_timeout: Duration::from_secs(5),
                allow_loopback: false,
                deny_private,
                close_idle_on_stop: true,
            })),
            interceptor: None,
            drain: Duration::from_secs(5),
        }
    }

    #[tokio::test]
    async fn an_idle_tunnel_is_not_closed_at_stop_when_close_idle_is_off() {
        let (tx, rx) = watch::channel(Phase::Running);
        let clock = Clock::now();
        let traffic = Arc::new(Traffic::new(clock));
        let mut watcher = Box::pin(stop_watcher(rx, Arc::clone(&traffic), false, clock));
        tx.send_replace(Phase::Stopping);
        tokio::select! {
            () = &mut watcher => panic!("an idle tunnel was closed before the cut"),
            () = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        tx.send_replace(Phase::Cut);
        tokio::time::timeout(Duration::from_millis(50), watcher)
            .await
            .expect("the watcher ends at the cut");
    }

    #[test]
    fn idle_comparisons_use_monotonic_elapsed_time() {
        let window = IDLE_AFTER.as_millis() as u64;
        assert!(!idle_after(window - 1, window - 1));
        assert!(!idle_after(window - 1, window));
        assert!(idle_after(0, window));
        assert!(idle_after(10, window + 10));
        // A stored timestamp ahead of the current reading cannot be idle; a real clock step
        // backwards must never close an active tunnel.
        assert!(!idle_after(u64::MAX, window));

        let start = Instant::now()
            .checked_sub(Duration::from_millis(window + 500))
            .expect("the test clock can look back");
        let clock = Clock::at(start);
        assert!(
            clock.idle_since(0),
            "the fixed start makes the reading monotonic"
        );
        let recent = clock.millis().saturating_sub(window - 1);
        assert!(!clock.idle_since(recent));
    }

    #[test]
    fn rules_match_exact_names_subdomains_and_ports() {
        let t = tunnel(&["opencode.ai", "*.example.com", "alt.test:8443"]);
        assert!(t.allows("opencode.ai", 443));
        assert!(!t.allows("opencode.ai", 80), "port defaults to 443 only");
        assert!(!t.allows("evil-opencode.ai", 443));
        assert!(t.allows("api.example.com", 443));
        assert!(!t.allows("example.com", 443), "the apex is not a subdomain");
        assert!(!t.allows("badexample.com", 443));
        assert!(t.allows("alt.test", 8443) && !t.allows("alt.test", 443));
        assert!(tunnel(&["*"]).allows("anything.example", 443));
        assert!(!tunnel(&[]).allows("opencode.ai", 443));
    }

    #[test]
    fn bad_rules_are_rejected() {
        for bad in [
            "",
            "*.",
            "a*b.com",
            "host:notaport",
            ":443",
            " host",
            "host ",
            "exa mple.com",
            "example.com.",
        ] {
            assert!(!valid_rule(bad), "{bad}");
        }
        assert!(valid_rule("Opencode.AI") && valid_rule("*.x.io:8443") && valid_rule("*"));
        assert!(valid_rule("[::1]:443") && valid_rule("::1"));
    }

    #[test]
    fn bracketed_and_bare_ipv6_rules_match_the_connect_target() {
        let t = tunnel(&["[::1]:443", "[2001:db8::1]:8443", "2001:db8::2"]);
        assert!(t.allows("::1", 443));
        assert!(t.allows("2001:db8::1", 8443));
        assert!(t.allows("2001:db8::2", 443));
        assert_eq!(split_target("[::1]:443"), Some(("::1".into(), 443)));
        assert_eq!(
            split_target("::1:443"),
            None,
            "an unbracketed IPv6 host has no port"
        );
        assert!(Rule::parse("::1").unwrap().allows("::1", 443));
        assert_eq!(
            split_target("[2001:DB8::1]:8443"),
            Some(("2001:db8::1".into(), 8443))
        );
    }

    #[test]
    fn targets_split_into_host_and_port() {
        assert_eq!(
            split_target("OpenCode.ai:443"),
            Some(("opencode.ai".into(), 443))
        );
        assert_eq!(split_target("[::1]:443"), Some(("::1".into(), 443)));
        assert_eq!(split_target("nohost"), None);
        assert_eq!(split_target("[::1]"), None);
        assert_eq!(split_target(":443"), None);
        assert_eq!(split_target("host:99999"), None);
    }

    #[test]
    fn allowing_loopback_does_not_open_metadata_or_link_local_addresses() {
        let t = Tunnel {
            policy: RwLock::new(Arc::new(Policy {
                rules: vec![Rule::parse("*").unwrap()],
                allow: vec!["*".to_owned()],
                connect_timeout: Duration::from_secs(5),
                allow_loopback: true,
                deny_private: false,
                close_idle_on_stop: true,
            })),
            interceptor: None,
            drain: Duration::from_secs(5),
        };
        assert!(t.reachable(&"127.0.0.1:1".parse().unwrap()));
        assert!(t.reachable(&"[::1]:1".parse().unwrap()));
        for addr in [
            "169.254.169.254:80",
            "168.63.129.16:80",
            "0.0.0.0:1",
            "[fe80::1]:1",
        ] {
            assert!(!t.reachable(&addr.parse().unwrap()), "{addr}");
        }
    }

    #[test]
    fn local_addresses_are_not_reachable() {
        let t = tunnel(&["*"]);
        for addr in [
            "127.0.0.1:1",
            "0.0.0.0:1",
            "169.254.1.1:1",
            "[::1]:1",
            "[fe80::1]:1",
            "[::ffff:127.0.0.1]:1",
            "0.1.2.3:1",
            "[::127.0.0.1]:1",
            "[64:ff9b::7f00:1]:1",
            "[2002:7f00:1::]:443",
            "[2001:0:4136:e378:8000:63bf:80ff:fffe]:443",
            "[2002:a9fe:a9fe::]:443",
        ] {
            assert!(!t.reachable(&addr.parse().unwrap()), "{addr}");
        }
        // The private literal is intentional: it exercises the private-address policy.
        for addr in [
            "93.184.216.34:443",
            "10.0.0.5:443",
            "[2606:4700::1]:443",
            "[64:ff9b::5db8:d822]:443",
            "[2002:5db8:d822::]:443",
        ] {
            assert!(t.reachable(&addr.parse().unwrap()), "{addr}");
        }
    }

    #[test]
    fn cloud_metadata_addresses_outside_link_local_are_unreachable() {
        let t = tunnel(&["*"]);
        for ip in [
            "100.100.100.200",
            "168.63.129.16",
            "169.254.169.254",
            "fd00:ec2::254",
        ] {
            let addr = SocketAddr::new(ip.parse().unwrap(), 443);
            assert!(!t.reachable(&addr), "{ip}");
        }
        let public = SocketAddr::new("93.184.216.34".parse().unwrap(), 443);
        assert!(t.reachable(&public));
    }

    #[test]
    fn private_ip_covers_benchmarking_6to4_and_teredo_forms() {
        // Private literals are intentional: this test defines the private-address policy.
        let private = |text: &str| private_ip(text.parse().unwrap());
        assert!(private("198.18.0.1") && private("198.19.255.1") && private("192.0.0.8"));
        assert!(!private("198.20.0.1") && !private("8.8.8.8"));
        // 6to4 around 10.0.0.1 and around a public address.
        assert!(private("2002:0a00:0001::1"));
        assert!(!private("2002:0808:0808::1"));
        // Teredo with the client 10.0.0.1 (inverted in the last 32 bits) and a public pair.
        assert!(private("2001:0:4136:e378:8000:63bf:f5ff:fffe"));
        assert!(!private("2001:0:4136:e378:8000:63bf:f7f7:f7f7"));
    }

    #[test]
    fn deny_private_refuses_the_local_network_but_not_the_internet() {
        let open = tunnel(&["*"]);
        let closed = tunnel_with(&["*"], true);
        // Private-range literals are intentional: this test defines the refusal policy.
        let private = [
            "10.0.0.5:443",
            "172.16.1.1:443",
            "192.168.50.10:443",
            "100.64.0.1:443",
            "[fd12::1]:443",
            "[::ffff:10.0.0.5]:443",
        ];
        for addr in private {
            assert!(
                open.reachable(&addr.parse().unwrap()),
                "open by default: {addr}"
            );
        }
        for addr in private {
            assert!(!closed.reachable(&addr.parse().unwrap()), "{addr}");
        }
        for addr in [
            "93.184.216.34:443",
            "[2606:4700::1]:443",
            "172.32.0.1:443",
            "100.128.0.1:443",
        ] {
            assert!(closed.reachable(&addr.parse().unwrap()), "{addr}");
        }
    }

    #[test]
    fn the_reusable_validator_is_the_one_the_tunnel_uses() {
        let tunnel = tunnel(&["*"]);
        for addr in ["93.184.216.34:443", "127.0.0.1:443", "169.254.169.254:443"] {
            let addr: SocketAddr = addr.parse().unwrap();
            assert_eq!(
                tunnel.reachable(&addr),
                super::outbound_address_allowed(&addr, false, false)
            );
        }
        assert!(super::outbound_address_allowed(
            &"127.0.0.1:443".parse().unwrap(),
            true,
            false
        ));
    }
}
