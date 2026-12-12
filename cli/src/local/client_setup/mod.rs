//! `setup apply | status | remove | env` — writing each package manager's
//! user-level configuration from the server's registry list (RFC 0038).
//!
//! One function, [`plan`], decides everything; the verbs only print or write
//! what it returns. The invariant the module keeps: **nothing outside a marker
//! pair is ever modified** — not even the exact lines `apply` would write,
//! found bare ([`find_run`]): they read as up to date and stay the user's.
//! [`splice`]
//! and [`unsplice`] are the only code that edits a file's content, they copy
//! the bytes around the managed span untouched, and the start marker records
//! the one byte (`nl`) a splice had to add — so `apply` then `remove` gives
//! back the original file, byte for byte.
//!
//! There is no state file: the marker line carries the registries the block
//! was written for (`type:name`, the picks a later run keeps), whether `apply`
//! created the file, Maven's `mirror-of`, and a hash of the body (`sum`) that
//! tells a block someone edited from one that is only stale.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;

use crate::api::registry::RegistryInfo;
use crate::local::suggest::{mise_settings_for, push_replacement};
use batlehub_core::services::mise_wire::{
    self, is_plain_http_url, select, url_host, Mode, WireRegistry,
};

pub mod git;
mod languages;
mod os_repos;
mod shell_mise;
use languages::{
    cargo_conflict, composer_body, condarc_conflict, gemrc_conflict, go_conflict, npmrc_conflict,
    nuget_conflict, pip_conflict, uv_conflict, yarnrc_conflict,
};
use os_repos::{nix_body, nix_conflict};
use shell_mise::{
    ansible_conflict, env_sh_conflict, mise_conflict, terraformrc_body, terraformrc_conflict,
};

// ── Clients ───────────────────────────────────────────────────────────────────

/// The clients of RFC 0038 §4.2, as `--only` / `--skip` take them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ClientId {
    Cargo,
    Npm,
    Pnpm,
    Bun,
    Yarn,
    Pip,
    Uv,
    Go,
    Maven,
    Mise,
    Rustup,
    Node,
    Conda,
    Composer,
    Gem,
    Nuget,
    Terraform,
    Galaxy,
    Helm,
    Nix,
    Sdkman,
    /// The print arms (RFC 0040 §4.7): their files are root's or a
    /// cluster's, so setup only renders the snippet.
    Apt,
    Dnf,
    Pacman,
    Apk,
    Devfile,
    /// `~/.gitconfig`'s `insteadOf` rules (RFC 0056 §4.1); also an env
    /// client, through `setup env --only git`.
    Git,
}

impl ClientId {
    pub const ALL: [ClientId; 27] = [
        ClientId::Cargo,
        ClientId::Npm,
        ClientId::Pnpm,
        ClientId::Bun,
        ClientId::Yarn,
        ClientId::Pip,
        ClientId::Uv,
        ClientId::Go,
        ClientId::Maven,
        ClientId::Mise,
        ClientId::Rustup,
        ClientId::Node,
        ClientId::Conda,
        ClientId::Composer,
        ClientId::Gem,
        ClientId::Nuget,
        ClientId::Terraform,
        ClientId::Galaxy,
        ClientId::Helm,
        ClientId::Nix,
        ClientId::Sdkman,
        ClientId::Apt,
        ClientId::Dnf,
        ClientId::Pacman,
        ClientId::Apk,
        ClientId::Devfile,
        ClientId::Git,
    ];

    /// The clients configured only through their environment (`env.sh`).
    pub const ENV_ONLY: [ClientId; 3] = [ClientId::Rustup, ClientId::Node, ClientId::Sdkman];

    pub fn as_str(self) -> &'static str {
        match self {
            ClientId::Cargo => "cargo",
            ClientId::Npm => "npm",
            ClientId::Pnpm => "pnpm",
            ClientId::Bun => "bun",
            ClientId::Yarn => "yarn",
            ClientId::Pip => "pip",
            ClientId::Uv => "uv",
            ClientId::Go => "go",
            ClientId::Maven => "maven",
            ClientId::Mise => "mise",
            ClientId::Rustup => "rustup",
            ClientId::Node => "node",
            ClientId::Conda => "conda",
            ClientId::Composer => "composer",
            ClientId::Gem => "gem",
            ClientId::Nuget => "nuget",
            ClientId::Terraform => "terraform",
            ClientId::Galaxy => "galaxy",
            ClientId::Helm => "helm",
            ClientId::Nix => "nix",
            ClientId::Sdkman => "sdkman",
            ClientId::Apt => "apt",
            ClientId::Dnf => "dnf",
            ClientId::Pacman => "pacman",
            ClientId::Apk => "apk",
            ClientId::Devfile => "devfile",
            ClientId::Git => "git",
        }
    }

    /// The executables whose presence on `PATH` means the client is installed.
    /// `node` has none: `NODEJS_ORG_MIRROR` is read by nvm, fnm, n and
    /// node-gyp, any of which may be installed later. `sdk` is a shell
    /// function, found by its init script instead ([`Env::from_process`]);
    /// `devfile` names a cluster's configuration, printed whatever is
    /// installed.
    fn binaries(self) -> &'static [&'static str] {
        match self {
            ClientId::Cargo => &["cargo"],
            ClientId::Npm => &["npm"],
            ClientId::Pnpm => &["pnpm"],
            ClientId::Bun => &["bun"],
            ClientId::Yarn => &["yarn"],
            ClientId::Pip => &["pip", "pip3"],
            ClientId::Uv => &["uv"],
            ClientId::Go => &["go"],
            ClientId::Maven => &["mvn"],
            ClientId::Mise => &["mise"],
            ClientId::Rustup => &["rustup"],
            ClientId::Conda => &["conda", "mamba", "micromamba"],
            ClientId::Composer => &["composer"],
            ClientId::Gem => &["gem"],
            ClientId::Nuget => &["dotnet", "nuget"],
            ClientId::Terraform => &["terraform", "tofu"],
            ClientId::Galaxy => &["ansible-galaxy"],
            ClientId::Helm => &["helm"],
            ClientId::Nix => &["nix"],
            ClientId::Apt => &["apt-get"],
            ClientId::Dnf => &["dnf", "yum"],
            ClientId::Pacman => &["pacman"],
            ClientId::Apk => &["apk"],
            ClientId::Git => &["git"],
            ClientId::Node | ClientId::Sdkman | ClientId::Devfile => &[],
        }
    }
}

/// Whether `--only` / `--skip` let a verb touch a file shared by `clients`:
/// one of them is selected and **none** is skipped — `--skip npm` must leave
/// `~/.npmrc` alone even though pnpm reads it too.
fn touches(only: &[ClientId], skip: &[ClientId], clients: &[ClientId]) -> bool {
    clients.iter().any(|c| only.is_empty() || only.contains(c))
        && !clients.iter().any(|c| skip.contains(c))
}

// ── The machine ───────────────────────────────────────────────────────────────

/// Everything [`plan`] reads that is not a file: built from the process by
/// [`Env::from_process`], and by hand in tests so they run against a temp dir.
#[derive(Debug, Clone, Default)]
pub struct Env {
    pub home: PathBuf,
    /// `$XDG_CONFIG_HOME`, else `~/.config`.
    pub config_dir: PathBuf,
    /// `$CARGO_HOME`, else `~/.cargo`.
    pub cargo_home: PathBuf,
    /// The file `go env -w` writes (see [`go_env_path`]); `None` for
    /// `GOENV=off`.
    pub goenv: Option<PathBuf>,
    /// The directory pip reads its user `pip.conf` from (see [`pip_dir`]).
    pub pip_dir: PathBuf,
    /// Basename of `$SHELL`.
    pub shell: Option<String>,
    /// The process environment, for the overrides of RFC 0038 §4.3.
    pub vars: BTreeMap<String, String>,
    pub installed: BTreeSet<ClientId>,
    /// The clients counted in `installed` only because a mise config declares
    /// one of their tools (RFC 0053 §4.2 rules 5 to 9), with those tools.
    pub declared: BTreeMap<ClientId, Vec<String>>,
    /// Major version of `yarn`, when it is installed: 1 reads `.npmrc`,
    /// 2 and later only `.yarnrc.yml`.
    pub yarn_major: Option<u32>,
}

impl Env {
    /// `probe_yarn: false` skips `yarn --version` and treats yarn as absent:
    /// `setup env` runs at every shell start and plans no yarn target.
    pub fn from_process(probe_yarn: bool) -> Result<Self> {
        // Phase 1 knows the Unix file layout only (RFC 0038 §11, resolved 4):
        // on Windows every path below would be the wrong file.
        if cfg!(not(unix)) {
            bail!(
                "setup apply/status/remove/env support Linux and macOS only; \
                 use `setup detect` for the snippets on Windows"
            );
        }
        let home =
            dirs::home_dir().ok_or_else(|| anyhow!("cannot determine the home directory"))?;
        // `std::env::vars` panics on a variable that is not UTF-8; such a
        // variable names nothing read here, so it is skipped instead.
        let vars: BTreeMap<String, String> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        let non_empty = |k: &str| vars.get(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        // A relative XDG_CONFIG_HOME is invalid (the XDG spec says to ignore
        // it): taken as is, the rc block would source an env.sh relative to
        // whatever directory a shell starts in.
        let config_dir =
            absolute_var(&vars, "XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        let cargo_home = non_empty("CARGO_HOME").unwrap_or_else(|| home.join(".cargo"));
        let path_var = vars.get("PATH").cloned().unwrap_or_default();

        let mut installed: BTreeSet<ClientId> = ClientId::ALL
            .into_iter()
            .filter(|c| c.binaries().iter().any(|b| on_path(b, &path_var)))
            .collect();
        installed.insert(ClientId::Node);
        let sdkman = absolute_var(&vars, "SDKMAN_DIR").unwrap_or_else(|| home.join(".sdkman"));
        if sdkman.join("bin/sdkman-init.sh").is_file() {
            installed.insert(ClientId::Sdkman);
        }

        // corepack's shim prompts to download yarn, or fetches it, on first
        // call: in a hook that is a hang. A yarn that cannot say its version
        // without the network is treated as absent.
        let yarn_major = if probe_yarn && installed.contains(&ClientId::Yarn) {
            let mut cmd = Command::new("yarn");
            cmd.arg("--version")
                .current_dir(&home)
                .env("COREPACK_ENABLE_DOWNLOAD_PROMPT", "0")
                .env("COREPACK_ENABLE_NETWORK", "0");
            output_within(&mut cmd, Duration::from_secs(2))
                .and_then(|v| v.trim().split('.').next()?.parse().ok())
        } else {
            None
        };
        if yarn_major.is_none() {
            installed.remove(&ClientId::Yarn);
        }

        // Tools mise is about to install, before they are on `PATH`. yarn is
        // never one: its target depends on a version only `yarn` can say.
        let global_dir =
            absolute_var(&vars, "MISE_CONFIG_DIR").unwrap_or_else(|| config_dir.join("mise"));
        let declared: BTreeMap<ClientId, Vec<String>> =
            crate::local::mise_tools::declared(&crate::local::mise_tools::Sources {
                home: &home,
                global_dir,
                global_file: absolute_var(&vars, "MISE_GLOBAL_CONFIG_FILE"),
                system_dir: absolute_var(&vars, "MISE_SYSTEM_CONFIG_DIR")
                    .unwrap_or_else(|| PathBuf::from("/etc/mise")),
                cwd: std::env::current_dir().ok(),
            })
            .into_iter()
            .filter(|(c, _)| !installed.contains(c))
            .collect();
        installed.extend(declared.keys().copied());

        Ok(Self {
            pip_dir: pip_dir(&home, &config_dir),
            goenv: go_env_path(&home, &config_dir, &vars),
            shell: vars
                .get("SHELL")
                .filter(|s| !s.is_empty())
                .cloned()
                .or_else(|| passwd_shell(&home))
                .and_then(|s| {
                    Path::new(&s)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                }),
            home,
            config_dir,
            cargo_home,
            vars,
            installed,
            declared,
            yarn_major,
        })
    }
}

/// The login shell `/etc/passwd` gives the account whose home is `home`:
/// hooks often run with `$SHELL` unset, and the rc block would silently not be
/// written.
fn passwd_shell(home: &Path) -> Option<String> {
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        match f.as_slice() {
            [_, _, _, _, _, dir, shell] if Path::new(dir) == home && !shell.is_empty() => {
                Some((*shell).to_owned())
            }
            _ => None,
        }
    })
}

/// pip's user config directory. On macOS pip reads
/// `~/Library/Application Support/pip` *instead of* `~/.config/pip` when that
/// directory exists, so writing the other one would be ignored; its fallback
/// is that literal `~/.config/pip`, which `$XDG_CONFIG_HOME` does not move.
fn pip_dir(home: &Path, config_dir: &Path) -> PathBuf {
    let library = home.join("Library/Application Support/pip");
    match cfg!(target_os = "macos") {
        true if library.is_dir() => library,
        true => home.join(".config/pip"),
        false => config_dir.join("pip"),
    }
}

/// The file `go env -w` writes: `$GOENV`, else `os.UserConfigDir()/go/env`.
/// Computed rather than asked of `go`: `go env` run in a module that wants a
/// newer toolchain downloads that toolchain first, and the answer does not
/// depend on whether go is installed — `remove` must find the file either way.
fn go_env_path(home: &Path, config_dir: &Path, vars: &BTreeMap<String, String>) -> Option<PathBuf> {
    match vars.get("GOENV").map(String::as_str) {
        Some("off") => None,
        Some(p) if Path::new(p).is_absolute() => Some(PathBuf::from(p)),
        _ if cfg!(target_os = "macos") => Some(home.join("Library/Application Support/go/env")),
        _ => Some(config_dir.join("go/env")),
    }
}

