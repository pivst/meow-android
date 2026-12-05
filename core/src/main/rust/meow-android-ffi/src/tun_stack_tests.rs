//! Exercise the FFI's netstack constructor at a packet-preserving fake TUN.
//! Socket traffic stays on a private Unix datagram pair. The UDP half exposes
//! the stack result before DNS interception or a proxy can mask a packet drop.

use super::ipv4_header_checksum as checksum;
use crate::test_support::SERIAL;
use futures::{SinkExt, StreamExt};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use tokio::net::UnixDatagram;
use tokio::time::timeout;

const VPN_MTU: usize = 1500;
const STEP: Duration = Duration::from_secs(2);

fn endpoints(ipv6: bool) -> (SocketAddr, SocketAddr) {
    let pair = if ipv6 {
        ("[fd00::2]:42000", "[2001:db8::1]:19091")
    } else {
        ("172.19.0.2:42000", "198.51.100.1:19091")
    };
    (pair.0.parse().unwrap(), pair.1.parse().unwrap())
}

fn payload(size: usize) -> Vec<u8> {
    (0..size).map(|byte| (byte % 251) as u8).collect()
}

fn udp_datagram(src: SocketAddr, dst: SocketAddr, payload: &[u8]) -> Vec<u8> {
    let len = u16::try_from(8 + payload.len()).unwrap().to_be_bytes();
    let mut udp = [
        &src.port().to_be_bytes()[..],
        &dst.port().to_be_bytes(),
        &len,
        &[0, 0],
    ]
    .concat();
    udp.extend_from_slice(payload);
    let mut pseudo = match (src.ip(), dst.ip()) {
        (IpAddr::V4(src), IpAddr::V4(dst)) => {
            [&src.octets()[..], &dst.octets(), &[0, 17], &len].concat()
        }
        (IpAddr::V6(src), IpAddr::V6(dst)) => [
            &src.octets()[..],
            &dst.octets(),
            &[0, 0],
            &len,
            &[0, 0, 0, 17],
        ]
        .concat(),
        _ => unreachable!("mixed IP families"),
    };
    pseudo.extend_from_slice(&udp);
    if !pseudo.len().is_multiple_of(2) {
        pseudo.push(0);
    }
    let sum = match checksum(&pseudo) {
        0 => u16::MAX,
        sum => sum,
    };
    udp[6..8].copy_from_slice(&sum.to_be_bytes());
    udp
}

fn fragment(src: IpAddr, dst: IpAddr, offset: usize, more: bool, part: &[u8]) -> Vec<u8> {
    let offset = u16::try_from(offset).unwrap();
    let mut frame = match (src, dst) {
        (IpAddr::V4(src), IpAddr::V4(dst)) => {
            let len = u16::try_from(20 + part.len()).unwrap();
            let field = (offset / 8) | if more { 0x2000 } else { 0 };
            let mut frame = [
                &[0x45, 0][..],
                &len.to_be_bytes(),
                &0x1234u16.to_be_bytes(),
                &field.to_be_bytes(),
                &[64, 17, 0, 0],
                &src.octets(),
                &dst.octets(),
            ]
            .concat();
            let sum = checksum(&frame);
            frame[10..12].copy_from_slice(&sum.to_be_bytes());
            frame
        }
        (IpAddr::V6(src), IpAddr::V6(dst)) => {
            let len = u16::try_from(8 + part.len()).unwrap();
            let field = offset | u16::from(more);
            [
                &[0x60, 0, 0, 0][..],
                &len.to_be_bytes(),
                &[44, 64],
                &src.octets(),
                &dst.octets(),
                &[17, 0],
                &field.to_be_bytes(),
                &0x12345678u32.to_be_bytes(),
            ]
            .concat()
        }
        _ => unreachable!("mixed IP families"),
    };
    frame.extend_from_slice(part);
    frame
}

