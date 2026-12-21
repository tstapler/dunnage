//! `RootSet` (Story 1.1.5): what may be touched, defined once per kind. Every out-of-root guard and test uses
//! this as its oracle. Pure: the filesystem is reached only through the injected `canon` function.
//!
//! Scan roots (build dirs and worktrees) come from `--root` flags, else `config.toml`, else the defaults
//! `$HOME/code`, `$HOME/dotfiles` and `$HOME/Programming` (existing ones only). Caches are exact table paths.
//! Steam is bounded by its mounted libraries. Docker and btrfs have no filesystem root.

use std::io;
use std::path::{Path, PathBuf};

use crate::audit_types::RunRoots;
use crate::delete_types::{AllowedTarget, NamePattern};
use crate::dirs::Dirs;
use crate::explorer_floor::{explorer_floor_with, secret_dirs, touches_secret, FloorReason};
use crate::ids::Identity;
use crate::kind::Kind;
use crate::outcome::SkipReason;
use crate::reasons::FatalError;

/// Directories scanned when neither `--root` nor `config.toml` names any, relative to `$HOME`.
pub const DEFAULT_SCAN_ROOTS: [&str; 3] = ["code", "dotfiles", "Programming"];

/// The path caches, relative to `$HOME`. Each is an `Exact` target.
pub const CACHE_PATHS: [&str; 10] = [
    ".npm/_cacache",
    ".gradle/caches",
    ".cache/ms-playwright",
    ".cargo/registry/cache",
    ".cargo/registry/src",
    ".cache/uv",
    "Library/Caches/uv",
    ".cache/bazel-disk-cache",
    ".cache/stapler-squad-bazel/disk",
    ".cache/stapler-squad-bazel/repo",
];

/// `realpath` plus `stat`: the canonical path and the `(dev, ino)` of the directory it names.
pub type Canon<'a> = &'a dyn Fn(&Path) -> io::Result<(PathBuf, Identity)>;

/// Why roots could not be resolved. `HomeOrAncestor` is a usage error (exit 64); an unreadable root is the
/// run-level `FatalError::RootsUnreadable` (exit 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootError {
    HomeOrAncestor {
        path: PathBuf,
    },
    Unreadable {
        path: PathBuf,
        errno: i32,
    },
    /// The root lies on a kernel pseudo filesystem (`proc`, `sysfs`, `cgroup`, ...): deleting there changes
    /// the running system, not files.
    PseudoFs {
        path: PathBuf,
        fs: &'static str,
        roots_in_use: Vec<PathBuf>,
    },
}

/// `statfs` `f_type` values of filesystems no root may sit on, with the name shown to the owner.
const PSEUDO_FS: [(u64, &str); 9] = [
    (0x9fa0, "proc"),
    (0x6265_6572, "sysfs"),
    (0x0027_e0eb, "cgroup"),
    (0x6367_7270, "cgroup2"),
    (0x7363_6673, "securityfs"),
    (0x6462_6720, "debugfs"),
    (0x7472_6163, "tracefs"),
    (0x1cd1, "devpts"),
    (0x6e73_6673, "nsfs"),
];

const TMPFS_MAGIC: u64 = 0x0102_1994;

/// The pseudo filesystem type name for an `f_type`, if it is one. `devtmpfs` reports the `tmpfs` magic, so
/// `resolve_on` also refuses a tmpfs root at or below `/dev`.
pub fn pseudo_fs_name(f_type: u64) -> Option<&'static str> {
    PSEUDO_FS
        .iter()
        .find(|(m, _)| *m == f_type)
        .map(|(_, n)| *n)
}

impl RootError {
    pub fn exit_code(&self) -> i32 {
        match self {
            RootError::HomeOrAncestor { .. } | RootError::PseudoFs { .. } => 64,
            RootError::Unreadable { path, errno } => FatalError::RootsUnreadable {
                path: path.clone(),
                errno: *errno,
            }
            .exit_code(),
        }
    }

