//! `dunnage watch`: the disk-pressure trigger a timer runs (design: one cheap check, then the same plan and
//! apply machinery a person would run by hand).
//!
//! Under the threshold it reads `df`-style numbers (one `statvfs` per filesystem, no tree scan) and exits 0.
//! At or over it, it prints a plan of the safe kinds, applies exactly those with `--apply-safe`, and prints a
//! second plan, with its plan-id, for the guarded and destructive kinds, which watch never applies.
//!
//! Filesystems are identified by the `st_dev` of a **directory**. On overlayfs (a Docker or Coder root) a
//! regular file reports its lower layer's device while every directory reports the overlay's, so comparing a
//! file's device with a directory's, as `du -x` does, silently skips lower-layer files.

use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use clap::Parser;
use dunnage_adapters::state::OutcomeMode;
use dunnage_adapters::status::{assess, read_status};
use dunnage_adapters::watch_state::WatchState;
use dunnage_core::selector::KindSelector;
use dunnage_core::{DiskVerdict, SelectorId};
use serde_json::{json, Value};

use crate::app::{plan_mode, Io, Ports};
use std::fmt::Write as _;

use crate::args::{Cli, WatchArgs};
use crate::render_json::{to_text, SCHEMA_VERSION};
use crate::units;

/// Over the threshold and nothing was left to do now: report only, a cooldown, or still over after the apply.
pub const EXIT_OVER: i32 = 10;
const EXIT_USAGE: i32 = 64;
const EXIT_STATE_UNREADABLE: i32 = 74;

/// What a captured sub-run printed.
#[derive(Debug, Clone, Default)]
pub struct RunOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `dunnage --apply ...` through the one apply composition root and returns what it printed.
pub trait ApplyRunner {
    fn apply(&self, argv: Vec<OsString>) -> RunOutput;
}

/// Where watch keeps its three facts between runs.
pub trait StateStore {
    /// The state, and why the stored one was not usable, if it was not.
    fn load(&self) -> (WatchState, Option<String>);
    fn save(&self, state: &WatchState) -> Result<(), String>;
}

/// The two effects a watch run needs beyond a plan: the apply and the state file.
pub struct Wiring<'a> {
    pub runner: &'a dyn ApplyRunner,
    pub store: &'a dyn StateStore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    pub above: u8,
    pub hysteresis: u8,
    pub min_interval_secs: i64,
}

impl Policy {
    fn rearm_below(self) -> u8 {
        self.above.saturating_sub(self.hysteresis)
    }
}

/// One filesystem as measured.
#[derive(Debug, Clone)]
pub struct Reading {
    pub path: PathBuf,
    pub fs_type: String,
    pub total_bytes: u64,
    pub avail_bytes: u64,
    pub used_pct: u8,
    pub verdict: DiskVerdict,
    /// Why this filesystem calls for action: `used-pct`, `btrfs-allocation`.
    pub reasons: Vec<&'static str>,
}

impl Reading {
    pub fn triggered(&self) -> bool {
        !self.reasons.is_empty()
    }
}

/// `used / (used + avail)` rounded up, which is what `df` prints (it leaves the root-reserved blocks out of
/// both sides). `None` for a filesystem with no size.
pub fn used_pct(used_bytes: u64, avail_bytes: u64) -> Option<u8> {
    let total = u128::from(used_bytes) + u128::from(avail_bytes);
    if total == 0 {
        return None;
    }
    let pct = (u128::from(used_bytes) * 100).div_ceil(total).min(100);
    u8::try_from(pct).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Below,
    Cooldown { remaining_secs: i64 },
    Act,
}

