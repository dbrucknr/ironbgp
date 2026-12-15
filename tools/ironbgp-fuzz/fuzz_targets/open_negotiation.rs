#![no_main]
#![forbid(unsafe_code)]

// An OPEN from an untrusted peer, received by a session in OpenSent whose own
// configuration the first input byte chooses, then the peer's KEEPALIVE.
// Every OPEN that decodes must encode and decode again to the same OPEN. The
// session's verdict is judged against the RFC clauses, quoted here and
// applied by this file, not by the FSM:
//
// - RFC 4271 §6.2: "An implementation MUST reject Hold Time values of one or
//   two seconds." "An implementation that accepts a Hold Time MUST use the
//   negotiated value", which §4.2 makes the smaller of the two ("the
//   calculated value ... the smaller of its configured Hold Time and the Hold
//   Time received in the OPEN message").
// - RFC 6286 §2.2: "If the BGP Identifier field of the OPEN message is zero,
//   or if it is the same as the BGP Identifier of the local BGP speaker and
//   the message is from an internal peer, then the Error Subcode is set to
//   'Bad BGP Identifier'."
// - RFC 7607 §2: "If a BGP speaker receives zero as the peer AS in an OPEN
//   message, it MUST abort the connection and send a NOTIFICATION with Error
//   Code 'OPEN Message Error' and subcode 'Bad Peer AS'".
// - RFC 6793 §4.1: between NEW speakers the peer's AS is "the AS number
//   encoded in the Capability Value field ... in lieu of the 'My Autonomous
//   System' field"; §4.1 again: four-octet AS numbers on the session only if
//   the capability is both advertised and received.
// - RFC 4271 §6.2: an AS other than the configured one is Bad Peer AS.
// - RFC 9234 §4.2, Table 2: with a local Role, a peer's Role must be the
//   one that corresponds (Provider-Customer, RS-RS-Client, Peer-Peer), or
//   the session is refused with Role Mismatch.
// - RFC 9234 §4.2: "If multiple BGP Role Capabilities are received and not
//   all of them have the same value, then the BGP speaker MUST reject the
//   connection using the Role Mismatch Notification (code 2, subcode 11)."
// - RFC 4724 §3: "the receiver of the advertisement MUST ignore all but the
//   last instance of the Graceful Restart Capability", and §5: the
//   Established-state collision override applies only "if the Graceful
//   Restart Capability with one or more AFIs/SAFIs has been received for the
//   session". So `peer_has_graceful_restart` holds exactly when the last
//   instance lists a family (#531; a helper-only peer, §3 "does not include
//   any <AFI, SAFI>", does not qualify).
//
// And the converse: an OPEN that breaks none of the rules the session is
// configured to check reaches Established.

use std::net::Ipv4Addr;

use ironbgp_session::fsm::{Fsm, FsmConfig, FsmInput, FsmOutput, SendHoldTime, State};
use ironbgp_session::message::{AsnWidth, BgpMessage, Capability, MAX_LEN};
use ironbgp_types::Role;
use libfuzzer_sys::fuzz_target;

const LOCAL_ID: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

fn notifications(outputs: &[FsmOutput]) -> Vec<(u8, u8)> {
    outputs
        .iter()
        .filter_map(|o| match o {
            FsmOutput::SendMessage(BgpMessage::Notification(n)) => Some(n.error.codes()),
            _ => None,
        })
        .collect()
}

/// The capability codes of RFC 5492 §4 and the registry, as this file reads
/// them; not the session crate's mapping.
fn code(c: &Capability) -> u8 {
    match c {
        Capability::MultiProtocol(_) => 1,
        Capability::RouteRefresh => 2,
        Capability::ExtendedMessage => 6,
        Capability::Role(_) => 9,
        Capability::GracefulRestart { .. } => 64,
        Capability::FourByteAsn(_) => 65,
        Capability::Unknown { code, .. } => *code,
    }
}

/// The capabilities in the Optional Parameters (RFC 4271 §4.2, RFC 5492 §4),
/// each (code, value), in order. `None` for the extended form of RFC 9072,
/// which this file does not frame, or a framing it cannot follow.
fn sent_capabilities(mut field: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    let (&len, rest) = field.split_first()?;
    if len == 255 && rest.first() == Some(&255) {
        return None;
    }
    field = rest.get(..usize::from(len))?;
    let mut caps = Vec::new();
    while let [kind, plen, rest @ ..] = field {
        let value = rest.get(..usize::from(*plen))?;
        field = &rest[usize::from(*plen)..];
        if *kind != 2 {
            continue;
        }
        let mut v = value;
        while let [code, clen, rest @ ..] = v {
            caps.push((*code, rest.get(..usize::from(*clen))?));
            v = &rest[usize::from(*clen)..];
        }
        if !v.is_empty() {
            return None;
        }
    }
    Some(caps)
}

