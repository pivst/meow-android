use super::*;
use crate::engine::DnsUpstreams;
use crate::test_support::{start, SERIAL};
use meow_api::routes::CONFIG_MUTATION;
use meow_common::TunnelMode::{Direct, Rule};

fn id() -> u64 {
    ENGINE.lock().as_ref().unwrap().session_id
}

fn enter(session: u64, observed: u64) -> bool {
    apply_wifi(
        session,
        observed,
        Direct,
        41,
        vec!["192.0.2.53:53".parse().unwrap()],
    )
}

#[test]
fn leave_beats_lane_and_fifo() {
    let _serial = SERIAL.lock();
    let rt = get_runtime();
    let local = rt.block_on(test_support::txt_nameserver());
    let _running = start(
        &format!("dns: {{nameserver: ['udp://{local}']}}\nrules: ['IP-CIDR,127.0.0.1/32,DIRECT','MATCH,REJECT']"),
        DnsUpstreams::Profile,
        "fast-leave",
    );
    let session = id();
    let tunnel = engine::tunnel().unwrap();
    let base = tunnel.resolver();
    assert!(enter(session, 0));
    assert!(!Arc::ptr_eq(&base, &tunnel.resolver()));
    let lane = CONFIG_MUTATION.try_lock().unwrap();
    let pending = tunnel.inner().udp_flush_watch();
    // With the FIFO still holding its old entry and the writer stalled,
    // no queued repair can have run.
    let (release, fifo) = std::sync::mpsc::sync_channel(0);
    let queued = std::thread::spawn(move || enter(session, fifo.recv().unwrap()));
    let next = leave_wifi(session, Rule, true);
    assert_eq!(tunnel.mode(), Rule);
    assert_eq!(
        ENGINE
            .lock()
            .as_ref()
            .unwrap()
            .raw_config
            .read()
            .mode
            .as_deref(),
        Some("rule")
    );
    assert!(pending.is_flushed());
    assert!(Arc::ptr_eq(&base, &tunnel.resolver()));
    let query = test_support::dns_query("base.invalid", 16);
    let answer = rt
        .block_on(meow_dns::DnsServer::handle_query(
            &query,
            &tunnel.resolver(),
        ))
        .unwrap();
    assert!(test_support::from_the_profile_nameserver(&answer));
    for (ip, name) in [("192.0.2.1", "REJECT"), ("127.0.0.1", "DIRECT")] {
        let meta = meow_common::Metadata {
            dst_ip: Some(ip.parse().unwrap()),
            dst_port: 443,
            ..Default::default()
        };
        let route = get_runtime()
            .block_on(tunnel.inner().resolve_proxy(&meta))
            .unwrap();
        assert_eq!(route.adapter.name(), name);
    }
    assert!(!system_dns::deliver(
        session,
        0,
        &["192.0.2.53".into()],
        false
    ));
    release.send(0).unwrap();
    drop(lane);
    assert!(!queued.join().unwrap());
    assert!(apply_wifi(session, next, Rule, 0, vec![]));
}

#[test]
fn pending_aba_and_stop() {
    let _serial = SERIAL.lock();
    let running = start("rules: ['MATCH,REJECT']", DnsUpstreams::Builtin, "pending");
    let session = id();
    let tunnel = engine::tunnel().unwrap();
    assert!(enter(session, 0));
    let first = leave_wifi(session, Rule, true);
    let pending = tunnel.inner().udp_flush_watch();
    let next = leave_wifi(session, Rule, false);
    assert!(!pending.is_flushed());
    assert!(!enter(session, first));
    assert!(!enter(session, 0));
    assert!(enter(session, next));
    let stable = tunnel.inner().udp_flush_watch();
    assert!(enter(session, next));
    assert!(!stable.is_flushed());
    let lane = CONFIG_MUTATION.try_lock().unwrap();
    leave_wifi(session, Rule, false);
    drop(running);
    drop(lane);
    let _new = start("rules: ['MATCH,REJECT']", DnsUpstreams::Builtin, "restart");
    assert!(!enter(session, 0));
    assert_eq!(leave_wifi(session, Direct, true), 0);
    assert_eq!(engine::tunnel().unwrap().mode(), Rule);
}

