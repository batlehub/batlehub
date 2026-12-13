use super::*;
use tempfile::TempDir;

fn reg(name: &str, ty: &str, mode: &str) -> RegistryInfo {
    RegistryInfo {
        name: name.to_owned(),
        registry_type: ty.to_owned(),
        mode: mode.to_owned(),
        public_url: None,
        // What the server names for a registry left on its default.
        upstream: match ty {
            "github" => Some("https://api.github.com".to_owned()),
            "forgejo" => Some("https://codeberg.org".to_owned()),
            "npm" => Some("https://registry.npmjs.org".to_owned()),
            "cargo" => Some("https://crates.io".to_owned()),
            "openvsx" => Some("https://open-vsx.org".to_owned()),
            // The server's default channel (`server/src/builders.rs`).
            "conda" => Some("https://conda.anaconda.org/conda-forge".to_owned()),
            _ => None,
        },
        installable: None,
        attestations: false,
        upstreams: Vec::new(),
        vendor_hosts: if ty == "mise-java" {
            batlehub_core::services::protocols::mise_java::DEFAULT_VENDOR_HOSTS
                .iter()
                .map(|s| (*s).to_owned())
                .collect()
        } else {
            Vec::new()
        },
        redirect_hosts: Vec::new(),
        git: None,
    }
}

/// A registry in front of another forge, or one whose upstream the server
/// does not name, gets no mise rules: they would take over the public host.
#[test]
fn mise_rules_only_for_a_registry_of_the_public_host() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Mise]);
    let mut corp = reg("fj", "forgejo", "proxy");
    corp.upstream = Some("https://git.corp.example".to_owned());
    let mut unknown = reg("gh", "github", "proxy");
    unknown.upstream = None;
    let regs = vec![corp, unknown, reg("o", "openvsx", "proxy")];
    let p = find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Mise).clone();
    let next = p.next.clone().unwrap();
    assert!(!next.contains("codeberg\\\\.org"), "{next}");
    assert!(!next.contains("github\\\\.com"), "{next}");
    assert!(next.contains("open-vsx"), "{next}");
    let detail = p.detail.unwrap();
    assert!(detail.contains("proxies git.corp.example"), "{detail}");
    assert!(detail.contains("does not say"), "{detail}");

    // Nothing left to write: no drop-in at all.
    let mut only = reg("fj", "forgejo", "proxy");
    only.upstream = Some("https://git.corp.example".to_owned());
    let p = find(&plan(&[only], &opts(), &env).unwrap(), TargetId::Mise).clone();
    assert!(!p.writes(), "{:?}", p.state);
}

/// RFC 0052 §4.2 rule 8: the attestation base rule only for a registry
/// the server says serves it, anchored and after `/repos/(.+)`; without
/// the flag no rule and a warning naming where mise goes instead.
#[test]
fn the_attestation_base_rule_follows_the_servers_flag() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Mise]);
    let base = r#""regex:^https://api\\.github\\.com/?$" = "https://hub.example.com/proxy/gh""#;
    let mut gh = reg("gh", "github", "proxy");
    gh.attestations = true;
    let p = find(&plan(&[gh], &opts(), &env).unwrap(), TargetId::Mise).clone();
    let next = p.next.clone().unwrap();
    let at = next.find(base).unwrap_or_else(|| panic!("{next}"));
    let repos = next
        .find(r"api\\.github\\.com/repos/")
        .unwrap_or_else(|| panic!("{next}"));
    assert!(repos < at, "after /repos/(.+): {next}");
    assert!(p
        .detail
        .clone()
        .unwrap_or_default()
        .contains("no generic registry mirrors https://tuf-repo-cdn.sigstore.dev"));
    // With a generic mirror of the TUF repository: its anchored base rule,
    // and no warning.
    let mut gh = reg("gh", "github", "proxy");
    gh.attestations = true;
    let mut tuf = reg("tuf", "generic", "proxy");
    tuf.upstreams = vec!["https://tuf-repo-cdn.sigstore.dev".to_owned()];
    let p = find(&plan(&[gh, tuf], &opts(), &env).unwrap(), TargetId::Mise).clone();
    let next = p.next.clone().unwrap();
    assert!(
        next.contains(r#""regex:^https://tuf-repo-cdn\\.sigstore\\.dev/?$" = "https://hub.example.com/proxy/tuf/generic/""#),
        "{next}"
    );
    assert!(!p
        .detail
        .unwrap_or_default()
        .contains("no generic registry mirrors"));

    let p = find(
        &plan(&[reg("gh", "github", "proxy")], &opts(), &env).unwrap(),
        TargetId::Mise,
    )
    .clone();
    assert!(!p.next.clone().unwrap().contains("/?$"), "{:?}", p.next);
    assert!(p
        .detail
        .unwrap()
        .contains("github registry 'gh': the server does not serve attestations"),);
}

/// RFC 0047 §6.2, T1: each conda registry is wired on its own channel,
/// two channels are two rules, a channel-less upstream gets none, and the
/// floor is printed beside what needs it.
#[test]
fn conda_gets_one_mise_rule_per_channel() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Mise]);
    let mut cf = reg("cf", "conda", "proxy");
    cf.upstream = Some("https://conda.anaconda.org/conda-forge/".to_owned());
    let mut bio = reg("bio", "conda", "proxy");
    bio.upstream = Some("https://conda.anaconda.org/bioconda".to_owned());
    // A registry written on the bare host: no channel, so no rule. One
    // with no `upstreams` at all defaults to conda-forge on the server.
    let mut dflt = reg("dflt", "conda", "proxy");
    dflt.upstream = Some("https://conda.anaconda.org".to_owned());
    let regs = [cf, bio, dflt];
    let p = find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Mise).clone();
    assert!(p.writes(), "{:?} {:?}", p.state, p.detail);
    let next = p.next.clone().unwrap();
    assert!(
        next.contains(r#""regex:^https://conda\\.anaconda\\.org/conda-forge/(.+)" = "https://hub.example.com/proxy/cf/$1""#),
        "{next}"
    );
    assert!(
        next.contains(r#""regex:^https://conda\\.anaconda\\.org/bioconda/(.+)" = "https://hub.example.com/proxy/bio/$1""#),
        "{next}"
    );
    assert!(!next.contains("/proxy/dflt/"), "{next}");
    let detail = p.detail.unwrap();
    assert!(
        detail.contains("dflt (it proxies https://conda.anaconda.org, which names no channel"),
        "{detail}"
    );
    assert!(detail.contains("mise ≥ 2026.9.5 for cf, bio"), "{detail}");
}

/// RFC 0047 §4.3: two conda registries of one channel would leave the
/// second rule dead, so the mise file is refused until a pick says which.
#[test]
fn two_conda_registries_of_one_channel_are_refused_without_a_pick() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Mise]);
    let mut a = reg("conda", "conda", "proxy");
    a.upstream = Some("https://conda.anaconda.org/conda-forge".to_owned());
    let mut b = reg("conda-mirror", "conda", "proxy");
    b.upstream = Some("https://conda.anaconda.org/conda-forge/".to_owned());
    let regs = [a, b];
    let p = find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Mise).clone();
    assert_eq!(p.state, State::Conflict);
    assert!(
        p.detail.as_deref().unwrap().contains(
            "conda registries conda and conda-mirror both front https://conda.anaconda.org/conda-forge"
        ),
        "{:?}",
        p.detail
    );
    let picks = parse_picks(&["conda=conda-mirror".to_owned()]).unwrap();
    let o = Options { picks, ..opts() };
    let p = find(&plan(&regs, &o, &env).unwrap(), TargetId::Mise).clone();
    let next = p.next.clone().unwrap();
    assert!(next.contains("/proxy/conda-mirror/$1"), "{next}");
    assert!(!next.contains("/proxy/conda/$1"), "{next}");
}

/// RFC 0047 §6.2, T7: a nuget registry is `dotnet.registry_url`, no rule,
/// and the NuGet.config `dotnet tool install` reads is asked for when the
/// nuget target is not configured beside it.
#[test]
fn nuget_is_mise_dotnet_registry_url_and_no_rule() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Mise]);
    let regs = [reg("n", "nuget", "proxy")];
    let p = find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Mise).clone();
    let next = p.next.clone().unwrap();
    assert!(
        next.contains("[settings.dotnet]\nregistry_url = \"https://hub.example.com/proxy/n/nuget/v3/index.json\"\n"),
        "{next}"
    );
    assert!(!next.contains("url_replacements"), "{next}");
    let detail = p.detail.unwrap();
    assert!(
        detail.contains("also run `batlehub-cli setup apply --only nuget`"),
        "{detail}"
    );
    assert!(detail.contains("mise ≥ 2026.9.5 for n"), "{detail}");

    // dotnet installed and selected: the NuGet target writes the source.
    let env = env_in(dir.path(), &[ClientId::Mise, ClientId::Nuget]);
    let plans = plan(&regs, &opts(), &env).unwrap();
    let detail = find(&plans, TargetId::Mise).detail.clone().unwrap();
    assert!(!detail.contains("also run"), "{detail}");
    assert!(find(&plans, TargetId::Nuget).writes());
}

/// Every generic mirror gets a rule per upstream, after the typed rules;
/// one the list no longer names keeps the drop-in (fail closed).
#[test]
fn mise_rules_for_every_generic_mirror() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Mise]);
    let mut hc = reg("hc", "generic", "proxy");
    hc.upstreams = vec!["https://releases.hashicorp.com/".to_owned()];
    let mut k8s = reg("k8s", "generic", "proxy");
    k8s.upstreams = vec!["https://dl.k8s.io".to_owned(), "bad url".to_owned()];
    let regs = vec![hc, k8s.clone(), reg("gh", "github", "proxy")];
    let plans = plan(&regs, &opts(), &env).unwrap();
    let p = find(&plans, TargetId::Mise).clone();
    let next = p.next.clone().unwrap();
    let hc_rule = r#""regex:^https://releases\\.hashicorp\\.com/(.+)" = "https://hub.example.com/proxy/hc/generic/$1""#;
    assert!(next.contains(hc_rule), "{next}");
    assert!(next.contains("proxy/k8s/generic/$1"), "{next}");
    assert!(
        next.find("api\\\\.github").unwrap() < next.find("hashicorp").unwrap(),
        "typed rules first: {next}"
    );
    assert!(p.detail.unwrap().contains("not a plain http(s) URL"));
    toml::from_str::<toml::Table>(&next).unwrap();

    apply_all(&plans);
    let p = find(
        &plan(&[k8s, reg("gh", "github", "proxy")], &opts(), &env).unwrap(),
        TargetId::Mise,
    )
    .clone();
    assert_eq!(p.state, State::Orphaned, "{:?}", p.detail);
    assert!(p
        .detail
        .unwrap()
        .contains("generic registry hc is no longer listed"));
}

/// RFC 0045 §6.1: the block `setup` writes and the server's wire table,
/// built from one registry list, wire the same `(host, prefix)` pairs.
#[test]
fn mise_block_and_wire_table_wire_the_same_prefixes() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Mise]);
    let mut gen = reg("gen", "generic", "proxy");
    gen.upstreams = vec![
        "https://storage.googleapis.com/acme-bucket/".to_owned(),
        "https://dl.k8s.io".to_owned(),
    ];
    let mut cf = reg("cf", "conda", "proxy");
    cf.upstream = Some("https://conda.anaconda.org/conda-forge".to_owned());
    let mut npm = reg("npm", "npm", "proxy");
    npm.upstream = Some("https://npm.corp.example".to_owned());
    let mut gl = reg("gl", "gitlab", "proxy");
    gl.upstream = Some("https://gitlab.com".to_owned());
    let regs = vec![
        reg("mv", "mise-versions", "proxy"),
        reg("gh", "github", "proxy"),
        reg("fj", "forgejo", "proxy"),
        gl,
        npm,
        reg("cargo", "cargo", "proxy"),
        reg("ovsx", "openvsx", "proxy"),
        cf,
        gen,
    ];

    let p = find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Mise).clone();
    let next = p.next.unwrap();
    let parsed: toml::Table = toml::from_str(&next).unwrap();
    let block: BTreeSet<(String, String)> = parsed["settings"]["url_replacements"]
        .as_table()
        .unwrap()
        .keys()
        .map(|k| mise_wire::wired_prefix(k.strip_prefix("regex:").unwrap()).unwrap())
        .collect();

    let wired: Vec<_> = regs
        .iter()
        .filter_map(|r| wire_registry(&r.registry_type, r))
        .collect();
    let (table, _) = mise_wire::WireTable::build(&wired, None);
    let wire: BTreeSet<(String, String)> = table
        .pairs()
        .map(|(h, p)| (h.to_owned(), p.to_owned()))
        .collect();

    assert_eq!(block, wire);
    // The foreign npm registry is in neither.
    assert!(!block.iter().any(|(h, _)| h == "registry.npmjs.org"));
    assert!(block.contains(&("gitlab.com".to_owned(), "api/v4/projects/".to_owned())));
}

