//! The relay wrapper's header, and the link-layer frames it arrives in.
//!
//! In E2 mode, some packets from a Steam relay arrive wrapped in a pre-TURN
//! message in the RFC 3489 style (as in libjingle's GTURN): a **data
//! indication** (type `0x0115`) with a relay cookie (`0x000F`), the
//! header's source attribute (`0x0012`) and the original packet in a DATA
//! attribute (`0x0013`). The parser was checked against packet captures
//! on the LAN (E2/E3) and online.
//!
//! Only this header is parsed, plus one thing inside the DATA attribute:
//! when the wrapped packet is a **connectivity check** (a STUN binding
//! request or answer, not game data), its USERNAME names this PC's
//! credential for that session. That ties exact check RTTs on a relay
//! endpoint shared by several players to the right player (in one run,
//! one relay port carried 7 players). The game's own payload is never read
//! or kept.

use std::net::{Ipv4Addr, SocketAddrV4};

/// Message type of a relay data indication (relay to this PC).
pub const DATA_INDICATION: u16 = 0x0115;
const ATTR_SOURCE: u16 = 0x0012;
const ATTR_DATA: u16 = 0x0013;
const ATTR_COOKIE: u16 = 0x000F;
const HEADER: usize = 20;

/// What a relay data indication carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Indication {
    /// The header's source attribute (`0x0012`).
    pub source: SocketAddrV4,
    /// This PC's credential, when the wrapped packet is a connectivity
    /// check or answer (see the module notes).
    pub cred: Option<Cred>,
}

/// Parse a wrapped packet's UDP payload `p`, of which `wire_len` bytes were
/// on the wire (`p` can be shorter: the capture trims long packets).
///
/// Strict, like `analysis/e2_validate.py`'s `unwrap_gturn`: the length field
/// must match the wire length, each attribute must end within it (the walk
/// by attribute lengths stops only at the end of the captured bytes), and a
/// relay cookie, a DATA attribute and an IPv4 address attribute must all be
/// present. Steam doesn't pad the last attribute to 4 bytes, so it may end
/// unpadded. Only the DATA attribute (always last) may be cut by the
/// capture's trimming.
pub fn indication(p: &[u8], wire_len: usize) -> Option<Indication> {
    if p.len() < HEADER || p.len() > wire_len || be16(p, 0)? != DATA_INDICATION {
        return None;
    }
    if usize::from(be16(p, 2)?) + HEADER != wire_len {
        return None;
    }
    let (mut i, mut cookie, mut data, mut src) = (HEADER, None::<()>, None, None);
    while i < p.len() {
        let at = be16(p, i)?;
        let len = usize::from(be16(p, i + 2)?);
        let end = i + 4 + len;
        if end > wire_len || (end > p.len() && at != ATTR_DATA) {
            return None;
        }
        match at {
            ATTR_COOKIE => cookie = Some(()),
            ATTR_DATA => data = Some(&p[i + 4..end.min(p.len())]),
            // [reserved, family 1 = IPv4, port, address], big-endian.
            ATTR_SOURCE if len == 8 && p[i + 5] == 1 => {
                let port = be16(p, i + 6)?;
                let ip = Ipv4Addr::new(p[i + 8], p[i + 9], p[i + 10], p[i + 11]);
                src = Some(SocketAddrV4::new(ip, port));
            }
            _ => {}
        }
        if end >= p.len() {
            break;
        }
        i += 4 + ((len + 3) & !3);
    }
    cookie?;
    let data = data?;
    // A wrapped check names this PC's credential first; an answer to
    // this PC's check echoes its USERNAME, this PC's second.
    let cred = match check_username(data) {
        Some((BINDING_REQUEST, mine, _)) => Some(mine),
        Some((BINDING_SUCCESS, _, mine)) => Some(mine),
        _ => None,
    };
    Some(Indication { source: src?, cred })
}

#[cfg(test)]
/// The address attribute from a complete wrapped packet (tests and callers
/// without a wire length).
pub fn source_address(p: &[u8]) -> Option<SocketAddrV4> {
    indication(p, p.len()).map(|i| i.source)
}

/// Message type of a connectivity check (STUN binding request).
pub const BINDING_REQUEST: u16 = 0x0001;
/// Message type of a check's answer (binding success response).
pub const BINDING_SUCCESS: u16 = 0x0101;
const ATTR_USERNAME: u16 = 0x0006;
/// Length of one side's ICE credential (username fragment) in Steam's checks.
pub const CRED_LEN: usize = 16;
/// One side's credential for one session.
pub type Cred = [u8; CRED_LEN];

