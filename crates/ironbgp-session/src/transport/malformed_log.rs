//! Counting and logging the malformed path attributes a peer sends (RFC 7606;
//! issue #596, ADR-097).
//!
//! RFC 7606 §6: "a BGP speaker must provide debugging facilities to permit
//! issues caused by a malformed attribute to be diagnosed. At a minimum, such
//! facilities must include logging an error listing the NLRI involved and
//! containing the entire malformed UPDATE message when such an attribute is
//! detected." One such line per error lets the peer choose how much is
//! logged, so:
//!
//! - every error is counted, in [`METRIC`];
//! - the first few errors in any hour are logged at WARN, with the NLRI and up
//!   to [`MAX_LOGGED_OCTETS`] of the message, and the rest are summarised at
//!   WARN ([`LineBudget`]);
//! - at DEBUG, whose volume may follow what a peer sends (ADR-079), each
//!   malformed UPDATE is logged whole, and each error.

use std::fmt;
use std::net::IpAddr;

use tokio::time::Instant;

use super::line_budget::LineBudget;
use crate::message::{
    AttributeDecodeError, AttributeErrorPolicy, MalformedUpdate, PathAttribute, Prefix,
    UpdateMessage,
};

/// Malformed path attributes, one for each error, by `peer`, `type_code`
/// ([`type_code_label`]) and `action` ([`action`]).
const METRIC: &str = "ironbgp_session_malformed_attributes_total";

/// How much of the message a WARN line holds. With the NLRI it keeps the line
/// within the 2,048 octets a syslog receiver "SHOULD be able to accept" (RFC
/// 5424 §6.1). A longer message is whole at DEBUG.
const MAX_LOGGED_OCTETS: usize = 512;

/// How many prefixes a WARN line names, for the same reason.
const MAX_LOGGED_PREFIXES: usize = 8;

/// The malformed attributes of one session, as logged so far. Its size is
/// fixed, whatever the peer sends, and it outlives the connection, so a peer
/// gets no new lines by reconnecting.
#[derive(Debug, Default)]
pub(super) struct MalformedLog(LineBudget<AttributeError>);

/// One error, as logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AttributeError {
    type_code: u8,
    action: &'static str,
    detail: &'static str,
}

impl From<&AttributeDecodeError> for AttributeError {
    fn from(e: &AttributeDecodeError) -> Self {
        Self {
            type_code: e.type_code,
            action: action(&e.policy),
            detail: e.detail,
        }
    }
}

impl MalformedLog {
    /// Counts and logs each error of `m`, received from `peer` at `now`.
    pub(super) fn report(&mut self, peer: IpAddr, m: &MalformedUpdate, now: Instant) {
        let nlri_count = prefixes(&m.update).count();
        tracing::debug!(
            %peer,
            errors = m.errors.len(),
            nlri = %Nlri(&m.update, usize::MAX),
            nlri_count,
            update_octets = m.wire.len(),
            update = %Hex(&m.wire),
            "RFC 7606: malformed UPDATE"
        );
        for e in &m.errors {
            let error = AttributeError::from(e);
            let AttributeError {
                type_code,
                action,
                detail,
            } = error;
            metrics::counter!(
                METRIC,
                "peer" => peer.to_string(),
                "type_code" => type_code_label(type_code),
                "action" => action
            )
            .increment(1);
            if self.0.record(now, error) {
                tracing::warn!(
                    %peer,
                    type_code,
                    action,
                    detail,
                    nlri = %Nlri(&m.update, MAX_LOGGED_PREFIXES),
                    nlri_count,
                    update_octets = m.wire.len(),
                    update = %Hex(&m.wire[..m.wire.len().min(MAX_LOGGED_OCTETS)]),
                    "RFC 7606: malformed path attribute"
                );
            } else {
                tracing::debug!(
                    %peer,
                    type_code,
                    action,
                    detail,
                    "RFC 7606: malformed path attribute"
                );
            }
        }
    }

    /// When [`Self::summarise`] is to be called, if there is anything to
    /// summarise.
    pub(super) fn summary_due(&self) -> Option<Instant> {
        self.0.summary_due()
    }

    /// Logs the summary of the errors not logged in full since the last one,
    /// if there are any.
    pub(super) fn summarise(&mut self, peer: IpAddr, now: Instant) {
        let Some(unlogged) = self.0.take_summary() else {
            return;
        };
        let AttributeError {
            type_code,
            action,
            detail,
        } = unlogged.latest;
        tracing::warn!(
            %peer,
            count = unlogged.count,
            seconds = unlogged.seconds(now),
            last_type_code = type_code,
            last_action = action,
            last_detail = detail,
            "RFC 7606: more malformed path attributes, not logged one by one; \
             {METRIC} counts them by type and action"
        );
    }
}

