//! A minimal BMP monitoring station: prints each event and, every few
//! seconds, the size of every monitored peer's RIB views.
//!
//! ```sh
//! cargo run -p ironbgp-bmp --example bmp_station -- 0.0.0.0:11019
//! ```

#![forbid(unsafe_code)]

use std::time::Duration;

use ironbgp_bmp::{Event, Station, StationConfig, StationEvent};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let addr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:11019".into());
    let (tx, mut rx) = mpsc::channel(1024);
    let station = Station::with_events(StationConfig::default(), tx);
    let listener = TcpListener::bind(&addr).await?;
    println!("listening on {addr}");
    let serving = station.clone();
    tokio::spawn(async move { serving.serve(listener).await });

    let mut tick = tokio::time::interval(Duration::from_secs(5));
    loop {
        tokio::select! {
            Some(ev) = rx.recv() => print_event(&ev),
            _ = tick.tick() => print_views(&station),
        }
    }
}

fn print_event(ev: &StationEvent) {
    match ev {
        // One line per UPDATE would drown everything else.
        StationEvent::Message {
            event: Event::RoutesChanged { .. },
            ..
        } => {}
        StationEvent::Message { router, event } => println!("{router}: {event:?}"),
        other => println!("{other:?}"),
    }
}

fn print_views(station: &Station) {
    for router in station.routers() {
        station.with_router(router, |m| {
            let name = m
                .initiation()
                .and_then(ironbgp_bmp::message::Initiation::sys_name)
                .unwrap_or_default();
            for (peer, state) in m.peers() {
                for (rib, view) in state.views() {
                    println!(
                        "{router} ({name}) {peer:?} {rib:?}: {} IPv4, {} IPv6",
                        view.v4.len(),
                        view.v6.len()
                    );
                }
            }
        });
    }
}