/// The pure decision. The returned state differs from `state` only by a re-arm.
///
/// Over the threshold it acts when armed, or when `min_interval` has passed since the last apply (so a disk
/// that stays full is retried, never hammered). Under it, it re-arms once every filesystem is below
/// `above - hysteresis`, so a disk that hovers just under the line neither re-arms nor re-fires.
pub fn decide(
    state: &WatchState,
    now: i64,
    policy: Policy,
    readings: &[Reading],
) -> (Decision, WatchState) {
    if readings.iter().any(Reading::triggered) {
        if state.armed {
            return (Decision::Act, *state);
        }
        let remaining = state.last_action + policy.min_interval_secs - now;
        // A last_action in the future (a clock stepped back) must not freeze the cooldown.
        return if remaining <= 0 || state.last_action > now {
            (Decision::Act, *state)
        } else {
            (
                Decision::Cooldown {
                    remaining_secs: remaining,
                },
                *state,
            )
        };
    }
    let recovered = readings.iter().all(|r| r.used_pct < policy.rearm_below());
    let next = WatchState {
        armed: state.armed || recovered,
        ..*state
    };
    (Decision::Below, next)
}

/// Selectors that need root or an opt-in flag, so a timer cannot meaningfully plan or apply them.
fn is_manual_only(s: SelectorId) -> bool {
    matches!(
        s,
        SelectorId::CacheApt
            | SelectorId::Btrfs
            | SelectorId::BtrfsTrim
            | SelectorId::DockerVolumes
            | SelectorId::Steam
    )
}

/// The kinds watch may apply: registered, safe tier, no root needed.
pub fn safe_kinds(registered: &[SelectorId]) -> Vec<SelectorId> {
    SelectorId::ALL
        .iter()
        .copied()
        .filter(|s| registered.contains(s) && !is_manual_only(*s))
        .filter(|s| s.tier() == dunnage_core::kind::Risk::Safe)
        .collect()
}

/// The kinds watch only plans: registered, guarded or destructive, no root or opt-in flag needed.
pub fn review_kinds(registered: &[SelectorId]) -> Vec<SelectorId> {
    SelectorId::ALL
        .iter()
        .copied()
        .filter(|s| registered.contains(s) && !is_manual_only(*s))
        .filter(|s| s.tier() != dunnage_core::kind::Risk::Safe)
        .collect()
}

/// `Unknown` sits between `Ok` and `Warn`: not a finding, but not a clean bill either.
fn verdict_rank(v: DiskVerdict) -> u8 {
    match v {
        DiskVerdict::Ok => 0,
        DiskVerdict::Unknown => 1,
        DiskVerdict::Warn => 2,
        DiskVerdict::Crit => 3,
    }
}

fn csv(kinds: &[SelectorId]) -> String {
    kinds.iter().map(|s| s.id()).collect::<Vec<_>>().join(",")
}

fn measure(p: &Ports, path: &Path, above: u8) -> Result<Reading, String> {
    let read = read_status(p.env.space, path, None).map_err(|e| {
        format!(
            "cannot read the filesystem of {}: {}",
            e.path.display(),
            e.reason
        )
    })?;
    let snap = read.snapshot;
    let (verdict, _) = assess(&snap);
    let pct = used_pct(snap.used_bytes, snap.avail_bytes)
        .ok_or_else(|| format!("the filesystem of {} reports no size", path.display()))?;
    let mut reasons = Vec::new();
    if pct >= above {
        reasons.push("used-pct");
    }
    // `assess` speaks for btrfs only: on other filesystems its df verdict has its own, fixed percentages and
    // must not override `--above`.
    if snap.btrfs.is_some() && matches!(verdict, DiskVerdict::Warn | DiskVerdict::Crit) {
        reasons.push("btrfs-allocation");
    }
    Ok(Reading {
        path: path.to_path_buf(),
        fs_type: snap.fs_type,
        total_bytes: snap.total_bytes,
        avail_bytes: snap.avail_bytes,
        used_pct: pct,
        verdict,
        reasons,
    })
}