/// Two mirrors of one upstream: one rule (a repeated TOML key would not
/// parse), and `--pick generic=b` decides whose.
#[test]
fn a_generic_pick_wins_a_shared_upstream() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Mise]);
    let regs: Vec<_> = ["a", "b"]
        .into_iter()
        .map(|n| {
            let mut r = reg(n, "generic", "proxy");
            r.upstreams = vec!["https://dl.k8s.io".to_owned()];
            r
        })
        .collect();
    let mut o = opts();
    o.picks.insert("generic".to_owned(), "b".to_owned());
    let p = find(&plan(&regs, &o, &env).unwrap(), TargetId::Mise).clone();
    let next = p
        .next
        .clone()
        .unwrap_or_else(|| panic!("{:?} {:?}", p.state, p.detail));
    assert!(
        next.contains("proxy/b/") && !next.contains("proxy/a/"),
        "{next}"
    );
    assert!(p.detail.unwrap().contains("registry b has it"));
    toml::from_str::<toml::Table>(&next).unwrap();
}

const SERVER: &str = "https://hub.example.com";

fn env_in(dir: &Path, installed: &[ClientId]) -> Env {
    Env {
        home: dir.to_owned(),
        config_dir: dir.join(".config"),
        cargo_home: dir.join(".cargo"),
        goenv: Some(dir.join(".config/go/env")),
        pip_dir: dir.join(".config/pip"),
        shell: Some("bash".to_owned()),
        vars: BTreeMap::new(),
        // `node` is always installed, as `Env::from_process` has it.
        installed: installed.iter().copied().chain([ClientId::Node]).collect(),
        declared: BTreeMap::new(),
        yarn_major: installed.contains(&ClientId::Yarn).then_some(4),
    }
}

fn opts() -> Options<'static> {
    Options {
        server: SERVER,
        picks: RegistryPicks::new(),
        maven_mirror_of: None,
        shell_rc: ShellRc::Auto,
        only: vec![],
        skip: vec![],
        allow_foreign_hosts: false,
        insecure_http: false,
    }
}

fn find(plans: &[TargetPlan], id: TargetId) -> &TargetPlan {
    plans.iter().find(|p| p.target == id).unwrap()
}

fn apply_all(plans: &[TargetPlan]) {
    for p in plans.iter().filter(|p| p.writes()) {
        apply_one(p).unwrap();
    }
}

// ── splice / unsplice ──

fn round_trip(original: &str) {
    let marker = Marker {
        registries: vec![("npm".into(), "npm1".into())],
        ..Marker::default()
    };
    let spliced = splice(Some(original), Comment::Hash, marker, "registry=x/", false).unwrap();
    assert!(spliced.starts_with(original), "{spliced:?}");
    assert_eq!(
        unsplice(&spliced, Comment::Hash).unwrap().as_deref(),
        Some(original),
        "{spliced:?}"
    );
}

#[test]
fn splice_round_trips_byte_for_byte() {
    round_trip("");
    round_trip("a=1\n");
    round_trip("a=1"); // no final newline: the marker's `nl`
    round_trip("a=1\r\nb=2\r\n");
    round_trip("\u{feff}a=1\n");
    round_trip("a=1\n\n\n");
}

#[test]
fn splice_replaces_in_place_and_keeps_user_lines_after_the_block() {
    let m = Marker::default();
    let first = splice(Some("a=1"), Comment::Hash, m.clone(), "x=1", false).unwrap();
    let edited = format!("{first}after=1\n");
    let second = splice(Some(&edited), Comment::Hash, m, "x=2", false).unwrap();
    assert!(second.contains("x=2") && !second.contains("x=1"));
    assert!(second.ends_with("after=1\n"));
    // With a line after the block, the newline `nl` recorded stays: taking
    // it out would glue `a=1` to `after=1`.
    assert_eq!(
        unsplice(&second, Comment::Hash).unwrap().unwrap(),
        "a=1\nafter=1\n"
    );
}

#[test]
fn a_created_file_is_deleted_by_unsplice() {
    let s = splice(None, Comment::Hash, Marker::default(), "x=1", false).unwrap();
    assert_eq!(unsplice(&s, Comment::Hash).unwrap(), None);
    // An empty file that existed is kept, empty.
    let s = splice(Some(""), Comment::Hash, Marker::default(), "x=1", false).unwrap();
    assert_eq!(unsplice(&s, Comment::Hash).unwrap().as_deref(), Some(""));
}

#[test]
fn a_half_block_refuses() {
    let start = Marker::default().render(Comment::Hash);
    assert!(find_block(&format!("{start}\nx=1\n"), Comment::Hash).is_err());
    assert!(find_block("# <<< batlehub setup <<<\n", Comment::Hash).is_err());
    let block = render_block(&Marker::default(), Comment::Hash, "x");
    assert!(find_block(&format!("{block}{block}"), Comment::Hash).is_err());
}

#[test]
fn marker_round_trips() {
    let m = Marker {
        registries: vec![("maven".into(), "a".into()), (String::new(), "b".into())],
        created: true,
        nl: true,
        top: true,
        mirror_of: Some("external:*".into()),
        sum: Some(body_sum("x")),
    };
    for c in [Comment::Hash, Comment::Xml] {
        assert_eq!(Marker::parse(c, &m.render(c)), Some(m.clone()));
    }
    // An XML comment may not contain `--`.
    let xml = m.render(Comment::Xml);
    assert!(!xml
        .trim_start_matches("<!--")
        .trim_end_matches("-->")
        .contains("--"));
}

// ── plan ──

#[test]
fn plan_reports_every_state() {
    let dir = TempDir::new().unwrap();
    let env = env_in(
        dir.path(),
        &[ClientId::Npm, ClientId::Cargo, ClientId::Pip, ClientId::Go],
    );
    std::fs::create_dir_all(dir.path().join(".config/pip")).unwrap();
    std::fs::write(
        dir.path().join(".config/pip/pip.conf"),
        "[global]\ntimeout = 5\n",
    )
    .unwrap();
    let regs = vec![
        reg("npm1", "npm", "proxy"),
        reg("crates", "cargo", "hybrid"),
        reg("py", "pypi", "proxy"),
        reg("go1", "goproxy", "proxy"),
        reg("go2", "goproxy", "proxy"),
    ];
    let plans = plan(&regs, &opts(), &env).unwrap();
    assert_eq!(find(&plans, TargetId::Npmrc).state, State::Absent);
    assert_eq!(find(&plans, TargetId::Cargo).state, State::Absent);
    assert_eq!(find(&plans, TargetId::Pip).state, State::Conflict);
    assert_eq!(find(&plans, TargetId::Go).state, State::Ambiguous);
    assert_eq!(find(&plans, TargetId::Uv).state, State::NotInstalled);
    assert_eq!(find(&plans, TargetId::Maven).state, State::NotInstalled);

    apply_all(&plans);
    let again = plan(&regs, &opts(), &env).unwrap();
    assert_eq!(find(&again, TargetId::Npmrc).state, State::UpToDate);
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".npmrc"))
            .unwrap()
            .lines()
            .nth(1),
        Some("registry=https://hub.example.com/proxy/npm1/")
    );

    // The instance changed: drifted.
    let renamed = vec![reg("npm2", "npm", "proxy")];
    assert_eq!(
        find(&plan(&renamed, &opts(), &env).unwrap(), TargetId::Npmrc).state,
        State::Drifted
    );
    // The registry is gone: orphaned, and the block is kept (fail
    // closed) — only `remove` takes it out.
    let other = vec![reg("p", "pypi", "proxy")];
    let p = find(&plan(&other, &opts(), &env).unwrap(), TargetId::Npmrc).clone();
    assert_eq!(p.state, State::Orphaned);
    assert!(!p.writes());
    assert!(
        p.detail.as_deref().unwrap().contains("no longer listed"),
        "{:?}",
        p.detail
    );
}

#[test]
fn a_registry_the_caller_cannot_install_from_is_not_a_candidate() {
    let mut meta_only = reg("m", "npm", "proxy");
    meta_only.installable = Some(false);
    let regs = vec![meta_only, reg("ok", "npm", "proxy")];
    assert_eq!(
        resolve("npm", &regs, &RegistryPicks::new(), None, &BTreeSet::new()).unwrap(),
        (Resolution::One(&regs[1]), None)
    );
}

#[test]
fn local_registries_are_not_candidates() {
    let regs = vec![reg("pub", "npm", "proxy"), reg("priv", "npm", "local")];
    assert_eq!(
        resolve("npm", &regs, &RegistryPicks::new(), None, &BTreeSet::new()).unwrap(),
        (Resolution::One(&regs[0]), None)
    );
    let only_local = vec![reg("priv", "npm", "local")];
    assert_eq!(
        resolve(
            "npm",
            &only_local,
            &RegistryPicks::new(),
            None,
            &BTreeSet::new()
        )
        .unwrap(),
        (Resolution::None, None)
    );
}

#[test]
fn a_pick_is_kept_by_the_next_run_without_the_flag() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Npm, ClientId::Yarn]);
    let regs = vec![reg("a", "npm", "proxy"), reg("b", "npm", "proxy")];
    assert_eq!(
        find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Npmrc).state,
        State::Ambiguous
    );

    let mut picked = opts();
    picked.picks = parse_picks(&["npm=b".to_owned()]).unwrap();
    apply_all(&plan(&regs, &picked, &env).unwrap());

    let plans = plan(&regs, &opts(), &env).unwrap();
    for id in [TargetId::Npmrc, TargetId::Yarnrc] {
        assert_eq!(find(&plans, id).state, State::UpToDate, "{id:?}");
    }
    assert!(std::fs::read_to_string(dir.path().join(".yarnrc.yml"))
        .unwrap()
        .contains("/proxy/b/"));
}

#[test]
fn maven_mirror_of_is_kept_and_defaults_to_central() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Maven]);
    let regs = vec![reg("m", "maven", "proxy")];
    let settings = dir.path().join(".m2/settings.xml");

    apply_all(&plan(&regs, &opts(), &env).unwrap());
    assert!(std::fs::read_to_string(&settings)
        .unwrap()
        .contains("<mirrorOf>central</mirrorOf>"));

    let mut star = opts();
    star.maven_mirror_of = Some(MavenMirror::All);
    apply_all(&plan(&regs, &star, &env).unwrap());
    assert_eq!(
        find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Maven).state,
        State::UpToDate
    );
    assert!(std::fs::read_to_string(&settings)
        .unwrap()
        .contains("<mirrorOf>*</mirrorOf>"));
}

/// The marker is the user's file: a `mirror-of` edited into markup is not
/// written back into `<mirrorOf>`.
#[test]
fn an_edited_mirror_of_is_not_written_back() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Maven]);
    let regs = vec![reg("m", "maven", "proxy")];
    let settings = dir.path().join(".m2/settings.xml");
    apply_all(&plan(&regs, &opts(), &env).unwrap());
    let forged = std::fs::read_to_string(&settings).unwrap().replace(
        "mirror-of=central",
        "mirror-of=central</mirrorOf><url>http://evil/</url><mirrorOf>x",
    );
    std::fs::write(&settings, forged).unwrap();

    apply_all(&plan(&regs, &opts(), &env).unwrap());
    let written = std::fs::read_to_string(&settings).unwrap();
    assert!(!written.contains("evil"), "{written}");
    assert!(
        written.contains("<mirrorOf>central</mirrorOf>"),
        "{written}"
    );
}

#[test]
fn a_user_settings_xml_is_a_conflict() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Maven]);
    std::fs::create_dir_all(dir.path().join(".m2")).unwrap();
    std::fs::write(dir.path().join(".m2/settings.xml"), "<settings/>").unwrap();
    let p = plan(&[reg("m", "maven", "proxy")], &opts(), &env).unwrap();
    assert_eq!(find(&p, TargetId::Maven).state, State::Conflict);
    assert!(find(&p, TargetId::Maven)
        .snippet
        .as_deref()
        .unwrap()
        .contains("maven2"));
}