async fn fragmented_udp_reassembles(ipv6: bool) {
    let (peer, tun) = UnixDatagram::pair().unwrap();
    let (mut stack, listener, udp) = lwip::NetStack::with_buffer_size(1024, 256).unwrap();
    let mut core_done = stack.core_done();
    let (send, mut receive) = udp.split();
    let (src, dst) = endpoints(ipv6);
    let header = if ipv6 { 48 } else { 20 };
    let chunk = (VPN_MTU - header) & !7;

    // Both stacks must first deliver a two-fragment control. The second
    // datagram is also valid and stays comfortably within the IP length limit.
    for size in [2048, 60_000] {
        let payload = payload(size);
        let datagram = udp_datagram(src, dst, &payload);
        let mut buffer = [0; VPN_MTU];
        for (index, part) in datagram.chunks(chunk).enumerate().rev() {
            let offset = index * chunk;
            let more = offset + part.len() < datagram.len();
            let frame = fragment(src.ip(), dst.ip(), offset, more, part);
            assert_eq!(peer.send(&frame).await.unwrap(), frame.len());
            let len = tun.recv(&mut buffer).await.unwrap();
            stack.send(buffer[..len].to_vec()).await.unwrap();
        }
        let result = timeout(STEP, receive.next())
            .await
            .unwrap_or_else(|_| panic!("{size}-byte UDP datagram did not reassemble"))
            .expect("UDP receive half closed");
        assert_eq!(result, (payload, src, dst));
    }
    drop((stack, listener, send, receive));
    timeout(STEP, core_done.wait_for(|done| *done))
        .await
        .unwrap()
        .unwrap();
}

async fn ipv6_udp_reply_fits_tun_mtu() {
    let (peer, tun) = UnixDatagram::pair().unwrap();
    let (mut stack, listener, udp) = lwip::NetStack::with_buffer_size(1024, 256).unwrap();
    let mut core_done = stack.core_done();
    let (send, receive) = udp.split();
    let (dst, src) = endpoints(true);

    // Start with a reply below MTU, then require fragmentation for the larger reply.
    for size in [600, 4096] {
        let payload = payload(size);
        let expected = udp_datagram(src, dst, &payload);
        send.send_to(&payload, &src, &dst).unwrap();

        let mut received = Vec::new();
        let mut identity = None;
        let mut buffer = [0; 8192];
        loop {
            let frame = timeout(STEP, stack.next())
                .await
                .expect("UDP output timed out")
                .expect("TUN output closed")
                .unwrap();
            let len = frame.len();
            assert!(len <= VPN_MTU, "TUN output {len} exceeds MTU {VPN_MTU}");
            assert_eq!(tun.send(&frame).await.unwrap(), len);
            assert_eq!(peer.recv(&mut buffer).await.unwrap(), len);
            let frame = &buffer[..len];
            assert_eq!(frame[0] >> 4, 6);
            assert_eq!(read_u16(frame, 4) + 40, len);
            assert_eq!(
                IpAddr::from(<[u8; 16]>::try_from(&frame[8..24]).unwrap()),
                src.ip()
            );
            assert_eq!(
                IpAddr::from(<[u8; 16]>::try_from(&frame[24..40]).unwrap()),
                dst.ip()
            );
            let (offset, more, id, start) = match frame[6] {
                17 => (0, false, 0, 40),
                44 => {
                    assert_eq!(frame[40], 17);
                    let field = read_u16(frame, 42);
                    (
                        field & !7,
                        field & 1 != 0,
                        u32::from_be_bytes(frame[44..48].try_into().unwrap()),
                        48,
                    )
                }
                other => panic!("unexpected IPv6 next header {other}"),
            };
            assert_eq!(*identity.get_or_insert(id), id);
            assert_eq!(offset, received.len(), "fragments overlap or leave a gap");
            received.extend_from_slice(&frame[start..]);
            if !more {
                break;
            }
        }
        assert_eq!(received, expected);
    }
    drop((stack, listener, send, receive));
    timeout(STEP, core_done.wait_for(|done| *done))
        .await
        .unwrap()
        .unwrap();
}

fn read_u16(frame: &[u8], at: usize) -> usize {
    usize::from(u16::from_be_bytes([frame[at], frame[at + 1]]))
}

#[test]
fn fragmented_ipv4_udp_reassembles_on_fake_tun() {
    let _serial = SERIAL.lock();
    crate::get_runtime().block_on(fragmented_udp_reassembles(false));
}

#[test]
fn fragmented_ipv6_udp_reassembles_on_fake_tun() {
    let _serial = SERIAL.lock();
    crate::get_runtime().block_on(fragmented_udp_reassembles(true));
}

#[test]
fn ipv6_udp_output_fits_fixed_tun_mtu() {
    let _serial = SERIAL.lock();
    crate::get_runtime().block_on(ipv6_udp_reply_fits_tun_mtu());
}
