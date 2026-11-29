# pathvector-credentials

Credential types shared by `pathvectord`, `pathvector-client` and
`pathvector-sys`. Each one is valid by construction and never prints its
secret.

## `Md5Password`

The TCP MD5 password of a BGP session
([RFC 2385](https://www.rfc-editor.org/rfc/rfc2385)): 1 to 80 bytes of text.

```rust
use pathvector_credentials::{Md5Password, Md5PasswordError};

let password: Md5Password = "s3cr3t".parse()?;

// Debug output never contains the password, so structs holding one can
// derive Debug.
assert_eq!(format!("{password:?}"), "Md5Password(<redacted>)");

// Reading it back is explicit.
assert_eq!(password.expose_secret(), "s3cr3t");

// The lengths Linux cannot sign with are unrepresentable.
assert_eq!(Md5Password::new(""), Err(Md5PasswordError::Empty));
assert_eq!(
    Md5Password::new("x".repeat(81)),
    Err(Md5PasswordError::TooLong { len: 81 }),
);
# Ok::<(), Md5PasswordError>(())
```

The 80-byte limit is Linux's `TCP_MD5SIG_MAXKEYLEN`, and the minimum that
RFC 2385 §4.5 recommends supporting. It counts bytes, not characters.

### Serde policy

Behind the optional `serde` feature a password is a plain string:

| Direction | Behaviour |
|---|---|
| Serialize | Writes the password **in clear text**, so configuration round trips. Treat the output as secret. |
| Deserialize | Rejects empty, over-long and non-string input. Errors never quote the input. |
| `Debug` | Always redacted, with or without the feature. |

### Limits

The type prevents accidental disclosure in diagnostics. It does not zero its
memory on drop, protect the password in files or in transit, or compare in
constant time.

## Why a separate crate

`pathvector-client` must stay usable without the BGP implementation, and the
daemon must not depend on the client. This crate has no required
dependencies, so both can share one definition.
