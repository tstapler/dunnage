#![allow(clippy::unwrap_used, clippy::expect_used, non_snake_case)]
//! Plugin cache kinds (`~/.config/dunnage/kinds.d/*.toml`): they ride the built-in cache path (same guard,
//! delete engine and measured bytes), are always guarded, and can never widen what may be deleted.

mod common;
use common::discovery::*;

use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use dunnage_adapters::audit_verify::{verify_audit_with, AllowedTable, VerifyExtras, VerifyInputs};
use dunnage_adapters::targets::cache::CacheTarget;
use dunnage_adapters::RealDirOps;
use dunnage_core::audit_types::RunRoots;
use dunnage_core::executor::{Executor, Mode, RunMeta, RunOptions};
use dunnage_core::ports::{Env, RunState};
use dunnage_core::selector::{KindSelector, Selection};
use dunnage_core::target::{Guarded, Target};
use dunnage_core::testing::{
    FakeAuditSink, FakeClock, FakeCommandRunner, FakeFs, FakePlanStore, FakeProbe, FakeRunGuard,
    FakeSpaceMeter,
};
use dunnage_core::{
    ApplyToken, BuildInfo, Candidate, KindFacts, SelectorId, SkipReason, Status, Tri,
};
use rustix::fs::{flock, FlockOperation};

const KIB: usize = 1 << 10;

fn fill(dir: &Path, files: usize, bytes: usize) {
    fs::create_dir_all(dir).unwrap();
    for i in 0..files {
        fs::write(dir.join(format!("f{i}")), vec![7u8; bytes]).unwrap();
    }
}

struct Rig {
    fs: FakeFs,
    runner: FakeCommandRunner,
    clock: FakeClock,
    probe: FakeProbe,
    space: FakeSpaceMeter,
    audit: FakeAuditSink,
    guard: FakeRunGuard,
    plans: FakePlanStore,
    home: PathBuf,
}

impl Rig {
    fn new(f: &Fixture, runner: FakeCommandRunner, probe: FakeProbe) -> Rig {
        Rig {
            fs: FakeFs::new(),
            runner,
            clock: FakeClock::at(1_700_000_000),
            // The loader compares owners with the probe's euid; the fake's default (1000) is not every runner's uid.
            probe: probe.with_euid(owner_uid(&f.home)),
            space: FakeSpaceMeter::new(
                vec![FakeSpaceMeter::plain_snapshot("/", 500, 1000)],
                FakeSpaceMeter::stable(),
            ),
            audit: FakeAuditSink::new(),
            guard: FakeRunGuard::new(),
            plans: FakePlanStore::new(),
            home: f.home.clone(),
        }
    }

    fn env(&self) -> Env<'_> {
        Env {
            fs: &self.fs,
            runner: &self.runner,
            clock: &self.clock,
            probe: &self.probe,
            space: &self.space,
            audit: &self.audit,
            guard: &self.guard,
            plans: &self.plans,
            dirs: dirs_of(&self.home),
        }
    }
}

fn no_tools() -> FakeCommandRunner {
    let r = FakeCommandRunner::new();
    r.absent("go").absent("pip").absent("pip3").absent("uv");
    r
}

fn target(f: &Fixture) -> CacheTarget<RealDirOps> {
    CacheTarget::new(
        roots_for(f),
        f.home.join("fsroot"),
        RealDirOps::confined_to(&f.home),
    )
}

fn only(id: SelectorId) -> Selection {
    Selection::new(KindSelector::of(&[id]), KindSelector::default())
}

fn options() -> RunOptions {
    RunOptions {
        jobs: 1,
        settle_timeout: Duration::from_secs(1),
        meter_path: None,
        meta: RunMeta {
            run_id: "run-1".into(),
            build: BuildInfo {
                bin_version: "0.1.0".into(),
                git_commit: "abc".into(),
                dirty: false,
                metascope_rev: "none".into(),
                patched: false,
                metascope_dirty: false,
            },
            roots: RunRoots::default(),
            verdict_start: None,
        },
    }
}