fn on_path(binary: &str, path_var: &str) -> bool {
    std::env::split_paths(path_var).any(|dir| is_executable(&dir.join(binary)))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// stdout of `cmd` when it exits 0 within `timeout`; `None` otherwise, with
/// the child killed. The outputs read here are a line long, so the pipe never
/// fills before the child exits.
fn output_within(cmd: &mut Command, timeout: Duration) -> Option<String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                let mut out = String::new();
                child.stdout.take()?.read_to_string(&mut out).ok()?;
                return Some(out);
            }
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) if Instant::now() >= deadline => {
                // Best effort: a child that already exited cannot be killed,
                // and either way there is no answer to report.
                child.kill().ok();
                child.wait().ok();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

// ── Targets ───────────────────────────────────────────────────────────────────

/// Every file `apply` may write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TargetId {
    Cargo,
    Npmrc,
    Yarnrc,
    Pip,
    Uv,
    Go,
    Maven,
    Mise,
    EnvSh,
    Fish,
    ShellRc,
    Condarc,
    Composer,
    Gemrc,
    Nuget,
    Terraformrc,
    Ansible,
    /// helm's `repositories.yaml`: read, never written ([`State::Manual`]).
    Helm,
    Nix,
    /// `~/.gitconfig` (RFC 0056 §4.1).
    Gitconfig,
    /// The print arms: no file of the user's, only a snippet
    /// ([`State::Print`]).
    Apt,
    Dnf,
    Pacman,
    Apk,
    Devfile,
}

/// A delimited block inside a file the user owns, or a file managed whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Block,
    DropIn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Comment {
    Hash,
    Xml,
    /// JSON has no comments: the marker is a `"//"` key, the first of the
    /// object, which Composer ignores (`Config::merge` reads only `config`
    /// and `repositories`). Only ever a drop-in's first line.
    Json,
}

// ASCII only: a block spliced into a file that is not UTF-8 (a latin-1
// `~/.bashrc`) is written back byte for byte, which only ASCII survives.
const MARKER_START: &str = ">>> batlehub setup (managed - edit with `batlehub-cli setup`)";
const MARKER_END: &str = "<<< batlehub setup <<<";

impl Comment {
    fn wrap(self, text: &str) -> String {
        match self {
            Comment::Hash => format!("# {text}"),
            Comment::Xml => format!("<!-- {text} -->"),
            Comment::Json => format!("{{\"//\": \"{text}\","),
        }
    }

    /// The marker text inside a comment line, if `line` is one of ours.
    fn unwrap(self, line: &str) -> Option<&str> {
        let line = line.trim_end_matches(['\r', '\n']);
        match self {
            Comment::Hash => line.strip_prefix("# "),
            Comment::Xml => line.strip_prefix("<!-- ")?.strip_suffix(" -->"),
            // Indented too: `composer config -g` reformats the file, and the
            // marker then still says the file was ours.
            Comment::Json => line
                .trim_start_matches(['{', ' ', '\t'])
                .strip_prefix("\"//\": \"")?
                .strip_suffix("\","),
        }
    }
}

struct Target {
    path: PathBuf,
    shape: Shape,
    comment: Comment,
}

impl TargetId {
    fn target(self, env: &Env) -> Option<Target> {
        let (path, shape, comment) = match self {
            TargetId::Cargo => (
                env.cargo_home.join("config.toml"),
                Shape::Block,
                Comment::Hash,
            ),
            TargetId::Npmrc => (env.home.join(".npmrc"), Shape::Block, Comment::Hash),
            TargetId::Yarnrc => (env.home.join(".yarnrc.yml"), Shape::Block, Comment::Hash),
            TargetId::Pip => (env.pip_dir.join("pip.conf"), Shape::Block, Comment::Hash),
            TargetId::Uv => (
                env.config_dir.join("uv/uv.toml"),
                Shape::Block,
                Comment::Hash,
            ),
            TargetId::Go => (env.goenv.clone()?, Shape::Block, Comment::Hash),
            TargetId::Maven => (
                env.home.join(".m2/settings.xml"),
                Shape::DropIn,
                Comment::Xml,
            ),
            TargetId::Mise => (
                mise_dir(env).join("conf.d/batlehub.toml"),
                Shape::DropIn,
                Comment::Hash,
            ),
            TargetId::EnvSh => (env_sh_path(env), Shape::DropIn, Comment::Hash),
            TargetId::Fish => (
                env.config_dir.join("fish/conf.d/batlehub.fish"),
                Shape::DropIn,
                Comment::Hash,
            ),
            TargetId::ShellRc => (rc_path(env)?, Shape::Block, Comment::Hash),
            TargetId::Condarc => (env.home.join(".condarc"), Shape::Block, Comment::Hash),
            TargetId::Composer => (
                composer_home(env).join("config.json"),
                Shape::DropIn,
                Comment::Json,
            ),
            TargetId::Gemrc => (env.home.join(".gemrc"), Shape::Block, Comment::Hash),
            TargetId::Nuget => (
                absolute_var(&env.vars, "DOTNET_CLI_HOME")
                    .unwrap_or_else(|| env.home.clone())
                    .join(".nuget/NuGet/NuGet.Config"),
                Shape::DropIn,
                Comment::Xml,
            ),
            TargetId::Terraformrc => (env.home.join(".terraformrc"), Shape::Block, Comment::Hash),
            TargetId::Ansible => (env.home.join(".ansible.cfg"), Shape::Block, Comment::Hash),
            TargetId::Helm => (helm_repo_config(env), Shape::DropIn, Comment::Hash),
            TargetId::Nix => (
                env.config_dir.join("nix/nix.conf"),
                Shape::Block,
                Comment::Hash,
            ),
            TargetId::Gitconfig => (env.home.join(".gitconfig"), Shape::Block, Comment::Hash),
            TargetId::Apt
            | TargetId::Dnf
            | TargetId::Pacman
            | TargetId::Apk
            | TargetId::Devfile => return None,
        };
        Some(Target {
            path,
            shape,
            comment,
        })
    }

    /// The clients this file configures, before installation is considered.
    fn clients(self, env: &Env) -> Vec<ClientId> {
        let yarn_reads_npmrc = env.yarn_major.is_some_and(|m| m < 2);
        match self {
            TargetId::Cargo => vec![ClientId::Cargo],
            TargetId::Npmrc => {
                let mut c = vec![ClientId::Npm, ClientId::Pnpm, ClientId::Bun];
                if yarn_reads_npmrc {
                    c.push(ClientId::Yarn);
                }
                c
            }
            // Kept under yarn 1 too: the yarn 2+ a project pins through
            // corepack reads ~/.yarnrc.yml, which yarn 1 ignores — and a
            // block already there must stay managed, not go stale.
            TargetId::Yarnrc => vec![ClientId::Yarn],
            TargetId::Pip => vec![ClientId::Pip],
            TargetId::Uv => vec![ClientId::Uv],
            TargetId::Go => vec![ClientId::Go],
            TargetId::Maven => vec![ClientId::Maven],
            TargetId::Mise => vec![ClientId::Mise],
            TargetId::EnvSh | TargetId::Fish | TargetId::ShellRc => ClientId::ENV_ONLY.to_vec(),
            TargetId::Condarc => vec![ClientId::Conda],
            TargetId::Composer => vec![ClientId::Composer],
            TargetId::Gemrc => vec![ClientId::Gem],
            TargetId::Nuget => vec![ClientId::Nuget],
            TargetId::Terraformrc => vec![ClientId::Terraform],
            TargetId::Ansible => vec![ClientId::Galaxy],
            TargetId::Helm => vec![ClientId::Helm],
            TargetId::Nix => vec![ClientId::Nix],
            TargetId::Gitconfig => vec![ClientId::Git],
            TargetId::Apt => vec![ClientId::Apt],
            TargetId::Dnf => vec![ClientId::Dnf],
            TargetId::Pacman => vec![ClientId::Pacman],
            TargetId::Apk => vec![ClientId::Apk],
            TargetId::Devfile => vec![ClientId::Devfile],
        }
    }

    /// Whether the file is TOML, so the spliced result can be parsed before
    /// it is written.
    fn is_toml(self) -> bool {
        matches!(self, TargetId::Cargo | TargetId::Uv | TargetId::Mise)
    }
}

/// The files of `id`: one per target but the rc block, which goes in the login
/// shell's rc file and stays in any other rc file that already carries one —
/// a block written before the user changed shells, or with `$SHELL` unset in a
/// hook, is still managed. `all` takes both rc files whatever they hold, for
/// `remove`.
fn targets(id: TargetId, env: &Env, all: bool) -> Vec<Target> {
    let mut out: Vec<Target> = id.target(env).into_iter().collect();
    if id == TargetId::ShellRc {
        for path in all_rc_paths(env) {
            if !out.iter().any(|t| t.path == path) && (all || has_start_marker(&path)) {
                out.push(Target {
                    path,
                    shape: Shape::Block,
                    comment: Comment::Hash,
                });
            }
        }
    }
    out
}

fn has_start_marker(path: &Path) -> bool {
    read_text(path)
        .ok()
        .flatten()
        .is_some_and(|(c, _)| c.lines().any(|l| is_start_line(Comment::Hash, l)))
}

fn env_sh_path(env: &Env) -> PathBuf {
    env.config_dir.join("batlehub/env.sh")
}

/// The rc file `--shell-rc auto` writes for the login shell: `~/.bashrc` is
/// what the non-login interactive terminals of Che and devcontainers read, and
/// `~/.zshenv` is read by every zsh, the non-interactive ones IDE tasks spawn
/// included. fish gets a conf.d drop-in instead.
fn rc_path(env: &Env) -> Option<PathBuf> {
    match env.shell.as_deref()? {
        "bash" => Some(bash_rc(env, cfg!(target_os = "macos"))),
        "zsh" => Some(zshenv(env)),
        _ => None,
    }
}

/// macOS terminals start bash as a login shell, which reads the first of
/// `~/.bash_profile`, `~/.bash_login`, `~/.profile` and never `~/.bashrc`.
/// Creating `.bash_profile` beside an existing `.profile` would hide it, so
/// the one bash already reads gets the block.
fn bash_rc(env: &Env, macos: bool) -> PathBuf {
    if !macos {
        return env.home.join(".bashrc");
    }
    [".bash_profile", ".bash_login", ".profile"]
        .iter()
        .map(|f| env.home.join(f))
        .find(|p| p.exists())
        .unwrap_or_else(|| env.home.join(".bash_profile"))
}

/// zsh reads `$ZDOTDIR/.zshenv` when `ZDOTDIR` is set *as it starts*. A
/// `~/.zshenv` that sets `ZDOTDIR` itself (the XDG layout) is read first, by
/// every zsh, so it gets the block — not the directory it points the rest at.
fn zshenv(env: &Env) -> PathBuf {
    let home = env.home.join(".zshenv");
    let sets_zdotdir = read_text(&home).ok().flatten().is_some_and(|(c, _)| {
        c.lines().any(|l| {
            let l = l.trim_start();
            let l = l.strip_prefix("export ").unwrap_or(l);
            l.starts_with("ZDOTDIR=")
        })
    });
    if sets_zdotdir {
        return home;
    }
    absolute_var(&env.vars, "ZDOTDIR").map_or(home, |d| d.join(".zshenv"))
}

/// Composer's home, as `Factory::getHomeDir` finds it on Unix: `$COMPOSER_HOME`;
/// else, when any `XDG_*` variable is set or `/etc/xdg` exists, the XDG
/// directory — or `~/.composer` if only that one exists; else `~/.composer`.
fn composer_home(env: &Env) -> PathBuf {
    if let Some(h) = absolute_var(&env.vars, "COMPOSER_HOME") {
        return h;
    }
    let legacy = env.home.join(".composer");
    let use_xdg = env.vars.keys().any(|k| k.starts_with("XDG_")) || Path::new("/etc/xdg").is_dir();
    let xdg = env.config_dir.join("composer");
    match use_xdg {
        true if !xdg.is_dir() && legacy.is_dir() => legacy,
        true => xdg,
        false => legacy,
    }
}

/// The file `helm repo add` writes: `$HELM_REPOSITORY_CONFIG`, else
/// `repositories.yaml` under `$HELM_CONFIG_HOME`, else under the XDG config
/// directory (`~/Library/Preferences` on macOS without `XDG_CONFIG_HOME`).
fn helm_repo_config(env: &Env) -> PathBuf {
    if let Some(f) = absolute_var(&env.vars, "HELM_REPOSITORY_CONFIG") {
        return f;
    }
    let dir = absolute_var(&env.vars, "HELM_CONFIG_HOME").unwrap_or_else(|| {
        if cfg!(target_os = "macos") && absolute_var(&env.vars, "XDG_CONFIG_HOME").is_none() {
            env.home.join("Library/Preferences/helm")
        } else {
            env.config_dir.join("helm")
        }
    });
    dir.join("repositories.yaml")
}

/// mise's config directory: `$MISE_CONFIG_DIR`, else `~/.config/mise`.
fn mise_dir(env: &Env) -> PathBuf {
    absolute_var(&env.vars, "MISE_CONFIG_DIR").unwrap_or_else(|| env.config_dir.join("mise"))
}