#[test]
fn dashboard_put_leave_relay_patch_repair() {
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    let _serial = SERIAL.lock();
    let _running = start(
        "rules: ['MATCH,REJECT']",
        DnsUpstreams::Builtin,
        "dashboard",
    );
    let session = id();
    let tunnel = engine::tunnel().unwrap();
    let raw = ENGINE.lock().as_ref().unwrap().raw_config.clone();
    let commit = |mode: TunnelMode| {
        let mut config = raw.write();
        config.mode = Some(mode.to_string());
        tunnel.set_mode(mode);
    };
    assert!(enter(session, 0));
    // Stop the PUT just before mode publication, holding the real mutation lane.
    let put = CONFIG_MUTATION.try_lock().unwrap();
    let next = leave_wifi(session, Rule, true);
    assert_eq!(tunnel.mode(), Rule);
    commit(Direct);
    drop(put);
    let rt = get_runtime();
    let (app, mut server, relay) = rt.block_on(async {
        let inbound = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut app = TcpStream::connect(inbound.local_addr().unwrap())
            .await
            .unwrap();
        let (client, _) = inbound.accept().await.unwrap();
        let destination = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dst = destination.local_addr().unwrap();
        let metadata = meow_common::Metadata {
            dst_ip: Some(dst.ip()),
            dst_port: dst.port(),
            ..Default::default()
        };
        let inner = tunnel.inner().clone();
        let relay = tokio::spawn(async move {
            meow_tunnel::tcp::handle_tcp(&inner, Box::new(client), metadata).await
        });
        app.write_all(b"probe").await.unwrap();
        let (mut server, _) = tokio::time::timeout(Duration::from_secs(5), destination.accept())
            .await
            .unwrap()
            .unwrap();
        let mut buf = [0; 5];
        server.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"probe");
        (app, server, relay)
    });
    let patch = CONFIG_MUTATION.try_lock().unwrap();
    commit(Rule);
    drop(patch);
    // A stale repair must not consume the force bit.
    assert!(!enter(session, 0));
    assert_eq!(tunnel.statistics().active_connection_count(), 1);
    assert!(apply_wifi(session, next, Rule, 0, vec![]));
    assert_eq!(tunnel.statistics().active_connection_count(), 0);
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), relay)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(server.read(&mut [0; 1]).await.unwrap(), 0);
    });
    drop(app);
    let stable = tunnel.inner().udp_flush_watch();
    assert!(apply_wifi(session, next, Rule, 0, vec![]));
    assert!(!stable.is_flushed());
}