/// Steam's connectivity checks (the 56-byte requests and 68-byte answers)
/// carry a 32-byte USERNAME: the **receiver's** 16-byte credential followed
/// by the **sender's**, ICE-style (cf. RFC 8445, without the colon). This PC uses
/// a different credential for each player's session and the same one on
/// every path of that session, so a credential identifies the session
/// without any timing (seen in a capture).
///
/// Returns the message type and the two halves `(receiver, sender)`, for a
/// well-formed binding request or success response with such a USERNAME.
pub fn check_username(p: &[u8]) -> Option<(u16, Cred, Cred)> {
    let t = be16(p, 0)?;
    if (t != BINDING_REQUEST && t != BINDING_SUCCESS)
        || usize::from(be16(p, 2)?) + HEADER != p.len()
    {
        return None;
    }
    let mut i = HEADER;
    while i + 4 <= p.len() {
        let at = be16(p, i)?;
        let len = usize::from(be16(p, i + 2)?);
        if at == ATTR_USERNAME && len == 2 * CRED_LEN {
            let u = p.get(i + 4..i + 4 + 2 * CRED_LEN)?;
            return Some((
                t,
                u[..CRED_LEN].try_into().ok()?,
                u[CRED_LEN..].try_into().ok()?,
            ));
        }
        i += 4 + ((len + 3) & !3);
    }
    None
}

/// One IPv4 UDP datagram found in a captured frame.
#[derive(Debug, PartialEq, Eq)]
pub struct Udp<'a> {
    pub src: SocketAddrV4,
    pub dst: SocketAddrV4,
    /// The captured payload (may be trimmed).
    pub payload: &'a [u8],
    /// The payload's length on the wire, from the UDP header.
    pub wire_len: usize,
}

/// The IPv4 UDP datagram in a link-layer frame, if any. Handles Ethernet
/// (with or without one VLAN tag), 802.11 data frames with an LLC/SNAP
/// header, and bare IPv4. Only the first fragment of an IP packet carries
/// the UDP header, so later fragments are skipped.
pub fn frame_udp(f: &[u8]) -> Option<Udp<'_>> {
    ipv4_udp(&f[l3_offset(f)?..])
}

/// Where the IPv4 header starts in a frame.
///
/// A bare IPv4 packet whose source address starts with 8.0 or 129.0 also
/// reads as Ethernet (its bytes 12-13 look like an ethertype), so a header
/// checksum decides when it can: a frame whose IPv4 header at 0 is whole and
/// checksums, while the Ethernet reading's header doesn't, is bare IPv4.
/// When neither checksums (a sender's offloaded checksum is often blank),
/// the link header decides as before.
fn l3_offset(f: &[u8]) -> Option<usize> {
    // Ethernet II: ethertype at 12, possibly behind an 802.1Q tag.
    let eth = match be16(f, 12)? {
        0x0800 => Some(14),
        0x8100 if be16(f, 16)? == 0x0800 => Some(18),
        _ => None,
    };
    if let Some(o) = eth {
        if sound_ipv4(&f[o..], false) || !sound_ipv4(f, true) {
            return Some(o);
        }
        return Some(0);
    }
    // 802.11 + LLC/SNAP for IPv4: AA AA 03 00 00 00 08 00, after a MAC
    // header of 24 to 32 bytes.
    const SNAP: [u8; 8] = [0xAA, 0xAA, 0x03, 0, 0, 0, 0x08, 0x00];
    if let Some(i) = (24..=34).find(|&i| f.get(i..i + 8) == Some(&SNAP[..])) {
        return Some(i + 8);
    }
    // Bare IPv4 (some tunnel adapters).
    (f.first()? >> 4 == 4).then_some(0)
}

/// Whether `ip` starts with a whole IPv4 header with a correct checksum;
/// with `whole`, the packet's total length must also fit in `ip`.
fn sound_ipv4(ip: &[u8], whole: bool) -> bool {
    let Some(&b0) = ip.first() else {
        return false;
    };
    let ihl = usize::from(b0 & 0x0F) * 4;
    let Some(total) = be16(ip, 2).map(usize::from) else {
        return false;
    };
    if b0 >> 4 != 4 || ihl < 20 || ip.len() < ihl || total < ihl || (whole && total > ip.len()) {
        return false;
    }
    ones_sum(&ip[..ihl]) == 0xFFFF
}

