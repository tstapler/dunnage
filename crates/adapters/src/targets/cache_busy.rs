//! Is a developer-tool cache in use right now? The `uv`, `bazel` and `plugin` selectors share one rule:
//! when the answer is "yes" or "cannot tell", the row is skipped and the reason is data, never waited for and
//! never forced (a held uv lock makes `uv cache prune` wait, so waiting is not an option either).
//!
//! Everything here is read-only. The one write-shaped call is the instant `flock` test of uv's lock file, which
//! is released with the descriptor.

use std::fs::File;
use std::io;
use std::path::Path;

use dunnage_core::cache_targets::CacheGroup;
use dunnage_core::ports::{RunState, SystemProbe};
use dunnage_core::{SkipReason, Tri};
use rustix::fs::{flock, FlockOperation};

/// The jar every Bazel server `java` process is started from (`.../install/<md5>/A-server.jar`).
pub const BAZEL_SERVER_NEEDLE: &str = "A-server.jar";

/// What a lock file says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    Free,
    Held,
    Unknown,
}

/// Whether another open file description holds an `flock` on `path`. An absent file is free: nothing has
/// ever locked it. Tried without waiting and dropped at once.
pub fn flock_state(path: &Path) -> LockState {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return LockState::Free,
        Err(_) => return LockState::Unknown,
    };
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => LockState::Free,
        Err(rustix::io::Errno::WOULDBLOCK) => LockState::Held,
        Err(_) => LockState::Unknown,
    }
}

fn run_state_reason(probe: &dyn SystemProbe, dir: &Path) -> Option<SkipReason> {
    match probe.run_state(dir) {
        RunState::Idle => None,
        RunState::Running => Some(SkipReason::InUse),
        RunState::Unknown => Some(SkipReason::RunStateUnknown),
    }
}

/// Why the cache row at `dir` must not be emptied now, or `None` when it may be. `Caches` rows are never busy
/// here: they keep the rules they always had.
pub fn busy_reason(group: CacheGroup, dir: &Path, probe: &dyn SystemProbe) -> Option<SkipReason> {
    match group {
        CacheGroup::Caches => None,
        CacheGroup::Uv => uv_redirected(
            std::env::var_os("UV_CACHE_DIR").as_deref(),
            std::env::var_os("XDG_CACHE_HOME").as_deref(),
            dir,
        )
        .or_else(|| uv_reason(dir, probe)),
        // A plugin's rules live in its file; `plugin_reason` answers for it. Asked without them, fail closed.
        CacheGroup::Plugin => Some(SkipReason::RunStateUnknown),
        CacheGroup::Bazel => bazel_reason(dir, probe),
    }
}

/// `uv cache prune` follows `UV_CACHE_DIR` and `XDG_CACHE_HOME`, but the row, its lock check and its byte
/// measurement are the fixed default directory. When uv would prune another one, skip rather than prune a cache
/// nobody checked.
fn uv_redirected(
    uv_cache_dir: Option<&std::ffi::OsStr>,
    xdg_cache_home: Option<&std::ffi::OsStr>,
    dir: &Path,
) -> Option<SkipReason> {
    fn set(v: Option<&std::ffi::OsStr>) -> Option<&Path> {
        v.filter(|s| !s.is_empty()).map(Path::new)
    }
    let moved = match (set(uv_cache_dir), set(xdg_cache_home)) {
        (Some(u), _) => u != dir,
        (None, Some(x)) => x.join("uv") != dir,
        (None, None) => false,
    };
    moved.then_some(SkipReason::RunStateUnknown)
}

/// uv: its lock file is held (`uv tool run`, `uvx`, an install), a uv process is alive, or any process holds
/// a file, working directory or mapping below the cache. A live `uvx` tool runs its Python from
/// `archive-v0/<hash>/bin`, which `run_state` sees as a mapping, so an archive in use is never removed.
fn uv_reason(dir: &Path, probe: &dyn SystemProbe) -> Option<SkipReason> {
    match flock_state(&dir.join(".lock")) {
        LockState::Held => return Some(SkipReason::Locked),
        LockState::Unknown => return Some(SkipReason::RunStateUnknown),
        LockState::Free => {}
    }
    // An unreadable process table is left to `run_state`, which answers `Unknown` itself.
    if ["uv", "uvx"]
        .iter()
        .any(|n| probe.process_named(n) == Tri::Running)
    {
        return Some(SkipReason::InUse);
    }
    run_state_reason(probe, dir)
}

