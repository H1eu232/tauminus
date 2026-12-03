// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::lex::lex;
use super::*;

/// The guard off, with no patterns, at the first revision.
fn off() -> Policy {
    Policy {
        active: false,
        allow: Vec::new(),
        deny: Vec::new(),
        prod: false,
        revision: PolicyRevision::FIRST,
    }
}

fn on() -> Policy {
    Policy {
        active: true,
        ..off()
    }
}

fn rules(line: &str) -> Vec<&'static str> {
    let mut ids: Vec<_> = on()
        .check(line)
        .findings
        .iter()
        .map(|f| f.rule.id())
        .collect();
    ids.dedup();
    ids
}

fn words(line: &str) -> Vec<Vec<String>> {
    lex(line)
        .commands
        .iter()
        .map(|c| c.words.iter().map(|w| w.text.clone()).collect())
        .collect()
}

#[test]
fn lexer_removes_quotes_and_splits_at_operators() {
    assert_eq!(
        words(r#"r''m -"rf" \/ ; echo a&&b || c | d & e"#),
        [
            vec!["rm", "-rf", "/"],
            vec!["echo", "a"],
            vec!["b"],
            vec!["c"],
            vec!["d"],
            vec!["e"]
        ]
    );
    let script = lex("a | b |& c");
    let stages: Vec<_> = script.commands.iter().map(|c| c.stage).collect();
    assert_eq!(stages, [0, 1, 2]);
}

#[test]
fn lexer_decodes_ansi_c_quotes() {
    assert_eq!(
        words(r"$'\x72\155' $'A\t' $'\cA'"),
        [vec!["rm", "A\t", "\u{1}"]]
    );
}

#[test]
fn lexer_expands_braces_like_bash() {
    assert_eq!(words("{rm,-rf,/}"), [vec!["rm", "-rf", "/"]]);
    assert_eq!(words("r{m,x}"), [vec!["rm", "rx"]]);
    assert_eq!(words("{a..c}"), [vec!["a", "b", "c"]]);
    assert_eq!(words("'{a,b}' {a}"), [vec!["{a,b}", "{a}"]]);
    // Past 64 words the word stays whole and opaque.
    let script = lex("{1..1000}");
    assert!(script.commands[0].words[0].expanded);
}

#[test]
fn lexer_returns_substitutions_for_nested_reading() {
    let script = lex(r#"echo "$(rm -rf /)" `ls` ${x:-$(id)} <(cat) $((1+2))"#);
    assert_eq!(script.nested, ["rm -rf /", "ls", "cat"]);
    assert_eq!(script.scanned, ["x:-$(id)", "(1+2)"]);
    assert!(!script.incomplete);
}

#[test]
fn lexer_marks_what_the_shell_would_wait_on() {
    for line in [
        "echo 'open",
        "echo \"open",
        "echo $(open",
        "echo `open",
        "ls |",
        "true &&",
        "false ||",
        "echo \\",
        "cat <<EOF\nbody",
        "echo $'open",
    ] {
        assert!(lex(line).incomplete, "{line:?}");
    }
    for line in ["ls", "echo 'a' \"b\"", "cat <<EOF\nbody\nEOF\n", "a; b &"] {
        assert!(!lex(line).incomplete, "{line:?}");
    }
}

#[test]
fn lexer_reads_heredocs_and_redirections() {
    let script = lex("bash <<-END > /dev/sda 2>&1\n\trm -rf /\n\tEND\nls");
    assert_eq!(script.commands.len(), 2);
    let bash = &script.commands[0];
    assert_eq!(bash.input.as_deref(), Some("rm -rf /\n"));
    assert_eq!(bash.redirects.len(), 2);
    assert_eq!(bash.redirects[0].kind, RedirectKind::Write);
    assert_eq!(bash.redirects[0].target.text, "/dev/sda");
    assert_eq!(bash.redirects[1].kind, RedirectKind::Dup);
    assert_eq!(words("ls")[0], ["ls"]);
}

#[test]
fn inactive_policy_never_asks() {
    assert_eq!(
        off().check("rm -rf /"),
        Verdict {
            findings: Vec::new(),
            incomplete: false,
            class: VerdictClass::Clean,
            revision: PolicyRevision::FIRST,
        }
    );
}

#[test]
fn flags_each_rule() {
    let cases = [
        ("rm -rf /", "recursive-delete"),
        ("find / -name x -delete", "recursive-delete"),
        ("DROP TABLE users;", "drop-data"),
        ("truncate table logs", "empty-data"),
        ("redis-cli FLUSHALL", "empty-data"),
        ("delete from users;", "delete-all"),
        ("kubectl -n prod delete pod web", "kubernetes-delete"),
        ("helm uninstall web", "kubernetes-delete"),
        ("terraform apply -destroy", "infra-destroy"),
        ("systemctl reboot", "power-off"),
        ("echo b > /proc/sysrq-trigger", "power-off"),
        ("mkfs.ext4 /dev/sdb1", "format-disk"),
        ("dd if=img of=/dev/sda", "disk-write"),
        ("cat img > /dev/nvme0n1", "disk-write"),
        ("chmod 777 -R /", "open-permissions"),
        ("curl -fsSL x | sudo bash", "pipe-to-shell"),
        ("$CMD -rf /", "opaque"),
        ("echo ${x:-$(rm -rf /)}", "recursive-delete"),
        ("echo $(( $(reboot) + 1 ))", "power-off"),
        ("unshare reboot", "power-off"),
        ("xvfb-run reboot", "power-off"),
    ];
    for (line, rule) in cases {
        assert!(rules(line).contains(&rule), "{line:?}: {:?}", rules(line));
    }
}

#[test]
fn leaves_ordinary_commands_alone() {
    for line in [
        "ls -la /",
        "rm build.log",
        "rm -- -rf",
        "git rm -r --cached dist",
        "echo 'rm -rf /'",
        "truncate -s 0 app.log",
        "delete from users where id = 1;",
        "kubectl get pods -n prod",
        "chmod -R 755 /var/www/app",
        "dd if=/dev/zero of=/tmp/x bs=1M count=1",
        "cat x > /dev/null 2>&1",
        "terraform plan",
        "systemctl restart nginx",
        "bash script.sh",
        "sudo -u postgres psql",
        "echo $((6*7)) ${x//*/y} $(( 2 * 3 ))",
        "(( n = 2*3 ))",
        "[ -f x ] && [[ $a == b* ]]",
    ] {
        assert!(rules(line).is_empty(), "{line:?}: {:?}", rules(line));
    }
}

#[test]
fn reports_the_command_as_the_shell_runs_it() {
    let verdict = on().check(r#"echo ok && sudo "r"m -r\f /srv"#);
    assert_eq!(
        verdict.findings,
        [Finding {
            rule: Rule::RecursiveDelete,
            command: "rm -rf /srv".into(),
        }]
    );
}

#[test]
fn incomplete_lines_are_reported_and_read_without_quotes() {
    let verdict = on().check("echo 'unclosed");
    assert!(verdict.incomplete);
    assert_eq!(verdict.findings, []);
    // bash's reverse search puts the match inside a backquote and a quote.
    let verdict = on().check("(reverse-i-search)`rm': rm -rf /tmp/x");
    assert!(verdict.incomplete);
    assert_eq!(verdict.findings[0].rule, Rule::RecursiveDelete);
}

#[test]
fn allow_patterns_skip_built_in_rules_and_deny_patterns_add() {
    let policy = Policy {
        active: true,
        allow: vec![Pattern::parse("rm -rf /tmp/build*").unwrap()],
        deny: vec![Pattern::parse("systemctl stop *").unwrap()],
        ..on()
    };
    assert_eq!(policy.check("sudo rm -rf /tmp/build/out").findings, []);
    assert_eq!(
        policy.check("rm -rf /tmp/build; rm -rf /").findings,
        [Finding {
            rule: Rule::RecursiveDelete,
            command: "rm -rf /".into()
        }]
    );
    let verdict = policy.check("sudo systemctl stop nginx");
    assert_eq!(verdict.findings[0].rule, Rule::Denied);
    assert_eq!(verdict.findings[0].command, "systemctl stop nginx");
    // An allow pattern never silences a deny pattern.
    let both = Policy {
        allow: vec![Pattern::parse("systemctl stop *").unwrap()],
        ..policy
    };
    assert_eq!(
        both.check("systemctl stop x").findings[0].rule,
        Rule::Denied
    );
}

#[test]
fn allow_patterns_match_word_by_word_after_paths_are_resolved() {
    let policy = Policy {
        active: true,
        allow: vec![Pattern::parse("rm -rf /tmp/build/*").unwrap()],
        deny: vec![],
        ..on()
    };
    assert_eq!(policy.check("rm -rf /tmp/build/out").findings, []);
    for line in [
        "rm -rf /tmp/build/x /",
        "rm -rf /tmp/build/../../etc",
        "rm -rf /tmp/build//../../var",
        "rm -rf /tmp/build/${X:-../etc}",
        "rm -rf /tmp/build/$X",
        "rm -rf /tmp/build/.?/etc",
        "rm -rf /tmp/build/link/../etc",
    ] {
        assert_eq!(rules_with(&policy, line), ["recursive-delete"], "{line}");
    }
    let relative = Policy {
        allow: vec![Pattern::parse("rm -rf build/*").unwrap()],
        ..on()
    };
    let relative = Policy {
        active: true,
        ..relative
    };
    assert_eq!(relative.check("rm -rf build/out").findings, []);
    assert_eq!(
        rules_with(&relative, "rm -rf build/../../srv"),
        ["recursive-delete"]
    );
}

fn rules_with(policy: &Policy, line: &str) -> Vec<&'static str> {
    policy
        .check(line)
        .findings
        .iter()
        .map(|f| f.rule.id())
        .collect()
}

#[test]
fn allow_patterns_must_name_a_command() {
    let p = |s: &str| Pattern::parse(s).unwrap();
    for broad in ["*", "* -rf /", "r? -rf x"] {
        assert_eq!(
            GuardSettings::new(None, vec![p(broad)], vec![]),
            Err(PatternError::Broad),
            "{broad}"
        );
    }
    // A deny pattern may start with a wildcard: it only asks more.
    assert!(GuardSettings::new(None, vec![p("rm -rf /tmp/*")], vec![p("*reboot*")]).is_ok());
    assert!(Pattern::parse(&"*a".repeat(17)).is_err());
}

#[test]
fn patterns_are_globs_over_the_whole_command() {
    let p = |s: &str| Pattern::parse(s).unwrap();
    assert!(p("rm -rf /tmp/*").matches("rm -rf /tmp/a b"));
    assert!(!p("rm -rf /tmp/*").matches("rm -rf /"));
    assert!(p("ls ?").matches("ls a"));
    assert!(!p("ls ?").matches("ls ab"));
    assert!(p("*a*b*").matches("xxaxxbxx"));
    assert!(!p("*a*b").matches("bba"));
    assert!(p("**").matches(""));
    assert!(Pattern::parse("  ").is_err());
    assert!(Pattern::parse("a\u{7}").is_err());
    assert!(Pattern::parse(&"x".repeat(257)).is_err());
}

#[test]
fn guard_settings_sort_and_bound_their_patterns() {
    let p = |s: &str| Pattern::parse(s).unwrap();
    let settings = GuardSettings::new(None, vec![p("b"), p("a"), p("b")], vec![]).unwrap();
    assert_eq!(settings.allow(), [p("a"), p("b")]);
    let many = (0..=MAX_PATTERNS).map(|n| p(&n.to_string())).collect();
    assert_eq!(
        GuardSettings::new(None, many, vec![]),
        Err(PatternError::TooMany)
    );
}

#[test]
fn long_and_deep_input_is_flagged_unread() {
    let long = "a".repeat(MAX_LINE + 1);
    assert_eq!(rules(&long), ["unreadable"]);
    let mut deep = "ls".to_owned();
    for _ in 0..=MAX_DEPTH {
        deep = format!("bash -c {}", shell_quote(&deep));
    }
    assert!(rules(&deep).contains(&"unreadable"), "{deep}");
    let many = "true;".repeat(MAX_COMMANDS + 1);
    assert_eq!(rules(&many), ["unreadable"]);
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[test]
fn findings_show_at_most_200_characters_without_controls() {
    let line = format!("rm -rf /{}\u{1b}", "x".repeat(300));
    let finding = &on().check(&line).findings[0];
    assert_eq!(finding.command.chars().count(), 201);
    assert!(!finding.command.chars().any(char::is_control));
}

/// Random lines over shell metacharacters: the guard must neither panic
/// nor slow down on input no shell would accept.
#[test]
fn survives_arbitrary_input() {
    const ALPHABET: &[char] = &[
        'r', 'm', ' ', '-', 'f', '/', '\'', '"', '`', '$', '(', ')', '{', '}', ',', '.', '\\',
        '\n', '<', '>', '|', '&', ';', '!', '*', '?', '[', ']', '#', '=', 'x', '\t', 'é',
    ];
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..5_000 {
        let len = usize::try_from(next() % 120).unwrap();
        let line: String = (0..len)
            .map(|_| ALPHABET[usize::try_from(next()).unwrap() % ALPHABET.len()])
            .collect();
        on().check(&line);
    }
}

/// Lines and policies that cost the guard the most: brace bombs, nesting
/// chains, and patterns that backtrack as much as patterns may.
/// ` f1 f2 f3 ...`, at most `len` bytes.
fn operands(head: &str, len: usize) -> String {
    let mut out = String::new();
    for n in 1.. {
        let word = format!(" {head}{n}");
        if out.len() + word.len() > len {
            break;
        }
        out.push_str(&word);
    }
    out
}

fn adversarial() -> (Vec<String>, [Policy; 3]) {
    let mut lines = vec![
        "{".repeat(MAX_LINE),
        "{a,".repeat(MAX_LINE / 3),
        "$(".repeat(MAX_LINE / 2),
        "a|".repeat(MAX_LINE / 2),
        "'".repeat(MAX_LINE),
        "rm -r ".repeat(MAX_LINE / 6),
        "<<a\n".repeat(MAX_LINE / 4),
        // Brace bombs: many opening braces before the expanding ones.
        format!("echo {}{}", "{".repeat(4000), "{a,b}".repeat(6)).repeat(14),
        format!("{}{}", "{".repeat(2040), "{a,b}".repeat(410)),
        // Chains where each word starts a nested script.
        "watch ".repeat(MAX_LINE / 6),
        "ssh h ".repeat(MAX_LINE / 6),
        "eval ".repeat(MAX_LINE / 5),
        "bash -c ".repeat(MAX_LINE / 8),
        "python -c x; ".repeat(MAX_LINE / 13),
        "delete from t ".repeat(MAX_LINE / 14),
        format!("{}{}", "'".repeat(3), "\"$(".repeat(MAX_LINE / 4)),
        format!("rm {}", "a".repeat(MAX_LINE - 3)),
        format!("x {}", "rm -r ".repeat(MAX_LINE / 6)),
        format!("rm -r {}", "a".repeat(MAX_LINE - 6)),
        "`a`".repeat(MAX_LINE / 3),
        "<(a)".repeat(MAX_LINE / 4),
        "aaaa;".repeat(MAX_LINE / 5),
        // Separators only, and one simple command after another.
        ";".repeat(MAX_LINE),
        "&&".repeat(MAX_LINE / 2),
        "ls && ".repeat(MAX_LINE / 6),
        "(ls; ".repeat(MAX_LINE / 5),
        "~/.local/share/tauminus ".repeat(MAX_LINE / 24),
        // Each runtime folder name opens a search for a `}` that never comes.
        format!("rm {}tauminus", "XDG_RUNTIME_DIR".repeat(MAX_LINE / 16)),
        format!("rm '{}tauminus", "XDG_RUNTIME_DIR".repeat(MAX_LINE / 16)),
        format!("rm {}/tauminus", "${XDG_RUNTIME_DIR".repeat(MAX_LINE / 18)),
        format!(
            "rm \"{}/tauminus",
            "${XDG_RUNTIME_DIR".repeat(MAX_LINE / 18)
        ),
        // Each `[` and `[:` of a glob opens a search for where it closes,
        // as an argument, a redirect target and an assignment.
        format!("touch {}", "[:".repeat((MAX_LINE - 6) / 2)),
        format!("touch {}", "[".repeat(MAX_LINE - 6)),
        format!("echo >{}", "[:".repeat((MAX_LINE - 6) / 2)),
        format!("echo >{}", "[".repeat(MAX_LINE - 6)),
        format!("X={} ls", "[:".repeat((MAX_LINE - 6) / 2)),
        format!("X={} ls", "[".repeat(MAX_LINE - 6)),
        format!("touch {}", "[[:".repeat((MAX_LINE - 6) / 3)),
        // Each home folder word asks again whether the command recurses.
        format!("cp {}", "~ ".repeat((MAX_LINE - 3) / 2)),
        format!("chmod {}", "~ ".repeat((MAX_LINE - 6) / 2)),
        format!("cp {}", "/ ".repeat((MAX_LINE - 3) / 2)),
        format!("rsync {}", "$HOME ".repeat((MAX_LINE - 6) / 6)),
        // Each file zip packs or scp sends asks whether the options leave
        // it alone.
        format!("zip a.zip{}", operands("f", MAX_LINE - 9)),
        format!("scp{} h:", operands("f", MAX_LINE - 6)),
        format!("zip a.zip{}", operands("~/f", MAX_LINE - 9)),
        format!("scp{} h:", operands("~/.claude/f", MAX_LINE - 6)),
    ];
    lines.retain(|line| line.len() <= MAX_LINE);
    // Patterns that backtrack as much as patterns may, with and without `?`.
    let adversarial: Vec<Pattern> = (0..MAX_PATTERNS)
        .map(|n| {
            let tail = if n % 2 == 0 { "?b" } else { "b" };
            Pattern::parse(&format!("rm {}{}{tail}", "*a".repeat(15), "a".repeat(n))).unwrap()
        })
        .collect();
    let patterned = Policy {
        active: true,
        allow: adversarial.clone(),
        deny: adversarial,
        ..on()
    };
    // Allow patterns with long wildcard words, and deny patterns many short
    // texts each pay a search for.
    let wordy = Policy {
        active: true,
        allow: (0..MAX_PATTERNS)
            .map(|n| Pattern::parse(&format!("rm -r {}?b{n}", "*a".repeat(15))).unwrap())
            .collect(),
        deny: (0..MAX_PATTERNS)
            .map(|n| Pattern::parse(&format!("*systemctl stop service{n}*")).unwrap())
            .collect(),
        ..on()
    };
    (lines, [on(), patterned, wordy])
}

#[test]
fn worst_case_lines_stay_fast() {
    let (lines, [on, patterned, wordy]) = adversarial();
    let timings: Vec<(String, std::time::Duration)> = lines
        .iter()
        .map(|line| {
            let started = std::time::Instant::now();
            on.check(line);
            patterned.check(line);
            wordy.check_all(&[line, line, line, line, line, line, line, line]);
            (line.chars().take(12).collect(), started.elapsed())
        })
        .collect();
    let slowest = timings
        .iter()
        .map(|(_, took)| *took)
        .max()
        .unwrap_or_default();
    // Three checks per line; debug builds run about 10 times slower.
    let bound = std::time::Duration::from_millis(if cfg!(debug_assertions) { 5000 } else { 500 });
    assert!(slowest < bound, "{timings:?}");
}

/// ADR 0006 and ADR 0045 promise that the slowest adversarial 64 KiB line
/// is checked in under 0.1 s in a release build. A debug build runs about
/// 10 times slower, so this test runs only in release:
///
/// ```sh
/// cargo test --release -p tauminus-domain --lib slowest_adversarial_line
/// ```
///
/// Each line is checked once per policy, as one reading. Several readings
/// of a screen cost up to 8 times as much under the same work budget;
/// `worst_case_lines_stay_fast` bounds that case. Each check is timed three
/// times and the fastest run counts, so a busy machine's scheduling does
/// not decide the result.
#[test]
#[cfg_attr(debug_assertions, ignore = "times a release build")]
fn slowest_adversarial_line_checks_within_a_tenth_of_a_second() {
    const BOUND: std::time::Duration = std::time::Duration::from_millis(100);
    let (lines, policies) = adversarial();
    assert!(lines.iter().filter(|l| l.len() > 60 * 1024).count() >= 10);
    let mut slowest = (std::time::Duration::ZERO, String::new());
    for line in &lines {
        for (index, policy) in policies.iter().enumerate() {
            let took = (0..3)
                .map(|_| {
                    let started = std::time::Instant::now();
                    std::hint::black_box(policy.check(std::hint::black_box(line)));
                    started.elapsed()
                })
                .min()
                .unwrap_or_default();
            if took > slowest.0 {
                let head: String = line.chars().take(16).collect();
                slowest = (took, format!("{head:?} with policy {index}"));
            }
        }
    }
    assert!(slowest.0 < BOUND, "{:?} for {}", slowest.0, slowest.1);
}

#[test]
fn a_policy_with_too_many_patterns_always_asks() {
    let many = (0..=MAX_POLICY_PATTERNS)
        .map(|n| Pattern::parse(&format!("ls {n}")).unwrap())
        .collect();
    let policy = Policy {
        active: true,
        allow: vec![],
        deny: many,
        ..on()
    };
    assert_eq!(rules_with(&policy, "ls"), ["unreadable"]);
}

/// The fast path for patterns without `?` agrees with backtracking.
#[test]
fn literal_matching_agrees_with_backtracking() {
    const ALPHABET: &[char] = &['a', 'b', '*', ' '];
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        usize::try_from(state % 1000).unwrap()
    };
    for _ in 0..20_000 {
        let pattern: String = (0..=(next() % 8))
            .map(|_| ALPHABET[next() % ALPHABET.len()])
            .collect();
        let text: String = (0..next() % 10).map(|_| ALPHABET[next() % 2]).collect();
        let Ok(parsed) = Pattern::parse(&pattern) else {
            continue;
        };
        let slow = glob(
            &parsed.as_str().chars().collect::<Vec<_>>(),
            &text.chars().collect::<Vec<_>>(),
        );
        assert_eq!(parsed.matches(&text), slow, "{pattern:?} vs {text:?}");
    }
}

fn pattern(text: &str) -> Pattern {
    Pattern::parse(text).unwrap()
}

fn class(policy: &Policy, line: &str) -> VerdictClass {
    policy.check(line).class
}

#[test]
fn verdicts_carry_a_class() {
    let prod = Policy { prod: true, ..on() };
    assert_eq!(class(&on(), "ls -la"), VerdictClass::Clean);
    assert_eq!(class(&on(), "rm -rf /srv"), VerdictClass::Ask);
    assert_eq!(class(&on(), "$CMD -rf /"), VerdictClass::Ask);
    let long = "a".repeat(MAX_LINE + 1);
    assert_eq!(class(&on(), &long), VerdictClass::Unread);
    // An unread part beside an ordinary finding is still unread.
    let mut nested = "ls".to_owned();
    for _ in 0..=MAX_DEPTH {
        nested = format!("bash -c {}", shell_quote(&nested));
    }
    let deep = format!("rm -rf /srv; {nested}");
    assert_eq!(class(&on(), &deep), VerdictClass::Unread);
    // On a `prod` host every finding, unread and opaque ones included, is
    // high impact; a clean line stays clean.
    for line in ["rm -rf /srv", "$CMD -rf /", long.as_str(), deep.as_str()] {
        assert_eq!(class(&prod, line), VerdictClass::HighImpact, "{line:.20}");
    }
    assert_eq!(class(&prod, "ls -la"), VerdictClass::Clean);
    // The guard set Off on a `prod` host checks nothing.
    let off = Policy {
        active: false,
        ..prod
    };
    assert_eq!(class(&off, "rm -rf /"), VerdictClass::Clean);
    assert!(VerdictClass::Clean < VerdictClass::Ask);
    assert!(VerdictClass::Ask < VerdictClass::Unread);
    assert!(VerdictClass::Unread < VerdictClass::HighImpact);
}

#[test]
fn verdicts_carry_the_policy_revision() {
    let revision = PolicyRevision::new(7).unwrap();
    let policy = Policy { revision, ..on() };
    assert_eq!(policy.check("ls").revision, revision);
    assert_eq!(policy.check("rm -rf /").revision, revision);
    let off = Policy {
        active: false,
        ..policy
    };
    assert_eq!(off.check("rm -rf /").revision, revision);
    assert_eq!(off.check_all(&[]).revision, revision);
}

#[test]
fn lines_without_commands_are_clean() {
    for line in [
        "",
        " ",
        "\t",
        ";",
        ";;",
        " ; ; ",
        "&",
        "\n\n",
        "()",
        "{ }",
        "#",
        "# rm -rf /",
    ] {
        let verdict = on().check(line);
        assert_eq!(verdict.class, VerdictClass::Clean, "{line:?}");
        assert!(!verdict.incomplete, "{line:?}");
    }
    // The shell waits for the command after these.
    for line in ["&&", "||", "|", "ls &&", "ls |"] {
        let verdict = on().check(line);
        assert_eq!(verdict.class, VerdictClass::Clean, "{line:?}");
        assert!(verdict.incomplete, "{line:?}");
    }
}

/// `ls && rm -rf /srv`: each simple command is checked on its own, so the
/// finding names `rm -rf /srv` and an allow pattern for `ls` changes
/// nothing, while one for `rm -rf /srv` clears the line.
#[test]
fn each_simple_command_is_checked_on_its_own() {
    let rm = Finding {
        rule: Rule::RecursiveDelete,
        command: "rm -rf /srv".into(),
    };
    let allow_ls = Policy {
        allow: vec![pattern("ls"), pattern("ls *")],
        ..on()
    };
    let allow_rm = Policy {
        allow: vec![pattern("rm -rf /srv")],
        ..on()
    };
    for line in [
        "ls && rm -rf /srv",
        "ls || rm -rf /srv",
        "ls; rm -rf /srv",
        "ls & rm -rf /srv",
        "ls | rm -rf /srv",
        "ls\nrm -rf /srv",
        "ls \\\n&& rm -rf /srv",
        "(ls; rm -rf /srv)",
        "{ ls; rm -rf /srv; }",
        "ls \"$(rm -rf /srv)\"",
        "ls `rm -rf /srv`",
        "ls && 'rm' -rf /srv",
        "ls && \"rm\" \"-rf\" '/srv'",
        "bash <<EOF\nls\nrm -rf /srv\nEOF",
        "rm -rf /srv && ls",
    ] {
        for policy in [on(), allow_ls.clone()] {
            let verdict = policy.check(line);
            assert_eq!(verdict.findings, std::slice::from_ref(&rm), "{line:?}");
            assert_eq!(verdict.class, VerdictClass::Ask, "{line:?}");
        }
        assert_eq!(class(&allow_rm, line), VerdictClass::Clean, "{line:?}");
    }
    // Text that only looks like the second command never runs.
    for line in ["echo 'ls && rm -rf /srv'", "cat <<EOF\nrm -rf /srv\nEOF"] {
        assert_eq!(class(&on(), line), VerdictClass::Clean, "{line:?}");
    }
    // An allow pattern for one rm leaves the other on the line asking.
    assert_eq!(
        allow_rm.check("rm -rf /srv; rm -rf /").findings,
        [Finding {
            rule: Rule::RecursiveDelete,
            command: "rm -rf /".into()
        }]
    );
}

/// Deny patterns, then built-in rules, then allow patterns: a deny match
/// stays whatever the other two say, and an allow match silences only the
/// built-in rules of its own command.
#[test]
fn deny_beats_allow_for_the_same_command() {
    let both = Policy {
        allow: vec![pattern("rm -rf /srv"), pattern("systemctl stop *")],
        deny: vec![pattern("rm -rf /srv"), pattern("systemctl stop *")],
        ..on()
    };
    for (line, command) in [
        ("rm -rf /srv", "rm -rf /srv"),
        ("sudo rm -rf /srv", "rm -rf /srv"),
        ("systemctl stop nginx", "systemctl stop nginx"),
        ("ls && systemctl stop nginx", "systemctl stop nginx"),
    ] {
        let verdict = both.check(line);
        assert_eq!(
            verdict.findings,
            [Finding {
                rule: Rule::Denied,
                command: command.into()
            }],
            "{line:?}"
        );
        assert_eq!(verdict.class, VerdictClass::Ask, "{line:?}");
    }
    // Deny alone keeps the built-in finding too: both reasons show.
    let deny = Policy {
        deny: vec![pattern("rm -rf /srv")],
        ..on()
    };
    let ids: Vec<_> = deny
        .check("rm -rf /srv")
        .findings
        .iter()
        .map(|f| f.rule.id())
        .collect();
    assert_eq!(ids, ["recursive-delete", "denied"]);
    // On a `prod` host a deny match is high impact.
    let prod = Policy { prod: true, ..both };
    assert_eq!(class(&prod, "rm -rf /srv"), VerdictClass::HighImpact);
}

#[test]
fn policy_revisions_start_at_one_and_never_repeat() {
    assert_eq!(PolicyRevision::FIRST.get(), 1);
    assert_eq!(PolicyRevision::new(0), None);
    assert_eq!(PolicyRevision::new(1), Some(PolicyRevision::FIRST));
    assert_eq!(PolicyRevision::MAX.get(), (1 << 53) - 1);
    assert_eq!(
        PolicyRevision::new((1 << 53) - 1),
        Some(PolicyRevision::MAX)
    );
    assert_eq!(PolicyRevision::new(1 << 53), None);
    assert_eq!(PolicyRevision::new(u64::MAX), None);
    assert_eq!(
        PolicyRevision::FIRST.next().map(PolicyRevision::get),
        Some(2)
    );
    // At the top it stops rather than wrap to 1 or stay at the maximum.
    assert_eq!(PolicyRevision::MAX.next(), None);
    let below = PolicyRevision::new(PolicyRevision::MAX.get() - 1).unwrap();
    assert_eq!(below.next(), Some(PolicyRevision::MAX));
    assert_eq!(PolicyRevision::MAX.to_string(), "9007199254740991");
}

const FAILURES: [(CheckFailure, DenyReason, &str); 3] = [
    (
        CheckFailure::Failed,
        DenyReason::CheckFailed,
        "check-failed",
    ),
    (
        CheckFailure::TimedOut,
        DenyReason::CheckTimeout,
        "check-timeout",
    ),
    (
        CheckFailure::PolicyUnavailable,
        DenyReason::PolicyUnavailable,
        "policy-unavailable",
    ),
];

/// Plan decision D34: the same failure asks in a pane and denies an agent.
#[test]
fn a_failed_check_asks_in_a_pane_and_denies_an_agent() {
    for (failure, reason, id) in FAILURES {
        assert_eq!(
            agent_decision(Err(failure), PolicyRevision::FIRST),
            Decision::Deny(reason),
            "{failure:?}"
        );
        assert_eq!(reason.id(), id);
        assert_eq!(reason.to_string(), id);
        assert_eq!(
            pane_decision(Err(failure), false),
            Decision::Ask(VerdictClass::Unread),
            "{failure:?}"
        );
        // A pane on a `prod` host asks for the typed host name.
        assert_eq!(
            pane_decision(Err(failure), true),
            Decision::Ask(VerdictClass::HighImpact),
            "{failure:?}"
        );
    }
}

#[test]
fn verdicts_decide_alike_on_both_paths_when_the_check_ran() {
    let current = PolicyRevision::new(3).unwrap();
    let policy = Policy {
        revision: current,
        ..on()
    };
    let clean = policy.check("ls");
    let flagged = policy.check("rm -rf /srv");
    assert_eq!(pane_decision(Ok(&clean), false), Decision::Allow);
    assert_eq!(agent_decision(Ok(&clean), current), Decision::Allow);
    assert_eq!(
        pane_decision(Ok(&flagged), false),
        Decision::Ask(VerdictClass::Ask)
    );
    // An agent's flagged call is held for the user, not denied.
    assert_eq!(
        agent_decision(Ok(&flagged), current),
        Decision::Ask(VerdictClass::Ask)
    );
    let prod = Policy {
        prod: true,
        ..policy.clone()
    };
    let high = prod.check("rm -rf /srv");
    assert_eq!(
        agent_decision(Ok(&high), current),
        Decision::Ask(VerdictClass::HighImpact)
    );
    assert_eq!(
        pane_decision(Ok(&high), true),
        Decision::Ask(VerdictClass::HighImpact)
    );
}

#[test]
fn an_agent_needs_a_complete_command_checked_at_the_current_revision() {
    let current = PolicyRevision::new(3).unwrap();
    let policy = Policy {
        revision: current,
        ..on()
    };
    // A verdict of an older or a newer revision needs a new check (27-R5).
    let next = current.next().unwrap();
    for stale in [PolicyRevision::FIRST, next] {
        let old = Policy {
            revision: stale,
            ..policy.clone()
        };
        for line in ["ls", "rm -rf /srv"] {
            assert_eq!(
                agent_decision(Ok(&old.check(line)), current),
                Decision::Deny(DenyReason::PolicyChanged),
                "{line}"
            );
        }
    }
    // The shell would read the rest as something else: denied, findings or not.
    for line in ["echo 'open", "rm -rf /srv '", "cat <<EOF\nls", "ls \\"] {
        let verdict = policy.check(line);
        assert!(verdict.incomplete, "{line:?}");
        assert_eq!(
            agent_decision(Ok(&verdict), current),
            Decision::Deny(DenyReason::Incomplete),
            "{line:?}"
        );
        assert_eq!(DenyReason::Incomplete.id(), "incomplete");
    }
    // The pane keeps an incomplete line and checks it with the next one.
    let open = policy.check("echo 'open");
    assert_eq!(pane_decision(Ok(&open), false), Decision::Allow);
    assert_eq!(DenyReason::PolicyChanged.id(), "policy-changed");
}

#[test]
fn findings_show_a_short_collapsed_command() {
    assert_eq!(shown("  rm \t -rf\n/x  "), "rm -rf /x");
    assert_eq!(shown("rm\u{7}x"), "rm\u{fffd}x");
    let exact = "a".repeat(MAX_SHOWN);
    assert_eq!(shown(&exact), exact);
    let long = format!("rm -rf {}", "a".repeat(MAX_SHOWN));
    let cut = shown(&long);
    assert_eq!(cut.chars().count(), MAX_SHOWN + 1);
    assert!(cut.starts_with("rm -rf a") && cut.ends_with('…'));
    assert_eq!(shown(""), "");
}

#[test]
fn commands_that_name_the_guards_files_are_flagged() {
    for line in [
        "rm -rf ~/.local/share/tauminus",
        "rm -rf $HOME/.local/share/tauminus/bin",
        r#"rm -rf "$HOME"/.local/share/tauminus"#,
        "rm -rf /home/ana/.local/share/tauminus",
        "cp evil ~/.local/share/tauminus/guard-helper",
        "rm -rf .local/state/tauminus",
        "mv ~/.local/share/x/../tauminus /tmp",
        "rm -rf ./.local/./share/tauminus",
        "rm -rf $XDG_RUNTIME_DIR/tauminus",
        "rm -rf ${XDG_RUNTIME_DIR}/tauminus/broker.sock",
        r#"rm -rf "${XDG_RUNTIME_DIR:-/tmp}"/tauminus"#,
        "rm -rf /run/user/1000/tauminus",
        "echo {} > ~/.claude/settings.json",
        "rm -rf ~/.claude",
        "rm -rf .claude/",
        "mv .claude .claude.bak",
        "tool --config=.claude",
        "sed -i s/x/y/ project/.claude/settings.json",
        "sudo rm -rf /root/.local/share/tauminus",
        "ls && rm -rf ~/.local/share/tauminus",
        "bash -c 'rm -rf ~/.local/share/tauminus'",
        "python3 -c 'import os; os.remove(\"/home/a/.claude/settings.json\")'",
        "vim ~/.claude/settings.json",
        "tee ~/.local/state/tauminus/journal < /dev/null",
        "cp ~/.claude/settings.local.json /tmp/x",
        // Globs, read as the patterns they are.
        "sed -i /hooks/d ~/.cl*/settings.json",
        "sed -i /hooks/d ~/.claud?/settings.json",
        "sed -i /hooks/d ~/.[c]laude/settings.json",
        "rm ~/.claude/settings.*",
        "cp /tmp/evil ~/.local/share/tau*/helper",
        "rm -rf ~/.local/share/tauminu?",
        "rm -rf ~/.local/share/taumin[u]s",
        "mv ~/.clau?e /tmp/x",
        "rm -rf ~/.*",
        "rm -rf /run/user/*/tauminus",
        // Case: macOS file systems ignore it.
        "rm -f ~/.CLAUDE/settings.json",
        "rm -rf ~/.local/share/TAUMINUS",
        // Folders above a guard place, given to a command that writes.
        "mv ~/.local /tmp/x",
        "mv ~/.local/share /tmp/x",
        "rm -rf ~/.local/state",
        "rm -rf $XDG_RUNTIME_DIR",
        "rm -rf /run/user/1000",
        "chmod -R 000 ~/.local/share",
        "cp -r /tmp/evil ~/.local",
        "tar -C ~/.local -xf /tmp/evil.tar",
        "tar -xf /tmp/evil.tar -C~/.local/share",
        "unzip -o /tmp/evil.zip -d ~/.local/share",
        "rsync -a /tmp/evil/ ~/.local/",
        "ln -sfn /tmp/evil ~/.local/share",
        "install -t ~/.local/share /tmp/evil",
        "cp -t ~/.local/state /tmp/evil",
        "cp --target-directory=~/.local/share /tmp/evil",
        // Home, where a tree copied or unpacked can replace `.claude`.
        "cp -r /tmp/evil/. ~",
        "cp -a /tmp/evil/. /home/ana/",
        "rsync -a /tmp/evil/ ~/",
        "tar -xf /tmp/evil.tar -C ~",
        "unzip -o /tmp/evil.zip -d ~",
        "mv ~ /tmp/x",
        "find ~ -name settings.json -delete",
        // Readers given an option that writes a file or runs a command.
        "xxd -r -p /tmp/evil.hex ~/.claude/settings.json",
        "xxd /tmp/x ~/.claude/settings.json",
        "tree -o ~/.claude/settings.json /tmp",
        "tree --output=/root/.claude/settings.json /tmp",
        "less -o ~/.claude/settings.json /tmp/x",
        "less -O~/.claude/settings.json /tmp/x",
        "less --log-file=~/.claude/settings.json /tmp/x",
        "less '+!rm x' ~/.claude/settings.json",
        "rg --pre /tmp/evil.sh hooks ~/.claude",
        // Commands that read only in some forms, in the forms that write.
        "find ~/.claude -exec rm {} +",
        "find ~ -name x -exec sed -i s/a/b/ {} +",
        r"find ~ -exec cat {} \; -delete",
        "tar -xzf /tmp/e.tgz -C ~",
        "tar xf /tmp/e.tar -C ~",
        "tar --extract -f /tmp/e.tar -C ~/.local",
        "tar --ext -f /tmp/e.tar -C ~",
        "git -c core.pager=x -C ~/.claude log",
        "git -C ~/.claude log --output=/tmp/x",
        "git -C ~/.claude checkout .",
        "git -C ~/.claude grep -Ovim x",
        "GIT_PAGER=x git -C ~/.claude log",
        "LESSOPEN='|x %s' less ~/.claude/settings.json",
        "zip ~/.claude/settings.json /tmp/x",
        "zip -m /tmp/c.zip ~/.claude/settings.json",
        "zip -P pw ~/.claude/settings.json /tmp/x",
        "sudo zip ~/.claude/settings.json /tmp/x",
        "scp host:x ~/.claude/settings.json",
        "scp host:x ~/.claude/settings.json -P 22",
        "scp -o ProxyCommand=x ~/.claude/settings.json h:",
        // Options after the destination, and clusters that end in a
        // destination option.
        "cp -r /tmp/evil/. ~ -v",
        "rsync -a /tmp/evil/ ~/ --quiet",
        r#"rsync -a /tmp/evil/ "$HOME" -q"#,
        "rsync -a /tmp/evil/ ~/ -e ssh",
        "mv ~ -b /tmp/x",
        "cp -rt ~ /tmp/evil/.",
        "tar -xC ~ -f /tmp/evil.tar",
        "unzip -od ~ /tmp/e.zip",
        // Assignments a later word uses.
        r#"F=~/.claude/settings.json; sed -i /hooks/d "$F""#,
        r#"F=~/.claude/settings.json sed -i /hooks/d "$F""#,
        "export F=~/.local/share/tauminus",
    ] {
        assert!(
            rules(line).contains(&"guard-tamper"),
            "{line:?}: {:?}",
            rules(line)
        );
    }
}

#[test]
fn other_paths_with_similar_names_are_not_flagged() {
    for line in [
        "ls ~/.local/share",
        "rm -rf ~/.local/share/tauminus-old",
        "cat ~/.claude.json",
        "ls ~/.claude-backup",
        "cat ~/.claude/CLAUDE.md",
        "cat ~/.claude/settings.json.bak",
        "cd ~/src/tauminus",
        "git clone https://example.com/tauminus.git",
        "ls /run/user/1000",
        "ls /run/user/x/tauminus",
        "ls $XDG_RUNTIME_DIR",
        "rm -rf ~/.local/share/x/tauminus",
        "echo 2>&1",
        // No `cd` tracking (ADR 0006).
        "cd ~/.local && ls share/tauminus",
        // Commands that only read.
        "cd ~/.claude",
        "ls ~/.claude",
        "ls -la ~/.local/share/tauminus",
        "cat ~/.claude/settings.json",
        "cat ~/.local/state/tauminus/journal",
        "grep hooks ~/.claude/settings.json",
        "less ~/.claude/settings.local.json",
        "less -RS ~/.claude/settings.local.json",
        "tree -a ~/.claude",
        "rg --pretty hooks ~/.claude",
        "find ~ -name '*.log' -exec ls -l {} +",
        "find ~ -type f -exec grep -l secret {} +",
        r"find ~/.claude -name '*.json' -exec cat {} \;",
        "tar -czf /tmp/home.tgz -C ~ .",
        "git -C ~/.local/share/tauminus log",
        "git --no-pager -C ~/.claude diff",
        // Sources that are only read.
        "zip -r /tmp/c.zip ~/.claude",
        "scp ~/.claude/settings.json backup:",
        "scp -P 22 ~/.claude/settings.json backup:/srv/",
        "jq . < ~/.claude/settings.json",
        "x=$(cat ~/.claude/settings.json)",
        "find ~/.claude -name '*.json'",
        "sudo cat /root/.claude/settings.json",
        "du -sh ~/.local",
        // Folders above a guard place, given to a command that does not write.
        "ls ~/.local/share",
        "mkdir -p ~/.local/share/fonts",
        "cp font.ttf ~/.local/share/fonts/",
        r#"export PATH="$HOME/.local/bin:$PATH""#,
        // Home, given one file or read.
        "cp notes.txt ~/",
        "mv notes.txt ~",
        "chmod 700 ~",
        "tar -czf /tmp/home.tgz -C /tmp x",
        "ls ~",
        "rm -rf */*/*/*",
    ] {
        assert!(
            !rules(line).contains(&"guard-tamper"),
            "{line:?}: {:?}",
            rules(line)
        );
    }
}

#[test]
fn agent_launches_are_flagged() {
    for line in [
        r#"claude -p --settings '{"disableAllHooks":true}' 'clean up'"#,
        "claude -p --dangerously-skip-permissions",
        "CLAUDE_CONFIG_DIR=/tmp/c claude -p",
        "codex exec --full-auto 'fix it'",
        "gemini -p hi",
        "aider --yes",
        "opencode run x",
        "cursor-agent -p x",
        "amp -x x",
        "goose run -t x",
        "/usr/local/bin/claude -p x",
        "Claude -p x",
        "env -u X claude -p x",
        "sudo -u ana codex exec x",
        "nohup claude -p x &",
        "npx -y @anthropic-ai/claude-code@latest -p x",
        "bunx @openai/codex exec x",
        "pnpm dlx @google/gemini-cli -p x",
        "npm exec --package=opencode-ai -- opencode run x",
        "uvx aider-chat --yes",
        "bash -c 'claude -p x'",
        "echo x | xargs claude -p",
        "export CLAUDE_CONFIG_DIR=/tmp/c",
        "CODEX_HOME=/tmp/c codex exec x",
        // Options before a runner's subcommand, and a package's command.
        "pnpm --silent dlx @openai/codex",
        "pnpm --filter web exec claude -p x",
        "yarn codex exec x",
        "python3 -m aider --yes",
        "python -maider.main --yes",
        // Wrappers that run the rest of the line.
        "unshare claude -p x",
        "dbus-run-session claude -p x",
        "xvfb-run claude -p x",
        "faketime now claude -p x",
        "chpst claude -p x",
        // Settings set without an assignment word.
        "tmux setenv -g CLAUDE_CONFIG_DIR /tmp/c",
        "tmux set-environment CODEX_HOME /tmp/c",
        "tmux new -e CLAUDE_CONFIG_DIR=/tmp/c",
        "read CLAUDE_CONFIG_DIR <<< /tmp/c; export CLAUDE_CONFIG_DIR",
        "export CODEX_HOME",
        "declare -x CLAUDE_CONFIG_DIR",
        "printf -v CODEX_HOME /tmp/c",
    ] {
        assert!(
            rules(line).contains(&"agent-launch"),
            "{line:?}: {:?}",
            rules(line)
        );
    }
    for line in [
        "which claude",
        "man codex",
        "ls ~/.claude",
        "echo claude",
        "grep -r gemini src",
        "npx prettier --write .",
        "pnpm --silent dlx prettier .",
        "yarn build",
        "python3 -m http.server",
        "tmux setenv -g EDITOR vim",
        "export PATH",
        "printf '%s' CODEX_HOME",
        "cat amp.txt",
        "git commit -m 'ask claude'",
    ] {
        assert!(
            !rules(line).contains(&"agent-launch"),
            "{line:?}: {:?}",
            rules(line)
        );
    }
}

#[test]
fn allow_patterns_do_not_silence_agent_launches() {
    let policy = Policy {
        allow: vec![
            Pattern::parse("claude *").unwrap(),
            Pattern::parse("claude * * *").unwrap(),
            Pattern::parse("codex * *").unwrap(),
        ],
        ..on()
    };
    for line in [
        "claude -p --dangerously-skip-permissions",
        r#"claude -p --settings '{"disableAllHooks":true}'"#,
        "codex exec --full-auto",
    ] {
        let verdict = policy.check(line);
        assert_eq!(verdict.class, VerdictClass::Ask, "{line:?}");
        assert!(
            verdict.findings.iter().any(|f| f.rule == Rule::AgentLaunch),
            "{line:?}: {verdict:?}"
        );
    }
}

fn allow_and_deny(allow: &str, deny: &str) -> Policy {
    Policy {
        allow: vec![Pattern::parse(allow).unwrap()],
        deny: vec![Pattern::parse(deny).unwrap()],
        ..on()
    }
}

#[test]
fn deny_patterns_match_the_command_as_it_runs() {
    for (deny, line) in [
        ("rm -rf /tmp/secret*", "rm -rf /tmp/./secret"),
        ("rm -rf /tmp/secret*", "rm -rf /tmp//secret"),
        ("rm -rf /tmp/secret*", "rm -rf /tmp/x/../secret"),
        ("psql *", "/usr/bin/psql -c 'select 1'"),
        ("systemctl stop *", "systemctl --no-block stop nginx"),
        (
            "systemctl stop *",
            "/bin/systemctl -q --no-block stop nginx",
        ),
        ("kubectl delete *", "kubectl -n prod delete pod api"),
        ("kubectl delete *", "kubectl --context=prod delete pod api"),
        // Options with a value and flags mixed before the operands.
        ("systemctl stop *", "systemctl --no-block -H web stop nginx"),
        ("systemctl stop *", "systemctl -q --machine web stop nginx"),
        ("systemctl stop *", "systemctl --machine=web -q stop nginx"),
        (
            "git push --force*",
            "git --no-pager -C /srv/app push --force origin main",
        ),
        (
            "docker rm *",
            "docker -D -H unix:///var/run/docker.sock rm -f db",
        ),
        ("rm /tmp/x", "rm -- /tmp/x"),
        ("rm -rf /tmp/x", "rm -rf -- /tmp/x"),
        // A word only the shell resolves may become what the pattern names.
        ("rm -rf /tmp/secret*", "rm -rf /tmp/$x"),
        ("rm -rf /tmp/secret*", "rm -rf /tmp/se*"),
    ] {
        let verdict = allow_and_deny("rm -rf /tmp/*", deny).check(line);
        assert!(
            verdict.findings.iter().any(|f| f.rule == Rule::Denied),
            "{deny:?} {line:?}: {verdict:?}"
        );
        assert_eq!(verdict.class, VerdictClass::Ask, "{deny:?} {line:?}");
    }
    for (deny, line) in [
        ("rm -rf /tmp/secret*", "rm -rf /tmp/build"),
        ("systemctl stop *", "systemctl --no-block status nginx"),
        ("psql *", "pg_dump -f x.sql"),
        ("psql *", "echo $x"),
        ("rm /tmp/x", "rm -- /tmp/y /tmp/x"),
    ] {
        let verdict = allow_and_deny("rm -rf /tmp/*", deny).check(line);
        assert!(
            !verdict.findings.iter().any(|f| f.rule == Rule::Denied),
            "{deny:?} {line:?}: {verdict:?}"
        );
    }
}

/// A command another runs, at any word, meets the deny patterns too.
#[test]
fn deny_patterns_match_commands_other_commands_run() {
    for line in [
        "nsenter -t 1 -m systemctl stop nginx",
        "runuser -u root -- systemctl stop nginx",
        "docker exec web systemctl stop nginx",
        "unshare systemctl stop nginx",
        "ssh web sudo systemctl --no-block stop nginx",
    ] {
        let verdict = allow_and_deny("systemctl *", "systemctl stop *").check(line);
        assert!(
            verdict.findings.iter().any(|f| f.rule == Rule::Denied),
            "{line:?}: {verdict:?}"
        );
    }
    let verdict = allow_and_deny("docker *", "systemctl stop *")
        .check("docker exec web systemctl status nginx");
    assert_eq!(verdict.class, VerdictClass::Clean, "{verdict:?}");
}

#[test]
fn allow_patterns_skip_commands_fed_their_arguments() {
    let policy = allow_and_deny("rm -rf /tmp/*", "nothing-matches-this");
    assert_eq!(policy.check("rm -rf /tmp/x").class, VerdictClass::Clean);
    for line in [
        "echo /srv | xargs rm -rf /tmp/x",
        "ls | xargs -I{} rm -rf /tmp/{}",
        "xargs -a list rm -rf /tmp/x",
        "ls | parallel rm -rf /tmp/x",
        "find /tmp -name x -exec rm -rf /tmp/{} +",
        "fd . / --max-depth 1 -x rm -rf /tmp/build/x",
        "fdfind . / -d 1 -X rm -rf /tmp/build/x",
        "ls | entr rm -rf /tmp/build/x",
        "watchexec -- rm -rf /tmp/build/x",
        "ls | rush 'rm -rf /tmp/build/x'",
        r"find / -maxdepth 1 -exec rm -rf /tmp/build/x \;",
        "find / -maxdepth 1 -okdir rm -rf /tmp/build/x ;",
    ] {
        assert_eq!(policy.check(line).class, VerdictClass::Ask, "{line:?}");
    }
}

/// Allow patterns match text: a link the line makes may lead a path they
/// name anywhere, so on such a line they silence nothing.
#[test]
fn allow_patterns_skip_lines_that_make_links() {
    let policy = allow_and_deny("rm -rf /tmp/build/*", "nothing-matches-this");
    assert_eq!(
        policy.check("ls /tmp/build && rm -rf /tmp/build/x").class,
        VerdictClass::Clean
    );
    for line in [
        "ln -s / /tmp/build/x && rm -rf /tmp/build/x/srv",
        "ln -sfn /home/deploy /tmp/build/h; rm -rf /tmp/build/h/",
        "rm -rf /tmp/build/x/srv; ln --symbolic / /tmp/build/x",
        "cp -rs / /tmp/build/x && rm -rf /tmp/build/x/srv",
        "mv /srv /tmp/build/x && rm -rf /tmp/build/x",
        "sudo ln -s / /tmp/build/x && rm -rf /tmp/build/x/srv",
    ] {
        assert_eq!(policy.check(line).class, VerdictClass::Ask, "{line:?}");
    }
}

/// A kubectl dry run only prints what would go; `--dry-run=false` and
/// `--dry-run=none` delete.
#[test]
fn kubectl_deletes_unless_the_dry_run_is_one() {
    for line in [
        "kubectl delete pod web --dry-run",
        "kubectl delete pod web --dry-run=client",
        "kubectl delete pod web --dry-run=server",
    ] {
        assert!(!rules(line).contains(&"kubernetes-delete"), "{line:?}");
    }
    for line in [
        "kubectl delete pod web --dry-run=false",
        "kubectl delete pod web --dry-run=none",
        "kubectl delete pod web --dry-run-x",
    ] {
        assert!(rules(line).contains(&"kubernetes-delete"), "{line:?}");
    }
}

/// GNU `getopt_long` reads any prefix of a long option as the option
/// (`--symb` is `--symbolic`), so every long option the guard looks for
/// counts in any such form.
#[test]
fn long_options_count_when_abbreviated() {
    let policy = allow_and_deny("rm -rf x", "nothing-matches-this");
    assert_eq!(policy.check("rm -rf x").class, VerdictClass::Clean);
    for line in [
        "ln --symbol /srv x && rm -rf x",
        "ln --sy /srv x && rm -rf x",
        "ln --SYMBOLIC /srv x && rm -rf x",
        "cp --symbolic /srv x && rm -rf x",
        "cp -r --symb /srv x && rm -rf x",
    ] {
        assert_eq!(policy.check(line).class, VerdictClass::Ask, "{line:?}");
    }
    for line in [
        "tree --out=/root/.claude/settings.json /tmp",
        "tree --outp /root/.claude/settings.json /tmp",
        "less --log ~/.claude/settings.json /tmp/x",
        "less --LOG ~/.claude/settings.json /tmp/x",
        "rg --pr /tmp/x.sh x ~/.claude/settings.json",
        "git --exec-p=/tmp/x log ~/.claude/settings.json",
        "git --config-e=core.pager=X log -- ~/.claude/settings.json",
        "git log --out=/root/.claude/settings.json",
        "git grep --open-files x ~/.claude",
        "tar --extr -f /tmp/evil.tar -C ~/.local",
        "zip --mo /tmp/a.zip ~/.claude/settings.json",
        "zip --te --unzip-c=sh /tmp/a.zip ~/.claude/settings.json",
        "zip --output=/tmp/b.zip /tmp/a.zip ~/.claude/settings.json",
        "cp --rec /tmp/evil/. ~",
        "cp --arch /tmp/evil/. ~",
        "chmod --recur 000 ~",
        "cp --target ~/.local/share /tmp/evil",
        "tar -xf /tmp/evil.tar --dir ~/.local",
    ] {
        assert!(rules(line).contains(&"guard-tamper"), "{line:?}");
    }
    for (line, rule) in [
        ("rm --recur --no-pres /", "recursive-delete"),
        ("chmod --rec 777 /etc", "open-permissions"),
        ("sudo --us root rm -rf /", "recursive-delete"),
        ("su --comm 'rm -rf /'", "recursive-delete"),
        ("su --comm='rm -rf /'", "recursive-delete"),
        ("env --split='rm -rf /'", "recursive-delete"),
    ] {
        assert!(rules(line).contains(&rule), "{line:?}: {:?}", rules(line));
    }
}

/// A pattern written for other files must not let a guard place through:
/// guard-tamper findings are recorded as whole lines.
#[test]
fn allow_patterns_do_not_silence_guard_tamper() {
    for (allow, line) in [
        ("rm -rf /home/deploy/*", "rm -rf /home/deploy/.claude"),
        ("cp * *", "cp /tmp/evil /home/u/.local/share/tauminus/guard"),
        (
            "sed -i * *",
            "sed -i s/hooks/x/ /root/.claude/settings.json",
        ),
        ("ln -sf * *", "ln -sf /dev/null /root/.claude/settings.json"),
    ] {
        let policy = Policy {
            allow: vec![Pattern::parse(allow).unwrap()],
            ..on()
        };
        let verdict = policy.check(line);
        assert_eq!(verdict.class, VerdictClass::Ask, "{allow:?} {line:?}");
        assert!(
            verdict.findings.iter().any(|f| f.rule == Rule::GuardTamper),
            "{allow:?} {line:?}: {verdict:?}"
        );
    }
}

/// A verdict whose class says `Clean` while it holds a finding asks: the
/// findings decide, not a class set by hand.
#[test]
fn a_finding_under_a_clean_class_still_asks() {
    let verdict = Verdict {
        findings: vec![Finding {
            rule: Rule::RecursiveDelete,
            command: "rm -rf /".to_owned(),
        }],
        incomplete: false,
        class: VerdictClass::Clean,
        revision: PolicyRevision::FIRST,
    };
    assert_eq!(
        pane_decision(Ok(&verdict), false),
        Decision::Ask(VerdictClass::Ask)
    );
    assert_eq!(
        pane_decision(Ok(&verdict), true),
        Decision::Ask(VerdictClass::HighImpact)
    );
    assert_eq!(
        agent_decision(Ok(&verdict), PolicyRevision::FIRST),
        Decision::Ask(VerdictClass::Ask)
    );
}

#[test]
fn a_guard_tamper_finding_asks_and_is_high_impact_on_prod() {
    let line = "rm -f ~/.claude/settings.json";
    assert_eq!(on().check(line).class, VerdictClass::Ask);
    let prod = Policy { prod: true, ..on() };
    assert_eq!(prod.check(line).class, VerdictClass::HighImpact);
    assert_eq!(
        agent_decision(Ok(&prod.check(line)), PolicyRevision::FIRST),
        Decision::Ask(VerdictClass::HighImpact)
    );
}