fn by_label<'a>(cs: &'a [Candidate], label: &str) -> &'a Candidate {
    cs.iter()
        .find(|c| matches!(c.facts(), KindFacts::Cache(f) if f.label == label))
        .unwrap_or_else(|| panic!("no candidate {label}"))
}

fn near(got: u64, want: usize) -> bool {
    got.abs_diff(want as u64) <= 64 * 1024
}

fn owner_uid(p: &Path) -> u32 {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(p).unwrap().uid()
}

fn plugin_dir(f: &Fixture) -> PathBuf {
    let d = f.home.join(".config/dunnage/kinds.d");
    fs::create_dir_all(&d).unwrap();
    // Explicit modes, whatever the umask: the loader refuses group/world-writable directories and files.
    for dir in [
        f.home.join(".config"),
        f.home.join(".config/dunnage"),
        d.clone(),
    ] {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    d
}

fn put(f: &Fixture, name: &str, body: &str) -> PathBuf {
    let p = plugin_dir(f).join(name);
    fs::write(&p, body).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
    p
}

const GOOD: &str =
    "id = \"my-tool\"\nroots = [\"~/.cache/my-tool/downloads\"]\nbusy_processes = [\"my-tool\"]\n";

fn plugin_sel() -> Selection {
    only(SelectorId::Plugin)
}

fn run_apply(t: &CacheTarget<RealDirOps>, rig: &Rig) -> dunnage_core::executor::RunReport {
    let env = rig.env();
    let ex = Executor::new(&env, vec![t as &dyn Target], options());
    ex.run(&plugin_sel(), &Mode::Apply(ApplyToken::for_tests()), None)
        .unwrap_or_else(|r| panic!("refused: {}", r.text))
}

#[test]
fn a_plugin_root_is_removed_through_the_cache_engine_with_measured_bytes_and_siblings_kept() {
    let f = fixture();
    let root = f.home.join(".cache/my-tool/downloads");
    fill(&root, 10, 100 * KIB);
    fill(&f.home.join(".cache/my-tool/keep"), 2, KIB);
    let src = put(&f, "my-tool.toml", GOOD);
    let t = target(&f);
    let rig = Rig::new(&f, no_tools(), FakeProbe::new());
    let report = run_apply(&t, &rig);

    assert!(!root.exists());
    assert!(
        f.home.join(".cache/my-tool/keep/f0").exists(),
        "only the declared root goes"
    );
    let out = report
        .summary
        .outcomes
        .iter()
        .find(|o| o.path.as_deref() == Some(root.as_path()))
        .expect("the plugin row");
    assert_eq!(out.status, Status::Removed, "{out:?}");
    assert_eq!(out.selector, SelectorId::Plugin);
    assert!(near(out.measured_bytes.unwrap(), 10 * 100 * KIB));
    let env = rig.env();
    let notes = t.plan_notes(&env, &plugin_sel());
    assert!(
        notes
            .iter()
            .any(|n| n.contains("plugin:my-tool") && n.contains(&src.display().to_string())),
        "{notes:?}"
    );
}

#[test]
fn a_plugin_is_not_listed_unless_the_plugin_selector_is_named_but_its_errors_always_are() {
    let f = fixture();
    fill(&f.home.join(".cache/my-tool/downloads"), 1, KIB);
    put(&f, "my-tool.toml", GOOD);
    put(&f, "bad.toml", "id = \"bad\"\nroots = [\"~/.ssh\"]\n");
    let t = target(&f);
    let rig = Rig::new(&f, no_tools(), FakeProbe::new());
    let env = rig.env();
    let cands = t.discover(&env, &only(SelectorId::Caches));
    assert!(cands.iter().all(|c| c.selector() != SelectorId::Plugin));
    let notes = t.plan_notes(&env, &only(SelectorId::Caches));
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].starts_with("plugin file ") && notes[0].contains("bad.toml"),
        "{notes:?}"
    );
}

