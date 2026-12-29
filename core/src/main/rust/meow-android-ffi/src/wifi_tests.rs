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
    assert!(!system_dns::deliver(session, 0, &["192.0.2.53".into()]));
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
