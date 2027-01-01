//! tun2socks using lwip netstack: reads raw IP packets from the Android
//! TUN fd, routes TCP through a userspace TCP/IP stack (lwip), and
//! dispatches every accepted flow in-process via
//! `meow_tunnel::tcp::handle_tcp` — same pattern as meow-ios.
//!
//! DNS is handled in-process: reassembled UDP/53 messages from either IP family
//! go to `DnsServer::handle_query` — A/AAAA for fake-IP
//! synthesis, other qtypes forwarded over the same upstreams. No loopback
//! DNS server socket exists.

use crate::engine;
use crate::logging;
use crate::owner;
use futures::{SinkExt, StreamExt};
use meow_common::{AdapterType, ConnType, Metadata, Network, ProxyConn};
use meow_tunnel::tunnel::{MatchedRule, TunnelInner, UsingProxy};
use meow_tunnel::udp::{UdpFlushWatch, UdpSession, DEFAULT_UDP_IDLE};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
#[cfg(test)]
use std::os::raw::c_void;
use std::os::unix::io::RawFd;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncWrite, Interest, ReadBuf};
use tokio::sync::{mpsc, watch, Notify, Semaphore};
use tokio::task::JoinHandle;
use tracing::{info, warn};

type UdpMsg = (Vec<u8>, SocketAddr, SocketAddr);
type AnyIpPktFrame = Vec<u8>;
type FlowTasks = Mutex<Vec<JoinHandle<()>>>;
type NatKey = (SocketAddr, SocketAddr);
/// The NAT session each running reply reader serves, by NAT key. Holding the
/// session (not just the key) lets a replacement session get its own reader
/// while the evicted one's reader is still winding down.
type ReplyReaders = Arc<Mutex<HashMap<NatKey, ReplyReader>>>;

struct ReplyReader {
    session: Arc<UdpSession>,
    target: SocketAddr,
    retire: Arc<Notify>,
    // The reader drops its sender after cleaning up the NAT entry.
    closed: watch::Receiver<()>,
}

static TUN2SOCKS_ACTIVE: AtomicBool = AtomicBool::new(false);
static TUN2SOCKS_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
// Wakes the TUN reader, which sleeps until the fd is readable and so would
// not notice the flag above on an idle VPN.
static TUN2SOCKS_STOP_NOTIFY: Notify = Notify::const_new();
// Handle of the running session's top-level task, so `stop()` can wait for
// it to finish touching the TUN fd before Kotlin closes it.
static TUN2SOCKS_TASK: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
const TUN2SOCKS_STOP_TIMEOUT: Duration = Duration::from_secs(3);

const DNS_BURST_CAP: usize = 256;
static DNS_CAP_LOG_LAST_MS: AtomicU64 = AtomicU64::new(0);

// Process totals for non-DNS UDP dispatch pressure. The socket queue also
// carries DNS replies. No per-flow identifiers or successful-packet accounting.
static BUDGET_DROPS: AtomicU64 = AtomicU64::new(0);
static FLOW_DROPS: AtomicU64 = AtomicU64::new(0);
static REPLY_DROPS: AtomicU64 = AtomicU64::new(0);
static SOCKET_DROPS: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "android")]
pub(crate) fn udp_queue_drops() -> [u64; 4] {
    [&BUDGET_DROPS, &FLOW_DROPS, &REPLY_DROPS, &SOCKET_DROPS]
        .map(|count| count.load(Ordering::Relaxed))
}

// Keep two 64-packet bursts behind a pending write. The shared budget
// covers the in-flight packet too, including tiny or empty datagrams.
const UDP_FLOW_QUEUE_CAP: usize = 128;
const UDP_MIN_CHARGE: usize = 2048;
const UDP_QUEUE_BYTES: usize = 8 * 1024 * 1024;
const UDP_SETUP_CAP: usize = 256;

struct PendingDatagram {
    bytes: Vec<u8>,
    _charge: tokio::sync::OwnedSemaphorePermit,
}

impl PendingDatagram {
    fn admit(bytes: Vec<u8>, budget: &Arc<Semaphore>) -> Option<Self> {
        let cost = u32::try_from(bytes.capacity().max(UDP_MIN_CHARGE)).ok()?;
        let charge = Arc::clone(budget).try_acquire_many_owned(cost).ok()?;
        Some(Self {
            bytes,
            _charge: charge,
        })
    }
}

/// How often a UDP reply reader checks whether its session is still live.
/// A DIRECT session's read never ends on its own, so this bounds how long a
/// reader outlives a swept (or flushed) session.
const UDP_REPLY_CHECK_INTERVAL: Duration = Duration::from_secs(5);

fn warn_capped(slot: &AtomicU64, msg: &str) {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last = slot.load(Ordering::Relaxed);
    if now_ms.saturating_sub(last) >= 1000
        && slot
            .compare_exchange(last, now_ms, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        warn!("{}", msg);
    }
}

#[cfg(test)]
fn start(fd: i32, dns_port: u16) -> Result<(), String> {
    start_with_exit(fd, dns_port, || {})
}

pub fn start_with_exit(
    fd: i32,
    _dns_port: u16,
    on_exit: impl FnOnce() + Send + 'static,
) -> Result<(), String> {
    // Serialize publication with stop: a successful start always has a join
    // handle before a host stop can return and close its fd.
    let mut task = TUN2SOCKS_TASK.lock();
    if TUN2SOCKS_ACTIVE
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("tun2socks already running".into());
    }
    TUN2SOCKS_STOP_REQUESTED.store(false, Ordering::SeqCst);

    logging::bridge_log(&format!("tun2socks starting: fd={}", fd));

    if let Err(error) = set_nonblocking(fd) {
        TUN2SOCKS_ACTIVE.store(false, Ordering::SeqCst);
        return Err(error.to_string());
    }

    let rt = crate::get_runtime();
    let handle = rt.spawn(async move {
        if let Err(e) = run_tun2socks(fd).await {
            logging::bridge_log(&format!("tun2socks error: {}", e));
        }
        // The callback belongs to this start. Never take the task lock
        // here: the stop caller may be joining us.
        if !TUN2SOCKS_STOP_REQUESTED.load(Ordering::SeqCst) {
            on_exit();
        }
        TUN2SOCKS_ACTIVE.store(false, Ordering::SeqCst);
        logging::bridge_log("tun2socks exited");
    });
    *task = Some(handle);

    Ok(())
}

// Establish the reader/writer precondition before publishing a session. Keep
// all existing status flags and report either fcntl failure to the JNI caller.
fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// JNI callers join the reader, writer and lwIP core before Kotlin closes
/// the fd. A runtime caller only requests stop and retains the join handle.
pub fn stop() {
    let mut task = TUN2SOCKS_TASK.lock();
    TUN2SOCKS_STOP_REQUESTED.store(true, Ordering::SeqCst);
    TUN2SOCKS_STOP_NOTIFY.notify_waiters();
    if tokio::runtime::Handle::try_current().is_ok() {
        return;
    }
    let Some(mut handle) = task.take() else {
        return;
    };
    crate::get_runtime().block_on(async {
        if tokio::time::timeout(TUN2SOCKS_STOP_TIMEOUT, &mut handle)
            .await
            .is_err()
        {
            // A timeout is diagnostic, never permission to detach tasks that
            // can still touch the host fd or lwIP's process-global state.
            logging::bridge_log("tun2socks: waiting for shutdown beyond budget");
            let _ = handle.await;
        }
    });
}

// At most 256 whole IP packets (plus one in the writer). Producers park on
// saturation; cancellation drops only whole packets, never replays a prefix.
const TUN_EGRESS_CAP: usize = 256;

static WRITE_DROPS: AtomicU64 = AtomicU64::new(0);
static READ_DROPS: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "android")]
pub(crate) fn tun_io_drops() -> [u64; 2] {
    [&READ_DROPS, &WRITE_DROPS].map(|count| count.load(Ordering::Relaxed))
}

// Linux tun_get_user can reject just one frame or fail skb allocation.
// tun_do_read also consumes the dequeued frame on a conversion error.
// EBUSY can indicate a detached NAPI queue. Treat it and unknown errors
// as terminal, along with descriptor, device and user-copy failures.
fn packet_error(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOMEM | libc::ENOBUFS | libc::EINVAL | libc::EMSGSIZE)
    )
}

#[derive(Default)]
struct IoFailures {
    streak: u8,
    last_log: Option<std::time::Instant>,
}

impl IoFailures {
    fn dropped(&mut self, direction: &str, error: &io::Error, drops: &AtomicU64) {
        let total = drops.fetch_add(1, Ordering::Relaxed) + 1;
        if self
            .last_log
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            self.last_log = Some(std::time::Instant::now());
            warn!("TUN {direction}: dropping packet ({error}), total={total}");
        }
    }

    // A single error is free of delay. Repeated failures on a permanently
    // ready fd (including interrupts) sleep 1, 2, 4, ... 64 ms until progress.
    // The supervisor can abort a sleeping task immediately on stop.
    async fn backoff(&mut self) {
        self.streak = (self.streak + 1).min(8);
        if self.streak >= 2 {
            tokio::time::sleep(Duration::from_millis(1 << (self.streak - 2))).await;
        }
    }
}