/// A directory variable a file is written under, only when absolute: a
/// relative one would land the file under the current directory.
fn absolute_var(vars: &BTreeMap<String, String>, name: &str) -> Option<PathBuf> {
    vars.get(name)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Every rc file a block may have been written to, whatever the shell is now.
fn all_rc_paths(env: &Env) -> Vec<PathBuf> {
    let mut paths = vec![env.home.join(".bashrc"), env.home.join(".zshenv")];
    for p in [zshenv(env), bash_rc(env, cfg!(target_os = "macos"))] {
        if !paths.contains(&p) {
            paths.push(p);
        }
    }
    paths
}

// ── Markers ───────────────────────────────────────────────────────────────────

/// The fields of a start marker — the command's only state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Marker {
    /// `(type, name)` of each registry the block was written for; a later run
    /// keeps them as its picks.
    pub registries: Vec<(String, String)>,
    /// `apply` created the file, so `remove` deletes it once empty.
    pub created: bool,
    /// `apply` added a final newline the original lacked.
    pub nl: bool,
    /// The block was put at the top of the file: in an rc file, below a
    /// non-interactive early `return` (the stock `~/.bashrc` has one), an
    /// appended block is never read by `bash -lc` or a login shell.
    pub top: bool,
    /// Maven's `--maven-mirror-of`.
    pub mirror_of: Option<String>,
    /// [`body_sum`] of the body as written. Set by the renderers, never by
    /// hand; absent from a marker that predates it.
    pub sum: Option<String>,
}

impl Marker {
    fn names(&self) -> Vec<String> {
        self.registries.iter().map(|(_, n)| n.clone()).collect()
    }

    /// The name this marker records for `registry_type`.
    fn name_for(&self, registry_type: &str) -> Option<&str> {
        self.registries
            .iter()
            .find(|(t, _)| t == registry_type)
            .map(|(_, n)| n.as_str())
    }

    fn render(&self, comment: Comment) -> String {
        let regs: Vec<String> = self
            .registries
            .iter()
            .map(|(t, n)| format!("{t}:{n}"))
            .collect();
        let mut s = format!("{MARKER_START} registry={}", regs.join(","));
        if self.created {
            s.push_str(" created");
        }
        if self.nl {
            s.push_str(" nl");
        }
        if self.top {
            s.push_str(" top");
        }
        if let Some(m) = &self.mirror_of {
            s.push_str(&format!(" mirror-of={m}"));
        }
        if let Some(sum) = &self.sum {
            s.push_str(&format!(" sum={sum}"));
        }
        s.push_str(" >>>");
        comment.wrap(&s)
    }

    fn parse(comment: Comment, line: &str) -> Option<Self> {
        let fields = comment
            .unwrap(line)?
            .strip_prefix(MARKER_START)?
            .strip_suffix(">>>")?;
        let mut m = Marker::default();
        for field in fields.split_whitespace() {
            match field.split_once('=') {
                Some(("registry", v)) => {
                    m.registries = v
                        .split(',')
                        .filter(|s| !s.is_empty())
                        .filter_map(|e| e.split_once(':'))
                        .map(|(t, n)| (t.to_owned(), n.to_owned()))
                        .collect();
                }
                Some(("mirror-of", v)) => m.mirror_of = Some(v.to_owned()),
                Some(("sum", v)) => m.sum = Some(v.to_owned()),
                _ if field == "created" => m.created = true,
                _ if field == "nl" => m.nl = true,
                _ if field == "top" => m.top = true,
                _ => {}
            }
        }
        Some(m)
    }

    /// Whether `body` is no longer what was written under this marker: edited
    /// by hand, or by the client itself (`go env -w` rewrites its line in
    /// place). A stale body still hashes to the marker's `sum`.
    fn edited(&self, body: &str) -> bool {
        self.sum.as_ref().is_some_and(|s| *s != body_sum(body))
    }
}

/// FNV-1a of `body`, trailing newlines and every `\r` dropped: an editor that
/// rewrote the line endings has not edited a setting. A change detector, not a
/// defence — anyone who can edit the body can edit the marker.
fn body_sum(body: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in body
        .trim_end_matches(['\n', '\r'])
        .bytes()
        .filter(|&b| b != b'\r')
    {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// A managed block found in a file: byte offsets of its first and one-past-last
/// byte (end marker line included, with its newline), and of its body.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Span {
    start: usize,
    body_start: usize,
    body_end: usize,
    end: usize,
    marker: Marker,
}

fn is_start_line(comment: Comment, line: &str) -> bool {
    comment
        .unwrap(line)
        .is_some_and(|t| t.starts_with(MARKER_START))
}

fn is_end_line(comment: Comment, line: &str) -> bool {
    comment.unwrap(line).is_some_and(|t| t == MARKER_END)
}

/// The one managed block in `content`, if any. A start without an end (or the
/// reverse), or two blocks, cannot be replaced safely and is an error.
fn find_block(content: &str, comment: Comment) -> Result<Option<Span>> {
    let mut start: Option<(usize, usize, Marker)> = None;
    let mut found: Option<Span> = None;
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        if is_start_line(comment, line) {
            if start.is_some() || found.is_some() {
                bail!("more than one batlehub setup block");
            }
            let marker = Marker::parse(comment, line)
                .ok_or_else(|| anyhow!("unreadable batlehub setup start marker"))?;
            start = Some((line_start, offset, marker));
        } else if is_end_line(comment, line) {
            let (s, body_start, marker) = start
                .take()
                .ok_or_else(|| anyhow!("batlehub setup end marker without a start marker"))?;
            found = Some(Span {
                start: s,
                body_start,
                body_end: line_start,
                end: offset,
                marker,
            });
        }
    }
    if start.is_some() {
        bail!("batlehub setup start marker without an end marker");
    }
    Ok(found)
}

fn render_block(marker: &Marker, comment: Comment, body: &str) -> String {
    let marker = Marker {
        sum: Some(body_sum(body)),
        ..marker.clone()
    };
    let mut s = marker.render(comment);
    s.push('\n');
    s.push_str(body.trim_end_matches('\n'));
    s.push('\n');
    s.push_str(&comment.wrap(MARKER_END));
    s.push('\n');
    s
}

/// `original` with the managed block set to `body`. An existing block is
/// replaced in place and keeps its `created`/`nl`/`top`; a new one is
/// appended after a blank line, or put first when `top`.
fn splice(
    original: Option<&str>,
    comment: Comment,
    mut marker: Marker,
    body: &str,
    top: bool,
) -> Result<String> {
    let content = original.unwrap_or("");
    if let Some(span) = find_block(content, comment)? {
        marker.created = span.marker.created;
        marker.nl = span.marker.nl;
        marker.top = span.marker.top;
        return Ok(format!(
            "{}{}{}",
            &content[..span.start],
            render_block(&marker, comment, body),
            &content[span.end..]
        ));
    }
    marker.created = original.is_none();
    if top {
        marker.top = true;
        marker.nl = false;
        return Ok(format!("{}{content}", render_block(&marker, comment, body)));
    }
    if content.is_empty() {
        marker.nl = false;
        return Ok(render_block(&marker, comment, body));
    }
    let mut out = content.to_owned();
    marker.nl = !out.ends_with('\n');
    if marker.nl {
        out.push('\n');
    }
    out.push('\n');
    out.push_str(&render_block(&marker, comment, body));
    Ok(out)
}

/// `content` with the managed block taken out, with the two bytes `splice`
/// may have added — but only when they are still the ones it added:
///
/// - the blank line before an appended block, only if the line above the
///   block is blank (a user may have written right above it);
/// - the newline added to a file that had none (`nl`), only while the block
///   is still last — with lines after it, taking that newline out would glue
///   the line above the block to the one below.
///
/// `None` when the file should be deleted: `apply` created it and nothing else
/// is left.
fn unsplice(content: &str, comment: Comment) -> Result<Option<String>> {
    let Some(span) = find_block(content, comment)? else {
        return Ok(Some(content.to_owned()));
    };
    let mut prefix = &content[..span.start];
    let suffix = &content[span.end..];
    if span.marker.top {
        // Put first, with nothing added around it.
    } else if prefix.ends_with("\n\n") {
        prefix = prefix.strip_suffix('\n').unwrap_or(prefix);
    }
    if span.marker.nl && suffix.is_empty() {
        prefix = prefix.strip_suffix('\n').unwrap_or(prefix);
    }
    let out = format!("{prefix}{suffix}");
    if out.is_empty() && span.marker.created {
        return Ok(None);
    }
    Ok(Some(out))
}

/// The part of `content` the user owns: everything outside the block.
fn user_part(content: &str, comment: Comment) -> Result<String> {
    Ok(match find_block(content, comment)? {
        Some(span) => format!("{}{}", &content[..span.start], &content[span.end..]),
        None => content.to_owned(),
    })
}

/// The marker of a drop-in, which is its first line; `None` for a file the
/// user wrote under the same name.
fn drop_in_marker(content: &str, comment: Comment) -> Option<Marker> {
    let first = content.lines().next()?;
    Marker::parse(comment, first)
}

/// A drop-in's body: everything after its marker line.
fn drop_in_body(content: &str) -> &str {
    content.split_once('\n').map_or("", |(_, rest)| rest)
}

fn render_drop_in(marker: &Marker, comment: Comment, body: &str) -> String {
    let marker = Marker {
        sum: Some(body_sum(body)),
        ..marker.clone()
    };
    format!(
        "{}\n{}\n",
        marker.render(comment),
        body.trim_end_matches('\n')
    )
}

/// The byte span of `body`'s lines, found bare in `content`: the block
/// `apply` wrote, after a client rewrote its file without comments — npm on
/// `npm config set` and `npm login`, pip on `pip config set`, yarn on
/// `yarn config set`. Only the exact lines `apply` would write now count, so a
/// `registry=` the user set themselves — even to another registry of the same
/// server — is never taken. A body that opens an ini section must still be the
/// whole section: a key the client added under it makes the run not ours.
fn find_run(content: &str, body: &str) -> Option<(usize, usize)> {
    let want: Vec<&str> = body.trim_end_matches('\n').lines().collect();
    let first = *want.first()?;
    // (start, end, line); the running sum never exceeds `content.len()`.
    let lines: Vec<(usize, usize, &str)> = content
        .split_inclusive('\n')
        .scan(0, |offset, line| {
            let start = *offset;
            *offset += line.len();
            Some((start, *offset, line))
        })
        .collect();
    fn bare(l: &str) -> &str {
        l.trim_end_matches(['\n', '\r']).trim_end()
    }
    (0..lines.len()).find_map(|i| {
        let (run, rest) = lines.get(i..)?.split_at_checked(want.len())?;
        if !run.iter().zip(&want).all(|((_, _, l), w)| bare(l) == *w) {
            return None;
        }
        // A YAML list or mapping continued on the next line belongs to the
        // run's last key.
        if rest
            .first()
            .is_some_and(|(_, _, l)| l.starts_with([' ', '\t']) || l.starts_with("- "))
        {
            return None;
        }
        // configparser keeps reading the section past blank lines, up to the
        // next header.
        if first.starts_with('[')
            && rest
                .iter()
                .map(|(_, _, l)| bare(l))
                .take_while(|l| !l.starts_with('['))
                .any(|l| !l.is_empty() && !l.starts_with(['#', ';']))
        {
            return None;
        }
        let (start, _, _) = run.first()?;
        let (_, end, _) = run.last()?;
        Some((*start, *end))
    })
}

fn without(content: &str, (start, end): (usize, usize)) -> String {
    format!("{}{}", &content[..start], &content[end..])
}

// ── Registries ────────────────────────────────────────────────────────────────

/// `--pick type=name`, parsed.
pub type RegistryPicks = BTreeMap<String, String>;

pub fn parse_picks(raw: &[String]) -> Result<RegistryPicks> {
    raw.iter()
        .map(|p| {
            p.split_once('=')
                .filter(|(t, n)| !t.is_empty() && !n.is_empty())
                .map(|(t, n)| (t.to_owned(), n.to_owned()))
                .ok_or_else(|| anyhow!("--pick takes <type>=<name>, got {p:?}"))
        })
        .collect()
}

/// A registry can stand in for a public upstream only in `proxy` or `hybrid`
/// mode: a `local` one serves only what was published to it, and pointing
/// `~/.npmrc` at it breaks every public install. Nor one the server says the
/// caller cannot install from (listed for its metadata alone, say): the
/// client would get a 401 on every download (RFC 0038 §4.4).
pub(crate) fn is_candidate(r: &RegistryInfo) -> bool {
    matches!(r.mode.as_str(), "proxy" | "hybrid") && r.installable != Some(false)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Resolution<'a> {
    One(&'a RegistryInfo),
    None,
    Ambiguous(Vec<String>),
}

/// The registry of `registry_type` a client should use, and a note when the
/// choice changed under the user: the `--pick`; else the one the
/// target's own marker records (`own`); else the only candidate; else the one
/// candidate a marker elsewhere on this machine names.
///
/// When the registry `own` names is gone, the block is not silently re-pointed:
/// one remaining candidate is taken with a note; none or several leave
/// nothing chosen and the block `orphaned` — kept on its dead URL, so the
/// client fails closed instead of going back to the public upstream — with a
/// note saying what to do.
fn resolve<'a>(
    registry_type: &str,
    registries: &'a [RegistryInfo],
    picks: &RegistryPicks,
    own: Option<&str>,
    marked: &BTreeSet<(String, String)>,
) -> Result<(Resolution<'a>, Option<String>)> {
    let candidates: Vec<&RegistryInfo> = registries
        .iter()
        .filter(|r| r.registry_type == registry_type && is_candidate(r))
        .collect();
    if let Some(name) = picks.get(registry_type) {
        return candidates
            .iter()
            .find(|r| &r.name == name)
            .map(|r| (Resolution::One(r), None))
            .ok_or_else(|| {
                anyhow!("--pick {registry_type}={name}: the server lists no proxy or hybrid {registry_type} registry of that name")
            });
    }
    if let Some(old) = own {
        if let Some(r) = candidates.iter().find(|r| r.name == old) {
            return Ok((Resolution::One(r), None));
        }
        return Ok(match candidates.as_slice() {
            [] => (
                Resolution::None,
                Some(format!(
                    "{registry_type} registry {old} is no longer listed; `setup remove` to stop using the instance"
                )),
            ),
            [one] => (
                Resolution::One(one),
                Some(format!(
                    "{registry_type} registry {old} is gone; switched to {}",
                    one.name
                )),
            ),
            many => (
                Resolution::None,
                Some(format!(
                    "{registry_type} registry {old} is gone; pick one of {} with --pick {registry_type}=<name>",
                    many.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ")
                )),
            ),
        });
    }
    Ok(match candidates.as_slice() {
        [] => (Resolution::None, None),
        [one] => (Resolution::One(one), None),
        many => {
            let named: Vec<&&RegistryInfo> = many
                .iter()
                .filter(|r| marked.contains(&(registry_type.to_owned(), r.name.clone())))
                .collect();
            match named.as_slice() {
                [one] => (Resolution::One(one), None),
                _ => (
                    Resolution::Ambiguous(many.iter().map(|r| r.name.clone()).collect()),
                    None,
                ),
            }
        }
    })
}

