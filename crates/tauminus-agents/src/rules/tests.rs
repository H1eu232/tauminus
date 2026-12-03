// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt::Write as _;

use tauminus_domain::HostId;

use super::*;
use crate::screen::Screen;
use tauminus_domain::TerminalSize;

const HEAD: &str = "format = 1\nagent = \"demo\"\nversion = 1\n";

fn rule(name: &str, pattern: &str, priority: u8, activity: &str) -> String {
    format!(
        "\n[[rule]]\nname = \"{name}\"\nregion = \"rows\"\npattern = '{pattern}'\npriority = {priority}\nactivity = \"{activity}\"\n"
    )
}

fn set(rules: &[String]) -> RuleSet {
    RuleSet::parse(&(HEAD.to_owned() + &rules.concat())).unwrap()
}

fn refused(src: &str) -> RuleSetError {
    RuleSet::parse(src).unwrap_err()
}

fn tail_of(text: &str) -> Tail {
    let mut screen = Screen::new(TerminalSize::new(80, 30).unwrap());
    screen.feed(text.replace('\n', "\r\n").as_bytes());
    let mut tail = Tail::default();
    screen.tail(MAX_ROWS, &mut tail);
    tail
}

fn verdict(set: &RuleSet, title: &str, rows: &str) -> Option<(String, ScreenReport)> {
    match set.evaluate(title, &tail_of(rows)) {
        Verdict::NoMatch => None,
        Verdict::Matched(rule) => Some((rule.name().to_owned(), rule.report())),
        Verdict::Ambiguous => Some(("ambiguous".to_owned(), ScreenReport::Idle)),
    }
}

#[test]
fn the_built_in_sets_parse() {
    for src in BUILT_IN {
        let set = RuleSet::parse(src).unwrap();
        assert!(!set.rules().is_empty(), "{}", set.agent());
    }
    let book = RuleBook::built_in();
    assert!(book.rules_for(&HostRef::Local, "claude-code").is_some());
    assert!(book.rules_for(&HostRef::Local, "codex").is_some());
    assert!(book.rules_for(&HostRef::Local, "aider").is_none());
}

#[test]
fn only_the_codex_status_prefix_reads_action_required_in_the_title() {
    let set = RuleSet::parse(BUILT_IN[1]).unwrap();
    assert_eq!(set.agent(), "codex");
    let needs_input = Some((
        "action-required-title".to_owned(),
        ScreenReport::NeedsInput(None),
    ));
    // As the permission replay sets it.
    for title in [
        "[ ! ] Action Required | Run touch probe.txt | work-codex",
        "[ . ] Action Required | Run touch probe.txt | work-codex",
    ] {
        assert_eq!(verdict(&set, title, ""), needs_input, "{title}");
    }
    // A task summary that holds the words, idle and working.
    for title in [
        "Fix the Action Required banner | work-codex",
        "Action Required banner | work-codex",
        "[ ! ] Action Required banner | work-codex",
    ] {
        assert_eq!(verdict(&set, title, ""), None, "{title}");
    }
    let working = verdict(&set, "⠇ Fix the Action Required banner | work-codex", "");
    assert_eq!(working.unwrap().1, ScreenReport::Working);
}

#[test]
fn a_screen_that_matches_no_rule_yields_no_match() {
    let set = set(&[rule("busy", "esc to interrupt", 20, "working")]);
    assert_eq!(verdict(&set, "", "$ ls\nfile"), None);
    assert_eq!(verdict(&set, "", ""), None);
}

#[test]
fn an_empty_rule_set_matches_nothing() {
    let set = set(&[]);
    assert!(set.rules().is_empty());
    assert_eq!(verdict(&set, "anything", "esc to interrupt"), None);
}

#[test]
fn the_highest_priority_match_wins() {
    let set = set(&[
        rule("idle", "for shortcuts", 10, "idle"),
        rule("busy", "esc to interrupt", 20, "working"),
    ]);
    assert_eq!(
        verdict(&set, "", "? for shortcuts\nesc to interrupt"),
        Some(("busy".into(), ScreenReport::Working))
    );
    assert_eq!(
        verdict(&set, "", "? for shortcuts"),
        Some(("idle".into(), ScreenReport::Idle))
    );
}