#[test]
fn pin_every_attempt() {
    use std::cell::RefCell;
    use std::io;
    let _serial = SERIAL.lock();
    let _running = start(
        "dns: {nameserver: [127.0.0.1]}\nrules: ['MATCH,REJECT']",
        DnsUpstreams::Profile,
        "pin",
    );
    let session = id();
    let events = RefCell::new(Vec::new());
    let dial = |fd: i32, fail: &str| {
        protect::protect_and_bind(
            fd,
            |socket| {
                events.borrow_mut().push((socket, 0));
                if fail == "protect" {
                    Err(io::Error::other("protect"))
                } else {
                    Ok(())
                }
            },
            |network, socket| {
                events.borrow_mut().push((socket, network));
                if fail == "bind" {
                    Err(io::Error::other("bind"))
                } else {
                    Ok(())
                }
            },
        )
    };
    // Default Direct, then a rule at equal mode with no DNS handle (API 28).
    assert!(apply_pinned(session, 0, Direct, 0, 0, Vec::new));
    dial(1, "").unwrap();
    let tunnel = engine::tunnel().unwrap();
    let before = tunnel.inner().udp_flush_watch();
    assert!(apply_pinned(session, 0, Direct, 41, 0, Vec::new));
    assert!(dial(2, "protect").is_err());
    assert!(dial(3, "bind").is_err());
    assert!(before.is_flushed());
    dial(4, "").unwrap();
    // Waiting for servers. A profile rebuild must not reset the binding.
    assert!(apply_pinned(session, 0, Direct, 41, 41, Vec::new));
    live_dns::switch(DnsUpstreams::Builtin).unwrap();
    dial(5, "").unwrap();
    assert!(apply_pinned(session, 0, Direct, 41, 41, || vec![
        "192.0.2.53:53".parse().unwrap()
    ]));
    live_dns::switch(DnsUpstreams::Profile).unwrap();
    dial(6, "").unwrap();
    let pending = tunnel.inner().udp_flush_watch();
    let next = leave_wifi(session, Direct, true);
    assert!(pending.is_flushed());
    assert!(!apply_pinned(session, 0, Direct, 41, 0, Vec::new));
    dial(7, "").unwrap();
    assert!(apply_pinned(session, next, Direct, 52, 0, Vec::new));
    dial(8, "").unwrap();
    assert!(apply_pinned(session, next, Rule, 0, 0, Vec::new));
    dial(9, "").unwrap();
    assert_eq!(
        *events.borrow(),
        [
            (1, 0),
            (2, 0),
            (3, 0),
            (3, 41),
            (4, 0),
            (4, 41),
            (5, 0),
            (5, 41),
            (6, 0),
            (6, 41),
            (7, 0),
            (8, 0),
            (8, 52),
            (9, 0)
        ]
    );
}

