#![no_main]
#![forbid(unsafe_code)]

use libfuzzer_sys::fuzz_target;
use ironbgp_rpki::decode_for_fuzzing;

fuzz_target!(|data: &[u8]| {
    decode_for_fuzzing(data);
});