#[test]
fn a_tie_between_different_activities_is_ambiguous() {
    let set = set(&[
        rule("ask", "Do you want", 30, "needs-input"),
        rule("busy", "esc to interrupt", 30, "working"),
    ]);
    assert!(matches!(
        set.evaluate("", &tail_of("Do you want to go?\nesc to interrupt")),
        Verdict::Ambiguous
    ));
    // Each alone is clear.
    assert_eq!(
        verdict(&set, "", "Do you want to go?"),
        Some(("ask".into(), ScreenReport::NeedsInput(None)))
    );
}

#[test]
fn an_ambiguous_prompt_screen_never_yields_needs_input() {
    // Two prompt rules of different kinds at one priority.
    let mut kinds = rule("allow", "Allow", 30, "needs-input");
    kinds.push_str("kind = \"permission\"\n");
    let mut question = rule("question", "\\?$", 30, "needs-input");
    question.push_str("kind = \"question\"\n");
    let set = set(&[kinds, question, rule("idle", "^>", 10, "idle")]);
    assert!(matches!(
        set.evaluate("", &tail_of("Allow this?\n> ")),
        Verdict::Ambiguous
    ));
    // The lower Idle rule does not answer for an ambiguous screen either:
    // the verdict is Ambiguous above, never Idle or Needs input.
    assert_eq!(
        verdict(&set, "", "Allow it\n> "),
        Some((
            "allow".into(),
            ScreenReport::NeedsInput(Some(InputKind::Permission))
        ))
    );
    assert_eq!(
        verdict(&set, "", ">"),
        Some(("idle".into(), ScreenReport::Idle))
    );
}

#[test]
fn a_tie_between_equal_reports_takes_the_first_rule_in_file_order() {
    let set = set(&[
        rule("first", "esc", 20, "working"),
        rule("second", "interrupt", 20, "working"),
    ]);
    assert_eq!(
        verdict(&set, "", "esc to interrupt"),
        Some(("first".into(), ScreenReport::Working))
    );
}

#[test]
fn a_lower_priority_rule_cannot_make_a_screen_ambiguous() {
    let set = set(&[
        rule("idle", "for shortcuts", 10, "idle"),
        rule("busy", "esc to interrupt", 20, "working"),
        rule("other-idle", "esc", 10, "idle"),
    ]);
    assert_eq!(
        verdict(&set, "", "? for shortcuts\nesc to interrupt"),
        Some(("busy".into(), ScreenReport::Working))
    );
}

#[test]
fn unless_stops_a_rule() {
    let mut idle = rule("idle", "for shortcuts", 10, "idle");
    idle.push_str("unless = ['esc to interrupt', 'Working']\n");
    let set = set(&[idle]);
    assert_eq!(verdict(&set, "", "? for shortcuts\nesc to interrupt"), None);
    assert_eq!(verdict(&set, "", "Working\n? for shortcuts"), None);
    assert!(verdict(&set, "", "? for shortcuts").is_some());
}

#[test]
fn a_rule_reads_only_its_rows_and_the_title_rule_only_the_title() {
    let src = format!(
        "{HEAD}\n[[rule]]\nname = \"footer\"\nregion = \"rows\"\nrows = 2\npattern = 'busy'\npriority = 1\nactivity = \"working\"\n\n[[rule]]\nname = \"title\"\nregion = \"title\"\npattern = '^⠋'\npriority = 1\nactivity = \"working\"\n"
    );
    let set = RuleSet::parse(&src).unwrap();
    assert_eq!(verdict(&set, "", "busy\na\nb"), None);
    assert!(verdict(&set, "", "a\nbusy\nb").is_some());
    // Blank rows do not count: the last two rows with text are read.
    assert!(verdict(&set, "", "a\nbusy\n\n\nb\n\n").is_some());
    assert_eq!(verdict(&set, "⠋ work", "").unwrap().0, "title");
    assert_eq!(verdict(&set, "", "⠋ work"), None);
}

