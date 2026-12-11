#![no_main]
#![forbid(unsafe_code)]

// A BMP byte stream from an untrusted router: framed by `BmpCodec`, each
// frame decoded and applied by `RouterMonitor`, exactly as the station does.

use bytes::BytesMut;
use libfuzzer_sys::fuzz_target;
use ironbgp_bmp::{Action, BmpCodec, RouterMonitor};
use tokio_util::codec::Decoder;

fuzz_target!(|data: &[u8]| {
    let mut codec = BmpCodec::new(1 << 16);
    let mut buf = BytesMut::from(data);
    let mut monitor = RouterMonitor::new();
    let mut events = Vec::new();
    while let Ok(Some(frame)) = codec.decode(&mut buf) {
        if monitor.handle_frame(&frame, &mut events) == Action::Close {
            break;
        }
        events.clear();
    }
});