async fn write_tun(tun: Arc<AsyncFd<RawFd>>, packets: mpsc::Receiver<Vec<u8>>) -> io::Result<()> {
    write_tun_with(tun, packets, &WRITE_DROPS, |fd, packet| {
        // SAFETY: the registration and the complete packet outlive this call.
        let n = unsafe { libc::write(fd, packet.as_ptr().cast(), packet.len()) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    })
    .await
}

async fn write_tun_with(
    tun: Arc<AsyncFd<RawFd>>,
    mut packets: mpsc::Receiver<Vec<u8>>,
    drops: &AtomicU64,
    mut write: impl FnMut(RawFd, &[u8]) -> io::Result<usize>,
) -> io::Result<()> {
    let mut failures = IoFailures::default();
    while let Some(packet) = packets.recv().await {
        loop {
            let mut ready = tun.writable().await?;
            match ready.try_io(|fd| write(*fd.get_ref(), &packet)) {
                Ok(Ok(n)) if n == packet.len() => {
                    failures.streak = 0;
                    break;
                }
                Ok(Ok(_)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "partial TUN packet write",
                    ))
                }
                Ok(Err(e)) if packet_error(&e) => {
                    failures.dropped("write", &e, drops);
                    failures.backoff().await;
                    break;
                }
                Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => failures.backoff().await,
                Ok(Err(e)) => return Err(e),
                // try_io cleared writability. Await the next edge with the whole packet.
                Err(_) => failures.backoff().await,
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Main tun2socks loop
// ---------------------------------------------------------------------------

async fn run_tun2socks(fd: RawFd) -> io::Result<()> {
    logging::bridge_log("tun2socks: building lwip netstack");

    // One registration owns both readiness directions and is dropped only
    // after both fd users have joined.
    // SAFETY: start validates this descriptor before publishing the task.
    // Kotlin retains the same TUN fd until the JNI stop call joins this loop
    // and both fd users; raw fd registration does not take ownership or close it.
    let tun = Arc::new(unsafe {
        AsyncFd::register_with_interest(fd, Interest::READABLE | Interest::WRITABLE)?
    });
    let (mut stack, mut tcp_listener, udp_socket) =
        lwip::NetStack::with_mtu(1500).map_err(|e| io::Error::other(e.to_string()))?;
    let mut core_done = stack.core_done();

    let (udp_write, mut udp_read) = udp_socket.split();

    let (udp_reply_tx, mut udp_reply_rx) = mpsc::channel::<UdpMsg>(256);
    let udp = Arc::new(UdpDispatch {
        queues: Mutex::new(HashMap::new()),
        budget: Arc::new(Semaphore::new(UDP_QUEUE_BYTES)),
        setups: Semaphore::new(UDP_SETUP_CAP),
        reply_tx: udp_reply_tx,
        reply_readers: Arc::new(Mutex::new(HashMap::new())),
        reply_tasks: FlowTasks::default(),
    });

    let (stack_ingress_tx, mut stack_ingress_rx) = mpsc::channel::<AnyIpPktFrame>(256);
    let (egress_tx, egress_rx) = mpsc::channel::<Vec<u8>>(TUN_EGRESS_CAP);
    let dns_sem = Arc::new(Semaphore::new(DNS_BURST_CAP));
    // Query work is bounded independently of the number of live TCP streams.
    let tcp_dns_budget = Arc::new(Semaphore::new(64));
    let flow_tasks = Arc::new(FlowTasks::default());

    let egress_tx_lwip = egress_tx;
    let udp_lwip = Arc::clone(&udp);
    let flow_tasks_lwip = flow_tasks.clone();
    // The shared lwIP core owns all C state; these handles are bounded channels.
    let mut lwip_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                pkt = stack_ingress_rx.recv() => {
                    match pkt {
                        Some(frame) => {
                            if let Err(e) = stack.send(frame).await {
                                logging::bridge_log(&format!("stack send error: {}", e));
                                break;
                            }
                        }
                        None => break,
                    }
                }
                pkt = stack.next() => {
                    match pkt {
                        Some(Ok(frame)) => { if egress_tx_lwip.send(frame).await.is_err() { break; } }
                        Some(Err(e)) => {
                            logging::bridge_log(&format!("stack recv error: {}", e));
                            break;
                        }
                        None => break,
                    }
                }
                accepted = tcp_listener.next() => {
                    match accepted {
                        Some((stream, local_addr, remote_addr)) => {
                            let dns_budget = Arc::clone(&tcp_dns_budget);
                            let handle = tokio::spawn(async move {
                                dispatch_tcp(stream, local_addr, remote_addr, dns_budget).await;
                            });
                            track_flow_task(&flow_tasks_lwip, handle);
                        }
                        None => break,
                    }
                }
                udp_pkt = udp_read.next() => {
                    match udp_pkt {
                        Some((payload, src, dst)) => {
                            if dst.port() != 53 {
                                udp_lwip.enqueue((src, dst), payload, &flow_tasks_lwip);
                                continue;
                            }
                            let handle = {
                                let permit = match Arc::clone(&dns_sem).try_acquire_owned() {
                                    Ok(permit) => permit,
                                    Err(_) => {
                                        warn_capped(&DNS_CAP_LOG_LAST_MS, "tun2socks: DNS burst cap reached, dropping query");
                                        continue;
                                    }
                                };
                                let reply_tx = udp_lwip.reply_tx.clone();
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    let Some(tunnel) = engine::tunnel() else { return; };
                                    let resolver = tunnel.resolver();
                                    if let Ok(Ok(reply)) = tokio::time::timeout(
                                        Duration::from_secs(5),
                                        meow_dns::DnsServer::handle_query(&payload, &resolver),
                                    ).await {
                                        let _ = reply_tx.try_send((reply, dst, src));
                                    }
                                })
                            };
                            track_flow_task(&flow_tasks_lwip, handle);
                        }
                        None => break,
                    }
                }
                msg = udp_reply_rx.recv() => {
                    match msg {
                        Some(msg) => {
                            if let Err(e) = udp_write.send_to(&msg.0, &msg.1, &msg.2) {
                                logging::bridge_log(&format!("tun2socks: UDP reply send error: {}", e));
                                if e.kind() != io::ErrorKind::WouldBlock { break; }
                                SOCKET_DROPS.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        None => break,
                    }
                }
            }
        }
    });

    let mut tun_writer_handle = tokio::spawn(write_tun(Arc::clone(&tun), egress_rx));

    // TUN reader: forwards raw IP packets for common reassembly. It sleeps in
    // epoll until the fd is readable: an idle VPN must not keep waking the
    // CPU, as polling the fd every 200 µs did (~750 wakeups a second).
    let mut tun_reader_handle = tokio::spawn(async move {
        // Taken before the flag is read: notify_waiters() reaches a Notified
        // from the moment it exists, so a stop() in between is not lost.
        let stopped = TUN2SOCKS_STOP_NOTIFY.notified();
        tokio::pin!(stopped);
        if TUN2SOCKS_STOP_REQUESTED.load(Ordering::SeqCst) {
            return;
        }
        let mut failures = IoFailures::default();
        let mut read_buf = vec![0u8; 65535];

        loop {
            let mut ready = tokio::select! {
                _ = &mut stopped => break,
                ready = tun.readable() => match ready {
                    Ok(ready) => ready,
                    Err(e) => {
                        logging::bridge_log(&format!("tun2socks: TUN poll error: {}", e));
                        break;
                    }
                },
            };

            loop {
                let n = unsafe { libc::read(fd, read_buf.as_mut_ptr().cast(), read_buf.len()) };
                if n <= 0 {
                    let error = (n < 0).then(io::Error::last_os_error);
                    if !finish_tun_read(&mut ready, error, &mut failures, &READ_DROPS).await {
                        return;
                    }
                    break;
                }
                failures.streak = 0;
                let n = n as usize;
                let ip_data = &read_buf[..n];

                let frame: AnyIpPktFrame = ip_data.to_vec();
                if !send_ingress(&stack_ingress_tx, frame, &mut stopped).await {
                    return;
                }
            }
        }
    });

    // Failure or stop in either direction retires the whole TUN generation.
    // Aborting the stack pump releases stack ingress even if egress is saturated.
    // Stop must also wake the supervisor: the reader can be parked on a full
    // ingress queue while the stack pump is parked on bounded egress. Keeping stop
    // only in the reader's fd-readiness branch would deadlock this cycle.
    let stopped = TUN2SOCKS_STOP_NOTIFY.notified();
    tokio::pin!(stopped);
    tokio::select! {
        _ = async {
            if !TUN2SOCKS_STOP_REQUESTED.load(Ordering::SeqCst) {
                stopped.await;
            }
        } => {},
        _ = &mut tun_reader_handle => {},
        _ = &mut lwip_handle => {},
        result = &mut tun_writer_handle => {
            if let Ok(Err(error)) = result {
                logging::bridge_log(&format!("tun2socks: writer stopped: {error}"));
            }
        },
    }
    for handle in [&mut tun_reader_handle, &mut lwip_handle] {
        if !handle.is_finished() {
            handle.abort();
            let _ = handle.await;
        }
    }
    if !tun_writer_handle.is_finished() {
        tun_writer_handle.abort();
        let _ = tun_writer_handle.await;
    }
    abort_flow_tasks(&flow_tasks).await;
    // Dropping the stack pump closes its reply receiver. Dispatch has joined,
    // so no new readers can be started while the existing ones exit.
    let reply_tasks = std::mem::take(&mut *udp.reply_tasks.lock());
    for reader in reply_tasks {
        let _ = reader.await;
    }
    core_done
        .wait_for(|done| *done)
        .await
        .map_err(|_| io::Error::other("lwIP core exited without teardown confirmation"))?;

    logging::bridge_log("tun2socks: exiting");
    Ok(())
}

// Retain the edge when another queued packet may already be readable.
// Only EAGAIN proves the ring is drained.
async fn finish_tun_read(
    ready: &mut tokio::io::unix::AsyncFdReadyGuard<'_, RawFd>,
    error: Option<io::Error>,
    failures: &mut IoFailures,
    drops: &AtomicU64,
) -> bool {
    match error {
        Some(e) if e.kind() == io::ErrorKind::Interrupted => ready.retain_ready(),
        Some(e) if e.kind() == io::ErrorKind::WouldBlock => ready.clear_ready(),
        Some(e) if packet_error(&e) => {
            failures.dropped("read", &e, drops);
            ready.retain_ready();
        }
        Some(e) => {
            logging::bridge_log(&format!("tun2socks: reader stopped: {e}"));
            return false;
        }
        None => return false,
    }
    failures.backoff().await;
    true
}

async fn send_ingress(
    tx: &mpsc::Sender<AnyIpPktFrame>,
    frame: AnyIpPktFrame,
    stopped: &mut (impl std::future::Future<Output = ()> + Unpin),
) -> bool {
    // A full ingress queue must not hide stop from the TUN reader. Cancelling
    // send drops this whole packet; it never leaves a partial frame queued.
    tokio::select! {
        biased;
        () = stopped => false,
        result = tx.send(frame) => result.is_ok(),
    }
}

fn track_flow_task(flow_tasks: &FlowTasks, handle: JoinHandle<()>) {
    let mut tasks = flow_tasks.lock();
    tasks.retain(|task| !task.is_finished());
    tasks.push(handle);
}

async fn abort_flow_tasks(flow_tasks: &FlowTasks) {
    let tasks = {
        let mut tasks = flow_tasks.lock();
        tasks.drain(..).collect::<Vec<_>>()
    };
    for task in tasks {
        task.abort();
        let _ = task.await;
    }
}

// ---------------------------------------------------------------------------
// TCP dispatch
// ---------------------------------------------------------------------------

async fn dispatch_tcp(
    stream: lwip::TcpStream,
    src_addr: SocketAddr,
    dst_addr: SocketAddr,
    dns_budget: Arc<Semaphore>,
) {
    let tunnel = match engine::tunnel() {
        Some(t) => t,
        None => {
            warn!(
                "tun2socks: TCP {} -> {} dropped: engine not running",
                src_addr, dst_addr
            );
            return;
        }
    };

    dispatch_tcp_with_tunnel(tunnel, stream, src_addr, dst_addr, dns_budget).await;
}

async fn dispatch_tcp_with_tunnel(
    tunnel: meow_tunnel::Tunnel,
    stream: lwip::TcpStream,
    src_addr: SocketAddr,
    dst_addr: SocketAddr,
    dns_budget: Arc<Semaphore>,
) {
    if dst_addr.port() == 53 {
        let _ = meow_dns::server::serve_tcp_stream(
            NetstackConn(stream),
            tunnel.resolver_slot(),
            dns_budget,
        )
        .await;
        return;
    }
    tracing::debug!("tun2socks: dispatch {} -> {}", src_addr, dst_addr);

    let inner = tunnel.inner().clone();
    let Some(observation) = tcp_observation(&inner) else {
        return;
    };
    let mut metadata = flow_metadata(&inner, Network::Tcp, src_addr, dst_addr);
    apply_owner(
        &mut metadata,
        owner::lookup(owner::IPPROTO_TCP, src_addr, dst_addr).await,
    );

    let proxy_conn: Box<dyn ProxyConn> = Box::new(NetstackConn(stream));
    relay_tcp(&inner, proxy_conn, metadata, observation).await;
    tracing::debug!("tun2socks: flow done {} -> {}", src_addr, dst_addr);
}

// Snapshot before reverse lookup. A portal address can also belong to an
// ordinary origin, and owner lookup can span the end of Global mode.
fn tcp_observation(inner: &TunnelInner) -> Option<watch::Receiver<u64>> {
    let engine = crate::ENGINE.lock();
    let state = engine.as_ref()?;
    std::ptr::eq(inner, state.tunnel.inner().as_ref()).then(|| state.observation.subscribe())
}

async fn relay_tcp(
    inner: &TunnelInner,
    conn: Box<dyn ProxyConn>,
    md: Metadata,
    mut observation: watch::Receiver<u64>,
) {
    let forced = md.special_proxy() == "DIRECT";
    tokio::select! {
        biased;
        _ = observation.changed(), if forced => {},
        _ = meow_tunnel::tcp::handle_tcp(inner, conn, md) => {},
    }
}

fn flow_metadata(
    inner: &TunnelInner,
    network: Network,
    src_addr: SocketAddr,
    dst_addr: SocketAddr,
) -> Metadata {
    let mut metadata = Metadata {
        network,
        conn_type: ConnType::Inner,
        src_ip: Some(src_addr.ip()),
        src_port: src_addr.port(),
        dst_ip: Some(dst_addr.ip()),
        dst_port: dst_addr.port(),
        ..Default::default()
    };
    if let Some(policy) = engine::active_captive_portal() {
        apply_captive_portal_bypass(
            &mut metadata,
            dst_addr.ip(),
            &inner.resolver(),
            *inner.mode.read(),
            &policy,
        );
    }
    metadata
}

/// Ensures captive-portal flows resolve back to their hostname when `fake-ip-filter`
/// returned a real IP (including on newer meow-rs versions that scope snooping to
/// `ConnType::Tun`) and force `DIRECT` even under `Global` mode — for both
/// domain rules and raw gateway IP/CIDR literals like `1.2.3.4/32` — so pre-auth
/// Wi-Fi portals do not deadlock behind an unreachable proxy.
fn apply_captive_portal_bypass(
    metadata: &mut Metadata,
    dst_ip: std::net::IpAddr,
    resolver: &meow_dns::Resolver,
    mode: meow_common::TunnelMode,
    policy: &engine::CaptivePortalPolicy,
) {
    if !policy.is_enabled() {
        return;
    }
    let in_fake_ip = resolver.in_fake_ip_range(dst_ip);
    let mut matched = !in_fake_ip && policy.matches_ip(dst_ip);
    if let Some(host) = resolver.reverse_lookup(dst_ip) {
        if policy.matches_host(&host) {
            matched = true;
            if !in_fake_ip && metadata.host.is_empty() {
                metadata.host = host;
                metadata.dns_mode = meow_common::DnsMode::Mapping;
            }
        }
    }
    if matched && mode == meow_common::TunnelMode::Global {
        metadata.set_special_route(Some("DIRECT"), None);
    }
}

/// Tag a flow with the app that opened it (see [`owner`]): the uid feeds
/// UID rules, the package name PROCESS-NAME rules and the connections list.
fn apply_owner(metadata: &mut Metadata, owner: Option<owner::Owner>) {
    let Some(owner) = owner else {
        return;
    };
    metadata.uid = Some(owner.uid);
    if let Some(package) = owner.package {
        metadata.process = (&*package).into();
    }
}

struct NetstackConn(lwip::TcpStream);

