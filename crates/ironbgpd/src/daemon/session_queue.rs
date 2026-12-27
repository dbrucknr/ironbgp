//! Queueing commands for a session without waiting for it (#532).
//!
//! The command processor and the event loop each serve every peer, so neither
//! may wait for room in one session's command queue: a session that has
//! stopped taking commands would hold up all of them. No peer is known to be
//! able to cause that. The session task takes commands before anything else and
//! waits for neither its peer nor the event loop, so the queue is full only
//! until the task next runs, unless a defect keeps it from ever doing so.
//!
//! A command that finds no room is never dropped: it waits for its turn in a
//! task of its own, which ends when the session has taken it or has ended.
//! That task takes the command's place in line before [`queue_commands`]
//! returns, and the queue gives room in the order it was asked for. So for
//! ordering, a command is queued once `queue_commands` has returned, room or
//! not: `try_send`, as `StartPeer` uses it, cannot get ahead of it.
//!
//! The waiting tasks need no limit of their own. A stuck session emits no more
//! events for the event loop to answer, and the command processor gives a
//! session its start and its removal once each.

use std::net::IpAddr;

use futures::FutureExt as _;
use ironbgp_session::transport::SessionCommand;
use tokio::sync::mpsc::{self, error::TrySendError};

/// What became of commands given to [`queue_commands`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Queued {
    /// The session has them in its queue, or will in their turn.
    InLine,
    /// The session task has ended; its forwarding task says so with `Retired`.
    SessionEnded,
}

/// Queues `commands` for `peer`'s `session`, in order, without waiting. The
/// first of them that finds no room keeps its place in line; those behind it
/// follow it, though another sender's command may come between them.
///
/// Must be called within a runtime.
pub(super) fn queue_commands(
    peer: IpAddr,
    session: &mpsc::Sender<SessionCommand>,
    commands: impl IntoIterator<Item = SessionCommand>,
) -> Queued {
    let mut commands = commands.into_iter();
    while let Some(command) = commands.next() {
        let command = match session.try_send(command) {
            Ok(()) => continue,
            Err(TrySendError::Closed(_)) => return Queued::SessionEnded,
            Err(TrySendError::Full(command)) => command,
        };
        crate::metrics::on_session_command_queue_full(peer);
        tracing::warn!(
            %peer,
            "the session's command queue is full: a command waits for the session to take it; \
             if this does not pass, the session is stuck"
        );
        let session = session.clone();
        let rest: Vec<_> = std::iter::once(command).chain(commands).collect();
        let mut waiting = Box::pin(async move {
            for command in rest {
                if session.send(command).await.is_err() {
                    return;
                }
            }
        });
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::PlaceInLineNotTaken) {
            tokio::spawn(waiting);
            return Queued::InLine;
        }
        // The first poll takes the place in line; the task then waits in it.
        if (&mut waiting).now_or_never().is_none() {
            tokio::spawn(waiting);
        }
        break;
    }
    Queued::InLine
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;
    use crate::daemon::mutants::{Mutant, activate};

    const PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));

    fn name(command: &SessionCommand) -> &'static str {
        match command {
            SessionCommand::Start => "Start",
            SessionCommand::Stop => "Stop",
            SessionCommand::Retire => "Retire",
            _ => "other",
        }
    }

    /// Two commands for a full queue, then, before any other task has run,
    /// room for one and a `try_send`: what the session takes, in order.
    async fn taken_when_another_command_follows() -> Vec<&'static str> {
        let (session, mut queue) = mpsc::channel(1);
        session.try_send(SessionCommand::Start).unwrap();
        let commands = [SessionCommand::Stop, SessionCommand::Retire];
        assert_eq!(queue_commands(PEER, &session, commands), Queued::InLine);

        let mut taken = vec![name(&queue.try_recv().unwrap())];
        let _ = session.try_send(SessionCommand::Start);
        drop(session);
        // Ends once the waiting task has let its sender go: it leaves nothing.
        while let Some(command) = queue.recv().await {
            taken.push(name(&command));
        }
        taken
    }

    #[tokio::test]
    async fn a_later_command_cannot_overtake_one_that_waits() {
        assert_eq!(
            taken_when_another_command_follows().await,
            ["Start", "Stop", "Retire"]
        );
    }

    #[tokio::test]
    async fn negative_control_a_place_in_line_not_taken_is_overtaken() {
        let _on = activate(Mutant::PlaceInLineNotTaken);
        assert_eq!(
            taken_when_another_command_follows().await,
            ["Start", "Start", "Stop", "Retire"]
        );
    }

    /// The place in line is taken even by a caller whose cooperative budget is
    /// spent, as the event loop's can be after a long batch. That is tokio's
    /// doing: it puts such a caller's waits off, but only once they are ready.
    #[tokio::test]
    async fn a_caller_with_no_budget_left_still_gets_its_place() {
        let spent = tokio::spawn(async {
            while tokio::task::coop::has_budget_remaining() {
                tokio::task::coop::consume_budget().await;
            }
            taken_when_another_command_follows().await
        });
        assert_eq!(spent.await.unwrap(), ["Start", "Stop", "Retire"]);
    }

    #[tokio::test]
    async fn a_session_that_has_ended_is_said_to_have() {
        let (session, queue) = mpsc::channel(1);
        drop(queue);
        let commands = [SessionCommand::Start];
        assert_eq!(
            queue_commands(PEER, &session, commands),
            Queued::SessionEnded
        );
    }
}
