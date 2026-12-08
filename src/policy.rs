//! Turns the user's settings into the view of the machine a command gets.
//!
//! This is the only module that knows which host directories are system directories, where
//! toolchains live and which files hold secrets. `jail` only executes the mount table built here.
//!
//! The view, from the outside in:
//!
//! ```text
//! /usr /etc /opt ...     the operating system, read-only
//! /proc /sys /dev /run   fresh and private
//! /tmp                   a directory private to the head the command runs on
//! $HOME                  a directory private to the workspace: the real home does not exist
//! $HOME/.cargo ...       toolchains, readable; writes land in the workspace, kept per head
//! the root directory     the real files, readable; writes land in the step's layer
//! ```

use crate::error::{Context, Error, Kind, Result};
use crate::jail::{Limits, Mount, Network, Spec};
use std::fs;
use std::path::{Path, PathBuf};

/// What a workspace allows, fixed when it opens and recorded in its journal.
#[derive(Clone, Debug, PartialEq)]
pub struct Policy {
    pub network: Network,
    /// The caller's home directory. Commands see a private directory at this path.
    pub home: String,
    /// Toolchain directories under the home: readable, with writes kept in the workspace.
    pub shadowed: Vec<String>,
    /// Extra host paths that are visible and cannot be written.
    pub read_only: Vec<String>,
    /// Host paths that are visible and written for real, outside the transaction.
    pub shared: Vec<String>,
    /// Paths that are hidden even though something above would show them.
    pub masked: Vec<String>,
}

/// What the user asked for on the command line when opening a workspace.
#[derive(Clone, Debug, Default)]
pub struct Request {
    pub host_network: bool,
    pub read_only: Vec<PathBuf>,
    pub shared: Vec<PathBuf>,
    pub masked: Vec<PathBuf>,
    /// `NAME` passes the variable through, `NAME=VALUE` sets it.
    pub env: Vec<String>,
}

impl Request {
    pub fn is_default(&self) -> bool {
        !self.host_network
            && self.read_only.is_empty()
            && self.shared.is_empty()
            && self.masked.is_empty()
            && self.env.is_empty()
    }
}

/// Top-level directories that hold the operating system. They are visible read-only. Anything
/// else at the top level of the host, `/home` and `/root` included, does not exist in the jail.
const SYSTEM_DIRS: &[&str] = &[
    "usr", "bin", "sbin", "lib", "lib32", "lib64", "libx32", "etc", "opt", "nix", "gnu", "snap",
];

/// Directories under the home that hold compilers, interpreters and their package caches.
/// Tools expect to write to them, so each gets an overlay of its own: reads come from the real
/// directory, writes stay in the workspace.
const TOOLCHAINS: &[&str] = &[
    ".cargo",
    ".rustup",
    ".local/bin",
    ".local/share/mise",
    ".local/share/pnpm",
    ".local/share/uv",
    ".nvm",
    ".npm",
    ".pyenv",
    ".rbenv",
    ".bun",
    ".deno",
    ".volta",
    ".sdkman",
    ".ghcup",
    ".asdf",
    ".nix-profile",
    ".m2",
    ".gradle",
    "go",
];

/// Files inside toolchain directories that hold credentials. They are hidden.
const TOOLCHAIN_SECRETS: &[&str] = &[
    ".cargo/credentials.toml",
    ".cargo/credentials",
    ".m2/settings.xml",
    ".m2/settings-security.xml",
    ".gradle/gradle.properties",
];

/// Variables copied from the caller's environment. Everything else is dropped, so tokens and
/// keys in the caller's environment do not reach the command unless `--env` names them.
const PASSED_ENV: &[&str] = &[
    "PATH",
    "LANG",
    "LANGUAGE",
    "TZ",
    "USER",
    "LOGNAME",
    "SHELL",
    "COLORTERM",
    "NO_COLOR",
    "EDITOR",
    "PAGER",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "GOPATH",
    "GOROOT",
    "GOBIN",
    "JAVA_HOME",
    "NVM_DIR",
    "PYENV_ROOT",
    "PNPM_HOME",
    "BUN_INSTALL",
    "DENO_INSTALL",
    "VOLTA_HOME",
    "MISE_DATA_DIR",
];