/// A registry as the shared mise selection reads it (RFC 0045 §6.1), or
/// `None` for a type this CLI's core does not know.
fn wire_registry<'a>(ty: &str, r: &'a RegistryInfo) -> Option<WireRegistry<'a>> {
    Some(WireRegistry {
        name: &r.name,
        kind: ty.parse().ok()?,
        upstream: r.upstream.as_deref(),
        upstreams: &r.upstreams,
        path_routing: true,
        vendor_hosts: &r.vendor_hosts,
        attestations: r.attestations,
    })
}

/// `url` is a registry URL of the instance at `server`: same scheme and port,
/// on its host under `{server path}/proxy/` (a server reached under a path
/// prefix), or on one of its subdomains (a registry's own host). Another
/// service on the same host — a verdaccio on :4873 — is not.
fn is_instance_url(url: &str, server: &str) -> bool {
    let (Ok(u), Ok(s)) = (reqwest::Url::parse(url), reqwest::Url::parse(server)) else {
        return false;
    };
    let (Some(h), Some(sh)) = (u.host_str(), s.host_str()) else {
        return false;
    };
    let (h, sh) = (h.to_ascii_lowercase(), sh.to_ascii_lowercase());
    let proxy = format!("{}/proxy/", s.path().trim_end_matches('/'));
    u.scheme() == s.scheme()
        && u.port_or_known_default() == s.port_or_known_default()
        && ((h == sh && u.path().starts_with(&proxy)) || h.ends_with(&format!(".{sh}")))
}

/// `host` is `server_host` or one of its subdomains.
fn on_host(host: &str, server_host: &str) -> bool {
    host == server_host || host.ends_with(&format!(".{server_host}"))
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1")
}

/// A registry name safe to write into every target unquoted: in a URL path,
/// a TOML or XML value, a marker field. The server does not constrain names;
/// a name outside this set is refused rather than escaped per format.
fn check_name(name: &str) -> Result<()> {
    // `.` and `..` would climb out of `/proxy/` in the written URL.
    if name.chars().all(|c| c == '.')
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("registry name {name:?} has characters setup will not write into a config file");
    }
    Ok(())
}

/// Where a workspace platform's mise bootstrap rule belongs (RFC 0053 §4.1).
const MISE_BOOTSTRAP_DOC: &str = "https://batlehub.dev/use/workspaces#mise-bootstrap";

/// `MISE_URL_REPLACEMENTS` is a JSON object whose every replacement is a URL
/// on `server` (RFC 0053 §4.2 rule 4). Read only to pick a message.
fn replacements_point_at(raw: &str, server: &str) -> bool {
    let server = server.trim_end_matches('/');
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(raw) else {
        return false;
    };
    !map.is_empty()
        && map.values().all(|v| {
            v.as_str()
                .and_then(|v| v.strip_prefix(server))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
}

/// The URL clients are pointed at, after the checks of RFC 0038 §4.5. The URL
/// is written raw into ini, TOML, XML and shell files, so the string itself is
/// checked, not only what a URL parser makes of it — a parser drops a `\n`
/// that `~/.npmrc` would read as a second setting:
///
/// - no control, space or quoting character, no credentials, query or
///   fragment, scheme `http` or `https`;
/// - a `public_url` on the server's host or one of its subdomains, unless
///   `--allow-foreign-hosts`;
/// - plain `http` only for loopback or under `--insecure-http`, as for the
///   server itself.
fn base_url(r: &RegistryInfo, opts: &Options) -> Result<String> {
    check_name(&r.name)?;
    let base = r.base_url(opts.server);
    if !is_plain_http_url(&base) {
        bail!(
            "registry {} advertises {base:?}: only a plain http(s) URL — ASCII, without spaces, \
             quoting characters, credentials, query or fragment — is written",
            r.name
        );
    }
    let url = reqwest::Url::parse(&base)?;
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let server = reqwest::Url::parse(opts.server)?;
    let server_host = server.host_str().unwrap_or_default().to_ascii_lowercase();
    if !opts.allow_foreign_hosts
        && (!on_host(&host, &server_host)
            // Explicit ports: an `http` public_url on an `https` server
            // (allowed by --insecure-http) changes the default one.
            || url.port() != server.port())
    {
        bail!(
            "registry {} advertises {base}, which is not on {server_host} (same port); \
             pass --allow-foreign-hosts to write it anyway",
            r.name
        );
    }
    if url.scheme() == "http" && !is_loopback(&host) && !opts.insecure_http {
        bail!(
            "registry {} advertises {base}, which is plain HTTP; pass --insecure-http to write it anyway",
            r.name
        );
    }
    // What was checked is what is written: the parser's form, not the raw
    // string a client's own parser might read differently (`0x7f.0.0.1`,
    // `HTTP:`, `a/../b`).
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

/// Refuse a plain-HTTP server outside loopback: the registry list is the only
/// thing `apply` trusts, and over HTTP anyone on the path rewrites it.
pub fn check_server_scheme(server: &str, insecure_http: bool) -> Result<()> {
    if server.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("invalid server URL {server:?}");
    }
    let url =
        reqwest::Url::parse(server).with_context(|| format!("invalid server URL {server:?}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("{server} is not an http(s) URL");
    }
    let loopback = url.host_str().is_some_and(is_loopback);
    if url.scheme() == "http" && !loopback && !insecure_http {
        bail!(
            "{server} is plain HTTP: anyone on the path could redirect every install. \
             Use https://, or pass --insecure-http"
        );
    }
    Ok(())
}

// ── Plan ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    NotInstalled,
    NoRegistry,
    Ambiguous,
    Absent,
    UpToDate,
    Drifted,
    Orphaned,
    Conflict,
    /// Setup does not write this client's file; the snippet is the command to
    /// run, and status says whether it was (helm).
    Manual,
    /// Root's or a cluster's file: the snippet is printed, nothing is
    /// checked (deb, rpm, pacman, apk, devfile).
    Print,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::NotInstalled => "not-installed",
            State::NoRegistry => "no-registry",
            State::Ambiguous => "ambiguous",
            State::Absent => "absent",
            State::UpToDate => "up-to-date",
            State::Drifted => "drifted",
            State::Orphaned => "orphaned",
            State::Conflict => "conflict",
            State::Manual => "manual",
            State::Print => "print",
        }
    }

    /// Whether `status` reports this as settled (exit 0) or as something to do
    /// or look at (exit 6).
    pub fn settled(self) -> bool {
        matches!(
            self,
            State::NotInstalled | State::NoRegistry | State::UpToDate | State::Print
        )
    }
}

/// `--maven-mirror-of`, named so a shell never globs it: the `<mirrorOf>`
/// values themselves (`*`, `external:*`) would expand to file names unquoted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum MavenMirror {
    /// Maven Central only; repositories a POM declares are left alone
    Central,
    /// Every remote repository (`external:*`): all but localhost and file:
    External,
    /// Every repository (`*`)
    All,
}

impl MavenMirror {
    pub fn mirror_of(self) -> &'static str {
        match self {
            MavenMirror::Central => "central",
            MavenMirror::External => "external:*",
            MavenMirror::All => "*",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ShellRc {
    Auto,
    None,
}

pub struct Options<'a> {
    pub server: &'a str,
    pub picks: RegistryPicks,
    pub maven_mirror_of: Option<MavenMirror>,
    /// `None` leaves the rc block and the fish drop-in out of the plan
    /// entirely: neither written nor taken out.
    pub shell_rc: ShellRc,
    pub only: Vec<ClientId>,
    pub skip: Vec<ClientId>,
    pub allow_foreign_hosts: bool,
    pub insecure_http: bool,
}

/// What `apply` would do to one file.
#[derive(Debug, Clone, Serialize)]
pub struct TargetPlan {
    pub target: TargetId,
    #[serde(serialize_with = "lossy_path")]
    pub path: PathBuf,
    pub clients: Vec<ClientId>,
    pub state: State,
    pub registries: Vec<String>,
    /// Why the state is what it is: the conflicting source, the candidates of
    /// an ambiguous type, a registry that went away.
    pub detail: Option<String>,
    /// `mise: <tools>` when every client this file serves is counted only
    /// because a mise config declares it, none on `PATH` (RFC 0053 §4.2
    /// rule 8).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_by: Option<String>,
    /// The snippet to merge by hand, for a conflict.
    pub snippet: Option<String>,
    #[serde(skip)]
    pub current: Option<String>,
    /// The file's content after `apply`; `None` deletes it. Only meaningful for
    /// `absent` and `drifted`.
    #[serde(skip)]
    pub next: Option<String>,
    /// Variables this target exports (env.sh), for `setup env`.
    #[serde(skip)]
    pub env: Vec<(String, String)>,
    /// The file is not UTF-8: `next` is written one byte per char.
    #[serde(skip)]
    pub latin1: bool,
}

impl TargetPlan {
    pub fn writes(&self) -> bool {
        matches!(self.state, State::Absent | State::Drifted)
    }

    fn conflict(&mut self, why: String) {
        self.state = State::Conflict;
        self.detail = Some(why);
    }
}

/// Every `(type, name)` the markers on this machine record, read once so
/// [`resolve`] can keep the pick a sibling target recorded (`.npmrc` and
/// `.yarnrc.yml` share the npm pick) — for that type only.
fn marked_registries(env: &Env) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    for id in ALL_TARGETS {
        for t in targets(id, env, false) {
            let Ok(content) = std::fs::read_to_string(&t.path) else {
                continue;
            };
            let marker = match t.shape {
                Shape::DropIn => drop_in_marker(&content, t.comment),
                Shape::Block => find_block(&content, t.comment)
                    .ok()
                    .flatten()
                    .map(|s| s.marker),
            };
            out.extend(marker.into_iter().flat_map(|m| m.registries));
        }
    }
    out
}

const ALL_TARGETS: [TargetId; 20] = [
    TargetId::Cargo,
    TargetId::Npmrc,
    TargetId::Yarnrc,
    TargetId::Pip,
    TargetId::Uv,
    TargetId::Go,
    TargetId::Maven,
    TargetId::Mise,
    TargetId::Condarc,
    TargetId::Composer,
    TargetId::Gemrc,
    TargetId::Nuget,
    TargetId::Terraformrc,
    TargetId::Ansible,
    TargetId::Helm,
    TargetId::Nix,
    TargetId::Gitconfig,
    TargetId::EnvSh,
    TargetId::Fish,
    TargetId::ShellRc,
];

/// Registry types the mise drop-in carries settings for: the ones whose URLs
/// mise fetches itself, plus `generic`, one rule per upstream the registry
/// list shows (RFC 0038 §6.4) — none when the caller lacks `upstreams:read`.
/// `generic` last: mise stops at the first rule that matches, and a mirror of
/// `https://github.com` must not shadow the typed github rules. `nuget` is a
/// setting, `dotnet.registry_url`, not a rule (RFC 0047 §6.2).
const MISE_TYPES: [&str; 13] = [
    "mise-versions",
    // Before `github`: the classic block is first-match, and a JDK on
    // `github.com/adoptium/` must reach the kind that can block it, not the
    // forge (RFC 0048 §15 Q1, T4).
    "mise-java",
    "github",
    "forgejo",
    "gitlab",
    "npm",
    "cargo",
    "openvsx",
    "conda",
    "nodedist",
    "godist",
    "nuget",
    "generic",
];

/// The oldest mise release each kind's mise wiring was verified in, by
/// reading its source (RFC 0047 §15 Q8): the conda `url_replacements`
/// middleware and `dotnet.registry_url` are both in 2026.9.5; every other
/// rule was verified against 2026.11.3 only.
fn mise_floor(ty: &str) -> &'static str {
    match ty {
        "conda" | "nuget" => "2026.9.5",
        _ => "2026.11.3",
    }
}

/// The plan for every file, from the registry list and the machine. Fails only
/// on a `--pick` the server does not list (used or not): everything else that goes
/// wrong with one file is that file's `conflict`, so one unreadable dotfile
/// does not stop every other client from being configured — or `remove` from
/// running.
pub fn plan(registries: &[RegistryInfo], opts: &Options, env: &Env) -> Result<Vec<TargetPlan>> {
    // A pick is checked even when no selected client would use it: a typo
    // must not pass silently because the client it was for is skipped.
    for ty in opts.picks.keys() {
        resolve(ty, registries, &opts.picks, None, &BTreeSet::new())?;
    }
    let mut ctx = PlanCtx {
        registries,
        opts,
        env,
        marked: marked_registries(env),
        rc_user: rc_user_part(env),
        env_out: None,
    };
    let mut out = Vec::new();
    for id in ALL_TARGETS {
        for t in targets(id, env, false) {
            out.extend(ctx.plan_target(id, &t)?);
        }
    }
    out.extend(print_arms(registries, opts, env));
    Ok(out)
}

