#![allow(clippy::unwrap_used, clippy::expect_used, non_snake_case)]
//! The `uv` and `bazel` selectors: which cache rows sit behind them, what they skip and report
//! as data, and that the measured bytes are what really left the directory. Real fixtures in tempdirs below a
//! fake `$HOME`; the one tool run (`uv cache prune`) is a scripted stand-in that deletes like uv does.

mod common;
use common::discovery::*;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use dunnage_adapters::targets::cache::CacheTarget;
use dunnage_adapters::targets::cache_busy::BAZEL_SERVER_NEEDLE;
use dunnage_adapters::RealDirOps;
use dunnage_core::audit_types::RunRoots;
use dunnage_core::executor::{Executor, Mode, RunMeta, RunOptions};
use dunnage_core::ports::{classify, Class, Cmd, CmdOutput, CommandRunner, Env, RunState};
use dunnage_core::selector::{KindSelector, Selection};
use dunnage_core::target::{Guarded, Target};
use dunnage_core::testing::{
    FakeAuditSink, FakeClock, FakeCommandRunner, FakeFs, FakePlanStore, FakeProbe, FakeRunGuard,
    FakeSpaceMeter,
};
use dunnage_core::{
    selector_of, ApplyToken, BuildInfo, Candidate, DeleteError, Kind, KindFacts, SelectorId,
    SkipReason, Status, Tri, WorktreeRemoval,
};
use rustix::fs::{flock, FlockOperation};

const KIB: usize = 1 << 10;

fn fill(dir: &Path, files: usize, bytes: usize) {
    fs::create_dir_all(dir).unwrap();
    for i in 0..files {
        fs::write(dir.join(format!("f{i}")), vec![7u8; bytes]).unwrap();
    }
}

/// `uv cache prune` as uv does it: it removes what is unreachable (`archive-v0/stale`) and leaves the rest.
struct PruningUv {
    cache: PathBuf,
    ran: Mutex<u32>,
}

impl CommandRunner for PruningUv {
    fn exists(&self, program: &str) -> bool {
        program == "uv"
    }

    fn run(&self, _cmd: &Cmd) -> Result<CmdOutput, DeleteError> {
        Err(DeleteError::Refused)
    }

    fn run_mutating(&self, cmd: &Cmd, _proof: &ApplyToken) -> Result<CmdOutput, DeleteError> {
        assert_eq!(classify(cmd), Some(Class::Mutating));
        assert_eq!(cmd.program, "uv");
        assert_eq!(cmd.args, ["cache", "prune"]);
        *self.ran.lock().unwrap() += 1;
        fs::remove_dir_all(self.cache.join("archive-v0/stale")).unwrap();
        Ok(CmdOutput::default())
    }

    fn remove_worktree(
        &self,
        _w: &WorktreeRemoval,
        _proof: &ApplyToken,
    ) -> Result<CmdOutput, DeleteError> {
        Err(DeleteError::Refused)
    }
}

struct Rig {
    fs: FakeFs,
    runner: Box<dyn CommandRunner>,
    clock: FakeClock,
    probe: FakeProbe,
    space: FakeSpaceMeter,
    audit: FakeAuditSink,
    guard: FakeRunGuard,
    plans: FakePlanStore,
    home: PathBuf,
}

