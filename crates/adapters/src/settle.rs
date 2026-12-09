//! `settle`: `syncfs` once, then poll `data.bytes_used` until two equal samples or the timeout (Task 1.2.2b,
//! ADR-004). btrfs frees space lazily, so a read right after the last delete under-reports the drop; a
//! timeout returns the last value with `stable: false`, which the summary labels `provisional`. A counter that
//! cannot be read three times running also returns `stable: false` (no value) at once; the summary text
//! still says "falling" for that case.

use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use dunnage_core::Settled;

/// Flush the filesystem holding `path`. Best effort: a failure only makes the wait longer.
#[cfg(target_os = "linux")]
pub fn sync_filesystem(path: &Path) {
    if let Ok(f) = fs::File::open(path) {
        let _ = rustix::fs::syncfs(&f);
    }
}

#[cfg(not(target_os = "linux"))]
pub fn sync_filesystem(_path: &Path) {}

/// Unreadable this many times in a row, [`settle`] gives up instead of polling until the timeout.
const MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// One reading of the allocation counter that [`settle`] polls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reading {
    /// The filesystem has no such counter (not btrfs): stable by definition.
    NoCounter,
    Value(u64),
    /// The counter exists but could not be read: never stable, and it breaks a run of matching values.
    Failed,
}

/// `sync` runs once; `read` returns the counter and is called at least twice before a stable answer.
pub fn settle(
    sync: impl FnOnce(),
    mut read: impl FnMut() -> Reading,
    timeout: Duration,
    poll: Duration,
) -> Settled {
    sync();
    let start = Instant::now();
    let mut samples = 0_u32;
    let mut last: Option<u64> = None;
    let mut failures = 0_u32;
    loop {
        let reading = read();
        samples += 1;
        failures = if reading == Reading::Failed {
            failures + 1
        } else {
            0
        };
        if failures >= MAX_CONSECUTIVE_FAILURES {
            // retrying will not help and nobody should wait out the whole timeout for it
            return settled(false, None, samples, start);
        }
        let used = match reading {
            Reading::NoCounter => return settled(true, None, samples, start),
            Reading::Value(v) => Some(v),
            Reading::Failed => None,
        };
        if used.is_some() && samples > 1 && used == last {
            return settled(true, used, samples, start);
        }
        last = used;
        if start.elapsed() >= timeout {
            return settled(false, used, samples, start);
        }
        // never shortened to fit `timeout`: reads closer than `poll` can match while the counter still moves
        thread::sleep(poll);
    }
}

fn settled(stable: bool, data_bytes_used: Option<u64>, samples: u32, start: Instant) -> Settled {
    Settled {
        stable,
        data_bytes_used,
        samples,
        waited_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
    }
}