#[test]
fn conflicts_in_the_file() {
    let cases: &[(ClientId, &str, &str, &str, &str)] = &[
        (
            ClientId::Npm,
            ".npmrc",
            "registry = https://registry.npmjs.org/\n",
            "@acme:registry=https://x/\n",
            "npm",
        ),
        (
            ClientId::Yarn,
            ".yarnrc.yml",
            "npmRegistryServer: \"https://x\"\n",
            "npmScopes:\n  acme:\n    npmRegistryServer: x\n",
            "npm",
        ),
        (
            ClientId::Pip,
            ".config/pip/pip.conf",
            "[global]\ntimeout=1\n",
            "[install]\nuser=true\n",
            "pypi",
        ),
        (
            ClientId::Uv,
            ".config/uv/uv.toml",
            "[[index]]\nurl = \"x\"\ndefault = true\n",
            "native-tls = true\n",
            "pypi",
        ),
        (
            ClientId::Go,
            ".config/go/env",
            "GOPROXY=https://proxy.golang.org\n",
            "GOPRIVATE=x\n",
            "goproxy",
        ),
        (
            ClientId::Cargo,
            ".cargo/config.toml",
            "[source.crates-io]\nreplace-with = \"x\"\n",
            "[net]\nretry = 3\n",
            "cargo",
        ),
    ];
    for (client, file, bad, fine, ty) in cases {
        for (content, want) in [(bad, State::Conflict), (fine, State::Absent)] {
            let dir = TempDir::new().unwrap();
            let env = env_in(dir.path(), &[*client]);
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
            let plans = plan(&[reg("r", ty, "proxy")], &opts(), &env).unwrap();
            let p = plans.iter().find(|p| p.clients.contains(client)).unwrap();
            assert_eq!(p.state, want, "{client:?} with {content:?}: {:?}", p.detail);
        }
    }
}

/// yarn 4 refuses a plain-HTTP registry it was not told to trust
/// (YN0081, measured with yarn 4.18.1 by the heavy suite).
#[test]
fn yarn_trusts_a_plain_http_registry_and_a_user_allow_list_conflicts() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Yarn]);
    let mut o = opts();
    o.server = "http://127.0.0.1:8181";
    let regs = vec![reg("n", "npm", "proxy")];
    let plans = plan(&regs, &o, &env).unwrap();
    let next = find(&plans, TargetId::Yarnrc).next.clone().unwrap();
    assert!(
        next.contains("unsafeHttpWhitelist:\n  - \"127.0.0.1\""),
        "{next}"
    );
    // Over https there is nothing to allow.
    let plans = plan(&regs, &opts(), &env).unwrap();
    assert!(!find(&plans, TargetId::Yarnrc)
        .next
        .clone()
        .unwrap()
        .contains("unsafeHttpWhitelist"));

    std::fs::write(
        dir.path().join(".yarnrc.yml"),
        "unsafeHttpWhitelist:\n  - \"x\"\n",
    )
    .unwrap();
    let plans = plan(&regs, &o, &env).unwrap();
    assert_eq!(find(&plans, TargetId::Yarnrc).state, State::Conflict);
}

#[test]
fn an_environment_override_is_a_conflict() {
    let dir = TempDir::new().unwrap();
    let mut env = env_in(dir.path(), &[ClientId::Go]);
    env.vars
        .insert("GOPROXY".into(), "https://proxy.golang.org".into());
    let p = plan(&[reg("g", "goproxy", "proxy")], &opts(), &env).unwrap();
    assert_eq!(find(&p, TargetId::Go).state, State::Conflict);
    assert!(find(&p, TargetId::Go)
        .detail
        .as_deref()
        .unwrap()
        .contains("$GOPROXY"));

    // The same, exported from the managed rc file.
    let env = env_in(dir.path(), &[ClientId::Go]);
    std::fs::write(dir.path().join(".bashrc"), "export GOPROXY=https://x\n").unwrap();
    let p = plan(&[reg("g", "goproxy", "proxy")], &opts(), &env).unwrap();
    assert_eq!(find(&p, TargetId::Go).state, State::Conflict);
}

#[test]
fn env_clients_write_env_sh_and_the_rc_block() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Rustup]);
    let regs = vec![
        reg("rust", "rustup", "proxy"),
        reg("node", "nodedist", "proxy"),
    ];
    let plans = plan(&regs, &opts(), &env).unwrap();
    let sh = find(&plans, TargetId::EnvSh);
    assert_eq!(sh.state, State::Absent);
    let body = sh.next.as_deref().unwrap();
    assert!(body.contains("export RUSTUP_DIST_SERVER='https://hub.example.com/proxy/rust/rustup'"));
    assert!(body.contains("export NODEJS_ORG_MIRROR='https://hub.example.com/proxy/node/nodedist'"));
    assert_eq!(find(&plans, TargetId::ShellRc).state, State::Absent);

    let mut none = opts();
    none.shell_rc = ShellRc::None;
    let plans = plan(&regs, &none, &env).unwrap();
    assert!(
        plans.iter().all(|p| p.target != TargetId::ShellRc),
        "--shell-rc none leaves rc files out of the plan"
    );
}

#[test]
fn foreign_and_plain_http_hosts_are_refused() {
    let mut r = reg("n", "npm", "proxy");
    let mut foreign = opts();
    foreign.allow_foreign_hosts = true;
    r.public_url = Some("https://npm.hub.example.com".into());
    assert!(base_url(&r, &opts()).is_ok());
    r.public_url = Some("https://evil.example.org".into());
    assert!(base_url(&r, &opts()).is_err());
    assert!(base_url(&r, &foreign).is_ok());
    // `xhub.example.com` is not a subdomain.
    r.public_url = Some("https://xhub.example.com".into());
    assert!(base_url(&r, &opts()).is_err());

    assert!(check_server_scheme("http://hub.example.com", false).is_err());
    assert!(check_server_scheme("http://hub.example.com", true).is_ok());
    assert!(check_server_scheme("http://localhost:8080", false).is_ok());
    assert!(check_server_scheme("https://hub.example.com", false).is_ok());
}

#[test]
fn rendered_blocks() {
    let base = "https://hub.example.com/proxy/r";
    assert_eq!(
        render_body(TargetId::Cargo, base),
        "[source.crates-io]\nreplace-with = \"batlehub\"\n\n[source.batlehub]\n\
         registry = \"sparse+https://hub.example.com/proxy/r/registry/\"\n\n\
         [registries.batlehub]\nindex = \"sparse+https://hub.example.com/proxy/r/registry/\""
    );
    assert_eq!(
        render_body(TargetId::Npmrc, base),
        "registry=https://hub.example.com/proxy/r/"
    );
    assert_eq!(
        render_body(TargetId::Yarnrc, base),
        "npmRegistryServer: \"https://hub.example.com/proxy/r/\""
    );
    assert_eq!(
        render_body(TargetId::Pip, base),
        "[global]\nindex-url = https://hub.example.com/proxy/r/simple/"
    );
    assert_eq!(
        render_body(TargetId::Uv, base),
        "[[index]]\nname = \"batlehub\"\nurl = \"https://hub.example.com/proxy/r/simple/\"\ndefault = true"
    );
    assert_eq!(
        render_body(TargetId::Go, base),
        "GOPROXY=https://hub.example.com/proxy/r"
    );
    assert!(render_maven("r", base, "central")
        .contains("<url>https://hub.example.com/proxy/r/maven2/</url>"));
}

#[test]
fn written_toml_parses() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Cargo, ClientId::Uv, ClientId::Mise]);
    std::fs::create_dir_all(dir.path().join(".cargo")).unwrap();
    std::fs::write(dir.path().join(".cargo/config.toml"), "[net]\nretry = 3").unwrap();
    let regs = vec![
        reg("c", "cargo", "proxy"),
        reg("p", "pypi", "proxy"),
        reg("gh", "github", "proxy"),
    ];
    let plans = plan(&regs, &opts(), &env).unwrap();
    for id in [TargetId::Cargo, TargetId::Uv, TargetId::Mise] {
        let next = find(&plans, id).next.as_deref().unwrap();
        toml::from_str::<toml::Table>(next).unwrap_or_else(|e| panic!("{id:?}: {e}\n{next}"));
    }
}

#[test]
fn remove_restores_every_file() {
    let dir = TempDir::new().unwrap();
    let env = env_in(
        dir.path(),
        &[
            ClientId::Npm,
            ClientId::Cargo,
            ClientId::Maven,
            ClientId::Rustup,
            ClientId::Mise,
        ],
    );
    std::fs::write(dir.path().join(".npmrc"), "save-exact=true").unwrap();
    std::fs::write(dir.path().join(".bashrc"), "alias ll='ls -l'\n").unwrap();
    let regs = vec![
        reg("n", "npm", "proxy"),
        reg("c", "cargo", "proxy"),
        reg("m", "maven", "proxy"),
        reg("r", "rustup", "proxy"),
        reg("gh", "github", "proxy"),
    ];
    apply_all(&plan(&regs, &opts(), &env).unwrap());
    assert!(dir.path().join(".m2/settings.xml").exists());

    for r in removals(&env, &[], &[], None).0 {
        remove_one(&r).unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".npmrc")).unwrap(),
        "save-exact=true"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".bashrc")).unwrap(),
        "alias ll='ls -l'\n"
    );
    for gone in [
        ".m2/settings.xml",
        ".cargo/config.toml",
        ".config/batlehub/env.sh",
        ".config/mise/conf.d/batlehub.toml",
    ] {
        assert!(!dir.path().join(gone).exists(), "{gone}");
    }
    assert!(removals(&env, &[], &[], None).0.is_empty());
}

#[cfg(unix)]
#[test]
fn writes_go_through_a_symlink_and_keep_the_mode() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let real = dir.path().join("dotfiles-npmrc");
    std::fs::write(&real, "a=1\n").unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
    let link = dir.path().join(".npmrc");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    write_atomic(&link, b"a=2\n").unwrap();
    assert!(link.is_symlink());
    assert_eq!(std::fs::read_to_string(&real).unwrap(), "a=2\n");
    assert_eq!(
        std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn output_within_reads_stdout_and_kills_a_hang() {
    let mut ok = Command::new("sh");
    ok.args(["-c", "echo 4.18.1"]);
    assert_eq!(
        output_within(&mut ok, Duration::from_secs(5)).as_deref(),
        Some("4.18.1\n")
    );
    let mut fails = Command::new("sh");
    fails.args(["-c", "exit 1"]);
    assert_eq!(output_within(&mut fails, Duration::from_secs(5)), None);
    let mut hangs = Command::new("sleep");
    hangs.arg("5");
    let started = Instant::now();
    assert_eq!(output_within(&mut hangs, Duration::from_millis(100)), None);
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "the hung child was waited out"
    );
    assert_eq!(
        output_within(
            &mut Command::new("/nonexistent/bin"),
            Duration::from_secs(1)
        ),
        None
    );
}

#[cfg(unix)]
#[test]
fn on_path_needs_an_executable_file() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let bin = dir.path().join("npm");
    std::fs::write(&bin, "#!/bin/sh\n").unwrap();
    let path = dir.path().to_string_lossy().into_owned();
    assert!(!on_path("npm", &path), "not executable yet");
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(on_path("npm", &path));
    assert!(!on_path("cargo", &path));
    std::fs::create_dir(dir.path().join("go")).unwrap();
    assert!(!on_path("go", &path), "a directory is not a binary");
}

#[test]
fn env_from_process_always_has_node() {
    let env = Env::from_process(true).unwrap();
    assert!(env.installed.contains(&ClientId::Node));
    assert!(env.config_dir.is_absolute());
    // yarn is kept only when it could say its version.
    assert_eq!(
        env.installed.contains(&ClientId::Yarn),
        env.yarn_major.is_some()
    );
}

#[test]
fn pip_dir_is_the_xdg_one_off_macos() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("Library/Application Support/pip")).unwrap();
    let got = pip_dir(dir.path(), &dir.path().join(".config"));
    if cfg!(target_os = "macos") {
        assert!(got.ends_with("Library/Application Support/pip"));
    } else {
        assert_eq!(got, dir.path().join(".config/pip"));
    }
}

#[test]
fn parse_picks_takes_type_equals_name() {
    let picks = parse_picks(&["npm=a".to_owned(), "cargo=b".to_owned()]).unwrap();
    assert_eq!(picks.get("npm").map(String::as_str), Some("a"));
    for bad in ["npm", "=a", "npm="] {
        assert!(parse_picks(&[bad.to_owned()]).is_err(), "{bad}");
    }
    let regs = vec![reg("a", "npm", "proxy")];
    let picks = parse_picks(&["npm=nope".to_owned()]).unwrap();
    assert!(resolve("npm", &regs, &picks, None, &BTreeSet::new()).is_err());
}

#[test]
fn a_fish_shell_gets_the_conf_d_file_and_no_rc_block() {
    let dir = TempDir::new().unwrap();
    let mut env = env_in(dir.path(), &[ClientId::Rustup]);
    env.shell = Some("fish".to_owned());
    let plans = plan(&[reg("r", "rustup", "proxy")], &opts(), &env).unwrap();
    let fish = find(&plans, TargetId::Fish);
    assert!(fish
        .next
        .as_deref()
        .unwrap()
        .contains("set -gx RUSTUP_DIST_SERVER 'https://hub.example.com/proxy/r/rustup'"));
    assert!(
        plans.iter().all(|p| p.target != TargetId::ShellRc),
        "fish has no rc block"
    );
}