/// A plugin's own rules: its lock file is held, a process it lists is running, or anything holds the
/// directory. A lock file that is a link, or cannot be read, is `RunStateUnknown`: skipped, never guessed.
pub fn plugin_reason(
    kind: &crate::plugin::PluginKind,
    dir: &Path,
    probe: &dyn SystemProbe,
) -> Option<SkipReason> {
    if let Some(lock) = &kind.lock_file {
        match std::fs::symlink_metadata(lock) {
            Ok(m) if !m.file_type().is_file() => return Some(SkipReason::RunStateUnknown),
            Ok(_) => match flock_state(lock) {
                LockState::Held => return Some(SkipReason::Locked),
                LockState::Unknown => return Some(SkipReason::RunStateUnknown),
                LockState::Free => {}
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Some(SkipReason::RunStateUnknown),
        }
    }
    for name in &kind.busy_processes {
        match probe.process_named(name) {
            Tri::Running => return Some(SkipReason::InUse),
            Tri::Unknown => return Some(SkipReason::RunStateUnknown),
            Tri::NotRunning => {}
        }
    }
    run_state_reason(probe, dir)
}

/// Bazel: no server of this user is running (a server writes the disk cache as it builds), and nothing holds
/// the directory.
fn bazel_reason(dir: &Path, probe: &dyn SystemProbe) -> Option<SkipReason> {
    match probe.process_cmdline_contains(BAZEL_SERVER_NEEDLE) {
        Tri::Running => return Some(SkipReason::InUse),
        Tri::Unknown => return Some(SkipReason::RunStateUnknown),
        Tri::NotRunning => {}
    }
    run_state_reason(probe, dir)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn uv_redirected_should_skip_only_when_uv_would_prune_another_directory() {
        use super::uv_redirected;
        use std::ffi::OsStr;
        use std::path::Path;
        let dir = Path::new("/h/.cache/uv");
        let o = |s: &'static str| Some(OsStr::new(s));
        assert_eq!(uv_redirected(None, None, dir), None);
        assert_eq!(uv_redirected(o(""), o(""), dir), None);
        assert_eq!(uv_redirected(o("/h/.cache/uv"), None, dir), None);
        assert_eq!(uv_redirected(None, o("/h/.cache"), dir), None);
        assert!(uv_redirected(o("/elsewhere"), None, dir).is_some());
        assert!(uv_redirected(None, o("/elsewhere"), dir).is_some());
        assert!(uv_redirected(o("/h/.cache/uv"), o("/elsewhere"), dir).is_none());
    }
    use dunnage_core::testing::FakeProbe;

    fn hold(path: &Path) -> File {
        let f = File::create(path).unwrap();
        flock(&f, FlockOperation::NonBlockingLockExclusive).unwrap();
        f
    }

    #[test]
    fn a_missing_lock_file_is_free_and_a_held_one_is_held() {
        let d = tempfile::tempdir().unwrap();
        let lock = d.path().join(".lock");
        assert_eq!(flock_state(&lock), LockState::Free);
        let held = hold(&lock);
        assert_eq!(flock_state(&lock), LockState::Held);
        drop(held);
        assert_eq!(flock_state(&lock), LockState::Free);
    }

    #[test]
    fn uv_is_locked_when_its_lock_is_held_whatever_the_processes_say() {
        let d = tempfile::tempdir().unwrap();
        let _held = hold(&d.path().join(".lock"));
        let probe = FakeProbe::new();
        assert_eq!(
            busy_reason(CacheGroup::Uv, d.path(), &probe),
            Some(SkipReason::Locked)
        );
    }

    #[test]
    fn uv_is_in_use_when_a_uv_process_or_a_holder_of_the_cache_exists() {
        let d = tempfile::tempdir().unwrap();
        for name in ["uv", "uvx"] {
            let probe = FakeProbe::new().process(name, Tri::Running);
            assert_eq!(
                busy_reason(CacheGroup::Uv, d.path(), &probe),
                Some(SkipReason::InUse),
                "{name}"
            );
        }
        let probe = FakeProbe::new().run_state_of(d.path(), RunState::Running);
        assert_eq!(
            busy_reason(CacheGroup::Uv, d.path(), &probe),
            Some(SkipReason::InUse)
        );
    }

    #[test]
    fn uv_is_skipped_not_assumed_idle_when_the_process_table_is_unreadable() {
        let d = tempfile::tempdir().unwrap();
        let probe = FakeProbe::new().proc_unreadable();
        assert_eq!(
            busy_reason(CacheGroup::Uv, d.path(), &probe),
            Some(SkipReason::RunStateUnknown)
        );
    }

    #[test]
    fn an_idle_uv_cache_may_be_pruned() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(".lock"), b"").unwrap();
        assert_eq!(
            busy_reason(CacheGroup::Uv, d.path(), &FakeProbe::new()),
            None
        );
    }

    #[test]
    fn bazel_is_in_use_while_a_server_runs_and_unknown_when_it_cannot_be_told() {
        let d = tempfile::tempdir().unwrap();
        let running = FakeProbe::new().cmdline(BAZEL_SERVER_NEEDLE, Tri::Running);
        assert_eq!(
            busy_reason(CacheGroup::Bazel, d.path(), &running),
            Some(SkipReason::InUse)
        );
        let unknown = FakeProbe::new().cmdline(BAZEL_SERVER_NEEDLE, Tri::Unknown);
        assert_eq!(
            busy_reason(CacheGroup::Bazel, d.path(), &unknown),
            Some(SkipReason::RunStateUnknown)
        );
        assert_eq!(
            busy_reason(CacheGroup::Bazel, d.path(), &FakeProbe::new()),
            None
        );
    }

    #[test]
    fn plain_caches_are_never_busy_here() {
        let d = tempfile::tempdir().unwrap();
        let probe = FakeProbe::new().run_state_of(d.path(), RunState::Running);
        assert_eq!(busy_reason(CacheGroup::Caches, d.path(), &probe), None);
    }
}
