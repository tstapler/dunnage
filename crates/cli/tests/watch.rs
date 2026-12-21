#![allow(clippy::unwrap_used, clippy::expect_used, non_snake_case)]
//! `dunnage watch`: the threshold trigger over fake ports (real parser, real dispatch), with a fake apply path
//! and a fake state file so nothing is deleted and nothing is written.

mod rig;
mod support;

use std::cell::RefCell;
use std::ffi::OsString;
use std::path::PathBuf;

use dunnage_adapters::watch_state::WatchState;
use dunnage_cli::app::{self, ApplyMode, Io, Ports};
use dunnage_cli::args::{self, Parsed};
use dunnage_cli::terminal::Terminal;
use dunnage_cli::watch::{ApplyRunner, RunOutput, StateStore, Wiring};
use dunnage_core::kind::SelectorId;
use dunnage_core::target::Target;
use dunnage_core::testing::FakeSpaceMeter;
use dunnage_core::{ApplyToken, RunRoots};
use rig::{build, FakeTarget, Rig};
use support::{cache, worktree};

const CACHES: &[SelectorId] = &[SelectorId::Caches];
const WORKTREES: &[SelectorId] = &[SelectorId::Worktrees];

struct FakeApply {
    argvs: RefCell<Vec<Vec<String>>>,
    code: i32,
    stdout: String,
}

const FREED_DOC: &str = r#"{"totals":{"freed_bytes":4096},"items":[]}"#;

impl ApplyRunner for FakeApply {
    fn apply(&self, argv: Vec<OsString>) -> RunOutput {
        self.argvs.borrow_mut().push(
            argv.iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
        );
        RunOutput {
            code: self.code,
            stdout: self.stdout.clone(),
            stderr: String::new(),
        }
    }
}

struct FakeStore {
    state: RefCell<WatchState>,
    saves: RefCell<Vec<WatchState>>,
}

impl StateStore for FakeStore {
    fn load(&self) -> (WatchState, Option<String>) {
        (*self.state.borrow(), None)
    }

    fn save(&self, state: &WatchState) -> Result<(), String> {
        self.saves.borrow_mut().push(*state);
        *self.state.borrow_mut() = *state;
        Ok(())
    }
}

struct Setup {
    rig: Rig,
    dir: tempfile::TempDir,
    caches: FakeTarget,
    worktrees: FakeTarget,
    apply: FakeApply,
    store: FakeStore,
}

/// `used`: the used-bytes of each successive snapshot out of 1000 (the last one repeats).
fn setup(used: &[u64]) -> Setup {
    let mut rig = Rig::new();
    rig.space = FakeSpaceMeter::new(
        used.iter()
            .map(|u| FakeSpaceMeter::plain_snapshot("/", *u, 1000))
            .collect(),
        FakeSpaceMeter::stable(),
    );
    Setup {
        rig,
        dir: tempfile::tempdir().unwrap(),
        caches: FakeTarget::new(CACHES, vec![cache("/home/u/.npm/_cacache", 1.0)]),
        worktrees: FakeTarget::new(
            WORKTREES,
            vec![worktree(
                "/home/u/code/app/.claude/worktrees/agent-1",
                1.0,
                30,
            )],
        ),
        apply: FakeApply {
            argvs: RefCell::new(Vec::new()),
            code: 0,
            stdout: FREED_DOC.into(),
        },
        store: FakeStore {
            state: RefCell::new(WatchState::default()),
            saves: RefCell::new(Vec::new()),
        },
    }
}

struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
}