/// The directories to measure, one per filesystem. A path must be an existing directory: a file would be
/// matched by device and, on overlayfs, report a device no mount has.
fn resolve_paths(args: &WatchArgs, home: &Path) -> Result<Vec<PathBuf>, String> {
    let wanted: Vec<PathBuf> = if args.paths.is_empty() {
        let mut v = vec![PathBuf::from("/")];
        if home.is_dir() {
            v.push(home.to_path_buf());
        }
        v
    } else {
        args.paths.clone()
    };
    let mut seen: Vec<u64> = Vec::new();
    let mut out = Vec::new();
    for path in wanted {
        let md = std::fs::metadata(&path).map_err(|e| {
            format!(
                "error: --path {} cannot be read ({e}). Nothing was changed.",
                path.display()
            )
        })?;
        if !md.is_dir() {
            return Err(format!(
                "error: --path {} is not a directory. Nothing was changed.",
                path.display()
            ));
        }
        if !seen.contains(&md.dev()) {
            seen.push(md.dev());
            out.push(path);
        }
    }
    Ok(out)
}

/// The flags of the plain cleaner that shape a plan and carry over to the runs watch starts.
fn forwarded(cli: &Cli) -> Vec<String> {
    let mut v = Vec::new();
    for r in &cli.root {
        v.push("--root".to_string());
        v.push(r.display().to_string());
    }
    if let Some(s) = cli.min_age {
        v.push(format!("--min-age={s}s"));
    }
    if let Some(b) = cli.min_size {
        v.push(format!("--min-size={b}"));
    }
    if let Some(n) = cli.max_seconds {
        v.push(format!("--max-seconds={n}"));
    }
    v.push(format!("--jobs={}", cli.jobs));
    v.push(format!("--top={}", cli.top));
    v.push("--color=never".to_string());
    v
}

fn refused_flags(cli: &Cli) -> Option<&'static str> {
    if cli.apply {
        Some("error: watch has no --apply; use --apply-safe to apply the safe kinds. Nothing was deleted.")
    } else if cli.plan_id.is_some()
        || cli.kinds.is_some()
        || cli.except.is_some()
        || !cli.only.is_empty()
    {
        Some("error: watch chooses its own kinds (safe ones to apply, the rest to report); --kinds, --except, --only and --plan-id do not apply to it. Nothing was deleted.")
    } else {
        None
    }
}