#[test]
fn patterns_are_multi_line() {
    let set = set(&[rule("row", "^> $", 1, "idle")]);
    // The row "> " is cut to ">" on the grid, so match the cut form.
    let set2 = self::set(&[rule("row", "^>$", 1, "idle")]);
    assert!(verdict(&set2, "", "a\n>\nb").is_some());
    assert_eq!(verdict(&set, "", "a\n>\nb"), None);
}

#[test]
fn rows_older_than_the_last_24_are_never_read() {
    let set = set(&[rule("old", "old", 1, "idle")]);
    let mut text = String::from("old\n");
    for row in 0..24 {
        writeln!(text, "row {row}").unwrap();
    }
    assert_eq!(verdict(&set, "", &text), None);
}

// Refusals carry their line.

#[test]
fn an_invalid_pattern_is_refused_with_its_line() {
    let src = format!("{HEAD}{}", rule("bad", "(unclosed", 1, "idle"));
    let error = refused(&src);
    let line = src.lines().position(|l| l.contains("(unclosed")).unwrap() + 1;
    assert_eq!(error.line, line);
    assert!(matches!(error.problem, Problem::Pattern(_)), "{error}");
    assert!(
        error
            .to_string()
            .starts_with(&format!("line {line}: invalid pattern"))
    );
}

#[test]
fn an_invalid_unless_pattern_is_refused_with_its_line() {
    let mut src = format!("{HEAD}{}", rule("bad", "ok", 1, "idle"));
    src.push_str("unless = [\n  'fine',\n  '[z-a]',\n]\n");
    let error = refused(&src);
    assert_eq!(error.line, src.lines().count() - 1);
    assert!(matches!(error.problem, Problem::Pattern(_)));
}

#[test]
fn a_pattern_over_the_regex_size_limit_is_refused() {
    // 252 bytes that compile to far more than the limit.
    let pattern = "\\w{1000}".repeat(31);
    assert!(pattern.len() <= MAX_PATTERN);
    let src = format!("{HEAD}{}", rule("huge", &pattern, 1, "idle"));
    let error = refused(&src);
    assert_eq!(error.line, 8);
    let Problem::Pattern(message) = &error.problem else {
        panic!("{error}");
    };
    assert!(message.contains("size limit"), "{message}");
}

#[test]
fn patterns_past_the_set_budget_are_refused_at_the_one_that_crosses_it() {
    // Each compiles under the per-pattern limit; together they pass the
    // set's budget well before the 64th rule.
    let size_of = |pattern: &str| {
        RuleSet::parse(&format!("{HEAD}{}", rule("r0", pattern, 1, "idle")))
            .map(|set| set.rules()[0].pattern.memory_usage())
    };
    let (pattern, one) = (1..=64)
        .map(|n| format!("\\w{{{n}}}"))
        .map(|pattern| (size_of(&pattern).unwrap(), pattern))
        .find(|(one, _)| one * MAX_RULES > SET_SIZE)
        .map(|(one, pattern)| (pattern, one))
        .unwrap();
    assert!(one < REGEX_SIZE, "{one}");
    let mut src = HEAD.to_owned();
    for n in 0..MAX_RULES {
        src.push_str(&rule(&format!("r{n}"), &pattern, 1, "idle"));
    }
    let error = refused(&src);
    assert_eq!(error.problem, Problem::SetTooBig);
    let crossing = SET_SIZE / one;
    let line = src
        .lines()
        .enumerate()
        .filter(|(_, l)| l.starts_with("pattern"))
        .nth(crossing)
        .unwrap()
        .0
        + 1;
    assert_eq!(error.line, line);
}

#[test]
fn the_built_in_sets_hold_under_a_tenth_of_the_budget() {
    for src in BUILT_IN {
        let set = RuleSet::parse(src).unwrap();
        let held: usize = set
            .rules()
            .iter()
            .flat_map(|rule| std::iter::once(&rule.pattern).chain(&rule.unless))
            .map(Regex::memory_usage)
            .sum();
        assert!(held < SET_SIZE / 10, "{}: {held}", set.agent());
    }
}