fn watch(s: &Setup, argv: &[&str], wired: bool) -> Ran {
    let dir = s.dir.path().to_string_lossy().into_owned();
    let mut full: Vec<String> = Vec::new();
    // Top-level flags precede the subcommand: split at "watch".
    let at = argv.iter().position(|a| *a == "watch").unwrap();
    full.extend(argv[..at].iter().map(ToString::to_string));
    full.push("watch".into());
    full.extend(argv[at + 1..].iter().map(ToString::to_string));
    if !full.iter().any(|a| a == "--path") {
        full.push("--path".into());
        full.push(dir);
    }
    let cli = match args::parse(full.iter().map(String::as_str)) {
        Parsed::Run(c) => c,
        Parsed::Exit {
            code,
            stdout,
            stderr,
        } => {
            return Ran {
                code,
                stdout,
                stderr,
            }
        }
    };
    let env = s.rig.env();
    let mint = || ApplyToken::for_tests();
    let outcome = |_m, _v, _f, _u| {};
    let targets: Vec<&dyn Target> = vec![&s.caches, &s.worktrees];
    let ports = Ports {
        env: &env,
        targets,
        apply: ApplyMode::Granted(&mint),
        apply_capable: None,
        build: build(),
        roots: RunRoots::default(),
        scan_roots: 1,
        exe: PathBuf::from("/usr/bin/dunnage"),
        term: Terminal::pipe(),
        stdout_tty: false,
        run_id: "run-1".into(),
        via: None,
        outcome: &outcome,
        reserves_note: None,
        config_roots: None,
    };
    let wiring = Wiring {
        runner: &s.apply,
        store: &s.store,
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = app::run_with_watch(
        &cli,
        &ports,
        &mut Io {
            out: &mut out,
            err: &mut err,
        },
        wired.then_some(&wiring),
    );
    Ran {
        code,
        stdout: String::from_utf8(out).unwrap(),
        stderr: String::from_utf8(err).unwrap(),
    }
}

fn doc(r: &Ran) -> serde_json::Value {
    serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("{e}: {}", r.stdout))
}

#[test]
fn under_the_threshold_exits_0_and_never_scans_plans_or_applies() {
    let s = setup(&[500]);
    let r = watch(&s, &["--json", "watch", "--above", "80%"], true);
    assert_eq!(r.code, 0, "{} {}", r.stdout, r.stderr);
    let d = doc(&r);
    assert_eq!(d["mode"], "watch");
    assert_eq!(d["decision"], "below_threshold");
    assert_eq!(d["triggered"], false);
    assert_eq!(d["safe"], serde_json::Value::Null);
    assert_eq!(d["review"], serde_json::Value::Null);
    assert!(s.apply.argvs.borrow().is_empty());
    assert!(s.caches.executed().is_empty() && s.worktrees.executed().is_empty());
    assert!(
        s.rig.plans.save_calls().is_empty(),
        "no plan is saved under the threshold"
    );
}

#[test]
fn over_the_threshold_without_apply_safe_reports_both_plans_applies_nothing_and_exits_10() {
    let s = setup(&[900]);
    let r = watch(&s, &["--json", "watch", "--above", "80%"], true);
    assert_eq!(r.code, 10, "{} {}", r.stdout, r.stderr);
    let d = doc(&r);
    assert_eq!(d["decision"], "report");
    assert_eq!(d["triggered"], true);
    assert_eq!(d["apply_safe"], false);
    assert_eq!(d["safe_kinds"], serde_json::json!(["caches"]));
    assert_eq!(d["review_kinds"], serde_json::json!(["worktrees"]));
    assert_eq!(d["safe"]["mode"], "plan");
    assert_eq!(d["review"]["mode"], "plan");
    assert!(d["review"]["plan_id"].is_string(), "{}", d["review"]);
    assert!(s.apply.argvs.borrow().is_empty(), "a bare run is a dry run");
    assert!(s.caches.executed().is_empty() && s.worktrees.executed().is_empty());
    assert!(
        s.store.saves.borrow().is_empty(),
        "a dry run starts no cooldown"
    );
}

