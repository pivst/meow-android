use super::*;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use tokio::time::timeout;

fn pair() -> (OwnedFd, OwnedFd) {
    let mut fds = [0; 2];
    assert_eq!(
        unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()) },
        0
    );
    for fd in fds {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        let size: libc::c_int = 4096;
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&size as *const libc::c_int).cast(),
                    std::mem::size_of_val(&size) as _,
                )
            },
            0
        );
    }
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

// Pipes give a real EAGAIN boundary on Linux and Darwin. Each 256-byte
// record is below POSIX PIPE_BUF, so a write is complete or uncommitted.
// Darwin AF_UNIX datagrams report ENOBUFS, not writable-fd backpressure.
fn pressure_pair() -> (OwnedFd, OwnedFd) {
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    for fd in fds {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
    }
    unsafe { (OwnedFd::from_raw_fd(fds[1]), OwnedFd::from_raw_fd(fds[0])) }
}

async fn recv(fd: &AsyncFd<RawFd>) -> Vec<u8> {
    let mut data = vec![0; 256];
    loop {
        let mut ready = fd.readable().await.unwrap();
        match ready.try_io(|fd| {
            let n = unsafe { libc::read(*fd.get_ref(), data.as_mut_ptr().cast(), data.len()) };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        }) {
            Ok(Ok(n)) => {
                data.truncate(n);
                return data;
            }
            Ok(Err(e)) => panic!("read: {e}"),
            Err(_) => {}
        }
    }
}

#[tokio::test]
async fn interrupted_tun_read_keeps_the_queued_packet_ready() {
    let (left, right) = pair();
    // SAFETY: left stays open and unchanged until after registration drops.
    let fd = unsafe { AsyncFd::register(left.as_raw_fd()).unwrap() };
    let packet = b"queued";
    // SAFETY: right is open and packet is valid for the entire write.
    let n = unsafe { libc::write(right.as_raw_fd(), packet.as_ptr().cast(), packet.len()) };
    assert_eq!(n, packet.len() as isize);
    {
        let mut ready = timeout(Duration::from_secs(1), fd.readable())
            .await
            .unwrap()
            .unwrap();
        // Inject an interrupt before the first read. No second packet will
        // arrive to generate another readable edge.
        assert!(
            finish_tun_read(
                &mut ready,
                Some(io::ErrorKind::Interrupted.into()),
                &mut IoFailures::default(),
                &AtomicU64::new(0)
            )
            .await
        );
    }
    let data = timeout(Duration::from_secs(1), recv(&fd)).await.unwrap();
    assert_eq!(data, packet);
}

