// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Screen rules (ADR 0037, spec 2.3-R1, 2.3-R5, 2.3-R6): per agent, a
//! versioned set of patterns over the last rows of the screen or its title,
//! each naming the activity it shows.
//!
//! A rule set is a TOML file:
//!
//! ```toml
//! format = 1
//! agent = "claude-code"
//! version = 3
//!
//! [[rule]]
//! name = "permission"
//! region = "rows"      # or "title"
//! rows = 12            # the last rows with text that the pattern reads
//! pattern = 'Do you want to proceed\?'
//! unless = ['esc to interrupt']
//! priority = 30
//! activity = "needs-input"
//! kind = "permission"
//! ```
//!
//! Patterns use the `regex` crate with multi-line mode on, so `^` and `$`
//! match at the start and end of each row. A rule matches when its pattern
//! matches and none of its `unless` patterns does.
//!
//! # Choosing the rule
//!
//! The matching rule with the highest priority wins. When rules tied at that
//! priority name different activities, or Needs input of different kinds,
//! the screen is ambiguous and yields no evidence: a stale rule degrades to
//! Unknown, never to a wrong state. A screen no rule matches yields no
//! evidence either. Screen rules report activity only, so a rule cannot name
//! a result (2.3-R5).
//!
//! # Limits
//!
//! A set holds at most [`MAX_RULES`] rules, a pattern at most
//! [`MAX_PATTERN`] bytes, a rule at most [`MAX_UNLESS`] `unless` patterns,
//! and a rule reads at most [`MAX_ROWS`] rows. Each pattern compiles under a
//! program limit of [`REGEX_SIZE`] bytes, and the compiled patterns of one
//! set hold at most [`SET_SIZE`] bytes together. Each pattern's lazy DFA
//! cache grows to at most [`REGEX_SIZE`] while it matches. A version is at
//! most [`MAX_VERSION`], so a set cannot take the last version and block
//! every later update.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use regex_automata::meta::Regex;
use regex_automata::util::syntax;
use serde::Deserialize;
use tauminus_domain::HostRef;
use tauminus_domain::agent_status::{InputKind, ScreenReport};
use toml::Spanned;

use crate::screen::Tail;

/// The rule file format this build reads.
pub const FORMAT: u32 = 1;
pub const MAX_RULES: usize = 64;
/// Bytes in one pattern, before compiling.
pub const MAX_PATTERN: usize = 256;
pub const MAX_UNLESS: usize = 4;
/// Rows a rule reads, counted from the last row with text.
pub const MAX_ROWS: usize = 24;
/// Bytes in a rule or agent name.
pub const MAX_NAME: usize = 64;
/// Compiled program and lazy DFA cache limit of one pattern.
pub const REGEX_SIZE: usize = 256 * 1024;
/// Heap bytes the compiled patterns of one set hold together, as
/// `meta::Regex::memory_usage` counts them. The built-in sets hold well
/// under a tenth of it.
pub const SET_SIZE: usize = 4 * 1024 * 1024;
/// Highest version a set may carry.
pub const MAX_VERSION: u32 = 1_000_000;
/// How deep groups and repeats may nest in a pattern.
const NEST_LIMIT: u32 = 32;

/// Where a rule looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    /// The title from OSC 0 or OSC 2.
    Title,
    /// The last `n` rows that hold text, 1 to [`MAX_ROWS`].
    Rows(usize),
}

#[derive(Debug, Clone)]
pub struct Rule {
    name: String,
    region: Region,
    pattern: Regex,
    unless: Vec<Regex>,
    priority: u8,
    report: ScreenReport,
}

impl Rule {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn region(&self) -> Region {
        self.region
    }

    pub fn priority(&self) -> u8 {
        self.priority
    }

    pub fn report(&self) -> ScreenReport {
        self.report
    }

    /// Whether the rule matches. O((1 + U) * L) for U `unless` patterns and
    /// L bytes in the region.
    fn matches(&self, title: &str, tail: &Tail) -> bool {
        let text = match self.region {
            Region::Title => title,
            Region::Rows(rows) => tail.last(rows),
        };
        self.pattern.is_match(text) && !self.unless.iter().any(|unless| unless.is_match(text))
    }
}

/// What a rule set says of one screen.
#[derive(Debug, Clone, Copy)]
pub enum Verdict<'a> {
    /// No rule matches.
    NoMatch,
    Matched(&'a Rule),
    /// Rules tied at the top matched priority disagree.
    Ambiguous,
}

/// One agent's screen rules, checked and compiled.
#[derive(Debug, Clone)]
pub struct RuleSet {
    agent: String,
    version: u32,
    /// Highest priority first; file order within a priority.
    rules: Vec<Rule>,
}

