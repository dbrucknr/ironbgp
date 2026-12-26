//! Trying again without capabilities after the peer refuses them (RFC 5492 §3).
//!
//! §3: "A BGP speaker determines that its peer doesn't support capabilities
//! advertisement if, in response to an OPEN message that carries the
//! Capabilities Optional Parameter, the speaker receives a NOTIFICATION
//! message with the Error Subcode set to Unsupported Optional Parameter. [...]
//! In this case, the speaker SHOULD attempt to re-establish a BGP connection
//! with the peer without sending to the peer the Capabilities Optional
//! Parameter."
//!
//! Each such refusal earns one OPEN without the parameter: the next one, after
//! the usual `IdleHoldTime`. Every other OPEN carries the capabilities, so a
//! session that loses them gets them back at its next reconnect if the peer
//! takes them by then, and nothing a peer sends (or an attacker forges: RFC
//! 4724 erratum 6217) downgrades the sessions after the next one. A peer that
//! refuses both OPENs is offered them in turn, at the damped rate of any
//! other failure.
//!
//! The "SHOULD" is not followed where the session it leads to would break what
//! was configured, or where the refusal contradicts the peer's own behaviour:
//! see [`Fsm::reason_to_keep_capabilities`].

use ironbgp_types::AfiSafi;

use super::route_refresh::offers_family;
use super::{Fsm, State};
use crate::message::{
    BgpMessage, Capability, NotificationError, NotificationMessage, OpenMessage, OpenMsgError,
};

/// Whether an OPEN carries the Capabilities parameter, and with what.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OpenForm {
    /// With these capabilities. They are kept, not looked up: the configured
    /// set can change while a connection that had the earlier one is open
    /// (`Fsm::set_reconnect_capabilities`).
    Full(Vec<Capability>),
    /// Without the parameter.
    WithoutCapabilities,
}

impl OpenForm {
    fn of(sent: &OpenMessage) -> Self {
        if sent.capabilities.is_empty() {
            Self::WithoutCapabilities
        } else {
            Self::Full(sent.capabilities.clone())
        }
    }
}

/// What the next OPEN carries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum NextOpen {
    /// The configured capabilities.
    #[default]
    Advertise,
    /// No Capabilities parameter, if that is safe: the peer refused it.
    RetryWithout,
    /// What was already sent on the connection about to be adopted.
    AsSent(OpenForm),
}

/// OPEN Message Error / Unsupported Optional Parameter (RFC 4271 §6.2).
fn refuses_capabilities(notification: &NotificationMessage) -> bool {
    notification.error == NotificationError::OpenMessage(OpenMsgError::UnsupportedOptionalParameter)
}

impl Fsm {
    /// The capabilities of the current OPEN, or of the last one until the next
    /// is sent. Empty if it was sent without the Capabilities parameter.
    /// [`SessionConfig::capabilities`](crate::transport::SessionConfig) is only
    /// where the set starts.
    pub(crate) fn local_capabilities(&self) -> &[Capability] {
        match &self.open_form {
            OpenForm::Full(sent) => sent,
            OpenForm::WithoutCapabilities => &[],
        }
    }

    /// The connection about to be adopted has had `sent` from us already, so
    /// the OPEN of the next [`FsmInput::TcpConnected`](super::FsmInput) is that
    /// one, whatever a refusal on another connection has since asked for.
    pub(crate) fn next_open_was_sent(&mut self, sent: &OpenMessage) {
        self.next_open = NextOpen::AsSent(OpenForm::of(sent));
    }

    /// In `OpenSent`: the FSM goes on over another connection, on which our
    /// OPEN was `sent`. That may be of an earlier attempt, and have other
    /// capabilities than the current one. What the next OPEN carries is not
    /// changed.
    pub(crate) fn current_open_was(&mut self, sent: &OpenMessage) {
        self.open_form = OpenForm::of(sent);
    }

    /// Notes a NOTIFICATION that refuses the OPEN just sent for its
    /// Capabilities parameter. Only while the peer has yet to accept that OPEN:
    /// in Established the message is no "response to an OPEN".
    pub(super) fn note_refused_capabilities(&mut self, message: &BgpMessage) {
        if let BgpMessage::Notification(notification) = message
            && refuses_capabilities(notification)
            && matches!(self.state, State::OpenSent | State::OpenConfirm)
            && !self.local_capabilities().is_empty()
        {
            self.next_open = NextOpen::RetryWithout;
        }
    }

