//! `Kind`, `Risk`, the `--kinds` ids (`SelectorId`) and the rule that derives one from the other.

use serde::{Deserialize, Serialize};

use crate::candidate::{DockerFacts, KindFacts};

/// Closed list of cleanable families. The exact kind appears in `--json` and the audit log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Cache,
    Worktree,
    NodeModules,
    CargoTarget,
    /// A directory inside a cargo target (`incremental/`, a stale profile's `deps/`, ...): the finer-grained
    /// offer for a target that is still too young to remove whole.
    CargoArtifact,
    /// An aged unpacked crate or git checkout below `CARGO_HOME`.
    CargoHome,
    DockerImage,
    DockerBuildCache,
    DockerVolume,
    SteamPrefix,
    SteamShaderCache,
    SteamRemnant,
    BtrfsBalance,
    BtrfsTrim,
    /// The explorer's marked set (Story 6.6.2, ADR-006). Not in [`Kind::ALL`]: only `dunnage explore`
    /// builds candidates of this kind.
    ExplorerSelection,
    /// Test-only (Story 2.3.4): a stale directory removed by the `fixture-destructive` target. The variant
    /// does not exist in a build without `test-support`, so a release binary cannot name it.
    #[cfg(feature = "test-support")]
    FixtureStale,
}

impl Kind {
    pub const ALL: [Kind; 14] = [
        Kind::Cache,
        Kind::Worktree,
        Kind::NodeModules,
        Kind::CargoTarget,
        Kind::CargoArtifact,
        Kind::CargoHome,
        Kind::DockerImage,
        Kind::DockerBuildCache,
        Kind::DockerVolume,
        Kind::SteamPrefix,
        Kind::SteamShaderCache,
        Kind::SteamRemnant,
        Kind::BtrfsBalance,
        Kind::BtrfsTrim,
    ];

    /// The kebab-case id used in JSON and the audit log.
    pub fn id(self) -> &'static str {
        match self {
            Kind::Cache => "cache",
            Kind::Worktree => "worktree",
            Kind::NodeModules => "node-modules",
            Kind::CargoTarget => "cargo-target",
            Kind::CargoArtifact => "cargo-artifact",
            Kind::CargoHome => "cargo-home",
            Kind::DockerImage => "docker-image",
            Kind::DockerBuildCache => "docker-build-cache",
            Kind::DockerVolume => "docker-volume",
            Kind::SteamPrefix => "steam-prefix",
            Kind::SteamShaderCache => "steam-shader-cache",
            Kind::SteamRemnant => "steam-remnant",
            Kind::BtrfsBalance => "btrfs-balance",
            Kind::BtrfsTrim => "btrfs-trim",
            Kind::ExplorerSelection => "explorer-selection",
            #[cfg(feature = "test-support")]
            Kind::FixtureStale => "fixture-stale",
        }
    }

    /// The family id the KIND column shows (the `--kinds` id of the family the kind belongs to).
    pub fn family(self) -> &'static str {
        match self {
            Kind::Cache => "caches",
            Kind::Worktree => "worktrees",
            Kind::NodeModules | Kind::CargoTarget | Kind::CargoArtifact => "build-dirs",
            Kind::CargoHome => "cargo-home",
            Kind::DockerImage | Kind::DockerBuildCache | Kind::DockerVolume => "docker",
            Kind::SteamPrefix | Kind::SteamShaderCache | Kind::SteamRemnant => "steam",
            Kind::BtrfsBalance | Kind::BtrfsTrim => "btrfs",
            Kind::ExplorerSelection => "explorer-selection",
            #[cfg(feature = "test-support")]
            Kind::FixtureStale => "fixture-destructive",
        }
    }

    /// The tier table of the plan's Glossary.
    pub fn risk(self) -> Risk {
        match self {
            Kind::Cache => Risk::Safe,
            Kind::Worktree
            | Kind::CargoHome
            | Kind::DockerImage
            | Kind::DockerBuildCache
            | Kind::SteamRemnant
            | Kind::BtrfsBalance
            | Kind::BtrfsTrim => Risk::Guarded,
            Kind::NodeModules
            | Kind::CargoTarget
            | Kind::CargoArtifact
            | Kind::DockerVolume
            | Kind::SteamPrefix
            | Kind::SteamShaderCache
            | Kind::ExplorerSelection => Risk::Destructive,
            #[cfg(feature = "test-support")]
            Kind::FixtureStale => Risk::Destructive,
        }
    }
}