#[test]
fn apply_safe_applies_only_the_safe_kinds_reports_the_rest_and_exits_0_when_recovered() {
    // 900 to trigger, then 500 after the apply (the last snapshot repeats).
    let s = setup(&[900, 500]);
    let r = watch(
        &s,
        &["--json", "watch", "--above", "80%", "--apply-safe"],
        true,
    );
    assert_eq!(r.code, 0, "{} {}", r.stdout, r.stderr);
    let d = doc(&r);
    assert_eq!(d["decision"], "applied");
    let argvs = s.apply.argvs.borrow();
    assert_eq!(argvs.len(), 1);
    assert!(argvs[0].contains(&"--apply".to_string()));
    assert!(
        argvs[0].contains(&"--kinds=caches".to_string()),
        "{:?}",
        argvs[0]
    );
    assert!(
        argvs[0]
            .iter()
            .all(|a| !a.contains("worktrees") && !a.starts_with("--plan-id")),
        "{:?}",
        argvs[0]
    );
    assert_eq!(
        d["review"]["mode"], "plan",
        "guarded kinds are only reported"
    );
    assert!(s.worktrees.executed().is_empty());
    assert_eq!(d["filesystems"][0]["used_pct"], 90);
    assert_eq!(d["filesystems_after"][0]["used_pct"], 50);
    let saves = s.store.saves.borrow();
    assert_eq!(saves.len(), 1);
    assert!(!saves[0].armed, "an apply starts the cooldown");
    assert_eq!(saves[0].last_action, rig::NOW);
}

#[test]
fn apply_safe_that_does_not_get_below_the_threshold_exits_10() {
    let s = setup(&[900]);
    let r = watch(
        &s,
        &["--json", "watch", "--above", "80%", "--apply-safe"],
        true,
    );
    assert_eq!(r.code, 10, "{} {}", r.stdout, r.stderr);
    assert_eq!(doc(&r)["decision"], "applied");
}

#[test]
fn a_recent_apply_puts_watch_in_cooldown_without_a_second_apply() {
    let s = setup(&[900]);
    *s.store.state.borrow_mut() = WatchState {
        armed: false,
        last_action: rig::NOW - 60,
        ..WatchState::default()
    };
    let r = watch(
        &s,
        &["--json", "watch", "--above", "80%", "--apply-safe"],
        true,
    );
    assert_eq!(r.code, 10, "{} {}", r.stdout, r.stderr);
    let d = doc(&r);
    assert_eq!(d["decision"], "cooldown");
    assert_eq!(d["cooldown_remaining_secs"], 6 * 3600 - 60);
    assert!(s.apply.argvs.borrow().is_empty());
}

#[test]
fn falling_below_the_hysteresis_band_rearms_and_the_state_is_saved() {
    let s = setup(&[700]);
    *s.store.state.borrow_mut() = WatchState {
        armed: false,
        last_action: rig::NOW - 60,
        ..WatchState::default()
    };
    let r = watch(&s, &["--json", "watch", "--above", "80%"], true);
    assert_eq!(r.code, 0, "{} {}", r.stdout, r.stderr);
    assert_eq!(doc(&r)["armed"], true);
    let saves = s.store.saves.borrow();
    assert_eq!(saves.len(), 1);
    assert!(saves[0].armed);
}

#[test]
fn inside_the_hysteresis_band_stays_disarmed() {
    let s = setup(&[780]);
    *s.store.state.borrow_mut() = WatchState {
        armed: false,
        last_action: rig::NOW - 60,
        ..WatchState::default()
    };
    let r = watch(&s, &["--json", "watch", "--above", "80%"], true);
    assert_eq!(r.code, 0);
    assert_eq!(doc(&r)["armed"], false);
    assert!(s.store.saves.borrow().is_empty());
}

#[test]
fn watch_refuses_the_top_level_apply_kinds_and_plan_id_flags() {
    let s = setup(&[900]);
    for flags in [
        vec!["--apply", "watch"],
        vec!["--kinds", "caches", "watch"],
        vec!["--plan-id", "abc12345", "watch"],
    ] {
        let r = watch(&s, &flags, true);
        assert_eq!(r.code, 64, "{flags:?}: {} {}", r.stdout, r.stderr);
        assert!(r.stdout.is_empty());
    }
    assert!(s.apply.argvs.borrow().is_empty());
}

#[test]
fn apply_safe_without_the_apply_path_is_refused_with_nothing_deleted() {
    let s = setup(&[900]);
    let r = watch(&s, &["watch", "--above", "80%", "--apply-safe"], false);
    assert_eq!(r.code, 64, "{} {}", r.stdout, r.stderr);
    assert!(r.stderr.contains("Nothing was deleted"), "{}", r.stderr);
    assert!(s.apply.argvs.borrow().is_empty());
}