/// The print arms: one entry per registry of a kind whose configuration is
/// root's (`/etc/apt`, `/etc/yum.repos.d`, `/etc/pacman.conf`,
/// `/etc/apk/repositories`) or a cluster's (Che's `CheCluster`). Never
/// written, never checked: the snippet is the console's, rendered for the
/// registry. Every registry of the kind, not one pick: a second apt source
/// adds to the first instead of replacing it.
fn print_arms(registries: &[RegistryInfo], opts: &Options, env: &Env) -> Vec<TargetPlan> {
    let arms = [
        (TargetId::Apt, "deb"),
        (TargetId::Dnf, "rpm"),
        (TargetId::Pacman, "pacman"),
        (TargetId::Apk, "apk"),
        (TargetId::Devfile, "devfile"),
    ];
    let mut out = Vec::new();
    for (id, ty) in arms {
        let clients = id.clients(env);
        let installed =
            id == TargetId::Devfile || clients.iter().any(|c| env.installed.contains(c));
        if !installed || !touches(&opts.only, &opts.skip, &clients) {
            continue;
        }
        for r in registries
            .iter()
            .filter(|r| r.registry_type == ty && r.installable != Some(false))
        {
            let mut p = TargetPlan {
                target: id,
                path: PathBuf::new(),
                clients: clients.clone(),
                state: State::Print,
                registries: vec![r.name.clone()],
                detail: None,
                installed_by: None,
                snippet: None,
                current: None,
                next: None,
                env: Vec::new(),
                latin1: false,
            };
            match base_url(r, opts) {
                Ok(base) => {
                    let (path, why, snippet) = render_print(id, &r.name, &base, &r.mode);
                    p.path = PathBuf::from(path);
                    p.detail = Some(why.to_owned());
                    p.snippet = Some(snippet);
                }
                Err(e) => p.conflict(format!("{e:#}")),
            }
            out.push(p);
        }
    }
    out
}

/// `setup env --only git`: the `~/.gitconfig` rules as `GIT_CONFIG_*`
/// variables, numbered from the `GIT_CONFIG_COUNT` already set, with the
/// credential as an `extraHeader` when `token` is given (RFC 0056 §4.1). Not
/// written into `env.sh`: a count added to on every shell start would grow.
pub fn git_env(
    registries: &[RegistryInfo],
    opts: &Options,
    env: &Env,
    token: Option<&str>,
) -> Result<Vec<(String, String)>> {
    let mut rules = Vec::new();
    let mut bases = Vec::new();
    for r in registries
        .iter()
        .filter(|r| git::FORGE_TYPES.contains(&r.registry_type.as_str()) && git::clonable(r))
    {
        let base = base_url(r, opts)?;
        rules.extend(git::rules(r, &base)?);
        bases.push(base);
    }
    if rules.is_empty() {
        return Ok(Vec::new());
    }
    git::env_vars(
        &rules,
        &bases,
        env.vars.get("GIT_CONFIG_COUNT").map(String::as_str),
        token,
    )
}

/// What `env.sh` resolved, for the fish drop-in and the rc block planned after
/// it: they only carry what `env.sh` does, and neither is written when
/// `env.sh` is not — an rc line sourcing a file that was never written fails
/// every shell that starts.
struct EnvOut {
    vars: Vec<(String, String)>,
    registries: Vec<(String, String)>,
    /// `env.sh`'s conflict or ambiguity, which the two inherit.
    blocked: Option<(State, String)>,
}

struct PlanCtx<'a> {
    registries: &'a [RegistryInfo],
    opts: &'a Options<'a>,
    env: &'a Env,
    marked: BTreeSet<(String, String)>,
    /// The managed rc file's own lines, for the `export VAR=` override scan.
    rc_user: String,
    env_out: Option<EnvOut>,
}

/// A target file as read.
struct ReadTarget {
    current: Option<String>,
    /// The file is not UTF-8 and was decoded byte per char ([`read_text`]).
    latin1: bool,
    managed: Option<Marker>,
    /// The managed part was edited since it was written.
    edited: bool,
    /// The part the user owns.
    user: String,
}

/// A file's text, `None` when it does not exist. A file that is not UTF-8
/// (a latin-1 `~/.bashrc`) is decoded one byte per char, flagged, and written
/// back the same way ([`encode`]), so its bytes survive a splice untouched.
fn read_text(path: &Path) -> Result<Option<(String, bool)>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(match String::from_utf8(bytes) {
            Ok(s) => (s, false),
            Err(e) => (
                e.into_bytes().iter().map(|&b| char::from(b)).collect(),
                true,
            ),
        })),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// `content` as the bytes to write: UTF-8, or one byte per char for a file
/// [`read_text`] decoded that way — refused when the block holds a char that
/// has no single byte (a non-ASCII home directory in the rc line).
fn encode(path: &Path, content: &str, latin1: bool) -> Result<Vec<u8>> {
    if !latin1 {
        return Ok(content.as_bytes().to_vec());
    }
    content
        .chars()
        .map(|c| u8::try_from(u32::from(c)).ok())
        .collect::<Option<Vec<u8>>>()
        .ok_or_else(|| {
            anyhow!(
                "{} is not UTF-8, and the block holds a character that cannot be written into it",
                path.display()
            )
        })
}

fn read_target(t: &Target) -> Result<ReadTarget> {
    let (current, latin1) = match read_text(&t.path)? {
        Some((s, latin1)) => (Some(s), latin1),
        None => (None, false),
    };
    let content = current.as_deref().unwrap_or("");
    let mut read = ReadTarget {
        latin1,
        managed: None,
        edited: false,
        user: content.to_owned(),
        current: None,
    };
    match t.shape {
        Shape::Block => {
            let span = find_block(content, t.comment).with_context(|| {
                format!(
                    "{}: a batlehub setup marker line is missing or doubled; fix the file by hand",
                    t.path.display()
                )
            })?;
            if let Some(span) = span {
                read.edited = span.marker.edited(&content[span.body_start..span.body_end]);
                read.managed = Some(span.marker);
                read.user = user_part(content, t.comment)?;
            }
        }
        Shape::DropIn => {
            if let Some(m) = drop_in_marker(content, t.comment) {
                read.edited = m.edited(drop_in_body(content));
                read.managed = Some(m);
                read.user = String::new();
            }
        }
    }
    read.current = current;
    Ok(read)
}

/// The targets a client rewrites without comments, whose bare block
/// [`find_run`] recognises (and leaves alone).
fn client_rewrites(id: TargetId) -> bool {
    // `gem sources --add` and `conda config --add` rewrite theirs too.
    matches!(
        id,
        TargetId::Npmrc | TargetId::Pip | TargetId::Yarnrc | TargetId::Gemrc | TargetId::Condarc
    )
}

/// The registry types a target needs: one for most, every type mise has
/// settings for, and one per installed env-only client.
fn target_types(id: TargetId, installed: &[ClientId]) -> Vec<&'static str> {
    match id {
        TargetId::Cargo => vec!["cargo"],
        TargetId::Npmrc | TargetId::Yarnrc => vec!["npm"],
        TargetId::Pip | TargetId::Uv => vec!["pypi"],
        TargetId::Go => vec!["goproxy"],
        TargetId::Maven => vec!["maven"],
        TargetId::Mise => MISE_TYPES.to_vec(),
        TargetId::EnvSh | TargetId::Fish | TargetId::ShellRc => installed
            .iter()
            .map(|c| match c {
                ClientId::Rustup => "rustup",
                ClientId::Sdkman => "sdkman",
                _ => "nodedist",
            })
            .collect(),
        TargetId::Condarc => vec!["conda"],
        TargetId::Composer => vec!["composer"],
        TargetId::Gemrc => vec!["rubygems"],
        TargetId::Nuget => vec!["nuget"],
        TargetId::Terraformrc => vec!["terraform"],
        TargetId::Ansible => vec!["galaxy"],
        TargetId::Helm => vec!["helm"],
        TargetId::Nix => vec!["nix"],
        TargetId::Gitconfig => git::FORGE_TYPES.to_vec(),
        TargetId::Apt => vec!["deb"],
        TargetId::Dnf => vec!["rpm"],
        TargetId::Pacman => vec!["pacman"],
        TargetId::Apk => vec!["apk"],
        TargetId::Devfile => vec!["devfile"],
    }
}

type Chosen<'a> = Vec<(&'static str, &'a RegistryInfo)>;

impl<'a> PlanCtx<'a> {
    fn plan_target(&mut self, id: TargetId, t: &Target) -> Result<Option<TargetPlan>> {
        let is_shell = matches!(id, TargetId::Fish | TargetId::ShellRc);
        // The selection decides whether the file is touched; what goes in it
        // is decided by every client it serves, so `--only rustup` does not
        // rewrite `env.sh` without the node variables.
        let clients = id.clients(self.env);
        if !touches(&self.opts.only, &self.opts.skip, &clients)
            || (is_shell && self.opts.shell_rc == ShellRc::None)
        {
            return Ok(None);
        }
        let installed: Vec<ClientId> = clients
            .iter()
            .copied()
            .filter(|c| self.env.installed.contains(c))
            .collect();
        let mut p = TargetPlan {
            target: id,
            path: t.path.clone(),
            clients: if installed.is_empty() {
                clients
            } else {
                installed.clone()
            },
            state: State::NotInstalled,
            registries: Vec::new(),
            detail: None,
            installed_by: None,
            snippet: None,
            current: None,
            next: None,
            env: Vec::new(),
            latin1: false,
        };
        // Rule 8: said only when no client of this file is on `PATH`.
        if !installed.is_empty() && installed.iter().all(|c| self.env.declared.contains_key(c)) {
            let mut tools: Vec<&str> = Vec::new();
            for names in installed.iter().filter_map(|c| self.env.declared.get(c)) {
                for n in names {
                    if !tools.contains(&n.as_str()) {
                        tools.push(n);
                    }
                }
            }
            p.installed_by = Some(format!("mise: {}", tools.join(", ")));
        }
        let read = match read_target(t) {
            Ok(r) => r,
            Err(e) => {
                p.conflict(format!("{e:#}"));
                self.record_env(&p, Vec::new());
                return Ok(Some(p));
            }
        };
        // The fish drop-in is written under fish, and kept up to date
        // wherever it already is — `$SHELL` is often unset in a hook.
        if id == TargetId::Fish
            && self.env.shell.as_deref() != Some("fish")
            && read.managed.is_none()
        {
            return Ok(None);
        }
        p.current = read.current.clone();
        if installed.is_empty() {
            return Ok(Some(p));
        }

        if is_shell {
            return Ok(Some(self.plan_shell(p, t, &read)));
        }

        let (chosen, ambiguous, notes, gone) =
            self.resolve_types(id, &target_types(id, &installed), &read)?;
        let mut marker = Marker {
            registries: chosen
                .iter()
                .map(|(ty, r)| ((*ty).to_owned(), r.name.clone()))
                .collect(),
            ..Marker::default()
        };
        p.registries = marker.names();
        if !ambiguous.is_empty() {
            p.state = State::Ambiguous;
            p.detail = Some(format!(
                "several candidates — pick with --pick <type>=<name> ({})",
                ambiguous.join("; ")
            ));
            self.record_env(&p, marker.registries);
            return Ok(Some(p));
        }
        if !notes.is_empty() {
            p.detail = Some(notes.join("; "));
        }
        // A registry the block names went away: fail closed, never rewrite the
        // file without it (the client would go back to the public upstream).
        if gone {
            p.state = State::Orphaned;
            self.record_env(&p, marker.registries);
            return Ok(Some(p));
        }
        if id == TargetId::Helm {
            return Ok(Some(self.plan_helm(p, &chosen, &read)));
        }

        let body = match self.body(id, &chosen, &read, &mut marker, &mut p) {
            Ok(b) => b,
            Err(e) => {
                p.conflict(format!("{e:#}"));
                self.record_env(&p, marker.registries);
                return Ok(Some(p));
            }
        };
        let p = self.finish(p, t, &read, marker.clone(), body);
        self.record_env(&p, marker.registries);
        Ok(Some(p))
    }

    /// helm is driven, not written: `helm repo add` rewrites
    /// `repositories.yaml` whole, through its YAML marshaller, so a marker
    /// block in it would not survive the user's next `helm repo add` — and
    /// rewriting a file helm owns would make setup race helm's own lock.
    /// Status reads the file for the repository instead: there with the
    /// registry's URL is up to date, anything else is the command to run
    /// (`manual`). `remove` has nothing of its own to take out.
    fn plan_helm(&self, mut p: TargetPlan, chosen: &Chosen<'_>, read: &ReadTarget) -> TargetPlan {
        let Some(&(_, r)) = chosen.first() else {
            p.state = State::NoRegistry;
            return p;
        };
        let url = match self.base(r) {
            Ok(base) => format!("{base}/helm"),
            Err(e) => {
                p.conflict(format!("{e:#}"));
                return p;
            }
        };
        // helm writes one `key: value` per line, list items under `- `.
        let content = read.current.as_deref().unwrap_or("");
        let has = |key: &str, value: &str| {
            content.lines().any(|l| {
                l.trim()
                    .trim_start_matches("- ")
                    .split_once(':')
                    .is_some_and(|(k, v)| {
                        k.trim() == key && v.trim().trim_matches(['"', '\'']) == value
                    })
            })
        };
        if has("url", &url) {
            p.state = State::UpToDate;
            return p;
        }
        p.state = State::Manual;
        p.detail = Some(if has("name", "batlehub") {
            format!(
                "{} has a helm repository named batlehub on another URL; this repoints it",
                p.path.display()
            )
        } else {
            "helm rewrites its repositories file itself, so setup does not write it; run".to_owned()
        });
        p.snippet = Some(format!(
            "helm repo add --force-update batlehub {url}\nhelm repo update batlehub"
        ));
        p
    }

