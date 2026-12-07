#![no_main]

use libfuzzer_sys::fuzz_target;
use rtci_video::fuzzing::frame_assembly;

fuzz_target!(|data: &[u8]| {
    frame_assembly(data, std::time::Instant::now());
});
