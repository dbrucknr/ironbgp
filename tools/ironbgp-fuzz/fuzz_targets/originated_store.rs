#![no_main]
#![forbid(unsafe_code)]

// The originated-route store as a start finds it (ADR-073, #501): any bytes at
// the store's path, opened by the daemon's own `OriginatedStore::open`
// (crates/ironbgpd/src/originated_store.rs, compiled here by path because
// ironbgpd is a binary crate).
//
// The oracle below reads the format as the module documents it, without the
// module's code, and the start's verdict must match it:
//
// - "A 15-byte header, MAGIC (14 bytes) and a belief byte (0 unconfirmed,
//   1 confirmed; anything else is damage)". Records are
//   `kind | family | prefix length | address (4 or 16 bytes, none for a mark)
//   | payload length u32 LE | payload | CRC-32 (IEEE) u32 LE of everything
//   before it`. A payload over 8 MiB is damage; a withdrawal or mark has none;
//   a key has a known family, a length it allows and no host bits.
// - "A crash in an append leaves a torn last record ... the next start cuts it
//   off." Any other damage is never half-trusted: "A damaged one is moved
//   aside to <path>.corrupt and a new one is started", unconfirmed.
// - "A start that reads the file intact appends a Kind::Mark", and "A start
//   that reads an unconfirmed file whole gives F = 0 ... and keeps it
//   unconfirmed."
//
// And the start converges: opening the file that start left is intact, with
// the same belief and one more mark.

#[allow(dead_code, unused_imports, clippy::all)]
#[path = "../../../crates/ironbgpd/src/owner_only_file.rs"]
mod owner_only_file;

#[allow(dead_code, unused_imports, clippy::all)]
#[path = "../../../crates/ironbgpd/src/proto.rs"]
mod proto;

#[allow(dead_code, unused_imports, clippy::all)]
#[path = "../../../crates/ironbgpd/src/originated_store.rs"]
mod originated_store;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use libfuzzer_sys::fuzz_target;
use originated_store::{Contents, Damage, Opened, OriginatedStore};

const MAGIC: &[u8; 14] = b"IRONBGP-ORIG\x00\x02";
const HEADER_LEN: usize = 15;
const MAX_PAYLOAD: u64 = 8 << 20;

#[derive(Debug, PartialEq, Eq)]
enum Want {
    Header,
    Record(u64),
    Whole {
        confirmed: bool,
        originations: u64,
        withdrawals: u64,
        marks: u64,
        end: u64,
        torn: bool,
    },
}

/// The documented format, read independently. Also returns where each
/// origination starts: whether its payload is a route is not judged here.
fn parse(d: &[u8]) -> (Want, Vec<u64>) {
    let mut originate_at = Vec::new();
    if d.len() < HEADER_LEN || &d[..14] != MAGIC {
        return (Want::Header, originate_at);
    }
    let confirmed = match d[14] {
        0 => false,
        1 => true,
        _ => return (Want::Header, originate_at),
    };
    let (mut originations, mut withdrawals, mut marks) = (0, 0, 0);
    let mut off = HEADER_LEN;
    let whole = |o, w, m, end: usize, torn| Want::Whole {
        confirmed,
        originations: o,
        withdrawals: w,
        marks: m,
        end: end as u64,
        torn,
    };
    loop {
        let rem = d.len() - off;
        if rem == 0 {
            return (
                whole(originations, withdrawals, marks, off, false),
                originate_at,
            );
        }
        if rem < 3 {
            return (
                whole(originations, withdrawals, marks, off, true),
                originate_at,
            );
        }
        let at = off as u64;
        let (kind, family, len) = (d[off], d[off + 1], d[off + 2]);
        if !(1..=3).contains(&kind) {
            return (Want::Record(at), originate_at);
        }
        let addr = if kind == 3 {
            if family != 0 || len != 0 {
                return (Want::Record(at), originate_at);
            }
            0
        } else {
            match family {
                4 => 4,
                6 => 16,
                _ => return (Want::Record(at), originate_at),
            }
        };
        if rem < 3 + addr + 4 {
            return (
                whole(originations, withdrawals, marks, off, true),
                originate_at,
            );
        }
        let p = off + 3 + addr;
        let payload_len = u64::from(u32::from_le_bytes(d[p..p + 4].try_into().unwrap()));
        if payload_len > MAX_PAYLOAD {
            return (Want::Record(at), originate_at);
        }
        let need = 3 + addr + 4 + payload_len as usize + 4;
        if rem < need {
            return (
                whole(originations, withdrawals, marks, off, true),
                originate_at,
            );
        }
        let body = &d[off..off + need - 4];
        let crc = u32::from_le_bytes(d[off + need - 4..off + need].try_into().unwrap());
        if crc32fast::hash(body) != crc {
            return (Want::Record(at), originate_at);
        }
        if kind != 3 {
            let bytes = &d[off + 3..off + 3 + addr];
            let max = if family == 4 { 32 } else { 128 };
            if len > max {
                return (Want::Record(at), originate_at);
            }
            // No host bits: every bit past `len` is zero.
            for bit in usize::from(len)..addr * 8 {
                if bytes[bit / 8] & (0x80 >> (bit % 8)) != 0 {
                    return (Want::Record(at), originate_at);
                }
            }
        }
        match kind {
            1 => {
                originate_at.push(at);
                originations += 1;
            }
            2 if payload_len != 0 => return (Want::Record(at), originate_at),
            2 => withdrawals += 1,
            _ if payload_len != 0 => return (Want::Record(at), originate_at),
            _ => marks += 1,
        }
        off += need;
    }
}