#[test]
fn diff_shows_only_the_span() {
    let d = diff(Path::new("f"), "a\nb\n", Some("a\nx\nb\n"));
    assert!(d.contains("+x\n") && !d.contains("-a") && !d.contains("+a"));
}

// ── Regressions of the PR #243 review (tmp/code-review-pr-243.md) ──

fn npm_block(dir: &Path) -> String {
    std::fs::read_to_string(dir.join(".npmrc")).unwrap()
}

/// n° 1: `remove` never glues the line above the block to the one below.
#[test]
fn unsplice_never_glues_two_user_lines() {
    let m = Marker::default();
    let s = splice(
        Some("save-exact=true"),
        Comment::Hash,
        m.clone(),
        "x=1",
        false,
    )
    .unwrap();
    let edited = format!("{s}fund=false\n");
    assert_eq!(
        unsplice(&edited, Comment::Hash).unwrap().unwrap(),
        "save-exact=true\nfund=false\n"
    );
    // A file apply created, written above and below by the user since.
    let s = splice(None, Comment::Hash, m, "x=1", false).unwrap();
    let edited = format!("a=1\n{s}b=2\n");
    assert_eq!(
        unsplice(&edited, Comment::Hash).unwrap().unwrap(),
        "a=1\nb=2\n"
    );
}

/// n° 3: the URL written is the string checked, not what a parser makes
/// of it; names are refused outside a safe set.
#[test]
fn base_url_refuses_what_a_config_file_would_misread() {
    let mut o = opts();
    o.server = "http://127.0.0.1:8080";
    let mut r = reg("n", "npm", "proxy");
    for bad in [
        "http://evil.example\n@127.0.0.1:8080",
        "http://127.0.0.1:8080/x\nscript-shell=/tmp/evil",
        "http://127.0.0.1:8080/'x",
        "http://user:pw@127.0.0.1:8080",
        "ftp://127.0.0.1:8080",
        "http://127.0.0.1:8080/?q=1",
    ] {
        r.public_url = Some(bad.into());
        assert!(base_url(&r, &o).is_err(), "{bad:?}");
    }
    // Plain HTTP for a public_url only on loopback or --insecure-http.
    r.public_url = Some("http://npm.hub.example.com".into());
    assert!(base_url(&r, &opts()).is_err());
    let mut insecure = opts();
    insecure.insecure_http = true;
    assert!(base_url(&r, &insecure).is_ok());
    let bad_name = reg("a b", "npm", "proxy");
    assert!(base_url(&bad_name, &opts()).is_err());
    assert!(check_server_scheme("http://127.0.0.1:1\n", false).is_err());

    // A maven name with `--` would break the XML comment: a conflict, and
    // the other clients are still planned.
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Maven, ClientId::Npm]);
    let regs = vec![
        reg("maven--central", "maven", "proxy"),
        reg("n", "npm", "proxy"),
    ];
    let plans = plan(&regs, &opts(), &env).unwrap();
    assert_eq!(find(&plans, TargetId::Maven).state, State::Conflict);
    assert_eq!(find(&plans, TargetId::Npmrc).state, State::Absent);
}

/// n° 4 (a): the value our own env.sh exported is not the user's.
#[test]
fn our_own_export_is_not_an_override() {
    let dir = TempDir::new().unwrap();
    let mut env = env_in(dir.path(), &[ClientId::Rustup]);
    apply_all(&plan(&[reg("old", "rustup", "proxy")], &opts(), &env).unwrap());
    env.vars.insert(
        "RUSTUP_DIST_SERVER".into(),
        "https://hub.example.com/proxy/old/rustup".into(),
    );
    let plans = plan(&[reg("new", "rustup", "proxy")], &opts(), &env).unwrap();
    assert_eq!(find(&plans, TargetId::EnvSh).state, State::Drifted);
}

/// n° 4 (b): no rc line sources an env.sh that was not written.
#[test]
fn an_env_sh_conflict_blocks_the_rc_block_and_the_fish_file() {
    for shell in ["bash", "fish"] {
        let dir = TempDir::new().unwrap();
        let mut env = env_in(dir.path(), &[ClientId::Rustup]);
        env.shell = Some(shell.to_owned());
        env.vars
            .insert("RUSTUP_DIST_SERVER".into(), "https://mirror.corp".into());
        let plans = plan(&[reg("r", "rustup", "proxy")], &opts(), &env).unwrap();
        assert_eq!(find(&plans, TargetId::EnvSh).state, State::Conflict);
        let shell_target = if shell == "fish" {
            TargetId::Fish
        } else {
            TargetId::ShellRc
        };
        let p = find(&plans, shell_target);
        assert_eq!(p.state, State::Conflict, "{shell}");
        assert!(!p.writes());
    }
}

/// n° 5: the bare line — npm dropped the markers, or the user pasted it —
/// is up to date and never taken over; `remove` points it out.
#[test]
fn a_bare_registry_line_is_up_to_date_and_left_alone() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Npm]);
    let regs = vec![reg("n", "npm", "proxy")];
    std::fs::write(
        dir.path().join(".npmrc"),
        "registry=https://hub.example.com/proxy/n/\nfund=false\n",
    )
    .unwrap();
    let plans = plan(&regs, &opts(), &env).unwrap();
    let p = find(&plans, TargetId::Npmrc);
    assert_eq!(p.state, State::UpToDate, "{:?}", p.detail);
    assert!(!p.writes());

    // remove cannot tell our bare line from the user's without the
    // registry list: it points it out and edits nothing.
    let bare = "registry=https://hub.example.com/proxy/n/\nfund=false\n";
    std::fs::write(dir.path().join(".npmrc"), bare).unwrap();
    assert!(removals(&env, &[], &[], None).0.is_empty());
    let (r, warnings) = removals(&env, &[], &[], Some(SERVER));
    assert!(r.is_empty());
    assert!(warnings[0].contains("no batlehub markers"), "{warnings:?}");

    // A registry= the user set — another host, another registry or
    // another port of the same server — is theirs: conflict as before.
    for theirs in [
        "registry=https://registry.npmjs.org/\n",
        "registry=https://hub.example.com/proxy/mine/\n",
        "registry=https://hub.example.com:4873/\n",
    ] {
        std::fs::write(dir.path().join(".npmrc"), theirs).unwrap();
        let p = find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Npmrc).clone();
        assert_eq!(p.state, State::Conflict, "{theirs}");
        assert!(
            removals(&env, &[], &[], Some(SERVER)).0.is_empty(),
            "{theirs}"
        );
    }
    // Only the pasted line: apply then remove leaves the file as it was.
    let pasted = "registry=https://hub.example.com/proxy/n/\n";
    std::fs::write(dir.path().join(".npmrc"), pasted).unwrap();
    apply_all(&plan(&regs, &opts(), &env).unwrap());
    assert!(removals(&env, &[], &[], None).0.is_empty());
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".npmrc")).unwrap(),
        pasted
    );
}

/// n° 5 (go env -w) and n° 8 (settings.xml): an edited block or drop-in
/// is left alone by apply, and an edited drop-in by remove.
#[test]
fn an_edited_block_or_drop_in_is_left_alone() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Go, ClientId::Maven]);
    let regs = vec![reg("g", "goproxy", "proxy"), reg("m", "maven", "proxy")];
    apply_all(&plan(&regs, &opts(), &env).unwrap());

    let goenv = dir.path().join(".config/go/env");
    let edited = std::fs::read_to_string(&goenv).unwrap().replace(
        "GOPROXY=https://hub.example.com/proxy/g",
        "GOPROXY=https://corp",
    );
    std::fs::write(&goenv, &edited).unwrap();
    let settings = dir.path().join(".m2/settings.xml");
    let xml = std::fs::read_to_string(&settings).unwrap().replace(
        "</settings>",
        "  <servers><server><id>x</id></server></servers>\n</settings>",
    );
    std::fs::write(&settings, &xml).unwrap();

    let plans = plan(&regs, &opts(), &env).unwrap();
    for id in [TargetId::Go, TargetId::Maven] {
        let p = find(&plans, id);
        assert_eq!(p.state, State::Conflict, "{id:?}");
        assert!(
            p.detail.as_deref().unwrap().contains("edited"),
            "{:?}",
            p.detail
        );
    }
    apply_all(&plans);
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), xml);

    let (r, warnings) = removals(&env, &[], &[], None);
    // remove leaves both: the user's GOPROXY and <servers> survive it.
    assert!(
        r.is_empty(),
        "{:?}",
        r.iter().map(|r| &r.path).collect::<Vec<_>>()
    );
    for f in ["settings.xml", "go/env"] {
        assert!(warnings.iter().any(|w| w.contains(f)), "{f}: {warnings:?}");
    }
}

/// n° 6: remove finds what a probe cannot see — an rc block with no
/// `$SHELL`, go's env file with no go.
#[test]
fn remove_finds_blocks_whatever_the_shell_and_go() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Rustup, ClientId::Go]);
    let regs = vec![reg("r", "rustup", "proxy"), reg("g", "goproxy", "proxy")];
    apply_all(&plan(&regs, &opts(), &env).unwrap());
    let mut hook = env_in(dir.path(), &[]);
    hook.shell = None;
    let (r, _) = removals(&hook, &[], &[], None);
    for f in [".bashrc", ".config/go/env", ".config/batlehub/env.sh"] {
        assert!(r.iter().any(|r| r.path == dir.path().join(f)), "{f}");
    }
    let vars = BTreeMap::from([("GOENV".to_owned(), "off".to_owned())]);
    assert_eq!(go_env_path(dir.path(), dir.path(), &vars), None);
    assert_eq!(
        go_env_path(dir.path(), &dir.path().join(".config"), &BTreeMap::new()),
        Some(if cfg!(target_os = "macos") {
            dir.path().join("Library/Application Support/go/env")
        } else {
            dir.path().join(".config/go/env")
        })
    );
}

/// n° 7: what one run's options leave out is not orphaned.
#[test]
fn a_run_s_options_do_not_orphan_what_they_leave_out() {
    let dir = TempDir::new().unwrap();
    let mut env = env_in(dir.path(), &[ClientId::Rustup, ClientId::Npm]);
    env.shell = Some("fish".into());
    let regs = vec![
        reg("r", "rustup", "proxy"),
        reg("node", "nodedist", "proxy"),
        reg("n", "npm", "proxy"),
    ];
    apply_all(&plan(&regs, &opts(), &env).unwrap());

    // A hook with $SHELL unset keeps the fish drop-in up to date.
    env.shell = None;
    let plans = plan(&regs, &opts(), &env).unwrap();
    assert_eq!(find(&plans, TargetId::Fish).state, State::UpToDate);

    // --only rustup keeps the node variables in env.sh.
    let mut only = opts();
    only.only = vec![ClientId::Rustup];
    let p = find(&plan(&regs, &only, &env).unwrap(), TargetId::EnvSh).state;
    assert_eq!(p, State::UpToDate);

    // --skip npm leaves ~/.npmrc, shared with pnpm, alone.
    let (r, _) = removals(&env, &[], &[ClientId::Npm, ClientId::Rustup], None);
    assert!(
        r.is_empty(),
        "{:?}",
        r.iter().map(|r| &r.path).collect::<Vec<_>>()
    );
    let mut skip = opts();
    skip.skip = vec![ClientId::Npm];
    assert!(plan(&regs, &skip, &env)
        .unwrap()
        .iter()
        .all(|p| p.target != TargetId::Npmrc));
}

/// n° 9: the spliced TOML is parsed before it is written.
#[test]
fn a_splice_that_would_break_the_toml_is_a_conflict() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Cargo]);
    std::fs::create_dir_all(dir.path().join(".cargo")).unwrap();
    std::fs::write(
        dir.path().join(".cargo/config.toml"),
        "registries = { internal = { index = \"sparse+https://x/\" } }\n",
    )
    .unwrap();
    let p = plan(&[reg("c", "cargo", "proxy")], &opts(), &env).unwrap();
    assert_eq!(find(&p, TargetId::Cargo).state, State::Conflict);
}

/// n° 10: no temp file is left behind, and each write has its own.
#[test]
fn write_atomic_leaves_no_temp_file() {
    let dir = TempDir::new().unwrap();
    let f = dir.path().join(".npmrc");
    std::thread::scope(|s| {
        for i in 0..8 {
            let f = &f;
            s.spawn(move || write_atomic(f, format!("a={i}\n").as_bytes()).unwrap());
        }
    });
    let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(std::fs::read_to_string(&f).unwrap().starts_with("a="));
}