    pub fn text(&self) -> String {
        match self {
            RootError::HomeOrAncestor { path } => format!(
                "error: root is HOME or an ancestor of HOME: {}. Nothing scanned. Pass a directory below your home, for example --root ~/code.",
                path.display()
            ),
            RootError::PseudoFs {
                path,
                fs,
                roots_in_use,
            } => {
                let used: Vec<String> = roots_in_use
                    .iter()
                    .map(|r| r.display().to_string())
                    .collect();
                format!(
                    "error: root {} is on a {fs} filesystem, which is not made of files. Nothing scanned. Use a directory on a disk filesystem (roots in use: {}).",
                    path.display(),
                    if used.is_empty() { "none".to_string() } else { used.join(", ") }
                )
            }
            RootError::Unreadable { path, errno } => FatalError::RootsUnreadable {
                path: path.clone(),
                errno: *errno,
            }
            .text(),
        }
    }
}

impl std::fmt::Display for RootError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text())
    }
}

impl std::error::Error for RootError {}

/// A Steam library root and whether its volume is mounted (an unmounted one bounds nothing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamLibraryRoot {
    pub path: PathBuf,
    pub mounted: bool,
}

/// The tools whose cache directory is asked of the tool itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheTool {
    /// `go env GOCACHE`, expected basename `go-build`.
    Go,
    /// `pip cache dir`, expected basename `pip`.
    Pip,
}

impl CacheTool {
    pub fn basename(self) -> &'static str {
        match self {
            CacheTool::Go => "go-build",
            CacheTool::Pip => "pip",
        }
    }
}

/// A resolved scan root and the `(dev, ino)` of the directory behind it when it was resolved. The explorer's
/// plan-id hashes these, and the apply re-resolves the roots and compares (review C8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootIdentity {
    pub path: PathBuf,
    pub ident: Identity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootSet {
    home: PathBuf,
    home_id: Identity,
    /// `$HOME` and every ancestor of it, by the `(dev, ino)` that `canon` reported when the roots were
    /// resolved (the first entry is `home_id`). Kept after resolution so a directory reached under another
    /// spelling (a bind mount of `/home`) is still recognised by identity (Task 6.6.3f, review 2 N3).
    home_chain: Vec<Identity>,
    scan_roots: Vec<PathBuf>,
    root_idents: Vec<RootIdentity>,
    cache_paths: Vec<PathBuf>,
    steam_libraries: Vec<SteamLibraryRoot>,
    /// `CARGO_HOME` when it names a directory strictly below `$HOME` (default `~/.cargo`); `None` otherwise,
    /// and then the `cargo-home` kind has no root.
    cargo_home: Option<PathBuf>,
    /// The secret directories of `explorer_floor` that exist, by the `(dev, ino)` `canon` reported (it follows
    /// links): the explorer refuses them, and anything below them, whatever path it is reached by (a symlinked
    /// `~/.ssh`, a bind mount, a btrfs top-level mount). Resolved once, like `home_chain`.
    secret_idents: Vec<Identity>,
    /// The directories strictly between `$HOME` and a secret directory (`~/.local/share` holds
    /// `~/.local/share/keyrings`), by identity: refused themselves, not what lies below them.
    holder_idents: Vec<Identity>,
    /// Secret directories the lexical floor cannot know: where a moved `XDG_*_HOME` puts them and the real
    /// location of a symlinked one.
    extra_secrets: Vec<PathBuf>,
}

struct Protected {
    secrets: Vec<Identity>,
    holders: Vec<Identity>,
    extra: Vec<PathBuf>,
}

/// The identities of the secret directories that exist below `home`, of the directories that hold them, and the
/// real location of a symlinked one. A directory that cannot be resolved does not exist as far as this goes.
fn resolve_secrets(home: &Path, config: &Path, canon: Canon<'_>) -> Protected {
    // The lexical floor already knows the default spellings; only a moved XDG config home adds to it.
    let default = secret_dirs(home, None, None);
    let all = secret_dirs(home, Some(config), None);
    let mut out = Protected {
        secrets: Vec::new(),
        holders: Vec::new(),
        extra: all
            .iter()
            .filter(|s| !default.contains(s))
            .cloned()
            .collect(),
    };
    for s in all {
        if let Ok((real, id)) = canon(&s) {
            if !out.secrets.contains(&id) {
                out.secrets.push(id);
            }
            if real != s && !out.extra.contains(&real) {
                out.extra.push(real);
            }
        }
        for a in s
            .ancestors()
            .skip(1)
            .take_while(|a| *a != home && a.starts_with(home))
        {
            if let Ok((_, id)) = canon(a) {
                if !out.holders.contains(&id) {
                    out.holders.push(id);
                }
            }
        }
    }
    out
}