fn text(path: &Path) -> Result<String> {
    path.to_str().map(str::to_string).ok_or_else(|| {
        Error::new(
            Kind::Refused,
            format!(
                "{} is not valid UTF-8, and pirca records paths as text",
                path.display()
            ),
        )
    })
}

fn resolve_existing(path: &Path, flag: &str) -> Result<String> {
    let resolved = path
        .canonicalize()
        .context(|| format!("{flag} {}", path.display()))?;
    part_of_the_machine(text(&resolved)?, flag)
}

/// A path that a flag names has to be a part of the machine. The top of it would lie over the
/// view itself: over the fresh `/proc`, the private home and the layers of the root directory.
fn part_of_the_machine(path: String, flag: &str) -> Result<String> {
    if path == "/" {
        return Err(Error::new(
            Kind::Refused,
            format!("{flag} /: the top of the machine cannot be part of a view, because it would cover the view itself. Name the directories the commands need."),
        ));
    }
    Ok(path)
}

/// Decides the policy and the starting environment of a new workspace on `root`.
pub fn resolve(root: &Path, request: &Request) -> Result<(Policy, Vec<(String, String)>)> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .and_then(|home| home.canonicalize().ok())
        .unwrap_or_else(|| PathBuf::from("/nonexistent"));
    if root == Path::new("/") {
        return Err(Error::new(Kind::Refused, "the root directory of the machine cannot be a workspace. Run pirca inside a project directory."));
    }
    if home.starts_with(root) {
        return Err(Error::new(
            Kind::Refused,
            format!("{} contains your home directory, so every secret in it would be readable inside the jail. Run pirca inside a project directory, or pass --root.", root.display()),
        ));
    }

    let mut shadowed = Vec::new();
    for name in TOOLCHAINS {
        let path = home.join(name);
        let overlaps_root = path.starts_with(root) || root.starts_with(&path);
        if fs::symlink_metadata(&path).is_ok() && !overlaps_root {
            shadowed.push(text(&path)?);
        }
    }
    let policy = Policy {
        network: if request.host_network {
            Network::Host
        } else {
            Network::Isolated
        },
        home: text(&home)?,
        shadowed,
        read_only: request
            .read_only
            .iter()
            .map(|path| resolve_existing(path, "--ro"))
            .collect::<Result<_>>()?,
        shared: request
            .shared
            .iter()
            .map(|path| resolve_existing(path, "--share"))
            .collect::<Result<_>>()?,
        // A path to hide does not have to exist yet, and must name the link itself, not its target.
        masked: request
            .masked
            .iter()
            .map(|path| {
                std::path::absolute(path)
                    .context(|| format!("--mask {}", path.display()))
                    .and_then(|path| text(&path))
                    .and_then(|path| part_of_the_machine(path, "--mask"))
            })
            .collect::<Result<_>>()?,
    };

    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(name, _)| PASSED_ENV.contains(&name.as_str()) || name.starts_with("LC_"))
        .collect();
    for item in &request.env {
        let (name, value) = match item.split_once('=') {
            Some((name, value)) => (name.to_string(), value.to_string()),
            None => (
                item.clone(),
                std::env::var(item).map_err(|_| {
                    Error::new(
                        Kind::Usage,
                        format!("--env {item}: the variable is not set"),
                    )
                })?,
            ),
        };
        if name.is_empty() || name.contains('\0') || value.contains('\0') {
            return Err(Error::new(
                Kind::Usage,
                format!("--env {item}: not a valid variable"),
            ));
        }
        env.retain(|(existing, _)| *existing != name);
        env.push((name, value));
    }
    env.retain(|(name, _)| name != "HOME" && name != "PIRCA");
    env.push(("HOME".into(), policy.home.clone()));
    env.push(("PIRCA".into(), "1".into()));
    if !env.iter().any(|(name, _)| name == "PATH") {
        env.push(("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()));
    }
    env.sort();
    Ok((policy, env))
}

/// Whether a workspace that is already open, with this policy and this starting environment,
/// gives everything `request` asks for. Its policy was fixed when it opened, so it cannot be
/// given more. A request for what it already has is met.
pub fn covers(
    policy: &Policy,
    env: &[(String, String)],
    root: &Path,
    request: &Request,
) -> Result<bool> {
    if request.is_default() {
        return Ok(true);
    }
    let (asked, asked_env) = resolve(root, request)?;
    let has = |held: &[String], wanted: &[String]| wanted.iter().all(|path| held.contains(path));
    let value = |env: &[(String, String)], name: &str| {
        env.iter()
            .find(|(held, _)| held == name)
            .map(|(_, value)| value.clone())
    };
    let same_variables = request
        .env
        .iter()
        .map(|item| item.split_once('=').map_or(item.as_str(), |(name, _)| name))
        .all(|name| value(&asked_env, name) == value(env, name));
    Ok(
        (asked.network == Network::Isolated || policy.network == Network::Host)
            && has(&policy.read_only, &asked.read_only)
            && has(&policy.shared, &asked.shared)
            && has(&policy.masked, &asked.masked)
            && same_variables,
    )
}

/// The host directories a step needs, all owned by the workspace except `root`.
pub struct Dirs<'a> {
    pub root: &'a Path,
    pub layers: &'a Path,
    /// What stands for the layers that are older than the ones a step's chain names, when
    /// the state has more layers than one mount is given.
    pub squash: Option<&'a Path>,
    pub home: &'a Path,
    pub tmp: &'a Path,
}