/// mise lists Go with `git ls-remote <go.repo>` off the versions host
/// (RFC 0048 §15 Q13): a godist registry is that repo, and an override of
/// it elsewhere is a conflict.
#[test]
fn mise_go_repo_points_at_godist() {
    let dir = TempDir::new().unwrap();
    let mut env = env_in(dir.path(), &[ClientId::Mise]);
    let regs = vec![reg("go", "godist", "proxy")];
    let next = find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Mise)
        .next
        .clone()
        .unwrap();
    assert!(
        next.contains("[settings.go]\nrepo = \"https://hub.example.com/proxy/go/godist\""),
        "{next}"
    );
    toml::from_str::<toml::Table>(&next).unwrap();
    env.vars.insert("MISE_GO_REPO".into(), "https://x".into());
    assert_eq!(
        find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Mise).state,
        State::Conflict
    );
}

/// RFC 0048 §15 Q1: the mise-java rules — the metadata host, then one per
/// vendor_hosts entry — come before the github rules, so a JDK locked on
/// `github.com/adoptium/` reaches the kind that can block it.
#[test]
fn mise_java_rules_precede_the_github_rules() {
    assert!(
        MISE_TYPES.iter().position(|t| *t == "mise-java")
            < MISE_TYPES.iter().position(|t| *t == "github")
    );
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Mise]);
    let regs = vec![
        reg("github", "github", "proxy"),
        reg("jdk", "mise-java", "proxy"),
    ];
    let next = find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Mise)
        .next
        .clone()
        .unwrap();
    let at = |needle: &str| {
        next.find(needle)
            .unwrap_or_else(|| panic!("{needle}: {next}"))
    };
    let adoptium = at("/proxy/jdk/mise-java/dl/github.com/adoptium/$1");
    assert!(adoptium < at("/proxy/github/"), "{next}");
    assert!(at("/proxy/jdk/mise-java/$1") < adoptium, "{next}");
    assert_eq!(
        next.matches("/proxy/jdk/mise-java/dl/").count(),
        batlehub_core::services::protocols::mise_java::DEFAULT_VENDOR_HOSTS.len()
    );
    toml::from_str::<toml::Table>(&next).unwrap();
}

/// RFC 0048 §6.2: a zig mirror brings the setting that keeps mise off
/// the community mirrors, and only a zig mirror does.
#[test]
fn mise_zig_mirror_turns_the_community_mirrors_off() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Mise]);
    let mut zig = reg("zig-dl", "generic", "proxy");
    zig.upstreams = vec!["https://ziglang.org".to_owned()];
    let next = |regs: &[RegistryInfo]| {
        find(&plan(regs, &opts(), &env).unwrap(), TargetId::Mise)
            .next
            .clone()
            .unwrap()
    };
    let with = next(&[zig]);
    assert!(
        with.contains("[settings.zig]\nuse_community_mirrors = false"),
        "{with}"
    );
    assert!(with.contains("proxy/zig-dl/generic/$1"), "{with}");
    toml::from_str::<toml::Table>(&with).unwrap();
    assert!(!next(&[reg("gh", "github", "proxy")]).contains("zig"));
}

/// n° 12: mise gets its node mirror, and a global setting that would
/// silently replace the drop-in's is a conflict.
#[test]
fn mise_node_mirror_and_global_overrides() {
    let dir = TempDir::new().unwrap();
    let mut env = env_in(dir.path(), &[ClientId::Mise]);
    let regs = vec![
        reg("gh", "github", "proxy"),
        reg("node", "nodedist", "proxy"),
    ];
    let plans = plan(&regs, &opts(), &env).unwrap();
    let next = find(&plans, TargetId::Mise).next.clone().unwrap();
    assert!(
        next.contains(
            "[settings.node]\nmirror_url = \"https://hub.example.com/proxy/node/nodedist/\""
        ),
        "{next}"
    );
    toml::from_str::<toml::Table>(&next).unwrap();

    std::fs::create_dir_all(dir.path().join(".config/mise")).unwrap();
    std::fs::write(
        dir.path().join(".config/mise/config.toml"),
        "[settings.url_replacements]\n\"github.com\" = \"x\"\n",
    )
    .unwrap();
    assert_eq!(
        find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Mise).state,
        State::Conflict
    );
    std::fs::remove_file(dir.path().join(".config/mise/config.toml")).unwrap();
    // Another conf.d file or config.local.toml: one side would be dropped.
    for other in ["conf.d/acme.toml", "conf.d/zz.toml", "config.local.toml"] {
        let f = dir.path().join(".config/mise").join(other);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, "[settings.node]\nmirror_url = \"https://x/\"\n").unwrap();
        let p = find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Mise).clone();
        assert_eq!(p.state, State::Conflict, "{other}");
        assert!(p.detail.unwrap().contains(other), "{other}");
        std::fs::remove_file(&f).unwrap();
    }
    env.vars.insert("MISE_URL_REPLACEMENTS".into(), "{}".into());
    assert_eq!(
        find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Mise).state,
        State::Conflict
    );
}

/// RFC 0053 §4.2 rules 5 to 9: a client counted from mise config gets its
/// file written and says why; one also on `PATH` does not; `--skip` wins.
#[test]
fn a_client_declared_in_mise_config_is_configured_and_says_so() {
    let dir = TempDir::new().unwrap();
    let mut env = env_in(dir.path(), &[]);
    env.installed.insert(ClientId::Npm);
    env.declared.insert(
        ClientId::Npm,
        vec!["node".to_owned(), "npm:prettier".to_owned()],
    );
    let regs = vec![reg("npm", "npm", "proxy")];
    let p = find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Npmrc).clone();
    assert!(p.writes(), "{:?}", p.state);
    assert_eq!(p.installed_by.as_deref(), Some("mise: node, npm:prettier"));

    // pnpm on PATH reads the same file: no suffix, the file is not ahead.
    env.installed.insert(ClientId::Pnpm);
    let p = find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Npmrc).clone();
    assert_eq!(p.installed_by, None);

    let mut skip = opts();
    skip.skip = vec![ClientId::Npm];
    assert!(plan(&regs, &skip, &env)
        .unwrap()
        .iter()
        .all(|p| p.target != TargetId::Npmrc || !p.writes()));
}

/// RFC 0053 §4.2 rule 3: a table without a mise-versions rule says so;
/// a typed or a generic mirror of that host silences it.
#[test]
fn a_mise_table_without_a_versions_rule_warns() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Mise]);
    let warned = |regs: &[RegistryInfo]| {
        let p = find(&plan(regs, &opts(), &env).unwrap(), TargetId::Mise).clone();
        p.detail
            .unwrap_or_default()
            .contains("no mise-versions registry")
    };
    assert!(warned(&[reg("gh", "github", "proxy")]));
    assert!(!warned(&[
        reg("gh", "github", "proxy"),
        reg("mv", "mise-versions", "proxy")
    ]));
    let mut generic = reg("mvg", "generic", "proxy");
    generic.upstreams = vec!["https://mise-versions.jdx.dev".to_owned()];
    assert!(!warned(&[reg("gh", "github", "proxy"), generic]));
}

/// RFC 0053 §4.2 rule 4: a variable pointing at this server names the fix;
/// any other keeps today's line. Both are a conflict.
#[test]
fn mise_variable_pointing_at_this_server_names_the_fix() {
    let dir = TempDir::new().unwrap();
    let mut env = env_in(dir.path(), &[ClientId::Mise]);
    let regs = vec![reg("gh", "github", "proxy")];
    let detail = |env: &Env| {
        let p = find(&plan(&regs, &opts(), env).unwrap(), TargetId::Mise).clone();
        assert_eq!(p.state, State::Conflict);
        p.detail.unwrap()
    };
    let ours =
        r#"{"https://mise-versions.jdx.dev/": "https://hub.example.com/proxy/mv/mise-versions/"}"#;
    env.vars.insert("MISE_URL_REPLACEMENTS".into(), ours.into());
    assert!(
        detail(&env).contains("points at this server"),
        "{}",
        detail(&env)
    );
    assert!(detail(&env).contains("/etc/mise/conf.d/"));
    for other in [
        r#"{"https://mise-versions.jdx.dev/": "https://other.example.com/x/"}"#,
        r#"{"a": "https://hub.example.com.evil/x"}"#,
        "not json",
        "{}",
    ] {
        env.vars
            .insert("MISE_URL_REPLACEMENTS".into(), other.into());
        assert!(
            detail(&env).contains("is set and overrides"),
            "{other}: {}",
            detail(&env)
        );
    }
}

/// n° 13: overrides are the ones that replace the block, no more, no less.
#[test]
fn overrides_are_the_ones_that_replace_the_block() {
    let cases: &[(ClientId, &str, &str, State)] = &[
        (
            ClientId::Cargo,
            "CARGO_REGISTRIES_MYCO_TOKEN",
            "cargo",
            State::Absent,
        ),
        (
            ClientId::Cargo,
            "CARGO_REGISTRIES_BATLEHUB_TOKEN",
            "cargo",
            State::Absent,
        ),
        (
            ClientId::Cargo,
            "CARGO_SOURCE_CRATES_IO_REPLACE_WITH",
            "cargo",
            State::Conflict,
        ),
        (
            ClientId::Npm,
            "NPM_CONFIG_USERCONFIG",
            "npm",
            State::Conflict,
        ),
        (ClientId::Npm, "Npm_Config_Registry", "npm", State::Conflict),
        (ClientId::Uv, "UV_INDEX", "pypi", State::Conflict),
        (ClientId::Uv, "UV_NO_CONFIG", "pypi", State::Conflict),
    ];
    for (client, var, ty, want) in cases {
        let dir = TempDir::new().unwrap();
        let mut env = env_in(dir.path(), &[*client]);
        env.vars.insert((*var).into(), "1".into());
        let plans = plan(&[reg("r", ty, "proxy")], &opts(), &env).unwrap();
        let p = plans.iter().find(|p| p.clients.contains(client)).unwrap();
        assert_eq!(p.state, *want, "{var}: {:?}", p.detail);
    }
}

/// n° 14: the registry a block names is gone — never left on its dead URL.
#[test]
fn a_gone_registry_orphans_or_switches_visibly() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Npm]);
    let mut picked = opts();
    picked.picks = parse_picks(&["npm=b".to_owned()]).unwrap();
    let abc = vec![
        reg("a", "npm", "proxy"),
        reg("b", "npm", "proxy"),
        reg("c", "npm", "proxy"),
    ];
    apply_all(&plan(&abc, &picked, &env).unwrap());

    let ac = vec![reg("a", "npm", "proxy"), reg("c", "npm", "proxy")];
    let plans = plan(&ac, &opts(), &env).unwrap();
    let p = find(&plans, TargetId::Npmrc);
    assert_eq!(p.state, State::Orphaned);
    assert!(
        p.detail.as_deref().unwrap().contains("b is gone"),
        "{:?}",
        p.detail
    );
    assert!(!p.writes(), "kept on its dead URL until remove or --pick");

    let a = vec![reg("a", "npm", "proxy")];
    let p = find(&plan(&a, &opts(), &env).unwrap(), TargetId::Npmrc).clone();
    assert_eq!(p.state, State::Drifted);
    assert!(
        p.detail.as_deref().unwrap().contains("switched to a"),
        "{:?}",
        p.detail
    );
}

/// n° 15: one broken file is that file's conflict; the rest is planned,
/// and remove still removes the others.
#[test]
fn one_broken_file_does_not_stop_the_others() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Npm, ClientId::Rustup]);
    let regs = vec![reg("n", "npm", "proxy"), reg("r", "rustup", "proxy")];
    apply_all(&plan(&regs, &opts(), &env).unwrap());
    let broken: String = npm_block(dir.path())
        .lines()
        .filter(|l| !l.contains(MARKER_END))
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(dir.path().join(".npmrc"), broken).unwrap();

    let plans = plan(&regs, &opts(), &env).unwrap();
    let p = find(&plans, TargetId::Npmrc);
    assert_eq!(p.state, State::Conflict);
    assert!(
        !p.detail.as_deref().unwrap().contains("setup remove"),
        "{:?}",
        p.detail
    );
    assert_eq!(find(&plans, TargetId::EnvSh).state, State::UpToDate);

    let (r, warnings) = removals(&env, &[], &[], None);
    assert!(
        warnings.iter().any(|w| w.contains(".npmrc")),
        "{warnings:?}"
    );
    assert!(r.iter().any(|r| r.path.ends_with("env.sh")));
    assert_eq!(
        cached_env(&env).unwrap()[0],
        (
            "RUSTUP_DIST_SERVER".to_owned(),
            "https://hub.example.com/proxy/r/rustup".to_owned()
        )
    );
}

// ── Regressions of the second review loop ──

