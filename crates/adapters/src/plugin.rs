//! User-defined cache kinds: one TOML file per kind in `$XDG_CONFIG_HOME/dunnage/kinds.d/`.
//!
//! A plugin can only name directories; it cannot widen what the delete engine permits. Every root it declares
//! is admitted to the run's `RootSet` as an `Exact` cache target and removed by the same `delete_tree` path,
//! confinement, lock and audit as a built-in cache. The tier is fixed at `guarded`: a file that asks for
//! another is refused, so `dunnage watch` never applies a plugin and `--kinds plugin` must be typed.
//! A file that is not the owner's, or that others can write, is refused and reported as data.

use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use dunnage_core::explorer_floor::explorer_floor_with;
use serde::Deserialize;

const MAX_FILE_BYTES: u64 = 64 * 1024;
const MAX_ID_LEN: usize = 32;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    id: String,
    roots: Vec<String>,
    #[serde(default)]
    busy_processes: Vec<String>,
    lock_file: Option<String>,
    tier: Option<String>,
}

/// One accepted plugin file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginKind {
    pub id: String,
    pub roots: Vec<PathBuf>,
    pub busy_processes: Vec<String>,
    pub lock_file: Option<PathBuf>,
    pub source: PathBuf,
}

impl PluginKind {
    /// The label of every row of this plugin.
    pub fn label(&self) -> String {
        format!(
            "{}{}",
            dunnage_core::cache_targets::PLUGIN_LABEL_PREFIX,
            self.id
        )
    }
}

/// What a directory of plugin files gave: the accepted kinds and one message per refused file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginLoad {
    pub kinds: Vec<PluginKind>,
    pub errors: Vec<String>,
}

/// What the loader judges a file against; all of it comes from the machine, never from a plugin.
pub struct LoadCtx<'a> {
    /// The canonical `$HOME`.
    pub home: &'a Path,
    pub euid: u32,
    /// Selector ids of the built-in kinds (a plugin id may not equal one).
    pub reserved_ids: &'a [&'a str],
    /// The tool's own state, cache and config directories: never a root, never above one.
    pub own_dirs: &'a [PathBuf],
    /// The exact roots of the built-in caches: a plugin root may not hold one.
    pub builtin_roots: &'a [PathBuf],
}

/// The directory plugin files live in, given the XDG config base.
pub fn kinds_dir(config_base: &Path) -> PathBuf {
    config_base.join("dunnage").join("kinds.d")
}

fn refuse(source: &Path, why: &str) -> String {
    format!(
        "plugin file {}: {why}; ignored, nothing in it was used",
        source.display()
    )
}

/// Loads every `*.toml` of `dir`, in name order. A missing directory is an empty load; a bad directory or file
/// is an entry of `errors`, never a failure of the run.
pub fn load_dir(dir: &Path, ctx: &LoadCtx<'_>) -> PluginLoad {
    let mut out = PluginLoad::default();
    let md = match std::fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return out,
        Err(e) => {
            out.errors
                .push(refuse(dir, &format!("cannot read the directory ({e})")));
            return out;
        }
    };
    if !md.is_dir() || md.uid() != ctx.euid || md.mode() & 0o022 != 0 {
        out.errors.push(refuse(
            dir,
            "the plugin directory must be a real directory you own that others cannot write",
        ));
        return out;
    }
    let mut files: Vec<PathBuf> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "toml"))
            .collect(),
        Err(e) => {
            out.errors
                .push(refuse(dir, &format!("cannot list the directory ({e})")));
            return out;
        }
    };
    files.sort();
    for file in files {
        match load_file(&file, ctx, &out.kinds) {
            Ok(k) => out.kinds.push(k),
            Err(why) => out.errors.push(refuse(&file, &why)),
        }
    }
    out
}

