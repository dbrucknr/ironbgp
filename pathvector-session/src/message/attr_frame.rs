//! Splitting the Path Attributes field into attributes (RFC 4271 §4.3).
//!
//! The field's own extent comes from the Total Attribute Length, so nothing
//! found inside it can move the NLRI field that follows. An attribute whose
//! length conflicts with that extent is therefore a value for the caller to
//! judge (RFC 7606 §4), not a failure to read the message.

/// RFC 4271 §4.3: the Extended Length bit of the Attribute Flags.
const FLAG_EXT_LEN: u8 = 0x10;

/// One attribute that lies wholly within the Path Attributes field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RawAttribute<'a> {
    pub(super) flags: u8,
    pub(super) type_code: u8,
    pub(super) value: &'a [u8],
    /// The attribute as received: flags, type code, length and value.
    pub(super) wire: &'a [u8],
}

/// The two RFC 7606 §4 cases. They differ in what can be said about the broken
/// attribute: only the first has a whole header to judge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LengthConflict<'a> {
    /// The header is complete, and the length it gives runs past the end of
    /// the field.
    Overrun {
        flags: u8,
        type_code: u8,
        /// Everything from the start of the attribute to the end of the field.
        wire: &'a [u8],
    },
    /// Too few octets are left to hold an attribute header.
    Truncated {
        /// The type code, if an octet is left for it.
        type_code: Option<u8>,
        /// The octets left over.
        wire: &'a [u8],
    },
}

/// The attributes of one Path Attributes field, in order. A [`LengthConflict`]
/// is always the last item: where the next attribute starts is then unknown.
pub(super) struct Attributes<'a> {
    rest: &'a [u8],
}

impl<'a> Attributes<'a> {
    pub(super) const fn new(field: &'a [u8]) -> Self {
        Self { rest: field }
    }
}

impl<'a> Iterator for Attributes<'a> {
    type Item = Result<RawAttribute<'a>, LengthConflict<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        let wire = std::mem::take(&mut self.rest);
        if wire.is_empty() {
            return None;
        }
        let header = match *wire {
            [flags, type_code, hi, lo, ..] if flags & FLAG_EXT_LEN != 0 => Some((
                flags,
                type_code,
                usize::from(u16::from_be_bytes([hi, lo])),
                4,
            )),
            [flags, type_code, len, ..] if flags & FLAG_EXT_LEN == 0 => {
                Some((flags, type_code, usize::from(len), 3))
            }
            _ => None,
        };
        let Some((flags, type_code, len, header_len)) = header else {
            return Some(Err(LengthConflict::Truncated {
                type_code: wire.get(1).copied(),
                wire,
            }));
        };
        let Some((attribute, rest)) = wire.split_at_checked(header_len + len) else {
            return Some(Err(LengthConflict::Overrun {
                flags,
                type_code,
                wire,
            }));
        };
        self.rest = rest;
        Some(Ok(RawAttribute {
            flags,
            type_code,
            value: &attribute[header_len..],
            wire: attribute,
        }))
    }
}
