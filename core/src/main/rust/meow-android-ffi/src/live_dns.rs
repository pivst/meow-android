//! Settings' "Built-in DNS" switch, applied to the running engine without a
//! restart.
//!
//! Only the resolver is rebuilt, the way meow-api's own config commits
//! rebuild it (`reconcile_dns_config`, then `install_resolver_everywhere`)
//! and inside the same `CONFIG_MUTATION` lane, so a switch cannot interleave
//! with an API commit. Routing, selector picks and open connections stay as
//! they are. The new resolver keeps the old one's fake-IP pool, so a fake IP
//! an app still holds names the same host, and its IP → host table, so a
//! flow to an address answered before the switch still matches domain rules.

use crate::engine::{self, CaptivePortalPolicy, DnsUpstreams};
use anyhow::{anyhow, Context, Result};
use meow_api::routes::DnsServerHandle;
use meow_common::DnsMode;
use meow_config::raw::{RawConfig, RawDns};
use meow_config::rule_provider::RuleProvider;
use meow_config::DnsConfig;
use meow_dns::{DnsClient, Resolver, ResolverGen};
use meow_tunnel::Tunnel;
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

/// What a switch rebuilds from, for the life of one engine start.
pub(crate) struct LiveDns {
    /// The profile's own `dns:` block, as read at start.
    profile_dns: Option<serde_yaml::Value>,
    /// The file the config loaded from (`engine::sibling_stripped_path`).
    config_path: Option<String>,
    /// What the engine runs on now.
    upstreams: Mutex<DnsUpstreams>,
    wifi: Mutex<Option<WifiDns>>,
    /// Captive-portal bypass configuration for this engine session.
    captive_portal: Arc<CaptivePortalPolicy>,
    /// The API's copy of the running config. Its `dns:` follows each switch:
    /// GET /configs reports it, and later API commits compare against it.
    raw_config: Arc<RwLock<RawConfig>>,
    rule_providers: Arc<RwLock<HashMap<String, Arc<RuleProvider>>>>,
    dns_server: Arc<RwLock<Option<DnsServerHandle>>>,
}

struct WifiDns {
    network: u64,
    servers: Vec<SocketAddr>,
    profile: ResolverGen,
    resolver: Arc<Resolver>,
}

impl WifiDns {
    fn new(network: u64, servers: Vec<SocketAddr>, profile: ResolverGen) -> Self {
        let client = Arc::new(DnsClient::system_with_nameservers(
            servers.clone(),
            crate::protect::wifi_socket_factory(network),
        ));
        let mut resolver = Resolver::with_nameserver(Arc::clone(&client), DnsMode::Mapping, true);
        resolver.set_infrastructure_resolver(Arc::clone(&profile.resolver));
        let mut direct =
            Resolver::with_nameserver(client, DnsMode::Normal, profile.resolver.ipv6_enabled());
        direct.set_infrastructure_resolver(Arc::clone(
            profile
                .resolver
                .direct_resolver()
                .unwrap_or(&profile.resolver),
        ));
        resolver.set_direct_resolver(Arc::new(direct));
        // Recognize addresses an app still holds from the profile without
        // answering new requests from its fake-IP pool or forward cache.
        if let Some(pool) = profile
            .resolver
            .fake_ip_v4_net()
            .and_then(|prefix| profile.resolver.fakeip_pool_over(prefix))
        {
            resolver.set_fakeip_v4(pool);
        }
        if let Some(pool) = profile
            .resolver
            .fake_ip_v6_net()
            .and_then(|prefix| profile.resolver.fakeip_pool_over(prefix))
        {
            resolver.set_fakeip_v6(pool);
        }
        resolver.restore_reverse_cache(profile.resolver.reverse_cache_snapshot());
        Self {
            network,
            servers,
            profile,
            resolver: Arc::new(resolver),
        }
    }

    fn publish(&self, tunnel: &Tunnel) {
        // Match install_resolver_everywhere without briefly exposing profile
        // DNS in the TUN slot. Only the host hook uses the profile directly.
        publish_scoped(tunnel, Arc::clone(&self.resolver), true);
    }
}

