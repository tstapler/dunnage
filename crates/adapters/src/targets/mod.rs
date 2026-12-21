//! Per-kind adapters. Each story adds its module here.

pub mod btrfs_balance;
pub mod btrfs_report;
pub mod btrfs_trim;
pub mod build_dir;
pub mod cache;
pub mod cache_busy;
pub mod cache_cmd;
pub mod cargo_home;
pub mod cargo_parts;
pub mod docker_common;
pub mod docker_images;
pub mod docker_unused_images;
pub mod docker_volumes;
pub mod explorer_selection;
pub mod fixture_kind;
pub mod symlink_note;
pub mod worktree;
pub mod worktree_discover;
pub mod worktree_probe;
