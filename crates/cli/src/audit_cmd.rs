//! `dunnage audit verify [--log PATH] [--json]` (Story 1.2.4, Task 1.2.4d). Read-only: no lock, no audit
//! write, no state write. Exit 0 clean, 2 a deletion outside the allowed roots, 74 log unreadable.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use dunnage_adapters::audit_verify::{
    verify_file_with, AllowedTable, VerifyExtras, VerifyInputs, VerifyReport,
};
use serde_json::json;

use crate::render_json::{to_text, SCHEMA_VERSION};

/// What the subcommand printed.
#[derive(Debug)]
pub struct AuditRun {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

fn document(report: &VerifyReport, code: i32) -> String {
    to_text(&json!({
        "schema_version": SCHEMA_VERSION,
        "mode": "audit-verify",
        "exit_code": code,
        "deletions": report.deletions,
        "runs": report.runs,
        "violations": report.violations.iter().map(|v| json!({
            "run_id": v.run_id, "kind": v.kind, "path": v.path, "reason": v.reason,
        })).collect::<Vec<_>>(),
        "unfinished_runs": report.unfinished,
        "warnings": report.warnings,
        "notes": report.notes,
        "errors": [],
    }))
}

pub fn run(
    log: &Path,
    dirs: &dunnage_core::Dirs,
    config_roots: Option<&[PathBuf]>,
    json: bool,
) -> AuditRun {
    // The engine judges against the canonical home (`RootSet::home`); so does the verifier, however the
    // process was handed `$HOME` (a symlink, a bind mount). An unresolvable home is used as given.
    let canonical_home = crate::wiring::dirs::real_canon(&dirs.home)
        .map_or_else(|_| dirs.home.clone(), |(path, _)| path);
    let home = canonical_home.as_path();
    let table = AllowedTable::embedded();
    let inputs = VerifyInputs {
        table: &table,
        home,
        config_roots,
    };
    // The tool's own directories come from this machine now, never from the log (review 2 N6).
    let extras = VerifyExtras {
        own_dirs: dunnage_adapters::own_dirs(&dirs.state, &dirs.cache, &dirs.config),
        cargo_home: crate::wiring::dirs::cargo_home_env(),
        plugin_roots: plugin_roots(dirs, home),
    };
    let report = match verify_file_with(log, &inputs, &extras) {
        Ok(r) => r,
        Err(e) => {
            let text = format!(
                "error: cannot read the audit log {}: {}. Check that the file exists and is readable, or pass --log PATH.\n",
                log.display(),
                e.reason()
            );
            let stdout = if json {
                to_text(&json!({
                    "schema_version": SCHEMA_VERSION,
                    "mode": "audit-verify",
                    "exit_code": 74,
                    "errors": [{"code": "audit_unreadable", "path": log.to_string_lossy(), "message": text.trim_end()}],
                }))
            } else {
                String::new()
            };
            return AuditRun {
                code: 74,
                stdout,
                stderr: text,
            };
        }
    };
    let code = report.exit_code();
    if json {
        return AuditRun {
            code,
            stdout: document(&report, code),
            stderr: String::new(),
        };
    }
    let mut out = String::new();
    for v in &report.violations {
        let _ = writeln!(out, "run {} {} {}: {}", v.run_id, v.kind, v.path, v.reason);
    }
    for r in &report.unfinished {
        let _ = writeln!(
            out,
            "run {r} unfinished: it has no run_end (killed or power loss)"
        );
    }
    for w in &report.warnings {
        let _ = writeln!(out, "warning: {w}");
    }
    for n in &report.notes {
        let _ = writeln!(out, "note: {n}");
    }
    out.push_str(&report.summary_line());
    out.push('\n');
    AuditRun {
        code,
        stdout: out,
        stderr: String::new(),
    }
}

/// The exact roots of the plugin files that load now, judged by the same loader a run uses.
fn plugin_roots(dirs: &dunnage_core::Dirs, home: &Path) -> Vec<PathBuf> {
    use dunnage_adapters::plugin::{kinds_dir, load_dir, LoadCtx};
    let own = dunnage_adapters::own_dirs(&dirs.state, &dirs.cache, &dirs.config);
    let ids: Vec<&str> = dunnage_core::SelectorId::ALL
        .iter()
        .map(|s| s.id())
        .collect();
    let builtin: Vec<PathBuf> = dunnage_core::roots::CACHE_PATHS
        .iter()
        .map(|p| home.join(p))
        .collect();
    let euid = rustix::process::geteuid().as_raw();
    load_dir(
        &kinds_dir(&dirs.config),
        &LoadCtx {
            home,
            euid,
            reserved_ids: &ids,
            own_dirs: &own,
            builtin_roots: &builtin,
        },
    )
    .kinds
    .into_iter()
    .flat_map(|k| k.roots)
    .collect()
}