impl RuleSet {
    /// Reads and checks a rule file. Every refusal names the line it is
    /// about. O(n) for n bytes plus the cost of compiling each pattern,
    /// bounded by [`REGEX_SIZE`].
    pub fn parse(src: &str) -> Result<Self, RuleSetError> {
        let file: FileSpec = toml::from_str(src).map_err(|error| RuleSetError {
            line: error.span().map_or(1, |span| line_of(src, &span)),
            problem: Problem::Syntax(error.message().trim().to_owned()),
        })?;
        let at = |span: Range<usize>, problem| RuleSetError {
            line: line_of(src, &span),
            problem,
        };
        if *file.format.get_ref() != FORMAT {
            return Err(at(
                file.format.span(),
                Problem::Format(*file.format.get_ref()),
            ));
        }
        let agent = file.agent.get_ref();
        if !valid_name(agent) {
            return Err(at(file.agent.span(), Problem::AgentName));
        }
        if file.rule.len() > MAX_RULES {
            return Err(at(file.rule[MAX_RULES].span(), Problem::TooManyRules));
        }
        let version = *file.version.get_ref();
        if version > MAX_VERSION {
            return Err(at(file.version.span(), Problem::Version(version)));
        }
        let mut budget = SET_SIZE;
        let mut rules = Vec::with_capacity(file.rule.len());
        for spec in file.rule {
            let spec = spec.into_inner();
            let name = spec.name.get_ref();
            if !valid_name(name) {
                return Err(at(spec.name.span(), Problem::RuleName));
            }
            if rules.iter().any(|rule: &Rule| rule.name == *name) {
                return Err(at(spec.name.span(), Problem::Duplicate(name.clone())));
            }
            let region = match (spec.region.get_ref().as_str(), &spec.rows) {
                ("title", None) => Region::Title,
                ("title", Some(rows)) => return Err(at(rows.span(), Problem::RowsOutsideRows)),
                ("rows", None) => Region::Rows(MAX_ROWS),
                ("rows", Some(rows)) => {
                    let count = usize::from(*rows.get_ref());
                    if !(1..=MAX_ROWS).contains(&count) {
                        return Err(at(rows.span(), Problem::Rows(count)));
                    }
                    Region::Rows(count)
                }
                (other, _) => {
                    return Err(at(spec.region.span(), Problem::Region(other.to_owned())));
                }
            };
            let report = report(&spec).map_err(|(span, problem)| at(span, problem))?;
            let pattern = compile(&spec.pattern, &mut budget)
                .map_err(|problem| at(spec.pattern.span(), problem))?;
            if spec.unless.len() > MAX_UNLESS {
                return Err(at(spec.unless[MAX_UNLESS].span(), Problem::TooManyUnless));
            }
            let mut unless = Vec::with_capacity(spec.unless.len());
            for source in &spec.unless {
                unless.push(
                    compile(source, &mut budget).map_err(|problem| at(source.span(), problem))?,
                );
            }
            rules.push(Rule {
                name: name.clone(),
                region,
                pattern,
                unless,
                priority: *spec.priority.get_ref(),
                report,
            });
        }
        // Stable: file order stays within a priority.
        rules.sort_by_key(|rule| Reverse(rule.priority));
        Ok(Self {
            agent: agent.clone(),
            version,
            rules,
        })
    }

    pub fn agent(&self) -> &str {
        &self.agent
    }

    pub fn version(&self) -> u32 {
        self.version
    }

    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    /// Which rule a screen with `title` and the rows in `tail` matches.
    ///
    /// Rules are tried from the highest priority down and the search stops
    /// after the first priority with a match. O(R * (1 + U) * L) in the
    /// worst case for R rules (at most 64), U `unless` patterns per rule (at
    /// most 4) and L bytes read (at most 24 rows of the pane's width, in
    /// UTF-8); the `regex` crate matches in time linear in L.
    pub fn evaluate(&self, title: &str, tail: &Tail) -> Verdict<'_> {
        let mut found: Option<&Rule> = None;
        for rule in &self.rules {
            if let Some(winner) = found {
                if rule.priority < winner.priority {
                    break;
                }
                if rule.report != winner.report && rule.matches(title, tail) {
                    return Verdict::Ambiguous;
                }
            } else if rule.matches(title, tail) {
                found = Some(rule);
            }
        }
        found.map_or(Verdict::NoMatch, Verdict::Matched)
    }
}