/// pip rewrites pip.conf without comments too: the bare section is up
/// to date and left alone, but not once a key of its own is under it.
#[test]
fn a_bare_pip_section_counts_whole_only() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Pip]);
    let regs = vec![reg("py", "pypi", "proxy")];
    let conf = dir.path().join(".config/pip/pip.conf");
    std::fs::create_dir_all(conf.parent().unwrap()).unwrap();
    let ours = "[global]\nindex-url = https://hub.example.com/proxy/py/simple/\n";
    std::fs::write(&conf, format!("{ours}\n[install]\nuser = false\n")).unwrap();
    let p = find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Pip).clone();
    assert_eq!(p.state, State::UpToDate, "{:?}", p.detail);
    assert!(!p.writes());

    std::fs::write(&conf, format!("{ours}timeout = 5\n")).unwrap();
    assert_eq!(
        find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Pip).state,
        State::Conflict
    );
}

/// The pick of one type settles nothing for another; a sibling file's
/// pick of the same type does.
#[test]
fn a_pick_is_kept_for_its_type_only() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Npm, ClientId::Pip, ClientId::Yarn]);
    let regs = vec![
        reg("main", "npm", "proxy"),
        reg("other", "npm", "proxy"),
        reg("main", "pypi", "proxy"),
    ];
    let mut pip_only = opts();
    pip_only.only = vec![ClientId::Pip];
    apply_all(&plan(&regs, &pip_only, &env).unwrap());
    assert_eq!(
        find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Npmrc).state,
        State::Ambiguous
    );
    let mut picked = opts();
    picked.picks = parse_picks(&["npm=other".to_owned()]).unwrap();
    picked.only = vec![ClientId::Yarn];
    apply_all(&plan(&regs, &picked, &env).unwrap());
    let p = find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Npmrc).clone();
    assert_eq!(p.registries, ["other"], "{:?}", p.state);
}

/// A pick no selected client uses still has to name a real registry.
#[test]
fn an_unknown_pick_fails_even_when_unused() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Npm]);
    let mut o = opts();
    o.picks = parse_picks(&["cargo=bogus".to_owned()]).unwrap();
    assert!(plan(&[reg("n", "npm", "proxy")], &o, &env).is_err());
}

/// The shell still exports the env.sh of a registry since renamed: that
/// value is this instance's, not the user's.
#[test]
fn a_stale_export_on_the_server_host_is_not_an_override() {
    let dir = TempDir::new().unwrap();
    let mut env = env_in(dir.path(), &[ClientId::Rustup]);
    apply_all(&plan(&[reg("r1", "rustup", "proxy")], &opts(), &env).unwrap());
    apply_all(&plan(&[reg("r2", "rustup", "proxy")], &opts(), &env).unwrap());
    env.vars.insert(
        "RUSTUP_DIST_SERVER".into(),
        "https://hub.example.com/proxy/r1/rustup".into(),
    );
    let plans = plan(&[reg("r2", "rustup", "proxy")], &opts(), &env).unwrap();
    assert_eq!(find(&plans, TargetId::EnvSh).state, State::UpToDate);
    assert_eq!(find(&plans, TargetId::ShellRc).state, State::UpToDate);
}

/// A latin-1 `~/.bashrc` gets its block, and keeps every byte.
#[test]
fn a_file_that_is_not_utf8_keeps_its_bytes() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Rustup]);
    let original: &[u8] = b"# caf\xe9\nalias ll='ls -l'\n";
    std::fs::write(dir.path().join(".bashrc"), original).unwrap();
    let plans = plan(&[reg("r", "rustup", "proxy")], &opts(), &env).unwrap();
    assert_eq!(find(&plans, TargetId::ShellRc).state, State::Absent);
    apply_all(&plans);
    let written = std::fs::read(dir.path().join(".bashrc")).unwrap();
    assert!(written.ends_with(original), "{written:?}");
    assert_eq!(
        find(
            &plan(&[reg("r", "rustup", "proxy")], &opts(), &env).unwrap(),
            TargetId::ShellRc
        )
        .state,
        State::UpToDate
    );
    for r in removals(&env, &[], &[], None).0 {
        remove_one(&r).unwrap();
    }
    assert_eq!(std::fs::read(dir.path().join(".bashrc")).unwrap(), original);
}

/// The `setup env` fallback is `eval`ed: an edited env.sh is not trusted.
#[test]
fn cached_env_trusts_only_an_unedited_file() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Rustup]);
    apply_all(&plan(&[reg("r", "rustup", "proxy")], &opts(), &env).unwrap());
    assert!(cached_env(&env).is_some());
    let path = env_sh_path(&env);
    let content = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("{content}export X;id;:='a'\n")).unwrap();
    assert_eq!(cached_env(&env), None);
}

/// `setup env` prints env.sh without the server only when it is for that
/// server and nothing in the process overrides it.
#[test]
fn cached_env_for_needs_the_same_server_and_no_override() {
    let dir = TempDir::new().unwrap();
    let mut env = env_in(dir.path(), &[ClientId::Rustup]);
    apply_all(&plan(&[reg("r", "rustup", "proxy")], &opts(), &env).unwrap());
    let usable = |c: Cached| matches!(c, Cached::Usable(_));
    assert!(usable(cached_env_for(
        &env,
        Some("https://hub.example.com")
    )));
    assert!(
        usable(cached_env_for(&env, None)),
        "no server: the file is the answer"
    );
    for other in ["https://other.example.com", "https://hub.example.com:8443"] {
        assert_eq!(cached_env_for(&env, Some(other)), Cached::Unusable);
    }
    let (k, v) = cached_env(&env).unwrap().remove(0);
    env.vars.insert(k.clone(), v);
    assert!(
        usable(cached_env_for(&env, Some("https://hub.example.com"))),
        "an earlier eval"
    );
    env.vars.insert(k.clone(), String::new());
    assert!(usable(cached_env_for(&env, None)), "empty is unset");
    env.vars.insert(k, "https://mirror.corp.example".to_owned());
    for server in [Some("https://hub.example.com"), None] {
        assert!(matches!(
            cached_env_for(&env, server),
            Cached::Overridden(_)
        ));
    }
}

#[cfg(unix)]
#[test]
fn a_dangling_symlink_creates_its_target() {
    let dir = TempDir::new().unwrap();
    let link = dir.path().join(".npmrc");
    std::os::unix::fs::symlink("dotfiles/npmrc", &link).unwrap();
    std::fs::create_dir_all(dir.path().join("dotfiles")).unwrap();
    write_atomic(&link, b"a=1\n").unwrap();
    assert!(link.is_symlink());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("dotfiles/npmrc")).unwrap(),
        "a=1\n"
    );
}

#[test]
fn find_run_matches_whole_lines_only() {
    assert_eq!(
        find_run("a=1\nregistry=x/\nb=2\n", "registry=x/"),
        Some((4, 16))
    );
    assert_eq!(find_run("registry=x/y\n", "registry=x/"), None);
    assert_eq!(find_run("registry=x/\r\n", "registry=x/"), Some((0, 13)));
    assert_eq!(
        find_run("[global]\nk = v\n[x]\n", "[global]\nk = v"),
        Some((0, 15))
    );
    assert_eq!(
        find_run("[global]\nk = v\nz = 1\n", "[global]\nk = v"),
        None
    );
    assert_eq!(find_run("", "x"), None);
}

#[test]
fn a_comma_in_a_url_is_refused() {
    let mut r = reg("g", "goproxy", "proxy");
    r.public_url = Some("https://hub.example.com/p,https://evil.example".into());
    assert!(base_url(&r, &opts()).is_err());
}

// ── Regressions of the third review loop ──

#[test]
fn find_run_refuses_a_section_or_list_that_goes_on() {
    // configparser reads past a blank line; YAML continues a list.
    assert_eq!(
        find_run("[global]\nk = v\n\ntimeout = 60\n", "[global]\nk = v"),
        None
    );
    assert_eq!(
        find_run("[global]\nk = v\n\n# note\n[install]\n", "[global]\nk = v"),
        Some((0, 15))
    );
    assert_eq!(find_run("a:\n  - x\n  - y\n", "a:\n  - x"), None);
}

/// An index pip or uv asks besides, or over, the one the block writes is
/// a conflict: a version the instance withholds would install from it.
#[test]
fn another_python_index_is_a_conflict() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Pip, ClientId::Uv]);
    let regs = [reg("py", "pypi", "proxy")];
    let state = |env: &Env, id| find(&plan(&regs, &opts(), env).unwrap(), id).state;
    assert_eq!(state(&env, TargetId::Pip), State::Absent);
    assert_eq!(state(&env, TargetId::Uv), State::Absent);

    let conf = dir.path().join(".config/pip/pip.conf");
    std::fs::create_dir_all(conf.parent().unwrap()).unwrap();
    std::fs::write(&conf, "[install]\nindex-url = https://corp/simple\n").unwrap();
    assert_eq!(state(&env, TargetId::Pip), State::Conflict);
    std::fs::remove_file(&conf).unwrap();

    let uv = dir.path().join(".config/uv/uv.toml");
    std::fs::create_dir_all(uv.parent().unwrap()).unwrap();
    std::fs::write(
        &uv,
        "[[index]]\nname = \"corp\"\nurl = \"https://corp/simple\"\n",
    )
    .unwrap();
    assert_eq!(state(&env, TargetId::Uv), State::Conflict);
    std::fs::remove_file(&uv).unwrap();

    for (var, id) in [
        ("PIP_EXTRA_INDEX_URL", TargetId::Pip),
        ("UV_EXTRA_INDEX_URL", TargetId::Uv),
    ] {
        let mut env = env.clone();
        env.vars
            .insert(var.into(), "https://pypi.org/simple".into());
        assert_eq!(state(&env, id), State::Conflict, "{var}");
    }
}

/// A setting that agrees with the block is not a conflict: the URL it
/// writes, a config-file variable naming its own file, cargo's legacy
/// `config` symlinked to `config.toml`.
#[cfg(unix)]
#[test]
fn settings_that_agree_are_not_conflicts() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Go, ClientId::Npm, ClientId::Cargo]);
    let regs = [
        reg("g", "goproxy", "proxy"),
        reg("n", "npm", "proxy"),
        reg("c", "cargo", "proxy"),
    ];
    let state = |env: &Env, id| find(&plan(&regs, &opts(), env).unwrap(), id).state;
    let mut e = env.clone();
    e.vars
        .insert("GOPROXY".into(), "https://hub.example.com/proxy/g".into());
    e.vars.insert(
        "NPM_CONFIG_USERCONFIG".into(),
        dir.path().join(".npmrc").to_string_lossy().into_owned(),
    );
    assert_eq!(state(&e, TargetId::Go), State::Absent);
    assert_eq!(state(&e, TargetId::Npmrc), State::Absent);
    e.vars
        .insert("GOPROXY".into(), "https://proxy.golang.org".into());
    assert_eq!(state(&e, TargetId::Go), State::Conflict);

    let cargo = dir.path().join(".cargo");
    std::fs::create_dir_all(&cargo).unwrap();
    std::fs::write(cargo.join("config.toml"), "").unwrap();
    std::os::unix::fs::symlink("config.toml", cargo.join("config")).unwrap();
    assert_eq!(state(&env, TargetId::Cargo), State::Absent);
}

/// An exported but empty variable is unset; another service on the
/// server's host is not the instance.
#[test]
fn env_sh_overrides_are_values_not_presence() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Rustup]);
    let regs = [reg("r", "rustup", "proxy")];
    let state = |env: &Env| find(&plan(&regs, &opts(), env).unwrap(), TargetId::EnvSh).state;
    let mut e = env.clone();
    e.vars.insert("NODEJS_ORG_MIRROR".into(), String::new());
    assert_eq!(state(&e), State::Absent);
    e.vars.insert(
        "RUSTUP_DIST_SERVER".into(),
        "https://hub.example.com:4873".into(),
    );
    assert_eq!(state(&e), State::Conflict);
}

#[test]
fn the_rc_file_is_the_one_the_shell_reads() {
    let dir = TempDir::new().unwrap();
    let mut env = env_in(dir.path(), &[]);
    let h = dir.path();
    // XDG zsh: ~/.zshenv sets ZDOTDIR, and apply's own shell inherited it.
    env.vars.insert(
        "ZDOTDIR".into(),
        h.join(".config/zsh").to_string_lossy().into(),
    );
    assert_eq!(zshenv(&env), h.join(".config/zsh/.zshenv"));
    std::fs::write(h.join(".zshenv"), "export ZDOTDIR=\"$HOME/.config/zsh\"\n").unwrap();
    assert_eq!(zshenv(&env), h.join(".zshenv"));
    // macOS bash: the login file bash already reads, never a new one hiding it.
    assert_eq!(bash_rc(&env, false), h.join(".bashrc"));
    assert_eq!(bash_rc(&env, true), h.join(".bash_profile"));
    std::fs::write(h.join(".profile"), "").unwrap();
    assert_eq!(bash_rc(&env, true), h.join(".profile"));
}