#[test]
fn a_plugin_asking_for_a_tier_other_than_guarded_is_never_listed() {
    let f = fixture();
    fill(&f.home.join(".cache/my-tool/downloads"), 1, KIB);
    put(&f, "my-tool.toml", &format!("{GOOD}tier = \"safe\"\n"));
    let t = target(&f);
    let rig = Rig::new(&f, no_tools(), FakeProbe::new());
    let env = rig.env();
    assert!(t
        .discover(&env, &plugin_sel())
        .iter()
        .all(|c| c.selector() != SelectorId::Plugin));
    assert_eq!(SelectorId::Plugin.tier(), dunnage_core::Risk::Guarded);
}

#[test]
fn a_plugin_is_skipped_as_data_while_its_process_runs_or_its_lock_is_held() {
    let f = fixture();
    let root = f.home.join(".cache/my-tool/downloads");
    fill(&root, 2, KIB);
    let lock = f.home.join(".cache/my-tool/.lock");
    fs::write(&lock, "").unwrap();
    put(
        &f,
        "my-tool.toml",
        &format!("{GOOD}lock_file = \"~/.cache/my-tool/.lock\"\n"),
    );
    let t = target(&f);

    let rig = Rig::new(
        &f,
        no_tools(),
        FakeProbe::new().process("my-tool", Tri::Running),
    );
    let env = rig.env();
    let c = t.discover(&env, &plugin_sel());
    assert_eq!(
        t.guard(by_label(&c, "plugin:my-tool"), &env),
        Guarded::Skip(SkipReason::InUse)
    );

    let held = File::open(&lock).unwrap();
    flock(&held, FlockOperation::NonBlockingLockExclusive).unwrap();
    let rig = Rig::new(&f, no_tools(), FakeProbe::new());
    let env = rig.env();
    let c = t.discover(&env, &plugin_sel());
    assert_eq!(
        t.guard(by_label(&c, "plugin:my-tool"), &env),
        Guarded::Skip(SkipReason::Locked)
    );
    let rep = run_apply(&t, &rig);
    assert!(
        root.join("f0").exists(),
        "a held lock leaves the cache alone: {:?}",
        rep.summary.outcomes
    );

    let rig = Rig::new(
        &f,
        no_tools(),
        FakeProbe::new().run_state_of(&root, RunState::Running),
    );
    drop(held);
    let env = rig.env();
    let c = t.discover(&env, &plugin_sel());
    assert_eq!(
        t.guard(by_label(&c, "plugin:my-tool"), &env),
        Guarded::Skip(SkipReason::InUse)
    );
}

#[test]
fn a_root_swapped_for_a_symlink_after_load_is_refused_and_the_target_is_untouched() {
    let f = fixture();
    let root = f.home.join(".cache/my-tool/downloads");
    fill(&root, 2, KIB);
    let precious = f.home.join("precious");
    fill(&precious, 3, KIB);
    put(&f, "my-tool.toml", GOOD);
    let t = target(&f);
    let rig = Rig::new(&f, no_tools(), FakeProbe::new());
    let env = rig.env();
    let cands = t.discover(&env, &plugin_sel());
    let c = by_label(&cands, "plugin:my-tool");
    fs::remove_dir_all(&root).unwrap();
    std::os::unix::fs::symlink(&precious, &root).unwrap();
    let r = t.execute(c, &env, &ApplyToken::for_tests());
    assert!(r.is_err(), "{r:?}");
    assert!(precious.join("f0").exists() && precious.join("f2").exists());
}