/// A dry run of `kinds`, captured.
fn plan_of(cli: &Cli, kinds: &[SelectorId], registered: &[SelectorId], p: &Ports) -> RunOutput {
    let mut argv = vec!["dunnage".to_string(), format!("--kinds={}", csv(kinds))];
    argv.extend(forwarded(cli));
    if cli.json {
        argv.push("--json".into());
    }
    let sub = match Cli::try_parse_from(&argv) {
        Ok(c) => c,
        Err(e) => {
            return RunOutput {
                code: EXIT_USAGE,
                stdout: String::new(),
                stderr: format!("{e}\n"),
            }
        }
    };
    let sel = match sub.selection(registered, &KindSelector::default_apply()) {
        Ok(s) => s,
        Err(e) => {
            return RunOutput {
                code: EXIT_USAGE,
                stdout: String::new(),
                stderr: format!("{}\n", e.0),
            }
        }
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = plan_mode(
        &sub,
        &sel,
        registered,
        p,
        &mut Io {
            out: &mut out,
            err: &mut err,
        },
    );
    RunOutput {
        code,
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: String::from_utf8_lossy(&err).into_owned(),
    }
}

fn apply_argv(cli: &Cli, kinds: &[SelectorId]) -> Vec<OsString> {
    let mut v: Vec<String> = vec![
        "--apply".into(),
        format!("--kinds={}", csv(kinds)),
        "--no-progress".into(),
    ];
    v.extend(forwarded(cli));
    // Always JSON: watch reads the freed bytes from it, and renders its own text from it.
    v.push("--json".into());
    v.into_iter().map(OsString::from).collect()
}

fn reading_json(r: &Reading) -> Value {
    json!({
        "path": r.path.display().to_string(),
        "filesystem": r.fs_type,
        "total_bytes": r.total_bytes,
        "avail_bytes": r.avail_bytes,
        "used_pct": r.used_pct,
        "verdict": match r.verdict {
            DiskVerdict::Ok => "ok",
            DiskVerdict::Warn => "warn",
            DiskVerdict::Crit => "crit",
            DiskVerdict::Unknown => "unknown",
        },
        "triggered": r.triggered(),
        "reasons": r.reasons,
    })
}

fn reading_line(r: &Reading, above: u8) -> String {
    let why = if r.triggered() {
        format!("  OVER ({})", r.reasons.join(", "))
    } else {
        String::new()
    };
    format!(
        "  {:<16} {:>3}% used (threshold {above}%)  {} free  {}{why}\n",
        r.path.display(),
        r.used_pct,
        units::fs_size(r.avail_bytes),
        r.fs_type,
    )
}

/// The text view of an apply document: what was freed and what each row did.
fn apply_summary(doc: &Value) -> String {
    let mut s = String::new();
    let freed = doc.pointer("/totals/freed_bytes").and_then(Value::as_u64);
    let _ = writeln!(s, "freed {} bytes", freed.unwrap_or(0));
    for it in doc["items"].as_array().into_iter().flatten() {
        let get = |k: &str| it[k].as_str().unwrap_or("-");
        let _ = writeln!(
            s,
            "  {} {} {}{}",
            get("status"),
            get("selector"),
            get("path"),
            it["reason"]
                .as_str()
                .map_or(String::new(), |r| format!(" ({r})"))
        );
    }
    s
}

fn parse_doc(out: &RunOutput) -> Value {
    serde_json::from_str(&out.stdout).unwrap_or(Value::Null)
}

/// Everything a finished watch run says, as data.
struct Report<'a> {
    args: &'a WatchArgs,
    policy: Policy,
    readings: &'a [Reading],
    after: &'a [Reading],
    decision: &'static str,
    armed: bool,
    cooldown_remaining: Option<i64>,
    safe_kinds: &'a [SelectorId],
    review_kinds: &'a [SelectorId],
    safe: Option<&'a RunOutput>,
    review: Option<&'a RunOutput>,
    code: i32,
    notes: Vec<String>,
}

fn max_pct(rs: &[Reading]) -> u8 {
    rs.iter().map(|r| r.used_pct).max().unwrap_or(0)
}

fn report_json(r: &Report) -> Value {
    let safe_doc = r.safe.map_or(Value::Null, parse_doc);
    let freed = safe_doc
        .pointer("/totals/freed_bytes")
        .cloned()
        .unwrap_or(Value::Null);
    let ids = |k: &[SelectorId]| k.iter().map(|s| s.id()).collect::<Vec<_>>();
    json!({
        "schema_version": SCHEMA_VERSION,
        "mode": "watch",
        "exit_code": r.code,
        "decision": r.decision,
        "threshold_pct": r.args.above,
        "hysteresis_points": r.policy.hysteresis,
        "min_interval_secs": r.policy.min_interval_secs,
        "triggered": r.readings.iter().any(Reading::triggered),
        "armed": r.armed,
        "cooldown_remaining_secs": r.cooldown_remaining,
        "apply_safe": r.args.apply_safe,
        "filesystems": r.readings.iter().map(reading_json).collect::<Vec<_>>(),
        "filesystems_after": r.after.iter().map(reading_json).collect::<Vec<_>>(),
        "safe_kinds": ids(r.safe_kinds),
        "review_kinds": ids(r.review_kinds),
        "safe": safe_doc,
        "review": r.review.map_or(Value::Null, parse_doc),
        "freed_bytes": freed,
        "notes": r.notes,
        "errors": [],
    })
}