#[test]
fn a_missing_path_and_a_file_path_are_usage_errors() {
    let s = setup(&[900]);
    let missing = s.dir.path().join("nope").to_string_lossy().into_owned();
    let r = watch(&s, &["watch", "--path", &missing], true);
    assert_eq!(r.code, 64, "{} {}", r.stdout, r.stderr);
    let file = s.dir.path().join("f");
    std::fs::write(&file, b"x").unwrap();
    let r = watch(&s, &["watch", "--path", &file.to_string_lossy()], true);
    assert_eq!(r.code, 64, "{} {}", r.stdout, r.stderr);
}

#[test]
fn two_paths_on_one_filesystem_are_measured_once() {
    let s = setup(&[500]);
    let sub = s.dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let a = s.dir.path().to_string_lossy().into_owned();
    let b = sub.to_string_lossy().into_owned();
    let r = watch(&s, &["--json", "watch", "--path", &a, "--path", &b], true);
    assert_eq!(r.code, 0, "{} {}", r.stdout, r.stderr);
    assert_eq!(doc(&r)["filesystems"].as_array().unwrap().len(), 1);
}

#[test]
fn an_unreadable_filesystem_exits_74_and_changes_nothing() {
    let mut s = setup(&[900]);
    s.rig.space = FakeSpaceMeter::new(
        vec![FakeSpaceMeter::plain_snapshot("/", 900, 1000)],
        FakeSpaceMeter::stable(),
    )
    .failing(5);
    let r = watch(&s, &["watch"], true);
    assert_eq!(r.code, 74, "{} {}", r.stdout, r.stderr);
    assert!(s.apply.argvs.borrow().is_empty());
}

#[test]
fn the_threshold_is_inclusive_and_rounds_used_up_like_df() {
    // 79.1% used shows as 80% in df, so --above 80% triggers.
    let s = setup(&[791]);
    let r = watch(&s, &["--json", "watch", "--above", "80%"], true);
    assert_eq!(r.code, 10, "{} {}", r.stdout, r.stderr);
    let s = setup(&[790]);
    let r = watch(&s, &["--json", "watch", "--above", "80%"], true);
    assert_eq!(r.code, 0, "{} {}", r.stdout, r.stderr);
}

#[test]
fn an_apply_that_frees_nothing_does_not_start_the_cooldown() {
    let mut s = setup(&[900]);
    s.apply.stdout = r#"{"totals":{"freed_bytes":0},"items":[{"status":"skipped","selector":"uv","path":"/h/.cache/uv","reason":"locked"}]}"#.into();
    let r = watch(
        &s,
        &["--json", "watch", "--above", "80%", "--apply-safe"],
        true,
    );
    assert_eq!(r.code, 10, "{} {}", r.stdout, r.stderr);
    assert!(
        s.store.saves.borrow().is_empty(),
        "nothing freed: the next tick may retry"
    );
}

#[test]
fn a_refused_apply_exits_with_its_own_code_and_starts_no_cooldown() {
    let mut s = setup(&[900]);
    s.apply.code = 2;
    s.apply.stdout = String::new();
    let r = watch(
        &s,
        &["--json", "watch", "--above", "80%", "--apply-safe"],
        true,
    );
    assert_eq!(r.code, 2, "{} {}", r.stdout, r.stderr);
    assert!(s.store.saves.borrow().is_empty());
}

#[test]
fn a_last_apply_in_the_future_does_not_freeze_the_cooldown() {
    let s = setup(&[900]);
    *s.store.state.borrow_mut() = WatchState {
        armed: false,
        last_action: rig::NOW + 86_400,
        ..WatchState::default()
    };
    let r = watch(&s, &["--json", "watch", "--above", "80%"], true);
    assert_eq!(doc(&r)["decision"], "report", "{} {}", r.stdout, r.stderr);
}

#[test]
fn text_mode_prints_a_summary_of_the_apply_and_still_passes_json_to_the_runner() {
    let s = setup(&[900, 500]);
    let r = watch(&s, &["watch", "--above", "80%", "--apply-safe"], true);
    assert_eq!(r.code, 0, "{} {}", r.stdout, r.stderr);
    assert!(r.stdout.contains("freed 4096 bytes"), "{}", r.stdout);
    assert!(s.apply.argvs.borrow()[0].contains(&"--json".to_string()));
}
