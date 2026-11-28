//! Serde for [`Md5Password`]: a plain string, serialized in clear text and
//! validated on the way in.
//!
//! The `Deserialize` impl is hand-written so that no error ever contains the
//! input. A derived impl would let the format report the value itself (an
//! unquoted numeric password would appear in an "invalid type" message), and
//! such errors end up in logs.

use std::fmt;

use serde::de::{self, Deserialize, Deserializer, Visitor};
use serde::ser::{Serialize, Serializer};

use crate::Md5Password;

impl Serialize for Md5Password {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.expose_secret())
    }
}

impl<'de> Deserialize<'de> for Md5Password {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Text formats are self-describing, and asking them for "whatever is
        // there" hands every type to the visitor below. Asking for a string
        // instead lets some of them (serde_json among them) report a wrong
        // type on their own, quoting the value. Binary formats may not
        // support `deserialize_any`, and have no such messages.
        if deserializer.is_human_readable() {
            deserializer.deserialize_any(PasswordVisitor)
        } else {
            deserializer.deserialize_string(PasswordVisitor)
        }
    }
}

struct PasswordVisitor;

/// The message for any non-string input. Contains no part of the input.
fn not_a_string<E: de::Error>() -> E {
    E::custom("md5_password must be a quoted string")
}

impl Visitor<'_> for PasswordVisitor {
    type Value = Md5Password;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a TCP MD5 password string")
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Md5Password, E> {
        Md5Password::new(v).map_err(E::custom)
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Md5Password, E> {
        Md5Password::new(v).map_err(E::custom)
    }

    // The default methods below would quote the value in their errors.

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Md5Password, E> {
        Err(not_a_string())
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Md5Password, E> {
        Err(not_a_string())
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Md5Password, E> {
        Err(not_a_string())
    }

    fn visit_i128<E: de::Error>(self, _: i128) -> Result<Md5Password, E> {
        Err(not_a_string())
    }

    fn visit_u128<E: de::Error>(self, _: u128) -> Result<Md5Password, E> {
        Err(not_a_string())
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Md5Password, E> {
        Err(not_a_string())
    }
}
