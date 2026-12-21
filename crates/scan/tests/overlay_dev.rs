#![allow(clippy::unwrap_used, clippy::expect_used, non_snake_case)]
//! On overlayfs a directory and the regular files inside it can report different `st_dev` values (measured on
//! a dev-workspace root: directories 50, files 51), so `du -x` skips those files and undercounts. The walker
//! must compare `st_dev` for directories only. Opportunistic: the check is only meaningful on a host where
//! such a directory exists, and it says so when it does not.

use dunnage_scan::index::{Backend, CollectRequest};
use dunnage_scan::walker::WalkerBackend;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// A directory under `base` (depth-limited) holding a regular file whose device differs from the directory's.
fn dir_with_foreign_dev_file(base: &Path, depth: u32) -> Option<PathBuf> {
    let dev = fs::symlink_metadata(base).ok()?.dev();
    let mut subdirs = Vec::new();
    for e in fs::read_dir(base).ok()?.flatten() {
        let m = e.metadata().ok()?;
        if m.is_file() && m.dev() != dev {
            return Some(base.to_path_buf());
        }
        if m.is_dir() && depth > 0 && m.dev() == dev {
            subdirs.push(e.path());
        }
    }
    subdirs
        .into_iter()
        .find_map(|d| dir_with_foreign_dev_file(&d, depth - 1))
}

fn direct_file_bytes(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(std::fs::Metadata::is_file)
        .map(|m| m.len())
        .sum()
}

#[test]
fn walker_should_count_files_whose_device_differs_from_their_directory_When_the_host_has_them() {
    let candidates = ["/usr/lib", "/usr/share", "/etc", "/var/lib"];
    let Some(dir) = candidates
        .iter()
        .find_map(|c| dir_with_foreign_dev_file(Path::new(c), 2))
    else {
        eprintln!("skipped: no directory here has a file on another st_dev (not an overlay host)");
        return;
    };
    let got = WalkerBackend::default()
        .collect(&CollectRequest {
            roots: std::slice::from_ref(&dir),
            cross_fs: false,
            deadline: None,
            threads: 2,
        })
        .unwrap();
    let (_, info) = got
        .dirs
        .iter()
        .find(|(p, _)| *p == dir)
        .expect("the root directory");
    assert!(
        info.stats.size_bytes >= direct_file_bytes(&dir),
        "{}: walker saw {} bytes, its own files total {}",
        dir.display(),
        info.stats.size_bytes,
        direct_file_bytes(&dir)
    );
    assert!(info.stats.files > 0);
}