impl AsyncRead for NetstackConn {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for NetstackConn {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl ProxyConn for NetstackConn {}

// ---------------------------------------------------------------------------
// UDP dispatch
// ---------------------------------------------------------------------------

struct UdpDispatch {
    // Keyed by the addresses from lwIP, before fake-IP rewriting or DNS.
    queues: Mutex<HashMap<NatKey, UdpQueue>>,
    budget: Arc<Semaphore>,
    setups: Semaphore,
    reply_tx: mpsc::Sender<UdpMsg>,
    reply_readers: ReplyReaders,
    reply_tasks: FlowTasks,
}

struct UdpQueue {
    tx: mpsc::Sender<PendingDatagram>,
    flush: UdpFlushWatch,
}

impl UdpDispatch {
    fn enqueue(self: &Arc<Self>, key: NatKey, payload: Vec<u8>, flow_tasks: &FlowTasks) {
        let Some(payload) = PendingDatagram::admit(payload, &self.budget) else {
            BUDGET_DROPS.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let mut queues = self.queues.lock();
        let payload =
            if let Some(queue) = queues.get(&key).filter(|queue| !queue.flush.is_flushed()) {
                match queue.tx.try_send(payload) {
                    Err(mpsc::error::TrySendError::Closed(payload)) => payload,
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        FLOW_DROPS.fetch_add(1, Ordering::Relaxed);
                        return;
                    }
                    Ok(()) => return,
                }
            } else {
                payload
            };
        let Some(tunnel) = engine::tunnel() else {
            return;
        };
        let inner = tunnel.inner();
        let flush = inner.udp_flush_watch();
        let queue_flush = inner.udp_flush_watch();
        // Both watches belong to the same admission. A concurrent flush
        // discards this packet before it can enter a replacement flow.
        if flush.is_flushed() {
            return;
        }
        let (tx, rx) = mpsc::channel(UDP_FLOW_QUEUE_CAP);
        queues.insert(
            key,
            UdpQueue {
                tx: tx.clone(),
                flush: queue_flush,
            },
        );
        let udp = Arc::clone(self);
        let inner = Arc::clone(inner);
        track_flow_task(
            flow_tasks,
            tokio::spawn(udp.run(key, payload, rx, tx, inner, flush)),
        );
    }

    async fn run(
        self: Arc<Self>,
        key: NatKey,
        mut payload: PendingDatagram,
        mut rx: mpsc::Receiver<PendingDatagram>,
        tx: mpsc::Sender<PendingDatagram>,
        inner: Arc<TunnelInner>,
        mut flush: UdpFlushWatch,
    ) {
        loop {
            let closed = tokio::select! {
                biased;
                () = flush.flushed() => break,
                result = dispatch_udp(payload, key, &self, &inner) => result,
            };
            if let Some(mut closed) = closed {
                tokio::select! {
                    biased;
                    () = flush.flushed() => break,
                    next = rx.recv() => {
                        let Some(next) = next else { return };
                        payload = next;
                        continue;
                    }
                    _ = closed.changed() => {}
                }
            }
            // The association ended or setup failed. Under the same lock as
            // enqueue, either take the next queued packet (which can redial)
            // or retire the empty queue so the next arrival starts a worker.
            let mut queues = self.queues.lock();
            if !queues
                .get(&key)
                .is_some_and(|queue| tx.same_channel(&queue.tx))
            {
                return;
            }
            match rx.try_recv() {
                Ok(next) => payload = next,
                Err(_) => {
                    queues.remove(&key);
                    return;
                }
            }
        }
        let mut queues = self.queues.lock();
        if queues
            .get(&key)
            .is_some_and(|queue| tx.same_channel(&queue.tx))
        {
            queues.remove(&key);
        }
    }
}

async fn dispatch_udp(
    packet: PendingDatagram,
    key @ (src, dst): NatKey,
    udp: &UdpDispatch,
    inner: &Arc<TunnelInner>,
) -> Option<watch::Receiver<()>> {
    let payload = packet.bytes;
    let session = inner
        .nat_table
        .get(&key)
        .map(|entry| Arc::clone(entry.value()));
    let reader = session.as_ref().and_then(|session| {
        udp.reply_readers
            .lock()
            .get(&key)
            .filter(|reader| Arc::ptr_eq(&reader.session, session))
            .map(|reader| {
                (
                    reader.target,
                    reader.closed.clone(),
                    Arc::clone(&reader.retire),
                )
            })
    });
    if let Some((target, closed, retire)) = reader {
        let session = session.expect("reader matched the session");
        let written = tokio::time::timeout(
            DEFAULT_UDP_IDLE,
            session.conn.write_packet(&payload, &target),
        )
        .await;
        if !matches!(written, Ok(Ok(n)) if n == payload.len()) {
            // A failed or partial write retires the association; this datagram
            // is never sent again, even if the peer saw some bytes.
            inner
                .nat_table
                .remove_if(&key, |_, entry| Arc::ptr_eq(entry, &session));
            let _ = session.conn.close();
            retire.notify_one();
            return None;
        }
        session.touch();
        return Some(closed);
    }

    let flush = inner.udp_flush_watch();
    let _setup = udp.setups.acquire().await.ok()?;
    let opened = tokio::time::timeout(DEFAULT_UDP_IDLE, async {
        let mut metadata = flow_metadata(inner, Network::Udp, src, dst);
        if matches!(
            inner.pre_handle_metadata(&mut metadata),
            meow_tunnel::PreHandleVerdict::Drop
        ) {
            return None;
        }
        apply_owner(
            &mut metadata,
            owner::lookup(owner::IPPROTO_UDP, src, dst).await,
        );

        // As before handle_udp, check again after waiting for setup and
        // owner lookup. A retired packet must not start a new route.
        if flush.is_flushed() {
            return None;
        }

        // The app tuple is the NAT key even when FakeIP becomes a hostname.
        // Keep name-capable outbounds on that hostname without a local query.
        let hosts_override = if metadata.domain_udp_target().is_some() {
            match inner
                .resolver()
                .resolve_hosts_override(&metadata.host)
                .await
            {
                meow_dns::HostsOverride::None => false,
                meow_dns::HostsOverride::Resolved(ip) => {
                    metadata.dst_ip = Some(ip);
                    true
                }
                meow_dns::HostsOverride::NoEnabledAddress => {
                    warn!(
                        "UDP hosts override for {} resolved no enabled address",
                        metadata.host
                    );
                    return None;
                }
            }
        } else {
            false
        };
        let Some(resolved) = inner.resolve_proxy_lazy(&mut metadata).await else {
            warn!("no matching rule for UDP {}", metadata.remote_address());
            return None;
        };
        info!(
            "UDP {} --> {} match {} using {}",
            src,
            metadata.remote_address(),
            MatchedRule::new(
                &resolved.rule_name,
                &resolved.rule_payload,
                resolved.adapter.name()
            ),
            UsingProxy::new(resolved.adapter.as_ref(), &metadata)
        );
        let proxy = resolved.adapter.as_ref();
        if flush.is_flushed() {
            return None;
        }
        let dial = if hosts_override {
            let mut lease = meow_proxy::group::UdpSelectionLease::default();
            lease
                .dial(async {
                    meow_proxy::group::prime_udp_selection_shape(proxy, &metadata).await;
                    inner
                        .dial_udp_hosts_override(&resolved, &mut metadata)
                        .await
                })
                .await
        } else {
            inner
                .dial_udp_with_literal_retry_routed(
                    proxy,
                    &mut metadata,
                    &resolved.rule_name,
                    &resolved.rule_payload,
                )
                .await
        };
        let conn = match dial {
            Ok(conn) => conn,
            Err(error) => {
                warn!(
                    "UDP dial error for {} -> {}: {}",
                    src,
                    metadata.remote_address(),
                    error
                );
                return None;
            }
        };
        let claimed = (resolved.adapter.adapter_type() == AdapterType::Dns).then_some(dst);
        let target = metadata.dns_udp_dst(claimed);
        let session = Arc::new(UdpSession::new(conn, Arc::from(resolved.adapter.name())));
        drop(resolved);
        if !flush.is_flushed() {
            match session.conn.write_packet(&payload, &target).await {
                Ok(n) if n == payload.len() => return Some((session, target)),
                Err(error) => warn!(
                    "UDP initial write error for {} -> {}: {}",
                    src,
                    metadata.remote_address(),
                    error
                ),
                Ok(_) => {}
            }
        }

        let _ = session.conn.close();
        None
    })
    .await;
    let (session, target) = opened.ok().flatten()?;
    let mut readers = udp.reply_readers.lock();
    inner.nat_table.insert(key, Arc::clone(&session));
    if flush.is_flushed() {
        inner
            .nat_table
            .remove_if(&key, |_, entry| Arc::ptr_eq(entry, &session));
        let _ = session.conn.close();
        return None;
    }
    let retire = Arc::new(Notify::new());
    let (alive, closed) = watch::channel(());
    readers.insert(
        key,
        ReplyReader {
            session: Arc::clone(&session),
            target,
            retire: Arc::clone(&retire),
            closed: closed.clone(),
        },
    );
    track_flow_task(
        &udp.reply_tasks,
        spawn_udp_reply_reader(key, session, udp, Arc::clone(inner), alive, flush, retire),
    );
    Some(closed)
}

fn spawn_udp_reply_reader(
    key @ (app_src, app_dst): NatKey,
    session: Arc<UdpSession>,
    udp: &UdpDispatch,
    tunnel_inner: Arc<TunnelInner>,
    alive: watch::Sender<()>,
    mut flush: UdpFlushWatch,
    retire: Arc<Notify>,
) -> JoinHandle<()> {
    let reply_tx = udp.reply_tx.clone();
    let reply_readers = udp.reply_readers.clone();
    tokio::spawn(async move {
        let relay = relay_udp_replies(&session, app_src, app_dst, &reply_tx);
        tokio::pin!(relay);
        // The read is polled in place rather than raced against a timeout:
        // cancelling a read mid-datagram would desync a stream-framed
        // (Trojan, VLESS, …) packet conn.
        let mut check = tokio::time::interval(UDP_REPLY_CHECK_INTERVAL);
        check.tick().await;
        loop {
            tokio::select! {
                biased;
                () = flush.flushed() => break,
                () = reply_tx.closed() => break,
                () = retire.notified() => break,
                () = &mut relay => break,
                _ = check.tick() => {
                    // Stop once the session left the NAT table (swept, failed
                    // a write, flushed) or went idle both ways.
                    let live = tunnel_inner
                        .nat_table
                        .get(&key)
                        .is_some_and(|s| Arc::ptr_eq(s.value(), &session));
                    if !live || session.idle_for() >= DEFAULT_UDP_IDLE {
                        break;
                    }
                }
            }
        }
        // Compare-and-remove: a newer session under the same key keeps its
        // NAT entry and its own reader.
        if tunnel_inner
            .nat_table
            .remove_if(&key, |_, s| Arc::ptr_eq(s, &session))
            .is_some()
        {
            let _ = session.conn.close();
        }
        let mut readers = reply_readers.lock();
        if readers
            .get(&key)
            .is_some_and(|reader| Arc::ptr_eq(&reader.session, &session))
        {
            readers.remove(&key);
        }
        drop(alive);
    })
}

// Keep a single in-place read for stream-framed adapters. A full-size buffer
// avoids both silent truncation and buffer-too-small errors on legal replies.
async fn relay_udp_replies(
    session: &UdpSession,
    app_src: SocketAddr,
    app_dst: SocketAddr,
    reply_tx: &mpsc::Sender<UdpMsg>,
) {
    let mut buf = vec![0u8; 65535];
    while let Ok((n, _from)) = session.conn.read_packet(&mut buf).await {
        // Replies are activity too: refresh the NAT sweeper's idle clock.
        session.touch();
        // Reserve before copying; a full queue drops only this reply.
        match reply_tx.try_reserve() {
            Ok(permit) => permit.send((buf[..n].to_vec(), app_dst, app_src)),
            Err(mpsc::error::TrySendError::Full(())) => {
                REPLY_DROPS.fetch_add(1, Ordering::Relaxed);
            }
            Err(mpsc::error::TrySendError::Closed(())) => break,
        }
        // A stream adapter can have many complete replies already buffered.
        tokio::task::consume_budget().await;
    }
}

// ---------------------------------------------------------------------------
// UDP / IP packet helpers
// ---------------------------------------------------------------------------

#[cfg(test)]
struct ParsedUdp<'a> {
    dst_port: u16,
    payload: &'a [u8],
}

#[cfg(test)]
fn parse_udp_packet(ip_data: &[u8]) -> Option<ParsedUdp<'_>> {
    if ip_data.len() < 28 {
        return None;
    }
    if (ip_data[0] >> 4) != 4 {
        return None;
    }
    if ip_data[9] != 17 {
        return None;
    }
    let ihl = (ip_data[0] & 0x0F) as usize * 4;
    if ip_data.len() < ihl + 8 {
        return None;
    }
    let dst_port = u16::from_be_bytes([ip_data[ihl + 2], ip_data[ihl + 3]]);
    let udp_len = u16::from_be_bytes([ip_data[ihl + 4], ip_data[ihl + 5]]) as usize;
    let start = ihl + 8;
    let end = (ihl + udp_len).min(ip_data.len());
    if start > end {
        return None;
    }
    Some(ParsedUdp {
        dst_port,
        payload: &ip_data[start..end],
    })
}

