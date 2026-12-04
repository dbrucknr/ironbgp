//! Live-updating TUI dashboard using [`ratatui`] and [`crossterm`].
//!
//! The dashboard renders two panes:
//!
//! ```text
//! ┌─ Peers ─────────────────────────────────────────────────────────┐
//! │ ADDRESS     REMOTE-AS  TYPE  STATE        UPTIME   RCV  ACC ADV │
//! │ 10.0.0.1    65001      eBGP  Established  00:03:45   5    4   3 │
//! └─────────────────────────────────────────────────────────────────┘
//! ┌─ Routes ────────────────────────────────────────────────────────┐
//! │ PREFIX           PEER       NEXT-HOP  AS-PATH   ORIGIN  MED    │
//! │ 192.168.1.0/24   10.0.0.1   10.0.0.1  65001     IGP     —     │
//! └─────────────────────────────────────────────────────────────────┘
//!  Daemon: http://127.0.0.1:50051 | ● Live | q: quit
//! ```
//!
//! The dashboard subscribes to the daemon's `WatchPeers` and `WatchRoutes`
//! streaming RPCs and reads the keyboard as crossterm's [`EventStream`], so
//! all three inputs are streams awaited in one `select!`: nothing polls.
//! Events are applied as they arrive; the screen is redrawn at most once per
//! [`FRAME`], and only when something changed, so a burst such as a full
//! table load costs a few redraws rather than one per route.
//! Press `q` or `Ctrl-C` to exit and restore the terminal.

use std::{collections::BTreeMap, io, net::IpAddr, time::Duration};

use crossterm::{
    event::{Event, EventStream, KeyCode, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use futures::{Stream, StreamExt as _};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table},
};
use tokio::time::MissedTickBehavior;

use pathvector_client::{
    PathvectorClient,
    error::ClientError,
    types::{PeerEvent, PeerState, Prefix, Route, RouteEvent, SessionState},
};

use crate::{
    client_trait::DaemonClient,
    error::CliError,
    output::{format_as_path, format_opt_u32, format_uptime},
};

/// The shortest time between two redraws: about 30 frames a second.
const FRAME: Duration = Duration::from_millis(33);

// ── Terminal guard ────────────────────────────────────────────────────────────

/// RAII guard that restores the terminal on drop, even if the dashboard panics.
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self, CliError> {
        enable_raw_mode()?;
        let mut stdout = std::io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(std::io::stdout(), LeaveAlternateScreen);
    }
}

// ── Dashboard state ───────────────────────────────────────────────────────────

/// Orders the routes pane: by address family and address, then by length.
/// The prefix's text comes last so that two spellings of one IPv6 prefix stay
/// two entries, as [`Prefix`] equality compares text.
pub(crate) type RouteKey = (IpAddr, u8, Prefix);

fn route_key(prefix: Prefix) -> RouteKey {
    (prefix.address(), prefix.length(), prefix)
}

pub(crate) struct DashboardState {
    pub(crate) peers: Vec<PeerState>,
    /// Keyed by prefix, so an update or withdrawal is a lookup rather than a
    /// scan: a full table holds hundreds of thousands of routes.
    pub(crate) routes: BTreeMap<RouteKey, Route>,
    /// Set when a stream failed. A watch stream ends at its first error, so
    /// the pane it fed is out of date from then on and this is never cleared.
    pub(crate) last_error: Option<String>,
    /// Set when the `WatchPeers` stream ended, cleanly or after an error. The
    /// peers pane no longer updates from then on.
    pub(crate) peer_stream_ended: bool,
    /// Set when the `WatchRoutes` stream ended, cleanly or after an error. The
    /// routes pane no longer updates from then on.
    pub(crate) route_stream_ended: bool,
}

impl DashboardState {
    pub(crate) fn new() -> Self {
        Self {
            peers: Vec::new(),
            routes: BTreeMap::new(),
            last_error: None,
            peer_stream_ended: false,
            route_stream_ended: false,
        }
    }