    /// As [`Self::note_refused_capabilities`], for `sent`, our OPEN on a
    /// collision candidate. It is the same peer's answer to the same OPEN, and
    /// may be the only one it gives: the session's own connection can fail
    /// without a NOTIFICATION. Nothing is noted while Established, where the
    /// peer has accepted the OPEN on the connection that counts.
    pub(crate) fn note_candidate_refusal(
        &mut self,
        sent: &OpenMessage,
        notification: &NotificationMessage,
    ) {
        if refuses_capabilities(notification)
            && !sent.capabilities.is_empty()
            && self.state != State::Established
        {
            self.next_open = NextOpen::RetryWithout;
        }
    }

    /// Settles whether the OPEN about to be sent omits the Capabilities
    /// parameter.
    pub(super) fn choose_open(&mut self) {
        self.open_form = match std::mem::take(&mut self.next_open) {
            NextOpen::Advertise => OpenForm::Full(self.config.capabilities.clone()),
            NextOpen::AsSent(form) => form,
            NextOpen::RetryWithout => match self.reason_to_keep_capabilities() {
                None => {
                    tracing::warn!(
                        target: crate::transport::SESSION_LOG_TARGET,
                        not_advertised = ?self.config.capabilities,
                        "the peer refused the Capabilities parameter; sending one OPEN without it \
                         (RFC 5492 section 3). A session it establishes carries IPv4 unicast only, \
                         with no other capability, until it next reconnects"
                    );
                    OpenForm::WithoutCapabilities
                }
                Some(reason) => {
                    tracing::warn!(
                        target: crate::transport::SESSION_LOG_TARGET,
                        reason,
                        "the peer refused the Capabilities parameter; still sending it, because a \
                         session without it would not be the one configured (RFC 5492 section 3)"
                    );
                    OpenForm::Full(self.config.capabilities.clone())
                }
            },
        };
    }

    /// Why a session without the Capabilities parameter must not be tried, if
    /// there is a reason. Each is something the operator configured, or the
    /// peer negotiated, that such a session would drop without an error.
    fn reason_to_keep_capabilities(&self) -> Option<&'static str> {
        let config = &self.config;
        // It took an OPEN with the parameter, so "doesn't support capabilities
        // advertisement" is not what the refusal shows. RFC 4724 erratum 6217:
        // a forged one would "downgrade the session".
        if self.capabilities_accepted {
            return Some("the peer has accepted capabilities since the session was started");
        }
        // RFC 6793 §4.2.1: peering with an OLD speaker "is possible only if
        // the NEW BGP speaker has a two-octet AS number". Our OPEN would claim
        // AS_TRANS, and the peer's could never name the AS expected of it.
        if u16::try_from(config.public_as).is_err() {
            return Some("the local AS number needs four octets");
        }
        if config
            .peer_as
            .is_some_and(|asn| u16::try_from(asn).is_err())
        {
            return Some("the peer's AS number needs four octets");
        }
        // RFC 5492 §3: "If either peer has not advertised it, the capability
        // cannot be used."
        if !config.required_capabilities.is_empty() {
            return Some("a capability is required of the peer");
        }
        // Without the parameter only base BGP-4's family is left.
        if !offers_family(&config.capabilities, AfiSafi::IPV4_UNICAST) {
            return Some("IPv4 unicast is not configured");
        }
        config
            .capabilities
            .iter()
            .find_map(|capability| match capability {
                // RFC 9234 §4.1: "If the BGP Role is locally configured, the eBGP
                // speaker MUST advertise the BGP Role Capability in the BGP OPEN
                // message."
                Capability::Role(_) => Some("a BGP Role is configured"),
                // RFC 4724 §4.2: a peer that holds our routes as stale "MUST
                // immediately remove" them if the capability "is not received in
                // the re-established session at all". It may hold them from
                // before this process started. A policy choice, not a rule of
                // the RFC: they expire after our Restart Time anyway (ADR-107).
                Capability::GracefulRestart {
                    restart_time,
                    families,
                    ..
                } if *restart_time > 0 && !families.is_empty() => {
                    Some("Graceful Restart is configured")
                }
                _ => None,
            })
    }
}