fn publish_scoped(tunnel: &Tunnel, next: Arc<Resolver>, enabled: bool) {
    let previous = tunnel.resolver();
    next.activate_fake_ip_persistence();
    tunnel.set_resolver(Arc::clone(&next), enabled);
    previous.retire_replaced_fake_ip(Some(&next));
}

impl LiveDns {
    pub(crate) fn new(
        profile_dns: Option<serde_yaml::Value>,
        config_path: Option<String>,
        upstreams: DnsUpstreams,
        captive_portal: Arc<CaptivePortalPolicy>,
        raw_config: Arc<RwLock<RawConfig>>,
        rule_providers: Arc<RwLock<HashMap<String, Arc<RuleProvider>>>>,
        dns_server: Arc<RwLock<Option<DnsServerHandle>>>,
    ) -> Self {
        Self {
            profile_dns,
            config_path,
            upstreams: Mutex::new(upstreams),
            wifi: Mutex::new(None),
            captive_portal,
            raw_config,
            rule_providers,
            dns_server,
        }
    }

    /// The tunnel slot can change on a live switch. During a Wi-Fi
    /// override the profile is still used for infrastructure lookups.
    pub(crate) fn clear_forward_caches(&self, tunnel: &Tunnel) {
        fn clear(resolver: &Resolver) {
            // clear_cache also clears reverse entries and the DIRECT child.
            // Keep routes for addresses already returned to applications.
            let reverse = resolver.reverse_cache_snapshot();
            let direct = resolver
                .direct_resolver()
                .map(|r| (r, r.reverse_cache_snapshot()));
            resolver.clear_cache();
            resolver.restore_reverse_cache(reverse);
            if let Some((resolver, entries)) = direct {
                resolver.restore_reverse_cache(entries);
            }
        }
        let wifi = self.wifi.lock();
        clear(&tunnel.resolver());
        if let Some(active) = wifi.as_ref() {
            clear(&active.profile.resolver);
        }
    }

    pub(crate) fn wifi_active(&self) -> bool {
        self.wifi.lock().is_some()
    }

    /// Publish TUN and DIRECT DNS together, leaving the profile host resolver
    /// installed for proxy endpoints and retaining its resolver for restoration.
    pub(crate) fn set_wifi(&self, tunnel: &Tunnel, target: Option<(u64, Vec<SocketAddr>)>) {
        let mut wifi = self.wifi.lock();
        let slot = tunnel.resolver_slot();
        let current = {
            let snapshot = slot.read();
            ResolverGen {
                resolver: Arc::clone(&snapshot.resolver),
                enabled: snapshot.enabled,
            }
        };
        let previous = wifi
            .take()
            .filter(|active| Arc::ptr_eq(&active.resolver, &current.resolver));
        match (previous, target) {
            (Some(active), Some((network, servers)))
                if active.network == network && active.servers == servers =>
            {
                *wifi = Some(active);
            }
            (previous, Some((network, servers))) => {
                let profile = previous.map_or(current, |active| {
                    active
                        .profile
                        .resolver
                        .restore_reverse_cache(active.resolver.reverse_cache_snapshot());
                    active.profile
                });
                let active = WifiDns::new(network, servers, profile);
                active.publish(tunnel);
                *wifi = Some(active);
            }
            (Some(active), None) => {
                active
                    .profile
                    .resolver
                    .restore_reverse_cache(active.resolver.reverse_cache_snapshot());
                publish_scoped(tunnel, active.profile.resolver, active.profile.enabled)
            }
            (None, None) => {}
        }
    }

