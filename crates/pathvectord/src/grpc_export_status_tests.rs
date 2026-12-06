//! `GetExportStatus` through the gRPC handler (#359, ADR-065): its status
//! codes, its bounds, and its holds of the state lock.
//!
//! The expected codes are the proto's (`OriginationService.GetExportStatus`):
//! INVALID_ARGUMENT for a malformed address or prefix, or for no prefixes or
//! more than 1,024; NOT_FOUND for a peer that is not configured;
//! FAILED_PRECONDITION for an `expect_*_generation` that is not current. The
//! hold bound is the pump's (`outbound_queue::HOLD_TIME`): a reader keeps a
//! writer waiting no longer than a pump does.
//!
//! Negative control: `Mutant::PageInOneHold` reads the whole request in one
//! hold, and `a_full_request_is_read_in_bounded_holds` fails on its count.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use pathvector_rib::RouteBuilder;
use pathvector_session::message::Capability;
use pathvector_types::{AfiSafi, AsPath, NextHop, Nlri, Origin, PeerType};
use tokio::sync::{RwLock, mpsc};
use tonic::{Code, Request};

use super::*;
use crate::daemon::export_status::{CHUNK, MAX_PREFIXES};
use crate::daemon::mutants::{Mutant, activate};
use crate::daemon::outbound_queue::HOLD_TIME;

const PEER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 10);

fn state() -> Arc<RwLock<DaemonState>> {
    let cfg: crate::config::Config = toml::from_str(&format!(
        "[daemon]\nlocal_as = 64496\nbgp_id = \"192.0.2.1\"\n\
         [[peers]]\naddress = \"{PEER}\"\nremote_as = 64497\nexport_default = \"accept\"\n"
    ))
    .unwrap();
    let senders = cfg
        .peers
        .iter()
        .map(|p| (p.address, mpsc::channel(64).0))
        .collect();
    Arc::new(RwLock::new(DaemonState::new(
        64496,
        cfg.daemon.bgp_id,
        None,
        None,
        None,
        &cfg.peers,
        senders,
        vec![],
    )))
}

fn ask(peer: &str, prefixes: Vec<String>) -> Request<proto::GetExportStatusRequest> {
    Request::new(proto::GetExportStatusRequest {
        peer_address: peer.into(),
        prefixes,
        ..Default::default()
    })
}

/// `n` host prefixes in 2001:db8::/32.
fn prefixes(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("2001:db8::{i:x}/128")).collect()
}

async fn code(
    service: &impl OriginationService,
    request: Request<proto::GetExportStatusRequest>,
) -> Code {
    service
        .get_export_status(request)
        .await
        .expect_err("refused")
        .code()
}

#[tokio::test]
async fn each_refusal_has_its_documented_code() {
    let state = state();
    let service = origination_service(Arc::clone(&state));
    let peer = PEER.to_string();

    assert_eq!(
        code(&service, ask("not-an-address", prefixes(1))).await,
        Code::InvalidArgument
    );
    assert_eq!(
        code(&service, ask(&peer, vec!["203.0.113.0/33".into()])).await,
        Code::InvalidArgument
    );
    assert_eq!(
        code(&service, ask(&peer, vec![])).await,
        Code::InvalidArgument,
        "no prefixes"
    );
    assert_eq!(
        code(&service, ask(&peer, prefixes(MAX_PREFIXES + 1))).await,
        Code::InvalidArgument,
        "one over the limit"
    );
    assert_eq!(
        code(&service, ask("192.0.2.99", prefixes(1))).await,
        Code::NotFound
    );
    let pinned = Request::new(proto::GetExportStatusRequest {
        peer_address: peer.clone(),
        prefixes: prefixes(1),
        expect_session_generation: Some(7),
        ..Default::default()
    });
    assert_eq!(code(&service, pinned).await, Code::FailedPrecondition);

    // At the limit, every prefix is answered, in order.
    let response = service
        .get_export_status(ask(&peer, prefixes(MAX_PREFIXES)))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.statuses.len(), MAX_PREFIXES);
    assert_eq!(response.statuses[1].prefix, "2001:db8::1/128");
    let scope = response.scope.unwrap();
    assert_eq!(scope.peer_address, peer);
    assert!(!scope.established);
    assert_eq!(
        scope.daemon_instance_id,
        state.read().await.instance_id.to_string()
    );
}

/// A request of the most prefixes, against an established peer and a
/// table of 100,000 originated routes, is read in several holds of the
/// shared lock, each within the pump's 2 ms (CPU time: a loaded machine can
/// deschedule the thread mid-hold, TESTING_LESSONS 5), with a tolerance for
/// an unoptimised build.
#[tokio::test]
async fn a_full_request_is_read_in_bounded_holds() {
    let holds = traced_holds().await;
    let most = holds.iter().max().copied().unwrap();
    eprintln!("{} holds, most CPU {most:?}", holds.len());
    assert!(
        holds.len() >= MAX_PREFIXES / CHUNK,
        "{} holds for {MAX_PREFIXES} prefixes",
        holds.len()
    );
    // The time is read every 64 prefixes, so a hold can pass HOLD_TIME by
    // what 64 take; unoptimised, and on a loaded runner, more.
    let tolerance = Duration::from_millis(40);
    assert!(most <= HOLD_TIME + tolerance, "{most:?}");
}

#[tokio::test]
#[should_panic(expected = "holds for")]
async fn control_a_full_request_in_one_hold() {
    let _mutant = activate(Mutant::PageInOneHold);
    let holds = traced_holds().await;
    assert!(
        holds.len() >= MAX_PREFIXES / CHUNK,
        "{} holds for",
        holds.len()
    );
}

fn host(i: u32) -> std::net::Ipv6Addr {
    std::net::Ipv6Addr::from(0x2001_0db8_0000_0000_0000_0000_0000_0000_u128 + u128::from(i))
}

/// The CPU time of each hold a full request took.
async fn traced_holds() -> Vec<Duration> {
    const ROUTES: u32 = 100_000;
    let state = state();
    {
        let mut s = state.write().await;
        Arc::make_mut(&mut s.rib).local_ipv6 = Some("2001:db8::20".parse().unwrap());
        s.on_established(
            IpAddr::V4(PEER),
            PEER,
            PeerType::External,
            64497,
            90,
            &[Capability::MultiProtocol(AfiSafi::IPV6_UNICAST)],
            Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20))),
        );
        s.originate_routes_v6(
            (0..ROUTES)
                .map(|i| {
                    let nlri = Nlri::new(host(i), 128).unwrap();
                    RouteBuilder::new(nlri, Origin::Igp, AsPath::new())
                        .next_hop(NextHop::V6("2001:db8:1::1".parse().unwrap()))
                        .peer_type(PeerType::Local)
                        .build()
                })
                .collect(),
        );
    }
    let asked: Vec<String> = (0..u32::try_from(MAX_PREFIXES).unwrap())
        .map(|i| format!("{}/128", host(i * 97)))
        .collect();
    let service = origination_service(Arc::clone(&state));
    let tracing = crate::lock_timing::trace::start(&state);
    let response = service
        .get_export_status(ask(&PEER.to_string(), asked))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.statuses.len(), MAX_PREFIXES);
    assert!(response.statuses.iter().all(|s| s.originated));
    tracing
        .holds()
        .iter()
        .filter(|h| h.kind == "export_status")
        .map(|h| h.cpu.expect("released on the thread that took it"))
        .collect()
}
