#![no_main]

// Daemon responses are untrusted input to pathvector-client. The entry point
// decodes the bytes as every response message the client converts and checks
// each conversion against the schema and RFC 4360 (see its module docs).

use libfuzzer_sys::fuzz_target;
use pathvector_client::fuzzing::convert_responses;

fuzz_target!(|data: &[u8]| {
    convert_responses(data);
});