/// A writable view needs a place for its writes. The policy asks for one by role, and the
/// caller decides where it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scratch {
    /// For the root. It must be empty, because what a step writes there becomes its layer.
    Root,
    /// For the toolchain directory with this position in [`Policy::shadowed`]. It keeps its
    /// contents from step to step.
    Toolchain(usize),
}

/// The part of the view that is the same for every command: the operating system read-only,
/// fresh `/proc`, `/sys` and `/dev`, and an empty `/run`.
fn system_mounts(mounts: &mut Vec<Mount>) {
    for name in SYSTEM_DIRS {
        let path = Path::new("/").join(name);
        match fs::symlink_metadata(&path) {
            // Merged-usr systems have `/bin -> usr/bin` and friends. The links are recreated.
            Ok(meta) if meta.file_type().is_symlink() => {
                if let Ok(points_to) = fs::read_link(&path) {
                    mounts.push(Mount::Symlink {
                        target: path,
                        points_to,
                    });
                }
            }
            Ok(meta) if meta.is_dir() => mounts.push(Mount::Bind {
                source: path.clone(),
                target: path,
                writable: false,
            }),
            _ => {}
        }
    }
    mounts.push(Mount::Proc);
    mounts.push(Mount::Sys);
    mounts.push(Mount::Dev { shm_mb: 1024 });
    mounts.push(Mount::Tmpfs {
        target: "/run".into(),
        size_mb: 64,
        mode: 0o755,
    });
    mounts.push(Mount::Symlink {
        target: "/var/run".into(),
        points_to: "/run".into(),
    });
}

