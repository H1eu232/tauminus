// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::atomic::{AtomicUsize, Ordering};

use super::parse::{Item, Line, MAX_ALIASES, aliases, read, tokenize};
use super::*;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("tauminus-sshcfg-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn line(keyword: &str, args: &[&str]) -> Line {
    Line {
        keyword: keyword.into(),
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        rest: args.join(" "),
    }
}

#[test]
fn lines_split_on_space_or_equals_and_honour_quotes() {
    // Keyword and arguments only; `rest` is checked on its own below.
    let parsed = |raw: &str| {
        tokenize(raw).map(|l| {
            line(
                &l.keyword,
                &l.args.iter().map(String::as_str).collect::<Vec<_>>(),
            )
        })
    };
    assert_eq!(
        parsed("  HostName db.internal "),
        Some(line("hostname", &["db.internal"]))
    );
    assert_eq!(parsed("Port=2222"), Some(line("port", &["2222"])));
    assert_eq!(parsed("Port = 2222"), Some(line("port", &["2222"])));
    assert_eq!(
        parsed("IdentityFile \"~/.ssh/my key\" other"),
        Some(line("identityfile", &["~/.ssh/my key", "other"]))
    );
    assert_eq!(parsed("Host\ta\tb"), Some(line("host", &["a", "b"])));
    assert_eq!(parsed("   # comment"), None);
    // An unquoted # starting an argument ends the line, as argv_split does.
    assert_eq!(parsed("Host web # main box"), Some(line("host", &["web"])));
    assert_eq!(
        parsed("Host a#b \"#c\""),
        Some(line("host", &["a#b", "#c"]))
    );
    assert_eq!(
        tokenize("ProxyCommand = sh -c \"nc %h %p\"").unwrap().rest,
        "sh -c \"nc %h %p\""
    );
    assert_eq!(parsed(""), None);
    // argv_split: single quotes, escapes, only space and tab separate.
    assert_eq!(
        parsed("HostName 'x.example'"),
        Some(line("hostname", &["x.example"]))
    );
    assert_eq!(
        parsed("IdentityFile my\\ key"),
        Some(line("identityfile", &["my key"]))
    );
    assert_eq!(parsed("Host a\u{a0}b"), Some(line("host", &["a\u{a0}b"])));
    assert_eq!(
        parsed("HostName \"abc"),
        None,
        "an unclosed quote is rejected"
    );
}

#[test]
fn includes_expand_relative_to_dot_ssh_with_globs_in_order() {
    let home = Dir::new();
    home.write(
        ".ssh/config",
        "Host first\nInclude config.d/*.conf ~/extra\nHost last\n",
    );
    home.write(".ssh/config.d/b.conf", "Host b\n");
    home.write(
        ".ssh/config.d/a.conf",
        "Host a\nInclude ../config.d/*.conf\n",
    );
    home.write(".ssh/config.d/.hidden.conf", "Host hidden\n");
    home.write(".ssh/config.d/skip.txt", "Host skipped\n");
    home.write("extra", "Host extra\n");
    let lines = read(&home.0.join(".ssh/config"), &home.0);
    let names = aliases(&lines);
    // a.conf includes the directory again: the recursion stops at the
    // depth limit and every alias is listed once.
    assert_eq!(names, ["first", "a", "b", "extra", "last"]);
}

#[test]
fn aliases_skip_patterns_and_negations_and_repeats() {
    let lines = vec![
        Item::Line(line("host", &["web", "web-*", "!bastion", "db?", "*"])),
        Item::Include(vec![Item::Line(line("host", &["web", "cache"]))]),
        Item::Line(line("hostname", &["ignored"])),
    ];
    assert_eq!(aliases(&lines), ["web", "cache"]);
}