/// Decides whether a kind is in the default `--apply` set. JSON field `tier`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Risk {
    Safe,
    Guarded,
    Destructive,
}

/// The ids `--kinds` accepts. Several selectors can sit behind one [`Kind`] (`caches` and `cache-apt` behind
/// `Cache`, `docker` and `docker-images` behind `DockerImage`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SelectorId {
    Caches,
    CacheApt,
    Worktrees,
    BuildDirs,
    /// Aged unpacked crates and git checkouts below `CARGO_HOME` (`~/.cargo`).
    CargoHome,
    /// The uv package cache, emptied by `uv cache prune` unless uv holds its lock or a uv tool is running.
    Uv,
    /// Cache directories the owner declared in `kinds.d/*.toml`; always guarded, never applied by `watch`.
    Plugin,
    /// Bazel's shared disk and repository caches, left alone while a Bazel server runs.
    Bazel,
    Docker,
    DockerImages,
    DockerVolumes,
    Steam,
    Btrfs,
    BtrfsTrim,
    /// The explorer's marked set (Story 6.6.2). Not in [`SelectorId::ALL`], so it is absent from `kinds`, and
    /// `KindSelector::parse` refuses to name it.
    ExplorerSelection,
    /// Test-only (Story 2.3.4): drives the destructive flow of the Gate B end-to-end tests.
    #[cfg(feature = "test-support")]
    FixtureDestructive,
}

impl SelectorId {
    pub const ALL: [SelectorId; 14] = [
        SelectorId::Caches,
        SelectorId::CacheApt,
        SelectorId::Worktrees,
        SelectorId::BuildDirs,
        SelectorId::CargoHome,
        SelectorId::Uv,
        SelectorId::Bazel,
        SelectorId::Plugin,
        SelectorId::Docker,
        SelectorId::DockerImages,
        SelectorId::DockerVolumes,
        SelectorId::Steam,
        SelectorId::Btrfs,
        SelectorId::BtrfsTrim,
    ];

    /// The selectors that exist only in a `test-support` build; the registry lists them when
    /// `DC_TEST_ROOT` is set.
    #[cfg(feature = "test-support")]
    pub const TEST_ONLY: [SelectorId; 1] = [SelectorId::FixtureDestructive];
    #[cfg(not(feature = "test-support"))]
    pub const TEST_ONLY: [SelectorId; 0] = [];