fn report_text(r: &Report) -> String {
    let above = r.args.above;
    let mut s = String::from("watch: ");
    s.push_str(match r.decision {
        "below_threshold" => "under the threshold, nothing to do\n",
        "cooldown" => "over the threshold, but the last apply was too recent\n",
        "report" => "over the threshold (report only; --apply-safe applies the safe kinds)\n",
        _ => "over the threshold\n",
    });
    for x in r.readings {
        s.push_str(&reading_line(x, above));
    }
    if let Some(left) = r.cooldown_remaining {
        let _ = writeln!(
            s,
            "  next apply allowed in {} (--min-interval); falling below {}% re-arms it",
            units::age(Some(left)),
            r.policy.rearm_below()
        );
    }
    for n in &r.notes {
        let _ = writeln!(s, "note: {n}");
    }
    if let Some(safe) = r.safe {
        let verb = if r.args.apply_safe { "applied" } else { "plan" };
        let _ = write!(s, "\nSafe kinds ({verb}): {}\n", csv(r.safe_kinds));
        s.push_str(&safe.stdout);
    }
    if r.decision == "applied" {
        s.push_str("\nAfter the apply:\n");
        for x in r.after {
            s.push_str(&reading_line(x, above));
        }
    }
    if let Some(review) = r.review {
        let _ = write!(
            s,
            "\nNeeds your review (never applied by watch): {}\n",
            csv(r.review_kinds)
        );
        s.push_str(&review.stdout);
    }
    s
}

struct Act<'a> {
    cli: &'a Cli,
    args: &'a WatchArgs,
    p: &'a Ports<'a>,
    wiring: Option<&'a Wiring<'a>>,
    registered: &'a [SelectorId],
    paths: &'a [PathBuf],
}

struct Acted {
    safe: Option<RunOutput>,
    review: Option<RunOutput>,
    applied: bool,
    /// Measured right after the apply, before the review plan can touch the meter.
    after: Vec<Reading>,
}

fn act(a: &Act) -> Result<Acted, String> {
    let safe = safe_kinds(a.registered);
    let review = review_kinds(a.registered);
    let mut applied = false;
    let mut after = Vec::new();
    let safe_out = if safe.is_empty() {
        None
    } else if a.args.apply_safe {
        let Some(w) = a.wiring else {
            return Err("error: watch --apply-safe needs the apply path, which this entry point does not wire. Nothing was deleted.".into());
        };
        applied = true;
        let out = w.runner.apply(apply_argv(a.cli, &safe));
        after = a
            .paths
            .iter()
            .filter_map(|path| measure(a.p, path, a.args.above).ok())
            .collect();
        Some(out)
    } else {
        Some(plan_of(a.cli, &safe, a.registered, a.p))
    };
    let review_out = (!review.is_empty()).then(|| plan_of(a.cli, &review, a.registered, a.p));
    Ok(Acted {
        safe: safe_out,
        review: review_out,
        applied,
        after,
    })
}