    /// Keep what `env.sh` resolved for the two shell targets after it.
    fn record_env(&mut self, p: &TargetPlan, registries: Vec<(String, String)>) {
        if p.target != TargetId::EnvSh {
            return;
        }
        let blocked = matches!(
            p.state,
            State::Conflict | State::Ambiguous | State::Orphaned
        )
        .then(|| {
            (
                p.state,
                format!(
                    "{} was not written: {}",
                    p.path.display(),
                    p.detail.as_deref().unwrap_or("")
                ),
            )
        });
        self.env_out = Some(EnvOut {
            vars: p.env.clone(),
            registries,
            blocked,
        });
    }

    /// The fish drop-in and the rc block: what `env.sh` resolved, or what
    /// stopped it.
    fn plan_shell(&self, mut p: TargetPlan, t: &Target, read: &ReadTarget) -> TargetPlan {
        let Some(env_out) = &self.env_out else {
            return p;
        };
        if let Some((state, why)) = &env_out.blocked {
            p.state = *state;
            p.detail = Some(why.clone());
            return p;
        }
        let marker = Marker {
            registries: env_out.registries.clone(),
            ..Marker::default()
        };
        p.registries = marker.names();
        p.env.clone_from(&env_out.vars);
        let body = (!env_out.vars.is_empty()).then(|| match p.target {
            TargetId::Fish => render_env(&env_out.vars, EnvShell::Fish),
            _ => {
                let path = rc_source_path(self.env);
                format!("[ -r {path} ] && . {path}")
            }
        });
        self.finish(p, t, read, marker, body)
    }

    fn resolve_types(
        &self,
        id: TargetId,
        types: &[&'static str],
        read: &ReadTarget,
    ) -> Result<(Chosen<'a>, Vec<String>, Vec<String>, bool)> {
        let mut chosen = Vec::new();
        let mut ambiguous = Vec::new();
        let mut notes = Vec::new();
        let mut gone = false;
        for ty in types {
            // Every generic mirror at once: each fronts its own upstreams, so
            // two are not candidates for one place, and none is ambiguous. The
            // same for mise's conda registries, one rule per channel (RFC 0047
            // §6.2).
            // Every forge with git mirrors the caller can clone, too: each
            // rule names its own repositories (RFC 0056 §4.1).
            let gitconfig = id == TargetId::Gitconfig;
            if *ty == "generic" || (*ty == "conda" && id == TargetId::Mise) || gitconfig {
                let mut all: Vec<&'a RegistryInfo> = self
                    .registries
                    .iter()
                    .filter(|r| {
                        r.registry_type == *ty
                            && if gitconfig {
                                git::clonable(r)
                            } else {
                                is_candidate(r)
                            }
                    })
                    .collect();
                // `--pick generic=b` puts b's rules first: mise stops at the
                // first match, so b wins every upstream two mirrors share.
                if let Some(pick) = self.opts.picks.get(*ty) {
                    all.sort_by_key(|r| &r.name != pick);
                }
                for (t, n) in read.managed.iter().flat_map(|m| &m.registries) {
                    if t == ty && !all.iter().any(|r| &r.name == n) {
                        gone = true;
                        notes.push(format!(
                            "{ty} registry {n} is no longer listed; `setup remove` to stop using the instance"
                        ));
                    }
                }
                chosen.extend(all.into_iter().map(|r| (*ty, r)));
                continue;
            }
            let own = read.managed.as_ref().and_then(|m| m.name_for(ty));
            let (resolution, note) =
                resolve(ty, self.registries, &self.opts.picks, own, &self.marked)?;
            notes.extend(note);
            match resolution {
                Resolution::One(r) => chosen.push((*ty, r)),
                Resolution::None => gone |= own.is_some(),
                Resolution::Ambiguous(names) => {
                    ambiguous.push(format!("{ty}: {}", names.join(", ")));
                }
            }
        }
        Ok((chosen, ambiguous, notes, gone))
    }

    fn base(&self, r: &RegistryInfo) -> Result<String> {
        base_url(r, self.opts)
    }

    /// The managed block's body, or `None` when there is nothing to write. An
    /// error is this target's conflict.
    fn body(
        &mut self,
        id: TargetId,
        chosen: &Chosen<'_>,
        read: &ReadTarget,
        marker: &mut Marker,
        p: &mut TargetPlan,
    ) -> Result<Option<String>> {
        match id {
            TargetId::EnvSh => self.env_sh_body(chosen, p),
            TargetId::Mise if chosen.is_empty() => Ok(None),
            TargetId::Mise => self.mise_body(chosen, p),
            TargetId::Gitconfig => {
                let mut rules = Vec::new();
                for &(_, r) in chosen {
                    rules.extend(git::rules(r, &self.base(r)?)?);
                }
                Ok(git::gitconfig_body(&rules))
            }
            _ => {
                let Some(&(_, r)) = chosen.first() else {
                    return Ok(None);
                };
                let base = self.base(r)?;
                match id {
                    TargetId::Maven | TargetId::Nuget => {
                        self.maven_nuget_body(id, r, &base, read, marker)
                    }
                    TargetId::Terraformrc => terraformrc_body(&base),
                    TargetId::Composer => composer_body(&base),
                    TargetId::Nix => nix_body(r, &base, p),
                    _ => Ok(Some(render_body(id, &base))),
                }
            }
        }
    }

    /// The state, and the file's next content, once the body is known. A
    /// failure — the user's part of a TOML file does not parse — is this
    /// target's conflict.
    fn finish(
        &self,
        p: TargetPlan,
        t: &Target,
        read: &ReadTarget,
        marker: Marker,
        body: Option<String>,
    ) -> TargetPlan {
        let fallback = p.clone();
        self.try_finish(p, t, read, marker, body)
            .unwrap_or_else(|e| {
                let mut p = fallback;
                p.conflict(format!("{e:#}"));
                p
            })
    }

    fn try_finish(
        &self,
        mut p: TargetPlan,
        t: &Target,
        read: &ReadTarget,
        mut marker: Marker,
        body: Option<String>,
    ) -> Result<TargetPlan> {
        p.latin1 = read.latin1;
        if read.edited {
            p.conflict(format!(
                "{} was edited since `setup apply` wrote it, so it is left alone; {}",
                t.path.display(),
                match t.shape {
                    Shape::Block =>
                        "delete its two marker lines to keep it as yours, or the whole block to have it rewritten",
                    Shape::DropIn =>
                        "delete its first line to keep it as yours, or the file to have it rewritten",
                }
            ));
            p.snippet = body;
            return Ok(p);
        }
        let content = read.current.as_deref().unwrap_or("");
        let Some(body) = body else {
            // A block with nothing left to resolve is kept: `remove` takes it out.
            p.state = State::NoRegistry;
            if read.managed.is_some() {
                p.state = State::Orphaned;
                p.detail.get_or_insert_with(|| {
                    format!(
                        "{} names no registry the server still lists; kept — `setup remove` to take it out",
                        t.path.display()
                    )
                });
            }
            return Ok(p);
        };

        // The exact lines apply would write, already there without markers:
        // pasted from the Setup Guide, or a block a client rewrote without its
        // comments. Nothing tells the two apart, so they are never taken over
        // — the file already does what apply would, and stays the user's.
        let bare = (read.managed.is_none() && client_rewrites(p.target))
            .then(|| find_run(content, &body))
            .flatten()
            .map(|span| without(content, span));
        let user = bare.as_deref().unwrap_or(&read.user);

        if let Some(why) = self
            .conflict(p.target, t, read, user, &p.env, &body)?
            .or_else(|| yaml_key_clash(&t.path, user, &body))
        {
            p.conflict(why);
            p.snippet = Some(body);
            return Ok(p);
        }
        if bare.is_some() {
            p.state = State::UpToDate;
            p.detail = Some(format!(
                "{} already has these lines outside batlehub markers; left as yours \
                 (`remove` will not touch them)",
                t.path.display()
            ));
            return Ok(p);
        }

        let next = match t.shape {
            Shape::DropIn => {
                marker.created = true;
                render_drop_in(&marker, t.comment, &body)
            }
            Shape::Block => splice(
                read.current.as_deref(),
                t.comment,
                marker,
                &body,
                p.target == TargetId::ShellRc,
            )?,
        };
        if p.target.is_toml() {
            if let Err(e) = toml::from_str::<toml::Table>(&next) {
                p.conflict(format!(
                    "{} would not parse as TOML with the block added (an inline table \
                     defining the same keys?): {}",
                    t.path.display(),
                    e.message()
                ));
                p.snippet = Some(body);
                return Ok(p);
            }
        }
        encode(&t.path, &next, read.latin1)?;
        p.state = match (&read.current, read.managed.is_some()) {
            (Some(c), true) if *c == next => State::UpToDate,
            (_, true) => State::Drifted,
            (_, false) => State::Absent,
        };
        p.next = Some(next);
        Ok(p)
    }
}

/// A top-level YAML key the block would add and the user's part already has
/// (yarn's `unsafeHttpWhitelist`, written only for a plain-HTTP registry):
/// YAML refuses a key twice, so appending would break the whole file.
fn yaml_key_clash(path: &Path, user: &str, body: &str) -> Option<String> {
    if path.extension().is_none_or(|e| e != "yml") {
        return None;
    }
    body.lines()
        .filter_map(|l| l.strip_suffix(':').filter(|k| !k.starts_with(' ')))
        .find(|key| user.lines().any(|l| l.starts_with(&format!("{key}:"))))
        .map(|key| format!("{} already sets {key}", path.display()))
}

/// `line` sets `key` (`key = value`, spaces optional).
fn is_key(line: &str, key: &str) -> bool {
    line.split_once('=').is_some_and(|(k, _)| k.trim() == key)
}

/// The first of `files`, other than `own`, whose content `pred` accepts.
fn first_file_with<'f>(
    files: &'f [PathBuf],
    own: &Path,
    pred: impl Fn(&str) -> bool,
) -> Option<&'f PathBuf> {
    files
        .iter()
        .find(|f| !same_file(f, own) && std::fs::read_to_string(f).is_ok_and(|c| pred(&c)))
}

/// A value a client's own init script exports when it found none: not the
/// user's choice. `sdkman-init.sh` sets both of its API variables only when
/// they are empty, so a shell started before `apply` carries its defaults.
fn is_client_default(name: &str, value: &str) -> bool {
    matches!(
        (name, value.trim_end_matches('/')),
        ("SDKMAN_CANDIDATES_API", "https://api.sdkman.io/2")
            | ("SDKMAN_BROKER_API", "https://broker.sdkman.io")
    )
}

/// The rc file's own lines, for the `export VAR=` override scan. An rc file
/// that cannot be read or whose block is broken has no lines to scan; the rc
/// target reports the breakage itself.
fn rc_user_part(env: &Env) -> String {
    rc_path(env)
        .and_then(|path| read_text(&path).ok().flatten())
        .and_then(|(c, _)| user_part(&c, Comment::Hash).ok())
        .unwrap_or_default()
}

/// The `export K='v'` lines of an `env.sh` this module wrote, unquoted.
pub fn exports_of(content: &str) -> Vec<(String, String)> {
    content
        .lines()
        .filter_map(|l| {
            let (k, v) = l.strip_prefix("export ")?.split_once('=')?;
            let v = v.strip_prefix('\'')?.strip_suffix('\'')?;
            Some((k.to_owned(), v.replace(r"'\''", "'")))
        })
        .collect()
}

/// The variables the `env.sh` on this machine exports, when it is ours —
/// what `setup env` prints when the server cannot be reached.
///
/// The output is `eval`ed: a file edited since it was written is not trusted,
/// and only the variable names `apply` writes are printed.
pub fn cached_env(env: &Env) -> Option<Vec<(String, String)>> {
    let content = std::fs::read_to_string(env_sh_path(env)).ok()?;
    let marker = drop_in_marker(&content, Comment::Hash)?;
    if marker.sum.is_none() || marker.edited(drop_in_body(&content)) {
        return None;
    }
    Some(
        exports_of(&content)
            .into_iter()
            // The sum is no defence (anyone who can edit the file can
            // recompute it): what is printed is checked as `apply` writes it,
            // a known name and a plain http(s) URL.
            .filter(|(k, v)| env_var_client(k).is_some() && is_plain_http_url(v))
            .collect(),
    )
}

/// What `setup env` may do with the `env.sh` on disk without the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cached {
    /// Print these.
    Usable(Vec<(String, String)>),
    /// The process already holds another value for one of the names — an
    /// override the planned path refuses (exit 6) too: print nothing.
    Overridden(String),
    /// No trusted file, or one for another server.
    Unusable,
}

/// [`cached_env`], checked: with a `server`, every URL is one of its
/// registries ([`is_instance_url`]); and no variable already holds another
/// non-empty value.
pub fn cached_env_for(env: &Env, server: Option<&str>) -> Cached {
    let Some(vars) = cached_env(env).filter(|v| !v.is_empty()) else {
        return Cached::Unusable;
    };
    if server.is_some_and(|s| vars.iter().any(|(_, v)| !is_instance_url(v, s))) {
        return Cached::Unusable;
    }
    let overridden = vars.iter().find_map(|(k, v)| {
        env.vars
            .get(k)
            .filter(|cur| !cur.is_empty() && *cur != v && !is_client_default(k, cur))
            .map(|cur| format!("${k} is already set to {cur}"))
    });
    match overridden {
        Some(why) => Cached::Overridden(why),
        None => Cached::Usable(vars),
    }
}

/// The env-only client a variable `apply` writes belongs to.
pub fn env_var_client(name: &str) -> Option<ClientId> {
    if RUSTUP_VARS.contains(&name) {
        Some(ClientId::Rustup)
    } else if NODEDIST_VARS.contains(&name) {
        Some(ClientId::Node)
    } else if SDKMAN_VARS.contains(&name) {
        Some(ClientId::Sdkman)
    } else {
        None
    }
}

