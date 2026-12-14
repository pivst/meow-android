//! Bridge between meow-rs `meow_common::SocketProtector` and Android's
//! `VpnService.protect(int fd)`. Every outbound socket meow-rs opens —
//! proxy adapters and the DNS resolver's default `SocketFactory` — fires
//! this hook before `connect()` / `bind()`, so the SYN / first UDP packet
//! already bypasses the tunnel.
//!
//! The `SocketProtector` trait and registry only exist on Android in
//! upstream meow-common; this module compiles to no-op stubs elsewhere
//! so the cdylib still type-checks against the host target.

#[cfg(target_os = "android")]
mod inner {
    use jni::objects::GlobalRef;
    use jni::JavaVM;
    use meow_common::SocketProtector;
    use std::os::fd::RawFd;
    use std::sync::Arc;

    /// `SocketProtector` impl that calls `VpnService.protect(int)` over JNI.
    pub(super) struct VpnSocketProtector {
        jvm: JavaVM,
        service: GlobalRef,
    }

    impl VpnSocketProtector {
        fn new(env: &jni::JNIEnv, service: &jni::objects::JObject) -> jni::errors::Result<Self> {
            Ok(Self {
                jvm: env.get_java_vm()?,
                service: env.new_global_ref(service)?,
            })
        }
    }

    impl SocketProtector for VpnSocketProtector {
        fn protect(&self, fd: RawFd) -> std::io::Result<()> {
            let mut env = self.jvm.attach_current_thread().map_err(|e| {
                std::io::Error::other(format!("VpnService.protect: JNI attach failed: {e}"))
            })?;
            let ok = env
                .call_method(
                    &self.service,
                    "protect",
                    "(I)Z",
                    &[jni::objects::JValue::Int(fd)],
                )
                .and_then(|v| v.z())
                .map_err(|e| {
                    std::io::Error::other(format!("VpnService.protect({fd}) JNI call failed: {e}"))
                })?;
            if ok {
                Ok(())
            } else {
                Err(std::io::Error::other(format!(
                    "VpnService.protect({fd}) returned false"
                )))
            }
        }
    }

    pub(super) fn install(
        env: &jni::JNIEnv,
        service: &jni::objects::JObject,
    ) -> jni::errors::Result<()> {
        let protector = VpnSocketProtector::new(env, service)?;
        meow_common::set_socket_protector(Arc::new(protector));
        crate::logging::bridge_log("protect: SocketProtector installed");
        Ok(())
    }

    pub(super) fn clear() {
        meow_common::clear_socket_protector();
        crate::logging::bridge_log("protect: SocketProtector cleared");
    }
}

#[cfg(not(target_os = "android"))]
mod inner {
    pub(super) fn install(
        _env: &jni::JNIEnv,
        _service: &jni::objects::JObject,
    ) -> jni::errors::Result<()> {
        Ok(())
    }
    pub(super) fn clear() {}
}

/// Install the global protector before starting the VPN engine.
pub fn install(env: &jni::JNIEnv, service: &jni::objects::JObject) -> jni::errors::Result<()> {
    inner::install(env, service)
}

/// Remove the protector on VPN tear-down.
pub fn clear() {
    inner::clear();
}

/// The system nameserver is the only client scoped to this specific physical
/// network. The service's existing global protection still covers profile
/// DNS and all other outbounds.
pub(crate) fn wifi_socket_factory(
    network: u64,
) -> Option<std::sync::Arc<dyn meow_dns::SocketFactory>> {
    #[cfg(target_os = "android")]
    {
        Some(std::sync::Arc::new(wifi::NetworkSockets(network)))
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = network;
        None
    }
}

#[cfg(target_os = "android")]
mod wifi {
    use futures::future::BoxFuture;
    use std::io;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::os::fd::{AsRawFd, RawFd};
    use tokio::net::{TcpSocket, TcpStream, UdpSocket};

    #[link(name = "android")]
    unsafe extern "C" {
        fn android_setsocknetwork(network: u64, fd: libc::c_int) -> libc::c_int;
    }

    pub(super) struct NetworkSockets(pub u64);

    impl NetworkSockets {
        fn bind_network(&self, fd: RawFd) -> io::Result<()> {
            // SAFETY: fd is a live, unconnected socket owned by the caller.
            if unsafe { android_setsocknetwork(self.0, fd) } == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }
    }

    impl meow_dns::SocketFactory for NetworkSockets {
        fn bind_udp(&self) -> BoxFuture<'_, io::Result<UdpSocket>> {
            self.bind_udp_for_peer(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
        }

        fn bind_udp_for_peer(&self, peer: IpAddr) -> BoxFuture<'_, io::Result<UdpSocket>> {
            Box::pin(async move {
                let socket = meow_common::bind_udp_for_peer(peer).await?;
                self.bind_network(socket.as_raw_fd())?;
                Ok(socket)
            })
        }

        fn connect_tcp(&self, addr: SocketAddr) -> BoxFuture<'_, io::Result<TcpStream>> {
            Box::pin(async move {
                let socket = if addr.is_ipv4() {
                    TcpSocket::new_v4()?
                } else {
                    TcpSocket::new_v6()?
                };
                let fd = socket.as_raw_fd();
                let protector = meow_common::socket_protector().ok_or_else(|| {
                    io::Error::other("Wi-Fi DNS socket protection is unavailable")
                })?;
                protector.protect(fd)?;
                self.bind_network(fd)?;
                socket.connect(addr).await
            })
        }
    }
}