/// Runs `dunnage watch`. `wiring` is what only the real binary can supply (the apply path and the state
/// file); without it `--apply-safe` is refused and the state is always the default.
pub fn run(cli: &Cli, args: &WatchArgs, p: &Ports, io: &mut Io, wiring: Option<&Wiring>) -> i32 {
    if let Some(msg) = refused_flags(cli) {
        io.stderr_line(msg);
        return EXIT_USAGE;
    }
    let paths = match resolve_paths(args, &p.env.dirs.home) {
        Ok(v) => v,
        Err(msg) => {
            io.stderr_line(&msg);
            return EXIT_USAGE;
        }
    };
    let measured: Result<Vec<Reading>, String> = paths
        .iter()
        .map(|path| measure(p, path, args.above))
        .collect();
    let readings = match measured {
        Ok(v) => v,
        Err(msg) => {
            io.stderr_line(&format!("error: {msg}. Nothing was changed."));
            return EXIT_STATE_UNREADABLE;
        }
    };
    let policy = Policy {
        above: args.above,
        hysteresis: args.hysteresis,
        min_interval_secs: i64::try_from(args.min_interval).unwrap_or(i64::MAX),
    };
    let (stored, unusable) = wiring.map_or((WatchState::default(), None), |w| w.store.load());
    let mut notes: Vec<String> = unusable
        .map(|why| format!("watch.json was not usable ({why}); treated as armed"))
        .into_iter()
        .collect();
    let now = p.env.clock.now_epoch();
    let (decision, next) = decide(&stored, now, policy, &readings);
    let mut base = Report {
        args,
        policy,
        readings: &readings,
        after: &[],
        decision: "below_threshold",
        armed: next.armed,
        cooldown_remaining: None,
        safe_kinds: &[],
        review_kinds: &[],
        safe: None,
        review: None,
        code: 0,
        notes: Vec::new(),
    };
    let registered = p.registered();
    match decision {
        Decision::Below | Decision::Cooldown { .. } => {
            if let Some(w) = wiring.filter(|_| next != stored) {
                if let Err(e) = w.store.save(&next) {
                    notes.push(format!("could not save watch.json ({e})"));
                }
            }
            let worst = readings
                .iter()
                .map(|r| r.verdict)
                .max_by_key(|v| verdict_rank(*v));
            let first = &readings[0];
            (p.outcome)(
                OutcomeMode::Status,
                worst.unwrap_or(DiskVerdict::Unknown),
                first.avail_bytes,
                None,
            );
            base.notes = notes;
            if let Decision::Cooldown { remaining_secs } = decision {
                base.decision = "cooldown";
                base.cooldown_remaining = Some(remaining_secs);
                base.code = EXIT_OVER;
            }
            finish(cli, &base, io)
        }
        Decision::Act => {
            let ctx = Act {
                cli,
                args,
                p,
                wiring,
                registered: &registered,
                paths: &paths,
            };
            let mut acted = match act(&ctx) {
                Ok(a) => a,
                Err(msg) => {
                    io.stderr_line(&msg);
                    return EXIT_USAGE;
                }
            };
            let safe = safe_kinds(&registered);
            let review = review_kinds(&registered);
            let after = acted.after.clone();
            let apply_doc = acted.safe.as_ref().filter(|_| acted.applied).map(parse_doc);
            if let (false, Some(doc), Some(out)) = (cli.json, &apply_doc, acted.safe.as_mut()) {
                out.stdout = apply_summary(doc);
            }
            for out in [&acted.safe, &acted.review].into_iter().flatten() {
                if !out.stderr.is_empty() {
                    io.stderr(&out.stderr);
                }
            }
            let apply_code = acted
                .safe
                .as_ref()
                .filter(|_| acted.applied)
                .map_or(0, |o| o.code);
            let mut code = if apply_code != 0 {
                apply_code
            } else {
                acted.review.as_ref().map_or(0, |o| o.code)
            };
            let still_over = if acted.applied {
                // A failed re-measure is not "recovered".
                after.is_empty() || after.iter().any(Reading::triggered)
            } else {
                true
            };
            if code == 0 && still_over {
                code = EXIT_OVER;
            }
            // Only a run that really applied starts the cooldown; a refused one (64, 2) retries next time.
            // A run that freed nothing (every row skipped, say uv locked) keeps the next tick free to retry.
            let freed_any = apply_doc
                .as_ref()
                .and_then(|d| d.pointer("/totals/freed_bytes").and_then(Value::as_u64))
                .is_some_and(|b| b > 0);
            if acted.applied && matches!(apply_code, 0 | 1) && freed_any {
                if let Some(w) = wiring {
                    let state = WatchState {
                        armed: false,
                        last_action: now,
                        last_used_pct: max_pct(&after),
                        ..WatchState::default()
                    };
                    if let Err(e) = w.store.save(&state) {
                        notes.push(format!(
                            "could not save watch.json ({e}); the next run may apply again"
                        ));
                    }
                }
            }
            let report = Report {
                decision: if acted.applied { "applied" } else { "report" },
                armed: !acted.applied && next.armed,
                after: &after,
                safe_kinds: &safe,
                review_kinds: &review,
                safe: acted.safe.as_ref(),
                review: acted.review.as_ref(),
                code,
                notes,
                ..base
            };
            finish(cli, &report, io)
        }
    }
}