    /// The running config with the `dns:` section `upstreams` asks for, or
    /// `None` when the engine already runs on them.
    fn candidate(&self, upstreams: DnsUpstreams) -> Result<Option<RawConfig>> {
        if *self.upstreams.lock() == upstreams {
            return Ok(None);
        }
        let mut block = serde_yaml::Value::Mapping(engine::engine_dns_block(
            self.profile_dns.clone(),
            upstreams,
            &self.captive_portal,
        ));
        block.apply_merge().context("expanding the dns block")?;
        let mut dns: RawDns = serde_yaml::from_value(block).context("parsing the dns block")?;
        let mut candidate = self.raw_config.read().clone();
        // The fake-IP store stays the one this start opened, even though
        // `Builtin` drops the profile's `store-fake-ip`: a new store would
        // strand the fake IPs apps still hold and hand them out to other
        // hosts.
        dns.store_fake_ip = candidate.dns.as_ref().and_then(|d| d.store_fake_ip);
        candidate.dns = Some(dns);
        Ok(Some(candidate))
    }

    /// The resolver `candidate` describes; `None` when it would be the same
    /// as the running one. Called inside the `CONFIG_MUTATION` lane.
    async fn rebuild(&self, tunnel: &Tunnel, candidate: &RawConfig) -> Result<Option<DnsConfig>> {
        let route = tunnel.route_snapshot();
        let rule_providers = self.rule_providers.read().clone();
        let profile = self
            .wifi
            .lock()
            .as_ref()
            .filter(|active| Arc::ptr_eq(&active.resolver, &tunnel.resolver()))
            .map_or_else(
                || tunnel.resolver(),
                |active| Arc::clone(&active.profile.resolver),
            );
        // Let tests suspend after capturing the profile but before building.
        #[cfg(test)]
        tokio::task::yield_now().await;
        meow_api::routes::reconcile_dns_config(
            &self.raw_config,
            candidate,
            self.config_path.as_deref(),
            &route.proxies,
            Some(&rule_providers),
            None,
            Some(profile),
            Some(&route.dialer_registry),
        )
        .await
        .map_err(|(_, e)| anyhow!(e))
    }

    /// Puts `dns` (when there is a new resolver) and `candidate`'s `dns:`
    /// section in place. Called inside the `CONFIG_MUTATION` lane, with
    /// `ENGINE` held by the caller so a stop cannot interleave.
    fn publish(
        &self,
        tunnel: &Tunnel,
        dns: Option<&DnsConfig>,
        candidate: RawConfig,
        upstreams: DnsUpstreams,
    ) {
        if let Some(dns) = dns {
            let mut wifi = self.wifi.lock();
            let current = tunnel.resolver();
            if let Some(active) = wifi
                .take()
                .filter(|active| Arc::ptr_eq(&active.resolver, &current))
            {
                dns.resolver
                    .restore_reverse_cache(active.profile.resolver.reverse_cache_snapshot());
                dns.resolver.activate_fake_ip_persistence();
                meow_common::set_host_resolver(Arc::new(
                    meow_dns::ResolverHostHook::new_with_proxy_resolver(
                        Arc::clone(&dns.resolver),
                        dns.proxy_resolver.clone(),
                    ),
                ));
                let replacement = WifiDns::new(
                    active.network,
                    active.servers,
                    ResolverGen {
                        resolver: Arc::clone(&dns.resolver),
                        enabled: dns.enabled,
                    },
                );
                replacement
                    .resolver
                    .restore_reverse_cache(current.reverse_cache_snapshot());
                replacement.publish(tunnel);
                *wifi = Some(replacement);
            } else {
                dns.resolver
                    .restore_reverse_cache(current.reverse_cache_snapshot());
                meow_api::routes::install_resolver_everywhere(tunnel, &self.dns_server, dns);
            }
            meow_api::routes::publish_respect_rules(dns, tunnel);
        }
        self.raw_config.write().dns = candidate.dns;
        *self.upstreams.lock() = upstreams;
    }
}