#[test]
fn a_version_past_the_bound_is_refused_with_its_line() {
    let at_bound = HEAD.replace("version = 1", &format!("version = {MAX_VERSION}"));
    assert!(RuleSet::parse(&at_bound).is_ok());
    let error = refused(&HEAD.replace("version = 1", "version = 4294967295"));
    assert_eq!(
        error,
        RuleSetError {
            line: 3,
            problem: Problem::Version(u32::MAX)
        }
    );
}

#[test]
fn a_pattern_nested_too_deep_is_refused() {
    let pattern = format!("{}a{}", "(".repeat(40), ")".repeat(40));
    let error = refused(&format!("{HEAD}{}", rule("deep", &pattern, 1, "idle")));
    assert!(matches!(error.problem, Problem::Pattern(_)), "{error}");
}

#[test]
fn a_long_or_empty_pattern_is_refused() {
    let long = "a".repeat(MAX_PATTERN + 1);
    let error = refused(&format!("{HEAD}{}", rule("long", &long, 1, "idle")));
    assert_eq!(error.problem, Problem::PatternTooLong(MAX_PATTERN + 1));
    assert_eq!(error.line, 8);
    let exact = "a".repeat(MAX_PATTERN);
    assert!(RuleSet::parse(&format!("{HEAD}{}", rule("exact", &exact, 1, "idle"))).is_ok());
    let error = refused(&format!("{HEAD}{}", rule("empty", "", 1, "idle")));
    assert_eq!(error.problem, Problem::EmptyPattern);
}

#[test]
fn more_than_64_rules_are_refused_at_the_65th() {
    let rules: Vec<String> = (0..=MAX_RULES)
        .map(|n| rule(&format!("r{n}"), "x", 1, "idle"))
        .collect();
    let src = HEAD.to_owned() + &rules.concat();
    let error = refused(&src);
    assert_eq!(error.problem, Problem::TooManyRules);
    let line = src.lines().position(|l| l == "name = \"r64\"").unwrap();
    // The span of the 65th table starts at its header, one line up.
    assert_eq!(error.line, line);
    assert!(RuleSet::parse(&(HEAD.to_owned() + &rules[..MAX_RULES].concat())).is_ok());
}

#[test]
fn more_than_four_unless_patterns_are_refused() {
    let mut src = format!("{HEAD}{}", rule("r", "x", 1, "idle"));
    src.push_str("unless = ['a', 'b', 'c', 'd', 'e']\n");
    assert_eq!(refused(&src).problem, Problem::TooManyUnless);
}

#[test]
fn a_duplicate_rule_name_is_refused_on_the_second() {
    let src = format!(
        "{HEAD}{}{}",
        rule("same", "a", 1, "idle"),
        rule("same", "b", 1, "idle")
    );
    let error = refused(&src);
    assert_eq!(error.problem, Problem::Duplicate("same".into()));
    assert_eq!(error.line, 13);
}

#[test]
fn bad_fields_are_refused_with_their_line() {
    let cases: [(&str, &str, Problem); 6] = [
        (
            "activity = \"idle\"",
            "activity = \"done\"",
            Problem::Activity("done".into()),
        ),
        (
            "region = \"rows\"",
            "region = \"middle\"",
            Problem::Region("middle".into()),
        ),
        (
            "region = \"rows\"",
            "region = \"rows\"\nrows = 25",
            Problem::Rows(25),
        ),
        (
            "region = \"rows\"",
            "region = \"rows\"\nrows = 0",
            Problem::Rows(0),
        ),
        (
            "region = \"rows\"",
            "region = \"title\"\nrows = 3",
            Problem::RowsOutsideRows,
        ),
        (
            "activity = \"idle\"",
            "activity = \"idle\"\nkind = \"question\"",
            Problem::KindOutsideNeedsInput,
        ),
    ];
    for (from, to, problem) in cases {
        let src = format!("{HEAD}{}", rule("r", "x", 1, "idle")).replace(from, to);
        let error = refused(&src);
        assert_eq!(error.problem, problem, "{src}");
        let changed = to.lines().last().unwrap();
        let line = src.lines().position(|l| l == changed).unwrap() + 1;
        assert_eq!(error.line, line, "{src}");
    }
    let src = format!(
        "{HEAD}{}kind = \"maybe\"\n",
        rule("r", "x", 1, "needs-input")
    );
    assert_eq!(refused(&src).problem, Problem::Kind("maybe".into()));
    assert_eq!(refused(&src).line, 11);
}