fn finish(cli: &Cli, r: &Report, io: &mut Io) -> i32 {
    let text = if cli.json {
        to_text(&report_json(r))
    } else {
        report_text(r)
    };
    io.stdout(&text);
    r.code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(pct: u8, reasons: &[&'static str]) -> Reading {
        Reading {
            path: PathBuf::from("/"),
            fs_type: "ext4".into(),
            total_bytes: 100,
            avail_bytes: u64::from(100 - pct),
            used_pct: pct,
            verdict: DiskVerdict::Ok,
            reasons: reasons.to_vec(),
        }
    }

    const POLICY: Policy = Policy {
        above: 80,
        hysteresis: 5,
        min_interval_secs: 3600,
    };

    #[test]
    fn used_pct_rounds_up_like_df_and_refuses_an_empty_filesystem() {
        assert_eq!(used_pct(0, 0), None);
        assert_eq!(used_pct(79_001, 20_999), Some(80));
        assert_eq!(used_pct(80, 20), Some(80));
        assert_eq!(used_pct(1, 10_000), Some(1));
        assert_eq!(used_pct(0, 10), Some(0));
        assert_eq!(used_pct(10, 0), Some(100));
        assert_eq!(used_pct(u64::MAX, u64::MAX), Some(50));
    }

    #[test]
    fn under_the_threshold_acts_never_and_rearms_only_below_the_hysteresis_band() {
        let spent = WatchState {
            armed: false,
            last_action: 100,
            ..WatchState::default()
        };
        // 76% is under 80% but inside the 5-point band: still disarmed.
        let (d, s) = decide(&spent, 200, POLICY, &[reading(76, &[])]);
        assert_eq!((d, s.armed), (Decision::Below, false));
        // 74% is below 75%: re-armed, and the last apply is kept.
        let (d, s) = decide(&spent, 200, POLICY, &[reading(74, &[])]);
        assert_eq!((d, s.armed, s.last_action), (Decision::Below, true, 100));
    }

    #[test]
    fn over_the_threshold_acts_when_armed_and_cools_down_after_an_apply() {
        let armed = WatchState::default();
        assert_eq!(
            decide(&armed, 0, POLICY, &[reading(90, &["used-pct"])]).0,
            Decision::Act
        );
        let spent = WatchState {
            armed: false,
            last_action: 1000,
            ..WatchState::default()
        };
        let over = [reading(90, &["used-pct"])];
        assert_eq!(
            decide(&spent, 1000 + 3599, POLICY, &over).0,
            Decision::Cooldown { remaining_secs: 1 }
        );
        assert_eq!(decide(&spent, 1000 + 3600, POLICY, &over).0, Decision::Act);
    }

    #[test]
    fn one_filesystem_over_is_enough_and_one_still_in_the_band_blocks_the_rearm() {
        let spent = WatchState {
            armed: false,
            ..WatchState::default()
        };
        let (_, s) = decide(&spent, 0, POLICY, &[reading(10, &[]), reading(78, &[])]);
        assert!(!s.armed);
        let both = [reading(10, &[]), reading(90, &["used-pct"])];
        assert_eq!(
            decide(&WatchState::default(), 0, POLICY, &both).0,
            Decision::Act
        );
    }

    #[test]
    fn safe_and_review_kinds_split_by_tier_and_leave_root_and_opt_in_kinds_out() {
        let all = SelectorId::ALL.to_vec();
        assert_eq!(csv(&safe_kinds(&all)), "caches,uv");
        let review = csv(&review_kinds(&all));
        assert_eq!(
            review,
            "worktrees,build-dirs,cargo-home,bazel,plugin,docker,docker-images"
        );
        for s in safe_kinds(&all).into_iter().chain(review_kinds(&all)) {
            assert!(!is_manual_only(s), "{}", s.id());
        }
    }

    #[test]
    fn an_unbuilt_kind_is_never_asked_for() {
        let only = [SelectorId::Caches];
        assert_eq!(csv(&safe_kinds(&only)), "caches");
        assert_eq!(csv(&review_kinds(&only)), "");
    }
}