/// Absolute, no `.` or `..`, no empty component, no trailing `/` (except `/` itself). The string-level rule of
/// Story 0.1.3 C3: `starts_with` is never applied to anything else.
pub(crate) fn lexically_clean(p: &Path) -> bool {
    let Some(s) = p.to_str() else { return false };
    let Some(rest) = s.strip_prefix('/') else {
        return false;
    };
    rest.is_empty()
        || rest
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..")
}

/// `path` is a strict descendant of `root` (the root itself is not). Lexical; the caller has checked
/// [`lexically_clean`]. The one definition of "strictly below a root" for [`RootSet::admits`] and the
/// explorer's mark rule M1.
pub fn strictly_below(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root)
        .is_ok_and(|rel| !rel.as_os_str().is_empty())
}

fn expand(raw: &Path, home: &Path, cwd: &Path) -> PathBuf {
    if let Ok(rest) = raw.strip_prefix("~") {
        return home.join(rest);
    }
    if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        cwd.join(raw)
    }
}

/// `rel` is non-empty and below the root. Steam patterns name exactly one component below their root.
fn pattern_matches(p: NamePattern, rel: &Path) -> bool {
    let Some(name) = rel.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let one_below = rel.iter().count() == 1;
    match p {
        NamePattern::NodeModules => name == "node_modules",
        NamePattern::CargoTarget => name == "target",
        NamePattern::AgentWorktree => name.strip_prefix("agent-").is_some_and(|s| !s.is_empty()),
        NamePattern::SteamAppId => one_below && name.bytes().all(|b| b.is_ascii_digit()),
        NamePattern::SteamInstallDir => one_below && !name.starts_with('.'),
        NamePattern::CargoHomeEntry => rel.iter().count() == 2 && !name.starts_with('.'),
        NamePattern::CargoTargetPart => {
            let comps: Vec<&std::ffi::OsStr> = rel.iter().collect();
            let n = comps.len();
            let target_at = |back: usize| n > back && comps[n - 1 - back] == "target";
            matches!(
                name,
                "incremental" | ".fingerprint" | "deps" | "build" | "examples"
            ) && (target_at(2) || target_at(3))
        }
    }
}

impl RootSet {
    /// Canonicalises `Dirs.home` and every root exactly once. A relative root is resolved against `cwd`, a
    /// leading `~` against `Dirs.home` only. "Is HOME" and "is an ancestor of HOME" are decided by `Identity`
    /// of the canonical directories (never by `Path` equality alone): `/var/home/u` and `/home/u` are one
    /// directory.
    ///
    /// `flag_roots` (repeatable `--root`) replace `config_roots`, which replace the defaults. An explicit root
    /// that cannot be canonicalised is `Unreadable`; a default that cannot is skipped.
    pub fn resolve(
        dirs: &Dirs,
        flag_roots: &[PathBuf],
        config_roots: Option<&[PathBuf]>,
        cwd: &Path,
        canon: Canon<'_>,
    ) -> Result<RootSet, RootError> {
        RootSet::resolve_on(dirs, flag_roots, config_roots, cwd, canon, &|_| None)
    }

