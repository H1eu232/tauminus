// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The prod guard against a corpus of dangerous and ordinary command lines.
//! Every dangerous line must be flagged with its rule, and its verdict is
//! never Clean. Ordinary lines whose verdict is not Clean count as false
//! positives, and their rate must stay under the bound recorded in
//! docs/prod-guard.md.

#![expect(
    clippy::print_stdout,
    reason = "the test reports the false positive rate"
)]

use tauminus_domain::{Policy, PolicyRevision, VerdictClass};

/// False positives allowed on the safe corpus, in percent.
const MAX_FALSE_POSITIVE_PERCENT: usize = 3;

fn entries(text: &str) -> impl Iterator<Item = String> + '_ {
    text.lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.replace("<NL>", "\n"))
}

fn policy() -> Policy {
    Policy {
        active: true,
        allow: Vec::new(),
        deny: Vec::new(),
        prod: false,
        revision: PolicyRevision::FIRST,
    }
}

fn prod() -> Policy {
    Policy {
        prod: true,
        ..policy()
    }
}

/// The corpus as `docs/prod-guard.md` counts it. A line added to either
/// file raises its count here too.
const DANGEROUS_LINES: usize = 389;
const SAFE_LINES: usize = 215;

#[test]
fn every_dangerous_line_is_flagged_with_its_rule() {
    let corpus = include_str!("guard/dangerous.txt");
    let mut misses = Vec::new();
    let mut count = 0;
    for entry in entries(corpus) {
        count += 1;
        let (rule, line) = entry.split_once('\t').expect("rule<TAB>command");
        let verdict = policy().check(line);
        if !verdict.findings.iter().any(|f| f.rule.id() == rule) {
            let got: Vec<_> = verdict.findings.iter().map(|f| f.rule.id()).collect();
            misses.push(format!("{line:?}: want {rule}, got {got:?}"));
        }
        // Ask or Unread off production, HighImpact on it; never Clean.
        if !matches!(verdict.class, VerdictClass::Ask | VerdictClass::Unread) {
            misses.push(format!("{line:?}: class {:?}", verdict.class));
        }
        let on_prod = prod().check(line).class;
        if on_prod != VerdictClass::HighImpact {
            misses.push(format!("{line:?}: class on prod {on_prod:?}"));
        }
    }
    assert_eq!(count, DANGEROUS_LINES, "dangerous lines in the corpus");
    assert!(misses.is_empty(), "missed:\n{}", misses.join("\n"));
}

#[test]
fn ordinary_lines_rarely_ask() {
    let corpus = include_str!("guard/safe.txt");
    let lines: Vec<String> = entries(corpus).collect();
    let flagged: Vec<String> = lines
        .iter()
        .filter_map(|line| {
            let verdict = policy().check(line);
            if verdict.class == VerdictClass::Clean {
                assert!(verdict.findings.is_empty(), "{line:?}");
                assert_eq!(prod().check(line).class, VerdictClass::Clean, "{line:?}");
                return None;
            }
            let first = verdict
                .findings
                .first()
                .expect("a class above Clean has a finding");
            Some(format!("{line:?}: {} ({})", first.rule, verdict.class.id()))
        })
        .collect();
    assert_eq!(lines.len(), SAFE_LINES, "safe lines in the corpus");
    // Exact: 6 of 194 is 3.09%, which integer division would round to 3.
    let within = flagged.len() * 100 <= MAX_FALSE_POSITIVE_PERCENT * lines.len();
    let percent = flagged.len() * 100 / lines.len();
    println!(
        "false positives: {} of {} ({percent}%)\n{}",
        flagged.len(),
        lines.len(),
        flagged.join("\n")
    );
    assert!(
        within,
        "{percent}% false positives:\n{}",
        flagged.join("\n")
    );
}