#[test]
fn includes_that_multiply_stop_at_the_budget() {
    let home = Dir::new();
    // Each level reads itself twice: 2^17 reads without a budget.
    let config = home.write(".ssh/config", "Include config config\nHost loop\n");
    let started = std::time::Instant::now();
    let names = aliases(&read(&config, &home.0));
    assert_eq!(names, ["loop"]);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn aliases_with_an_at_sign_are_left_out() {
    let lines = vec![Item::Line(line("host", &["me@box", "box"]))];
    assert_eq!(aliases(&lines), ["box"]);
}

#[test]
fn missing_and_oversized_files_are_skipped() {
    let home = Dir::new();
    let config = home.write(".ssh/config", "Include nowhere/*\nInclude big\nHost ok\n");
    let big = std::fs::File::create(home.0.join(".ssh/big")).unwrap();
    big.set_len(2 * 1024 * 1024).unwrap();
    assert_eq!(aliases(&read(&config, &home.0)), ["ok"]);
}

#[test]
fn defaults_are_dropped_so_hosts_inherit_them() {
    let config = OpenSshConfig::file("x".into(), "/home/me".into(), "me".into(), None);
    let mut host = ConfigHost {
        alias: "a".into(),
        hostname: "a".into(),
        user: Some("me".into()),
        identity_files: DEFAULT_IDENTITIES
            .iter()
            .map(|n| PathBuf::from(format!("~/.ssh/{n}")))
            .collect(),
        ..ConfigHost::default()
    };
    let tidy = config.tidy(host.clone());
    assert_eq!(tidy.user, None);
    assert_eq!(tidy.identity_files, Vec::<PathBuf>::new());
    host.identities_only = true;
    assert_eq!(config.tidy(host).identity_files, Vec::<PathBuf>::new());
}

#[test]
fn the_user_and_keys_are_kept_as_resolved_for_showing() {
    let config = OpenSshConfig::file("x".into(), "/home/me".into(), "me".into(), None);
    let defaults: Vec<PathBuf> = ["id_rsa", "id_ecdsa", "id_ed25519"]
        .iter()
        .map(|n| PathBuf::from(format!("~/.ssh/{n}")))
        .collect();
    // What `ssh -G` prints for an alias that names neither.
    let tidy = config.tidy(ConfigHost {
        alias: "a".into(),
        hostname: "a.test".into(),
        user: Some("me".into()),
        identity_files: defaults.clone(),
        ..ConfigHost::default()
    });
    assert_eq!((tidy.user, tidy.identity_files.len()), (None, 0));
    assert_eq!(tidy.resolved.user.as_deref(), Some("me"));
    assert_eq!(tidy.resolved.identity_files, defaults);
    // The built-in resolver leaves both out: the user is the local one, and
    // the keys OpenSSH's.
    let tidy = config.tidy(ConfigHost {
        alias: "a".into(),
        hostname: "a.test".into(),
        ..ConfigHost::default()
    });
    assert_eq!(tidy.resolved.user.as_deref(), Some("me"));
    assert_eq!(tidy.resolved.identity_files.len(), DEFAULT_IDENTITIES.len());
    assert_eq!(
        tidy.resolved.identity_files.first(),
        Some(&PathBuf::from("~/.ssh/id_rsa"))
    );
    // A key named outright, even a default one, shows as named.
    let tidy = config.tidy(ConfigHost {
        alias: "a".into(),
        hostname: "a.test".into(),
        user: Some("ops".into()),
        identity_files: vec![PathBuf::from("~/.ssh/id_ed25519")],
        ..ConfigHost::default()
    });
    assert_eq!(tidy.resolved.user.as_deref(), Some("ops"));
    assert_eq!(
        tidy.resolved.identity_files,
        [PathBuf::from("~/.ssh/id_ed25519")]
    );
}

/// A config that names `count` hosts: `h0`, `h1` and on.
fn hosts_named(count: usize) -> String {
    (0..count).fold(String::new(), |mut text, n| {
        let _ = std::fmt::Write::write_fmt(&mut text, format_args!("Host h{n}\n"));
        text
    })
}

#[test]
fn every_alias_is_counted_and_the_first_ten_thousand_listed() {
    let dir = Dir::new();
    let text = hosts_named(MAX_ALIASES + 2);
    let file = dir.write("config", &text);
    let (names, total) = parse::named(&read(&file, &dir.0));
    assert_eq!((names.len(), total), (MAX_ALIASES, MAX_ALIASES + 2));
    assert_eq!(names.last().map(String::as_str), Some("h9999"));
}

#[tokio::test]
async fn the_reading_lists_the_first_ten_thousand_and_counts_the_rest() {
    let dir = Dir::new();
    let text = hosts_named(MAX_ALIASES + 1);
    let file = dir.write("config", &text);
    let config = OpenSshConfig::file(file, dir.0.clone(), "me".into(), None);
    let listing = config
        .listing(std::time::Instant::now() + IMPORT_DEADLINE)
        .await
        .unwrap();
    assert_eq!(listing.hosts.len(), MAX_ALIASES);
    assert_eq!(listing.total, MAX_ALIASES + 1);
    assert_eq!(config.alias_count().await, MAX_ALIASES + 1);
}

#[cfg(unix)]
#[tokio::test]
async fn an_ssh_that_hangs_is_cut_off_at_the_callers_deadline() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Dir::new();
    let file = dir.write("config", "Host a\nHost b\n");
    let ssh = dir.write("ssh", "#!/bin/sh\nexec sleep 30\n");
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config = OpenSshConfig::file(file, dir.0.clone(), "me".into(), Some(ssh));
    let started = std::time::Instant::now();
    let listing = config
        .listing(started + Duration::from_millis(300))
        .await
        .unwrap();
    // Well before the 5 s each run may take, let alone the default 30 s.
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(listing.total, 2);
    for host in &listing.hosts {
        assert_eq!(
            host.problem.as_deref(),
            Some("ssh -G did not answer in the time the import allows"),
            "{}",
            host.alias
        );
    }
}

