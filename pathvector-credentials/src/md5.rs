//! [`Md5Password`]: a TCP MD5 password that is valid by construction and
//! never printed.

use std::fmt;
use std::str::FromStr;

/// A TCP MD5 password for a BGP session (RFC 2385): 1 to
/// [`Md5Password::MAX_LEN`] bytes of text.
///
/// The constructors reject the two lengths that cannot mean "authenticate
/// with this key" on Linux (`net/ipv4/tcp_ipv4.c`, `tcp_v4_parse_md5_keys`):
///
/// - **Empty.** `if (!cmd.tcpm_keylen) return tcp_md5_do_del(...)`: a zero
///   length *deletes* the peer's key. It is also how proto3 spells an unset
///   string, so an empty password would silently add a peer without
///   authentication. Use `Option::None` for "no MD5".
/// - **Longer than 80 bytes.**
///   `if (cmd.tcpm_keylen > TCP_MD5SIG_MAXKEYLEN) return -EINVAL`.
///
/// The limit counts bytes of the UTF-8 encoding, not characters.
///
/// RFC 2385 §2.0 leaves the form of the key open ("The nature of the key is
/// deliberately left unspecified"), and §4.5 asks implementations to support
/// "at minimum a key composed of a string of printable ASCII of 80 bytes or
/// less". Nothing here narrows that: any text of an accepted length is a
/// password, byte for byte, with no trimming or normalization.
///
/// # Secrecy
///
/// - `Debug` prints `Md5Password(<redacted>)`, whatever the value, so a
///   struct that holds one can derive `Debug`.
/// - There is no `Display`, `Deref` or `AsRef<str>`. Reading the text takes a
///   call to [`expose_secret`](Self::expose_secret) or
///   [`into_secret`](Self::into_secret), so every such site can be found by
///   name.
/// - [`Md5PasswordError`] never contains the rejected value.
///
/// This type guards against accidental disclosure in diagnostics. It does not
/// zero its memory on drop, and its equality test is not constant-time.
///
/// # Serde (`serde` feature)
///
/// A password is a plain string on the wire of any serde format.
/// **Serializing writes the password in clear text**, so that a configuration
/// containing one can be saved and loaded again. Treat serialized output as
/// secret, and do not log it. Deserializing applies the same checks as
/// [`Md5Password::new`], and its errors never quote the input, including
/// input of the wrong type such as an unquoted numeric password.
///
/// # Examples
///
/// ```
/// use pathvector_credentials::{Md5Password, Md5PasswordError};
///
/// let password: Md5Password = "s3cr3t".parse()?;
/// assert_eq!(format!("{password:?}"), "Md5Password(<redacted>)");
/// assert_eq!(password.expose_secret(), "s3cr3t");
///
/// assert_eq!(Md5Password::new(""), Err(Md5PasswordError::Empty));
/// assert_eq!(
///     Md5Password::new("x".repeat(81)),
///     Err(Md5PasswordError::TooLong { len: 81 }),
/// );
/// # Ok::<(), Md5PasswordError>(())
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct Md5Password(String);

impl Md5Password {
    /// Longest accepted password in bytes: Linux's `TCP_MD5SIG_MAXKEYLEN`
    /// (`include/uapi/linux/tcp.h`), which is also the minimum RFC 2385 §4.5
    /// recommends supporting.
    pub const MAX_LEN: usize = 80;

    /// Validates `password`.
    ///
    /// # Errors
    ///
    /// [`Md5PasswordError::Empty`] for an empty string and
    /// [`Md5PasswordError::TooLong`] for more than [`Self::MAX_LEN`] bytes.
    pub fn new(password: impl Into<String>) -> Result<Self, Md5PasswordError> {
        let password = password.into();
        match password.len() {
            0 => Err(Md5PasswordError::Empty),
            len if len > Self::MAX_LEN => Err(Md5PasswordError::TooLong { len }),
            _ => Ok(Self(password)),
        }
    }

    /// The password in clear text. Do not log or display the result.
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    /// Consumes `self` and returns the password in clear text. Do not log or
    /// display the result.
    #[must_use]
    pub fn into_secret(self) -> String {
        self.0
    }
}

impl fmt::Debug for Md5Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Md5Password(<redacted>)")
    }
}

impl FromStr for Md5Password {
    type Err = Md5PasswordError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl TryFrom<&str> for Md5Password {
    type Error = Md5PasswordError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        Self::new(s)
    }
}

impl TryFrom<String> for Md5Password {
    type Error = Md5PasswordError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::new(s)
    }
}

/// Why a string is not a valid [`Md5Password`]. Carries at most the length of
/// the rejected value, never the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Md5PasswordError {
    /// The password is empty. Linux would delete the peer's key instead of
    /// installing one.
    Empty,
    /// The password is longer than [`Md5Password::MAX_LEN`] bytes.
    TooLong {
        /// Length of the rejected password, in bytes.
        len: usize,
    },
}

impl fmt::Display for Md5PasswordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str(
                "TCP MD5 key must not be empty (an empty key would delete the peer's key, \
                 not enable authentication)",
            ),
            Self::TooLong { len } => write!(
                f,
                "TCP MD5 key too long: {len} bytes (max {})",
                Md5Password::MAX_LEN
            ),
        }
    }
}

impl std::error::Error for Md5PasswordError {}