fn mark() -> Vec<u8> {
    let mut m = vec![3, 0, 0, 0, 0, 0, 0];
    let crc = crc32fast::hash(&m);
    m.extend_from_slice(&crc.to_le_bytes());
    m
}

fn dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let base = if Path::new("/dev/shm").is_dir() {
            PathBuf::from("/dev/shm")
        } else {
            std::env::temp_dir()
        };
        let d = base.join(format!("ironbgp-fuzz-store-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    })
}

fn open(path: &Path) -> Opened {
    let (store, opened) = OriginatedStore::open(path, Arc::new(|_| {}));
    assert!(
        store.is_some(),
        "a writable directory, yet no store: {opened:?}"
    );
    opened
}

fn as_want(c: &Contents) -> Want {
    Want::Whole {
        confirmed: c.confirmed,
        originations: c.originations,
        withdrawals: c.withdrawals,
        marks: c.marks,
        end: c.end,
        torn: c.torn,
    }
}

/// Rewrites the checksum of every complete record, framed as `parse` frames
/// them, so that mutation reaches what lies behind the checksum (keys,
/// payloads, torn tails) rather than only checksum mismatches.
fn fix_checksums(d: &mut [u8]) {
    let mut off = HEADER_LEN;
    while d.len() >= off + 3 {
        let addr = match (d[off], d[off + 1]) {
            (3, _) => 0,
            (_, 4) => 4,
            (_, 6) => 16,
            _ => return,
        };
        let p = off + 3 + addr;
        if d.len() < p + 4 {
            return;
        }
        let payload_len = u32::from_le_bytes(d[p..p + 4].try_into().unwrap()) as usize;
        let need = 3 + addr + 4 + payload_len + 4;
        if payload_len as u64 > MAX_PAYLOAD || d.len() < off + need {
            return;
        }
        let crc = crc32fast::hash(&d[off..off + need - 4]);
        d[off + need - 4..off + need].copy_from_slice(&crc.to_le_bytes());
        off += need;
    }
}

fuzz_target!(|input: &[u8]| {
    let Some((&choice, rest)) = input.split_first() else {
        return;
    };
    let mut owned = rest.to_vec();
    if choice & 1 == 1 {
        fix_checksums(&mut owned);
    }
    let data = &owned[..];
    let path = dir().join("store");
    let aside = dir().join("store.corrupt");
    let _ = fs::remove_file(&path);
    let _ = fs::remove_file(&aside);
    fs::write(&path, data).unwrap();

    let (want, originate_at) = parse(data);
    let opened = open(&path);
    let on_disk = fs::read(&path).unwrap();

    let believed = match (&want, &opened) {
        (
            Want::Header,
            Opened::Corrupt {
                damage: Damage::Header,
                ..
            },
        ) => None,
        (
            Want::Record(at),
            Opened::Corrupt {
                damage: Damage::Record { at: got, .. },
                ..
            },
        ) if at == got => None,
        // A payload that is not a route, which the oracle cannot tell: only an
        // origination the oracle read whole, before any damage it found.
        (
            _,
            Opened::Corrupt {
                damage: Damage::Record { at, why },
                ..
            },
        ) if *why == "payload is not a route"
            && originate_at.contains(at)
            && match want {
                Want::Record(w) => *at < w,
                _ => true,
            } =>
        {
            None
        }
        (
            Want::Whole {
                confirmed: true, ..
            },
            Opened::Intact(c),
        )
        | (
            Want::Whole {
                confirmed: false, ..
            },
            Opened::Unconfirmed(c),
        ) if as_want(c) == want => Some(*c),
        _ => panic!("expected {want:?}, the start found {opened:?}"),
    };

    match believed {
        None => {
            // Set aside exactly as found, and a new unconfirmed file begun.
            assert_eq!(
                fs::read(&aside).unwrap(),
                data,
                "the damaged file set aside"
            );
            let mut fresh = MAGIC.to_vec();
            fresh.push(0);
            assert_eq!(
                on_disk, fresh,
                "a new store after damage is empty and unconfirmed"
            );
        }
        Some(c) => {
            assert!(!aside.exists(), "an intact store was set aside");
            let mut expect = data[..c.end as usize].to_vec();
            expect.extend_from_slice(&mark());
            assert_eq!(on_disk, expect, "the torn tail cut off and a mark appended");
        }
    }

    // The next start believes what this one left, as much as this one did.
    let again = open(&path);
    match (believed, again) {
        (None, Opened::Unconfirmed(c)) => {
            assert_eq!(
                (c.originations, c.withdrawals, c.marks, c.torn),
                (0, 0, 0, false)
            );
        }
        (Some(before), Opened::Intact(c) | Opened::Unconfirmed(c)) => {
            assert_eq!(c.confirmed, before.confirmed, "belief changed on reopening");
            assert_eq!(
                (c.originations, c.withdrawals, c.marks, c.torn),
                (
                    before.originations,
                    before.withdrawals,
                    before.marks + 1,
                    false
                ),
                "reopened contents"
            );
        }
        (before, after) => panic!("reopened: {after:?} after {before:?}"),
    }
});