/// Whether the process `pid` still runs: a zombie, killed and waiting to
/// be reaped, counts as gone after a moment.
#[cfg(unix)]
async fn alive(pid: i32) -> bool {
    use nix::sys::signal::kill;
    use nix::unistd::Pid;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        if kill(Pid::from_raw(pid), None).is_err() {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    true
}

#[cfg(unix)]
#[tokio::test]
async fn a_probe_cut_off_at_the_deadline_ends_what_it_started() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Dir::new();
    // The aliases come through an Include, as a config read from a slow
    // mount has them, and the deadline lands while ssh -G runs. It is long
    // enough for both fake `ssh` scripts to start and write their pid on a
    // loaded machine, and shorter than ssh -G's own 5 s.
    let file = dir.write("config", "Include hosts\n");
    dir.write(".ssh/hosts", "Host a\nHost b\n");
    // As a `Match exec` line does: a command in ssh's process group that
    // outlives ssh unless the group ends.
    let pids = dir.0.join("pids");
    let ssh = dir.write(
        "ssh",
        &format!(
            "#!/bin/sh\nsleep 30 &\necho $! >> '{}'\nwait\n",
            pids.display()
        ),
    );
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config = OpenSshConfig::file(file, dir.0.clone(), "me".into(), Some(ssh));
    let started = std::time::Instant::now();

    let listing = config
        .listing(started + Duration::from_secs(2))
        .await
        .unwrap();

    // Cut off at the deadline, before ssh -G's own 5 s.
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(listing.hosts.len(), 2);
    assert!(
        listing
            .hosts
            .iter()
            .all(|h| h.problem.as_deref() == Some(UNRESOLVED))
    );
    let started: Vec<i32> = std::fs::read_to_string(&pids)
        .unwrap()
        .lines()
        .map(|line| line.trim().parse().unwrap())
        .collect();
    assert_eq!(started.len(), 2);
    for pid in started {
        let running = alive(pid).await;
        if running {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        assert!(!running, "{pid} outlived the deadline");
    }
}

#[tokio::test]
async fn the_built_in_resolver_stops_at_the_deadline_and_reports_the_rest() {
    let dir = Dir::new();
    // Each alias is resolved over every line: 10 000 of them take seconds.
    let text: String = (0..MAX_ALIASES).fold(String::new(), |mut text, n| {
        let _ = std::fmt::Write::write_fmt(
            &mut text,
            format_args!("Host h{n}\n  HostName h{n}.internal\n  User u{n}\n"),
        );
        text
    });
    let file = dir.write("config", &text);
    let config = OpenSshConfig::file(file, dir.0.clone(), "me".into(), None);
    let started = std::time::Instant::now();

    let listing = config
        .listing(started + Duration::from_millis(300))
        .await
        .unwrap();

    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(listing.hosts.len(), MAX_ALIASES);
    let first = &listing.hosts[0];
    assert_eq!(
        (first.problem.as_deref(), first.hostname.as_str()),
        (None, "h0.internal")
    );
    let last = listing.hosts.last().unwrap();
    assert_eq!(
        (last.alias.as_str(), last.problem.as_deref()),
        ("h9999", Some(UNRESOLVED))
    );
}

#[test]
fn the_defaults_of_a_newer_openssh_are_dropped_too() {
    // OpenSSH with ML-DSA keys lists `id_mldsa44_ed25519` among the
    // defaults `ssh -G` prints; a host without IdentityFile still inherits.
    let config = OpenSshConfig::file("x".into(), "/home/me".into(), "me".into(), None);
    let host = ConfigHost {
        alias: "a".into(),
        hostname: "a".into(),
        identity_files: ["id_rsa", "id_ed25519_sk", "id_mldsa44_ed25519"]
            .iter()
            .map(|n| PathBuf::from(format!("~/.ssh/{n}")))
            .collect(),
        ..ConfigHost::default()
    };
    assert_eq!(config.tidy(host).identity_files, Vec::<PathBuf>::new());
}

#[cfg(unix)]
#[tokio::test]
async fn an_alias_ssh_rejects_is_reported_not_guessed() {
    let Some(ssh) = find_ssh() else { return };
    let dir = Dir::new();
    let file = dir.write("config", "Host p0\n  Port 0\nHost fine\n");
    let config = OpenSshConfig::file(file, dir.0.clone(), "me".into(), Some(ssh));
    let hosts = config.read().await.unwrap();
    assert_eq!(hosts.len(), 2);
    // ssh rejects the whole config, so neither alias resolves.
    for host in &hosts {
        let problem = host.problem.as_deref().unwrap_or_default();
        assert!(
            problem.to_lowercase().contains("port"),
            "{}: {problem:?}",
            host.alias
        );
    }
}

#[test]
fn ssh_g_output_is_read() {
    let host = parse_ssh_g(
        "web",
        "user deploy\nhostname web.internal\nport 2222\nidentitiesonly yes\n\
         identityfile ~/.ssh/id_work\nproxyjump ops@bastion:2200,edge\nproxycommand none\n",
    );
    assert_eq!(host.hostname, "web.internal");
    assert_eq!(host.user.as_deref(), Some("deploy"));
    assert_eq!(host.port, Some(2222));
    assert_eq!(host.proxy_jump.as_deref(), Some("ops@bastion:2200,edge"));
    assert_eq!(host.proxy_command, None);
    assert!(host.identities_only);
    assert_eq!(host.forward_agent, None);
    assert_eq!(host.set_env, []);
    let host = parse_ssh_g(
        "fa",
        "forwardagent yes\nsetenv LANG=C\nsetenv TEAM=db ops\n",
    );
    assert_eq!(host.forward_agent, Some(true));
    assert_eq!(
        host.set_env,
        [
            ("LANG".into(), "C".into()),
            ("TEAM".into(), "db ops".into())
        ]
    );
    // OpenSSH 8.9 prints a repeated name twice; ssh sends the first.
    let host = parse_ssh_g("r", "setenv A=1\nsetenv A=2\n");
    assert_eq!(host.set_env, [("A".into(), "1".into())]);
    // `ssh -G` prints `no` when nothing sets it.
    assert_eq!(parse_ssh_g("x", "forwardagent no\n").forward_agent, None);
    // A restricted agent's socket is not the default agent.
    assert_eq!(
        parse_ssh_g("x", "forwardagent /run/a.sock\n").forward_agent,
        None
    );
    // IdentityAgent as `ssh -G` prints it; a variable stays one, read when
    // connecting, as ssh reads it.
    let agent = |line: &str| parse_ssh_g("x", line).identity_agent;
    assert_eq!(agent(""), None);
    assert_eq!(agent("identityagent none\n").as_deref(), Some("none"));
    assert_eq!(
        agent("identityagent /Users/me/secretive.ssh\n").as_deref(),
        Some("/Users/me/secretive.ssh")
    );
    assert_eq!(agent("identityagent $HOME\n").as_deref(), Some("$HOME"));
}

/// The built-in resolver against `ssh -G -F`, the reference, on a corpus of
/// configs. Skipped without `ssh`, except in CI.
#[cfg(unix)]
mod corpus {
    use super::*;

    fn corpus(dir: &Dir) -> Vec<(&'static str, String)> {
        let inc = dir.write(
            "inc/part.conf",
            "Host included\n  HostName inc.example.com\n  User inc\n",
        );
        dir.write("inc/d/10-a.conf", "Host globbed-a\n  Port 2001\n");
        dir.write("inc/d/20-b.conf", "Host globbed-b\n  Port 2002\n");
        let glob = dir.0.join("inc/d/*.conf");
        vec![
            ("basic", "Host web\n  HostName web.internal\n  User deploy\n  Port 2222\n".into()),
            ("several aliases", "Host a b c\n  HostName shared.internal\n".into()),
            ("specific then wildcard", "Host web\n  User web\nHost *\n  User everyone\n  Port 2200\n".into()),
            ("wildcard first wins", "Host *\n  User everyone\nHost web\n  User web\n".into()),
            (
                "negation",
                "Host bastion\n  HostName b.internal\nHost * !bastion\n  ProxyJump bastion\nHost app\n".into(),
            ),
            (
                "proxyjump none overrides",
                "Host direct\n  ProxyJump none\nHost *\n  ProxyJump ops@jump:2200\nHost other\n".into(),
            ),
            (
                "proxycommand",
                "Host legacy\n  ProxyCommand ssh -W %h:%p jump.internal\n".into(),
            ),
            ("equals", "Host eq\n  HostName=eq.internal\n  Port = 2201\n  User=root\n".into()),
            (
                "quoted",
                "Host q\n  IdentityFile \"~/.ssh/my key\"\n  IdentitiesOnly yes\n".into(),
            ),
            (
                "identity files accumulate",
                "Host acc\n  IdentityFile ~/.ssh/id_one\nHost a*\n  IdentityFile ~/.ssh/id_two\n".into(),
            ),
            (
                "identities only with defaults",
                "Host only\n  IdentitiesOnly yes\n".into(),
            ),
            (
                "keyword case",
                "HOST up\n  HOSTNAME up.internal\n  user Upper\n  PORT 2203\n".into(),
            ),
            ("hostname token", "Host short\n  HostName %h.example.com\n".into()),
            (
                "comments and blanks",
                "# top\n\nHost c1\n\n  # inside\n  HostName c1.internal\n\n".into(),
            ),
            ("include in a block", format!("Host before\nInclude {}\nHost after\n", inc.display())),
            ("include at the top", format!("Include {}\nHost after\n", inc.display())),
            (
                "include restores the outer block",
                format!("Host outer\nInclude {}\n  Port 2209\n", inc.display()),
            ),
            ("include glob", format!("Include {}\n", glob.display())),
            ("match all", "Host m\n  HostName m.internal\nMatch all\n  User matched\n".into()),
            (
                "repeat block",
                "Host twice\n  Port 2204\nHost twice\n  Port 2205\n  User second\n".into(),
            ),
            ("question mark", "Host w?b\n  Port 2206\nHost web wab\n".into()),
            ("user with at", "Host corp\n  User first.last@corp.example\n".into()),
            ("tabs", "Host\ttabbed\n\tHostName\ttab.internal\n\tPort\t2207\n".into()),
            ("trailing comment", "Host tc # main box\n  HostName tc.internal # the box\n".into()),
            (
                "quoted proxycommand",
                "Host qp\n  ProxyCommand sh -c \"nc %h %p\"\n".into(),
            ),
            (
                "jump then command",
                "Host both\n  ProxyJump j.internal\n  ProxyCommand nc %h %p\n".into(),
            ),
            (
                "command then jump",
                "Host both2\n  ProxyCommand nc %h %p\nHost *\n  ProxyJump bastion\n".into(),
            ),
            (
                "command none blocks a later jump",
                "Host direct2\n  ProxyCommand none\nHost *\n  ProxyJump bastion\n".into(),
            ),
            ("uppercase alias token", "Host Mixed\n  HostName %h.example.com\n".into()),
            (
                "host case matters",
                "Host web\n  User lower\nHost WEB\n  User upper\n".into(),
            ),
            ("single quotes", "Host sq\n  HostName 'sq.internal'\n".into()),
            (
                "duplicate identity file",
                "Host dupid\n  IdentityFile ~/.ssh/k1\n  IdentityFile ~/.ssh/k1\n".into(),
            ),
            (
                "ipv6 hostname",
                "Host six\n  HostName 2001:db8::10\n  Port 2208\n".into(),
            ),
            (
                "forward agent, first wins",
                "Host fa\n  ForwardAgent yes\nHost *\n  ForwardAgent no\nHost fb\n".into(),
            ),
            ("forward agent off", "Host fno\n  ForwardAgent no\n".into()),
            (
                "forward agent with a socket path",
                "Host fpath\n  ForwardAgent ~/.ssh/deploy.sock\n".into(),
            ),
            ("forward agent true", "Host ftrue\n  ForwardAgent true\n".into()),
            ("forward agent false", "Host ffalse\n  ForwardAgent false\n".into()),
            ("setenv repeats a name", "Host serep\n  SetEnv A=1 A=2\n".into()),
            (
                "identity agent, first wins",
                "Host ia\n  IdentityAgent /run/secretive.ssh\nHost *\n  IdentityAgent none\nHost ib\n"
                    .into(),
            ),
            ("identity agent from the environment", "Host ie\n  IdentityAgent SSH_AUTH_SOCK\n".into()),
            ("identity agent variable", "Host iv\n  IdentityAgent $HOME\n".into()),
            (
                "setenv, first line wins",
                "Host se\n  SetEnv LANG=C \"TEAM=db ops\"\n  SetEnv LATER=x\n".into(),
            ),
        ]
    }

    fn ssh() -> Option<PathBuf> {
        let found = find_ssh();
        if found.is_none() {
            assert!(
                std::env::var_os("CI").is_none(),
                "ssh must be installed in CI"
            );
        }
        found
    }

    /// `ssh -G -F file alias`, which must succeed: the reference never
    /// falls back to the resolver it checks.
    async fn reference(ssh: &Path, file: &Path, alias: &str, config: &OpenSshConfig) -> ConfigHost {
        let output = Command::new(ssh)
            .arg("-G")
            .arg("-F")
            .arg(file)
            .arg("--")
            .arg(alias)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "ssh -G {alias} failed");
        comparable(config.tidy(parse_ssh_g(alias, &String::from_utf8_lossy(&output.stdout))))
    }

    /// `host` with OpenSSH's default keys in [`ConfigHost::resolved`] as one
    /// list: which `ssh -G` prints depends on its version.
    fn comparable(mut host: ConfigHost) -> ConfigHost {
        if host
            .resolved
            .identity_files
            .iter()
            .all(|f| is_default_identity(f))
        {
            host.resolved.identity_files.clear();
        }
        host
    }

    #[tokio::test]
    async fn built_in_resolver_agrees_with_ssh_g() {
        let Some(ssh) = ssh() else { return };
        let dir = Dir::new();
        // The built-in reader gets a scratch home, so it cannot reach the
        // real ~/.ssh; corpus includes use absolute paths.
        let home = dir.0.clone();
        let user = std::env::var("USER").unwrap();
        let cases = corpus(&dir);
        assert!(cases.len() >= 20);
        let mut checked = 0;
        for (name, text) in cases {
            let file = dir.write(&format!("{}.conf", name.replace(' ', "-")), &text);
            let built_in = OpenSshConfig::file(file.clone(), home.clone(), user.clone(), None);
            let actual: Vec<_> = built_in
                .read()
                .await
                .unwrap()
                .into_iter()
                .map(comparable)
                .collect();
            let names = aliases(&read(&file, &home));
            assert!(!names.is_empty(), "{name}: no aliases");
            let mut expected = Vec::new();
            for alias in &names {
                expected.push(reference(&ssh, &file, alias, &built_in).await);
            }
            assert_eq!(actual, expected, "{name}");
            checked += expected.len();
        }
        assert!(checked >= 30, "{checked} aliases compared");
    }
}

