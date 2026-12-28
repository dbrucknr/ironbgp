//! #789, ADR-122: the urgent calls as a caller sees them. The most entries a
//! batch may have, and what a caller that goes away part way leaves. The
//! expectations are the ones the management API documents; the order in which
//! the peer is sent urgent changes is tested in `daemon::urgent_tests`.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use ironbgp_session::message::UpdateMessage;
use ironbgp_types::PeerType;
use tokio::sync::{RwLock, mpsc};
use tonic::{Code, Request};

use super::batch_tests::limits;
use super::*;
use crate::daemon::mutants::{self, Mutant};

const PEER_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const PEER: IpAddr = IpAddr::V4(PEER_ID);

/// A daemon with one Established internal peer whose session's queue has room
/// for one UPDATE.
fn daemon() -> (Arc<RwLock<DaemonState>>, mpsc::Receiver<UpdateMessage>) {
    let cfg: crate::config::Config = toml::from_str(&format!(
        "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n\
         [[peers]]\naddress = \"{PEER}\"\nremote_as = 65001\nexport_default = \"accept\"\n"
    ))
    .unwrap();
    let (tx, rx) = mpsc::channel(1);
    let mut state = DaemonState::new(
        65001,
        cfg.daemon.bgp_id,
        None,
        None,
        None,
        &cfg.peers,
        HashMap::from([(PEER, tx)]),
        vec![],
    );
    state.on_established(PEER, PEER_ID, PeerType::Internal, 65001, 90, &[], None);
    (Arc::new(RwLock::new(state)), rx)
}

fn service(state: &Arc<RwLock<DaemonState>>, holds: batch::Holds) -> OriginationServiceImpl {
    OriginationServiceImpl {
        state: Arc::clone(state),
        instance: NO_INSTANCE.to_owned(),
        holds,
        limit: OriginatedLimit::unlimited(),
    }
}

/// `count` /32s from `first`, each with a MULTI_EXIT_DISC of its own, so that
/// each takes an UPDATE of its own.
fn batch_from(first: Ipv4Addr, count: u32) -> OriginateRoutesRequest {
    let routes = (0..count).map(|i| OriginateRouteRequest {
        prefix: format!("{}/32", Ipv4Addr::from(u32::from(first) + i)),
        next_hop: "192.0.2.1".to_owned(),
        med: Some(u32::from(first) % 7919 * 10_000 + i),
        ..OriginateRouteRequest::default()
    });
    OriginateRoutesRequest {
        routes: routes.collect(),
        expect_daemon_instance_id: None,
    }
}

fn withdrawal_of(batch: &OriginateRoutesRequest) -> WithdrawOriginatedRoutesRequest {
    WithdrawOriginatedRoutesRequest {
        prefixes: batch.routes.iter().map(|r| r.prefix.clone()).collect(),
        expect_daemon_instance_id: None,
    }
}

async fn originated(state: &Arc<RwLock<DaemonState>>) -> usize {
    let listed = OriginationServiceImpl::new(Arc::clone(state))
        .list_originated_routes(Request::new(ListOriginatedRoutesRequest {
            page_size: 0,
            page_token: String::new(),
        }))
        .await;
    listed.unwrap().into_inner().routes.len()
}

/// "At most 1,024 entries; with more, OUT_OF_RANGE, and nothing is applied."
/// An ordinary batch of the same size is taken.
#[tokio::test]
async fn an_urgent_batch_has_at_most_1024_entries() {
    let (state, _rx) = daemon();
    let service = OriginationServiceImpl::new(Arc::clone(&state));
    let first = Ipv4Addr::new(198, 18, 0, 0);
    let (most, over) = (batch_from(first, 1024), batch_from(first, 1025));

    let refused = service
        .originate_urgent_routes(Request::new(over.clone()))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Code::OutOfRange, "{refused:?}");
    assert_eq!(originated(&state).await, 0, "none of a refused batch");

    let taken = service
        .originate_urgent_routes(Request::new(most.clone()))
        .await
        .unwrap();
    assert_eq!(taken.into_inner().count, 1024);
    assert_eq!(originated(&state).await, 1024);

    service
        .originate_routes(Request::new(over.clone()))
        .await
        .unwrap();
    assert_eq!(originated(&state).await, 1025);
    let refused = service
        .withdraw_urgent_routes(Request::new(withdrawal_of(&over)))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Code::OutOfRange, "{refused:?}");
    assert_eq!(originated(&state).await, 1025, "none of a refused batch");

    let taken = service
        .withdraw_urgent_routes(Request::new(withdrawal_of(&most)))
        .await
        .unwrap();
    assert_eq!(taken.into_inner().count, 1024);
    assert_eq!(originated(&state).await, 1);
}

/// A caller that goes away after two holds of its urgent batch: what those
/// applied is urgent all the same. The class goes with each entry as it is
/// applied, not with the end of the call.
async fn what_a_cancelled_call_applied_is_urgent() {
    let (state, mut rx) = daemon();
    let ordinary = OriginationServiceImpl::new(Arc::clone(&state));
    let backlog = batch_from(Ipv4Addr::new(100, 64, 0, 0), 200);
    ordinary
        .originate_routes(Request::new(backlog))
        .await
        .unwrap();

    let (between, mut paused) = mpsc::channel(1);
    let urgent = service(
        &state,
        batch::Holds {
            limits: limits(4),
            between: Some(between),
            ..batch::Holds::default()
        },
    );
    let blocks = batch_from(Ipv4Addr::new(198, 18, 0, 0), 20);
    let mut call = Box::pin(urgent.originate_urgent_routes(Request::new(blocks)));
    for hold in 1..=2 {
        let pause: batch::Between = tokio::select! {
            _ = &mut call => panic!("the batch finished"),
            pause = paused.recv() => pause.unwrap(),
        };
        assert_eq!(pause.applied, 4 * hold);
        if hold == 1 {
            pause.resume.send(()).unwrap();
        }
    }
    drop(call);

    // Three urgent UPDATEs to one of the rest: 8 urgent ones are among the
    // first 10, after what was in the session's queue already.
    let mut sent = Vec::new();
    while sent.len() < 12 {
        if let Ok(update) = rx.try_recv() {
            sent.extend(update.announced.iter().map(ToString::to_string));
        }
        let mut state = state.write().await;
        for request in state.room.take() {
            state.on_room(request.peer, request.generation);
        }
    }
    let blocks = sent.iter().filter(|p| p.starts_with("198.18.")).count();
    assert_eq!(blocks, 8, "{sent:?}");
}

#[tokio::test]
async fn an_urgent_call_cancelled_part_way_leaves_urgent_changes() {
    what_a_cancelled_call_applied_is_urgent().await;
}

#[tokio::test]
#[should_panic(expected = "left == right")]
async fn control_a_cancelled_calls_changes_are_ordinary() {
    let _on = mutants::activate(Mutant::UrgentIsOrdinary);
    what_a_cancelled_call_applied_is_urgent().await;
}
