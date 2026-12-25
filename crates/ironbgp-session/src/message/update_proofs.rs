//! Kani proofs of three small wire encodings, over every input in their
//! bounds. The expected values are written here from the RFC text, not taken
//! from the codec:
//!
//! - **IPv4 NLRI** (RFC 4271 §4.3): "a) Length: The Length field indicates
//!   the length in bits of the IP address prefix ... b) Prefix: The Prefix
//!   field contains an IP address prefix, followed by enough trailing bits to
//!   make the end of the field fall on an octet boundary. Note that the value
//!   of the trailing bits is irrelevant." A length above 32 is not an IPv4
//!   prefix (RFC 7606 §5.3 treats it as a syntax error).
//! - **Two-octet AS numbers** (RFC 6793 §4.2.2): "In the `AS_PATH` attribute
//!   encoded with two-octet AS numbers, non-mappable four-octet AS numbers
//!   are represented by the well-known two-octet AS number, `AS_TRANS`"
//!   (23456, §9). With four-octet AS numbers (§4.1), every AS number is sent
//!   as it is.
//! - **Attribute header** (RFC 4271 §4.3): the Extended Length bit "defines
//!   whether the Attribute Length is one octet (if set to 0) or two octets (if
//!   set to 1)"; "The lower-order four bits ... MUST be zero when sent"; "For
//!   well-known attributes and for optional non-transitive attributes, the
//!   Partial bit MUST be set to 0". §5: an unrecognized optional transitive
//!   attribute is passed on with the Partial bit set.

use super::*;

/// The netmask of a `len`-bit IPv4 prefix, `len <= 32`.
fn mask_v4(len: u8) -> u32 {
    if len == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(len))
    }
}

/// Every buffer of up to six octets (one more than the longest IPv4 NLRI, so
/// that a length of 33 to 40 finds the five octets it would name): the
/// decoder never panics; it accepts
/// exactly when the length is at most 32 and the buffer holds the
/// `ceil(len / 8)` octets that follow; it consumes exactly those; the prefix
/// is the first `len` bits with the trailing bits cleared; and encoding it
/// gives back the same length octet and prefix octets, in as many octets as
/// `nlri_encoded_len` says.
#[kani::proof]
#[kani::unwind(7)]
fn ipv4_nlri_decodes_and_encodes_as_rfc4271_4_3() {
    let buf: [u8; 6] = kani::any();
    let n: usize = kani::any();
    kani::assume(n <= buf.len());
    let input = &buf[..n];

    let mut cur = Cursor::new(input);
    let got = decode_nlri_v4(&mut cur);
    let Some((&len, rest)) = input.split_first() else {
        assert!(got.is_err());
        return;
    };
    let octets = usize::from(len).div_ceil(8);
    assert_eq!(got.is_ok(), len <= 32 && rest.len() >= octets);
    let Ok(nlri) = got else { return };

    assert_eq!(cur.remaining(), rest.len() - octets);
    let mut field = [0u8; 4];
    field[..octets].copy_from_slice(&rest[..octets]);
    let want = u32::from_be_bytes(field) & mask_v4(len);
    assert_eq!(nlri.prefix_len(), len);
    assert_eq!(u32::from(nlri.prefix().ip()), want);

    let mut w = Writer::new();
    encode_nlri_v4(&mut w, nlri);
    let out = w.finish();
    assert_eq!(out.len(), 1 + octets);
    assert_eq!(nlri_encoded_len(&nlri), out.len());
    assert_eq!(out[0], len);
    assert_eq!(out[1..], want.to_be_bytes()[..octets]);

    kani::cover!(
        len % 8 != 0 && rest[octets - 1] != out[octets],
        "trailing bits cleared"
    );
}

/// Every AS number, at both widths: an `AS_PATH` of one `AS_SEQUENCE`
/// holding it encodes as a two-octet segment header and one AS number of the
/// session's width, and decodes at that width to the AS number itself, or to
/// `AS_TRANS` when it does not fit in two octets on a two-octet session.
#[kani::proof]
#[kani::unwind(3)]
fn as_numbers_take_the_session_width_and_as_trans_rfc6793() {
    let asn: u32 = kani::any();
    let width = if kani::any() {
        AsnWidth::Two
    } else {
        AsnWidth::Four
    };
    let path = AsPath::from_segments(vec![AsPathSegment::Sequence(vec![Asn::new(asn)])]);

    let mut w = Writer::new();
    encode_as_path_segments(&mut w, &path, width);
    let wire = w.finish();
    let octets = match width {
        AsnWidth::Two => 2,
        AsnWidth::Four => 4,
    };
    assert_eq!(wire.len(), 2 + octets);
    assert_eq!(wire[..2], [SEG_SEQUENCE, 1]);

    let sent = match width {
        AsnWidth::Four => asn,
        AsnWidth::Two if asn <= 0xffff => asn,
        AsnWidth::Two => 23456,
    };
    let segments = decode_as_path_segments(&mut Cursor::new(&wire), ATTR_AS_PATH, width).unwrap();
    assert_eq!(segments, [AsPathSegment::Sequence(vec![Asn::new(sent)])]);

    kani::cover!(
        width == AsnWidth::Two && asn > 0xffff,
        "non-mappable on a two-octet session"
    );
}

/// Every flags octet and type code, at value lengths either side of the
/// one-octet limit: the flags sent keep Optional and Transitive, set Partial
/// exactly for an optional transitive attribute, set Extended Length exactly
/// when the value needs two length octets, and clear the four unused bits;
/// the length field has that width and holds the value's length; and the
/// attribute reads back whole, with nothing after it.
#[kani::proof]
#[kani::unwind(258)]
fn attribute_header_flags_and_length_rfc4271_4_3() {
    let flags: u8 = kani::any();
    let type_code: u8 = kani::any();
    let len: usize = match kani::any::<u8>() % 4 {
        0 => 0,
        1 => 1,
        2 => 255,
        _ => 256,
    };
    let attr = PathAttribute::Unknown {
        flags,
        type_code,
        value: vec![0xa5; len],
    };

    let mut w = Writer::new();
    encode_one_path_attr(&mut w, &attr, PartialBits::NONE, AsnWidth::Four);
    let wire = w.finish();

    let optional = flags & 0x80 != 0;
    let transitive = flags & 0x40 != 0;
    let extended = len > 255;
    let sent = wire[0];
    assert_eq!(sent & 0x80 != 0, optional);
    assert_eq!(sent & 0x40 != 0, transitive);
    assert_eq!(sent & 0x20 != 0, optional && transitive);
    assert_eq!(sent & 0x10 != 0, extended);
    assert_eq!(sent & 0x0f, 0);
    assert_eq!(wire[1], type_code);
    let header = if extended { 4 } else { 3 };
    assert_eq!(wire.len(), header + len);
    let length_field = if extended {
        usize::from(u16::from_be_bytes([wire[2], wire[3]]))
    } else {
        usize::from(wire[2])
    };
    assert_eq!(length_field, len);

    let mut attributes = Attributes::new(&wire);
    let read = attributes.next().unwrap().unwrap();
    assert_eq!(
        (read.flags, read.type_code, read.value.len()),
        (sent, type_code, len)
    );
    assert!(attributes.next().is_none());

    kani::cover!(
        extended && flags & 0x10 == 0,
        "Extended Length set although not received"
    );
    kani::cover!(
        !extended && flags & 0x10 != 0,
        "Extended Length cleared although received"
    );
}