/// The ones' complement sum of `b`'s 16-bit words (IPv4's header checksum
/// is its complement, so a whole header with its checksum sums to 0xFFFF).
fn ones_sum(b: &[u8]) -> u16 {
    let sum = b
        .as_chunks::<2>()
        .0
        .iter()
        .fold(0u32, |s, w| s + u32::from(u16::from_be_bytes(*w)));
    let sum = (sum & 0xFFFF) + (sum >> 16);
    ((sum & 0xFFFF) + (sum >> 16)) as u16
}

fn ipv4_udp(ip: &[u8]) -> Option<Udp<'_>> {
    let ihl = usize::from(ip.first()? & 0x0F) * 4;
    if ip[0] >> 4 != 4 || ihl < 20 || *ip.get(9)? != 17 {
        return None;
    }
    // Fragment offset must be 0 (first or only fragment).
    if be16(ip, 6)? & 0x1FFF != 0 {
        return None;
    }
    let total = usize::from(be16(ip, 2)?).min(ip.len());
    let u = ip.get(ihl..total)?;
    // Too short for a UDP header (the length check below needs all 8 bytes).
    if u.len() < 8 {
        return None;
    }
    let ulen = usize::from(be16(u, 4)?);
    let addr = |o: usize| Ipv4Addr::new(ip[o], ip[o + 1], ip[o + 2], ip[o + 3]);
    Some(Udp {
        src: SocketAddrV4::new(addr(12), be16(u, 0)?),
        dst: SocketAddrV4::new(addr(16), be16(u, 2)?),
        // A captured fragment can stop early; take what is there.
        payload: u.get(8..ulen.clamp(8, u.len()))?,
        wire_len: ulen.saturating_sub(8),
    })
}

