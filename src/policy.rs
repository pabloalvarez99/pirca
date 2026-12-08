//! Turns the user's settings into the view of the machine a command gets.
//!
//! This is the only module that knows which host directories are system directories, where
//! toolchains live and which paths hold secrets. `jail` only executes the mount table built here.

use crate::jail::Mount;
use std::fs;
use std::path::Path;

/// Top-level directories that hold the operating system. They are visible read-only. Anything
/// else at the top level of the host, `/home` and `/root` included, does not exist in the jail.
const SYSTEM_DIRS: &[&str] = &["usr", "bin", "sbin", "lib", "lib32", "lib64", "libx32", "etc", "opt", "nix", "gnu", "snap"];

/// The part of the view that is the same for every command: the operating system read-only,
/// fresh `/proc`, `/sys` and `/dev`, and an empty `/run`.
pub fn system_mounts() -> Vec<Mount> {
    let mut mounts = Vec::new();
    for name in SYSTEM_DIRS {
        let path = Path::new("/").join(name);
        match fs::symlink_metadata(&path) {
            // Merged-usr systems have `/bin -> usr/bin` and friends. The links are recreated.
            Ok(meta) if meta.file_type().is_symlink() => {
                if let Ok(points_to) = fs::read_link(&path) {
                    mounts.push(Mount::Symlink { target: path, points_to });
                }
            }
            Ok(meta) if meta.is_dir() => mounts.push(Mount::Bind { source: path.clone(), target: path, writable: false }),
            _ => {}
        }
    }
    mounts.push(Mount::Proc);
    mounts.push(Mount::Sys);
    mounts.push(Mount::Dev { shm_mb: 1024 });
    mounts.push(Mount::Tmpfs { target: "/run".into(), size_mb: 64, mode: 0o755 });
    mounts.push(Mount::Symlink { target: "/var/run".into(), points_to: "/run".into() });
    mounts
}