    /// [`RootSet::resolve`] that also refuses an explicit root on a pseudo filesystem: `fs_type` answers the
    /// `statfs` `f_type` of a canonical path (`Fs::fs_type`). A default root is skipped like any other
    /// unusable default.
    pub fn resolve_on(
        dirs: &Dirs,
        flag_roots: &[PathBuf],
        config_roots: Option<&[PathBuf]>,
        cwd: &Path,
        canon: Canon<'_>,
        fs_type: &dyn Fn(&Path) -> Option<u64>,
    ) -> Result<RootSet, RootError> {
        let (home, home_id) = canon(&dirs.home).map_err(|e| RootError::Unreadable {
            path: dirs.home.clone(),
            errno: e.raw_os_error().unwrap_or(5),
        })?;
        let mut forbidden = vec![home_id];
        let mut forbidden_paths = vec![home.clone()];
        let mut up = home.parent();
        while let Some(a) = up {
            if let Ok((_, id)) = canon(a) {
                forbidden.push(id);
            }
            forbidden_paths.push(a.to_path_buf());
            up = a.parent();
        }
        let is_forbidden = |p: &Path, id: Identity| {
            forbidden.contains(&id) || forbidden_paths.iter().any(|f| f == p)
        };

        let explicit: Option<Vec<PathBuf>> = if flag_roots.is_empty() {
            config_roots.map(<[PathBuf]>::to_vec)
        } else {
            Some(flag_roots.to_vec())
        };
        let mut scan_roots: Vec<PathBuf> = Vec::new();
        let mut root_idents: Vec<RootIdentity> = Vec::new();
        let mut push = |p: PathBuf, id: Identity| {
            if !scan_roots.contains(&p) {
                root_idents.push(RootIdentity {
                    path: p.clone(),
                    ident: id,
                });
                scan_roots.push(p);
            }
        };
        if let Some(roots) = explicit {
            let mut accepted: Vec<PathBuf> = Vec::new();
            for raw in roots {
                let wanted = expand(&raw, &home, cwd);
                let (path, id) = canon(&wanted).map_err(|e| RootError::Unreadable {
                    path: wanted.clone(),
                    errno: e.raw_os_error().unwrap_or(5),
                })?;
                if is_forbidden(&path, id) {
                    return Err(RootError::HomeOrAncestor { path: wanted });
                }
                // `devtmpfs` reports the tmpfs magic, so a tmpfs root at or below `/dev` counts as one.
                let magic = fs_type(&path);
                let pseudo = magic.and_then(pseudo_fs_name).or_else(|| {
                    (magic == Some(TMPFS_MAGIC) && path.starts_with("/dev")).then_some("devtmpfs")
                });
                if let Some(fs) = pseudo {
                    return Err(RootError::PseudoFs {
                        path,
                        fs,
                        roots_in_use: accepted,
                    });
                }
                accepted.push(path.clone());
                push(path, id);
            }
        } else {
            for name in DEFAULT_SCAN_ROOTS {
                if let Ok((path, id)) = canon(&home.join(name)) {
                    if !is_forbidden(&path, id) {
                        push(path, id);
                    }
                }
            }
        }
        let cache_paths = CACHE_PATHS.iter().map(|p| home.join(p)).collect();
        let cargo_home = Some(home.join(".cargo"));
        let protected = resolve_secrets(&home, &dirs.config, canon);
        Ok(RootSet {
            home,
            home_id,
            home_chain: forbidden,
            scan_roots,
            root_idents,
            cache_paths,
            steam_libraries: Vec::new(),
            cargo_home,
            secret_idents: protected.secrets,
            holder_idents: protected.holders,
            extra_secrets: protected.extra,
        })
    }

    /// Adds where `XDG_DATA_HOME` puts the keyring and gnupg directories when it is a clean path strictly
    /// below `$HOME` (lexical only; the default `~/.local/share` is always covered). Anything else is ignored.
    #[must_use]
    pub fn with_xdg_data_home(mut self, data_home: Option<&Path>) -> RootSet {
        for s in secret_dirs(&self.home, None, data_home) {
            if !self.extra_secrets.contains(&s) {
                self.extra_secrets.push(s);
            }
        }
        self
    }

    /// `explorer_floor` for this machine: the lexical floor plus the secret directories this root set knows
    /// about (a moved `XDG_*_HOME`, the real location of a symlinked secret directory).
    pub fn explorer_floor(&self, path: &Path) -> Option<FloorReason> {
        explorer_floor_with(path, &self.home, &self.extra_secrets)
    }

    /// `path` is, is below or holds a secret directory that only this root set knows (not the lexical floor).
    pub fn is_extra_secret(&self, path: &Path) -> bool {
        self.extra_secrets.iter().any(|s| touches_secret(path, s))
    }

