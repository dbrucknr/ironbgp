// daemon/max_prefix_cease.rs — the NOTIFICATION that ends a connection over its
// maximum-prefix limit.
//
// Pure: no I/O and no daemon state. The daemon builds it here and recognises it
// here, so that both of its forms are treated alike.

use pathvector_session::message::{CeaseError, NotificationError, NotificationMessage};

/// RFC 4486 §4: Cease, "Maximum Number of Prefixes Reached".
///
/// The connection's routes are deleted with it. With the RFC 8538 "N" bit
/// exchanged, §4 would have both speakers retain routes after a plain Cease, so
/// it is then sent inside a Hard Reset (§3.1; §5.1 suggests this for the
/// subcode). Without the bit it goes plain: §4 "A BGP speaker SHOULD NOT send a
/// Hard Reset to a peer from which it has not received the "N" bit."
pub(super) fn max_prefix_cease(n_bit_exchanged: bool) -> NotificationMessage {
    let cease = NotificationMessage {
        error: NotificationError::Cease(CeaseError::MaximumNumberOfPrefixesReached),
        data: vec![],
    };
    if n_bit_exchanged {
        cease.into_hard_reset()
    } else {
        cease
    }
}

/// Whether `notification` is [`max_prefix_cease`], in either form.
pub(super) fn is_max_prefix_cease(notification: &NotificationMessage) -> bool {
    [false, true]
        .into_iter()
        .any(|n_bit| *notification == max_prefix_cease(n_bit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_forms_are_recognised_and_other_resets_are_not() {
        for n_bit in [false, true] {
            assert!(is_max_prefix_cease(&max_prefix_cease(n_bit)), "{n_bit}");
        }
        // A Hard Reset carrying something else, and one carrying nothing.
        let other = NotificationMessage {
            error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
            data: vec![],
        };
        assert!(!is_max_prefix_cease(&other));
        assert!(!is_max_prefix_cease(&other.into_hard_reset()));
        assert!(!is_max_prefix_cease(&NotificationMessage {
            error: NotificationError::Cease(CeaseError::HardReset),
            data: vec![],
        }));
    }
}
