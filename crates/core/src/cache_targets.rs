//! The cache table and cache targets (Story 1.3.2). Pure: which cache directories exist per OS, and which
//! tools are asked for theirs. Discovery (sizes, guards) is `adapters::discover_cache`.
//!
//! Maven is deliberately absent: `~/.m2/repository` and its `*-SNAPSHOT` directories are not cleaned in v1.

use crate::kind::SelectorId;
use crate::outcome::SkipReason;
use crate::platform::Platform;
use crate::roots::CacheTool;

/// Where a cache row lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheSource {
    /// Relative to `$HOME`.
    Home(&'static str),
    /// Absolute, outside `$HOME` (only apt).
    Absolute(&'static str),
    /// The tool names its own directory (`go env GOCACHE`, `pip cache dir`).
    Tool(CacheTool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsSet {
    Linux,
    Macos,
    Both,
}

impl OsSet {
    pub fn includes(self, p: Platform) -> bool {
        matches!(
            (self, p),
            (OsSet::Both, _) | (OsSet::Linux, Platform::Linux) | (OsSet::Macos, Platform::Macos)
        )
    }
}

/// Which `--kinds` selector a cache row sits behind. All of them are the `cache` kind in the audit log and
/// `--json`; the group decides the selector, the tier and the in-use check of `adapters::targets::cache_busy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheGroup {
    /// `caches` (and `cache-apt` for the root-only apt row).
    Caches,
    /// `uv`: the uv package cache, pruned by `uv cache prune`.
    Uv,
    /// `plugin`: roots declared in the owner's `kinds.d` files; never a table row.
    Plugin,
    /// `bazel`: shared disk and repository caches.
    Bazel,
}

impl CacheGroup {
    /// The selector a row of this group is listed under (`cache-apt` is decided by the row, not the group).
    pub fn selector(self) -> SelectorId {
        match self {
            CacheGroup::Caches => SelectorId::Caches,
            CacheGroup::Uv => SelectorId::Uv,
            CacheGroup::Plugin => SelectorId::Plugin,
            CacheGroup::Bazel => SelectorId::Bazel,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheRow {
    pub label: &'static str,
    pub source: CacheSource,
    pub os: OsSet,
    /// Only root may clear it (apt).
    pub needs_root: bool,
    pub group: CacheGroup,
}

impl CacheRow {
    /// The apt cache sits behind `cache-apt`, every other cache behind `caches` or its group's selector.
    pub fn is_apt(&self) -> bool {
        self.needs_root && matches!(self.source, CacheSource::Absolute(_))
    }
}

const fn row(label: &'static str, source: CacheSource, os: OsSet) -> CacheRow {
    grouped(label, source, os, CacheGroup::Caches)
}

const fn grouped(
    label: &'static str,
    source: CacheSource,
    os: OsSet,
    group: CacheGroup,
) -> CacheRow {
    CacheRow {
        label,
        source,
        os,
        needs_root: false,
        group,
    }
}

/// The group of the cache row labelled `label` (`Caches` for a label no row has).
/// Every plugin row is labelled `plugin:<id>`; no table row may start so.
pub const PLUGIN_LABEL_PREFIX: &str = "plugin:";

pub fn group_of_label(label: &str) -> CacheGroup {
    if label.starts_with(PLUGIN_LABEL_PREFIX) {
        return CacheGroup::Plugin;
    }
    CACHE_ROWS
        .iter()
        .find(|r| r.label == label)
        .map_or(CacheGroup::Caches, |r| r.group)
}

use CacheSource::{Absolute, Home, Tool};
use OsSet::{Both, Linux, Macos};

/// Every row of both platforms. Ported from the old `LINUX_CACHE_TARGETS` / `MACOS_CACHE_TARGETS` plus the
/// Linux Playwright cache, apt, Homebrew and the two tool-owned caches.
pub const CACHE_ROWS: &[CacheRow] = &[
    row("npm _cacache", Home(".npm/_cacache"), Both),
    row("Gradle caches", Home(".gradle/caches"), Both),
    row("Cargo registry cache", Home(".cargo/registry/cache"), Both),
    row("Cargo registry src", Home(".cargo/registry/src"), Both),
    row("Playwright browsers", Home(".cache/ms-playwright"), Linux),
    CacheRow {
        label: "apt archives",
        source: Absolute("/var/cache/apt/archives"),
        os: Linux,
        needs_root: true,
        group: CacheGroup::Caches,
    },
    row("JetBrains caches", Home("Library/Caches/JetBrains"), Macos),
    row(
        "Xcode DerivedData cache",
        Home("Library/Caches/com.apple.dt.Xcode"),
        Macos,
    ),
    row(
        "Xcode DerivedData",
        Home("Library/Developer/Xcode/DerivedData"),
        Macos,
    ),
    row(
        "Playwright browsers",
        Home("Library/Caches/ms-playwright"),
        Macos,
    ),
    row("Homebrew cache", Home("Library/Caches/Homebrew"), Macos),
    row("Go build cache", Tool(CacheTool::Go), Both),
    row("pip cache", Tool(CacheTool::Pip), Both),
    // `uv cache prune` empties what is unreachable; the directory is the default `uv cache dir` (a moved
    // `UV_CACHE_DIR` is not followed).
    grouped("uv cache", Home(".cache/uv"), Linux, CacheGroup::Uv),
    grouped("uv cache", Home("Library/Caches/uv"), Macos, CacheGroup::Uv),
    // The shared content-addressed caches only. Output bases are not rows: they are named by a hash, which
    // the frozen `NamePattern` of the delete engine cannot express.
    grouped(
        "Bazel disk cache",
        Home(".cache/bazel-disk-cache"),
        Both,
        CacheGroup::Bazel,
    ),
    grouped(
        "Bazel disk cache (stapler-squad)",
        Home(".cache/stapler-squad-bazel/disk"),
        Both,
        CacheGroup::Bazel,
    ),
    grouped(
        "Bazel repository cache (stapler-squad)",
        Home(".cache/stapler-squad-bazel/repo"),
        Both,
        CacheGroup::Bazel,
    ),
];

/// A cache cleaned by running its own tool instead of removing a path (Story 2.3.2). The classify allowlist
/// of `ports::TABLE` has the matching `Mutating` row for each; `program` is tried in order and the first
/// installed one runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheCommand {
    /// The `CacheRow` label whose directory is measured before and after.
    pub label: &'static str,
    pub programs: &'static [&'static str],
    pub args: &'static [&'static str],
    /// Wording for the report row, when the behaviour differs from the old bash tool.
    pub row_note: Option<&'static str>,
}

impl CacheCommand {
    pub fn argv(&self, program: &str) -> Vec<String> {
        std::iter::once(program)
            .chain(self.args.iter().copied())
            .map(str::to_string)
            .collect()
    }
}

/// Label of the simulator row. `xcrun simctl delete unavailable` has no `CACHE_ROWS` row yet: its directory
/// would be a new line in the owner-pinned `ci/allowed-roots.txt`, which only the owner re-pins.
pub const SIMCTL_LABEL: &str = "iOS simulators (unavailable)";

pub const CACHE_COMMANDS: &[CacheCommand] = &[
    CacheCommand {
        label: "Go build cache",
        programs: &["go"],
        args: &["clean", "-cache"],
        row_note: None,
    },
    CacheCommand {
        label: "pip cache",
        programs: &["pip", "pip3"],
        args: &["cache", "purge"],
        row_note: None,
    },
    CacheCommand {
        label: "Homebrew cache",
        programs: &["brew"],
        args: &["cleanup"],
        row_note: Some("brew cleanup (Homebrew's default prune window; --prune=all is not run)"),
    },
    CacheCommand {
        label: "uv cache",
        programs: &["uv"],
        args: &["cache", "prune"],
        row_note: Some(
            "uv cache prune (removes unreachable entries only; the estimate is the whole cache, the measured bytes are what prune freed)",
        ),
    },
    CacheCommand {
        label: SIMCTL_LABEL,
        programs: &["xcrun"],
        args: &["simctl", "delete", "unavailable"],
        row_note: None,
    },
    CacheCommand {
        label: "apt archives",
        programs: &["apt-get"],
        args: &["clean"],
        row_note: None,
    },
];

/// The command that cleans the cache row `label`, if it is cleaned by a tool.
pub fn cache_command(label: &str) -> Option<&'static CacheCommand> {
    CACHE_COMMANDS.iter().find(|c| c.label == label)
}

/// Whether the euid rules out a cache row (`design/ux.md` 3.5, UX-25): the apt cache needs root, and a root
/// run never touches user-owned caches (the decision is the euid, not `HOME`, which `sudo` may or may not
/// reset) unless the caller named the root or home explicitly.
pub fn root_decision(needs_root: bool, euid: u32, explicit_root: bool) -> Option<SkipReason> {
    match (needs_root, euid == 0) {
        (true, false) => Some(SkipReason::NeedsRoot),
        (false, true) if !explicit_root => Some(SkipReason::RootRestricted),
        _ => None,
    }
}

/// The rows that apply on `platform`, in table order.
pub fn cache_table(platform: Platform) -> Vec<CacheRow> {
    CACHE_ROWS
        .iter()
        .copied()
        .filter(|r| r.os.includes(platform))
        .collect()
}

/// A row with whether this platform supports it; an unsupported one carries the stated reason
/// (`not supported on macOS`) so it is never silently omitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowAvailability {
    pub row: CacheRow,
    pub unsupported: Option<String>,
}

pub fn platform_name(p: Platform) -> &'static str {
    match p {
        Platform::Linux => "Linux",
        Platform::Macos => "macOS",
    }
}

/// Every row with its availability on `platform`.
pub fn cache_table_with_availability(platform: Platform) -> Vec<RowAvailability> {
    CACHE_ROWS
        .iter()
        .map(|r| RowAvailability {
            row: *r,
            unsupported: (!r.os.includes(platform))
                .then(|| format!("not supported on {}", platform_name(platform))),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_are_relative_or_absolute_and_labelled() {
        for r in CACHE_ROWS {
            assert!(!r.label.is_empty());
            match r.source {
                Home(p) => assert!(!p.starts_with('/'), "{p}"),
                Absolute(p) => assert!(p.starts_with('/'), "{p}"),
                Tool(_) => {}
            }
        }
    }
}