impl Rig {
    fn new(f: &Fixture, runner: Box<dyn CommandRunner>, probe: FakeProbe) -> Rig {
        Rig {
            fs: FakeFs::new(),
            runner,
            clock: FakeClock::at(1_700_000_000),
            probe,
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
            runner: self.runner.as_ref(),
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

fn no_tools() -> Box<dyn CommandRunner> {
    let r = FakeCommandRunner::new();
    r.absent("go").absent("pip").absent("pip3").absent("uv");
    Box::new(r)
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

#[test]
fn discover_should_list_each_dev_cache_behind_its_own_selector_and_kind_cache() {
    let f = fixture();
    fill(&f.home.join(".cache/uv/archive-v0/a"), 1, KIB);
    fill(&f.home.join(".cache/stapler-squad-bazel/disk"), 1, KIB);
    let t = target(&f);
    let rig = Rig::new(&f, no_tools(), FakeProbe::new());
    let env = rig.env();

    let cands = t.discover(&env, &only(SelectorId::Uv));
    for (label, want) in [
        ("uv cache", SelectorId::Uv),
        ("Bazel disk cache (stapler-squad)", SelectorId::Bazel),
    ] {
        let c = by_label(&cands, label);
        assert_eq!(selector_of(c.facts()), want, "{label}");
        assert_eq!(c.selector(), want, "{label}");
        assert_eq!(c.kind(), Kind::Cache, "{label} is the cache kind");
    }
    assert!(t.selectors().contains(&SelectorId::Uv));
}

#[test]
fn guard_should_skip_uv_as_locked_and_run_no_command_When_the_uv_lock_is_held() {
    let f = fixture();
    let cache = f.home.join(".cache/uv");
    fill(&cache.join("archive-v0/live"), 2, 8 * KIB);
    let held = File::create(cache.join(".lock")).unwrap();
    flock(&held, FlockOperation::NonBlockingLockExclusive).unwrap();
    let t = target(&f);
    let runner = Box::new(PruningUv {
        cache: cache.clone(),
        ran: Mutex::new(0),
    });
    let rig = Rig::new(&f, runner, FakeProbe::new());
    let env = rig.env();

    let cands = t.discover(&env, &only(SelectorId::Uv));
    let c = by_label(&cands, "uv cache");
    assert_eq!(t.guard(c, &env), Guarded::Skip(SkipReason::Locked));
    // Even asked directly, execute refuses: a lock taken since the guard is never raced.
    let err = t.execute(c, &env, &ApplyToken::for_tests()).unwrap_err();
    assert_eq!(err.error, DeleteError::Busy);
    assert!(cache.join("archive-v0/live/f0").exists());
}

#[test]
fn guard_should_skip_uv_as_in_use_When_a_uv_tool_runs_from_the_cache() {
    let f = fixture();
    let cache = f.home.join(".cache/uv");
    fill(&cache.join("archive-v0/tool"), 1, KIB);
    let t = target(&f);
    // `uvx railguard-mcp` runs its Python out of archive-v0: the probe sees it as a holder of the cache.
    let probe = FakeProbe::new().run_state_of(&cache, RunState::Running);
    let rig = Rig::new(&f, no_tools(), probe);
    let env = rig.env();
    let cands = t.discover(&env, &only(SelectorId::Uv));
    assert_eq!(
        t.guard(by_label(&cands, "uv cache"), &env),
        Guarded::Skip(SkipReason::InUse)
    );

    let by_process = FakeProbe::new().process("uvx", Tri::Running);
    let rig = Rig::new(&f, no_tools(), by_process);
    let env = rig.env();
    let cands = t.discover(&env, &only(SelectorId::Uv));
    assert_eq!(
        t.guard(by_label(&cands, "uv cache"), &env),
        Guarded::Skip(SkipReason::InUse)
    );
}

#[test]
fn apply_should_prune_uv_through_its_own_command_and_measure_what_left_When_idle() {
    let f = fixture();
    let cache = f.home.join(".cache/uv");
    fill(&cache.join("archive-v0/stale"), 10, 100 * KIB);
    fill(&cache.join("archive-v0/live"), 5, 100 * KIB);
    let t = target(&f);
    let uv = PruningUv {
        cache: cache.clone(),
        ran: Mutex::new(0),
    };
    let rig = Rig::new(&f, Box::new(uv), FakeProbe::new());
    let env = rig.env();

    let ex = Executor::new(&env, vec![&t as &dyn Target], options());
    let report = ex
        .run(
            &only(SelectorId::Uv),
            &Mode::Apply(ApplyToken::for_tests()),
            None,
        )
        .unwrap_or_else(|r| panic!("refused: {}", r.text));

    let out = report
        .summary
        .outcomes
        .iter()
        .find(|o| o.path.as_deref() == Some(cache.as_path()))
        .expect("the uv row");
    assert_eq!(out.status, Status::Removed, "{out:?}");
    assert_eq!(out.selector, SelectorId::Uv);
    assert!(near(out.measured_bytes.unwrap(), 10 * 100 * KIB), "{out:?}");
    assert!(
        cache.join("archive-v0/live/f0").exists(),
        "uv's own prune decides; the rest stays"
    );
    assert!(
        cache.exists(),
        "the directory itself is never removed by path"
    );
}

#[test]
fn apply_should_report_uv_tool_missing_as_data_When_uv_is_not_installed() {
    let f = fixture();
    fill(&f.home.join(".cache/uv/archive-v0/a"), 1, KIB);
    let t = target(&f);
    let rig = Rig::new(&f, no_tools(), FakeProbe::new());
    let env = rig.env();
    let cands = t.discover(&env, &only(SelectorId::Uv));
    assert_eq!(
        t.guard(by_label(&cands, "uv cache"), &env),
        Guarded::Skip(SkipReason::ToolMissing)
    );
}

#[test]
fn guard_should_skip_bazel_caches_while_a_server_runs_and_remove_them_when_idle() {
    let f = fixture();
    let disk = f.home.join(".cache/stapler-squad-bazel/disk");
    let repo = f.home.join(".cache/stapler-squad-bazel/repo");
    fill(&disk, 4, 100 * KIB);
    fill(&repo, 2, 100 * KIB);
    let t = target(&f);

    let rig = Rig::new(
        &f,
        no_tools(),
        FakeProbe::new().cmdline(BAZEL_SERVER_NEEDLE, Tri::Running),
    );
    let env = rig.env();
    let cands = t.discover(&env, &only(SelectorId::Bazel));
    for label in [
        "Bazel disk cache (stapler-squad)",
        "Bazel repository cache (stapler-squad)",
    ] {
        assert_eq!(
            t.guard(by_label(&cands, label), &env),
            Guarded::Skip(SkipReason::InUse),
            "{label}"
        );
    }
    assert!(disk.join("f0").exists() && repo.join("f0").exists());

    let rig = Rig::new(&f, no_tools(), FakeProbe::new());
    let env = rig.env();
    let ex = Executor::new(&env, vec![&t as &dyn Target], options());
    ex.run(
        &only(SelectorId::Bazel),
        &Mode::Apply(ApplyToken::for_tests()),
        None,
    )
    .unwrap_or_else(|r| panic!("refused: {}", r.text));
    assert!(!disk.exists() && !repo.exists());
    assert!(
        f.home.join(".cache/stapler-squad-bazel").exists(),
        "only the two caches go, not their parent"
    );
}

#[test]
fn a_bazel_server_that_cannot_be_ruled_out_is_a_skip_not_a_delete() {
    let f = fixture();
    let disk = f.home.join(".cache/bazel-disk-cache");
    fill(&disk, 1, KIB);
    let t = target(&f);
    let rig = Rig::new(&f, no_tools(), FakeProbe::new().proc_unreadable());
    let env = rig.env();
    let cands = t.discover(&env, &only(SelectorId::Bazel));
    assert_eq!(
        t.guard(by_label(&cands, "Bazel disk cache"), &env),
        Guarded::Skip(SkipReason::RunStateUnknown)
    );
}

#[test]
fn bazel_output_bases_are_never_rows() {
    let f = fixture();
    // A hash-named output base under Bazel's default user root, with a workspace marker that is gone.
    let base = f.home.join(".cache/bazel/_bazel_u/0123456789abcdef");
    fill(&base, 1, KIB);
    fs::write(base.join("DO_NOT_BUILD_HERE"), "/gone/workspace").unwrap();
    let t = target(&f);
    let rig = Rig::new(&f, no_tools(), FakeProbe::new());
    let env = rig.env();
    let cands = t.discover(&env, &only(SelectorId::Bazel));
    assert!(
        cands
            .iter()
            .all(|c| c.locator() != &dunnage_core::Locator::Path(base.clone())),
        "output bases are outside the delete engine's allowed roots"
    );
}