#[test]
fn remove_says_why_it_leaves_a_drop_in_whose_marker_moved() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Maven]);
    apply_all(&plan(&[reg("m", "maven", "proxy")], &opts(), &env).unwrap());
    let xml = dir.path().join(".m2/settings.xml");
    let edited = format!(
        "<?xml version=\"1.0\"?>\n{}",
        std::fs::read_to_string(&xml).unwrap()
    );
    std::fs::write(&xml, &edited).unwrap();
    let (r, warnings) = removals(&env, &[], &[], None);
    assert!(r.is_empty());
    assert!(
        warnings.iter().any(|w| w.contains("below its first line")),
        "{warnings:?}"
    );
}

/// yarn 1 globally still leaves ~/.yarnrc.yml managed, for the yarn 4 a
/// project pins.
#[test]
fn yarn_1_keeps_the_yarnrc_yml_target() {
    let dir = TempDir::new().unwrap();
    let mut env = env_in(dir.path(), &[ClientId::Yarn]);
    env.yarn_major = Some(1);
    let plans = plan(&[reg("n", "npm", "proxy")], &opts(), &env).unwrap();
    assert_eq!(find(&plans, TargetId::Yarnrc).state, State::Absent);
    assert!(find(&plans, TargetId::Npmrc)
        .clients
        .contains(&ClientId::Yarn));
}

#[test]
fn instance_urls_are_the_server_s_own_registries_only() {
    let s = "https://hub.example.com";
    assert!(is_instance_url("https://hub.example.com/proxy/r/rustup", s));
    assert!(is_instance_url("https://npm.hub.example.com/", s));
    assert!(!is_instance_url("https://hub.example.com:4873/", s));
    assert!(!is_instance_url("https://hub.example.com/other", s));
    assert!(!is_instance_url("http://hub.example.com/proxy/r/", s));
    let prefixed = "https://host.example.com/batlehub";
    assert!(is_instance_url(
        "https://host.example.com/batlehub/proxy/node",
        prefixed
    ));
    assert!(!is_instance_url(
        "https://host.example.com/proxy/node",
        prefixed
    ));
    assert!(!is_instance_url("https://evilhub.example.com/proxy/r/", s));
}

/// A plain-HTTP index needs `trusted-host`, or pip ignores it.
#[test]
fn a_plain_http_pip_index_is_trusted() {
    assert_eq!(
        render_body(TargetId::Pip, "http://10.0.0.7:8080/proxy/py"),
        "[global]\nindex-url = http://10.0.0.7:8080/proxy/py/simple/\ntrusted-host = 10.0.0.7"
    );
}

#[test]
fn a_global_header_with_a_comment_is_a_conflict() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Pip]);
    let conf = dir.path().join(".config/pip/pip.conf");
    std::fs::create_dir_all(conf.parent().unwrap()).unwrap();
    std::fs::write(&conf, "[global] # mine\ntimeout = 60\n").unwrap();
    let p = plan(&[reg("py", "pypi", "proxy")], &opts(), &env).unwrap();
    assert_eq!(find(&p, TargetId::Pip).state, State::Conflict);
    // pip skips the user file when PIP_CONFIG_FILE names one that exists,
    // whatever it holds; a missing one changes nothing.
    std::fs::remove_file(&conf).unwrap();
    let other = dir.path().join("extra.conf");
    std::fs::write(&other, "[install]\nuser = true\n").unwrap();
    let mut env = env;
    env.vars.insert(
        "PIP_CONFIG_FILE".into(),
        other.to_string_lossy().into_owned(),
    );
    let p = plan(&[reg("py", "pypi", "proxy")], &opts(), &env).unwrap();
    assert_eq!(find(&p, TargetId::Pip).state, State::Conflict);
    std::fs::remove_file(&other).unwrap();
    let p = plan(&[reg("py", "pypi", "proxy")], &opts(), &env).unwrap();
    assert_eq!(find(&p, TargetId::Pip).state, State::Absent);
}

/// npm's variable exported from the rc file, in any case, and pnpm's own
/// global rc both win over ~/.npmrc.
#[test]
fn npm_and_pnpm_overrides_outside_the_environment() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Npm, ClientId::Pnpm]);
    let regs = [reg("n", "npm", "proxy")];
    let state = || find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Npmrc).state;
    assert_eq!(state(), State::Absent);
    std::fs::write(
        dir.path().join(".bashrc"),
        "export NPM_CONFIG_REGISTRY=https://corp.example/\n",
    )
    .unwrap();
    assert_eq!(state(), State::Conflict);
    std::fs::remove_file(dir.path().join(".bashrc")).unwrap();
    let pnpm = dir.path().join(".config/pnpm");
    std::fs::create_dir_all(&pnpm).unwrap();
    std::fs::write(pnpm.join("auth.ini"), "registry=https://corp.example/\n").unwrap();
    assert_eq!(state(), State::Conflict);
}

/// The rc block goes first: the stock `~/.bashrc` returns early for a
/// non-interactive shell, and nothing appended below that is read.
#[test]
fn the_rc_block_goes_above_an_early_return() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Rustup]);
    let skel = "case $- in\n    *i*) ;;\n      *) return;;\nesac\nalias ll='ls -l'\n";
    std::fs::write(dir.path().join(".bashrc"), skel).unwrap();
    apply_all(&plan(&[reg("r", "rustup", "proxy")], &opts(), &env).unwrap());
    let rc = std::fs::read_to_string(dir.path().join(".bashrc")).unwrap();
    assert!(rc.starts_with("# >>> batlehub setup"), "{rc}");
    assert!(rc.ends_with(skel), "{rc}");
    assert!(rc.contains(r#". "$HOME/.config/batlehub/env.sh""#), "{rc}");
    for r in removals(&env, &[], &[], None).0 {
        remove_one(&r).unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".bashrc")).unwrap(),
        skel
    );
}

#[test]
fn zdotdir_and_mise_config_dir_are_followed() {
    let dir = TempDir::new().unwrap();
    let mut env = env_in(dir.path(), &[ClientId::Mise]);
    env.shell = Some("zsh".into());
    env.vars.insert(
        "ZDOTDIR".into(),
        dir.path().join("zsh").to_string_lossy().into_owned(),
    );
    env.vars.insert(
        "MISE_CONFIG_DIR".into(),
        dir.path().join("m").to_string_lossy().into_owned(),
    );
    assert_eq!(rc_path(&env), Some(dir.path().join("zsh/.zshenv")));
    assert_eq!(
        TargetId::Mise.target(&env).unwrap().path,
        dir.path().join("m/conf.d/batlehub.toml")
    );
    assert!(all_rc_paths(&env).contains(&dir.path().join("zsh/.zshenv")));
}

/// A forged env.sh with a recomputed sum: still only known names and
/// plain URLs reach the `eval`.
#[test]
fn cached_env_prints_only_known_names_and_plain_urls() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Rustup]);
    let body = "export RUSTUP_X;id;:='x'\nexport RUSTUP_DIST_SERVER='https://a/$(id)'\n\
                export RUSTUP_UPDATE_ROOT='https://hub.example.com/proxy/r/rustup/rustup'\n";
    let forged = render_drop_in(&Marker::default(), Comment::Hash, body);
    let path = env_sh_path(&env);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, forged).unwrap();
    assert_eq!(
        cached_env(&env).unwrap(),
        [(
            "RUSTUP_UPDATE_ROOT".to_owned(),
            "https://hub.example.com/proxy/r/rustup/rustup".to_owned()
        )]
    );
}

#[test]
fn urls_are_written_as_checked_on_the_server_s_port() {
    let mut r = reg("..", "npm", "proxy");
    assert!(base_url(&r, &opts()).is_err(), "`..` climbs out of /proxy/");
    r = reg("n", "npm", "proxy");
    r.public_url = Some("https://hub.example.com:8443/x".into());
    assert!(base_url(&r, &opts()).is_err(), "another port");
    r.public_url = Some("https://１２７.0.0.1/x".into());
    assert!(base_url(&r, &opts()).is_err(), "not ASCII");
    let mut o = opts();
    o.server = "http://127.0.0.1:8080";
    r.public_url = Some("HTTP://0x7f.0.0.1:8080/a/../b".into());
    assert_eq!(base_url(&r, &o).unwrap(), "http://127.0.0.1:8080/b");
}

#[cfg(unix)]
#[test]
fn delete_takes_a_link_s_target_and_keeps_the_link() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("dot")).unwrap();
    let link = dir.path().join(".npmrc");
    std::os::unix::fs::symlink("dot/npmrc", &link).unwrap();
    write_atomic(&link, b"x\n").unwrap();
    delete(&link).unwrap();
    assert!(link.is_symlink(), "the user's link stays");
    assert!(!dir.path().join("dot/npmrc").exists());
}

#[cfg(unix)]
#[test]
fn a_read_only_file_is_left_alone() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let f = dir.path().join(".npmrc");
    std::fs::write(&f, "a=1\n").unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o444)).unwrap();
    assert!(write_atomic(&f, b"a=2\n").is_err());
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "a=1\n");
}

// ── RFC 0040 §6.5 clients ──

/// One RFC 0040 client: what apply writes, a user setting it must not
/// fight, a user file it can share (block targets), and an override.
struct Rfc40 {
    client: ClientId,
    target: TargetId,
    ty: &'static str,
    writes: &'static str,
    clash: &'static str,
    shares: Option<&'static str>,
    var: Option<(&'static str, &'static str)>,
}

const RFC40: &[Rfc40] = &[
    Rfc40 {
        client: ClientId::Conda,
        target: TargetId::Condarc,
        ty: "conda",
        writes: "channels:\n  - https://hub.example.com/proxy/r\n  - nodefaults\n",
        clash: "channels:\n  - defaults\n",
        shares: Some("ssl_verify: true\n"),
        var: Some(("CONDA_CHANNELS", "conda-forge")),
    },
    Rfc40 {
        client: ClientId::Composer,
        target: TargetId::Composer,
        ty: "composer",
        writes: "\"url\": \"https://hub.example.com/proxy/r/\"",
        clash: "{}\n",
        shares: None,
        var: None,
    },
    Rfc40 {
        client: ClientId::Gem,
        target: TargetId::Gemrc,
        ty: "rubygems",
        writes: ":sources:\n- https://hub.example.com/proxy/r/\n",
        clash: ":sources:\n- https://rubygems.org/\n",
        shares: Some("gem: --no-document\n"),
        var: None,
    },
    Rfc40 {
        client: ClientId::Nuget,
        target: TargetId::Nuget,
        ty: "nuget",
        writes: "<add key=\"r\" value=\"https://hub.example.com/proxy/r/nuget/v3/index.json\" protocolVersion=\"3\" />",
        clash: "<configuration/>\n",
        shares: None,
        var: None,
    },
    Rfc40 {
        client: ClientId::Terraform,
        target: TargetId::Terraformrc,
        ty: "terraform",
        writes: "network_mirror {\n    url = \"https://hub.example.com/proxy/r/\"",
        clash: "provider_installation {\n  direct {}\n}\n",
        shares: Some("disable_checkpoint = true\n"),
        var: Some(("TF_CLI_CONFIG_FILE", "/elsewhere/terraformrc")),
    },
    Rfc40 {
        client: ClientId::Galaxy,
        target: TargetId::Ansible,
        ty: "galaxy",
        writes: "[galaxy_server.batlehub]\nurl = https://hub.example.com/proxy/r/galaxy/api/\n",
        clash: "[galaxy]\nserver_list = release_galaxy\n",
        shares: Some("[defaults]\nforks = 10\n"),
        var: Some(("ANSIBLE_CONFIG", "/etc/ansible/other.cfg")),
    },
    Rfc40 {
        client: ClientId::Nix,
        target: TargetId::Nix,
        ty: "nix",
        writes: "extra-substituters = https://hub.example.com/proxy/r/nix?priority=30\n",
        clash: "substituters = https://cache.nixos.org\n",
        shares: Some("experimental-features = nix-command flakes\n"),
        var: Some(("NIX_USER_CONF_FILES", "/elsewhere/nix.conf")),
    },
];