/// npm reads its configuration from the environment case-insensitively.
fn npm_var<'v>(env: &'v Env, key: &str) -> Option<(&'v str, &'v str)> {
    env.vars
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(k, v)| (k.as_str(), v.as_str()))
}

/// `key` exported from the rc file's own lines, in any case (npm's rule): the
/// name as written there.
fn rc_exports_any_case(rc_user: &str, key: &str, body: &str, target: &Path) -> Option<String> {
    rc_user.lines().find_map(|l| {
        let (k, v) = l.trim().strip_prefix("export ")?.split_once('=')?;
        (k.eq_ignore_ascii_case(key) && !agrees(v.trim_matches(['"', '\'']), body, target))
            .then(|| k.to_owned())
    })
}

/// A variable that changes nothing the block does: empty, the very URL the
/// block writes (`export GOPROXY=` pasted from `setup detect`), or a
/// config-file variable naming the file the block is written to.
fn agrees(value: &str, body: &str, target: &Path) -> bool {
    let value = value.trim();
    if value.is_empty() {
        return true;
    }
    let same_url = value.contains("://")
        && body
            .split(|c: char| c.is_whitespace() || matches!(c, '"' | '=' | ','))
            .any(|tok| tok.trim_end_matches('/') == value.trim_end_matches('/'));
    same_url || same_file(Path::new(value), target)
}

/// Both paths name one file (through a symlink, say). A missing path names
/// nothing.
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// pnpm's global config files (`pnpm config set` writes `rc`, pnpm 11+
/// `auth.ini`), read before `~/.npmrc`.
fn pnpm_global_rcs(env: &Env) -> Vec<PathBuf> {
    let dirs = [
        env.config_dir.join("pnpm"),
        env.home.join("Library/Preferences/pnpm"),
    ];
    dirs.iter()
        .flat_map(|d| [d.join("rc"), d.join("auth.ini")])
        .collect()
}

/// The `[settings]` table of every other mise config file loaded with the
/// drop-in at `own`: the global config, `config.local.toml` and the other
/// `conf.d` files. mise keeps a table like `url_replacements` *whole* from the
/// last file that sets it, so any of them sharing a key with the drop-in
/// silently disables one side.
fn mise_other_settings(env: &Env, own: &Path) -> Vec<(PathBuf, toml::Table)> {
    let dir = mise_dir(env);
    let mut paths = vec![
        env.vars
            .get("MISE_GLOBAL_CONFIG_FILE")
            .filter(|p| !p.is_empty())
            .map_or_else(|| dir.join("config.toml"), PathBuf::from),
        dir.join("config.local.toml"),
    ];
    if let Ok(entries) = std::fs::read_dir(dir.join("conf.d")) {
        let mut more: Vec<PathBuf> = entries
            .filter_map(|e| Some(e.ok()?.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "toml") && p != own)
            .collect();
        more.sort();
        paths.extend(more);
    }
    paths
        .into_iter()
        .filter_map(|p| {
            let doc: toml::Table = toml::from_str(&std::fs::read_to_string(&p).ok()?).ok()?;
            let settings = doc.get("settings")?.as_table()?.clone();
            Some((p, settings))
        })
        .collect()
}

impl PlanCtx<'_> {
    /// A setting outside the block that the block would fight: in the file
    /// itself (RFC 0038 §4.3, first table), or one that overrides the file
    /// (second table). `user` is the part of the file the user owns.
    fn conflict(
        &self,
        id: TargetId,
        t: &Target,
        read: &ReadTarget,
        user: &str,
        env_out: &[(String, String)],
        body: &str,
    ) -> Result<Option<String>> {
        let cx = ConflictCtx {
            env: self.env,
            rc_user: self.rc_user.as_str(),
            server: self.opts.server,
            path: t.path.display(),
            unmanaged_file: read.current.is_some() && read.managed.is_none(),
            user,
            body,
            t,
            read,
            env_out,
        };
        match id {
            TargetId::Cargo => cargo_conflict(&cx),
            TargetId::Npmrc => npmrc_conflict(&cx),
            TargetId::Yarnrc => yarnrc_conflict(&cx),
            TargetId::Pip => pip_conflict(&cx),
            TargetId::Uv => uv_conflict(&cx),
            TargetId::Go => go_conflict(&cx),
            TargetId::Mise => mise_conflict(&cx),
            TargetId::EnvSh => env_sh_conflict(&cx),
            TargetId::Nuget => nuget_conflict(&cx),
            TargetId::Condarc => condarc_conflict(&cx),
            TargetId::Gemrc => gemrc_conflict(&cx),
            TargetId::Terraformrc => terraformrc_conflict(&cx),
            TargetId::Ansible => ansible_conflict(&cx),
            TargetId::Nix => nix_conflict(&cx),
            // Whole files only (see `ConflictCtx::whole_file`), with no override to check.
            TargetId::Maven | TargetId::Fish | TargetId::Composer => Ok(cx.whole_file()),
            TargetId::ShellRc
            | TargetId::Helm
            | TargetId::Gitconfig
            | TargetId::Apt
            | TargetId::Dnf
            | TargetId::Pacman
            | TargetId::Apk
            | TargetId::Devfile => Ok(None),
        }
    }
}

/// What a conflict check reads: the target, its user part, the body it would
/// get, and where an override could come from.
struct ConflictCtx<'a> {
    env: &'a Env,
    /// The managed rc file's own lines, for the `export VAR=` scan.
    rc_user: &'a str,
    server: &'a str,
    path: std::path::Display<'a>,
    unmanaged_file: bool,
    /// The part of the file the user owns.
    user: &'a str,
    body: &'a str,
    t: &'a Target,
    read: &'a ReadTarget,
    env_out: &'a [(String, String)],
}

impl<'a> ConflictCtx<'a> {
    fn lines(&self) -> impl Iterator<Item = &'a str> {
        self.user.lines().map(str::trim)
    }

    /// A whole file, so ours only when apply created it.
    fn whole_file(&self) -> Option<String> {
        let path = &self.path;
        self.unmanaged_file
            .then(|| format!("{path} exists and was not written by batlehub setup"))
    }

    /// Overrides: a variable in the environment, or exported from the rc file
    /// `--shell-rc` manages. One exported from any other dotfile is not seen.
    fn exported(&self, name: &str) -> Option<String> {
        if let Some(v) = self.env.vars.get(name) {
            return Some(v.clone());
        }
        self.rc_user.lines().find_map(|l| {
            l.trim()
                .strip_prefix("export ")?
                .strip_prefix(name)?
                .strip_prefix('=')
                .map(|v| v.trim_matches(['"', '\'']).to_owned())
        })
    }

    fn var(&self, names: &[&str]) -> Option<String> {
        let path = &self.path;
        names
            .iter()
            .find(|n| {
                self.exported(n)
                    .is_some_and(|v| !agrees(&v, self.body, &self.t.path))
            })
            .map(|n| format!("${n} is set and overrides {path}"))
    }
}

// ── Bodies ────────────────────────────────────────────────────────────────────

/// The block for a single-registry target. The URL shapes are the console's
/// (`ui/src/config/registryTypes.ts`); the 0005-bis drift gate compares the
/// console with the docs only, so `rendered_blocks` below is what pins these.
pub(crate) fn render_body(id: TargetId, base: &str) -> String {
    match id {
        TargetId::Cargo => format!(
            "[source.crates-io]\n\
             replace-with = \"batlehub\"\n\
             \n\
             [source.batlehub]\n\
             registry = \"sparse+{base}/registry/\"\n\
             \n\
             [registries.batlehub]\n\
             index = \"sparse+{base}/registry/\""
        ),
        TargetId::Npmrc => format!("registry={base}/"),
        // yarn 4 refuses a plain-HTTP registry it was not told to trust
        // (YN0081), and `apply` writes one only for loopback or
        // `--insecure-http`: the host goes on the allow-list with it.
        TargetId::Yarnrc if base.starts_with("http://") => format!(
            "npmRegistryServer: \"{base}/\"\nunsafeHttpWhitelist:\n  - \"{}\"",
            url_host(base).unwrap_or_default()
        ),
        TargetId::Yarnrc => format!("npmRegistryServer: \"{base}/\""),
        // pip ignores a plain-HTTP index on a host it does not trust.
        TargetId::Pip if base.starts_with("http://") => format!(
            "[global]\nindex-url = {base}/simple/\ntrusted-host = {}",
            url_host(base).unwrap_or_default()
        ),
        TargetId::Pip => format!("[global]\nindex-url = {base}/simple/"),
        TargetId::Uv => format!(
            "[[index]]\n\
             name = \"batlehub\"\n\
             url = \"{base}/simple/\"\n\
             default = true"
        ),
        // No `,direct`: a module the instance refuses must fail, not be fetched
        // around it. No GOSUMDB: go proxies the checksum database through
        // GOPROXY on its own (`$GOPROXY/sumdb/sum.golang.org/supported`).
        TargetId::Go => format!("GOPROXY={base}"),
        // `nodefaults` as the console writes it: no `defaults` channel to
        // fall back to for what the instance withholds.
        TargetId::Condarc => format!("channels:\n  - {base}\n  - nodefaults"),
        TargetId::Gemrc => format!(":sources:\n- {base}/"),
        // No `direct {}`: a provider the instance refuses must fail, not be
        // fetched around it.
        TargetId::Terraformrc => format!(
            "provider_installation {{\n  network_mirror {{\n    url = \"{base}/\"\n  }}\n}}"
        ),
        // `server_list` names the servers used, in order: this one alone
        // keeps every resolve on the instance.
        TargetId::Ansible => format!(
            "[galaxy]\nserver_list = batlehub\n\n[galaxy_server.batlehub]\nurl = {base}/galaxy/api/"
        ),
        // Sorted before cache.nixos.org (40; lower wins).
        TargetId::Nix => format!("extra-substituters = {base}/nix?priority=30"),
        // The rest of the object the marker's `"//"` key opens. Packagist
        // off: a package the instance withholds must not resolve from it.
        TargetId::Composer => format!(
            "  \"repositories\": {{\n    \"batlehub\": {{\n      \"type\": \"composer\",\n      \
             \"url\": \"{base}/\"\n    }},\n    \"packagist.org\": false\n  }}\n}}"
        ),
        _ => String::new(),
    }
}

/// The user NuGet.Config: `<clear />` removes nuget.org, else the instance
/// would only be first in a list that still holds it. NuGet refuses a
/// plain-HTTP source unless that source allows it.
fn render_nuget(name: &str, base: &str) -> String {
    let insecure = if base.starts_with("http://") {
        " allowInsecureConnections=\"true\""
    } else {
        ""
    };
    format!(
        "<configuration>\n\
         \x20 <packageSources>\n\
         \x20   <clear />\n\
         \x20   <add key=\"{name}\" value=\"{base}/nuget/v3/index.json\" protocolVersion=\"3\"{insecure} />\n\
         \x20 </packageSources>\n\
         </configuration>"
    )
}

/// A print arm's display path, why it is printed, and the snippet: the
/// console's (`ui/src/config/registryTypes.ts`), anonymous, for `mode`.
fn render_print(
    id: TargetId,
    name: &str,
    base: &str,
    mode: &str,
) -> (String, &'static str, String) {
    let publish = matches!(mode, "local" | "hybrid");
    match id {
        TargetId::Apt => {
            let reg = format!("{base}/deb");
            let list = format!("/etc/apt/sources.list.d/{name}.list");
            let snippet = if publish {
                format!(
                    "curl -fsSL {reg}/key.gpg | sudo tee /usr/share/keyrings/{name}.asc >/dev/null\n\
                     echo \"deb [signed-by=/usr/share/keyrings/{name}.asc] {reg} stable main\" \\\n  \
                     | sudo tee {list}\n\
                     sudo apt update"
                )
            } else {
                format!(
                    "KEYRING=/usr/share/keyrings/debian-archive-keyring.gpg   # ubuntu: ubuntu-archive-keyring.gpg\n\
                     echo \"deb [signed-by=$KEYRING] {reg} stable main\" \\\n  \
                     | sudo tee {list}\n\
                     sudo apt update"
                )
            };
            (list, "/etc/apt is root's, so setup prints the source to add", snippet)
        }
        TargetId::Dnf => {
            let reg = format!("{base}/rpm");
            let file = format!("/etc/yum.repos.d/{name}.repo");
            let gpg = if publish {
                format!("repo_gpgcheck=1\ngpgcheck=0\ngpgkey={reg}/repodata/repomd.xml.key")
            } else {
                "repo_gpgcheck=0\ngpgcheck=0".to_owned()
            };
            let snippet = format!(
                "sudo tee {file} >/dev/null <<'EOF'\n[{name}]\nname={name}\nbaseurl={reg}\nenabled=1\n{gpg}\nEOF"
            );
            (file, "/etc/yum.repos.d is root's, so setup prints the repository to add", snippet)
        }
        TargetId::Pacman => {
            let sig = if publish {
                "SigLevel = Required DatabaseOptional\n# Unsigned local repo (no repo_signing key): use instead:\n# SigLevel = Optional TrustAll"
            } else {
                "SigLevel = Required DatabaseOptional  # verify with the upstream's keyring"
            };
            (
                "/etc/pacman.conf".to_owned(),
                "/etc/pacman.conf is root's: add this section to it (the name must match the registry)",
                format!("[{name}]\nServer = {base}/pacman/$arch\n{sig}"),
            )
        }
        TargetId::Apk => {
            let reg = format!("{base}/apk");
            let snippet = if publish {
                format!("echo {reg} >> /etc/apk/repositories")
            } else {
                format!("{reg}/v3.22/main\n{reg}/v3.22/community")
            };
            (
                "/etc/apk/repositories".to_owned(),
                "/etc/apk/repositories is root's: add these lines to it",
                snippet,
            )
        }
        _ => (
            "CheCluster".to_owned(),
            "Che's CheCluster is cluster configuration, for its admin; odo takes the preference",
            format!(
                "spec:\n  components:\n    devfileRegistry:\n      externalDevfileRegistries:\n        \
                 - url: {base}/\n\nodo preference add registry batlehub {base}/"
            ),
        ),
    }
}

