//! `watch.json` in the state directory: what `dunnage watch` remembers between timer runs so it cannot thrash
//! (when it last applied, and whether it is armed). Three small facts, written only after an apply or a
//! re-arm; a healthy disk never creates the file.
//!
//! A file that cannot be read or parsed is the default state (armed, never applied), and the caller is told:
//! the worst case is one extra apply of the safe kinds, which is idempotent.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::state::{chown_fd_if, open_nofollow, Owner};

pub const WATCH_SCHEMA: u32 = 1;
const FILE: &str = "watch.json";
const TMP: &str = "watch.json.tmp";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchState {
    pub schema: u32,
    /// True until a run applies; set again once usage has fallen below the re-arm mark.
    pub armed: bool,
    /// Unix seconds of the last apply, 0 when there has been none.
    pub last_action: i64,
    /// The highest used percent seen by that apply, after it ran.
    pub last_used_pct: u8,
}

impl Default for WatchState {
    fn default() -> WatchState {
        WatchState {
            schema: WATCH_SCHEMA,
            armed: true,
            last_action: 0,
            last_used_pct: 0,
        }
    }
}

/// What reading `watch.json` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateRead {
    Found(WatchState),
    Missing,
    /// The file exists but could not be used (the text says why); treated as the default state.
    Unusable(String),
}

impl StateRead {
    pub fn state(&self) -> WatchState {
        match self {
            StateRead::Found(s) => *s,
            StateRead::Missing | StateRead::Unusable(_) => WatchState::default(),
        }
    }
}

pub fn read(dir: &Path) -> StateRead {
    let path = dir.join(FILE);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return StateRead::Missing,
        Err(e) => return StateRead::Unusable(e.to_string()),
        Ok(m) if !m.file_type().is_file() => {
            return StateRead::Unusable("not a regular file".into())
        }
        Ok(_) => {}
    }
    match fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<WatchState>(&text) {
            Ok(s) if s.schema == WATCH_SCHEMA => StateRead::Found(s),
            Ok(s) => StateRead::Unusable(format!("unknown schema {}", s.schema)),
            Err(e) => StateRead::Unusable(e.to_string()),
        },
        Err(e) => StateRead::Unusable(e.to_string()),
    }
}

/// Writes `state` through a temporary file and a rename, so a reader never sees half of it. The file is 0600
/// and, under sudo, owned by the invoking user like every other state file.
pub fn write(dir: &Path, owner: Option<Owner>, state: &WatchState) -> io::Result<()> {
    let mut text = serde_json::to_string(state).map_err(io::Error::other)?;
    text.push('\n');
    let tmp = dir.join(TMP);
    let mut f = open_nofollow(
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600),
        &tmp,
    )?;
    chown_fd_if(owner, &f);
    f.write_all(text.as_bytes())?;
    f.flush()?;
    fs::rename(&tmp, dir.join(FILE))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_missing_file_is_the_armed_default() {
        let d = tempfile::tempdir().unwrap();
        let r = read(d.path());
        assert_eq!(r, StateRead::Missing);
        assert_eq!(r.state(), WatchState::default());
        assert!(r.state().armed);
    }

    #[test]
    fn what_is_written_is_read_back() {
        let d = tempfile::tempdir().unwrap();
        let s = WatchState {
            armed: false,
            last_action: 1_800_000_000,
            last_used_pct: 83,
            ..WatchState::default()
        };
        write(d.path(), None, &s).unwrap();
        assert_eq!(read(d.path()), StateRead::Found(s));
        assert!(
            !d.path().join(TMP).exists(),
            "the temporary file is renamed away"
        );
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &fs::metadata(d.path().join(FILE)).unwrap().permissions(),
        );
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn garbage_a_future_schema_and_a_symlink_are_unusable_not_trusted() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join(FILE), "{not json").unwrap();
        assert!(matches!(read(d.path()), StateRead::Unusable(_)));
        fs::write(
            d.path().join(FILE),
            r#"{"schema":9,"armed":false,"last_action":1,"last_used_pct":1}"#,
        )
        .unwrap();
        assert!(matches!(read(d.path()), StateRead::Unusable(m) if m.contains("schema")));
        fs::remove_file(d.path().join(FILE)).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", d.path().join(FILE)).unwrap();
        assert!(matches!(read(d.path()), StateRead::Unusable(_)));
        assert!(
            write(d.path(), None, &WatchState::default()).is_ok(),
            "the tmp+rename replaces the link, never writes through it"
        );
        assert_eq!(read(d.path()), StateRead::Found(WatchState::default()));
    }
}