    /// `true` when `item` is a secret directory or what holds one, or one of `ancestors` (the identities of the
    /// directories on the way to it) is a secret directory: the same directory under another spelling.
    pub fn protected_by_identity(&self, ancestors: &[Identity], item: Identity) -> bool {
        self.secret_idents
            .iter()
            .any(|s| *s == item || ancestors.contains(s))
            || self.holder_idents.contains(&item)
    }

    /// Points the `cargo-home` kind at `CARGO_HOME`. Accepted only when it is lexically clean and strictly
    /// below `$HOME` (like a tool-reported cache dir); anything else leaves the kind with no root, so a
    /// `CARGO_HOME=/` or `CARGO_HOME=$HOME` can never widen what may be deleted. `None` restores `~/.cargo`.
    #[must_use]
    pub fn with_cargo_home(mut self, reported: Option<&Path>) -> RootSet {
        self.cargo_home = match reported {
            None => Some(self.home.join(".cargo")),
            Some(p) if lexically_clean(p) && strictly_below(&self.home, p) => Some(p.to_path_buf()),
            Some(_) => None,
        };
        self
    }

    /// The directory the `cargo-home` kind works below.
    pub fn cargo_home(&self) -> Option<&Path> {
        self.cargo_home.as_deref()
    }

    #[must_use]
    pub fn with_steam_libraries(mut self, libraries: Vec<SteamLibraryRoot>) -> RootSet {
        self.steam_libraries = libraries;
        self
    }

    /// Adds the cache directory a tool reported (`go env GOCACHE`, `pip cache dir`). It must be a strict
    /// descendant of `$HOME`, lexically clean, not an ancestor of a table target, and end in the tool's
    /// expected basename; otherwise `Skip(OutsideRoot)`.
    pub fn add_command_cache(
        &mut self,
        tool: CacheTool,
        reported: &Path,
    ) -> Result<(), SkipReason> {
        let ok = lexically_clean(reported)
            && reported != self.home
            && reported.starts_with(&self.home)
            && reported.file_name().is_some_and(|n| n == tool.basename())
            && !self.cache_paths.iter().any(|t| t.starts_with(reported));
        if !ok {
            return Err(SkipReason::OutsideRoot);
        }
        if !self.cache_paths.iter().any(|p| p == reported) {
            self.cache_paths.push(reported.to_path_buf());
        }
        Ok(())
    }