/// The `type_code` label: the attribute's type code if the decoder knows it,
/// otherwise `other`, so that a peer, which chooses the octet, cannot add
/// series. The log line has the octet itself.
fn type_code_label(type_code: u8) -> &'static str {
    match type_code {
        1 => "1",
        2 => "2",
        3 => "3",
        4 => "4",
        5 => "5",
        6 => "6",
        7 => "7",
        8 => "8",
        9 => "9",
        10 => "10",
        14 => "14",
        15 => "15",
        16 => "16",
        17 => "17",
        18 => "18",
        32 => "32",
        35 => "35",
        _ => "other",
    }
}

/// The RFC 7606 §2 approach specified for an error. The UPDATE gets the
/// strongest of its errors' (§3(h)), or a session reset by §5.2.
fn action(policy: &AttributeErrorPolicy) -> &'static str {
    match policy {
        AttributeErrorPolicy::SessionReset { .. } => "session_reset",
        AttributeErrorPolicy::TreatAsWithdraw => "treat_as_withdraw",
        AttributeErrorPolicy::AttributeDiscard => "attribute_discard",
    }
}

/// The routes `update` announces, as far as they could be read.
fn prefixes(update: &UpdateMessage) -> impl Iterator<Item = Prefix> + '_ {
    let mp = update.attributes.iter().flat_map(|a| match a {
        PathAttribute::MpReachNlri(mp) => mp.prefixes.as_slice(),
        _ => &[],
    });
    update
        .announced
        .iter()
        .map(|p| Prefix::V4(*p))
        .chain(mp.cloned())
}

/// At most this many of an UPDATE's [`prefixes`], written only if the line is.
struct Nlri<'a>(&'a UpdateMessage, usize);

impl fmt::Display for Nlri<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, prefix) in prefixes(self.0).take(self.1).enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            match prefix {
                Prefix::V4(p) => write!(f, "{p}")?,
                Prefix::V6(p) => write!(f, "{p}")?,
            }
        }
        Ok(())
    }
}

/// Octets in hexadecimal, written only if the line is.
struct Hex<'a>(&'a [u8]);

impl fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::BgpMessage;

    /// An UPDATE with one attribute, `type_code`, with neither the Optional
    /// nor the Transitive bit. No attribute is specified so: one the decoder
    /// knows has a flags error (RFC 7606 §3(c), §5.3), and one it does not is
    /// an unrecognized well-known attribute (RFC 4271 §6.3).
    fn flagless(type_code: u8) -> MalformedUpdate {
        let mut octets = vec![0xFF; 16];
        octets.extend([0, 26, 2, 0, 0, 0, 3, 0, type_code, 0]);
        match BgpMessage::decode(&octets) {
            Ok(BgpMessage::MalformedUpdate(m)) => *m,
            other => panic!("type {type_code}: {other:?}"),
        }
    }

    /// A peer that tries every type code gets one series for each the decoder
    /// knows, by its number in the IANA registry "BGP Path Attributes", and
    /// one for all the others.
    #[test]
    fn a_type_code_the_decoder_does_not_know_is_other() {
        let mut known = vec![];
        for type_code in 0..=255 {
            let m = flagless(type_code);
            let [e] = m.errors.as_slice() else {
                panic!("{m:?}")
            };
            if e.detail.starts_with("unrecognized") {
                assert_eq!(type_code_label(type_code), "other", "{type_code}");
            } else {
                assert_eq!(type_code_label(type_code), type_code.to_string());
                known.push(type_code);
            }
        }
        assert_eq!(
            known,
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 14, 15, 16, 17, 18, 32, 35]
        );
    }

    /// Only whole prefixes the UPDATE announces, the classic field's first.
    #[test]
    fn the_nlri_of_both_fields_are_listed_and_withdrawals_are_not() {
        let mp = [
            0x80, 14, 26, 0, 2, 1, 16, 0x20, 1, 0xd, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0,
            32, 0x20, 1, 0xd, 0xb8,
        ];
        let mut octets = vec![0xFF; 16];
        // Withdraws 203.0.113.0/24 and announces 192.0.2.0/24 and 2001:db8::/32.
        octets.extend([0, 60, 2, 0, 4, 24, 203, 0, 113, 0, 29]);
        octets.extend(mp);
        octets.extend([24, 192, 0, 2]);
        let Ok(BgpMessage::Update(update)) = BgpMessage::decode(&octets) else {
            panic!("{:?}", BgpMessage::decode(&octets))
        };
        assert_eq!(Nlri(&update, 8).to_string(), "192.0.2.0/24,2001:db8::/32");
        assert_eq!(Nlri(&update, 1).to_string(), "192.0.2.0/24");
        assert_eq!(prefixes(&update).count(), 2);
    }
}