#[tokio::test]
async fn blocked_writer_bounds_producers_and_resumes_whole_packets_once() {
    let (left, right) = pressure_pair();
    // SAFETY: left owns the unchanged open fd until after the writer joins.
    let fd = Arc::new(unsafe { AsyncFd::register(left.as_raw_fd()).unwrap() });
    // SAFETY: right outlives this registration; neither value changes its fd.
    let peer = unsafe { AsyncFd::register(right.as_raw_fd()).unwrap() };
    let (tx, rx) = mpsc::channel(8);
    let sent = Arc::new(AtomicU64::new(0));
    let writer = tokio::spawn(write_tun(fd, rx));
    let count = Arc::clone(&sent);
    let producer = tokio::spawn(async move {
        for index in 0..512usize {
            tx.send(vec![(index % 251) as u8; 256]).await.unwrap();
            count.fetch_add(1, Ordering::Relaxed);
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        sent.load(Ordering::Relaxed) < 512,
        "queue failed to backpressure producer"
    );
    timeout(Duration::from_secs(3), async {
        for index in 0..512usize {
            assert_eq!(recv(&peer).await, vec![(index % 251) as u8; 256]);
        }
        producer.await.unwrap();
        writer.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn aborting_a_blocked_writer_releases_waiting_producer() {
    let (left, _right) = pressure_pair();
    // SAFETY: left owns the unchanged open fd until after the writer joins.
    let fd = Arc::new(unsafe { AsyncFd::register(left.as_raw_fd()).unwrap() });
    let (tx, rx) = mpsc::channel(8);
    let writer = tokio::spawn(write_tun(fd, rx));
    let producer = tokio::spawn(async move {
        loop {
            if tx.send(vec![7; 256]).await.is_err() {
                break;
            }
        }
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!writer.is_finished());
    writer.abort();
    assert!(writer.await.unwrap_err().is_cancelled());
    timeout(Duration::from_secs(1), producer)
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn runtime_stop_retains_join_and_invalid_start_does_not_claim_generation() {
    let _serial = crate::test_support::SERIAL.lock();
    assert!(start(-1, 0).is_err());
    let (left, _peer) = pair();
    start(left.as_raw_fd(), 0).unwrap();
    {
        let _runtime = crate::get_runtime().enter();
        stop();
        assert!(
            TUN2SOCKS_TASK.lock().is_some(),
            "runtime stop detached the generation"
        );
    }
    stop();
    assert!(TUN2SOCKS_TASK.lock().is_none());
    assert!(!TUN2SOCKS_ACTIVE.load(Ordering::SeqCst));
    // Reuse the same host fd after fully joined teardown.
    start(left.as_raw_fd(), 0).unwrap();
    stop();
    assert!(!TUN2SOCKS_ACTIVE.load(Ordering::SeqCst));
}

#[test]
fn repeated_stop_joins_the_shared_core_before_next_generation() {
    let _serial = crate::test_support::SERIAL.lock();
    for _ in 0..30 {
        let (left, _peer) = pair();
        start(left.as_raw_fd(), 0).unwrap();
        // Covers stopping before startup has had a chance to await fd readiness.
        let before = std::time::Instant::now();
        stop();
        assert!(before.elapsed() < Duration::from_secs(2));
        assert!(!TUN2SOCKS_ACTIVE.load(Ordering::SeqCst));
    }
}

#[test]
fn stop_joins_even_while_ingress_stays_readable() {
    let _serial = crate::test_support::SERIAL.lock();
    let (left, peer) = pair();
    start(left.as_raw_fd(), 0).unwrap();
    let finished = Arc::new(AtomicBool::new(false));
    let exit = Arc::clone(&finished);
    let producer = std::thread::spawn(move || {
        // Valid empty IPv4 UDP packets exercise the real stack ingress queue.
        let mut packet = [0u8; 28];
        packet[0] = 0x45;
        packet[2..4].copy_from_slice(&28u16.to_be_bytes());
        packet[8] = 64;
        packet[9] = 17;
        packet[12..16].copy_from_slice(&[172, 19, 0, 2]);
        packet[16..20].copy_from_slice(&[127, 0, 0, 1]);
        packet[20..22].copy_from_slice(&42000u16.to_be_bytes());
        packet[22..24].copy_from_slice(&19091u16.to_be_bytes());
        packet[24..26].copy_from_slice(&8u16.to_be_bytes());
        let mut sum = 0u32;
        for pair in packet[..20].as_chunks::<2>().0 {
            sum += u16::from_be_bytes([pair[0], pair[1]]) as u32;
        }
        while sum >> 16 != 0 {
            sum = (sum & 65535) + (sum >> 16);
        }
        packet[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !exit.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
            unsafe {
                libc::write(peer.as_raw_fd(), packet.as_ptr().cast(), packet.len());
            }
            std::thread::yield_now();
        }
    });
    std::thread::sleep(Duration::from_millis(50));
    let before = std::time::Instant::now();
    stop();
    finished.store(true, Ordering::Relaxed);
    producer.join().unwrap();
    assert!(before.elapsed() < Duration::from_secs(2));
    assert!(!TUN2SOCKS_ACTIVE.load(Ordering::SeqCst));
}

async fn injected_writes(
    count: u8,
    write: impl FnMut(RawFd, &[u8]) -> io::Result<usize>,
) -> (io::Result<()>, u64) {
    let (left, _peer) = pair();
    // SAFETY: left remains open until the writer returns.
    let fd = Arc::new(unsafe { AsyncFd::register(left.as_raw_fd()).unwrap() });
    let (tx, rx) = mpsc::channel(16);
    for i in 0..count {
        tx.try_send(vec![i; 2]).unwrap();
    }
    drop(tx);
    let drops = AtomicU64::new(0);
    let result = timeout(
        Duration::from_secs(2),
        write_tun_with(fd, rx, &drops, write),
    )
    .await
    .unwrap();
    (result, drops.load(Ordering::Relaxed))
}

const PACKET_ERRORS: &[i32] = &[libc::ENOMEM, libc::ENOBUFS, libc::EINVAL, libc::EMSGSIZE];
const FATAL_ERRORS: &[i32] = &[
    libc::EBADF,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    libc::EBADFD,
    libc::EIO,
    libc::EFAULT,
    libc::EBUSY,
    libc::EPIPE,
    libc::ENODEV,
    libc::EPERM,
];

#[tokio::test]
async fn tun_io_packet_errors_discard_only_the_failed_write() {
    for &errno in PACKET_ERRORS {
        let mut seen = vec![];
        let (result, drops) = injected_writes(3, |_, packet| {
            seen.push(packet[0]);
            if packet[0] == 1 {
                Err(io::Error::from_raw_os_error(errno))
            } else {
                Ok(packet.len())
            }
        })
        .await;
        result.unwrap();
        assert_eq!(seen, [0, 1, 2]);
        assert_eq!(drops, 1);
    }
}

#[tokio::test]
async fn tun_io_interrupt_retries_whole_write() {
    let mut seen = vec![];
    let (result, drops) = injected_writes(2, |_, packet| {
        seen.push(packet.to_vec());
        if seen.len() == 1 {
            Err(io::Error::from_raw_os_error(libc::EINTR))
        } else {
            Ok(packet.len())
        }
    })
    .await;
    result.unwrap();
    assert_eq!(seen, [vec![0, 0], vec![0, 0], vec![1, 1]]);
    assert_eq!(drops, 0);
}

#[tokio::test]
async fn tun_io_terminal_and_short_writes_do_not_advance_or_retry() {
    for &errno in FATAL_ERRORS.iter().chain(&[0]) {
        let mut calls = 0;
        let (result, drops) = injected_writes(2, |_, _| {
            calls += 1;
            if errno == 0 {
                Ok(1)
            } else {
                Err(io::Error::from_raw_os_error(errno))
            }
        })
        .await;
        let err = result.unwrap_err();
        if errno == 0 {
            assert_eq!(err.kind(), io::ErrorKind::WriteZero);
        } else {
            assert_eq!(err.raw_os_error(), Some(errno));
        }
        assert_eq!((calls, drops), (1, 0));
    }
}

#[tokio::test]
async fn tun_io_persistent_errors_back_off_even_with_a_ready_fd() {
    for errno in [libc::EINTR, libc::ENOBUFS, libc::EINVAL] {
        let start = std::time::Instant::now();
        let mut attempts = 0;
        let (result, drops) = injected_writes(8, |_, packet| {
            attempts += 1;
            if attempts <= 7 {
                Err(io::Error::from_raw_os_error(errno))
            } else {
                Ok(packet.len())
            }
        })
        .await;
        result.unwrap();
        assert!(start.elapsed() >= Duration::from_millis(60));
        assert_eq!(drops, if errno == libc::EINTR { 0 } else { 7 });
    }
}

#[tokio::test]
async fn tun_io_read_errors_keep_the_edge_until_drained_or_terminal() {
    let (left, peer) = pair();
    // SAFETY: left remains open until the registration drops.
    let fd = unsafe { AsyncFd::register(left.as_raw_fd()).unwrap() };
    let packet = [1u8];
    // SAFETY: peer is open and packet valid for the entire write.
    assert_eq!(
        unsafe { libc::write(peer.as_raw_fd(), packet.as_ptr().cast(), 1) },
        1
    );
    let drops = AtomicU64::new(0);
    let mut failures = IoFailures::default();
    for &errno in PACKET_ERRORS {
        let mut ready = timeout(Duration::from_secs(1), fd.readable())
            .await
            .unwrap()
            .unwrap();
        assert!(
            finish_tun_read(
                &mut ready,
                Some(io::Error::from_raw_os_error(errno)),
                &mut failures,
                &drops
            )
            .await
        );
    }
    assert_eq!(
        timeout(Duration::from_secs(1), recv(&fd)).await.unwrap(),
        packet
    );
    let mut ready = fd.readable().await.unwrap();
    for error in FATAL_ERRORS
        .iter()
        .map(|&e| Some(io::Error::from_raw_os_error(e)))
        .chain([None])
    {
        assert!(!finish_tun_read(&mut ready, error, &mut failures, &drops).await);
    }
    assert!(
        finish_tun_read(
            &mut ready,
            Some(io::Error::from_raw_os_error(libc::EAGAIN)),
            &mut failures,
            &drops
        )
        .await
    );
    assert_eq!(drops.load(Ordering::Relaxed), PACKET_ERRORS.len() as u64);
    drop(ready);
    assert!(timeout(Duration::from_millis(30), fd.readable())
        .await
        .is_err());
}
