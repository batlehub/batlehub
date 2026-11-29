//! The clients a mise config declares (RFC 0053 §4.2 rules 5 to 7).
//!
//! `setup apply` runs before `mise install` in a fresh workspace, so a client
//! mise is about to install is not on `PATH` yet. The tools named in mise's
//! own config files count as installed instead. The files are parsed, never
//! executed, and detection only ever adds a client: a file that does not
//! parse is mise's to report.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::local::client_setup::ClientId;

/// The project files mise reads in each directory of the chain.
const PROJECT_FILES: &[&str] = &[
    "mise.toml",
    "mise.local.toml",
    ".mise.toml",
    ".mise.local.toml",
    ".config/mise.toml",
    ".config/mise/config.toml",
    ".tool-versions",
];

/// Where mise's config lives for one process: the global directory `setup`
/// already writes to, the system directory, `$HOME` and the working
/// directory.
pub struct Sources<'a> {
    pub home: &'a Path,
    pub global_dir: PathBuf,
    /// `$MISE_GLOBAL_CONFIG_FILE`, when set.
    pub global_file: Option<PathBuf>,
    pub system_dir: PathBuf,
    pub cwd: Option<PathBuf>,
}

/// Each declared client, with the tool keys that declared it, in the order
/// they were read.
pub fn declared(src: &Sources<'_>) -> BTreeMap<ClientId, Vec<String>> {
    let mut out: BTreeMap<ClientId, Vec<String>> = BTreeMap::new();
    let mut add = |tools: Vec<String>, global: bool| {
        for tool in tools {
            for client in clients_for(&tool) {
                // Rule 7: `env.sh` must not depend on the shell's directory.
                if *client == ClientId::Rustup && !global {
                    continue;
                }
                let names = out.entry(*client).or_default();
                if !names.contains(&tool) {
                    names.push(tool.clone());
                }
            }
        }
    };
    for file in project_chain(src) {
        add(tools_in(&file), false);
    }
    for file in global_and_system(src) {
        add(tools_in(&file), true);
    }
    out
}

/// From the working directory up to `/`, stopping before `$HOME`, whose own
/// files are the global ones.
fn project_chain(src: &Sources<'_>) -> Vec<PathBuf> {
    let Some(cwd) = &src.cwd else {
        return Vec::new();
    };
    cwd.ancestors()
        .take_while(|d| *d != src.home)
        .flat_map(|d| PROJECT_FILES.iter().map(move |f| d.join(f)))
        .collect()
}

fn global_and_system(src: &Sources<'_>) -> Vec<PathBuf> {
    let mut files = vec![
        src.global_file
            .clone()
            .unwrap_or_else(|| src.global_dir.join("config.toml")),
        src.global_dir.join("config.local.toml"),
    ];
    files.extend(conf_d(&src.global_dir));
    files.push(src.home.join(".tool-versions"));
    files.push(src.system_dir.join("config.toml"));
    files.extend(conf_d(&src.system_dir));
    files
}

fn conf_d(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir.join("conf.d"))
        .into_iter()
        .flatten()
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "toml"))
        .collect();
    files.sort();
    files
}

/// The tool keys of one file: `[tools]` of a TOML file, the first word of
/// each line of a `.tool-versions`.
fn tools_in(file: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    if file.file_name().is_some_and(|n| n == ".tool-versions") {
        return text
            .lines()
            .filter_map(|l| l.split('#').next()?.split_whitespace().next())
            .map(|name| match name {
                // asdf's plugin names for the same tools.
                "nodejs" => "node".to_owned(),
                "golang" => "go".to_owned(),
                other => other.to_owned(),
            })
            .collect();
    }
    toml::from_str::<toml::Table>(&text)
        .ok()
        .and_then(|doc| {
            doc.get("tools")?
                .as_table()
                .map(|t| t.keys().cloned().collect())
        })
        .unwrap_or_default()
}