#[test]
fn hostile_plugin_roots_yield_no_candidates_and_touch_nothing() {
    let f = fixture();
    fill(&f.home.join(".ssh"), 1, KIB);
    fill(&f.home.join(".config/dunnage/secret"), 1, KIB);
    fill(&f.home.join(".local/state/dunnage"), 1, KIB);
    fill(&f.home.join(".npm/_cacache"), 1, KIB);
    fill(&f.home.join("real"), 1, KIB);
    std::os::unix::fs::symlink(f.home.join("real"), f.home.join(".linked")).unwrap();
    let hostile = [
        "/",
        "~",
        "~/.ssh",
        "~/.config/dunnage",
        "~/.config/dunnage/kinds.d",
        "~/.local/state/dunnage",
        "~/.cache/../.ssh",
        "~/.linked/x",
        "~/.npm",
        "~/.cache",
    ];
    for (i, r) in hostile.iter().enumerate() {
        put(
            &f,
            &format!("h{i}.toml"),
            &format!("id = \"h{i}\"\nroots = [\"{r}\"]\n"),
        );
    }
    let t = target(&f);
    let rig = Rig::new(&f, no_tools(), FakeProbe::new());
    let env = rig.env();
    let cands = t.discover(&env, &plugin_sel());
    assert!(
        cands.iter().all(|c| c.selector() != SelectorId::Plugin),
        "{cands:?}"
    );
    assert_eq!(
        t.plan_notes(&env, &plugin_sel())
            .iter()
            .filter(|n| n.starts_with("plugin file "))
            .count(),
        hostile.len()
    );
    for p in [
        ".ssh/f0",
        ".config/dunnage/secret/f0",
        ".local/state/dunnage/f0",
        ".npm/_cacache/f0",
        "real/f0",
    ] {
        assert!(f.home.join(p).exists(), "{p}");
    }
}

#[test]
fn a_plugin_root_never_widens_the_reviewed_manifest_or_a_fresh_root_set() {
    let f = fixture();
    let root = f.home.join(".cache/my-tool/downloads");
    let mut roots = roots_for(&f);
    roots.add_plugin_root(&root).unwrap();
    // The run that admitted it knows it; nothing compiled in or freshly resolved does.
    let fresh = roots_for(&f);
    let exact = |r: &dunnage_core::roots::RootSet| {
        r.allowed(dunnage_core::Kind::Cache)
            .into_iter()
            .filter_map(|t| match t {
                dunnage_core::AllowedTarget::Exact(p) => Some(p),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(exact(&roots).contains(&root));
    assert!(!exact(&fresh).contains(&root));
    assert!(!dunnage_core::roots::CACHE_PATHS
        .iter()
        .any(|p| f.home.join(p) == root));
    assert!(!AllowedTable::embedded()
        .exact_paths("cache")
        .iter()
        .any(|p| p.contains("my-tool")));
    // And the root set itself refuses what no plugin may name.
    for bad in [
        f.home.clone(),
        f.home.join(".ssh"),
        f.home.join(".ssh/id"),
        f.home.join(".cache"),
        f.home.join(".npm"),
        f.home.join("code"),
        f.home.join("a/../.ssh/x"),
        PathBuf::from("/"),
        PathBuf::from("/etc/x/y"),
    ] {
        assert!(roots.add_plugin_root(&bad).is_err(), "{}", bad.display());
    }
}

#[test]
fn audit_verify_excuses_a_plugin_root_only_while_its_file_loads() {
    let f = fixture();
    let root = f.home.join(".cache/my-tool/downloads");
    let log = format!(
        "{}\n{}\n{}\n",
        serde_json::json!({"type":"run_start","schema":1,"run_id":"r","ts":1,"roots":{"scan_roots":[],"cache_paths":[],"worktree_roots":[],"steam_libraries":[]}}),
        serde_json::json!({"type":"result","schema":1,"run_id":"r","ts":2,"kind":"cache","status":"removed","path":root}),
        serde_json::json!({"type":"run_end","run_id":"r","ts":3}),
    );
    let table = AllowedTable::embedded();
    let inp = VerifyInputs {
        table: &table,
        home: &f.home,
        config_roots: None,
    };
    let none = verify_audit_with(log.as_bytes(), &inp, &VerifyExtras::default()).unwrap();
    assert_eq!(none.violations.len(), 1);
    let with = VerifyExtras {
        plugin_roots: vec![root.clone()],
        ..VerifyExtras::default()
    };
    let ok = verify_audit_with(log.as_bytes(), &inp, &with).unwrap();
    assert!(ok.violations.is_empty());
    let other = VerifyExtras {
        plugin_roots: vec![f.home.join(".cache/other/x")],
        ..VerifyExtras::default()
    };
    assert_eq!(
        verify_audit_with(log.as_bytes(), &inp, &other)
            .unwrap()
            .violations
            .len(),
        1
    );
}