/// Builds the view for one step. `chain` names the layers of the state it starts from, newest
/// first. `scratch` hands out the directory each writable view writes into.
pub fn spec(
    policy: &Policy,
    dirs: &Dirs,
    chain: &[String],
    scratch: &mut dyn FnMut(Scratch) -> Result<PathBuf>,
) -> Result<Spec> {
    let mut mounts = Vec::new();
    system_mounts(&mut mounts);
    let home = Path::new(&policy.home);

    // With the host's network, name resolution has to work. On systemd machines the resolver
    // configuration is a link into /run, which the jail replaces.
    if policy.network == Network::Host {
        if let Ok(resolved) = Path::new("/etc/resolv.conf").canonicalize() {
            if !resolved.starts_with("/etc") {
                mounts.push(Mount::Bind {
                    source: resolved.clone(),
                    target: resolved,
                    writable: false,
                });
            }
        }
    }

    // Everything below is placed by path, and one path can lie inside another: the root is
    // usually inside the home. Sorting by depth mounts each container before its contents.
    let mut placed = vec![
        Mount::Bind {
            source: dirs.home.to_path_buf(),
            target: home.to_path_buf(),
            writable: true,
        },
        Mount::Bind {
            source: dirs.tmp.to_path_buf(),
            target: "/tmp".into(),
            writable: true,
        },
        Mount::Bind {
            source: dirs.tmp.to_path_buf(),
            target: "/var/tmp".into(),
            writable: true,
        },
    ];
    for (index, listed) in policy.shadowed.iter().map(PathBuf::from).enumerate() {
        // A toolchain directory can be a link to another disk. The link is recreated, and the
        // directory it leads to is what gets the overlay.
        let Ok(real) = listed.canonicalize() else {
            continue;
        };
        if real != listed {
            placed.push(Mount::Symlink {
                target: listed,
                points_to: real.clone(),
            });
        }
        if !real.is_dir() || real.starts_with(dirs.root) || dirs.root.starts_with(&real) {
            continue;
        }
        placed.push(Mount::Overlay {
            target: real.clone(),
            base: real,
            lower_dir: dirs.layers.to_path_buf(),
            lower_names: Vec::new(),
            squash: None,
            scratch: scratch(Scratch::Toolchain(index))?,
        });
    }
    for path in &policy.read_only {
        placed.push(Mount::Bind {
            source: path.into(),
            target: path.into(),
            writable: false,
        });
    }
    for path in &policy.shared {
        placed.push(Mount::Bind {
            source: path.into(),
            target: path.into(),
            writable: true,
        });
    }
    placed.push(Mount::Overlay {
        target: dirs.root.to_path_buf(),
        base: dirs.root.to_path_buf(),
        lower_dir: dirs.layers.to_path_buf(),
        lower_names: chain.to_vec(),
        squash: dirs.squash.map(Path::to_path_buf),
        scratch: scratch(Scratch::Root)?,
    });
    placed.sort_by_key(|mount| {
        mount
            .target()
            .map_or(0, |target| target.components().count())
    });
    mounts.extend(placed);

    for secret in TOOLCHAIN_SECRETS {
        mounts.push(Mount::Mask {
            target: home.join(secret),
        });
    }
    for path in &policy.masked {
        mounts.push(Mount::Mask {
            target: path.into(),
        });
    }
    Ok(Spec {
        mounts,
        network: policy.network,
        hostname: "pirca".into(),
        limits: Limits { processes: 8192 },
    })
}

/// Reads the name and email from the user's git configuration, so that commits made inside the
/// jail are attributed without exposing the rest of the file, which can hold tokens.
pub fn git_identity(home: &Path) -> Option<String> {
    let config = fs::read_to_string(home.join(".gitconfig"))
        .or_else(|_| fs::read_to_string(home.join(".config/git/config")))
        .ok()?;
    let mut in_user = false;
    let mut lines = Vec::new();
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            in_user = line.eq_ignore_ascii_case("[user]");
            continue;
        }
        let key = line
            .split('=')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if in_user && (key == "name" || key == "email") {
            lines.push(format!("\t{line}"));
        }
    }
    (!lines.is_empty()).then(|| format!("[user]\n{}\n", lines.join("\n")))
}

/// One line per mount, for `pirca policy`.
pub fn describe(policy: &Policy, root: &Path) -> Vec<String> {
    let mut lines = vec![
        format!(
            "network      {}",
            if policy.network == Network::Host {
                "the host's network"
            } else {
                "none (loopback only)"
            }
        ),
        "system       /usr /etc /opt and friends, read-only".to_string(),
        format!("home         {} is a private, empty directory", policy.home),
        "tmp          /tmp is private to the workspace".to_string(),
        format!(
            "root         {} is readable; writes go to the step's layer",
            root.display()
        ),
    ];
    for path in &policy.shadowed {
        lines.push(format!(
            "toolchain    {path} is readable; writes stay in the workspace"
        ));
    }
    for path in &policy.read_only {
        lines.push(format!("read-only    {path}"));
    }
    for path in &policy.shared {
        lines.push(format!(
            "shared       {path} is written for real, outside the transaction"
        ));
    }
    for path in &policy.masked {
        lines.push(format!("masked       {path}"));
    }
    lines
}