fuzz_target!(|data: &[u8]| {
    let Some((&choice, body)) = data.split_first() else {
        return;
    };
    let total = body.len() + 19;
    if total > MAX_LEN {
        return;
    }
    let mut buf = Vec::with_capacity(total);
    buf.extend_from_slice(&[0xff; 16]);
    buf.extend_from_slice(&u16::try_from(total).unwrap().to_be_bytes());
    buf.push(1);
    buf.extend_from_slice(body);

    let Ok(BgpMessage::Open(open)) = BgpMessage::decode_with_limit(&buf, MAX_LEN) else {
        return;
    };

    // RFC 4271 §4.2: the fixed fields are what the peer sent.
    assert_eq!(open.version, body[0], "Version");
    assert_eq!(open.my_as, u16::from_be_bytes([body[1], body[2]]), "My AS");
    assert_eq!(
        open.hold_time,
        u16::from_be_bytes([body[3], body[4]]),
        "Hold Time"
    );
    assert_eq!(
        open.bgp_id,
        Ipv4Addr::new(body[5], body[6], body[7], body[8]),
        "BGP Identifier"
    );
    // RFC 5492 §4: the capabilities are the ones the peer sent, in order.
    if let Some(sent) = sent_capabilities(&body[9..]) {
        let codes: Vec<u8> = open.capabilities.iter().map(code).collect();
        let want: Vec<u8> = sent.iter().map(|(c, _)| *c).collect();
        assert_eq!(codes, want, "capability codes; {open:?}");
        // A value of the length its RFC gives is held exactly. (A known
        // capability of another length is read leniently: RFC 5492 names no
        // error for it, so this file does not judge it.)
        for (cap, (c, value)) in open.capabilities.iter().zip(&sent) {
            let held: Option<Vec<u8>> = match cap {
                Capability::FourByteAsn(asn) if value.len() == 4 => {
                    Some(asn.to_be_bytes().to_vec())
                }
                // RFC 9234 §4.1, Table 1.
                Capability::Role(role) if value.len() == 1 => Some(vec![match role {
                    Role::Provider => 0,
                    Role::RouteServer => 1,
                    Role::RsClient => 2,
                    Role::Customer => 3,
                    Role::Peer => 4,
                }]),
                Capability::RouteRefresh | Capability::ExtendedMessage if value.is_empty() => {
                    Some(Vec::new())
                }
                Capability::Unknown { value: held, .. }
                    if !matches!(c, 1 | 2 | 6 | 64 | 65) && (*c != 9 || value.len() == 1) =>
                {
                    Some(held.clone())
                }
                _ => None,
            };
            if let Some(held) = held {
                assert_eq!(held, *value, "capability {c} value; {open:?}");
            }
        }
    }

    // RFC 5492 §4 and RFC 4271 §4.2: what we decoded is what the peer sent,
    // so our encoding of it decodes to the same OPEN.
    let again = BgpMessage::Open(open.clone()).encode();
    match BgpMessage::decode_with_limit(&again, usize::from(u16::MAX)) {
        Ok(BgpMessage::Open(o2)) => assert_eq!(o2, open, "OPEN round trip"),
        other => panic!("re-encoded OPEN decoded as {other:?}; from {open:?}"),
    }

    // The local configuration.
    let local_as: u32 = if choice & 0x01 == 0 {
        64496
    } else {
        4_200_000_000
    };
    let four_octet_local = local_as > 65535 || choice & 0x02 != 0;
    let hold_time: u16 = match (choice >> 2) & 0x03 {
        0 => 0,
        1 => 3,
        2 => 90,
        _ => u16::MAX,
    };
    let peer_as_cfg: Option<u32> = match (choice >> 4) & 0x03 {
        0 => None,
        1 => Some(local_as),
        2 => Some(64497),
        _ => Some(u32::from(open.my_as)),
    };
    let local_role: Option<Role> = match choice >> 6 {
        0 => None,
        1 => Some(Role::Provider),
        2 => Some(Role::RsClient),
        _ => Some(Role::Peer),
    };
    let mut capabilities = vec![Capability::RouteRefresh];
    if four_octet_local {
        capabilities.push(Capability::FourByteAsn(local_as));
    }
    if let Some(role) = local_role {
        capabilities.push(Capability::Role(role));
    }
    let config = FsmConfig {
        local_as,
        public_as: local_as,
        local_bgp_id: LOCAL_ID,
        hold_time,
        capabilities: capabilities.clone(),
        required_capabilities: Vec::new(),
        peer_as: peer_as_cfg,
        confederation_member: false,
        send_hold_time: SendHoldTime::default(),
    };

    let mut fsm = Fsm::new(config);
    fsm.process(FsmInput::ManualStart);
    fsm.process(FsmInput::TcpConnected);
    assert_eq!(fsm.state(), State::OpenSent);
    let mut outputs = fsm.process(FsmInput::MessageReceived(BgpMessage::Open(open.clone())));
    if fsm.state() == State::OpenConfirm {
        outputs.extend(fsm.process(FsmInput::MessageReceived(BgpMessage::Keepalive)));
    }
    let established = outputs.iter().find_map(|o| match o {
        FsmOutput::SessionEstablished(info) => Some(info.clone()),
        _ => None,
    });
    let sent = notifications(&outputs);
    let ctx = || format!("choice {choice:#04x}, open {open:?}, outputs {outputs:?}");

    assert_eq!(
        established.is_some(),
        fsm.state() == State::Established,
        "SessionEstablished and the state disagree; {}",
        ctx()
    );
    if established.is_some() {
        assert!(
            sent.is_empty(),
            "established after a NOTIFICATION; {}",
            ctx()
        );
    } else {
        assert!(
            !sent.is_empty(),
            "refused without a NOTIFICATION; {}",
            ctx()
        );
        assert_eq!(fsm.state(), State::Idle, "refused but not Idle; {}", ctx());
    }

    // The peer's AS by RFC 6793 §4.1. Several four-octet capabilities with
    // different values leave it unspecified; nothing about the AS is judged
    // then.
    let mut four: Vec<u32> = open
        .capabilities
        .iter()
        .filter_map(|c| match c {
            Capability::FourByteAsn(asn) => Some(*asn),
            _ => None,
        })
        .collect();
    four.dedup();
    let peer_sent_four = !four.is_empty();
    let peer_as: Option<u32> = match four.as_slice() {
        [] => Some(u32::from(open.my_as)),
        [one] if four_octet_local => Some(*one),
        _ => None,
    };
    let internal = peer_as == Some(local_as);

    let mut must_refuse = Vec::new();
    if matches!(open.hold_time, 1 | 2) {
        must_refuse.push("RFC 4271 §6.2: Hold Time 1 or 2");
    }
    if open.bgp_id.is_unspecified() {
        must_refuse.push("RFC 6286 §2.2: BGP Identifier zero");
    }
    if open.bgp_id == LOCAL_ID && internal {
        must_refuse.push("RFC 6286 §2.2: our BGP Identifier from an internal peer");
    }
    // A zero in My Autonomous System with no four-octet capability, or a
    // zero in any four-octet capability, is the peer claiming AS 0.
    let claims_zero = (open.my_as == 0 && four.is_empty()) || four.contains(&0);
    if claims_zero {
        must_refuse.push("RFC 7607 §2: peer AS zero");
    }
    // Every Role capability received counts, by its wire value: RFC 9234
    // §4.1 assigns 0-4, and a value outside Table 2 (5-255, which decodes
    // as an unknown capability) cannot correspond to any local Role.
    // A code-9 capability of any length but 1 is malformed, carries no
    // Role, and is not judged here.
    let mut roles: Vec<u8> = open
        .capabilities
        .iter()
        .filter_map(|c| match c {
            Capability::Role(role) => Some(match role {
                Role::Provider => 0,
                Role::RouteServer => 1,
                Role::RsClient => 2,
                Role::Customer => 3,
                Role::Peer => 4,
            }),
            Capability::Unknown { code: 9, value } if value.len() == 1 => Some(value[0]),
            _ => None,
        })
        .collect();
    roles.sort_unstable();
    roles.dedup();
    if roles.len() > 1 {
        must_refuse.push("RFC 9234 §4.2: Role capabilities that differ");
    }
    // RFC 9234 §4.2, Table 2: "If the BGP Role Capability is advertised, and
    // one is also received from the peer, the Roles MUST correspond". The
    // capability is for eBGP sessions; an internal one is not judged.
    // Table 2 by wire value: Provider 0 - Customer 3, RS 1 - RS-Client 2,
    // Peer 4 - Peer 4.
    let corresponds = |ours: Role, theirs: u8| {
        matches!(
            (ours, theirs),
            (Role::Provider, 3)
                | (Role::Customer, 0)
                | (Role::RouteServer, 2)
                | (Role::RsClient, 1)
                | (Role::Peer, 4)
        )
    };
    let role_judged = peer_as.is_some() && !internal;
    if let (Some(ours), [theirs], true) = (local_role, roles.as_slice(), role_judged)
        && !corresponds(ours, *theirs)
    {
        must_refuse.push("RFC 9234 §4.2: Roles that do not correspond");
    }
    if let (Some(want), Some(got)) = (peer_as_cfg, peer_as)
        && want != got
    {
        must_refuse.push("RFC 4271 §6.2: not the configured peer AS");
    }
    if !must_refuse.is_empty() {
        assert!(
            established.is_none(),
            "must refuse ({must_refuse:?}); {}",
            ctx()
        );
        assert!(
            sent.iter().all(|&(code, _)| code == 2),
            "refused with other than OPEN Message Error ({must_refuse:?}); {}",
            ctx()
        );
        // Which subcode wins among several errors is not specified; with
        // one cause, and the AS unambiguous, it is.
        let ambiguous = peer_as.is_none() || (peer_sent_four && !four_octet_local);
        if ambiguous {
            return;
        }
        if must_refuse == ["RFC 7607 §2: peer AS zero"] {
            assert_eq!(sent, [(2, 2)], "AS zero is Bad Peer AS; {}", ctx());
        }
        if must_refuse == ["RFC 9234 §4.2: Roles that do not correspond"] {
            assert_eq!(sent, [(2, 11)], "Role Mismatch; {}", ctx());
        }
        if must_refuse == ["RFC 9234 §4.2: Role capabilities that differ"] {
            assert_eq!(sent, [(2, 11)], "Role Mismatch; {}", ctx());
        }
        if must_refuse == ["RFC 4271 §6.2: Hold Time 1 or 2"] {
            assert_eq!(sent, [(2, 6)], "Unacceptable Hold Time; {}", ctx());
        }
        return;
    }

    // Nothing the session was configured to check is wrong. Every OPEN error
    // left is one the FSM may only find in what this file does not judge:
    // a missing or conflicting four-octet AS (judged above only when
    // unambiguous), and the BGP Identifier of an external peer, which RFC
    // 6286 allows to equal ours.
    // My Autonomous System zero beside a non-zero four-octet AS is left
    // unjudged: RFC 7607 does not say which field it means.
    // A local Role on an internal session is not judged either.
    let ambiguous_as = peer_as.is_none()
        || (peer_sent_four && !four_octet_local)
        || open.my_as == 0
        || (local_role.is_some() && internal && !roles.is_empty());
    if ambiguous_as {
        return;
    }
    let Some(info) = established else {
        panic!("a valid OPEN was refused ({sent:?}); {}", ctx());
    };
    let peer_as = peer_as.unwrap();
    assert_eq!(info.peer_as, peer_as, "peer AS (RFC 6793 §4.1); {}", ctx());
    assert_eq!(
        info.hold_time,
        hold_time.min(open.hold_time),
        "negotiated Hold Time (RFC 4271 §4.2); {}",
        ctx()
    );
    assert_eq!(
        info.peer_bgp_id,
        open.bgp_id,
        "peer BGP Identifier; {}",
        ctx()
    );
    assert_eq!(
        info.peer_capabilities,
        open.capabilities,
        "peer capabilities; {}",
        ctx()
    );
    let width = AsnWidth::negotiate(&capabilities, &open.capabilities);
    assert_eq!(
        width == AsnWidth::Four,
        four_octet_local && peer_sent_four,
        "ASN width (RFC 6793 §4.1); {}",
        ctx()
    );
    // §3: the last instance; §5: "with one or more AFIs/SAFIs".
    let mut last_gr_families = None;
    for c in &open.capabilities {
        if let Capability::GracefulRestart { families, .. } = c {
            last_gr_families = Some(families.len());
        }
    }
    let gr = last_gr_families.is_some_and(|n| n > 0);
    assert_eq!(
        fsm.peer_has_graceful_restart(),
        gr,
        "RFC 4724 §3 (last instance), §5 (one or more AFIs/SAFIs); {}",
        ctx()
    );
});