/// Puts the running engine on `upstreams`. Does nothing when it already runs
/// on them or no engine runs: a start reads the switch itself. On an error
/// the engine keeps the DNS it had.
pub(crate) fn switch(upstreams: DnsUpstreams) -> Result<()> {
    crate::block_on_worker(async move {
        let _lane = meow_api::routes::CONFIG_MUTATION.lock().await;
        let running = crate::ENGINE
            .lock()
            .as_ref()
            .map(|s| (s.tunnel.clone(), Arc::clone(&s.live_dns)));
        let Some((tunnel, live)) = running else {
            return Ok(());
        };
        let Some(candidate) = live.candidate(upstreams)? else {
            return Ok(());
        };
        let dns = live.rebuild(&tunnel, &candidate).await?;
        let engine = crate::ENGINE.lock();
        // Stopped, and maybe started again, while the resolver was building:
        // it belongs to an engine that is gone.
        if !engine
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(&s.live_dns, &live))
        {
            return Ok(());
        }
        live.publish(&tunnel, dns.as_ref(), candidate, upstreams);
        tracing::info!("dns: switched to the {upstreams:?} upstreams");
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        dns_query, from_the_profile_nameserver, start, txt_nameserver, SERIAL,
    };
    use std::net::IpAddr;
    use std::time::Duration;

    // Keep an outstanding reader across stop. A restart must see the last
    // answer even before the file store's debounce timer would have fired.
    fn check_persistence(name: &str, switch_dns: bool, wifi: bool) {
        let _serial = SERIAL.lock();
        let rt = crate::get_runtime();
        let _engine = start(
            "profile: {store-fake-ip: true}\ndns: {nameserver: [127.0.0.1]}\nrules: ['MATCH,DIRECT']\n",
            DnsUpstreams::Profile,
            name,
        );
        let profile = resolver();
        let fake = rt.block_on(profile.lookup_ipv4("pending.example")).unwrap();
        assert!(profile.is_fake_ip(fake));
        if wifi {
            let session = crate::ENGINE.lock().as_ref().unwrap().session_id;
            assert!(crate::apply_wifi(
                session,
                0,
                meow_common::TunnelMode::Direct,
                41,
                vec!["127.0.0.1:53".parse().unwrap()]
            ));
        }
        if switch_dns {
            let old = resolver();
            switch(DnsUpstreams::Builtin).unwrap();
            assert!(!Arc::ptr_eq(&old, &resolver()));
        }
        let active = resolver();
        assert_eq!(
            active.reverse_lookup(fake).as_deref(),
            Some("pending.example")
        );
        crate::stop_engine();
        assert_eq!(
            crate::start_engine(None, None, None, DnsUpstreams::Profile, false),
            0
        );
        assert_eq!(
            resolver().reverse_lookup(fake).as_deref(),
            Some("pending.example")
        );
        assert_eq!(rt.block_on(profile.lookup_ipv4("retired.example")), None);
    }

    #[test]
    fn persistent_fake_ip_at_stop() {
        check_persistence("persist-stop", false, false);
    }

    #[test]
    fn persistent_fake_ip_after_live_switch() {
        check_persistence("persist-live", true, false);
    }

    #[test]
    fn persistent_fake_ip_on_wifi() {
        check_persistence("persist-wifi", false, true);
    }

    #[test]
    fn persistent_fake_ip_after_live_switch_on_wifi() {
        check_persistence("persist-both", true, true);
    }

    fn resolver() -> Arc<meow_dns::Resolver> {
        engine::tunnel().unwrap().resolver()
    }

    fn nameservers() -> Option<Vec<String>> {
        let engine = crate::ENGINE.lock();
        let raw = engine.as_ref().unwrap().live_dns.raw_config.read();
        raw.dns.as_ref().and_then(|d| d.nameserver.clone())
    }

    /// Whether `resolver` answers a TXT query from the profile's nameserver.
    fn txt_from_the_profile(resolver: &meow_dns::Resolver) -> bool {
        let query = dns_query("meow-test.invalid", 16);
        let reply = crate::get_runtime()
            .block_on(meow_dns::DnsServer::handle_query(&query, resolver))
            .unwrap();
        from_the_profile_nameserver(&reply)
    }

    async fn address_server(last: u8) -> std::net::SocketAddr {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let mut question = [0u8; 512];
            while let Ok((size, peer)) = socket.recv_from(&mut question).await {
                let mut reply = question[..size].to_vec();
                reply[2] = 0x81;
                reply[3] = 0x80;
                if reply[size - 4..size - 2] == [0, 1] {
                    reply[7] = 1;
                    reply.extend_from_slice(&[
                        0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 192, 0, 2, last,
                    ]);
                }
                socket.send_to(&reply, peer).await.unwrap();
            }
        });
        address
    }

    #[test]
    fn rebuild_finishes_after_fast_leave() {
        let _serial = SERIAL.lock();
        for broken in [true, false] {
            let config = if broken {
                "dns: {nameserver-policy: {'rule-set:missing': udp://127.0.0.1:1}}"
            } else {
                "dns: {nameserver: [127.0.0.1]}"
            };
            let _engine = start(
                &format!("{config}\nrules: ['MATCH,REJECT']"),
                DnsUpstreams::Builtin,
                "rebuild",
            );
            let (id, live, tunnel) = {
                let engine = crate::ENGINE.lock();
                let s = engine.as_ref().unwrap();
                (s.session_id, s.live_dns.clone(), s.tunnel.clone())
            };
            let profile = resolver();
            assert!(crate::apply_wifi(
                id,
                0,
                meow_common::TunnelMode::Direct,
                41,
                vec!["192.0.2.53:53".parse().unwrap()]
            ));
            let lane = meow_api::routes::CONFIG_MUTATION.try_lock().unwrap();
            let target = DnsUpstreams::Profile;
            let candidate = live.candidate(target).unwrap().unwrap();
            let result = crate::get_runtime().block_on(async {
                let rebuilding = live.rebuild(&tunnel, &candidate);
                tokio::pin!(rebuilding);
                assert!(futures::poll!(&mut rebuilding).is_pending());
                crate::leave_wifi(id, meow_common::TunnelMode::Rule, false);
                assert!(Arc::ptr_eq(&profile, &resolver()));
                rebuilding.await
            });
            if broken {
                assert!(result.is_err());
            } else {
                let dns = result.unwrap().unwrap();
                let _guard = crate::ENGINE.lock();
                let _runtime = crate::get_runtime().enter();
                live.publish(&tunnel, Some(&dns), candidate, target);
                assert!(Arc::ptr_eq(&dns.resolver, &tunnel.resolver()));
            }
            assert!(!live.wifi_active());
            assert_eq!(tunnel.mode(), meow_common::TunnelMode::Rule);
            drop(lane);
        }
    }

    #[test]
    fn system_dns_invalidates_both_generations_and_keeps_routes_across_switches() {
        let _serial = SERIAL.lock();
        let rt = crate::get_runtime();
        let profile_server = rt.block_on(address_server(7));
        let wifi_server = rt.block_on(address_server(8));
        let yaml =
            format!("dns:\n  nameserver: ['udp://{profile_server}']\nrules: ['MATCH,DIRECT']\n");
        crate::system_dns::update(&["192.0.2.1".into()]);
        let engine = start(&yaml, DnsUpstreams::Profile, "system-dns");
        let session = crate::ENGINE.lock().as_ref().unwrap().session_id;
        let profile = resolver();
        let fake = rt.block_on(profile.lookup_ipv4("fake.test")).unwrap();
        assert!(profile.is_fake_ip(fake));
        let old = IpAddr::from([203, 0, 113, 1]);
        let portal = IpAddr::from([203, 0, 113, 2]);
        let ttl = Duration::from_secs(60);
        profile.preload_cache("profile.test", &[old], ttl);
        assert!(crate::apply_wifi(
            session,
            0,
            meow_common::TunnelMode::Direct,
            41,
            vec![wifi_server]
        ));
        let wifi = resolver();
        wifi.preload_cache("wiportal.wiwide.com", &[portal], ttl);
        let direct = wifi.direct_resolver().unwrap();
        direct.preload_cache("direct.test", &[old], ttl);
        assert!(!crate::system_dns::update(&["192.0.2.1".into()]));
        assert_eq!(
            rt.block_on(direct.resolve_ip("direct.test")).unwrap(),
            Some(old)
        );
        assert!(crate::system_dns::update(&["192.0.2.2".into()]));
        for (r, name, last) in [
            (&profile, "profile.test", 7),
            (&wifi, "wiportal.wiwide.com", 8),
            (direct, "direct.test", 8),
        ] {
            assert_eq!(
                rt.block_on(r.resolve_ip(name)).unwrap(),
                Some(IpAddr::from([192, 0, 2, last]))
            );
        }
        assert_eq!(profile.reverse_lookup(old).as_deref(), Some("profile.test"));
        assert_eq!(direct.reverse_lookup(old).as_deref(), Some("direct.test"));
        for next in [DnsUpstreams::Builtin, DnsUpstreams::Profile] {
            switch(next).unwrap();
            let active = resolver();
            assert_eq!(active.mode(), DnsMode::Mapping);
            assert_eq!(active.reverse_lookup(fake).as_deref(), Some("fake.test"));
            assert_eq!(
                active.reverse_lookup(portal).as_deref(),
                Some("wiportal.wiwide.com")
            );
            assert_eq!(
                rt.block_on(active.direct_resolver().unwrap().resolve_ip("wifi.test"))
                    .unwrap(),
                Some(IpAddr::from([192, 0, 2, 8]))
            );
        }
        assert!(crate::system_dns::update(&[]));
        assert!(crate::apply_wifi(
            session,
            0,
            meow_common::TunnelMode::Direct,
            0,
            vec![]
        ));
        let restored = resolver();
        assert_eq!(restored.reverse_lookup(fake).as_deref(), Some("fake.test"));
        assert_eq!(
            restored.reverse_lookup(portal).as_deref(),
            Some("wiportal.wiwide.com")
        );
        assert_eq!(
            rt.block_on(restored.resolve_ip("restored.test")).unwrap(),
            Some(IpAddr::from([192, 0, 2, 7]))
        );
        drop(engine);
        assert!(engine::active_captive_portal().is_none());
        let _next = start(&yaml, DnsUpstreams::Profile, "system-dns-next");
        assert!(!crate::apply_wifi(
            session,
            0,
            meow_common::TunnelMode::Direct,
            41,
            vec![wifi_server]
        ));
        assert_eq!(
            rt.block_on(resolver().resolve_ip("restart.test")).unwrap(),
            Some(IpAddr::from([192, 0, 2, 7]))
        );
    }

    #[test]
    fn wifi_generation_switches_direct_and_tcp_but_keeps_profile_bootstrap_and_cache() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let _serial = SERIAL.lock();
        let rt = crate::get_runtime();
        let profile_server = rt.block_on(address_server(7));
        let wifi_server = rt.block_on(address_server(8));
        let next_server = rt.block_on(address_server(9));
        let _engine = start(
            &format!("ipv6: true\ndns:\n  nameserver: ['udp://{profile_server}']\nrules: ['MATCH,DIRECT']\n"),
            DnsUpstreams::Profile,
            "wifi-generation",
        );
        let tunnel = engine::tunnel().unwrap();
        let session = crate::ENGINE.lock().as_ref().unwrap().session_id;
        let profile = tunnel.resolver();
        let cached = IpAddr::from([203, 0, 113, 8]);
        profile.preload_cache("cached.test", &[cached], Duration::from_secs(60));

        let (mut tcp, peer) = tokio::io::duplex(1024);
        let stream = rt.spawn(meow_dns::server::serve_tcp_stream(
            peer,
            tunnel.resolver_slot(),
            Arc::new(tokio::sync::Semaphore::new(1)),
        ));
        assert!(crate::apply_wifi(
            session,
            0,
            meow_common::TunnelMode::Direct,
            41,
            vec![wifi_server]
        ));
        assert!(!crate::apply_wifi(
            session + 1,
            0,
            meow_common::TunnelMode::Direct,
            42,
            vec![next_server]
        ));
        let wifi = tunnel.resolver();
        assert!(crate::apply_wifi(
            session,
            0,
            meow_common::TunnelMode::Direct,
            41,
            vec![wifi_server]
        ));
        assert!(Arc::ptr_eq(&wifi, &tunnel.resolver()));

        for (network, server, last) in [(41, wifi_server, 8), (42, next_server, 9)] {
            assert!(crate::apply_wifi(
                session,
                0,
                meow_common::TunnelMode::Direct,
                network,
                vec![server]
            ));
            rt.block_on(async {
                let active = tunnel.resolver();
                let direct = active.direct_resolver().unwrap();
                assert_eq!(
                    direct.resolve_ip("destination.test").await.unwrap(),
                    Some(IpAddr::from([192, 0, 2, last]))
                );
                let proxy = meow_common::resolve_host_all("cold-proxy.test", 443)
                    .await
                    .unwrap();
                assert_eq!(proxy, [std::net::SocketAddr::from(([192, 0, 2, 7], 443))]);

                let question = dns_query("app.test", 1);
                tcp.write_u16(u16::try_from(question.len()).unwrap())
                    .await
                    .unwrap();
                tcp.write_all(&question).await.unwrap();
                let len = tcp.read_u16().await.unwrap();
                let mut reply = vec![0; usize::from(len)];
                tcp.read_exact(&mut reply).await.unwrap();
                assert_eq!(&reply[reply.len() - 4..], &[192, 0, 2, last]);
            });
        }

        assert!(crate::apply_wifi(
            session,
            0,
            meow_common::TunnelMode::Direct,
            0,
            vec![]
        ));
        assert!(Arc::ptr_eq(&profile, &tunnel.resolver()));
        assert_eq!(
            rt.block_on(profile.resolve_ip("cached.test")).unwrap(),
            Some(cached)
        );
        drop(tcp);
        rt.block_on(stream).unwrap().unwrap();
    }

    #[test]
    fn mode_change_retires_udp_but_stale_and_repeated_commands_do_not() {
        use meow_common::{Metadata, Network, TunnelMode};
        let _serial = SERIAL.lock();
        let _engine = start(
            "mode: rule\nrules: ['MATCH,REJECT']\n",
            DnsUpstreams::Profile,
            "mode-switch",
        );
        let id = crate::ENGINE.lock().as_ref().unwrap().session_id;
        let tunnel = crate::engine::tunnel().unwrap();
        let inner = tunnel.inner();
        let remote = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let src = "172.19.0.2:5000".parse().unwrap();
        let dst = remote.local_addr().unwrap();
        let send = || {
            let meta = Metadata {
                network: Network::Udp,
                dst_ip: Some(dst.ip()),
                dst_port: dst.port(),
                ..Default::default()
            };
            crate::get_runtime().block_on(meow_tunnel::udp::handle_udp(inner, b"test", src, meta));
        };
        let switch = |session, mode| crate::apply_wifi(session, 0, mode, 0, vec![]);
        send();
        let old = inner.nat_table.get(&(src, dst)).unwrap().value().clone();
        assert_eq!(old.proxy_name.as_ref(), "REJECT");
        let pending = inner.udp_flush_watch();
        assert!(!switch(id + 1, TunnelMode::Direct));
        assert!(switch(id, TunnelMode::Rule));
        assert!(!pending.is_flushed());
        assert!(Arc::ptr_eq(
            &old,
            inner.nat_table.get(&(src, dst)).unwrap().value()
        ));

        assert!(switch(id, TunnelMode::Direct));
        assert!(
            inner.nat_table.is_empty(),
            "old route survived a mode change"
        );
        assert!(pending.is_flushed());
        send();
        remote
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buf = [0; 4];
        assert_eq!(remote.recv_from(&mut buf).unwrap().0, 4);
        assert_eq!(&buf, b"test");
        assert!(switch(id, TunnelMode::Rule));
        assert!(inner.nat_table.is_empty());
    }

    /// Off and on again with rule-routed profile DNS on a running engine: the queries move to the other
    /// upstreams, everything the tunnel and tun2socks resolve through moves
    /// with them, and the addresses answered before the switch still name
    /// their hosts: a real one, and a fake one also for a profile that
    /// persists its fake IPs, whose `store-fake-ip` the built-in block drops.
    #[test]
    fn the_switch_moves_a_running_engine_and_keeps_the_addresses_it_answered() {
        let _serial = SERIAL.lock();
        let rt = crate::get_runtime();
        let nameserver = rt.block_on(txt_nameserver());
        let engine = start(
            &format!(
                "dns:\n  store-fake-ip: true\n  respect-rules: true\n  proxy-server-nameserver: [127.0.0.1]\n  nameserver: [\"udp://{nameserver}\"]\n\
                 rules: ['MATCH,DIRECT']\n"
            ),
            DnsUpstreams::Profile,
            "live-dns",
        );

        let before = resolver();
        assert!(txt_from_the_profile(&before));
        let fake = rt
            .block_on(before.lookup_ipv4("a.example"))
            .expect("a fake IP");
        assert!(before.is_fake_ip(fake));
        let real = IpAddr::from([203, 0, 113, 7]);
        before.preload_cache("real.example", &[real], Duration::from_secs(60));

        switch(DnsUpstreams::Builtin).unwrap();
        let builtin = resolver();
        assert!(
            !Arc::ptr_eq(&builtin, &before),
            "the resolver was not rebuilt"
        );
        assert!(Arc::ptr_eq(&builtin, &engine::tunnel().unwrap().resolver()));
        assert_eq!(builtin.reverse_lookup(fake).as_deref(), Some("a.example"));
        assert_eq!(
            builtin.reverse_lookup(real).as_deref(),
            Some("real.example")
        );
        let builtin_pool = engine::BUILTIN_NAMESERVERS.iter().map(|ns| ns.to_string());
        assert_eq!(nameservers(), Some(builtin_pool.collect()));

        switch(DnsUpstreams::Profile).unwrap();
        let profile = resolver();
        assert!(!Arc::ptr_eq(&profile, &builtin));
        assert!(txt_from_the_profile(&profile));
        assert_eq!(profile.reverse_lookup(fake).as_deref(), Some("a.example"));
        assert_eq!(
            profile.reverse_lookup(real).as_deref(),
            Some("real.example")
        );
        assert_eq!(
            rt.block_on(profile.lookup_ipv4("a.example")),
            Some(fake),
            "the host got another fake IP"
        );
        assert_eq!(nameservers(), Some(vec![format!("udp://{nameserver}")]));

        // Already there: nothing is rebuilt.
        switch(DnsUpstreams::Profile).unwrap();
        assert!(Arc::ptr_eq(&resolver(), &profile));

        drop(engine);
        assert!(engine::tunnel().is_none());
        // With no engine there is nothing to switch.
        switch(DnsUpstreams::Builtin).unwrap();
    }

    /// A profile DNS block that does not build leaves the engine where it
    /// was, and still counts as not switched: turning the switch back on is
    /// a no-op, not a second rebuild.
    #[test]
    fn a_profile_dns_that_fails_keeps_the_running_one() {
        let _serial = SERIAL.lock();
        let _engine = start(
            "dns:\n  nameserver-policy:\n    'rule-set:missing': udp://127.0.0.1:1\n\
             rules: ['MATCH,DIRECT']\n",
            DnsUpstreams::Builtin,
            "live-dns-broken",
        );
        let before = resolver();

        let err = switch(DnsUpstreams::Profile).unwrap_err();
        assert!(format!("{err:#}").contains("rule-set: missing"), "{err:#}");
        assert!(Arc::ptr_eq(&resolver(), &before));
        assert!(Arc::ptr_eq(&engine::tunnel().unwrap().resolver(), &before));

        switch(DnsUpstreams::Builtin).unwrap();
        assert!(Arc::ptr_eq(&resolver(), &before));
    }
}