fn render_maven(name: &str, base: &str, mirror_of: &str) -> String {
    format!(
        "<settings>\n\
         \x20 <mirrors>\n\
         \x20   <mirror>\n\
         \x20     <id>batlehub-{name}</id>\n\
         \x20     <name>BatleHub Maven Proxy</name>\n\
         \x20     <url>{base}/maven2/</url>\n\
         \x20     <mirrorOf>{mirror_of}</mirrorOf>\n\
         \x20   </mirror>\n\
         \x20 </mirrors>\n\
         </settings>"
    )
}

const RUSTUP_VARS: [&str; 2] = ["RUSTUP_DIST_SERVER", "RUSTUP_UPDATE_ROOT"];

const SDKMAN_VARS: [&str; 2] = ["SDKMAN_CANDIDATES_API", "SDKMAN_BROKER_API"];

/// The variables nvm, fnm, n and node-gyp read for a node mirror, in that
/// order — the one list `setup env` and `registry suggest --client-env` share.
pub(crate) const NODEDIST_VARS: [&str; 4] = [
    "NVM_NODEJS_ORG_MIRROR",
    "FNM_NODE_DIST_MIRROR",
    "N_NODE_MIRROR",
    "NODEJS_ORG_MIRROR",
];

/// The variables an env-only registry needs, as the console prints them.
fn env_vars_for(registry_type: &str, base: &str) -> Vec<(String, String)> {
    match registry_type {
        "rustup" => vec![
            ("RUSTUP_DIST_SERVER".to_owned(), format!("{base}/rustup")),
            (
                "RUSTUP_UPDATE_ROOT".to_owned(),
                format!("{base}/rustup/rustup"),
            ),
        ],
        "nodedist" => NODEDIST_VARS
            .iter()
            .map(|k| ((*k).to_owned(), format!("{base}/nodedist")))
            .collect(),
        // Read by `sdkman-init.sh` only when already set, so the rc block —
        // put above the line sourcing it — must export them first.
        "sdkman" => vec![
            ("SDKMAN_CANDIDATES_API".to_owned(), format!("{base}/sdkman")),
            (
                "SDKMAN_BROKER_API".to_owned(),
                format!("{base}/sdkman/broker"),
            ),
        ],
        _ => vec![],
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum EnvShell {
    Sh,
    Fish,
}

pub fn render_env(vars: &[(String, String)], shell: EnvShell) -> String {
    vars.iter()
        .map(|(k, v)| match shell {
            EnvShell::Sh => format!("export {k}={}\n", shell_quote(v)),
            EnvShell::Fish => format!("set -gx {k} {}\n", shell_quote(v)),
        })
        .collect()
}

/// `env.sh`'s path as the rc line spells it: from `"$HOME"` when it is under
/// the home directory, so a home mounted elsewhere still finds it; quoted
/// absolute otherwise.
fn rc_source_path(env: &Env) -> String {
    let path = env_sh_path(env);
    match path.strip_prefix(&env.home).ok().and_then(Path::to_str) {
        Some(rel) if !rel.contains(['"', '$', '`', '\\', '!']) => format!("\"$HOME/{rel}\""),
        _ => shell_quote(&path.to_string_lossy()),
    }
}

/// Single-quote for sh and fish alike; a URL never carries a `'` (base_url
/// refuses one), but a home directory might.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

// ── Writing ───────────────────────────────────────────────────────────────────

/// Write `content` to `path` atomically — a sibling temp file of its own,
/// fsync, rename — keeping the original's mode. The temp file is created with
/// that mode, so a `0600` `~/.npmrc` holding a token is never copied into a
/// world-readable file, and with a name no concurrent run shares. A file the
/// user made read-only is refused, not replaced; a file that cannot be
/// replaced (a bind mount, Che's `subPath` automount) is written in place.
/// A hard link is broken by the rename.
///
/// A symlink (a dotfile manager's) is written through to its target, never
/// replaced by a regular file — unless the target belongs to someone other
/// than the link's owner: as root with a user's `HOME`, a `~/.bashrc` linked
/// to `/root/.bashrc` would otherwise have root append a line sourcing a file
/// the user can write. A dangling link creates its target.
pub fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);

    let path = resolve_link(path)?;
    let dir = path
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", path.display()))?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let name = path
        .file_name()
        .ok_or_else(|| anyhow!("{} has no file name", path.display()))?
        .to_string_lossy();
    let tmp = dir.join(format!(
        ".{name}.batlehub-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let original = std::fs::metadata(&path).ok();
    #[cfg(unix)]
    if let Some(m) = &original {
        use std::os::unix::fs::PermissionsExt;
        if m.permissions().mode() & 0o222 == 0 {
            bail!("{} is read-only; left alone", path.display());
        }
    }
    let result = (|| -> Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            opts.mode(
                original
                    .as_ref()
                    .map_or(0o666, |m| m.permissions().mode() & 0o7777),
            );
        }
        let mut f = opts.open(&tmp)?;
        if let Some(m) = &original {
            f.set_permissions(m.permissions())?;
        }
        f.write_all(content)?;
        f.sync_all()?;
        match std::fs::rename(&tmp, &path) {
            // EBUSY: a mount point cannot be renamed over.
            Err(e) if e.raw_os_error() == Some(16) => {
                std::fs::write(&path, content)?;
                // The content is in place; a leftover temp file is litter, not a failure.
                std::fs::remove_file(&tmp).ok();
            }
            r => r?,
        }
        Ok(())
    })();
    if result.is_err() {
        // Best-effort cleanup: the write error is what the caller needs to see.
        std::fs::remove_file(&tmp).ok();
    }
    result.with_context(|| format!("writing {}", path.display()))
}

/// The file a write to `path` lands in: `path` itself, or a symlink's target
/// (created when dangling), refused when owned by another user than the link.
/// Only the last component is checked: running as root with a user's `HOME`,
/// where a symlinked parent would matter, is refused up front
/// ([`check_not_root_for_another`]).
fn resolve_link(path: &Path) -> Result<PathBuf> {
    if !path.is_symlink() {
        return Ok(path.to_owned());
    }
    let target = match std::fs::canonicalize(path) {
        Ok(t) => t,
        Err(_) => {
            let link = std::fs::read_link(path)
                .with_context(|| format!("resolving {}", path.display()))?;
            path.parent().map_or(link.clone(), |p| p.join(&link))
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let link = std::fs::symlink_metadata(path)?;
        if let Ok(meta) = std::fs::metadata(&target) {
            if meta.uid() != link.uid() {
                bail!(
                    "{} links to {}, which another user owns; refusing to write through it",
                    path.display(),
                    target.display()
                );
            }
        }
    }
    Ok(target)
}

/// Delete `path`. Through a symlink, the target goes and the link stays: the
/// link is the user's (a dotfile manager's), the file is what `apply`
/// created through it.
fn delete(path: &Path) -> Result<()> {
    let path = resolve_link(path)?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("deleting {}", path.display())),
    }
}

/// Write `next` to `path`, or delete it for `None`.
fn write_or_delete(path: &Path, next: Option<&str>, latin1: bool) -> Result<()> {
    match next {
        Some(content) => write_atomic(path, &encode(path, content, latin1)?),
        None => delete(path),
    }
}

/// Refuse to write as root into a home root does not own. Every path here
/// is the user's to plant — a `~/.config` symlinked to `/etc/xdg`, a
/// `~/.bashrc` to a file in `/etc/profile.d` — and following them as root
/// writes system files. A devcontainer hook runs `apply` as the user
/// (`su -c`, `runuser`), not as root.
pub fn check_not_root_for_another(env: &Env) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let euid = rustix::process::geteuid().as_raw();
        let home_owner = std::fs::metadata(&env.home)
            .with_context(|| format!("reading {}", env.home.display()))?
            .uid();
        if euid == 0 && home_owner != 0 {
            bail!(
                "running as root with HOME={} (owned by uid {home_owner}): run setup as that \
                 user (`runuser -u <user> -- batlehub-cli setup …`), not as root",
                env.home.display()
            );
        }
    }
    Ok(())
}

/// Apply one plan entry: write its next content, or delete the file.
pub fn apply_one(p: &TargetPlan) -> Result<()> {
    write_or_delete(&p.path, p.next.as_deref(), p.latin1)
}

/// A path in `--json` output: serde refuses a non-UTF-8 one, and `json!`
/// panics on the refusal — after the files were written.
pub fn lossy_path<S: serde::Serializer>(p: &Path, s: S) -> std::result::Result<S::Ok, S::Error> {
    s.serialize_str(&p.to_string_lossy())
}

/// What `remove` does to one file.
#[derive(Debug, Clone, Serialize)]
pub struct Removal {
    #[serde(serialize_with = "lossy_path")]
    pub path: PathBuf,
    /// `None`: the file is deleted.
    #[serde(skip)]
    pub next: Option<String>,
    pub deletes: bool,
    #[serde(skip)]
    pub current: String,
    #[serde(skip)]
    latin1: bool,
}

/// Every managed part on this machine, what the file becomes without it, and
/// what was left alone and why. Needs no server: the markers say everything.
/// `server`, when known, only lets `remove` point out a file a client
/// stripped of its markers — which it does not edit: without the registry
/// list it cannot tell our line from one the user wrote.
///
/// Both rc files and go's env file are looked at whatever this process can
/// see of the shell or of go (`remove` runs from hooks with neither), unless
/// `GOENV=off` now hides go's. A file that cannot be read or has broken
/// markers, and a block or drop-in edited since it was written, are reported
/// and left alone; the others are still removed. `--only`/`--skip` select
/// files as `apply` does: `--only rustup` takes out `env.sh`, node's
/// variables with it.
pub fn removals(
    env: &Env,
    only: &[ClientId],
    skip: &[ClientId],
    server: Option<&str>,
) -> (Vec<Removal>, Vec<String>) {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut warnings = Vec::new();
    // Path-routed (`{server}/proxy/…`) or on a registry's own host.
    let points_at_server = |content: &str| {
        server.is_some_and(|s| {
            content
                .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '='))
                .any(|tok| is_instance_url(tok, s))
        })
    };
    for id in ALL_TARGETS {
        let clients = match id {
            TargetId::Yarnrc => vec![ClientId::Yarn],
            _ => id.clients(env),
        };
        if !touches(only, skip, &clients) {
            continue;
        }
        for t in targets(id, env, true) {
            if !seen.insert(t.path.clone()) {
                continue;
            }
            let (content, latin1) = match read_text(&t.path) {
                Ok(Some(c)) => c,
                Ok(None) => continue,
                Err(e) => {
                    warnings.push(format!("{e:#}; left alone"));
                    continue;
                }
            };
            let left_alone = |why: &str| format!("{} {why}; left alone", t.path.display());
            let next = match t.shape {
                Shape::DropIn => match drop_in_marker(&content, t.comment) {
                    // The marker pushed off the first line (an XML declaration
                    // prepended to settings.xml): edited, so said, not skipped.
                    None if content.lines().any(|l| is_start_line(t.comment, l)) => {
                        warnings.push(left_alone(
                            "has the batlehub marker below its first line, so it was edited since `setup apply` wrote it — delete it by hand if it is no longer wanted",
                        ));
                        continue;
                    }
                    None => continue,
                    Some(m) if m.edited(drop_in_body(&content)) => {
                        warnings.push(left_alone(
                            "was edited since `setup apply` wrote it — delete it by hand if it is no longer wanted",
                        ));
                        continue;
                    }
                    Some(_) => None,
                },
                Shape::Block => match find_block(&content, t.comment) {
                    Err(e) => {
                        warnings.push(left_alone(&format!("{e} — fix the markers by hand")));
                        continue;
                    }
                    Ok(Some(span))
                        if span.marker.edited(&content[span.body_start..span.body_end]) =>
                    {
                        warnings.push(left_alone(
                            "has a batlehub block edited since `setup apply` wrote it — delete it by hand if it is no longer wanted",
                        ));
                        continue;
                    }
                    Ok(Some(_)) => match unsplice(&content, t.comment) {
                        Ok(n) => n,
                        Err(e) => {
                            warnings.push(left_alone(&e.to_string()));
                            continue;
                        }
                    },
                    Ok(None) => {
                        if client_rewrites(id) && points_at_server(&content) {
                            warnings.push(left_alone(
                                "points at the server but has no batlehub markers (written by hand, or the client rewrote it) — delete those lines by hand if they are no longer wanted",
                            ));
                        }
                        continue;
                    }
                },
            };
            out.push(Removal {
                deletes: next.is_none(),
                path: t.path,
                next,
                current: content,
                latin1,
            });
        }
    }
    (out, warnings)
}

pub fn remove_one(r: &Removal) -> Result<()> {
    write_or_delete(&r.path, r.next.as_deref(), r.latin1)
}

/// A minimal diff: the lines that go and the lines that come. A splice only
/// ever replaces one contiguous span, so the common prefix and suffix are the
/// whole context there is.
pub fn diff(path: &Path, old: &str, new: Option<&str>) -> String {
    let new = new.unwrap_or("");
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let head = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let tail = a[head..]
        .iter()
        .rev()
        .zip(b[head..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let mut out = format!(
        "--- {0}\n+++ {0}\n@@ line {1} @@\n",
        path.display(),
        head + 1
    );
    for l in &a[head..a.len() - tail] {
        out.push_str(&format!("-{l}\n"));
    }
    for l in &b[head..b.len() - tail] {
        out.push_str(&format!("+{l}\n"));
    }
    out
}

#[cfg(test)]
mod tests;
