//! The mock peers' KEEPALIVE timer, shared by the binaries in `src/bin/`.
//!
//! The binaries are built with `test = false` (see `Cargo.toml`), so the
//! timer and its tests live here, where `cargo nextest run -p ironbgp-e2e`
//! runs them.

use std::time::Duration;

/// A KEEPALIVE timer whose first tick is one `period` from now. Unlike a
/// `sleep` created inside a `select!` loop, it is not restarted by each
/// message received: with the 9 s hold time the mocks advertise, ironbgpd
/// sends a KEEPALIVE every 3 s, and a re-armed 3 s `sleep` could then never
/// fire.
#[must_use]
pub fn keepalive_every(period: Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::mpsc;

    use super::keepalive_every;

    /// ironbgpd, with the 9 s hold time this mock advertises, sends a
    /// KEEPALIVE every 3 s (RFC 4271 §4.4). Counts the KEEPALIVEs the mock's
    /// loop sends in 30 s while such messages arrive every `gap`.
    async fn keepalives_sent(gap: Duration, old_sleep: bool) -> u32 {
        let (tx, mut rx) = mpsc::channel::<()>(1);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(gap).await;
                if tx.send(()).await.is_err() {
                    return;
                }
            }
        });
        let end = tokio::time::sleep(Duration::from_secs(30));
        tokio::pin!(end);
        let mut keepalive = keepalive_every(Duration::from_secs(3));
        let mut sent = 0;
        loop {
            if old_sleep {
                tokio::select! {
                    () = &mut end => return sent,
                    () = tokio::time::sleep(Duration::from_secs(3)) => sent += 1,
                    _ = rx.recv() => {}
                }
            } else {
                tokio::select! {
                    () = &mut end => return sent,
                    _ = keepalive.tick() => sent += 1,
                    _ = rx.recv() => {}
                }
            }
        }
    }

    /// The peer must send at least once per hold time (9 s) however often
    /// ironbgpd's messages arrive; the interval sends every 3 s.
    #[tokio::test(start_paused = true)]
    async fn the_interval_sends_every_three_seconds_whatever_arrives() {
        for gap in [
            Duration::from_millis(500),
            Duration::from_millis(2_900),
            Duration::from_secs(3),
        ] {
            let sent = keepalives_sent(gap, false).await;
            assert!(
                sent >= 9,
                "{sent} KEEPALIVEs in 30 s with messages every {gap:?}"
            );
        }
    }

    /// Control: the `sleep` re-created in each pass of the loop, as the mocks
    /// had it, never fires while messages arrive less than 3 s apart, so
    /// ironbgpd's hold timer would expire the session.
    #[tokio::test(start_paused = true)]
    async fn a_sleep_rearmed_per_message_sends_nothing() {
        assert_eq!(keepalives_sent(Duration::from_millis(2_900), true).await, 0);
    }
}