fn read_checked(file: &Path, euid: u32) -> Result<String, String> {
    let md = std::fs::symlink_metadata(file).map_err(|e| format!("cannot stat it ({e})"))?;
    if !md.file_type().is_file() {
        return Err("not a regular file (a link or directory is not followed)".into());
    }
    if md.uid() != euid {
        return Err("not owned by you".into());
    }
    if md.mode() & 0o022 != 0 {
        return Err("writable by group or others (run chmod go-w on it)".into());
    }
    if md.len() > MAX_FILE_BYTES {
        return Err("larger than 64 KiB".into());
    }
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(file)
        .map_err(|e| format!("cannot open it ({e})"))?;
    // The opened file is the one judged: a swap between stat and open is caught here.
    let opened = f.metadata().map_err(|e| format!("cannot stat it ({e})"))?;
    if opened.ino() != md.ino() || opened.dev() != md.dev() {
        return Err("changed while it was read".into());
    }
    let mut text = String::new();
    f.read_to_string(&mut text)
        .map_err(|e| format!("cannot read it as text ({e})"))?;
    Ok(text)
}

fn load_file(file: &Path, ctx: &LoadCtx<'_>, loaded: &[PluginKind]) -> Result<PluginKind, String> {
    let text = read_checked(file, ctx.euid)?;
    let raw: Raw = toml::from_str(&text)
        .map_err(|e| format!("not a valid kind definition ({})", one_line(&e.to_string())))?;
    if let Some(t) = &raw.tier {
        if t != "guarded" {
            return Err(format!(
                "tier \"{t}\" is not allowed for a plugin: it is always guarded, so omit the key or write \"guarded\""
            ));
        }
    }
    check_id(&raw.id, ctx, loaded)?;
    if raw.roots.is_empty() {
        return Err("roots is empty".into());
    }
    let roots = raw
        .roots
        .iter()
        .map(|r| check_root(r, ctx))
        .collect::<Result<Vec<_>, _>>()?;
    let lock_file = raw
        .lock_file
        .as_deref()
        .map(|l| check_lock(l, ctx))
        .transpose()?;
    for p in &raw.busy_processes {
        if p.is_empty() || p.len() > 64 || p.contains('/') || p.contains('\0') {
            return Err(format!(
                "busy_processes entry \"{p}\" must be a process name (1 to 64 characters, no '/')"
            ));
        }
    }
    Ok(PluginKind {
        id: raw.id,
        roots,
        busy_processes: raw.busy_processes,
        lock_file,
        source: file.to_path_buf(),
    })
}

fn one_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn check_id(id: &str, ctx: &LoadCtx<'_>, loaded: &[PluginKind]) -> Result<(), String> {
    let ok_chars = id
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if id.is_empty() || id.len() > MAX_ID_LEN || !ok_chars || id.starts_with(['-', '_']) {
        return Err(format!(
            "id \"{id}\" must be 1 to {MAX_ID_LEN} characters of a-z, 0-9, '-' and '_', not starting with '-' or '_'"
        ));
    }
    if id == "plugin" || ctx.reserved_ids.contains(&id) {
        return Err(format!("id \"{id}\" is a built-in kind"));
    }
    if loaded.iter().any(|k| k.id == id) {
        return Err(format!(
            "id \"{id}\" is already defined by another plugin file"
        ));
    }
    Ok(())
}

/// `~/x` or an absolute path, lexically clean, strictly below `home`.
fn absolute_below_home(raw: &str, home: &Path) -> Result<PathBuf, String> {
    let path = match raw.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(raw),
    };
    let clean = raw.starts_with(['/', '~'])
        && !raw.contains('\0')
        && path
            .to_str()
            .and_then(|s| s.strip_prefix('/'))
            .is_some_and(|rest| {
                rest.split('/')
                    .all(|c| !c.is_empty() && c != "." && c != "..")
            });
    if !clean {
        return Err(format!("\"{raw}\" must be an absolute path or start with ~/ and contain no '..', '.' or empty part"));
    }
    if path
        .strip_prefix(home)
        .map_or(true, |r| r.as_os_str().is_empty())
    {
        return Err(format!(
            "\"{raw}\" is not strictly below your home directory"
        ));
    }
    Ok(path)
}

fn no_link_below_home(path: &Path, home: &Path) -> Result<(), String> {
    let rel = path.strip_prefix(home).unwrap_or(path);
    let mut cur = home.to_path_buf();
    for c in rel.components() {
        cur.push(c);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(format!("{} is a symbolic link", cur.display()))
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(format!("cannot stat {} ({e})", cur.display())),
        }
    }
    Ok(())
}