#[test]
fn a_match_block_setting_forwarding_is_reported_not_guessed() {
    let dir = Dir::new();
    let file = dir.write(
        "config",
        "Match host qm\n  ForwardAgent no\nHost *\n  ForwardAgent yes\nHost qm\n",
    );
    let host = parse::resolve(&read(&file, &dir.0), "qm");
    assert!(host.problem.is_some(), "{host:?}");
    let plain = dir.write(
        "plain",
        "Match host qm\n  User x\nHost qm\n  ForwardAgent yes\n",
    );
    let host = parse::resolve(&read(&plain, &dir.0), "qm");
    assert_eq!(host.problem, None);
    assert_eq!(host.forward_agent, Some(true));
}

#[cfg(windows)]
#[test]
fn windows_probe_fixture() {
    let Some(dir) = std::env::var_os("TAUMINUS_TEST_SSH_G_TREE") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    if std::env::var_os("TAUMINUS_TEST_SSH_G_DESCENDANT").is_some() {
        std::fs::write(dir.join("running"), b"yes").unwrap();
        std::thread::sleep(Duration::from_secs(2));
        std::fs::write(dir.join("outlived"), b"yes").unwrap();
    } else {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "config::tests::windows_probe_fixture"])
            .env("TAUMINUS_TEST_SSH_G_DESCENDANT", "1")
            .spawn()
            .unwrap();
        child.wait().unwrap();
    }
}

#[cfg(windows)]
#[tokio::test]
async fn cancelling_a_windows_probe_stops_its_running_descendant() {
    let dir = Dir::new();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "config::tests::windows_probe_fixture"])
        .env("TAUMINUS_TEST_SSH_G_TREE", &dir.0)
        .kill_on_drop(true);
    let task = tokio::spawn(run_ssh_g(command));
    tokio::time::timeout(Duration::from_secs(4), async {
        while !dir.0.join("running").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::sleep(Duration::from_millis(2100)).await;
    assert!(!dir.0.join("outlived").exists());
}