    /// Names the watch streams that have ended, for the status bar, or `None`
    /// while both still deliver events.
    pub(crate) fn ended_streams(&self) -> Option<&'static str> {
        match (self.peer_stream_ended, self.route_stream_ended) {
            (false, false) => None,
            (true, false) => Some("peer stream ended"),
            (false, true) => Some("route stream ended"),
            (true, true) => Some("peer and route streams ended"),
        }
    }

    /// Apply a single event from the `WatchPeers` stream.
    ///
    /// - `Current` / `Changed` — upsert the peer by address.
    /// - `Removed` — remove the peer with the matching address.
    /// - `EndInitial` — no-op; the snapshot phase is complete.
    /// - `Err` — record the error message in `last_error`.
    pub(crate) fn apply_peer_event(&mut self, event: Result<PeerEvent, ClientError>) {
        match event {
            Err(e) => self.last_error = Some(e.to_string()),
            Ok(PeerEvent::Current(p) | PeerEvent::Changed(p)) => {
                if let Some(slot) = self.peers.iter_mut().find(|x| x.address == p.address) {
                    *slot = p;
                } else {
                    self.peers.push(p);
                }
            }
            Ok(PeerEvent::Removed(p)) => self.peers.retain(|x| x.address != p.address),
            Ok(_) => {}
        }
    }

    /// Apply a single event from the `WatchRoutes` stream.
    ///
    /// - `Current` / `Announced` — upsert the route by prefix.
    /// - `Withdrawn` — remove the route with the matching prefix.
    /// - `EndInitial` — no-op; the snapshot phase is complete.
    /// - `Err` — record the error message in `last_error`.
    pub(crate) fn apply_route_event(&mut self, event: Result<RouteEvent, ClientError>) {
        match event {
            Err(e) => self.last_error = Some(e.to_string()),
            Ok(RouteEvent::Current(r) | RouteEvent::Announced(r)) => {
                self.routes.insert(route_key(r.prefix.clone()), r);
            }
            Ok(RouteEvent::Withdrawn(prefix)) => {
                self.routes.remove(&route_key(prefix));
            }
            Ok(_) => {}
        }
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Run the live dashboard.  Returns when the user presses `q` or `Ctrl-C`.
///
/// Subscribes to `WatchPeers` and `WatchRoutes` before entering raw terminal
/// mode so that connection errors surface in the normal terminal rather than
/// corrupting the display.
pub async fn run_dashboard(mut client: PathvectorClient, addr: String) -> Result<(), CliError> {
    // Subscribe before raw mode — errors are visible in the normal terminal.
    let mut peer_stream = client.watch_peers().await?;
    let mut route_stream = client.watch_routes(None).await?;

    let _guard = TerminalGuard::enter()?;
    // Declared after the guard so it is dropped first: dropping it stops
    // crossterm's reader before the terminal leaves raw mode, and nothing is
    // left running that the runtime's shutdown would wait for (issue #418).
    let mut keys = EventStream::new();
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    run_loop(
        &mut DashboardState::new(),
        &mut keys,
        &mut peer_stream,
        &mut route_stream,
        |state| {
            terminal.draw(|f| render(f, state, &addr))?;
            Ok(())
        },
    )
    .await
}

/// Applies inputs to `state` until the user quits, calling `draw` at most
/// once per [`FRAME`] and only after something changed.
///
/// The frame timer is awaited only while a change is waiting to be drawn, so
/// an idle dashboard does not wake up. After an idle spell the first change is
/// drawn at once; within a burst, changes are drawn together.
async fn run_loop<K, P, R, D>(
    state: &mut DashboardState,
    keys: &mut K,
    peer_stream: &mut P,
    route_stream: &mut R,
    mut draw: D,
) -> Result<(), CliError>
where
    K: Stream<Item = io::Result<Event>> + Unpin,
    P: Stream<Item = Result<PeerEvent, ClientError>> + Unpin,
    R: Stream<Item = Result<RouteEvent, ClientError>> + Unpin,
    D: FnMut(&DashboardState) -> Result<(), CliError>,
{
    let mut frames = tokio::time::interval(FRAME);
    frames.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut dirty = true;

    loop {
        tokio::select! {
            // Drawing first: a stream that is always ready must not starve it.
            biased;
            _ = frames.tick(), if dirty => {
                draw(state)?;
                dirty = false;
            }
            flow = next_step(state, keys, peer_stream, route_stream) => match flow? {
                Flow::Quit => return Ok(()),
                Flow::Changed => dirty = true,
                Flow::Unchanged => {}
            },
        }
    }
}

/// What a step did.
#[derive(Debug, PartialEq, Eq)]
enum Flow {
    /// The screen is out of date.
    Changed,
    /// Nothing visible changed.
    Unchanged,
    /// The user asked to quit, or the keyboard is gone.
    Quit,
}

/// Waits for the next terminal event or watch event and applies it to `state`.
///
/// A watch stream that ends (`None`) is recorded in `state` and not polled
/// again, so the status bar stops claiming the dashboard is live (issue #409).
/// When the keyboard stream ends nothing could quit the dashboard any more, so
/// it quits; a keyboard read error is returned. Generic over the streams so
/// tests can drive it without a daemon or a terminal. Every branch is
/// cancel-safe, so [`run_loop`] may drop a pending step to draw.
async fn next_step<K, P, R>(
    state: &mut DashboardState,
    keys: &mut K,
    peer_stream: &mut P,
    route_stream: &mut R,
) -> Result<Flow, CliError>
where
    K: Stream<Item = io::Result<Event>> + Unpin,
    P: Stream<Item = Result<PeerEvent, ClientError>> + Unpin,
    R: Stream<Item = Result<RouteEvent, ClientError>> + Unpin,
{
    let flow = tokio::select! {
        event = keys.next() => match event {
            Some(Ok(Event::Key(key))) => match (key.code, key.modifiers) {
                (KeyCode::Char('q'), _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                    Flow::Quit
                }
                _ => Flow::Unchanged,
            },
            Some(Ok(Event::Resize(..))) => Flow::Changed,
            Some(Ok(_)) => Flow::Unchanged,
            Some(Err(e)) => return Err(e.into()),
            None => Flow::Quit,
        },
        event = peer_stream.next(), if !state.peer_stream_ended => {
            match event {
                Some(event) => state.apply_peer_event(event),
                None => state.peer_stream_ended = true,
            }
            Flow::Changed
        }
        event = route_stream.next(), if !state.route_stream_ended => {
            match event {
                Some(event) => state.apply_route_event(event),
                None => state.route_stream_ended = true,
            }
            Flow::Changed
        }
    };
    Ok(flow)
}

// ── Rendering ─────────────────────────────────────────────────────────────────

fn render(f: &mut Frame, state: &DashboardState, addr: &str) {
    let area = f.area();

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(30),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(area);

    render_peers(f, state, chunks[0]);
    render_routes(f, state, chunks[1]);
    render_status_bar(f, state, addr, chunks[2]);
}

fn render_peers(f: &mut Frame, state: &DashboardState, area: ratatui::layout::Rect) {
    let header_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    let header = Row::new([
        Cell::from("ADDRESS"),
        Cell::from("REMOTE-AS"),
        Cell::from("TYPE"),
        Cell::from("STATE"),
        Cell::from("UPTIME"),
        Cell::from("RCV"),
        Cell::from("ACC"),
        Cell::from("ADV"),
    ])
    .style(header_style);

    let rows: Vec<Row> = state
        .peers
        .iter()
        .map(|p| {
            let state_style = if p.session_state == SessionState::Established {
                Style::default().fg(Color::Green)
            } else {
                Style::default().fg(Color::Yellow)
            };
            Row::new([
                Cell::from(p.address.to_string()),
                Cell::from(p.remote_as.to_string()),
                Cell::from(peer_type_str(p)),
                Cell::from(session_state_str(p)).style(state_style),
                Cell::from(format_uptime(p.uptime_seconds)),
                Cell::from(p.prefixes_received.to_string()),
                Cell::from(p.prefixes_accepted.to_string()),
                Cell::from(p.prefixes_advertised.to_string()),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(16),
            Constraint::Length(10),
            Constraint::Length(5),
            Constraint::Length(12),
            Constraint::Length(9),
            Constraint::Length(5),
            Constraint::Length(5),
            Constraint::Length(5),
        ],
    )
    .header(header)
    .block(Block::default().borders(Borders::ALL).title(" Peers "));

    f.render_widget(table, area);
}

fn render_routes(f: &mut Frame, state: &DashboardState, area: ratatui::layout::Rect) {
    let header_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    let header = Row::new([
        Cell::from("PREFIX"),
        Cell::from("PEER"),
        Cell::from("NEXT-HOP"),
        Cell::from("AS-PATH"),
        Cell::from("ORIGIN"),
        Cell::from("MED"),
    ])
    .style(header_style);

    // Only the rows that fit: the table does not scroll, and a full table
    // would otherwise build hundreds of thousands of rows per frame. Two
    // border lines and the header take the rest of the area.
    let visible = usize::from(area.height.saturating_sub(3));
    let rows: Vec<Row> = state
        .routes
        .values()
        .take(visible)
        .map(|r| {
            let next_hop = r
                .next_hop
                .map_or_else(|| "\u{2014}".to_owned(), |ip| ip.to_string());
            Row::new([
                Cell::from(r.prefix.to_string()),
                Cell::from(
                    r.peer_address
                        .map_or_else(|| "local".to_owned(), |a| a.to_string()),
                ),
                Cell::from(next_hop),
                Cell::from(format_as_path(&r.as_path)),
                Cell::from(format_origin(r.origin)),
                Cell::from(format_opt_u32(r.med)),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(20),
            Constraint::Length(16),
            Constraint::Length(16),
            Constraint::Min(20),
            Constraint::Length(7),
            Constraint::Length(6),
        ],
    )
    .header(header)
    .block(Block::default().borders(Borders::ALL).title(" Routes "));

    f.render_widget(table, area);
}

fn render_status_bar(
    f: &mut Frame,
    state: &DashboardState,
    addr: &str,
    area: ratatui::layout::Rect,
) {
    let text = build_status_bar_line(addr, state.last_error.as_deref(), state.ended_streams());
    let paragraph = Paragraph::new(text).style(Style::default().fg(Color::DarkGray));
    f.render_widget(paragraph, area);
}

// ── Small helpers ─────────────────────────────────────────────────────────────

/// Build the status-bar [`Line`] from pure inputs.
///
/// Extracted from `render_status_bar` so the render path can be tested without
/// terminal I/O. An error takes precedence over `ended`, the names of the
/// watch streams that ended (from [`DashboardState::ended_streams`]); either
/// one replaces the "Live" indicator.
pub(crate) fn build_status_bar_line(
    addr: &str,
    error: Option<&str>,
    ended: Option<&str>,
) -> Line<'static> {
    if let Some(err) = error {
        Line::from(vec![
            Span::styled(" error: ", Style::default().fg(Color::Red)),
            Span::raw(err.to_owned()),
            Span::raw(" | not updating | q: quit"),
        ])
    } else if let Some(ended) = ended {
        Line::from(vec![
            Span::raw(format!(" Daemon: {addr} | ")),
            Span::styled(format!("○ {ended}"), Style::default().fg(Color::Yellow)),
            Span::raw(" | "),
            Span::styled("q", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(": quit"),
        ])
    } else {
        Line::from(vec![
            Span::raw(format!(" Daemon: {addr} | ")),
            Span::styled("● Live", Style::default().fg(Color::Green)),
            Span::raw(" | "),
            Span::styled("q", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(": quit"),
        ])
    }
}

fn peer_type_str(p: &PeerState) -> &'static str {
    match p.peer_type {
        Some(pathvector_client::types::PeerType::External) => "eBGP",
        Some(pathvector_client::types::PeerType::Internal) => "iBGP",
        _ => "\u{2014}",
    }
}

fn session_state_str(p: &PeerState) -> &'static str {
    match p.session_state {
        SessionState::Established => "Established",
        SessionState::Idle => "Idle",
        _ => "Unknown",
    }
}

fn format_origin(origin: pathvector_client::types::Origin) -> &'static str {
    match origin {
        pathvector_client::types::Origin::Igp => "IGP",
        pathvector_client::types::Origin::Egp => "EGP",
        _ => "?",
    }
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use pathvector_client::types::{
        AsSegment, AsSegmentType, Origin, PeerEvent, PeerState, PeerType, RouteEvent, SessionState,
    };

    use super::*;

    // ── Fixture helpers ───────────────────────────────────────────────────────

    fn make_peer(
        address: Ipv4Addr,
        session_state: SessionState,
        peer_type: Option<PeerType>,
    ) -> PeerState {
        PeerState {
            address: IpAddr::V4(address),
            remote_as: 65001,
            local_as: 65002,
            session_state,
            peer_type,
            hold_time: 90,
            uptime_seconds: 0,
            prefixes_received: 0,
            prefixes_accepted: 0,
            prefixes_advertised: 0,
            eor_ipv4_received: false,
            eor_ipv6_received: false,
            peer_gr_restart_time: 0,
            configured_role: None,
            negotiated_role: None,
            originated_next_hop_v6: pathvector_client::types::OriginatedNextHop::default(),
            originated_next_hop_v4: pathvector_client::types::OriginatedNextHop::default(),
        }
    }

    fn make_route(prefix: &str, peer: Ipv4Addr) -> Route {
        Route {
            prefix: prefix.parse().unwrap(),
            peer_address: Some(IpAddr::V4(peer)),
            peer_type: PeerType::External,
            next_hop: None,
            as_path: vec![AsSegment {
                kind: AsSegmentType::Sequence,
                asns: vec![65001],
            }],
            origin: Origin::Igp,
            local_pref: None,
            med: None,
            communities: vec![],
            large_communities: vec![],
            extended_communities: vec![],
            atomic_aggregate: false,
            aggregator: None,
            next_hop_required: false,
            advertised_next_hops: Vec::new(),
        }
    }

    // These helpers return Result<_, ClientError> to match the apply_* method
    // signatures exactly — the Ok wrapping is intentional.
    #[allow(clippy::unnecessary_wraps)]
    fn peer_event(
        kind: fn(PeerState) -> PeerEvent,
        peer: PeerState,
    ) -> Result<PeerEvent, ClientError> {
        Ok(kind(peer))
    }

    #[allow(clippy::unnecessary_wraps)]
    fn end_initial_peer() -> Result<PeerEvent, ClientError> {
        Ok(PeerEvent::EndInitial)
    }

    #[allow(clippy::unnecessary_wraps)]
    fn route_announced(r: Route) -> Result<RouteEvent, ClientError> {
        Ok(RouteEvent::Announced(r))
    }

    #[allow(clippy::unnecessary_wraps)]
    fn route_current(r: Route) -> Result<RouteEvent, ClientError> {
        Ok(RouteEvent::Current(r))
    }

    #[allow(clippy::unnecessary_wraps)]
    fn route_withdrawn(prefix: &str) -> Result<RouteEvent, ClientError> {
        Ok(RouteEvent::Withdrawn(prefix.parse().unwrap()))
    }

    #[allow(clippy::unnecessary_wraps)]
    fn end_initial_route() -> Result<RouteEvent, ClientError> {
        Ok(RouteEvent::EndInitial)
    }

    fn first_route(state: &DashboardState) -> &Route {
        state.routes.values().next().expect("a route")
    }

    fn rpc_error() -> ClientError {
        ClientError::Rpc(tonic::Status::unavailable("daemon down"))
    }

    // ── DashboardState::new ───────────────────────────────────────────────────

    #[test]
    fn dashboard_state_new_is_empty() {
        let s = DashboardState::new();
        assert!(s.peers.is_empty());
        assert!(s.routes.is_empty());
        assert!(s.last_error.is_none());
        assert!(s.ended_streams().is_none());
    }

    // ── apply_peer_event ─────────────────────────────────────────────────────

    #[test]
    fn apply_peer_current_inserts_new_peer() {
        let mut state = DashboardState::new();
        let p = make_peer(
            Ipv4Addr::new(10, 0, 0, 1),
            SessionState::Established,
            Some(PeerType::External),
        );
        state.apply_peer_event(peer_event(PeerEvent::Current, p));
        assert_eq!(state.peers.len(), 1);
        assert!(state.last_error.is_none());
    }

    #[test]
    fn apply_peer_changed_updates_existing_peer() {
        let mut state = DashboardState::new();
        let addr = Ipv4Addr::new(10, 0, 0, 1);
        let p1 = make_peer(addr, SessionState::Idle, None);
        state.apply_peer_event(peer_event(PeerEvent::Current, p1));
        assert_eq!(state.peers[0].session_state, SessionState::Idle);

        let p2 = make_peer(addr, SessionState::Established, Some(PeerType::External));
        state.apply_peer_event(peer_event(PeerEvent::Changed, p2));
        // Same peer, not a second entry.
        assert_eq!(state.peers.len(), 1);
        assert_eq!(state.peers[0].session_state, SessionState::Established);
    }

    #[test]
    fn apply_peer_changed_different_address_inserts() {
        let mut state = DashboardState::new();
        let p1 = make_peer(
            Ipv4Addr::new(10, 0, 0, 1),
            SessionState::Established,
            Some(PeerType::External),
        );
        let p2 = make_peer(
            Ipv4Addr::new(10, 0, 0, 2),
            SessionState::Established,
            Some(PeerType::Internal),
        );
        state.apply_peer_event(peer_event(PeerEvent::Current, p1));
        state.apply_peer_event(peer_event(PeerEvent::Changed, p2));
        assert_eq!(state.peers.len(), 2);
    }

    #[test]
    fn apply_peer_end_initial_is_noop() {
        let mut state = DashboardState::new();
        state.apply_peer_event(end_initial_peer());
        assert!(state.peers.is_empty());
        assert!(state.last_error.is_none());
    }

    #[test]
    fn apply_peer_error_sets_last_error() {
        let mut state = DashboardState::new();
        state.apply_peer_event(Err(rpc_error()));
        assert!(state.last_error.is_some());
        assert!(state.last_error.as_deref().unwrap().contains("daemon down"));
    }

    #[test]
    fn apply_peer_success_keeps_last_error() {
        let mut state = DashboardState::new();
        state.apply_peer_event(Err(rpc_error()));
        assert!(state.last_error.is_some());

        let p = make_peer(
            Ipv4Addr::new(10, 0, 0, 1),
            SessionState::Established,
            Some(PeerType::External),
        );
        state.apply_peer_event(peer_event(PeerEvent::Current, p));
        assert!(state.last_error.as_deref().unwrap().contains("daemon down"));
    }

    #[test]
    fn apply_peer_removed_deletes_peer() {
        let mut state = DashboardState::new();
        let addr = Ipv4Addr::new(10, 0, 0, 1);
        let p = make_peer(addr, SessionState::Established, Some(PeerType::External));
        state.apply_peer_event(peer_event(PeerEvent::Current, p.clone()));
        assert_eq!(state.peers.len(), 1);

        state.apply_peer_event(peer_event(PeerEvent::Removed, p));
        assert!(state.peers.is_empty());
        assert!(state.last_error.is_none());
    }

    #[test]
    fn apply_peer_removed_only_deletes_matching_address() {
        let mut state = DashboardState::new();
        let addr1 = Ipv4Addr::new(10, 0, 0, 1);
        let addr2 = Ipv4Addr::new(10, 0, 0, 2);
        let p1 = make_peer(addr1, SessionState::Established, Some(PeerType::External));
        let p2 = make_peer(addr2, SessionState::Established, Some(PeerType::External));
        state.apply_peer_event(peer_event(PeerEvent::Current, p1.clone()));
        state.apply_peer_event(peer_event(PeerEvent::Current, p2));
        assert_eq!(state.peers.len(), 2);

        state.apply_peer_event(peer_event(PeerEvent::Removed, p1));
        assert_eq!(state.peers.len(), 1);
        assert_eq!(state.peers[0].address, std::net::IpAddr::V4(addr2));
    }

    #[test]
    fn apply_peer_removed_unknown_address_is_noop() {
        let mut state = DashboardState::new();
        let addr1 = Ipv4Addr::new(10, 0, 0, 1);
        let addr2 = Ipv4Addr::new(10, 0, 0, 2);
        let p1 = make_peer(addr1, SessionState::Established, Some(PeerType::External));
        state.apply_peer_event(peer_event(PeerEvent::Current, p1));
        assert_eq!(state.peers.len(), 1);

        // Removed event for an address that was never added — no-op.
        let ghost = make_peer(addr2, SessionState::Idle, None);
        state.apply_peer_event(peer_event(PeerEvent::Removed, ghost));
        assert_eq!(state.peers.len(), 1);
    }

    // ── apply_route_event ────────────────────────────────────────────────────

    #[test]
    fn apply_route_current_inserts_new_route() {
        let mut state = DashboardState::new();
        let r = make_route("10.0.0.0/8", Ipv4Addr::new(10, 0, 0, 1));
        state.apply_route_event(route_current(r));
        assert_eq!(state.routes.len(), 1);
        assert!(state.last_error.is_none());
    }

    #[test]
    fn apply_route_announced_inserts_new_route() {
        let mut state = DashboardState::new();
        let r = make_route("192.0.2.0/24", Ipv4Addr::new(10, 0, 0, 1));
        state.apply_route_event(route_announced(r));
        assert_eq!(state.routes.len(), 1);
    }

    #[test]
    fn apply_route_announced_updates_existing_prefix() {
        let mut state = DashboardState::new();
        let prefix = "10.0.0.0/8";
        let r1 = make_route(prefix, Ipv4Addr::new(10, 0, 0, 1));
        state.apply_route_event(route_announced(r1));

        let mut r2 = make_route(prefix, Ipv4Addr::new(10, 0, 0, 2));
        r2.med = Some(100);
        state.apply_route_event(route_announced(r2));

        // Same prefix — updated in place, not duplicated.
        assert_eq!(state.routes.len(), 1);
        assert_eq!(first_route(&state).med, Some(100));
    }

    #[test]
    fn apply_route_withdrawn_removes_route() {
        let mut state = DashboardState::new();
        let prefix = "10.0.0.0/8";
        state.apply_route_event(route_announced(make_route(
            prefix,
            Ipv4Addr::new(10, 0, 0, 1),
        )));
        assert_eq!(state.routes.len(), 1);

        state.apply_route_event(route_withdrawn(prefix));
        assert!(state.routes.is_empty());
        assert!(state.last_error.is_none());
    }

    #[test]
    fn apply_route_withdrawn_unknown_prefix_is_noop() {
        let mut state = DashboardState::new();
        state.apply_route_event(route_announced(make_route(
            "10.0.0.0/8",
            Ipv4Addr::new(10, 0, 0, 1),
        )));
        state.apply_route_event(route_withdrawn("192.0.2.0/24")); // not present
        assert_eq!(state.routes.len(), 1); // original route untouched
    }

    #[test]
    fn apply_route_withdrawn_only_removes_matching_prefix() {
        let mut state = DashboardState::new();
        state.apply_route_event(route_announced(make_route(
            "10.0.0.0/8",
            Ipv4Addr::new(10, 0, 0, 1),
        )));
        state.apply_route_event(route_announced(make_route(
            "172.16.0.0/12",
            Ipv4Addr::new(10, 0, 0, 1),
        )));
        state.apply_route_event(route_withdrawn("10.0.0.0/8"));
        assert_eq!(state.routes.len(), 1);
        assert_eq!(first_route(&state).prefix, "172.16.0.0/12");
    }

    #[test]
    fn apply_route_end_initial_is_noop() {
        let mut state = DashboardState::new();
        state.apply_route_event(end_initial_route());
        assert!(state.routes.is_empty());
        assert!(state.last_error.is_none());
    }

    #[test]
    fn apply_route_error_sets_last_error() {
        let mut state = DashboardState::new();
        state.apply_route_event(Err(rpc_error()));
        assert!(state.last_error.is_some());
    }

    #[test]
    fn apply_route_success_keeps_last_error() {
        let mut state = DashboardState::new();
        state.apply_route_event(Err(rpc_error()));
        state.apply_route_event(route_announced(make_route(
            "10.0.0.0/8",
            Ipv4Addr::new(10, 0, 0, 1),
        )));
        assert!(state.last_error.as_deref().unwrap().contains("daemon down"));
    }

    // ── Helper functions ─────────────────────────────────────────────────────

    #[test]
    fn peer_type_str_external() {
        let p = make_peer(
            Ipv4Addr::new(10, 0, 0, 1),
            SessionState::Established,
            Some(PeerType::External),
        );
        assert_eq!(peer_type_str(&p), "eBGP");
    }

    #[test]
    fn peer_type_str_internal() {
        let p = make_peer(
            Ipv4Addr::new(10, 0, 0, 1),
            SessionState::Established,
            Some(PeerType::Internal),
        );
        assert_eq!(peer_type_str(&p), "iBGP");
    }

    #[test]
    fn peer_type_str_none() {
        let p = make_peer(Ipv4Addr::new(10, 0, 0, 1), SessionState::Idle, None);
        assert_eq!(peer_type_str(&p), "\u{2014}");
    }

    #[test]
    fn session_state_str_established() {
        let p = make_peer(Ipv4Addr::new(10, 0, 0, 1), SessionState::Established, None);
        assert_eq!(session_state_str(&p), "Established");
    }

    #[test]
    fn session_state_str_idle() {
        let p = make_peer(Ipv4Addr::new(10, 0, 0, 1), SessionState::Idle, None);
        assert_eq!(session_state_str(&p), "Idle");
    }

    #[test]
    fn format_origin_variants() {
        assert_eq!(format_origin(Origin::Igp), "IGP");
        assert_eq!(format_origin(Origin::Egp), "EGP");
        assert_eq!(format_origin(Origin::Incomplete), "?");
    }

    // ── build_status_bar_line ────────────────────────────────────────────────

    #[test]
    fn status_bar_live_contains_addr_and_live_indicator() {
        let line = build_status_bar_line("http://localhost:50051", None, None);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            text.contains("Daemon: http://localhost:50051"),
            "addr: {text}"
        );
        assert!(text.contains("Live"), "live indicator: {text}");
        assert!(text.contains('q'), "quit hint: {text}");
    }

    #[test]
    fn status_bar_live_indicator_is_green() {
        let line = build_status_bar_line("http://127.0.0.1:50051", None, None);
        let live_span = line
            .spans
            .iter()
            .find(|s| s.content.contains("Live"))
            .unwrap();
        assert_eq!(live_span.style.fg, Some(Color::Green));
    }

    #[test]
    fn status_bar_error_shows_message() {
        let line =
            build_status_bar_line("http://localhost:50051", Some("connection refused"), None);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("error:"), "error label: {text}");
        assert!(text.contains("connection refused"), "error message: {text}");
    }

    #[test]
    fn status_bar_error_first_span_is_red() {
        let line = build_status_bar_line("http://localhost:50051", Some("oops"), None);
        assert_eq!(line.spans[0].style.fg, Some(Color::Red));
    }

    // ── next_step: watch streams that end (issue #409) ───────────────────────

    use crossterm::event::KeyEvent;
    use futures::{channel::mpsc, stream};

    /// Terminal events, as a test feeds them; stays open while the sender lives.
    type KeyStream = mpsc::UnboundedReceiver<io::Result<Event>>;

    fn key_stream() -> (mpsc::UnboundedSender<io::Result<Event>>, KeyStream) {
        mpsc::unbounded()
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::from(code))
    }

    /// A peer stream that delivers `events`, then ends.
    fn peers_then_end(
        events: Vec<Result<PeerEvent, ClientError>>,
    ) -> impl Stream<Item = Result<PeerEvent, ClientError>> + Unpin {
        stream::iter(events)
    }

    /// A route stream that delivers `events`, then ends.
    fn routes_then_end(
        events: Vec<Result<RouteEvent, ClientError>>,
    ) -> impl Stream<Item = Result<RouteEvent, ClientError>> + Unpin {
        stream::iter(events)
    }

    /// Runs `next_step` until `done` holds, failing after `MAX_STEPS` steps or
    /// five seconds. Without the fix a stream's end was never recorded, so
    /// `done` never held. A finished stream answers at once on every poll, so
    /// that loop never yields to the timer: the step limit is what ends it.
    async fn step_until<P, R>(
        state: &mut DashboardState,
        keys: &mut KeyStream,
        peers: &mut P,
        routes: &mut R,
        done: impl Fn(&DashboardState) -> bool,
    ) where
        P: Stream<Item = Result<PeerEvent, ClientError>> + Unpin,
        R: Stream<Item = Result<RouteEvent, ClientError>> + Unpin,
    {
        const MAX_STEPS: usize = 100;
        let run = async {
            for _ in 0..MAX_STEPS {
                if done(state) {
                    return;
                }
                assert_eq!(
                    next_step(state, keys, peers, routes).await.unwrap(),
                    Flow::Changed
                );
            }
            assert!(done(state), "not recorded within {MAX_STEPS} steps");
        };
        tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .expect("the dashboard records the stream's end");
    }

    fn status_text(state: &DashboardState) -> String {
        build_status_bar_line(
            "http://127.0.0.1:50051",
            state.last_error.as_deref(),
            state.ended_streams(),
        )
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect()
    }

    #[tokio::test]
    async fn peer_stream_ending_cleanly_stops_showing_live() {
        let (_key_tx, mut keys) = key_stream();
        let peer = make_peer(Ipv4Addr::new(10, 0, 0, 1), SessionState::Established, None);
        let mut peers = peers_then_end(vec![
            peer_event(PeerEvent::Current, peer),
            end_initial_peer(),
        ]);
        let mut routes = stream::pending();
        let mut state = DashboardState::new();

        step_until(&mut state, &mut keys, &mut peers, &mut routes, |s| {
            s.peer_stream_ended
        })
        .await;

        // The events before the end were applied; only the peer stream ended.
        assert_eq!(state.peers.len(), 1);
        assert!(!state.route_stream_ended);
        assert!(state.last_error.is_none());
        let text = status_text(&state);
        assert!(!text.contains("Live"), "still claims live: {text}");
        assert!(
            text.contains("peer stream ended"),
            "names the stream: {text}"
        );
    }

    #[tokio::test]
    async fn route_stream_ending_cleanly_stops_showing_live() {
        let (_key_tx, mut keys) = key_stream();
        let mut peers = stream::pending();
        let mut routes = routes_then_end(vec![route_announced(make_route(
            "192.0.2.0/24",
            Ipv4Addr::new(10, 0, 0, 1),
        ))]);
        let mut state = DashboardState::new();

        step_until(&mut state, &mut keys, &mut peers, &mut routes, |s| {
            s.route_stream_ended
        })
        .await;

        assert_eq!(state.routes.len(), 1);
        assert!(!state.peer_stream_ended);
        let text = status_text(&state);
        assert!(!text.contains("Live"), "still claims live: {text}");
        assert!(
            text.contains("route stream ended"),
            "names the stream: {text}"
        );
    }

    #[tokio::test]
    async fn both_streams_ending_names_both() {
        let (_key_tx, mut keys) = key_stream();
        let mut peers = peers_then_end(vec![]);
        let mut routes = routes_then_end(vec![]);
        let mut state = DashboardState::new();

        step_until(&mut state, &mut keys, &mut peers, &mut routes, |s| {
            s.peer_stream_ended && s.route_stream_ended
        })
        .await;

        let text = status_text(&state);
        assert!(!text.contains("Live"), "still claims live: {text}");
        assert!(
            text.contains("peer and route streams ended"),
            "names both: {text}"
        );
    }

    /// The keyboard still works once both streams have ended: the user must
    /// be able to quit a dashboard that no longer updates.
    #[tokio::test]
    async fn quit_key_works_after_both_streams_end() {
        let (key_tx, mut keys) = key_stream();
        let mut peers = peers_then_end(vec![]);
        let mut routes = routes_then_end(vec![]);
        let mut state = DashboardState::new();
        step_until(&mut state, &mut keys, &mut peers, &mut routes, |s| {
            s.peer_stream_ended && s.route_stream_ended
        })
        .await;

        key_tx.unbounded_send(Ok(key(KeyCode::Char('q')))).unwrap();
        let flow = tokio::time::timeout(
            Duration::from_secs(5),
            next_step(&mut state, &mut keys, &mut peers, &mut routes),
        )
        .await
        .expect("the key press is read");
        assert_eq!(flow.unwrap(), Flow::Quit);
    }

    /// A stream that fails then ends: the error, not the end, is what the
    /// status bar reports.
    #[tokio::test]
    async fn error_before_end_is_still_shown() {
        let (_key_tx, mut keys) = key_stream();
        let mut peers = peers_then_end(vec![Err(rpc_error())]);
        let mut routes = stream::pending();
        let mut state = DashboardState::new();

        step_until(&mut state, &mut keys, &mut peers, &mut routes, |s| {
            s.peer_stream_ended
        })
        .await;

        let text = status_text(&state);
        assert!(text.contains("daemon down"), "error shown: {text}");
        assert!(!text.contains("Live"), "still claims live: {text}");
    }

    #[test]
    fn status_bar_stopped_indicator_is_yellow() {
        let line = build_status_bar_line("http://127.0.0.1:50051", None, Some("peer stream ended"));
        let span = line
            .spans
            .iter()
            .find(|s| s.content.contains("ended"))
            .unwrap();
        assert_eq!(span.style.fg, Some(Color::Yellow));
    }

    // ── next_step: the keyboard (issue #418) ─────────────────────────────────

    /// One step with only `events` on the keyboard and both watch streams open.
    async fn key_step(events: Vec<io::Result<Event>>) -> Result<Flow, CliError> {
        let mut keys = stream::iter(events);
        let mut peers = stream::pending();
        let mut routes = stream::pending();
        let mut state = DashboardState::new();
        tokio::time::timeout(
            Duration::from_secs(5),
            next_step(&mut state, &mut keys, &mut peers, &mut routes),
        )
        .await
        .expect("a ready key event is read")
    }

    #[tokio::test]
    async fn q_and_ctrl_c_quit() {
        assert_eq!(
            key_step(vec![Ok(key(KeyCode::Char('q')))]).await.unwrap(),
            Flow::Quit
        );
        let ctrl_c = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(key_step(vec![Ok(ctrl_c)]).await.unwrap(), Flow::Quit);
    }

    #[tokio::test]
    async fn other_keys_change_nothing() {
        for code in [KeyCode::Char('x'), KeyCode::Char('c'), KeyCode::Enter] {
            assert_eq!(
                key_step(vec![Ok(key(code))]).await.unwrap(),
                Flow::Unchanged,
                "{code:?}"
            );
        }
    }

    /// The layout depends on the terminal's size, so a resize is redrawn.
    #[tokio::test]
    async fn resize_needs_a_redraw() {
        assert_eq!(
            key_step(vec![Ok(Event::Resize(120, 40))]).await.unwrap(),
            Flow::Changed
        );
    }

    /// With no keyboard nothing could quit the dashboard, so it quits.
    #[tokio::test]
    async fn keyboard_ending_quits() {
        assert_eq!(key_step(vec![]).await.unwrap(), Flow::Quit);
    }

    #[tokio::test]
    async fn keyboard_error_is_returned() {
        let failed = io::Error::new(io::ErrorKind::BrokenPipe, "tty gone");
        let err = key_step(vec![Err(failed)]).await.unwrap_err();
        assert!(err.to_string().contains("tty gone"), "{err}");
    }

    // ── Route ordering ───────────────────────────────────────────────────────

    /// The routes pane lists IPv4 before IPv6, each by numeric address and
    /// then by length. Text order would put "10." before "9." and "2001:"
    /// between them.
    #[test]
    fn routes_are_ordered_by_address_then_length() {
        let mut state = DashboardState::new();
        let peer = Ipv4Addr::new(10, 0, 0, 1);
        for prefix in [
            "2001:db8::/32",
            "10.0.0.0/8",
            "9.0.0.0/8",
            "10.0.0.0/16",
            "192.0.2.0/24",
        ] {
            state.apply_route_event(route_announced(make_route(prefix, peer)));
        }
        let order: Vec<&str> = state.routes.values().map(|r| &*r.prefix).collect();
        assert_eq!(
            order,
            [
                "9.0.0.0/8",
                "10.0.0.0/8",
                "10.0.0.0/16",
                "192.0.2.0/24",
                "2001:db8::/32"
            ]
        );
    }

    // ── run_loop: redraws ────────────────────────────────────────────────────

    /// A burst of route events, as a full table load produces, is drawn a
    /// few times, not once per route, and the last draw shows all of them.
    #[tokio::test(start_paused = true)]
    async fn a_burst_of_events_is_drawn_a_few_times() {
        const ROUTES: u32 = 1000;
        let peer = Ipv4Addr::new(10, 0, 0, 1);
        let events: Vec<_> = (0..ROUTES)
            .map(|i| {
                let prefix = format!("10.{}.{}.0/24", i / 256, i % 256);
                route_announced(make_route(&prefix, peer))
            })
            .collect();
        let mut routes = stream::iter(events).chain(stream::pending());
        let mut peers = stream::pending();
        // The quit key arrives well after the burst.
        let mut keys = stream::once(async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok(key(KeyCode::Char('q')))
        })
        .chain(stream::pending())
        .boxed();

        let mut drawn = Vec::new();
        let mut state = DashboardState::new();
        run_loop(&mut state, &mut keys, &mut peers, &mut routes, |s| {
            drawn.push(s.routes.len());
            Ok(())
        })
        .await
        .unwrap();

        assert!(drawn.len() <= 3, "drawn {} times: {drawn:?}", drawn.len());
        assert_eq!(drawn.last(), Some(&(ROUTES as usize)), "{drawn:?}");
    }

    /// An idle dashboard draws once and then waits: the frame timer is not
    /// awaited while nothing changed.
    #[tokio::test(start_paused = true)]
    async fn an_idle_dashboard_draws_once() {
        let mut keys = stream::once(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(key(KeyCode::Char('q')))
        })
        .chain(stream::pending())
        .boxed();
        let mut peers = stream::pending();
        let mut routes = stream::pending();
        let mut draws = 0;
        run_loop(
            &mut DashboardState::new(),
            &mut keys,
            &mut peers,
            &mut routes,
            |_| {
                draws += 1;
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(draws, 1);
    }

    /// A change after an idle spell is drawn at once, not a frame later.
    #[tokio::test(start_paused = true)]
    async fn a_change_after_idle_is_drawn_without_delay() {
        let peer = make_peer(Ipv4Addr::new(10, 0, 0, 1), SessionState::Established, None);
        let mut peers = stream::once(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            peer_event(PeerEvent::Changed, peer)
        })
        .chain(stream::pending())
        .boxed();
        let mut routes = stream::pending();
        let mut keys = stream::once(async {
            tokio::time::sleep(Duration::from_secs(20)).await;
            Ok(key(KeyCode::Char('q')))
        })
        .chain(stream::pending())
        .boxed();
        let start = tokio::time::Instant::now();
        let mut drawn_at = Vec::new();
        run_loop(
            &mut DashboardState::new(),
            &mut keys,
            &mut peers,
            &mut routes,
            |s| {
                drawn_at.push((start.elapsed(), s.peers.len()));
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(drawn_at.len(), 2, "{drawn_at:?}");
        assert_eq!(drawn_at[1], (Duration::from_secs(10), 1), "{drawn_at:?}");
    }

    /// A failed draw ends the dashboard with that error.
    #[tokio::test]
    async fn a_draw_error_is_returned() {
        let mut keys = stream::pending();
        let mut peers = stream::pending();
        let mut routes = stream::pending();
        let mut state = DashboardState::new();
        let result = run_loop(&mut state, &mut keys, &mut peers, &mut routes, |_| {
            Err(io::Error::other("cannot write").into())
        });
        let err = tokio::time::timeout(Duration::from_secs(5), result)
            .await
            .expect("the first draw happens at once")
            .unwrap_err();
        assert!(err.to_string().contains("cannot write"), "{err}");
    }

    // ── Snapshot tests (ratatui TestBackend) ─────────────────────────────────

    use ratatui::backend::TestBackend;

    fn render_to_string(width: u16, height: u16, draw: impl FnOnce(&mut ratatui::Frame)) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(draw).unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn snapshot_render_peers_empty() {
        let state = DashboardState::new();
        let output = render_to_string(80, 6, |f| {
            render_peers(f, &state, f.area());
        });
        insta::assert_snapshot!(output);
    }

    #[test]
    fn snapshot_render_peers_established() {
        let mut state = DashboardState::new();
        let mut peer = make_peer(
            Ipv4Addr::new(10, 0, 0, 1),
            SessionState::Established,
            Some(PeerType::External),
        );
        peer.uptime_seconds = 3661;
        peer.prefixes_received = 5;
        peer.prefixes_accepted = 4;
        peer.prefixes_advertised = 3;
        state.peers = vec![peer];
        let output = render_to_string(80, 6, |f| {
            render_peers(f, &state, f.area());
        });
        insta::assert_snapshot!(output);
    }

    #[test]
    fn snapshot_render_peers_idle() {
        let mut state = DashboardState::new();
        state.peers = vec![make_peer(
            Ipv4Addr::new(10, 0, 0, 1),
            SessionState::Idle,
            Some(PeerType::Internal),
        )];
        let output = render_to_string(80, 6, |f| {
            render_peers(f, &state, f.area());
        });
        insta::assert_snapshot!(output);
    }

    #[test]
    fn snapshot_render_routes_empty() {
        let state = DashboardState::new();
        let output = render_to_string(90, 6, |f| {
            render_routes(f, &state, f.area());
        });
        insta::assert_snapshot!(output);
    }

    #[test]
    fn snapshot_render_routes_with_route() {
        let mut state = DashboardState::new();
        state.apply_route_event(route_announced(make_route(
            "192.0.2.0/24",
            Ipv4Addr::new(10, 0, 0, 1),
        )));
        let output = render_to_string(90, 6, |f| {
            render_routes(f, &state, f.area());
        });
        insta::assert_snapshot!(output);
    }

    #[test]
    fn snapshot_render_status_bar_live() {
        let state = DashboardState::new();
        let output = render_to_string(80, 1, |f| {
            render_status_bar(f, &state, "http://127.0.0.1:50051", f.area());
        });
        insta::assert_snapshot!(output);
    }

    #[test]
    fn snapshot_render_status_bar_error() {
        let mut state = DashboardState::new();
        state.last_error = Some("connection refused".to_owned());
        let output = render_to_string(80, 1, |f| {
            render_status_bar(f, &state, "http://127.0.0.1:50051", f.area());
        });
        insta::assert_snapshot!(output);
    }

    #[test]
    fn snapshot_render_status_bar_stream_ended() {
        let mut state = DashboardState::new();
        state.route_stream_ended = true;
        let output = render_to_string(80, 1, |f| {
            render_status_bar(f, &state, "http://127.0.0.1:50051", f.area());
        });
        insta::assert_snapshot!(output);
    }

    #[test]
    fn snapshot_render_full_populated() {
        let mut state = DashboardState::new();
        let mut peer = make_peer(
            Ipv4Addr::new(10, 0, 0, 1),
            SessionState::Established,
            Some(PeerType::External),
        );
        peer.uptime_seconds = 7322;
        peer.prefixes_received = 10;
        peer.prefixes_accepted = 8;
        peer.prefixes_advertised = 6;
        state.peers = vec![peer];
        state.apply_route_event(route_announced(make_route(
            "192.0.2.0/24",
            Ipv4Addr::new(10, 0, 0, 1),
        )));
        let output = render_to_string(80, 20, |f| {
            render(f, &state, "http://127.0.0.1:50051");
        });
        insta::assert_snapshot!(output);
    }

    #[test]
    fn snapshot_render_full_empty() {
        let state = DashboardState::new();
        let output = render_to_string(80, 20, |f| {
            render(f, &state, "http://127.0.0.1:50051");
        });
        insta::assert_snapshot!(output);
    }
}