fn check_root(raw: &str, ctx: &LoadCtx<'_>) -> Result<PathBuf, String> {
    let path = absolute_below_home(raw, ctx.home)?;
    let depth = path
        .strip_prefix(ctx.home)
        .map_or(0, |r| r.components().count());
    if depth < 2 {
        return Err(format!("root \"{raw}\" is directly in your home directory; name a directory at least two levels down"));
    }
    if let Some(why) = explorer_floor_with(&path, ctx.home, ctx.own_dirs) {
        return Err(format!("root \"{raw}\" is protected ({})", why.text()));
    }
    if ctx
        .own_dirs
        .iter()
        .any(|d| d.starts_with(&path) || path.starts_with(d))
    {
        return Err(format!(
            "root \"{raw}\" holds or is inside dunnage's own state, cache or config"
        ));
    }
    if ctx.builtin_roots.iter().any(|b| b.starts_with(&path)) {
        return Err(format!("root \"{raw}\" holds a built-in cache root"));
    }
    no_link_below_home(&path, ctx.home).map_err(|e| format!("root \"{raw}\": {e}"))?;
    Ok(path)
}

fn check_lock(raw: &str, ctx: &LoadCtx<'_>) -> Result<PathBuf, String> {
    let path = absolute_below_home(raw, ctx.home)?;
    no_link_below_home(&path, ctx.home).map_err(|e| format!("lock_file \"{raw}\": {e}"))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Fx {
        _t: tempfile::TempDir,
        home: PathBuf,
        dir: PathBuf,
        own: Vec<PathBuf>,
    }

    fn fx() -> Fx {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap();
        let dir = kinds_dir(&home.join(".config"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let own = vec![
            home.join(".config/dunnage"),
            home.join(".local/state/dunnage"),
        ];
        Fx {
            _t: t,
            home,
            dir,
            own,
        }
    }

    fn put(f: &Fx, name: &str, body: &str, mode: u32) -> PathBuf {
        let p = f.dir.join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        p
    }

    fn load(f: &Fx) -> PluginLoad {
        let euid = std::fs::metadata(&f.home).unwrap().uid();
        let builtin = vec![f.home.join(".npm/_cacache")];
        load_dir(
            &f.dir,
            &LoadCtx {
                home: &f.home,
                euid,
                reserved_ids: &["caches", "uv", "bazel"],
                own_dirs: &f.own,
                builtin_roots: &builtin,
            },
        )
    }

    const GOOD: &str = "id = \"my-tool\"\nroots = [\"~/.cache/my-tool/downloads\"]\nbusy_processes = [\"my-tool\"]\n";

    #[test]
    fn a_good_file_loads_with_its_source() {
        let f = fx();
        let p = put(&f, "my-tool.toml", GOOD, 0o600);
        let l = load(&f);
        assert!(l.errors.is_empty(), "{:?}", l.errors);
        assert_eq!(l.kinds.len(), 1);
        assert_eq!(l.kinds[0].roots, [f.home.join(".cache/my-tool/downloads")]);
        assert_eq!(l.kinds[0].source, p);
        assert_eq!(l.kinds[0].label(), "plugin:my-tool");
    }

    #[test]
    fn only_the_guarded_tier_is_accepted() {
        let f = fx();
        put(&f, "a.toml", &format!("{GOOD}tier = \"safe\"\n"), 0o600);
        put(
            &f,
            "b.toml",
            &format!(
                "{}tier = \"destructive\"\n",
                GOOD.replace("my-tool", "other")
            ),
            0o600,
        );
        put(
            &f,
            "c.toml",
            &format!("{}tier = \"guarded\"\n", GOOD.replace("my-tool", "third")),
            0o600,
        );
        let l = load(&f);
        assert_eq!(l.kinds.len(), 1, "{l:?}");
        assert_eq!(l.kinds[0].id, "third");
        assert_eq!(l.errors.len(), 2);
        assert!(l
            .errors
            .iter()
            .all(|e| e.contains("not allowed for a plugin")));
    }

    #[test]
    fn a_file_others_can_write_or_that_is_a_link_is_refused() {
        let f = fx();
        put(&f, "g.toml", GOOD, 0o660);
        put(&f, "o.toml", &GOOD.replace("my-tool", "o"), 0o602);
        let real = put(&f, "real.toml.txt", &GOOD.replace("my-tool", "l"), 0o600);
        std::os::unix::fs::symlink(&real, f.dir.join("l.toml")).unwrap();
        let l = load(&f);
        assert!(l.kinds.is_empty(), "{l:?}");
        assert_eq!(l.errors.len(), 3, "{:?}", l.errors);
        assert!(l.errors[0].contains("writable by group or others"));
    }

    #[test]
    fn a_file_owned_by_someone_else_is_refused() {
        let f = fx();
        put(&f, "my-tool.toml", GOOD, 0o600);
        let euid = std::fs::metadata(&f.home).unwrap().uid();
        let l = load_dir(
            &f.dir,
            &LoadCtx {
                home: &f.home,
                euid: euid + 1,
                reserved_ids: &[],
                own_dirs: &f.own,
                builtin_roots: &[],
            },
        );
        assert!(l.kinds.is_empty());
        assert!(!l.errors.is_empty());
    }

    #[test]
    fn the_file_check_alone_refuses_a_file_owned_by_someone_else() {
        let f = fx();
        let p = put(&f, "my-tool.toml", GOOD, 0o600);
        let euid = std::fs::metadata(&f.home).unwrap().uid();
        assert!(read_checked(&p, euid).is_ok());
        assert_eq!(
            read_checked(&p, euid + 1),
            Err("not owned by you".to_string())
        );
    }

    #[test]
    fn dangerous_roots_are_refused() {
        let f = fx();
        std::fs::create_dir_all(f.home.join("real")).unwrap();
        std::os::unix::fs::symlink(f.home.join("real"), f.home.join(".cache-link")).unwrap();
        let bad = [
            "/",
            "~",
            "~/",
            "/etc/foo/bar",
            "~/.cache/../.ssh/x",
            "~/.cache/./x/y",
            "~/.ssh",
            "~/.ssh/keys",
            "~/.gnupg/private",
            "~/.config/dunnage",
            "~/.config/dunnage/kinds.d",
            "~/.config",
            "~/.local/state/dunnage/audit",
            "~/.local/state",
            "~/.npm",
            "~/code",
            "~/.cache-link/sub",
            "relative/path/x",
        ];
        for (i, r) in bad.iter().enumerate() {
            put(
                &f,
                &format!("b{i}.toml"),
                &format!("id = \"b{i}\"\nroots = [\"{r}\"]\n"),
                0o600,
            );
        }
        let l = load(&f);
        assert!(l.kinds.is_empty(), "accepted: {:?}", l.kinds);
        assert_eq!(l.errors.len(), bad.len(), "{:#?}", l.errors);
    }

    #[test]
    fn built_in_ids_duplicates_and_malformed_files_are_reported_not_fatal() {
        let f = fx();
        put(&f, "1.toml", &GOOD.replace("my-tool", "uv"), 0o600);
        put(&f, "2.toml", &GOOD.replace("my-tool", "plugin"), 0o600);
        put(&f, "3.toml", GOOD, 0o600);
        put(&f, "4.toml", GOOD, 0o600);
        put(&f, "5.toml", "this is not toml [", 0o600);
        put(&f, "6.toml", "id = \"x\"\nroots = []\n", 0o600);
        put(
            &f,
            "7.toml",
            &format!("{GOOD}surprise = 1\n").replace("my-tool", "seven"),
            0o600,
        );
        let l = load(&f);
        assert_eq!(l.kinds.len(), 1, "{l:?}");
        assert_eq!(l.errors.len(), 6, "{:#?}", l.errors);
    }

    #[test]
    fn a_world_writable_plugin_directory_is_refused_whole() {
        let f = fx();
        put(&f, "my-tool.toml", GOOD, 0o600);
        std::fs::set_permissions(&f.dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let l = load(&f);
        assert!(l.kinds.is_empty());
        assert_eq!(l.errors.len(), 1);
    }

    #[test]
    fn a_missing_directory_is_an_empty_load() {
        let f = fx();
        std::fs::remove_dir_all(&f.dir).unwrap();
        assert_eq!(load(&f), PluginLoad::default());
    }
}
