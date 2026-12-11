#![no_main]
#![forbid(unsafe_code)]

// Daemon responses are untrusted input to ironbgp-client. The entry point
// decodes the bytes as every response message the client converts and checks
// each conversion against the schema and RFC 4360 (see its module docs).

use libfuzzer_sys::fuzz_target;
use ironbgp_client::fuzzing::convert_responses;

fuzz_target!(|data: &[u8]| {
    convert_responses(data);
});