/// Rule 6: the backend prefix first, whose package manager mise runs, then
/// the short name (`aqua:pnpm/pnpm` is `pnpm`).
pub fn clients_for(tool: &str) -> &'static [ClientId] {
    use ClientId::*;
    // `ubi:owner/name[exe=x]`: the options are not part of the name.
    let tool = tool.split('[').next().unwrap_or(tool);
    let name = match tool.split_once(':') {
        Some(("npm", _)) => return &[Npm],
        Some(("pypi" | "pipx", _)) => return &[Pip],
        Some(("go", _)) => return &[Go],
        Some(("cargo", _)) => return &[Cargo],
        Some(("gem", _)) => return &[Gem],
        Some(("dotnet", _)) => return &[Nuget],
        // mise drives rattler in-process: no `.condarc` is read.
        Some(("conda", _)) => return &[],
        Some((_, rest)) => rest.rsplit('/').next().unwrap_or(rest),
        None => tool,
    };
    match name {
        "node" => &[Npm],
        "pnpm" => &[Pnpm],
        "bun" => &[Bun],
        "python" => &[Pip],
        "uv" => &[Uv],
        "go" => &[Go],
        "rust" => &[Cargo, Rustup],
        "maven" => &[Maven],
        "ruby" => &[Gem],
        "dotnet" => &[Nuget],
        "terraform" | "opentofu" => &[Terraform],
        "helm" => &[Helm],
        "conda" | "micromamba" => &[Conda],
        "php" | "composer" => &[Composer],
        "ansible" | "ansible-core" => &[Galaxy],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use ClientId::*;

    #[test]
    fn rule_6_one_case_per_row() {
        let cases: &[(&str, &[ClientId])] = &[
            ("node", &[Npm]),
            ("core:node", &[Npm]),
            ("npm:prettier", &[Npm]),
            ("pnpm", &[Pnpm]),
            ("aqua:pnpm/pnpm", &[Pnpm]),
            ("bun", &[Bun]),
            ("python", &[Pip]),
            ("pypi:black", &[Pip]),
            ("pipx:black", &[Pip]),
            ("aqua:astral-sh/uv", &[Uv]),
            ("go", &[Go]),
            ("go:golang.org/x/tools/gopls", &[Go]),
            ("rust", &[Cargo, Rustup]),
            ("cargo:ripgrep", &[Cargo]),
            ("aqua:apache/maven", &[Maven]),
            ("ruby", &[Gem]),
            ("gem:rake", &[Gem]),
            ("dotnet", &[Nuget]),
            ("dotnet:dotnet-ef", &[Nuget]),
            ("aqua:hashicorp/terraform", &[Terraform]),
            ("opentofu", &[Terraform]),
            ("helm", &[Helm]),
            ("micromamba", &[Conda]),
            ("conda:numpy", &[]),
            ("php", &[Composer]),
            ("ansible", &[Galaxy]),
            ("github:junegunn/fzf", &[]),
            ("ubi:cli/cli[exe=gh]", &[]),
            ("java", &[]),
        ];
        for (tool, want) in cases {
            assert_eq!(clients_for(tool), *want, "{tool}");
        }
    }

    fn sources(home: &Path, cwd: PathBuf) -> Sources<'_> {
        Sources {
            home,
            global_dir: home.join(".config/mise"),
            global_file: None,
            system_dir: home.join("etc-mise"),
            cwd: Some(cwd),
        }
    }

    #[test]
    fn the_chain_stops_at_home_and_rust_gives_rustup_only_globally() {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let project = home.join("src/app");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("mise.toml"),
            "[tools]\nrust = \"1\"\n\"npm:prettier\" = \"3\"\n",
        )
        .unwrap();
        std::fs::write(project.join(".tool-versions"), "nodejs 22 # lts\n").unwrap();
        // Above $HOME: not part of the chain.
        std::fs::write(dir.path().join("mise.toml"), "[tools]\npython = \"3\"\n").unwrap();
        // A file that does not parse is skipped, not fatal.
        std::fs::create_dir_all(home.join("src")).unwrap();
        std::fs::write(home.join("src/mise.toml"), "[tools\n").unwrap();

        let got = declared(&sources(&home, project.clone()));
        assert_eq!(
            got.get(&Npm).unwrap(),
            &vec!["npm:prettier".to_owned(), "node".to_owned()]
        );
        assert!(got.contains_key(&Cargo));
        assert!(
            !got.contains_key(&Rustup),
            "project rust must not reach env.sh"
        );
        assert!(!got.contains_key(&Pip), "the chain stops before $HOME");

        // The same tool in the global file: rustup too.
        std::fs::create_dir_all(home.join(".config/mise/conf.d")).unwrap();
        std::fs::write(
            home.join(".config/mise/conf.d/x.toml"),
            "[tools]\nrust = \"1\"\n",
        )
        .unwrap();
        // And the system directory.
        std::fs::create_dir_all(home.join("etc-mise/conf.d")).unwrap();
        std::fs::write(
            home.join("etc-mise/conf.d/00-bootstrap.toml"),
            "[tools]\nhelm = \"3\"\n",
        )
        .unwrap();
        let got = declared(&sources(&home, project));
        assert!(got.contains_key(&Rustup));
        assert!(got.contains_key(&Helm));
    }
}