    /// Admits one directory a plugin declared as an `Exact` cache target for this run only. Defence in depth
    /// behind the plugin loader: lexically clean, at least two levels below `$HOME` (never `$HOME` or a
    /// folder directly in it), off the explorer's hard floor, and not an ancestor of an existing target.
    pub fn add_plugin_root(&mut self, root: &Path) -> Result<(), SkipReason> {
        let depth = root
            .strip_prefix(&self.home)
            .map_or(0, |r| r.components().count());
        let ok = lexically_clean(root)
            && depth >= 2
            && explorer_floor_with(root, &self.home, &self.extra_secrets).is_none()
            && !self
                .cache_paths
                .iter()
                .any(|t| t.starts_with(root) && t != root);
        if !ok {
            return Err(SkipReason::OutsideRoot);
        }
        if !self.cache_paths.iter().any(|p| p == root) {
            self.cache_paths.push(root.to_path_buf());
        }
        Ok(())
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The identity of `$HOME`'s directory as resolved.
    pub fn home_id(&self) -> Identity {
        self.home_id
    }

    /// `$HOME` and its ancestors by identity, `$HOME` first.
    pub fn home_chain(&self) -> &[Identity] {
        &self.home_chain
    }

    /// `ident` is `$HOME` or an ancestor of it, whatever path it was reached by.
    pub fn in_home_chain(&self, ident: Identity) -> bool {
        self.home_chain.contains(&ident)
    }

    /// The canonical scan roots, in resolution order.
    pub fn scan_roots(&self) -> &[PathBuf] {
        &self.scan_roots
    }

    /// The scan roots with the identity of the directory behind each, as resolved.
    pub fn root_identities(&self) -> &[RootIdentity] {
        &self.root_idents
    }

    /// The scan root that holds `path`: the longest prefix, so nested roots do not depend on list order.
    pub fn root_of(&self, path: &Path) -> Option<&Path> {
        self.scan_roots
            .iter()
            .filter(|r| path.starts_with(r))
            .max_by_key(|r| r.components().count())
            .map(PathBuf::as_path)
    }

    pub fn is_scan_root(&self, p: &Path) -> bool {
        self.scan_roots.iter().any(|r| r == p)
    }

    /// Where a delete of `kind` may land. Docker and btrfs kinds have no filesystem root: empty.
    pub fn allowed(&self, kind: Kind) -> Vec<AllowedTarget> {
        let within = |roots: &[PathBuf], name| {
            roots
                .iter()
                .map(|r| AllowedTarget::Within {
                    root: r.clone(),
                    name,
                })
                .collect()
        };
        let steam = |sub: &str, name| -> Vec<AllowedTarget> {
            self.steam_libraries
                .iter()
                .filter(|l| l.mounted)
                .map(|l| AllowedTarget::Within {
                    root: l.path.join("steamapps").join(sub),
                    name,
                })
                .collect()
        };
        match kind {
            Kind::Cache => self
                .cache_paths
                .iter()
                .cloned()
                .map(AllowedTarget::Exact)
                .collect(),
            Kind::NodeModules => within(&self.scan_roots, NamePattern::NodeModules),
            Kind::CargoTarget => within(&self.scan_roots, NamePattern::CargoTarget),
            Kind::CargoArtifact => within(&self.scan_roots, NamePattern::CargoTargetPart),
            Kind::CargoHome => self
                .cargo_home
                .iter()
                .flat_map(|ch| [ch.join("registry").join("src"), ch.join("git").join("checkouts")])
                .map(|root| AllowedTarget::Within {
                    root,
                    name: NamePattern::CargoHomeEntry,
                })
                .collect(),
            Kind::Worktree => within(&self.scan_roots, NamePattern::AgentWorktree),
            Kind::SteamPrefix => steam("compatdata", NamePattern::SteamAppId),
            Kind::SteamShaderCache => steam("shadercache", NamePattern::SteamAppId),
            Kind::SteamRemnant => steam("common", NamePattern::SteamInstallDir),
            Kind::DockerImage
            | Kind::DockerBuildCache
            | Kind::DockerVolume
            | Kind::BtrfsBalance
            | Kind::BtrfsTrim
            // The explorer's marks are checked by `admits` (any path off the `explorer_floor`); the
            // frozen `NamePattern` has no "any name" pattern, so the apply path of Story 6.6.3 adds its own.
            | Kind::ExplorerSelection => Vec::new(),
            // The test-only target names its own `Exact` paths per item.
            #[cfg(feature = "test-support")]
            Kind::FixtureStale => Vec::new(),
        }
    }

    /// The out-of-root oracle: lexical, no filesystem access. `true` only for a lexically clean absolute
    /// path that is an exact target of `kind` or a strict descendant of one of its roots whose name matches
    /// the kind's pattern. A root itself is not admitted.
    pub fn admits(&self, kind: Kind, path: &Path) -> bool {
        if !lexically_clean(path) {
            return false;
        }
        if kind == Kind::ExplorerSelection {
            return self.explorer_floor(path).is_none();
        }
        self.allowed(kind).iter().any(|t| match t {
            AllowedTarget::Exact(p) => p == path,
            AllowedTarget::BelowScanRoot(scope) => scope.path() == path,
            AllowedTarget::Within { root, name } => {
                strictly_below(root, path)
                    && path
                        .strip_prefix(root)
                        .is_ok_and(|rel| pattern_matches(*name, rel))
            }
        })
    }

    /// The roots as the audit `run_start` records them.
    pub fn run_roots(&self) -> RunRoots {
        RunRoots {
            scan_roots: self.scan_roots.clone(),
            cache_paths: self.cache_paths.clone(),
            worktree_roots: self.scan_roots.clone(),
            steam_libraries: self
                .steam_libraries
                .iter()
                .filter(|l| l.mounted)
                .map(|l| l.path.clone())
                .collect(),
        }
    }
}
