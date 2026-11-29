//! Boundaries and properties of [`Md5Password`], through the public API.

use pathvector_credentials::{Md5Password, Md5PasswordError};
use proptest::prelude::*;

/// Linux `tcp_v4_parse_md5_keys`: a zero key length deletes the key, and more
/// than `TCP_MD5SIG_MAXKEYLEN` (80) is `EINVAL`. RFC 2385 §4.5 asks for "a
/// string of printable ASCII of 80 bytes or less" to be supported.
#[test]
fn boundaries_are_0_1_80_and_81_bytes() {
    assert_eq!(Md5Password::MAX_LEN, 80);
    assert_eq!(Md5Password::new(""), Err(Md5PasswordError::Empty));
    for len in [1, 80] {
        let text = "x".repeat(len);
        assert_eq!(Md5Password::new(&text).unwrap().expose_secret(), text);
    }
    assert_eq!(
        Md5Password::new("x".repeat(81)),
        Err(Md5PasswordError::TooLong { len: 81 })
    );
}

/// The limit is on bytes, which is what the kernel counts, not characters.
#[test]
fn multi_byte_characters_count_as_their_utf8_bytes() {
    // 2 bytes each: 40 fit, 41 do not.
    assert!(Md5Password::new("é".repeat(40)).is_ok());
    assert_eq!(
        Md5Password::new("é".repeat(41)),
        Err(Md5PasswordError::TooLong { len: 82 })
    );
    // 4 bytes each: 20 fit; one more ASCII byte does not.
    assert!(Md5Password::new("🔑".repeat(20)).is_ok());
    assert_eq!(
        Md5Password::new(format!("{}x", "🔑".repeat(20))),
        Err(Md5PasswordError::TooLong { len: 81 })
    );
}

#[test]
fn every_constructor_applies_the_same_rules() {
    assert_eq!("".parse::<Md5Password>(), Err(Md5PasswordError::Empty));
    assert_eq!(Md5Password::try_from(""), Err(Md5PasswordError::Empty));
    assert_eq!(
        Md5Password::try_from(String::new()),
        Err(Md5PasswordError::Empty)
    );
    let ok: Md5Password = "k".parse().unwrap();
    assert_eq!(Md5Password::try_from("k"), Ok(ok.clone()));
    assert_eq!(Md5Password::try_from(String::from("k")), Ok(ok.clone()));
    assert_eq!(ok.into_secret(), "k");
}

#[test]
fn error_messages_never_contain_the_rejected_value() {
    let secret = format!("hunter2-synthetic-key{}", "x".repeat(80));
    let err = Md5Password::new(&secret).unwrap_err();
    for shown in [err.to_string(), format!("{err:?}"), format!("{err:#?}")] {
        assert!(!shown.contains("hunter2"), "leaked: {shown}");
    }
}

/// Text of 1 to 80 bytes made of any characters.
fn valid_text() -> impl Strategy<Value = String> {
    proptest::collection::vec(any::<char>(), 1..=80).prop_map(|chars| {
        let mut text = String::new();
        for c in chars {
            if text.len() + c.len_utf8() > Md5Password::MAX_LEN {
                break;
            }
            text.push(c);
        }
        text
    })
}

proptest! {
    #[test]
    fn prop_every_valid_text_is_kept_byte_for_byte(text in valid_text()) {
        let password = Md5Password::new(text.as_str()).unwrap();
        prop_assert_eq!(password.expose_secret(), text.as_str());
    }

    /// Non-interference: every `Debug` form is the same constant whatever the
    /// password is, so none of them can contain it.
    #[test]
    fn prop_debug_never_depends_on_the_password(text in valid_text()) {
        let password = Md5Password::new(text).unwrap();
        prop_assert_eq!(format!("{password:?}"), "Md5Password(<redacted>)");
        prop_assert_eq!(format!("{password:#?}"), "Md5Password(<redacted>)");
        prop_assert_eq!(
            format!("{:?}", Some(&password)),
            "Some(Md5Password(<redacted>))"
        );
        prop_assert_eq!(
            format!("{:?}", vec![(1, password)]),
            "[(1, Md5Password(<redacted>))]"
        );
    }

    #[test]
    fn prop_over_80_bytes_is_rejected_with_the_length_only(len in 81usize..1024) {
        prop_assert_eq!(
            Md5Password::new("a".repeat(len)),
            Err(Md5PasswordError::TooLong { len })
        );
    }
}

// ── Serde ─────────────────────────────────────────────────────────────────────

#[cfg(feature = "serde")]
mod serde_policy {
    use serde::{Deserialize, Serialize};

    use super::*;

    #[derive(Serialize, Deserialize)]
    struct Holder {
        md5_password: Md5Password,
    }

    proptest! {
        /// Configuration round trips are exact, in TOML (the daemon's config
        /// and sidecar) and in JSON.
        #[test]
        fn prop_round_trips_through_toml_and_json(text in valid_text()) {
            let holder = Holder { md5_password: Md5Password::new(text.as_str()).unwrap() };
            let toml_text = toml::to_string(&holder).unwrap();
            let json_text = serde_json::to_string(&holder).unwrap();
            let from_toml: Holder = toml::from_str(&toml_text).unwrap();
            let from_json: Holder = serde_json::from_str(&json_text).unwrap();
            prop_assert_eq!(from_toml.md5_password.expose_secret(), text.as_str());
            prop_assert_eq!(from_json.md5_password.expose_secret(), text.as_str());
        }
    }

    /// Wrong types and bad lengths are refused, and the parser's message
    /// never contains the input. (TOML's `Display` also quotes the source
    /// line, which `pathvectord::config::describe_toml_error` strips, so the
    /// message alone is checked there.)
    #[test]
    fn errors_never_quote_the_input() {
        let long = format!("\"73556120071{}\"", "x".repeat(80));
        for value in [
            "73556120071",
            "-73556120071",
            "73556120071.5",
            "[73556120071]",
            "{ a = 73556120071 }",
            long.as_str(),
        ] {
            let err = toml::from_str::<Holder>(&format!("md5_password = {value}"))
                .err()
                .expect(value);
            assert!(!err.message().contains("73556120071"), "{}", err.message());
        }
        for value in [
            "73556120071",
            "-73556120071",
            "73556120071.5",
            "18446744073709551615",
            "[73556120071]",
            r#"{"a":73556120071}"#,
            long.as_str(),
        ] {
            let err = serde_json::from_str::<Holder>(&format!(r#"{{"md5_password":{value}}}"#))
                .err()
                .expect(value);
            assert!(!err.to_string().contains("73556120071"), "{err}");
            assert!(!err.to_string().contains("18446744073709551615"), "{err}");
        }
        // Booleans cannot carry a key, but must be refused too.
        assert!(toml::from_str::<Holder>("md5_password = true").is_err());
        assert!(serde_json::from_str::<Holder>(r#"{"md5_password":true}"#).is_err());
        assert!(serde_json::from_str::<Holder>(r#"{"md5_password":""}"#).is_err());
    }
}