    /// The id as typed after `--kinds`.
    pub fn id(self) -> &'static str {
        match self {
            SelectorId::Caches => "caches",
            SelectorId::CacheApt => "cache-apt",
            SelectorId::Worktrees => "worktrees",
            SelectorId::BuildDirs => "build-dirs",
            SelectorId::CargoHome => "cargo-home",
            SelectorId::Uv => "uv",
            SelectorId::Bazel => "bazel",
            SelectorId::Plugin => "plugin",
            SelectorId::Docker => "docker",
            SelectorId::DockerImages => "docker-images",
            SelectorId::DockerVolumes => "docker-volumes",
            SelectorId::Steam => "steam",
            SelectorId::Btrfs => "btrfs",
            SelectorId::BtrfsTrim => "btrfs-trim",
            SelectorId::ExplorerSelection => "explorer-selection",
            #[cfg(feature = "test-support")]
            SelectorId::FixtureDestructive => "fixture-destructive",
        }
    }

    /// What the `kinds` table says the selector touches.
    pub fn touches(self) -> &'static str {
        match self {
        SelectorId::Caches => "npm, go, gradle, pip, cargo, playwright",
        SelectorId::CacheApt => "/var/cache/apt",
        SelectorId::Worktrees => ".claude/worktrees/agent-*",
        SelectorId::BuildDirs => "node_modules, cargo target (and its incremental/stale parts)",
        SelectorId::CargoHome => "old unpacked crates and git checkouts in CARGO_HOME (~/.cargo)",
        SelectorId::Uv => "~/.cache/uv, pruned with 'uv cache prune' (skipped while uv holds its lock or a uv tool runs)",
        SelectorId::Bazel => "shared Bazel disk and repository caches (skipped while a Bazel server runs)",
        SelectorId::Plugin => "cache directories declared in ~/.config/dunnage/kinds.d/*.toml (guarded)",
        SelectorId::Docker => "dangling images, build cache",
        SelectorId::DockerImages => "unused tagged images pulled from a registry (locally built ones are skipped, LocalOnlyImage)",
        SelectorId::DockerVolumes => "unreferenced volumes (--docker-volumes anonymous|named)",
        SelectorId::Steam => "orphan prefixes, shader caches, uninstalled-game remnants",
        SelectorId::Btrfs => "balance (usage ladder)",
        SelectorId::BtrfsTrim => "fstrim",
        SelectorId::ExplorerSelection => "the paths marked in 'dunnage explore' (explore only)",
        #[cfg(feature = "test-support")]
        SelectorId::FixtureDestructive => "directories named stale-* below --root (test only)",
        }
    }

    /// The kinds an item selected by this id can have.
    pub fn kinds(self) -> &'static [Kind] {
        match self {
            SelectorId::Caches
            | SelectorId::CacheApt
            | SelectorId::Uv
            | SelectorId::Bazel
            | SelectorId::Plugin => &[Kind::Cache],
            SelectorId::Worktrees => &[Kind::Worktree],
            SelectorId::BuildDirs => &[Kind::NodeModules, Kind::CargoTarget, Kind::CargoArtifact],
            SelectorId::CargoHome => &[Kind::CargoHome],
            SelectorId::Docker => &[Kind::DockerImage, Kind::DockerBuildCache],
            SelectorId::DockerImages => &[Kind::DockerImage],
            SelectorId::DockerVolumes => &[Kind::DockerVolume],
            SelectorId::Steam => &[
                Kind::SteamPrefix,
                Kind::SteamShaderCache,
                Kind::SteamRemnant,
            ],
            SelectorId::Btrfs => &[Kind::BtrfsBalance],
            SelectorId::BtrfsTrim => &[Kind::BtrfsTrim],
            SelectorId::ExplorerSelection => &[Kind::ExplorerSelection],
            #[cfg(feature = "test-support")]
            SelectorId::FixtureDestructive => &[Kind::FixtureStale],
        }
    }

    /// The highest tier among the kinds behind this id (what `kinds` shows). `bazel` and `plugin` are guarded
    /// although they are the `cache` kind: Bazel can be written to while it is cleaned, and a plugin names
    /// directories this repository has never seen. No plugin can be anything else.
    pub fn tier(self) -> Risk {
        if matches!(self, SelectorId::Bazel | SelectorId::Plugin) {
            return Risk::Guarded;
        }
        self.kinds()
            .iter()
            .map(|k| k.risk())
            .max()
            .unwrap_or(Risk::Safe)
    }

    /// Destructive selectors decide the plan-id gate: `build-dirs`, `docker-volumes`, `steam` and the explorer's
    /// `explorer-selection`.
    pub fn is_destructive(self) -> bool {
        self.tier() == Risk::Destructive
    }
}

/// Derives the `--kinds` id from the facts, so a candidate cannot carry a selector that disagrees with them.
pub fn selector_of(facts: &KindFacts) -> SelectorId {
    match facts {
        KindFacts::Cache(c) => {
            if c.apt {
                SelectorId::CacheApt
            } else {
                crate::cache_targets::group_of_label(&c.label).selector()
            }
        }
        KindFacts::Worktree(_) => SelectorId::Worktrees,
        KindFacts::BuildDir(_) | KindFacts::CargoPart(_) => SelectorId::BuildDirs,
        KindFacts::CargoHome(_) => SelectorId::CargoHome,
        KindFacts::Docker(DockerFacts::DanglingImage { .. } | DockerFacts::BuildCache) => {
            SelectorId::Docker
        }
        KindFacts::Docker(DockerFacts::UnusedImage { .. }) => SelectorId::DockerImages,
        KindFacts::Docker(DockerFacts::Volume { .. }) => SelectorId::DockerVolumes,
        KindFacts::Steam(_) => SelectorId::Steam,
        KindFacts::Btrfs(crate::candidate::BtrfsFacts::Balance { .. }) => SelectorId::Btrfs,
        KindFacts::Btrfs(crate::candidate::BtrfsFacts::Trim) => SelectorId::BtrfsTrim,
        KindFacts::Explorer(_) => SelectorId::ExplorerSelection,
        #[cfg(feature = "test-support")]
        KindFacts::Fixture(_) => SelectorId::FixtureDestructive,
    }
}
