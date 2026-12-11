// SPDX-License-Identifier: GPL-2.0-only
#![no_main]
use libfuzzer_sys::fuzz_target;
// Forza Horizon Data Out UDP telemetry.
fuzz_target!(|data: &[u8]| {
    let _ = logi_tf_sim::forza::parse(data);
});