fn be16(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn attr(t: u16, v: &[u8], pad: bool) -> Vec<u8> {
        let mut a = [t.to_be_bytes(), (v.len() as u16).to_be_bytes()].concat();
        a.extend_from_slice(v);
        while pad && a.len() % 4 != 0 {
            a.push(0);
        }
        a
    }

    /// A data indication as Steam's relay sends it (last attribute unpadded).
    pub(crate) fn indication(src: SocketAddrV4, data: &[u8]) -> Vec<u8> {
        let mut addr = vec![0, 1];
        addr.extend_from_slice(&src.port().to_be_bytes());
        addr.extend_from_slice(&src.ip().octets());
        let body = [
            attr(ATTR_COOKIE, &[0x72, 0xC6, 0x4B, 0xC6], true),
            attr(ATTR_SOURCE, &addr, true),
            attr(ATTR_DATA, data, false),
        ]
        .concat();
        let mut p = [
            DATA_INDICATION.to_be_bytes(),
            (body.len() as u16).to_be_bytes(),
        ]
        .concat();
        p.extend_from_slice(&[7u8; 16]);
        p.extend_from_slice(&body);
        p
    }

    /// An Ethernet II frame with an IPv4 UDP packet.
    pub(crate) fn ether(src: SocketAddrV4, dst: SocketAddrV4, payload: &[u8]) -> Vec<u8> {
        let mut f = vec![0u8; 12];
        f.extend_from_slice(&[0x08, 0x00]);
        f.extend_from_slice(&ip_udp(src, dst, payload));
        f
    }

    fn ip_udp(src: SocketAddrV4, dst: SocketAddrV4, payload: &[u8]) -> Vec<u8> {
        let ulen = 8 + payload.len();
        let mut ip = vec![0x45, 0, 0, 0, 0, 0, 0x40, 0, 64, 17, 0, 0];
        ip[2..4].copy_from_slice(&((20 + ulen) as u16).to_be_bytes());
        ip.extend_from_slice(&src.ip().octets());
        ip.extend_from_slice(&dst.ip().octets());
        let sum = !ones_sum(&ip);
        ip[10..12].copy_from_slice(&sum.to_be_bytes());
        ip.extend_from_slice(&src.port().to_be_bytes());
        ip.extend_from_slice(&dst.port().to_be_bytes());
        ip.extend_from_slice(&(ulen as u16).to_be_bytes());
        ip.extend_from_slice(&[0, 0]);
        ip.extend_from_slice(payload);
        ip
    }

    fn src_ep() -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 20), 39246)
    }

    #[test]
    fn reads_the_source_attribute() {
        let p = indication(src_ep(), &[1u8; 85]);
        assert_eq!(p.len(), 129, "the common wrapped size in the captures");
        assert_eq!(source_address(&p), Some(src_ep()));
    }

    #[test]
    fn rejects_other_messages_and_damage() {
        let p = indication(src_ep(), &[1u8; 85]);
        // A send request (0x0004) or STUN binding (0x0001) isn't an indication.
        for t in [0x0004u16, 0x0001] {
            let mut q = p.clone();
            q[..2].copy_from_slice(&t.to_be_bytes());
            assert_eq!(source_address(&q), None);
        }
        // Wrong length field, truncation, missing cookie.
        let mut q = p.clone();
        q[3] ^= 1;
        assert_eq!(source_address(&q), None);
        assert_eq!(source_address(&p[..p.len() - 1]), None);
        let mut q = p.clone();
        q[20..22].copy_from_slice(&0x0099u16.to_be_bytes());
        assert_eq!(source_address(&q), None);
        // An IPv6 family byte gives no IPv4 address.
        let mut q = p.clone();
        q[33] = 2;
        assert_eq!(source_address(&q), None);
        assert_eq!(source_address(&[0u8; 10]), None);
    }

    #[test]
    fn trimmed_indications_still_parse() {
        // A 129-byte wrapped game packet cut to 100 bytes by the capture.
        let p = indication(src_ep(), &[1u8; 85]);
        let got = super::indication(&p[..100], p.len()).unwrap();
        assert_eq!(got.source, src_ep());
        assert_eq!(got.cred, None);
        // The wire length must match the length field.
        assert_eq!(super::indication(&p[..100], p.len() + 1), None);
        // Trimming into the header attributes isn't accepted.
        assert_eq!(super::indication(&p[..30], p.len()), None);
    }

    #[test]
    fn a_wrapped_check_names_this_pcs_credential() {
        let (me, them) = (*b"testcredMINE0001", *b"testcredTHEIRS01");
        // A wrapped check: this PC's credential first.
        let p = indication(src_ep(), &check(BINDING_REQUEST, &me, &them, false));
        let got = super::indication(&p, p.len()).unwrap();
        assert_eq!((got.source, got.cred), (src_ep(), Some(me)));
        // A wrapped answer to this PC's check: this PC's second.
        let p = indication(src_ep(), &check(BINDING_SUCCESS, &them, &me, true));
        assert_eq!(super::indication(&p, p.len()).unwrap().cred, Some(me));
        // Offset of the check inside the indication, as in the captures.
        let p = indication(src_ep(), &check(BINDING_REQUEST, &me, &them, false));
        assert_eq!(&p[44..46], &BINDING_REQUEST.to_be_bytes());
    }

    /// A 56-byte check (or 68-byte answer, with `extra`) as in the capture:
    /// classic header, then USERNAME = receiver credential + sender's.
    pub(crate) fn check(t: u16, receiver: &[u8; 16], sender: &[u8; 16], extra: bool) -> Vec<u8> {
        let mut user = receiver.to_vec();
        user.extend_from_slice(sender);
        let mut body = attr(ATTR_USERNAME, &user, true);
        if extra {
            // MAPPED-ADDRESS, as in the answers.
            body.extend(attr(0x0001, &[0, 1, 0xCC, 0xEB, 198, 51, 100, 7], true));
        }
        let mut p = [t.to_be_bytes(), (body.len() as u16).to_be_bytes()].concat();
        p.extend_from_slice(&[9u8; 16]);
        p.extend_from_slice(&body);
        p
    }

    #[test]
    fn check_usernames_split_into_receiver_and_sender() {
        let (me, them) = (*b"testcredMINE0001", *b"testcredTHEIRS01");
        let req = check(BINDING_REQUEST, &me, &them, false);
        assert_eq!(req.len(), 56, "the request size Steam uses");
        assert_eq!(check_username(&req), Some((BINDING_REQUEST, me, them)));
        let ans = check(BINDING_SUCCESS, &them, &me, true);
        assert_eq!(ans.len(), 68, "the answer size Steam uses");
        assert_eq!(check_username(&ans), Some((BINDING_SUCCESS, them, me)));
        // Other types, a bad length field, or no USERNAME: nothing.
        let mut q = req.clone();
        q[1] = 0x15;
        assert_eq!(check_username(&q), None);
        let mut q = req.clone();
        q[3] ^= 4;
        assert_eq!(check_username(&q), None);
        assert_eq!(check_username(&indication(src_ep(), &[1u8; 8])), None);
    }

    #[test]
    fn finds_udp_in_ethernet_vlan_wifi_and_bare_frames() {
        let relay = SocketAddrV4::new(Ipv4Addr::new(205, 196, 6, 1), 4380);
        let me = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 10), 27036);
        let p = indication(src_ep(), &[1u8; 40]);
        let want = Udp {
            src: relay,
            dst: me,
            payload: &p,
            wire_len: p.len(),
        };
        let eth = ether(relay, me, &p);
        assert_eq!(frame_udp(&eth), Some(want));
        let mut vlan = eth[..12].to_vec();
        vlan.extend_from_slice(&[0x81, 0x00, 0x00, 0x05]);
        vlan.extend_from_slice(&eth[12..]);
        assert_eq!(frame_udp(&vlan).map(|u| u.src), Some(relay));
        let mut wifi = vec![0x08u8; 24];
        wifi.extend_from_slice(&[0xAA, 0xAA, 0x03, 0, 0, 0, 0x08, 0x00]);
        wifi.extend_from_slice(&eth[14..]);
        assert_eq!(frame_udp(&wifi).map(|u| u.payload.len()), Some(p.len()));
        assert_eq!(frame_udp(&eth[14..]).map(|u| u.dst), Some(me));
        // A later IP fragment has no UDP header.
        let mut frag = eth.clone();
        frag[14 + 6] = 0x00;
        frag[14 + 7] = 0x10;
        assert_eq!(frame_udp(&frag), None);
        // TCP and junk aren't UDP.
        let mut tcp = eth.clone();
        tcp[14 + 9] = 6;
        assert_eq!(frame_udp(&tcp), None);
        assert_eq!(frame_udp(&[0u8; 8]), None);
    }

    #[test]
    fn a_udp_header_cut_short_is_skipped() {
        // IPv4 total length 26 and 27: 6 or 7 bytes after the header.
        let me = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 10), 27036);
        for cut in [6usize, 7] {
            let mut ip = ip_udp(src_ep(), me, &[]);
            ip.truncate(20 + cut);
            ip[2..4].copy_from_slice(&((20 + cut) as u16).to_be_bytes());
            assert_eq!(frame_udp(&ip), None);
            let mut eth = vec![0u8; 12];
            eth.extend_from_slice(&[0x08, 0x00]);
            eth.extend_from_slice(&ip);
            assert_eq!(frame_udp(&eth), None);
        }
    }

    #[test]
    fn bare_ipv4_from_addresses_that_look_like_an_ethertype() {
        let me = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 10), 27036);
        let p = indication(src_ep(), &[1u8; 40]);
        // Sources 8.0.x.x and 129.0.x.x put 08 00 or 81 00 at bytes 12-13
        // (the second with 08 00 at 16-17 too, as behind a VLAN tag).
        let vlan_like = SocketAddrV4::new(Ipv4Addr::new(8, 0, 0, 9), 27036);
        for (src, dst) in [
            (Ipv4Addr::new(8, 0, 3, 4), me),
            (Ipv4Addr::new(129, 0, 8, 0), vlan_like),
        ] {
            let src = SocketAddrV4::new(src, 4380);
            let bare = ip_udp(src, dst, &p);
            let got = frame_udp(&bare).unwrap();
            assert_eq!((got.src, got.dst, got.payload), (src, dst, &p[..]));
        }
        // An Ethernet frame whose own IPv4 header checksums stays Ethernet,
        // even when its MAC header happens to look like an IPv4 header.
        let mut eth = ether(
            SocketAddrV4::new(Ipv4Addr::new(205, 196, 6, 1), 4380),
            me,
            &p,
        );
        eth[..12].copy_from_slice(&ip_udp(src_ep(), me, &p)[..12]);
        assert_eq!(frame_udp(&eth).map(|u| u.dst), Some(me));
        // With no checksum to go by, the ethertype decides as before.
        let mut blank = ip_udp(SocketAddrV4::new(Ipv4Addr::new(8, 0, 3, 4), 4380), me, &p);
        blank[10..12].copy_from_slice(&[0, 0]);
        assert_eq!(l3_offset(&blank), Some(14));
    }
}