#[test]
fn unknown_fields_and_bad_toml_are_refused_with_their_line() {
    let src = format!("{HEAD}{}colour = \"red\"\n", rule("r", "x", 1, "idle"));
    let error = refused(&src);
    assert_eq!(error.line, 11);
    assert!(matches!(error.problem, Problem::Syntax(_)));
    let error = refused("format = 1\nagent = \"demo\"\nversion = \n");
    assert_eq!(error.line, 3);
    // A rule may not name a result.
    let error = refused(&format!("{HEAD}{}", rule("r", "x", 1, "completed")));
    assert_eq!(error.problem, Problem::Activity("completed".into()));
}

#[test]
fn a_bad_format_or_agent_name_is_refused() {
    let error = refused("format = 2\nagent = \"demo\"\nversion = 1\n");
    assert_eq!((error.line, error.problem), (1, Problem::Format(2)));
    let error = refused("format = 1\nagent = \"Bad Name\"\nversion = 1\n");
    assert_eq!((error.line, error.problem), (2, Problem::AgentName));
    let error = refused(&format!("{HEAD}{}", rule("Bad", "x", 1, "idle")));
    assert_eq!(error.problem, Problem::RuleName);
}

// The book.

fn host(id: &str) -> HostRef {
    HostRef::Saved(HostId::parse(id).unwrap())
}

fn agent_set(agent: &str, version: u32, pattern: &str) -> String {
    format!(
        "format = 1\nagent = \"{agent}\"\nversion = {version}\n{}",
        rule("only", pattern, 1, "working")
    )
}

#[test]
fn a_host_override_replaces_only_the_named_agents_rules() {
    let mut book = RuleBook::built_in();
    let base_claude = book.rules_for(&host("a"), "claude-code").unwrap().0;
    let base_codex = book.rules_for(&host("a"), "codex").unwrap().0;
    let change = book
        .set_override(
            host("a"),
            "claude-code",
            &agent_set("claude-code", 1, "mine"),
        )
        .unwrap();
    assert_eq!(change, Change::Added);
    let (on_a, overridden) = book.rules_for(&host("a"), "claude-code").unwrap();
    assert!(overridden);
    assert_eq!(on_a.rules()[0].name(), "only");
    // The other agent on the same host, and the same agent elsewhere, keep
    // the base set.
    let (codex, overridden) = book.rules_for(&host("a"), "codex").unwrap();
    assert!(!overridden && Arc::ptr_eq(&codex, &base_codex));
    let (elsewhere, overridden) = book.rules_for(&host("b"), "claude-code").unwrap();
    assert!(!overridden && Arc::ptr_eq(&elsewhere, &base_claude));
    let (local, _) = book.rules_for(&HostRef::Local, "claude-code").unwrap();
    assert!(Arc::ptr_eq(&local, &base_claude));
    // Replacing and clearing.
    let change = book
        .set_override(
            host("a"),
            "claude-code",
            &agent_set("claude-code", 1, "again"),
        )
        .unwrap();
    assert_eq!(change, Change::Replaced);
    assert!(book.clear_override(&host("a"), "claude-code"));
    assert!(!book.clear_override(&host("a"), "claude-code"));
    let (back, overridden) = book.rules_for(&host("a"), "claude-code").unwrap();
    assert!(!overridden && Arc::ptr_eq(&back, &base_claude));
}

#[test]
fn an_override_may_add_rules_for_an_agent_with_no_base_set() {
    let mut book = RuleBook::built_in();
    assert!(book.rules_for(&host("a"), "aider").is_none());
    book.set_override(host("a"), "aider", &agent_set("aider", 1, "x"))
        .unwrap();
    assert!(book.rules_for(&host("a"), "aider").unwrap().1);
    assert!(book.rules_for(&host("b"), "aider").is_none());
}