thread_local! {
    static STEP: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn checkpoint() {
    STEP.with_borrow(|step| {
        if let Some(step) = step {
            step();
        }
    });
}

#[test]
fn handover_blocks_dials_and_retires_pool_users_before_unpin() {
    use std::sync::mpsc::sync_channel;
    use std::time::Duration;
    let _serial = SERIAL.lock();
    let _running = start("rules: ['MATCH,DIRECT']", DnsUpstreams::Builtin, "handover");
    let session = id();
    let tunnel = engine::tunnel().unwrap();
    assert!(enter(session, 0));
    let inner = tunnel.inner();
    let track = || {
        inner
            .tcp_admission()
            .track(
                Default::default(),
                "MATCH".into(),
                "".into(),
                Default::default(),
            )
            .unwrap()
    };
    let dial = || {
        let mut handle = 0;
        protect::protect_and_bind(
            1,
            |_| Ok(()),
            |network, _| {
                handle = network;
                Ok(())
            },
        )
        .map(|_| handle)
        .ok()
    };
    let existing = track();
    assert_eq!(dial(), Some(41));
    let pending = inner.tcp_admission();
    let udp = inner.udp_flush_watch();
    let (pause, paused) = sync_channel(0);
    let (resume, resumed) = sync_channel(0);
    let wait = Duration::from_secs(10);
    let leaving = std::thread::spawn(move || {
        STEP.with_borrow_mut(|step| {
            *step = Some(Box::new(move || {
                pause.send(()).unwrap();
                resumed.recv_timeout(wait).unwrap();
            }))
        });
        leave_wifi(session, Rule, true)
    });
    // A user of an existing session gets no fresh socket protection call.
    paused.recv_timeout(wait).unwrap();
    let pool_user = track();
    let before_reset = dial();
    resume.send(()).unwrap();
    paused.recv_timeout(wait).unwrap();
    let after_reset = track();
    let refill = dial();
    let early_flush = udp.is_flushed();
    resume.send(()).unwrap();
    paused.recv_timeout(wait).unwrap();
    let before_unpin = dial();
    let next_udp = inner.udp_flush_watch();
    resume.send(()).unwrap();
    assert_eq!(leaving.join().unwrap(), 1);

    let live = tunnel.statistics().active_connection_count();
    assert_eq!(
        (live, before_reset, refill, before_unpin),
        (0, None, None, None)
    );
    for guard in [existing, pool_user, after_reset] {
        assert_eq!(
            get_runtime().block_on(guard.run_until_closed(async {})),
            None
        );
    }
    assert!(pending
        .track(
            Default::default(),
            "MATCH".into(),
            "".into(),
            Default::default()
        )
        .is_none());
    assert!(!early_flush && udp.is_flushed() && !next_udp.is_flushed());
    assert_eq!(tunnel.mode(), Rule);
    assert_eq!(dial(), Some(0));
}

#[test]
fn dashboard_owns_mode_after_disable_even_across_handover() {
    let _serial = SERIAL.lock();
    let _running = start("rules: ['MATCH,DIRECT']", DnsUpstreams::Builtin, "manual");
    let session = id();
    let tunnel = engine::tunnel().unwrap();
    let raw = ENGINE.lock().as_ref().unwrap().raw_config.clone();
    let dashboard = || {
        raw.write().mode = Some("global".into());
        tunnel.set_mode(TunnelMode::Global);
    };
    let keep = wifi_mode("").unwrap();
    assert_eq!(keep, None);
    assert!(wifi_mode("invalid").is_err());
    let tick = |stamp| apply_pinned(session, stamp, keep, 0, 0, Vec::new);
    assert!(enter(session, 0));
    let writer = CONFIG_MUTATION.try_lock().unwrap();
    let off = leave_wifi(session, Rule, false);
    dashboard();
    drop(writer);
    // The pending repair belongs to the disable, even with an empty mode.
    assert!(tick(off));
    assert_eq!(tunnel.mode(), Rule);
    dashboard();
    let old = tunnel.inner().udp_flush_watch();
    assert!(tick(off));
    assert_eq!(tunnel.mode(), TunnelMode::Global);
    assert!(!old.is_flushed());
    let writer = CONFIG_MUTATION.try_lock().unwrap();
    let moved = leave_wifi(session, keep, true);
    drop(writer);
    assert!(old.is_flushed());
    let fresh = tunnel.inner().udp_flush_watch();
    assert!(!tick(off));
    assert!(tick(moved));
    assert!(!fresh.is_flushed());
    assert_eq!(tunnel.mode(), TunnelMode::Global);
    assert_eq!(raw.read().mode.as_deref(), Some("global"));
    assert!(apply_wifi(session, moved, Direct, 0, vec![]));
    assert_eq!(tunnel.mode(), Direct);
}

#[test]
fn refresh_groups_only_after_the_replacement_network_arrives() {
    use std::time::Duration;

    let _serial = SERIAL.lock();
    let _running = start(
        "proxy-groups: [{name: auto, type: url-test, proxies: [REJECT], lazy: true, interval: 300, url: 'http://probe.invalid/'}]\nrules: ['MATCH,auto']",
        DnsUpstreams::Builtin,
        "handover-health",
    );
    let session = id();
    let tunnel = engine::tunnel().unwrap();
    let route = tunnel.route_snapshot();
    let group = &route.proxies["auto"];
    let probes = || route.proxies["REJECT"].health().delay_history().len();
    let settle =
        || get_runtime().block_on(async { tokio::time::sleep(Duration::from_millis(50)).await });
    group.unwrap_proxy(&Default::default(), true).unwrap();
    settle();
    assert_eq!(probes(), 1);
    assert!(enter(session, 0));
    let next = leave_wifi(session, Rule, true);
    assert!(!system_dns::deliver(session, 0, &[], true));
    system_dns::deliver(session, next, &["192.0.2.53".into()], false);
    settle();
    assert_eq!(probes(), 1);
    // A network can be available even when it advertises no DNS servers.
    assert!(system_dns::deliver(session, next, &[], true));
    settle();
    assert_eq!(probes(), 2);
    assert!(system_dns::deliver(
        session,
        next,
        &["192.0.2.53".into()],
        false
    ));
    settle();
    assert_eq!(probes(), 2);
}
