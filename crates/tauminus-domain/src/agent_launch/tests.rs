// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;

#[test]
fn every_agent_round_trips_through_its_id() {
    for cli in AgentCli::ALL {
        assert_eq!(AgentCli::from_id(cli.id()), Some(cli));
    }
    assert_eq!(AgentCli::from_id("claude"), None);
    // Screen rule files name the agents the same way.
    assert_eq!(AgentCli::ClaudeCode.id(), "claude-code");
    assert_eq!(AgentCli::Codex.id(), "codex");
}

#[test]
fn only_a_custom_command_has_no_command_to_look_for() {
    for cli in AgentCli::ALL {
        assert_eq!(cli.command().is_none(), cli == AgentCli::Custom, "{cli}");
    }
}

#[test]
fn a_token_is_32_lower_case_hex_digits() {
    let token = "0123456789abcdef0123456789abcdef";
    assert_eq!(LaunchToken::parse(token).unwrap().as_str(), token);
    for bad in [
        "",
        "0123456789abcdef0123456789abcde",
        "0123456789abcdef0123456789abcdef0",
        "0123456789ABCDEF0123456789abcdef",
        "0123456789abcdeg0123456789abcdef",
        "0123456789abcdef 123456789abcdef",
    ] {
        assert_eq!(LaunchToken::parse(bad), Err(LaunchTokenError), "{bad:?}");
    }
}

#[test]
fn a_token_from_bytes_parses_back() {
    let token = LaunchToken::from_bytes([0xab; 16]);
    assert_eq!(token.as_str(), "ab".repeat(16));
    assert_eq!(LaunchToken::parse(token.as_str()), Ok(token));
}

/// A program path that the remote command line can run through `env`: absolute,
/// and nothing a shell or `env` reads as more than a name. An `=` is out: `env`
/// takes a word with one for an assignment and runs the next word from the
/// `PATH`.
#[test]
fn a_plain_path_is_absolute_and_has_nothing_a_shell_or_env_reads() {
    for good in [
        "/usr/bin/tmux",
        "/home/dev/.local/share/tauminus/guard/0.0.0/tauminus-guard",
        "/opt/a-b_c+d@e:f,g/x",
    ] {
        assert!(is_plain_path(good), "{good}");
    }
    for bad in [
        "",
        "tmux",
        "./tmux",
        "~/bin/tmux",
        "/opt/a=b/tmux",
        "/a=b",
        "/opt/my tools/x",
        "/opt/it's/x",
        "/opt/a;b",
        "/opt/$HOME/x",
        "/opt/a\nb",
        "/opt/\u{e9}",
        "/opt/*",
    ] {
        assert!(!is_plain_path(bad), "{bad:?}");
    }
}