#[test]
fn an_override_for_another_agent_than_its_file_names_is_refused() {
    let mut book = RuleBook::built_in();
    let error = book
        .set_override(host("a"), "codex", &agent_set("claude-code", 1, "x"))
        .unwrap_err();
    assert_eq!(
        error,
        RuleBookError::WrongAgent {
            expected: "codex".into(),
            found: "claude-code".into()
        }
    );
    assert!(!book.rules_for(&host("a"), "codex").unwrap().1);
    assert!(!book.rules_for(&host("a"), "claude-code").unwrap().1);
}

#[test]
fn an_invalid_override_keeps_the_previous_one() {
    let mut book = RuleBook::built_in();
    book.set_override(host("a"), "codex", &agent_set("codex", 1, "first"))
        .unwrap();
    let error = book
        .set_override(host("a"), "codex", &agent_set("codex", 2, "(bad"))
        .unwrap_err();
    let RuleBookError::Invalid(error) = error else {
        panic!("{error}");
    };
    assert_eq!(error.line, 8);
    let (set, overridden) = book.rules_for(&host("a"), "codex").unwrap();
    assert!(overridden);
    assert_eq!(set.version(), 1);
}

#[test]
fn an_invalid_update_keeps_the_previous_set() {
    let mut book = RuleBook::built_in();
    let before = book.rules_for(&HostRef::Local, "codex").unwrap().0;
    let error = book.update(&agent_set("codex", 99, "[")).unwrap_err();
    let RuleBookError::Invalid(error) = error else {
        panic!("{error}");
    };
    assert_eq!(error.line, 8);
    assert!(Arc::ptr_eq(
        &book.rules_for(&HostRef::Local, "codex").unwrap().0,
        &before
    ));
}

#[test]
fn an_update_must_be_newer_than_the_active_set() {
    let mut book = RuleBook::built_in();
    let active = book
        .rules_for(&HostRef::Local, "codex")
        .unwrap()
        .0
        .version();
    for version in [active - 1, active] {
        let error = book.update(&agent_set("codex", version, "x")).unwrap_err();
        assert_eq!(
            error,
            RuleBookError::NotNewer {
                agent: "codex".into(),
                active,
                offered: version
            }
        );
    }
    let set = book.update(&agent_set("codex", active + 1, "x")).unwrap();
    assert_eq!(set.version(), active + 1);
    assert_eq!(
        book.rules_for(&HostRef::Local, "codex")
            .unwrap()
            .0
            .version(),
        active + 1
    );
    // An agent with no set takes any version.
    assert!(book.update(&agent_set("aider", 1, "x")).is_ok());
}

#[test]
fn an_update_with_no_rules_is_refused() {
    let mut book = RuleBook::built_in();
    let before = book.rules_for(&HostRef::Local, "codex").unwrap().0;
    let empty = "format = 1\nagent = \"codex\"\nversion = 99\n";
    assert_eq!(
        book.update(empty).unwrap_err(),
        RuleBookError::NoRules {
            agent: "codex".into(),
            version: 99
        }
    );
    assert!(Arc::ptr_eq(
        &book.rules_for(&HostRef::Local, "codex").unwrap().0,
        &before
    ));
    // A new agent cannot be added empty either.
    assert!(book.update(&empty.replace("codex", "aider")).is_err());
    assert!(book.rules_for(&HostRef::Local, "aider").is_none());
}

#[test]
fn an_empty_override_turns_one_agents_rules_off_on_one_host() {
    let mut book = RuleBook::built_in();
    let empty = "format = 1\nagent = \"codex\"\nversion = 1\n";
    book.set_override(host("a"), "codex", empty).unwrap();
    let (set, overridden) = book.rules_for(&host("a"), "codex").unwrap();
    assert!(overridden);
    assert!(set.rules().is_empty());
    assert!(
        !book
            .rules_for(&host("b"), "codex")
            .unwrap()
            .0
            .rules()
            .is_empty()
    );
}

#[test]
fn an_update_reaches_hosts_without_an_override_only() {
    let mut book = RuleBook::built_in();
    book.set_override(host("a"), "codex", &agent_set("codex", 1, "mine"))
        .unwrap();
    book.update(&agent_set("codex", 50, "new")).unwrap();
    assert_eq!(book.rules_for(&host("a"), "codex").unwrap().0.version(), 1);
    assert_eq!(book.rules_for(&host("b"), "codex").unwrap().0.version(), 50);
}