/// A rule file refused, and the line that says why.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("line {line}: {problem}")]
pub struct RuleSetError {
    /// 1 for the first line of the file.
    pub line: usize,
    pub problem: Problem,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Problem {
    #[error("{0}")]
    Syntax(String),
    #[error("rule format {0} is not supported; this build reads format {FORMAT}")]
    Format(u32),
    #[error("the agent name must be 1 to {MAX_NAME} of a to z, 0 to 9 and -")]
    AgentName,
    #[error("a rule name must be 1 to {MAX_NAME} of a to z, 0 to 9 and -")]
    RuleName,
    #[error("rule `{0}` is named twice")]
    Duplicate(String),
    #[error("a rule set holds at most {MAX_RULES} rules")]
    TooManyRules,
    #[error("region must be `title` or `rows`, not `{0}`")]
    Region(String),
    #[error("rows must be 1 to {MAX_ROWS}, not {0}")]
    Rows(usize),
    #[error("rows only applies to the `rows` region")]
    RowsOutsideRows,
    #[error("activity must be `idle`, `working`, `needs-input` or `turn-ended`, not `{0}`")]
    Activity(String),
    #[error("kind must be `permission`, `question` or `sign-in`, not `{0}`")]
    Kind(String),
    #[error("kind only applies to `needs-input`")]
    KindOutsideNeedsInput,
    #[error("an empty pattern matches every screen")]
    EmptyPattern,
    #[error("a pattern holds at most {MAX_PATTERN} bytes, this one {0}")]
    PatternTooLong(usize),
    #[error("a rule holds at most {MAX_UNLESS} `unless` patterns")]
    TooManyUnless,
    #[error("invalid pattern: {0}")]
    Pattern(String),
    #[error("the set's patterns compile to more than {SET_SIZE} bytes together")]
    SetTooBig,
    #[error("version must be at most {MAX_VERSION}, not {0}")]
    Version(u32),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileSpec {
    format: Spanned<u32>,
    agent: Spanned<String>,
    version: Spanned<u32>,
    #[serde(default)]
    rule: Vec<Spanned<RuleSpec>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleSpec {
    name: Spanned<String>,
    region: Spanned<String>,
    rows: Option<Spanned<u8>>,
    pattern: Spanned<String>,
    #[serde(default)]
    unless: Vec<Spanned<String>>,
    priority: Spanned<u8>,
    activity: Spanned<String>,
    kind: Option<Spanned<String>>,
}

fn report(spec: &RuleSpec) -> Result<ScreenReport, (Range<usize>, Problem)> {
    let report = match spec.activity.get_ref().as_str() {
        "idle" => ScreenReport::Idle,
        "working" => ScreenReport::Working,
        "turn-ended" => ScreenReport::TurnEnded,
        "needs-input" => {
            let kind = match spec.kind.as_ref() {
                None => None,
                Some(kind) => Some(match kind.get_ref().as_str() {
                    "permission" => InputKind::Permission,
                    "question" => InputKind::Question,
                    "sign-in" => InputKind::SignIn,
                    other => return Err((kind.span(), Problem::Kind(other.to_owned()))),
                }),
            };
            return Ok(ScreenReport::NeedsInput(kind));
        }
        other => {
            return Err((spec.activity.span(), Problem::Activity(other.to_owned())));
        }
    };
    match &spec.kind {
        Some(kind) => Err((kind.span(), Problem::KindOutsideNeedsInput)),
        None => Ok(report),
    }
}

/// Compiles one pattern and takes its heap bytes off `budget`. O(P) for
/// a pattern of P bytes, bounded by [`REGEX_SIZE`].
fn compile(source: &Spanned<String>, budget: &mut usize) -> Result<Regex, Problem> {
    let pattern = source.get_ref();
    if pattern.is_empty() {
        return Err(Problem::EmptyPattern);
    }
    if pattern.len() > MAX_PATTERN {
        return Err(Problem::PatternTooLong(pattern.len()));
    }
    let regex = Regex::builder()
        .syntax(
            syntax::Config::new()
                .multi_line(true)
                .nest_limit(NEST_LIMIT),
        )
        .configure(
            Regex::config()
                .nfa_size_limit(Some(REGEX_SIZE))
                .onepass_size_limit(Some(REGEX_SIZE))
                .hybrid_cache_capacity(REGEX_SIZE),
        )
        .build(pattern)
        .map_err(|error| {
            Problem::Pattern(match (error.size_limit(), error.syntax_error()) {
                (Some(limit), _) => format!("compiles past the size limit of {limit} bytes"),
                (None, Some(syntax)) => one_line(&syntax.to_string()),
                (None, None) => one_line(&error.to_string()),
            })
        })?;
    *budget = budget
        .checked_sub(regex.memory_usage())
        .ok_or(Problem::SetTooBig)?;
    Ok(regex)
}

/// The regex crate's message spans several lines with a caret drawing; the
/// last line says what is wrong.
fn one_line(message: &str) -> String {
    message
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(message)
        .trim_start_matches("error: ")
        .to_owned()
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The 1-based line holding byte `span.start` of `src`.
fn line_of(src: &str, span: &Range<usize>) -> usize {
    let end = span.start.min(src.len());
    src.as_bytes()[..end].split(|&b| b == b'\n').count()
}

/// The rule sets in use: one base set per agent, and per host overrides that
/// replace one agent's set on one host.
#[derive(Debug, Clone, Default)]
pub struct RuleBook {
    base: HashMap<String, Arc<RuleSet>>,
    overrides: HashMap<HostRef, HashMap<String, Arc<RuleSet>>>,
}

/// The rule sets that ship with Tauminus, for the agent CLIs measured in the
/// `M5-01` spike. Other agents have none until an update or an override
/// adds one, and show Unknown.
pub const BUILT_IN: [&str; 2] = [
    include_str!("../rules/claude-code.toml"),
    include_str!("../rules/codex.toml"),
];

/// Whether an override added a set or replaced one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Added,
    Replaced,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuleBookError {
    #[error(transparent)]
    Invalid(#[from] RuleSetError),
    #[error("rule set {offered} for {agent} is not newer than {active}")]
    NotNewer {
        agent: String,
        active: u32,
        offered: u32,
    },
    #[error("the file is for {found}, not {expected}")]
    WrongAgent { expected: String, found: String },
    /// An update with no rules would silence the agent's screen on every
    /// host. A host override may be empty: see [`RuleBook::set_override`].
    #[error("rule set {version} for {agent} has no rules")]
    NoRules { agent: String, version: u32 },
}

impl RuleBook {
    /// A book holding the built-in sets.
    ///
    /// # Panics
    ///
    /// If a built-in set is invalid, which a test rules out.
    pub fn built_in() -> Self {
        let mut book = Self::default();
        for src in BUILT_IN {
            let set = RuleSet::parse(src).expect("built-in rule sets are valid");
            book.base.insert(set.agent.clone(), Arc::new(set));
        }
        book
    }

    /// Replaces an agent's base set with a newer version, or adds one for
    /// an agent with none. A set with no rules is refused. A refused file
    /// leaves the active set in place.
    pub fn update(&mut self, src: &str) -> Result<Arc<RuleSet>, RuleBookError> {
        self.update_with(RuleSet::parse(src)?)
    }

    /// [`Self::update`] with a set parsed already, so a caller holding the
    /// book behind a lock parses outside it. O(1) expected.
    pub fn update_with(&mut self, set: RuleSet) -> Result<Arc<RuleSet>, RuleBookError> {
        if set.rules.is_empty() {
            return Err(RuleBookError::NoRules {
                agent: set.agent,
                version: set.version,
            });
        }
        if let Some(active) = self.base.get(&set.agent)
            && set.version <= active.version
        {
            return Err(RuleBookError::NotNewer {
                agent: set.agent,
                active: active.version,
                offered: set.version,
            });
        }
        let set = Arc::new(set);
        self.base.insert(set.agent.clone(), Arc::clone(&set));
        Ok(set)
    }

    /// Makes `src` the rule set of `agent` on `host`, in place of the base
    /// set, whatever its version: the user chose it. Other agents and other
    /// hosts keep theirs. An agent with no base set may get one this way. A
    /// set with no rules is accepted: it is how a user turns screen rules
    /// off for one agent on one host, and the pane then reports nothing
    /// from its screen. A refused file leaves the active override, if any,
    /// in place.
    pub fn set_override(
        &mut self,
        host: HostRef,
        agent: &str,
        src: &str,
    ) -> Result<Change, RuleBookError> {
        self.set_override_with(host, agent, RuleSet::parse(src)?)
    }

    /// [`Self::set_override`] with a set parsed already. O(1) expected.
    pub fn set_override_with(
        &mut self,
        host: HostRef,
        agent: &str,
        set: RuleSet,
    ) -> Result<Change, RuleBookError> {
        if set.agent != agent {
            return Err(RuleBookError::WrongAgent {
                expected: agent.to_owned(),
                found: set.agent,
            });
        }
        let previous = self
            .overrides
            .entry(host)
            .or_default()
            .insert(set.agent.clone(), Arc::new(set));
        Ok(if previous.is_some() {
            Change::Replaced
        } else {
            Change::Added
        })
    }

    /// Drops the override of `agent` on `host`; the base set applies again.
    /// Returns whether there was one.
    pub fn clear_override(&mut self, host: &HostRef, agent: &str) -> bool {
        let Some(sets) = self.overrides.get_mut(host) else {
            return false;
        };
        let removed = sets.remove(agent).is_some();
        if sets.is_empty() {
            self.overrides.remove(host);
        }
        removed
    }

    /// The set that applies to `agent` on `host`, and whether it is an
    /// override. O(1) expected.
    pub fn rules_for(&self, host: &HostRef, agent: &str) -> Option<(Arc<RuleSet>, bool)> {
        if let Some(set) = self.overrides.get(host).and_then(|sets| sets.get(agent)) {
            return Some((Arc::clone(set), true));
        }
        self.base.get(agent).map(|set| (Arc::clone(set), false))
    }
}

#[cfg(test)]
mod tests;
