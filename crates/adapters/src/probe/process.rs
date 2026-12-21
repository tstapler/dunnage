//! `process_named` (Story 4.2.1): matches `/proc/<pid>/comm` exactly. Where `/proc` cannot be listed
//! (macOS, restricted mounts) nothing is known to be absent, so the answer is `Unknown`.

use std::fs;

use dunnage_core::Tri;

/// The kernel truncates `comm` to 15 bytes, so longer names are compared on their first 15.
fn comm_matches(comm: &str, name: &str) -> bool {
    let want: String = name.chars().take(15).collect();
    comm.trim_end_matches('\n') == want
}

/// `/proc`, or `$DC_TEST_ROOT/proc` under the fixture harness so a test never sees the developer's own
/// processes. A fixture without that directory reads as `Unknown`, which every caller treats as running.
fn proc_dir() -> std::path::PathBuf {
    match std::env::var_os("DC_TEST_ROOT") {
        Some(root) => std::path::Path::new(&root).join("proc"),
        None => std::path::PathBuf::from("/proc"),
    }
}

pub(super) fn process_named(name: &str) -> Tri {
    let Ok(entries) = fs::read_dir(proc_dir()) else {
        return Tri::Unknown;
    };
    let mut saw_any = false;
    for e in entries.flatten() {
        let fname = e.file_name();
        if !fname.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        saw_any = true;
        // A process that exits mid-scan has no comm; it cannot be the one we are looking for.
        if let Ok(comm) = fs::read_to_string(e.path().join("comm")) {
            if comm_matches(&comm, name) {
                return Tri::Running;
            }
        }
    }
    if saw_any {
        Tri::NotRunning
    } else {
        Tri::Unknown
    }
}

/// Whether the NUL-separated `cmdline` of a process holds `needle` inside one argument.
fn cmdline_has(cmdline: &[u8], needle: &str) -> bool {
    let needle = needle.as_bytes();
    !needle.is_empty()
        && cmdline
            .split(|b| *b == 0)
            .any(|arg| arg.windows(needle.len()).any(|w| w == needle))
}

/// Any process of this user whose command line names `needle`. A process that exits mid-scan, or belongs to
/// another user and cannot be read, is not a match; a `/proc` that cannot be listed is `Unknown`. This
/// process is skipped so that the needle in our own arguments never matches.
pub(super) fn process_cmdline_contains(needle: &str) -> Tri {
    let Ok(entries) = fs::read_dir(proc_dir()) else {
        return Tri::Unknown;
    };
    let me = std::process::id().to_string();
    let mut saw_any = false;
    for e in entries.flatten() {
        let fname = e.file_name();
        let name = fname.to_string_lossy();
        if !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        saw_any = true;
        if name == me.as_str() {
            continue;
        }
        if let Ok(raw) = fs::read(e.path().join("cmdline")) {
            if cmdline_has(&raw, needle) {
                return Tri::Running;
            }
        }
    }
    if saw_any {
        Tri::NotRunning
    } else {
        Tri::Unknown
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn comm_is_matched_exactly_and_truncated_like_the_kernel() {
        assert!(comm_matches("steam\n", "steam"));
        assert!(!comm_matches("steamwebhelper\n", "steam"));
        assert!(comm_matches("abcdefghijklmno\n", "abcdefghijklmnopqrs"));
    }

    #[test]
    fn cmdline_match_is_a_substring_of_one_argument() {
        assert!(cmdline_has(
            b"java\0-jar\0/x/install/ab/A-server.jar\0--x\0",
            "A-server.jar"
        ));
        assert!(!cmdline_has(
            b"java\0-jar\0A-server\0.jar\0",
            "A-server.jar"
        ));
        assert!(!cmdline_has(b"", "A-server.jar"));
        assert!(!cmdline_has(b"abc", ""));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn finds_this_process_and_not_a_made_up_one() {
        let exe = std::env::current_exe().unwrap();
        let me = exe.file_name().unwrap().to_str().unwrap().to_string();
        assert_eq!(process_named(&me), Tri::Running);
        assert_eq!(process_named("no-such-process-dc-xyz"), Tri::NotRunning);
    }
}