#[cfg(test)]
fn ipv4_header_checksum(h: &[u8]) -> u16 {
    let mut s: u32 = 0;
    for i in (0..h.len()).step_by(2) {
        s += if i + 1 < h.len() {
            ((h[i] as u32) << 8) | h[i + 1] as u32
        } else {
            (h[i] as u32) << 8
        };
    }
    while s >> 16 != 0 {
        s = (s & 0xFFFF) + (s >> 16);
    }
    !s as u16
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn full_ingress_queue_does_not_delay_stop() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(vec![1]).await.unwrap();
        let notify = Notify::new();
        let stopped = notify.notified();
        tokio::pin!(stopped);
        let pending = send_ingress(&tx, vec![2], &mut stopped);
        tokio::pin!(pending);
        tokio::select! {
            biased;
            _ = &mut pending => panic!("full queue must wait"),
            _ = tokio::task::yield_now() => {}
        }
        notify.notify_waiters();
        let sent = tokio::time::timeout(Duration::from_millis(100), &mut pending)
            .await
            .expect("stop must cancel a full-queue wait");
        assert!(!sent);
        assert_eq!(rx.recv().await, Some(vec![1]));
        assert!(rx.try_recv().is_err(), "cancelled frame must not be queued");
    }

    #[tokio::test]
    async fn stop_wins_over_a_ready_ingress_queue() {
        let (tx, mut rx) = mpsc::channel(1);
        let notify = Notify::new();
        let stopped = notify.notified();
        tokio::pin!(stopped);
        notify.notify_waiters();
        assert!(!send_ingress(&tx, vec![1], &mut stopped).await);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn ingress_send_preserves_packets_and_reports_closed_queue() {
        let (tx, mut rx) = mpsc::channel(1);
        let notify = Notify::new();
        let stopped = notify.notified();
        tokio::pin!(stopped);
        assert!(send_ingress(&tx, vec![1, 2, 3], &mut stopped).await);
        assert_eq!(rx.recv().await, Some(vec![1, 2, 3]));
        drop(rx);
        assert!(!send_ingress(&tx, vec![4], &mut stopped).await);
    }

    #[test]
    fn nonblocking_setup_preserves_existing_flags() {
        use std::os::fd::AsRawFd;
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let fd = socket.as_raw_fd();
        let before = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert!(before >= 0);
        set_nonblocking(fd).unwrap();
        let after = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert_eq!(after, before | libc::O_NONBLOCK);
        set_nonblocking(fd).unwrap();
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFL) }, after);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn setfl_failure_does_not_publish_or_leave_active_session() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        let _serial = SERIAL.lock();
        let path = std::ffi::CString::new("/dev/null").unwrap();
        let raw = unsafe { libc::open(path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        assert!(raw >= 0);
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        assert!(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) } >= 0);
        let result = start(fd.as_raw_fd(), 1053);
        let published = TUN2SOCKS_TASK.lock().is_some();
        if result.is_ok() {
            stop();
        }
        assert!(result.is_err(), "F_SETFL failure must reach the caller");
        assert!(!published);
        assert!(!TUN2SOCKS_ACTIVE.load(Ordering::SeqCst));
    }

    #[test]
    fn invalid_tun_fd_is_reported_before_session_publication() {
        let _serial = SERIAL.lock();
        let result = start(-1, 1053);
        let published = TUN2SOCKS_TASK.lock().is_some();
        // Clean up the old implementation before asserting its failure.
        if result.is_ok() {
            stop();
        }
        assert!(
            result.is_err(),
            "invalid fd must not report startup success"
        );
        assert!(!published, "failed setup must not publish a session");
        assert!(!TUN2SOCKS_ACTIVE.load(Ordering::SeqCst));
    }

    use super::*;
    use crate::test_support::{dns_query, from_the_profile_nameserver, txt_nameserver, SERIAL};
    use std::collections::HashSet;
    use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::net::UnixDatagram;
    use std::time::Instant;

    struct ReplyConn {
        packets: Mutex<std::collections::VecDeque<Vec<u8>>>,
        reject_small_buffer: bool,
    }

    #[async_trait::async_trait]
    impl meow_common::ProxyPacketConn for ReplyConn {
        async fn read_packet(&self, buf: &mut [u8]) -> meow_common::Result<(usize, SocketAddr)> {
            let packet = self.packets.lock().pop_front();
            let Some(packet) = packet else {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe).into());
            };
            if self.reject_small_buffer && packet.len() > buf.len() {
                return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
            }
            let n = packet.len().min(buf.len());
            buf[..n].copy_from_slice(&packet[..n]);
            Ok((n, "127.0.0.1:53".parse().unwrap()))
        }

        async fn write_packet(&self, _: &[u8], _: &SocketAddr) -> meow_common::Result<usize> {
            unreachable!("reply-only test connection")
        }

        fn local_addr(&self) -> meow_common::Result<SocketAddr> {
            Ok("127.0.0.1:40000".parse().unwrap())
        }

        fn close(&self) -> meow_common::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn large_udp_replies_are_intact_and_the_flow_survives() {
        // Cover adapters that truncate and adapters that reject undersized
        // buffers. Include both IP families' maximum payloads and a later
        // small reply on the same flow; neither corruption nor teardown is OK.
        for reject_small_buffer in [false, true] {
            let packets: Vec<Vec<u8>> = [65507, 65527, 4097, 32]
                .into_iter()
                .map(|size| (0..size).map(|i| (i % 251) as u8).collect())
                .collect();
            let session = UdpSession::new(
                Box::new(ReplyConn {
                    packets: Mutex::new(packets.clone().into()),
                    reject_small_buffer,
                }),
                Arc::from("test"),
            );
            let app_src = "172.19.0.2:40000".parse().unwrap();
            let app_dst = "198.51.100.1:53".parse().unwrap();
            let (tx, mut rx) = mpsc::channel(4);
            relay_udp_replies(&session, app_src, app_dst, &tx).await;
            for payload in packets {
                let (received, from, to) = rx.try_recv().expect("flow lost a reply");
                assert_eq!(received, payload);
                assert_eq!((from, to), (app_dst, app_src));
            }
        }
    }

    /// `stop()` runs on JNI threads, which are outside the runtime.
    #[test]
    fn stop_from_a_non_runtime_thread_waits_for_the_session() {
        let _serial = SERIAL.lock();
        let finished = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&finished);
        let handle = crate::get_runtime().spawn(async move {
            while !TUN2SOCKS_STOP_REQUESTED.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            flag.store(true, Ordering::SeqCst);
        });
        *TUN2SOCKS_TASK.lock() = Some(handle);

        stop();

        assert!(finished.load(Ordering::SeqCst));
        TUN2SOCKS_STOP_REQUESTED.store(false, Ordering::SeqCst);
    }

    #[test]
    fn tun_exit_reports_eof_once_and_never_reports_requested_stop() {
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;
        let _serial = SERIAL.lock();
        let (tx, rx) = std::sync::mpsc::channel();
        let (tun, peer) = UnixStream::pair().unwrap();
        let old = tx.clone();
        start_with_exit(tun.as_raw_fd(), 0, move || old.send(1).unwrap()).unwrap();
        stop();

        let (next, writer) = UnixStream::pair().unwrap();
        start_with_exit(next.as_raw_fd(), 0, move || tx.send(2).unwrap()).unwrap();
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        writer.shutdown(std::net::Shutdown::Write).unwrap();
        let report = rx.recv_timeout(Duration::from_secs(2));
        stop();
        assert_eq!(report, Ok(2));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn tun_exit_can_post_while_stop_joins() {
        use std::os::fd::AsRawFd;
        let _serial = SERIAL.lock();
        let (tun, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let (entered, ready) = std::sync::mpsc::channel();
        let (post, main) = std::sync::mpsc::channel();
        start_with_exit(tun.as_raw_fd(), 0, move || {
            entered.send(()).unwrap();
            // Force stop to race delivery. Posting must not need the task lock
            // or wait for the service to handle the message.
            let deadline = Instant::now() + Duration::from_secs(2);
            while !TUN2SOCKS_STOP_REQUESTED.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::yield_now();
            }
            post.send(TUN2SOCKS_STOP_REQUESTED.load(Ordering::SeqCst))
                .unwrap();
        })
        .unwrap();
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        let posted = ready.recv_timeout(Duration::from_secs(2));
        stop();
        assert!(posted.is_ok());
        assert_eq!(main.try_recv(), Ok(true));
    }

    /// A session on one end of a datagram socketpair, which keeps packet
    /// boundaries and polls like a TUN fd. Returns the other end.
    fn start_on_fake_tun() -> (RawFd, RawFd) {
        let mut fds = [0; 2];
        let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()) };
        assert_eq!(rc, 0);
        start(fds[0], 0).unwrap();
        (fds[0], fds[1])
    }

    fn stop_and_close((tun, peer): (RawFd, RawFd)) {
        stop();
        unsafe {
            libc::close(tun);
            libc::close(peer);
        }
    }

    struct UdpTun {
        home: std::path::PathBuf,
        tun: Option<(OwnedFd, UnixDatagram)>,
    }

    impl UdpTun {
        fn start() -> Self {
            Self::start_with_config(
                "mode: rule\nrules: ['MATCH,DIRECT']\ndns:\n  nameserver: ['udp://127.0.0.1:9']\n",
                false,
            )
        }

        fn start_with_config(config: &str, ipv6: bool) -> Self {
            let home = std::env::temp_dir().join(format!("meow-udp-{}", std::process::id()));
            let meow = home.join("meow");
            std::fs::create_dir_all(&meow).unwrap();
            std::fs::write(meow.join("config.yaml"), config).unwrap();
            *crate::HOME_DIR.lock() = Some(meow.to_str().unwrap().to_string());
            let mut running = Self { home, tun: None };
            assert_eq!(
                crate::start_engine(None, None, None, engine::DnsUpstreams::Profile, ipv6),
                0,
                "{}",
                crate::get_error()
            );
            let (tun, peer) = start_on_fake_tun();
            running.tun =
                Some(unsafe { (OwnedFd::from_raw_fd(tun), UnixDatagram::from_raw_fd(peer)) });
            running
                .peer()
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            running
        }

        fn peer(&self) -> &UnixDatagram {
            &self.tun.as_ref().unwrap().1
        }

        fn send(&self, remote: &UdpSocket, seq: u32) {
            let SocketAddr::V4(dst) = remote.local_addr().unwrap() else {
                unreachable!();
            };
            let packet = udp_packet(dst, seq);
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match self.peer().send(&packet) {
                    Ok(n) => {
                        assert_eq!(n, packet.len());
                        break;
                    }
                    // macOS can report ENOBUFS while the socketpair's peer
                    // queue fills, even though this socket is blocking.
                    Err(e)
                        if e.raw_os_error() == Some(libc::ENOBUFS) && Instant::now() < deadline =>
                    {
                        std::thread::yield_now();
                    }
                    Err(e) => panic!("TUN send failed: {e}"),
                }
            }
        }
    }

    impl Drop for UdpTun {
        fn drop(&mut self) {
            crate::stop_engine();
            *crate::HOME_DIR.lock() = None;
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    /// An IPv4 UDP datagram from 172.19.0.2:40000, with a sequence number.
    fn udp_packet(dst: SocketAddrV4, seq: u32) -> [u8; 32] {
        let mut pkt = [0; 32];
        pkt[0] = 0x45;
        pkt[2..4].copy_from_slice(&32u16.to_be_bytes());
        pkt[8] = 64;
        pkt[9] = 17;
        pkt[12..16].copy_from_slice(&[172, 19, 0, 2]);
        pkt[16..20].copy_from_slice(&dst.ip().octets());
        let sum = ipv4_header_checksum(&pkt[..20]);
        pkt[10..12].copy_from_slice(&sum.to_be_bytes());
        pkt[20..22].copy_from_slice(&40000u16.to_be_bytes());
        pkt[22..24].copy_from_slice(&dst.port().to_be_bytes());
        pkt[24..26].copy_from_slice(&12u16.to_be_bytes());
        pkt[28..32].copy_from_slice(&seq.to_be_bytes());
        pkt
    }

    fn udp_remote() -> UdpSocket {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        socket
    }

    fn recv_sequence(remote: &UdpSocket) -> io::Result<(u32, SocketAddr)> {
        let mut buf = [0; 4];
        let (len, from) = remote.recv_from(&mut buf)?;
        assert_eq!(len, buf.len());
        Ok((u32::from_be_bytes(buf), from))
    }

    fn recv_tun_sequence(peer: &UnixDatagram, remote_port: u16) -> io::Result<u32> {
        let mut pkt = [0; 1500];
        loop {
            let n = peer.recv(&mut pkt)?;
            let Some(reply) = parse_udp_packet(&pkt[..n]) else {
                continue;
            };
            let ihl = usize::from(pkt[0] & 0x0f) * 4;
            if reply.dst_port == 40000 && pkt[ihl..ihl + 2] == remote_port.to_be_bytes() {
                return Ok(u32::from_be_bytes(reply.payload.try_into().unwrap()));
            }
        }
    }

    #[test]
    fn udp_fakeip_aliases_keep_separate_associations_and_reply_sources() {
        let _serial = SERIAL.lock();
        let tun = UdpTun::start_with_config(
            "hosts:\n  pinned.invalid: 127.0.0.1\nmode: rule\nrules: ['DOMAIN-SUFFIX,invalid,DIRECT', 'MATCH,DIRECT']\ndns:\n  nameserver: ['udp://127.0.0.1:9']\n  response-rules:\n    - {match: '*', action: fake-ip, types: [A]}\n",
            false,
        );
        let remote = udp_remote();
        let installer = engine::tunnel().unwrap();
        let route = installer.route_snapshot();
        let mut proxies = route.proxies.as_ref().clone();
        let (names, metadata) = std::sync::mpsc::channel();
        let dial = Arc::new(meow_config::proxy_parser::WrappedProxy::new(Box::new(
            NameDial {
                resets: Arc::default(),
                direct: Arc::clone(&proxies["DIRECT"]),
                names,
            },
        )));
        proxies.insert("DIRECT".into(), dial);
        installer.update_proxies(proxies, route.dialer_registry.clone());

        let resolver = installer.inner().resolver();
        let remote_port = remote.local_addr().unwrap().port();
        let rt = crate::get_runtime();
        let mut associations = Vec::new();
        for name in ["one.invalid", "two.invalid", "pinned.invalid"] {
            let ip = if name == "pinned.invalid" {
                // A saved app tuple can predate an added hosts entry.
                resolver
                    .fakeip_pool_over(resolver.fake_ip_v4_net().unwrap())
                    .unwrap()
                    .lookup(name)
                    .expect("active fake-IP pool")
            } else {
                rt.block_on(resolver.lookup_ipv4(name)).unwrap()
            };
            assert!(resolver.in_fake_ip_range(ip));
            let std::net::IpAddr::V4(ip) = ip else {
                panic!("IPv4 alias")
            };
            let sequence = associations.len() as u32;
            tun.peer()
                .send(&udp_packet(SocketAddrV4::new(ip, remote_port), sequence))
                .unwrap();
            let (out, from) = recv_sequence(&remote).unwrap();
            assert_eq!(out, sequence);
            let observed = metadata.recv_timeout(Duration::from_secs(1)).unwrap();
            if name == "pinned.invalid" {
                assert_eq!(observed, (String::new(), Some(Ipv4Addr::LOCALHOST.into())));
            } else {
                assert_eq!(observed, (name.to_owned(), None));
            }
            // The controller keeps the request hostname and matching rule
            // even when a hosts override requires a literal terminal dial.
            let rows = installer.statistics().active_connections();
            let row = rows
                .iter()
                .find(|row| row.metadata.host == name)
                .expect("tracked UDP request");
            assert_eq!(row.rule, "DomainSuffix");
            assert_eq!(row.rule_payload, "invalid");
            associations.push(from);
            remote.send_to(&out.to_be_bytes(), from).unwrap();
            tun.peer()
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut frame = [0; 1500];
            loop {
                let len = tun.peer().recv(&mut frame).unwrap();
                if parse_udp_packet(&frame[..len]).is_some_and(|p| p.dst_port == 40000) {
                    assert_eq!(&frame[12..16], &ip.octets());
                    assert_eq!(&frame[28..len], &out.to_be_bytes());
                    break;
                }
            }
        }
        assert_ne!(associations[0], associations[1]);
    }

    #[test]
    fn pinned_udp_reuses_only_within_a_network_and_resets_pools_once() {
        use meow_common::TunnelMode::{Direct, Rule};
        let _serial = SERIAL.lock();
        let tun = UdpTun::start();
        let id = crate::ENGINE.lock().as_ref().unwrap().session_id;
        let tunnel = engine::tunnel().unwrap();
        let route = tunnel.route_snapshot();
        let mut proxies = route.proxies.as_ref().clone();
        let resets = Arc::new(AtomicU64::new(0));
        proxies.insert(
            "pool".into(),
            Arc::new(meow_config::proxy_parser::WrappedProxy::new(Box::new(
                NameDial {
                    resets: resets.clone(),
                    direct: proxies["DIRECT"].clone(),
                    names: std::sync::mpsc::channel().0,
                },
            ))),
        );
        tunnel.update_proxies(proxies, route.dialer_registry.clone());
        let remote = udp_remote();
        let pair = |n| {
            tun.send(&remote, n);
            let (first, peer) = recv_sequence(&remote).unwrap();
            assert_eq!(first, n);
            tun.send(&remote, n + 1);
            assert_eq!(recv_sequence(&remote).unwrap(), (n + 1, peer));
            let table = &tunnel.inner().nat_table;
            assert_eq!(table.len(), 1);
            table.iter().next().unwrap().value().clone()
        };
        assert!(crate::apply_wifi(id, 0, Direct, 41, vec![]));
        let first = pair(1);
        assert_eq!(resets.load(Ordering::SeqCst), 0);
        let next = crate::leave_wifi(id, Rule, true);
        assert!(tunnel.inner().nat_table.is_empty());
        assert_eq!(resets.load(Ordering::SeqCst), 1);
        let second = pair(3);
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(crate::apply_wifi(id, next, Rule, 0, vec![]));
        assert!(Arc::ptr_eq(&second, &pair(5)));
        assert_eq!(resets.load(Ordering::SeqCst), 1);
        crate::leave_wifi(id, None, true);
        assert_eq!(resets.load(Ordering::SeqCst), 2);
        assert!(tunnel.inner().nat_table.is_empty());
    }

    struct NameDial {
        resets: Arc<AtomicU64>,
        direct: Arc<dyn meow_common::Proxy>,
        names: std::sync::mpsc::Sender<(String, Option<std::net::IpAddr>)>,
    }

    #[async_trait::async_trait]
    impl meow_common::ProxyAdapter for NameDial {
        fn reset_sessions(&self) {
            self.resets.fetch_add(1, Ordering::SeqCst);
        }
        fn name(&self) -> &str {
            self.direct.name()
        }
        fn adapter_type(&self) -> AdapterType {
            self.direct.adapter_type()
        }
        fn addr(&self) -> &str {
            self.direct.addr()
        }
        fn support_udp(&self) -> bool {
            true
        }
        fn health(&self) -> &meow_common::adapter::ProxyHealth {
            self.direct.health()
        }
        async fn dial_tcp(&self, metadata: &Metadata) -> meow_common::Result<Box<dyn ProxyConn>> {
            self.direct.dial_tcp(metadata).await
        }
        async fn dial_udp(
            &self,
            metadata: &Metadata,
        ) -> meow_common::Result<Box<dyn meow_common::ProxyPacketConn>> {
            self.names
                .send((metadata.host.to_string(), metadata.dst_ip))
                .unwrap();
            self.direct
                .dial_udp(&Metadata {
                    host: "localhost".into(),
                    ..metadata.clone()
                })
                .await
        }
    }

    #[test]
    fn udp_1025_live_tuples_keep_the_earliest_association() {
        let _serial = SERIAL.lock();
        let remote = udp_remote();
        let tun = UdpTun::start();
        let SocketAddr::V4(dst) = remote.local_addr().unwrap() else {
            unreachable!()
        };
        let mut associations = HashSet::new();
        let mut first = None;
        for seq in 0..1025u32 {
            let mut pkt = udp_packet(dst, seq);
            pkt[20..22].copy_from_slice(&(40000 + seq as u16).to_be_bytes());
            tun.peer().send(&pkt).unwrap();
            let (out, association) = recv_sequence(&remote).unwrap();
            assert_eq!(out, seq);
            assert!(associations.insert(association));
            if seq == 0 {
                first = Some(association);
            }
        }
        tun.send(&remote, 1025);
        assert_eq!(recv_sequence(&remote).unwrap(), (1025, first.unwrap()));
        let tunnel = engine::tunnel().unwrap();
        assert_eq!(tunnel.inner().nat_table.len(), 1025);
        drop(tun);
        assert!(tunnel.inner().nat_table.is_empty());
    }

    fn udp6_packet(dst: SocketAddr, payload: &[u8]) -> Vec<u8> {
        let src = "fd00::2".parse::<std::net::Ipv6Addr>().unwrap().octets();
        let std::net::IpAddr::V6(ip) = dst.ip() else {
            unreachable!()
        };
        let udp_len = (8 + payload.len()) as u16;
        let mut frame = vec![0; 48];
        frame[0] = 0x60;
        frame[4..6].copy_from_slice(&udp_len.to_be_bytes());
        frame[6] = 17;
        frame[7] = 64;
        frame[8..24].copy_from_slice(&src);
        frame[24..40].copy_from_slice(&ip.octets());
        frame[40..42].copy_from_slice(&40000u16.to_be_bytes());
        frame[42..44].copy_from_slice(&dst.port().to_be_bytes());
        frame[44..46].copy_from_slice(&udp_len.to_be_bytes());
        frame.extend_from_slice(payload);
        let mut pseudo = frame[8..40].to_vec();
        pseudo.extend_from_slice(&u32::from(udp_len).to_be_bytes());
        pseudo.extend_from_slice(&[0, 0, 0, 17]);
        pseudo.extend_from_slice(&frame[40..]);
        if !pseudo.len().is_multiple_of(2) {
            pseudo.push(0);
        }
        let checksum = ipv4_header_checksum(&pseudo);
        frame[46..48]
            .copy_from_slice(&if checksum == 0 { u16::MAX } else { checksum }.to_be_bytes());
        frame
    }

    #[test]
    fn udp_ipv6_direct_and_dns_use_the_original_reply_source() {
        let _serial = SERIAL.lock();
        let rt = crate::get_runtime();
        let nameserver = rt.block_on(txt_nameserver());
        let tun = UdpTun::start_with_config(&format!(
            "ipv6: true\nmode: rule\nrules: ['MATCH,DIRECT']\ndns:\n  nameserver: ['udp://{nameserver}']\n"
        ), true);
        let remote = UdpSocket::bind("[::1]:0").unwrap();
        remote
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        tun.peer()
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let target = remote.local_addr().unwrap();
        let payload = 17u32.to_be_bytes();
        tun.peer().send(&udp6_packet(target, &payload)).unwrap();
        let (seq, from) = recv_sequence(&remote).unwrap();
        assert_eq!(seq, 17);
        assert!(from.is_ipv6());
        remote.send_to(&payload, from).unwrap();

        let mut reply = [0; 1500];
        let mut read_reply = |port: u16| loop {
            let n = tun.peer().recv(&mut reply).unwrap();
            if n >= 48
                && reply[0] >> 4 == 6
                && reply[6] == 17
                && reply[40..44] == [port.to_be_bytes(), 40000u16.to_be_bytes()].concat()
            {
                break reply[..n].to_vec();
            }
        };
        let direct = read_reply(target.port());
        assert_eq!(&direct[8..24], &std::net::Ipv6Addr::LOCALHOST.octets());
        assert_eq!(&direct[48..], &payload);

        let dns_target = "[fd00::53]:53".parse().unwrap();
        tun.peer()
            .send(&udp6_packet(
                dns_target,
                &dns_query("meow-test.invalid", 16),
            ))
            .unwrap();
        let dns = read_reply(53);
        assert_eq!(
            &dns[8..24],
            &"fd00::53".parse::<std::net::Ipv6Addr>().unwrap().octets()
        );
        assert!(from_the_profile_nameserver(&dns[48..]));
    }

    #[test]
    fn udp_dispatch_preserves_order_on_an_established_flow() {
        let _serial = SERIAL.lock();
        let remote = udp_remote();
        let tun = UdpTun::start();
        tun.send(&remote, 0);
        let (first, association) = recv_sequence(&remote).unwrap();
        assert_eq!(first, 0);

        // Each burst fits in the per-flow queue. Read it before the next burst
        // so socket buffering and queue overflow don't dominate the result.
        const BATCH: u32 = 48;
        const SENT: u32 = 24 * BATCH;
        let mut received = Vec::new();
        remote
            .set_read_timeout(Some(Duration::from_millis(150)))
            .unwrap();
        for first in (1..=SENT).step_by(BATCH as usize) {
            for seq in first..first + BATCH {
                tun.send(&remote, seq);
            }
            for _ in 0..BATCH {
                match recv_sequence(&remote) {
                    Ok((seq, from)) => {
                        assert_eq!(from, association);
                        received.push(seq);
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                    {
                        break
                    }
                    Err(e) => panic!("{e}"),
                }
            }
        }
        let inversions = received.windows(2).filter(|pair| pair[0] > pair[1]).count();
        let lost = SENT as usize - received.iter().copied().collect::<HashSet<_>>().len();
        println!(
            "order: sent={SENT} received={} adjacent_inversions={inversions} lost={lost}",
            received.len()
        );
        assert_eq!(lost, 0, "dispatch lost requests");
        assert_eq!(inversions, 0, "dispatch reordered requests");
        assert_eq!(
            received.len(),
            SENT as usize,
            "dispatch duplicated requests"
        );
    }

    struct HeldDirectDial {
        direct: Arc<dyn meow_common::Proxy>,
        bound: std::sync::mpsc::Sender<SocketAddr>,
        release: Arc<Semaphore>,
        reply_progress: Option<std::sync::mpsc::Sender<()>>,
    }

    #[async_trait::async_trait]
    impl meow_common::adapter::ProxyAdapter for HeldDirectDial {
        fn name(&self) -> &str {
            self.direct.name()
        }

        fn adapter_type(&self) -> meow_common::AdapterType {
            self.direct.adapter_type()
        }

        fn addr(&self) -> &str {
            self.direct.addr()
        }

        fn support_udp(&self) -> bool {
            true
        }

        fn health(&self) -> &meow_common::adapter::ProxyHealth {
            self.direct.health()
        }

        async fn dial_tcp(&self, metadata: &Metadata) -> meow_common::Result<Box<dyn ProxyConn>> {
            self.direct.dial_tcp(metadata).await
        }

        async fn dial_udp(
            &self,
            metadata: &Metadata,
        ) -> meow_common::Result<Box<dyn meow_common::ProxyPacketConn>> {
            let conn = self.direct.dial_udp(metadata).await?;
            self.bound.send(conn.local_addr()?).unwrap();
            // Hold the real DIRECT socket open before dispatch_udp can publish
            // it in the NAT table. The test releases all dials together.
            let _ = self.release.acquire().await;
            if let Some(progress) = &self.reply_progress {
                Ok(Box::new(BatchedReplies {
                    conn,
                    progress: progress.clone(),
                    batch_pending: AtomicBool::new(true),
                    batch: Mutex::new(std::collections::VecDeque::new()),
                }))
            } else {
                Ok(conn)
            }
        }
    }

    fn gate_direct(
        reply_progress: Option<std::sync::mpsc::Sender<()>>,
    ) -> (std::sync::mpsc::Receiver<SocketAddr>, Arc<Semaphore>) {
        let tunnel = engine::tunnel().unwrap();
        let route = tunnel.route_snapshot();
        let mut proxies = (*route.proxies).clone();
        let (bound, dials) = std::sync::mpsc::channel();
        let release = Arc::new(Semaphore::new(0));
        let direct = Arc::new(meow_config::proxy_parser::WrappedProxy::new(Box::new(
            HeldDirectDial {
                direct: Arc::clone(&proxies["DIRECT"]),
                bound,
                release: Arc::clone(&release),
                reply_progress,
            },
        )));
        proxies.insert("DIRECT".into(), direct);
        tunnel.update_proxies(proxies, route.dialer_registry.clone());
        (dials, release)
    }

    struct HeldUdpWrite {
        seen: mpsc::UnboundedSender<u8>,
        permits: Arc<Semaphore>,
    }

    #[async_trait::async_trait]
    impl meow_common::ProxyPacketConn for HeldUdpWrite {
        async fn read_packet(&self, _: &mut [u8]) -> meow_common::Result<(usize, SocketAddr)> {
            unreachable!("this test drives only the UDP writer")
        }

        async fn write_packet(&self, buf: &[u8], _: &SocketAddr) -> meow_common::Result<usize> {
            assert_eq!(buf.len(), 1200);
            self.seen.send(buf[0]).unwrap();
            self.permits.acquire().await.unwrap().forget();
            Ok(buf.len())
        }

        fn local_addr(&self) -> meow_common::Result<SocketAddr> {
            Ok("127.0.0.1:40000".parse().unwrap())
        }

        fn close(&self) -> meow_common::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn udp_two_bursts_behind_a_pending_write_stay_bounded_and_ordered() {
        let _serial = SERIAL.lock();
        let _tun = UdpTun::start();
        let tunnel = engine::tunnel().unwrap();
        crate::get_runtime().block_on(async {
            let (seen, mut writes) = mpsc::unbounded_channel();
            let permits = Arc::new(Semaphore::new(0));
            let session = Arc::new(UdpSession::new(
                Box::new(HeldUdpWrite {
                    seen,
                    permits: permits.clone(),
                }),
                Arc::from("test"),
            ));
            let key = (
                "172.19.0.2:40000".parse().unwrap(),
                "127.0.0.1:12345".parse().unwrap(),
            );
            tunnel.inner().nat_table.insert(key, session.clone());
            let (_alive, closed) = watch::channel(());
            let reader = ReplyReader {
                session,
                target: key.1,
                retire: Arc::new(Notify::new()),
                closed,
            };
            let (reply_tx, _replies) = mpsc::channel(1);
            let udp = Arc::new(UdpDispatch {
                queues: Mutex::new(HashMap::new()),
                budget: Arc::new(Semaphore::new(UDP_QUEUE_BYTES)),
                setups: Semaphore::new(UDP_SETUP_CAP),
                reply_tx,
                reply_readers: Arc::new(Mutex::new(HashMap::from([(key, reader)]))),
                reply_tasks: FlowTasks::default(),
            });
            let tasks = FlowTasks::default();
            let send = |id| udp.enqueue(key, vec![id; 1200], &tasks);
            let full = FLOW_DROPS.load(Ordering::Relaxed);
            let over = BUDGET_DROPS.load(Ordering::Relaxed);
            let limit = Duration::from_secs(3);
            assert_eq!(UDP_QUEUE_BYTES, 8 * 1024 * 1024);
            send(0);
            assert_eq!(
                tokio::time::timeout(limit, writes.recv()).await.unwrap(),
                Some(0)
            );
            // The worker holds packet 0 and cannot drain either burst yet.
            for id in 1..=128 {
                send(id);
            }
            assert_eq!(FLOW_DROPS.load(Ordering::Relaxed), full);
            send(129);
            assert_eq!(FLOW_DROPS.load(Ordering::Relaxed), full + 1);
            let remaining = UDP_QUEUE_BYTES - 129 * UDP_MIN_CHARGE;
            assert_eq!(udp.budget.available_permits(), remaining);
            // Simulate other flows consuming the rest of the global quota.
            let other = udp.budget.try_acquire_many(remaining as u32).unwrap();
            send(130);
            assert_eq!(BUDGET_DROPS.load(Ordering::Relaxed), over + 1);
            assert_eq!(FLOW_DROPS.load(Ordering::Relaxed), full + 1);
            drop(other);

            // Complete writes 0..127. Hold 128 while flushing another burst.
            permits.add_permits(128);
            tokio::time::timeout(limit, async {
                for id in 1..=128 {
                    assert_eq!(writes.recv().await, Some(id));
                }
            })
            .await
            .unwrap();
            assert_eq!(
                udp.budget.available_permits(),
                UDP_QUEUE_BYTES - UDP_MIN_CHARGE
            );
            for id in 131..=194 {
                send(id);
            }
            assert_eq!(
                udp.budget.available_permits(),
                UDP_QUEUE_BYTES - 65 * UDP_MIN_CHARGE
            );
            tunnel.close_all_udp_sessions();
            let worker = tasks.lock().pop().unwrap();
            tokio::time::timeout(limit, worker).await.unwrap().unwrap();
            assert!(tasks.lock().is_empty());
            assert!(udp.queues.lock().is_empty());
            assert!(writes.try_recv().is_err());
            assert_eq!(udp.budget.available_permits(), UDP_QUEUE_BYTES);
        });
    }

    #[test]
    fn udp_queue_budget_limits_small_and_large_packets_and_returns_on_drop() {
        let budget = Arc::new(Semaphore::new(3 * UDP_MIN_CHARGE));
        let first = PendingDatagram::admit(Vec::new(), &budget).unwrap();
        let large =
            PendingDatagram::admit(Vec::with_capacity(2 * UDP_MIN_CHARGE), &budget).unwrap();
        assert!(PendingDatagram::admit(vec![0], &budget).is_none());
        drop(first);
        assert!(PendingDatagram::admit(vec![0], &budget).is_some());
        assert!(PendingDatagram::admit(Vec::with_capacity(UDP_MIN_CHARGE + 1), &budget).is_none());
        drop(large);
        assert_eq!(budget.available_permits(), 3 * UDP_MIN_CHARGE);
    }

    #[test]
    fn udp_flush_during_setup_prevents_dial_without_worker_cancellation() {
        let _serial = SERIAL.lock();
        let _tun = UdpTun::start();
        let (dials, release) = gate_direct(None);
        release.close();
        let tunnel = engine::tunnel().unwrap();
        crate::get_runtime().block_on(async {
            let (reply_tx, _replies) = mpsc::channel(1);
            let udp = UdpDispatch {
                queues: Mutex::new(HashMap::new()),
                budget: Arc::new(Semaphore::new(UDP_QUEUE_BYTES)),
                setups: Semaphore::new(0),
                reply_tx,
                reply_readers: Arc::new(Mutex::new(HashMap::new())),
                reply_tasks: FlowTasks::default(),
            };
            let key = (
                "172.19.0.2:40000".parse().unwrap(),
                "127.0.0.1:12345".parse().unwrap(),
            );
            let packet = PendingDatagram::admit(vec![1], &udp.budget).unwrap();
            // Poll dispatch directly so the worker's biased select cannot
            // mask a missing flush check between setup and dial.
            let pending = dispatch_udp(packet, key, &udp, tunnel.inner());
            tokio::pin!(pending);
            assert!(futures::poll!(&mut pending).is_pending());
            tunnel.close_all_udp_sessions();
            udp.setups.add_permits(1);
            assert!(pending.await.is_none());
            assert!(dials.try_recv().is_err());
            assert!(!tunnel.inner().nat_table.contains_key(&key));
        });
    }

    #[test]
    fn udp_flush_cancels_a_pending_dial_and_discards_its_queue() {
        let _serial = SERIAL.lock();
        let remote = udp_remote();
        let tun = UdpTun::start();
        let (dials, release) = gate_direct(None);
        tun.send(&remote, 0);
        let _pending = dials.recv_timeout(Duration::from_secs(2)).unwrap();
        tun.send(&remote, 1);
        tun.send(&remote, 2);
        // A different tuple on the same TUN confirms that lwIP has consumed
        // the earlier packets before the network change.
        let SocketAddr::V4(dst) = remote.local_addr().unwrap() else {
            unreachable!()
        };
        let mut probe = udp_packet(dst, 100);
        probe[20..22].copy_from_slice(&40001u16.to_be_bytes());
        tun.peer().send(&probe).unwrap();
        dials.recv_timeout(Duration::from_secs(2)).unwrap();

        let tunnel = engine::tunnel().unwrap();
        tunnel.close_all_udp_sessions();
        tun.send(&remote, 3);
        let replacement = dials.recv_timeout(Duration::from_secs(2)).unwrap();
        release.close();
        let (seq, from) = recv_sequence(&remote).unwrap();
        assert_eq!(seq, 3);
        assert_eq!(from.port(), replacement.port());
        remote
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        assert!(
            recv_sequence(&remote).is_err(),
            "old queued packet escaped the flush"
        );
    }

    #[test]
    fn udp_dispatch_dials_once_for_a_burst_on_a_new_flow() {
        let _serial = SERIAL.lock();
        let remote = udp_remote();
        let tun = UdpTun::start();
        let (dials, release) = gate_direct(None);

        const SENT: u32 = 32;
        tun.send(&remote, 0);
        let first = dials.recv_timeout(Duration::from_secs(2)).unwrap();
        for seq in 1..SENT {
            tun.send(&remote, seq);
        }
        // The peer can see only the winning association. Observe the sockets
        // bound while the first one is still held out of the NAT table.
        let mut bound_ports = HashSet::from([first.port()]);
        let limit = Instant::now() + Duration::from_millis(150);
        while bound_ports.len() < SENT as usize {
            match dials.recv_timeout(limit.saturating_duration_since(Instant::now())) {
                Ok(addr) => {
                    bound_ports.insert(addr.port());
                }
                Err(_) => break,
            }
        }
        release.close();

        let mut remote_ports = HashSet::new();
        let mut received = HashSet::new();
        for _ in 0..SENT {
            let (seq, from) = recv_sequence(&remote).unwrap();
            remote_ports.insert(from.port());
            received.insert(seq);
        }
        bound_ports.extend(dials.try_iter().map(|addr| addr.port()));
        println!(
            "setup: sent={SENT} received={} bound_ports={} remote_ports={}",
            received.len(),
            bound_ports.len(),
            remote_ports.len()
        );
        assert_eq!(received, (0..SENT).collect());
        assert_eq!(remote_ports.len(), 1);
        assert_eq!(bound_ports.len(), 1, "redundant DIRECT UDP dials");
    }

    const REPLY_BURST: u32 = 3072;
    const REPLY_GROUP: u32 = 32;

    // Buffer real DIRECT replies, then make them ready in one read poll even
    // if the kernel spreads their delivery across many wakeups.
    struct BatchedReplies {
        conn: Box<dyn meow_common::ProxyPacketConn>,
        progress: std::sync::mpsc::Sender<()>,
        batch_pending: AtomicBool,
        batch: Mutex<std::collections::VecDeque<([u8; 4], SocketAddr)>>,
    }

    #[async_trait::async_trait]
    impl meow_common::ProxyPacketConn for BatchedReplies {
        async fn read_packet(&self, buf: &mut [u8]) -> meow_common::Result<(usize, SocketAddr)> {
            if self.batch_pending.swap(false, Ordering::Relaxed) {
                let mut batch = std::collections::VecDeque::new();
                for received in 1..=REPLY_BURST {
                    let mut seq = [0; 4];
                    let (n, from) = self.conn.read_packet(&mut seq).await?;
                    assert_eq!(n, seq.len());
                    batch.push_back((seq, from));
                    if received % REPLY_GROUP == 0 {
                        let _ = self.progress.send(());
                    }
                }
                *self.batch.lock() = batch;
            }
            let packet = self.batch.lock().pop_front();
            if let Some((seq, from)) = packet {
                buf[..seq.len()].copy_from_slice(&seq);
                Ok((seq.len(), from))
            } else {
                self.conn.read_packet(buf).await
            }
        }

        async fn write_packet(&self, buf: &[u8], addr: &SocketAddr) -> meow_common::Result<usize> {
            self.conn.write_packet(buf, addr).await
        }

        fn local_addr(&self) -> meow_common::Result<SocketAddr> {
            self.conn.local_addr()
        }

        fn close(&self) -> meow_common::Result<()> {
            self.conn.close()
        }
    }

    #[test]
    fn udp_flow_survives_a_buffered_reply_burst() {
        let _serial = SERIAL.lock();
        let remote = udp_remote();
        let tun = UdpTun::start();
        let (progress, received) = std::sync::mpsc::channel();
        let (_dials, release) = gate_direct(Some(progress));
        release.close();
        tun.send(&remote, 0);
        let (_, first) = recv_sequence(&remote).unwrap();
        let remote_port = remote.local_addr().unwrap().port();

        let peer = tun.peer();
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;

            // Darwin's fake datagram TUN returns ENOBUFS when the peer queue
            // fills. Let it absorb the whole burst so this test measures the
            // bounded engine queues and association reuse.
            let bytes: libc::c_int = 2 * 1024 * 1024;
            // SAFETY: peer owns the socket and bytes outlives setsockopt.
            assert_eq!(
                unsafe {
                    libc::setsockopt(
                        peer.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_RCVBUF,
                        (&bytes as *const libc::c_int).cast(),
                        std::mem::size_of_val(&bytes) as libc::socklen_t,
                    )
                },
                0
            );
        }
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let delivered = std::thread::scope(|scope| {
            let drain = scope.spawn(|| {
                let mut count = 0;
                loop {
                    match recv_tun_sequence(peer, remote_port) {
                        Ok(_) => {
                            count += 1;
                            if count == 1 {
                                peer.set_read_timeout(Some(Duration::from_millis(150)))
                                    .unwrap();
                            }
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                            ) =>
                        {
                            return count
                        }
                        Err(e) => panic!("{e}"),
                    }
                }
            });
            // Pace the prefetch so the kernel doesn't drop packets before
            // they reach the code under test. The adapter releases one burst.
            for seq in 1..=REPLY_BURST {
                remote.send_to(&seq.to_be_bytes(), first).unwrap();
                if seq % REPLY_GROUP == 0 {
                    received.recv_timeout(Duration::from_secs(2)).unwrap();
                }
            }
            drain.join().unwrap()
        });

        tun.send(&remote, REPLY_BURST + 1);
        let (seq, follow_up) = recv_sequence(&remote).unwrap();
        assert_eq!(seq, REPLY_BURST + 1);
        println!(
            "replies: sent={REPLY_BURST} delivered={delivered} first={first} follow_up={follow_up}"
        );
        assert!(delivered > 0);
        assert_eq!(first, follow_up, "reply burst replaced the UDP association");
        remote.send_to(&seq.to_be_bytes(), follow_up).unwrap();
        assert_eq!(
            recv_tun_sequence(peer, remote_port).expect("no reply after the burst"),
            seq
        );
    }

    #[tokio::test]
    async fn udp_reply_reader_polls_past_a_full_queue() {
        let packets = [vec![1], vec![2], vec![3]];
        let session = UdpSession::new(
            Box::new(ReplyConn {
                packets: Mutex::new(packets.into()),
                reject_small_buffer: false,
            }),
            Arc::from("test"),
        );
        let src = "172.19.0.2:40000".parse().unwrap();
        let dst = "127.0.0.1:12345".parse().unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        relay_udp_replies(&session, src, dst, &tx).await;
        assert_eq!(rx.try_recv().unwrap(), (vec![1], dst, src));
        let mut buf = [0];
        let unread = session.conn.read_packet(&mut buf).await.is_ok();
        println!("forced full reply queue: unread_reply_after_relay={unread}");
        assert!(!unread, "a full reply queue stopped the reader");
    }

    /// Voluntary context switches of the runtime's threads so far.
    #[cfg(target_os = "linux")]
    fn worker_wakeups() -> u64 {
        let mut total = 0;
        for task in std::fs::read_dir("/proc/self/task").unwrap().flatten() {
            // "tokio-rt-worker", "tokio-runtime-worker" before tokio 1.50.
            let comm = std::fs::read_to_string(task.path().join("comm")).unwrap_or_default();
            if !comm.starts_with("tokio-") {
                continue;
            }
            let status = std::fs::read_to_string(task.path().join("status")).unwrap_or_default();
            total += status
                .lines()
                .find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"))
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(0);
        }
        total
    }

    /// An idle VPN must leave the CPU asleep. Polling the fd every 200 µs
    /// cost ~1400 context switches a second here; what remains (~8) is
    /// mostly lwIP's own 250 ms timer.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_idle_session_does_not_wake_the_cpu() {
        let _serial = SERIAL.lock();
        let fds = start_on_fake_tun();

        // Exclude startup from the idle measurement.
        std::thread::sleep(Duration::from_millis(200));
        let before = worker_wakeups();
        std::thread::sleep(Duration::from_secs(1));
        let wakeups = worker_wakeups() - before;

        stop_and_close(fds);
        assert!(wakeups < 50, "{wakeups} worker wakeups in an idle second");
    }

    /// An IPv4 TCP SYN from 172.19.0.2:40000 to 198.51.100.1:80.
    fn tcp_syn() -> Vec<u8> {
        let (src, dst) = ([172, 19, 0, 2], [198, 51, 100, 1]);
        let mut pkt = vec![0u8; 40];
        pkt[0] = 0x45;
        pkt[2..4].copy_from_slice(&40u16.to_be_bytes());
        pkt[8] = 64;
        pkt[9] = 6;
        pkt[12..16].copy_from_slice(&src);
        pkt[16..20].copy_from_slice(&dst);
        let sum = ipv4_header_checksum(&pkt[..20]);
        pkt[10..12].copy_from_slice(&sum.to_be_bytes());
        pkt[20..22].copy_from_slice(&40000u16.to_be_bytes());
        pkt[22..24].copy_from_slice(&80u16.to_be_bytes());
        pkt[24..28].copy_from_slice(&1u32.to_be_bytes());
        pkt[32] = 0x50; // 20-byte header
        pkt[33] = 0x02; // SYN
        pkt[34..36].copy_from_slice(&65535u16.to_be_bytes());
        let mut pseudo = [&src[..], &dst[..], &[0, 6, 0, 20]].concat();
        pseudo.extend_from_slice(&pkt[20..]);
        let sum = ipv4_header_checksum(&pseudo);
        pkt[36..38].copy_from_slice(&sum.to_be_bytes());
        pkt
    }

    /// The reader sleeps until the fd is readable, so a packet must wake it:
    /// lwIP answers the SYN.
    #[test]
    fn a_packet_wakes_the_reader() {
        let _serial = SERIAL.lock();
        let fds = start_on_fake_tun();
        let (_, peer) = fds;

        let syn = tcp_syn();
        let sent = unsafe { libc::write(peer, syn.as_ptr() as *const c_void, syn.len()) };
        assert_eq!(sent, syn.len() as isize);

        let mut pfd = libc::pollfd {
            fd: peer,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, 3000) };
        let mut reply = [0u8; 1500];
        let n = if ready == 1 {
            unsafe { libc::read(peer, reply.as_mut_ptr() as *mut c_void, reply.len()) }
        } else {
            0
        };

        stop_and_close(fds);
        assert!(n >= 40, "no reply to the SYN");
        assert_eq!(reply[9], 6, "not TCP");
        assert_eq!(
            &reply[20..24],
            &[0, 80, 0x9c, 0x40],
            "not from :80 to :40000"
        );
        assert_eq!(reply[33] & 0x12, 0x12, "not a SYN-ACK");
    }

    #[test]
    fn tcp_dns_on_tun_subnet_uses_shared_server() {
        let _serial = SERIAL.lock();
        crate::get_runtime().block_on(async {
            let config = meow_config::load_config_from_str(
                "hosts:\n  meow-test.invalid: 10.1.2.3\ndns:\n  enable: true\n  nameserver: []\n",
            )
            .await
            .unwrap();
            let tunnel = meow_tunnel::Tunnel::new(config.dns.resolver);
            let (stack, mut listener, udp) = lwip::NetStack::with_mtu(1500).unwrap();
            let mut done = stack.core_done();
            let (mut input, mut output) = stack.split();
            let frame = |seq: u32, ack: u32, flags: u8, payload: &[u8]| {
                let mut packet = tcp_syn();
                packet[16..20].copy_from_slice(&[172, 19, 0, 1]);
                packet[22..24].copy_from_slice(&53u16.to_be_bytes());
                packet[24..28].copy_from_slice(&seq.to_be_bytes());
                packet[28..32].copy_from_slice(&ack.to_be_bytes());
                packet[33] = flags;
                packet[10..12].fill(0);
                packet[36..38].fill(0);
                packet.extend_from_slice(payload);
                let length = packet.len() as u16;
                packet[2..4].copy_from_slice(&length.to_be_bytes());
                let checksum = ipv4_header_checksum(&packet[..20]);
                packet[10..12].copy_from_slice(&checksum.to_be_bytes());
                let mut pseudo = packet[12..20].to_vec();
                pseudo.extend_from_slice(&[0, 6]);
                pseudo.extend_from_slice(&(length - 20).to_be_bytes());
                pseudo.extend_from_slice(&packet[20..]);
                packet[36..38].copy_from_slice(&ipv4_header_checksum(&pseudo).to_be_bytes());
                packet
            };
            input.send(frame(1, 0, 2, &[])).await.unwrap();
            let syn_ack = tokio::time::timeout(Duration::from_secs(3), output.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(syn_ack[33] & 0x12, 0x12);
            let ack = u32::from_be_bytes(syn_ack[24..28].try_into().unwrap()) + 1;
            input.send(frame(2, ack, 0x10, &[])).await.unwrap();
            let (stream, src, dst) = tokio::time::timeout(Duration::from_secs(3), listener.next())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(dst, "172.19.0.1:53".parse().unwrap());
            let task = tokio::spawn(dispatch_tcp_with_tunnel(
                tunnel,
                stream,
                src,
                dst,
                Arc::new(Semaphore::new(64)),
            ));
            let query = dns_query("meow-test.invalid", 1);
            let mut framed = (query.len() as u16).to_be_bytes().to_vec();
            framed.extend_from_slice(&query);
            input.send(frame(2, ack, 0x18, &framed)).await.unwrap();
            let response = tokio::time::timeout(Duration::from_secs(3), async {
                let mut answer = Vec::new();
                loop {
                    let packet = output.next().await.unwrap().unwrap();
                    let ihl = usize::from(packet[0] & 15) * 4;
                    let start = ihl + usize::from(packet[ihl + 12] >> 4) * 4;
                    answer.extend_from_slice(&packet[start..]);
                    if answer.len() >= 2
                        && answer.len()
                            >= 2 + usize::from(u16::from_be_bytes([answer[0], answer[1]]))
                    {
                        return answer;
                    }
                }
            })
            .await;
            task.abort();
            let _ = task.await;
            drop((input, output, listener, udp));
            done.wait_for(|done| *done).await.unwrap();
            let response = response.expect("TCP DNS answer through real lwIP stream");
            assert_eq!(&response[2..4], &query[..2]);
            assert_eq!(&response[response.len() - 4..], &[10, 1, 2, 3]);
        });
    }

    /// An IPv4 UDP packet from 172.19.0.1:40001 to the VPN's DNS address,
    /// asking for `name`'s records of `qtype`.
    fn dns_query_packet(name: &str, qtype: u16) -> Vec<u8> {
        let dns = dns_query(name, qtype);
        let mut pkt = vec![0u8; 28];
        pkt[0] = 0x45;
        pkt[2..4].copy_from_slice(&((28 + dns.len()) as u16).to_be_bytes());
        pkt[8] = 64;
        pkt[9] = 17;
        pkt[12..16].copy_from_slice(&[172, 19, 0, 1]);
        pkt[16..20].copy_from_slice(&[172, 19, 0, 2]);
        let sum = ipv4_header_checksum(&pkt[..20]);
        pkt[10..12].copy_from_slice(&sum.to_be_bytes());
        pkt[20..22].copy_from_slice(&40001u16.to_be_bytes());
        pkt[22..24].copy_from_slice(&53u16.to_be_bytes());
        pkt[24..26].copy_from_slice(&((8 + dns.len()) as u16).to_be_bytes());
        pkt.extend_from_slice(&dns);
        pkt
    }

    /// The already-running UDP intercept follows a live resolver publication.
    #[test]
    fn udp_dns_follows_the_tunnel_resolver_publication() {
        let _serial = SERIAL.lock();
        let rt = crate::get_runtime();
        let _engine = crate::test_support::start(
            "dns:\n  nameserver: ['rcode://refused']\nrules: ['MATCH,DIRECT']\n",
            engine::DnsUpstreams::Profile,
            "udp-dns-publication",
        );
        let nameserver = rt.block_on(txt_nameserver());
        let fds = start_on_fake_tun();
        let session = crate::ENGINE.lock().as_ref().unwrap().session_id;
        assert!(crate::apply_wifi(
            session,
            0,
            meow_common::TunnelMode::Direct,
            41,
            vec![nameserver],
        ));
        let (_, peer) = fds;

        let query = dns_query_packet("meow-test.invalid", 16);
        let sent = unsafe { libc::write(peer, query.as_ptr() as *const c_void, query.len()) };
        assert_eq!(sent, query.len() as isize);
        let mut pfd = libc::pollfd {
            fd: peer,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, 5000) };
        let mut reply = [0u8; 1500];
        let n = if ready == 1 {
            unsafe { libc::read(peer, reply.as_mut_ptr() as *mut c_void, reply.len()) }
        } else {
            0
        };

        stop_and_close(fds);
        assert!(n > 28, "no answer to the TXT query");
        let reply = &reply[..n as usize];
        assert_eq!(
            &reply[20..24],
            &[0, 53, 0x9c, 0x41],
            "not from :53 to :40001"
        );
        assert!(
            from_the_profile_nameserver(&reply[28..]),
            "the answer did not come from the profile's nameserver"
        );
    }

    /// With the reader asleep on an idle fd, stop() has to wake it rather
    /// than wait out TUN2SOCKS_STOP_TIMEOUT.
    #[test]
    fn stop_wakes_an_idle_reader() {
        let _serial = SERIAL.lock();
        let fds = start_on_fake_tun();

        // Exercise a reader already waiting for the fd.
        std::thread::sleep(Duration::from_millis(200));
        let started = Instant::now();
        stop_and_close(fds);

        assert!(
            started.elapsed() < Duration::from_secs(1),
            "stop took {:?}",
            started.elapsed()
        );
        assert!(!TUN2SOCKS_ACTIVE.load(Ordering::SeqCst));
    }

    #[test]
    fn owner_tags_uid_and_package() {
        let mut metadata = Metadata::default();
        apply_owner(
            &mut metadata,
            Some(owner::Owner {
                uid: 10_123,
                package: Some("com.example.app".into()),
            }),
        );
        assert_eq!(metadata.uid, Some(10_123));
        assert_eq!(metadata.process, "com.example.app");
    }

    #[test]
    fn owner_without_package_tags_only_uid() {
        let mut metadata = Metadata::default();
        apply_owner(
            &mut metadata,
            Some(owner::Owner {
                uid: 1051,
                package: None,
            }),
        );
        assert_eq!(metadata.uid, Some(1051));
        assert!(metadata.process.is_empty());

        let mut untouched = Metadata::default();
        apply_owner(&mut untouched, None);
        assert_eq!(untouched.uid, None);
        assert!(untouched.process.is_empty());
    }

    #[test]
    fn shared_ip_crosses_global_exit() {
        use meow_common::TunnelMode::Rule;
        use tokio::net::{TcpListener, TcpStream};
        let _serial = SERIAL.lock();
        let _engine = crate::test_support::start(
            "mode: global\ndns: {nameserver: [127.0.0.1]}\nrules: ['MATCH,REJECT']",
            engine::DnsUpstreams::Profile,
            "shared-ip",
        );
        let id = crate::ENGINE.lock().as_ref().unwrap().session_id;
        let tunnel = engine::tunnel().unwrap();
        crate::get_runtime().block_on(async {
            let inner = tunnel.inner();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let dst = listener.local_addr().unwrap();
            tunnel.resolver().preload_cache(
                "wiportal.wiwide.com",
                &[dst.ip()],
                Duration::from_secs(60),
            );
            let open = || async {
                let inbound = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let app = TcpStream::connect(inbound.local_addr().unwrap())
                    .await
                    .unwrap();
                let (conn, src) = inbound.accept().await.unwrap();
                let observation = tcp_observation(inner).unwrap();
                let md = flow_metadata(inner, Network::Tcp, src, dst);
                assert_eq!(md.special_proxy(), "DIRECT");
                (app, relay_tcp(inner, Box::new(conn), md, observation))
            };
            let (_app, stable) = open().await;
            tokio::pin!(stable);
            let _peer = tokio::select! {
                _ = &mut stable => panic!("stable portal was dropped"),
                accepted = listener.accept() => accepted.unwrap(),
            };
            // Owner lookup pauses another flow after the shared address
            // has been labeled DIRECT, before kernel admission.
            let (_second, stale) = open().await;
            crate::leave_wifi(id, Rule, true);
            tokio::select! {
                biased;
                accepted = listener.accept() => panic!("stale portal accepted: {accepted:?}"),
                _ = stale => {}
            }
            stable.await;
            assert_eq!(tunnel.statistics().active_connection_count(), 0);
        });
    }

    #[test]
    fn portal_routes_follow_session_and_wifi_mode_changes_on_tcp_and_udp() {
        use meow_common::{DnsMode, TunnelMode};
        let _serial = SERIAL.lock();
        let _engine = crate::test_support::start(
            "mode: rule\nrules: ['MATCH,REJECT']\n",
            engine::DnsUpstreams::Builtin,
            "portal-flows",
        );
        let tunnel = engine::tunnel().unwrap();
        let id = crate::ENGINE.lock().as_ref().unwrap().session_id;
        let src = "172.19.0.1:43210".parse().unwrap();
        let dst: SocketAddr = "192.0.2.17:80".parse().unwrap();
        let host = "wiportal.wiwide.com";
        tunnel
            .resolver()
            .preload_cache(host, &[dst.ip()], Duration::from_secs(60));
        for (mode, handle) in [
            (TunnelMode::Rule, 0),
            (TunnelMode::Global, 0),
            (TunnelMode::Direct, 41),
            (TunnelMode::Global, 41),
            (TunnelMode::Rule, 41),
        ] {
            assert!(crate::apply_wifi(
                id,
                0,
                mode,
                handle,
                vec!["192.0.2.53:53".parse().unwrap()]
            ));
            let inner = tunnel.inner();
            for network in [Network::Tcp, Network::Udp] {
                let mut md = flow_metadata(inner, network, src, dst);
                assert_eq!(md.host, host);
                assert_eq!(md.dns_mode, DnsMode::Mapping);
                assert_eq!(
                    md.special_proxy(),
                    if mode == TunnelMode::Global {
                        "DIRECT"
                    } else {
                        ""
                    }
                );
                assert!(!matches!(
                    inner.pre_handle_metadata(&mut md),
                    meow_tunnel::PreHandleVerdict::Drop
                ));
                let route = crate::get_runtime()
                    .block_on(inner.resolve_proxy_lazy(&mut md))
                    .unwrap();
                assert_eq!(route.adapter.name(), "DIRECT");
            }
        }
    }

    #[tokio::test]
    async fn captive_portal_bypass_maps_real_ips_and_overrides_global_mode() {
        let policy = crate::engine::CaptivePortalPolicy::new(
            true,
            &[
                "+.custom-hotel.cn".to_string(),
                "10.99.0.0/16".to_string(),
                "28.0.0.0/8".to_string(),
            ],
        );
        let stripped = crate::engine::strip_and_inject_with_policy(
            "mode: rule\nrules:\n  - MATCH,DIRECT\n",
            crate::engine::DnsUpstreams::Builtin,
            false,
            &policy,
        )
        .unwrap();
        let config = meow_config::load_config_from_str(&stripped).await.unwrap();
        let resolver = &config.dns.resolver;

        let portal_ip: std::net::IpAddr = "10.88.1.1".parse().unwrap();
        resolver.preload_cache("wiportal.wiwide.com", &[portal_ip], Duration::from_secs(60));
        let custom_ip: std::net::IpAddr = "10.88.1.2".parse().unwrap();
        resolver.preload_cache(
            "auth.custom-hotel.cn",
            &[custom_ip],
            Duration::from_secs(60),
        );
        let other_ip: std::net::IpAddr = "203.0.113.5".parse().unwrap();
        resolver.preload_cache("example.com", &[other_ip], Duration::from_secs(60));
        let gateway_ip: std::net::IpAddr = "1.2.3.4".parse().unwrap();
        let custom_cidr_ip: std::net::IpAddr = "10.99.5.6".parse().unwrap();
        let fake_ip = resolver.lookup_ipv4("ordinary.example").await.unwrap();
        assert!(resolver.in_fake_ip_range(fake_ip));

        // Rule mode: restores hostname in Mapping mode without setting special_proxy.
        let mut rule_md = Metadata {
            dst_ip: Some(portal_ip),
            dst_port: 80,
            ..Default::default()
        };
        apply_captive_portal_bypass(
            &mut rule_md,
            portal_ip,
            resolver,
            meow_common::TunnelMode::Rule,
            &policy,
        );
        assert_eq!(rule_md.host, "wiportal.wiwide.com");
        assert_eq!(rule_md.dns_mode, meow_common::DnsMode::Mapping);
        assert!(rule_md.special_proxy().is_empty());

        // Global mode: custom rules also force DIRECT so portal auth works under Global mode.
        let mut global_md = Metadata {
            dst_ip: Some(custom_ip),
            dst_port: 80,
            ..Default::default()
        };
        apply_captive_portal_bypass(
            &mut global_md,
            custom_ip,
            resolver,
            meow_common::TunnelMode::Global,
            &policy,
        );
        assert_eq!(global_md.host, "auth.custom-hotel.cn");
        assert_eq!(global_md.dns_mode, meow_common::DnsMode::Mapping);
        assert_eq!(global_md.special_proxy(), "DIRECT");

        // Raw gateway IP (no reverse_lookup entry): untouched in Rule mode (rules handle DIRECT),
        // forced DIRECT in Global mode for both built-in 1.2.3.4/32 and custom CIDRs.
        let mut raw_rule_md = Metadata {
            dst_ip: Some(gateway_ip),
            dst_port: 2060,
            ..Default::default()
        };
        apply_captive_portal_bypass(
            &mut raw_rule_md,
            gateway_ip,
            resolver,
            meow_common::TunnelMode::Rule,
            &policy,
        );
        assert!(raw_rule_md.host.is_empty());
        assert!(raw_rule_md.special_proxy().is_empty());

        for ip in [gateway_ip, custom_cidr_ip] {
            let mut raw_global_md = Metadata {
                dst_ip: Some(ip),
                dst_port: 2060,
                ..Default::default()
            };
            apply_captive_portal_bypass(
                &mut raw_global_md,
                ip,
                resolver,
                meow_common::TunnelMode::Global,
                &policy,
            );
            assert!(raw_global_md.host.is_empty());
            assert_eq!(raw_global_md.special_proxy(), "DIRECT", "must bypass {ip}");
        }

        // Fake-IPs never match IP-CIDR bypass rules (their real target is the resolved domain).
        let mut fake_md = Metadata {
            dst_ip: Some(fake_ip),
            dst_port: 443,
            ..Default::default()
        };
        apply_captive_portal_bypass(
            &mut fake_md,
            fake_ip,
            resolver,
            meow_common::TunnelMode::Global,
            &policy,
        );
        assert!(fake_md.host.is_empty());
        assert!(fake_md.special_proxy().is_empty());

        // Disabled policy leaves built-in captive-portal domains and gateway IPs untouched.
        for ip in [portal_ip, gateway_ip] {
            let mut disabled_md = Metadata {
                dst_ip: Some(ip),
                dst_port: 80,
                ..Default::default()
            };
            apply_captive_portal_bypass(
                &mut disabled_md,
                ip,
                resolver,
                meow_common::TunnelMode::Global,
                &crate::engine::CaptivePortalPolicy::disabled(),
            );
            assert!(disabled_md.host.is_empty());
            assert!(disabled_md.special_proxy().is_empty());
        }

        // Non-portal hosts are left completely untouched.
        let mut other_md = Metadata {
            dst_ip: Some(other_ip),
            dst_port: 443,
            ..Default::default()
        };
        apply_captive_portal_bypass(
            &mut other_md,
            other_ip,
            resolver,
            meow_common::TunnelMode::Global,
            &policy,
        );
        assert!(other_md.host.is_empty());
        assert!(other_md.special_proxy().is_empty());
    }
}

#[cfg(test)]
#[path = "tun2socks_tests.rs"]
mod regression_tests;