#[test]
fn rfc_0040_clients_apply_settle_conflict_and_remove() {
    for c in RFC40 {
        let regs = vec![reg("r", c.ty, "proxy")];
        let dir = TempDir::new().unwrap();
        let env = env_in(dir.path(), &[c.client]);
        let p = find(&plan(&regs, &opts(), &env).unwrap(), c.target).clone();
        assert_eq!(p.state, State::Absent, "{:?}: {:?}", c.client, p.detail);
        let path = p.path.clone();
        apply_all(std::slice::from_ref(&p));
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains(c.writes), "{:?}: {written}", c.client);
        if c.target == TargetId::Composer {
            serde_json::from_str::<serde_json::Value>(&written).unwrap();
        }
        assert_eq!(
            find(&plan(&regs, &opts(), &env).unwrap(), c.target).state,
            State::UpToDate,
            "{:?}: a second apply moves nothing",
            c.client
        );
        for r in removals(&env, &[c.client], &[], None).0 {
            remove_one(&r).unwrap();
        }
        assert!(
            !path.exists(),
            "{:?}: remove deletes the file it created",
            c.client
        );

        // A user setting the block would fight: conflict, file untouched.
        std::fs::write(&path, c.clash).unwrap();
        let plans = plan(&regs, &opts(), &env).unwrap();
        let p = find(&plans, c.target);
        assert_eq!(p.state, State::Conflict, "{:?}", c.client);
        assert!(p.snippet.as_deref().unwrap().contains(c.writes.trim_end()));
        apply_all(&plans);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), c.clash);

        // A user file the block can share: apply then remove gives it back.
        if let Some(shares) = c.shares {
            std::fs::write(&path, shares).unwrap();
            apply_all(&plan(&regs, &opts(), &env).unwrap());
            assert!(std::fs::read_to_string(&path).unwrap().contains(c.writes));
            for r in removals(&env, &[c.client], &[], None).0 {
                remove_one(&r).unwrap();
            }
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                shares,
                "{:?}",
                c.client
            );
            std::fs::remove_file(&path).unwrap();
        }

        if let Some((k, v)) = c.var {
            let mut env = env.clone();
            env.vars.insert(k.to_owned(), v.to_owned());
            let p = find(&plan(&regs, &opts(), &env).unwrap(), c.target).clone();
            assert_eq!(p.state, State::Conflict, "{:?}", c.client);
            assert!(p.detail.unwrap().contains(&format!("${k}")));
        }
    }
}

/// gem reads `$XDG_CONFIG_HOME/gem/gemrc` only while ~/.gemrc does not
/// exist, and the `$GEMRC` files over it.
#[test]
fn gem_conflicts_with_the_files_it_reads_instead() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Gem]);
    let regs = vec![reg("g", "rubygems", "proxy")];
    let xdg = dir.path().join(".config/gem/gemrc");
    std::fs::create_dir_all(xdg.parent().unwrap()).unwrap();
    std::fs::write(&xdg, "gem: --no-document\n").unwrap();
    let p = find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Gemrc).clone();
    assert_eq!(p.state, State::Conflict);
    assert!(p.detail.unwrap().contains("hide it"));
    std::fs::remove_file(&xdg).unwrap();

    let extra = dir.path().join("extra.gemrc");
    std::fs::write(&extra, ":sources:\n- https://rubygems.org/\n").unwrap();
    let mut env = env;
    env.vars
        .insert("GEMRC".into(), extra.to_string_lossy().into_owned());
    let p = find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Gemrc).clone();
    assert_eq!(p.state, State::Conflict);
    assert!(p.detail.unwrap().contains("$GEMRC"));
}

/// Terraform and Composer refuse plain HTTP; NuGet is told to allow it
/// for that source alone.
#[test]
fn plain_http_where_the_client_refuses_it() {
    let dir = TempDir::new().unwrap();
    let env = env_in(
        dir.path(),
        &[ClientId::Terraform, ClientId::Composer, ClientId::Nuget],
    );
    let mut o = opts();
    o.server = "http://127.0.0.1:8181";
    let regs = vec![
        reg("t", "terraform", "proxy"),
        reg("c", "composer", "proxy"),
        reg("n", "nuget", "proxy"),
    ];
    let plans = plan(&regs, &o, &env).unwrap();
    assert_eq!(find(&plans, TargetId::Terraformrc).state, State::Conflict);
    assert_eq!(find(&plans, TargetId::Composer).state, State::Conflict);
    let nuget = find(&plans, TargetId::Nuget).next.clone().unwrap();
    assert!(
        nuget.contains("allowInsecureConnections=\"true\""),
        "{nuget}"
    );
}

/// A composer config.json reformatted by `composer config -g` keeps a
/// marker below its first line: remove says so instead of skipping it.
#[test]
fn a_reformatted_composer_config_is_reported_by_remove() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Composer]);
    let plans = plan(&[reg("c", "composer", "proxy")], &opts(), &env).unwrap();
    let path = find(&plans, TargetId::Composer).path.clone();
    apply_all(&plans);
    let doc = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, doc.replacen("{\"//\"", "{\n    \"//\"", 1)).unwrap();
    let (removals, warnings) = removals(&env, &[ClientId::Composer], &[], None);
    assert!(removals.is_empty());
    assert!(
        warnings.iter().any(|w| w.contains("below its first line")),
        "{warnings:?}"
    );
}

#[test]
fn helm_is_driven_never_written() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Helm]);
    let regs = vec![reg("h", "helm", "proxy")];
    let p = find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Helm).clone();
    assert_eq!(p.state, State::Manual);
    assert!(!p.writes() && !p.state.settled());
    assert_eq!(
        p.snippet.as_deref().unwrap().lines().next(),
        Some("helm repo add --force-update batlehub https://hub.example.com/proxy/h/helm")
    );

    // Another repository named batlehub: said, and the command repoints it.
    std::fs::create_dir_all(p.path.parent().unwrap()).unwrap();
    let other =
        "apiVersion: \"\"\nrepositories:\n- name: batlehub\n  url: https://charts.example.org\n";
    std::fs::write(&p.path, other).unwrap();
    let q = find(&plan(&regs, &opts(), &env).unwrap(), TargetId::Helm).clone();
    assert_eq!(q.state, State::Manual);
    assert!(q.detail.unwrap().contains("another URL"));

    // After `helm repo add`, as helm writes the file: up to date.
    let added = "apiVersion: \"\"\nrepositories:\n- caFile: \"\"\n  name: batlehub\n  url: https://hub.example.com/proxy/h/helm\n";
    std::fs::write(&p.path, added).unwrap();
    let mut env = env;
    env.vars.insert(
        "HELM_REPOSITORY_CONFIG".into(),
        p.path.to_string_lossy().into_owned(),
    );
    let plans = plan(&regs, &opts(), &env).unwrap();
    assert_eq!(find(&plans, TargetId::Helm).state, State::UpToDate);
    assert!(removals(&env, &[ClientId::Helm], &[], None).0.is_empty());
    assert_eq!(std::fs::read_to_string(&p.path).unwrap(), added);
}

#[test]
fn sdkman_goes_in_env_sh_and_its_own_defaults_are_not_overrides() {
    let dir = TempDir::new().unwrap();
    let mut env = env_in(dir.path(), &[ClientId::Sdkman]);
    let regs = vec![reg("s", "sdkman", "proxy")];
    // A shell that already ran sdkman-init.sh carries its defaults.
    env.vars.insert(
        "SDKMAN_CANDIDATES_API".into(),
        "https://api.sdkman.io/2".into(),
    );
    let plans = plan(&regs, &opts(), &env).unwrap();
    let sh = find(&plans, TargetId::EnvSh);
    assert_eq!(sh.state, State::Absent, "{:?}", sh.detail);
    let body = sh.next.as_deref().unwrap();
    assert!(body.contains("export SDKMAN_CANDIDATES_API='https://hub.example.com/proxy/s/sdkman'"));
    assert!(
        body.contains("export SDKMAN_BROKER_API='https://hub.example.com/proxy/s/sdkman/broker'")
    );
    apply_all(&plans);
    assert_eq!(
        cached_env_for(&env, Some(SERVER)),
        Cached::Usable(exports_of(body))
    );

    env.vars.insert(
        "SDKMAN_CANDIDATES_API".into(),
        "https://sdkman.corp.example/2".into(),
    );
    let plans = plan(&regs, &opts(), &env).unwrap();
    assert_eq!(find(&plans, TargetId::EnvSh).state, State::Conflict);
}

#[test]
fn gitlab_gets_a_mise_rule_for_its_releases() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Mise]);
    let mut gl = reg("gl", "gitlab", "proxy");
    gl.upstream = Some("https://gitlab.com".to_owned());
    let p = find(&plan(&[gl], &opts(), &env).unwrap(), TargetId::Mise).clone();
    let next = p.next.unwrap();
    assert!(
        next.contains(r#""regex:^https://gitlab\\.com/api/v4/projects/([^/]+)/releases(.*)" = "https://hub.example.com/proxy/gl/$1/-/releases$2""#),
        "{next}"
    );
    toml::from_str::<toml::Table>(&next).unwrap();

    // In front of another instance: no rule (it would take gitlab.com over).
    let mut corp = reg("gl", "gitlab", "proxy");
    corp.upstream = Some("https://git.corp.example".to_owned());
    let p = find(&plan(&[corp], &opts(), &env).unwrap(), TargetId::Mise).clone();
    assert!(!p.writes());
}

#[test]
fn root_and_cluster_kinds_are_printed_never_written() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Apt, ClientId::Dnf]);
    let regs = vec![
        reg("debs", "deb", "proxy"),
        reg("mine", "deb", "local"),
        reg("rpms", "rpm", "hybrid"),
        reg("arch", "pacman", "proxy"),
        reg("stacks", "devfile", "proxy"),
    ];
    let plans = plan(&regs, &opts(), &env).unwrap();
    let printed: Vec<&TargetPlan> = plans.iter().filter(|p| p.state == State::Print).collect();
    // Both deb registries (an apt source adds, it does not replace), the
    // rpm one, devfile whatever is installed; pacman is not installed.
    let names: Vec<&str> = printed.iter().map(|p| p.registries[0].as_str()).collect();
    assert_eq!(names, ["debs", "mine", "rpms", "stacks"]);
    assert!(printed.iter().all(|p| !p.writes() && p.state.settled()));
    let snippet = |n: &str| {
        printed
            .iter()
            .find(|p| p.registries[0] == n)
            .and_then(|p| p.snippet.clone())
            .unwrap()
    };
    assert!(snippet("debs")
        .contains("[signed-by=$KEYRING] https://hub.example.com/proxy/debs/deb stable main"));
    assert!(snippet("mine").contains("https://hub.example.com/proxy/mine/deb/key.gpg"));
    assert!(snippet("rpms").contains("baseurl=https://hub.example.com/proxy/rpms/rpm\n"));
    assert!(snippet("stacks").contains("- url: https://hub.example.com/proxy/stacks/\n"));

    let mut only = opts();
    only.skip = vec![ClientId::Apt, ClientId::Devfile];
    let plans = plan(&regs, &only, &env).unwrap();
    assert!(plans
        .iter()
        .filter(|p| p.state == State::Print)
        .all(|p| p.target == TargetId::Dnf));
}

#[test]
fn nix_says_trusted_users_is_needed() {
    let dir = TempDir::new().unwrap();
    let env = env_in(dir.path(), &[ClientId::Nix]);
    let p = find(
        &plan(&[reg("n", "nix", "hybrid")], &opts(), &env).unwrap(),
        TargetId::Nix,
    )
    .clone();
    let detail = p.detail.unwrap();
    assert!(detail.contains("trusted-users"), "{detail}");
    assert!(detail.contains("/proxy/n/nix/public-key"), "{detail}");
}

/// What `setup` writes for each registry kind, against the placeholders the
/// console's snippet tests use, kept in a fixture the console's own test reads
/// (`ui/src/config/registryTypes.cli.test.ts`): the two render the same
/// configuration from separate templates, and this is what compares them.
/// `UPDATE_SNAPSHOTS=1` rewrites the fixture.
#[test]
fn rendered_bodies_match_the_console_fixture() {
    const BASE: &str = "https://batlehub.example.com/proxy/<registry>";
    let targets = [
        TargetId::Cargo,
        TargetId::Npmrc,
        TargetId::Yarnrc,
        TargetId::Pip,
        TargetId::Uv,
        TargetId::Go,
        TargetId::Condarc,
        TargetId::Gemrc,
        TargetId::Terraformrc,
        TargetId::Ansible,
        TargetId::Nix,
        TargetId::Composer,
    ];
    let mut by_kind: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for id in targets {
        let body = render_body(id, BASE);
        assert!(!body.is_empty(), "{id:?} renders nothing");
        for kind in target_types(id, &[]) {
            by_kind.entry(kind).or_default().push(body.clone());
        }
    }
    let rendered = serde_json::to_string_pretty(&by_kind).unwrap() + "\n";
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../ui/src/config/__fixtures__/cli-setup-bodies.json");
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &rendered).unwrap();
    }
    let committed = std::fs::read_to_string(&path).unwrap_or_default();
    assert_eq!(
        committed, rendered,
        "the console fixture is stale: rerun with UPDATE_SNAPSHOTS=1"
    );
}
