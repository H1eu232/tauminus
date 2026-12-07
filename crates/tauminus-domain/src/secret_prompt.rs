// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Whether a line asks for a secret: a password, a passphrase, a PIN, a
//! token or a one-time code. The keys typed after it never echo, or echo
//! as `*`, and they are not a command, so no automatic input may go there.
//!
//! The same rule as the renderer's `SECRET_PROMPT`
//! (`apps/desktop/src/features/terminal/command-guard.ts`). Both are tested
//! against `tests/secret_prompt/lines.txt`, so neither drifts alone.
//!
//! Unlike [`crate::password_prompt`], which names whose login a prompt asks
//! for so the vault can fill it, this rule refuses: a bare `Password:` from
//! `su`, a telnet login or a database client counts.

use std::sync::LazyLock;

use regex::Regex;

use crate::last_line;

/// Characters of the line the rule reads, counted in UTF-16 units as the
/// renderer's `slice(-256)` counts them. The pattern ends the line and spans
/// at most about 140 characters, so the end of the line decides it.
const LINE_TAIL: usize = 256;

/// JavaScript's `\s`, which differs from the regex crate's (it has U+FEFF
/// and lacks U+0085).
const SPACE: &str = r"\t\n\x0B\x0C\r \u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}";

/// `SECRET_PROMPT` with the same semantics. JavaScript's `(?<![/\\])` before
/// the ASCII keywords becomes "start, or one character that is not `/` or
/// `\`"; its `\b` is ASCII, and its `.` stops at the four line terminators.
static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    let pattern = format!(
        r"(?i)(?:(?:^|[^/\\])(?-u:\b)(?:password|passphrase|pass phrase|passcode|passwort|pin|token|secret|otp|one-time code|verification code|authenticator code|mfa code|2fa code|unseal key|api key|access key|secret key|private key|credential)s?(?-u:\b)|mot de passe|contraseña|senha|mật khẩu|パスワード|密码)[^\n\r\u{{2028}}\u{{2029}}]{{0,120}}[:>?](?:[{SPACE}]*\([^)]{{0,80}}\))?[{SPACE}*•●]*$"
    );
    Regex::new(&pattern).unwrap_or_else(|e| unreachable!("a fixed pattern: {e}"))
});

/// Whether `line` ends on a question for a secret, as `SECRET_PROMPT.test`
/// decides it. O(n).
pub fn secret_prompt(line: &str) -> bool {
    SECRET.is_match(line)
}

/// Whether the output `tail` ends on a line that asks for a secret: its
/// last line, escapes out, cut to the [`LINE_TAIL`] units the renderer
/// reads. O(n).
pub fn at_secret_prompt(tail: &[u8]) -> bool {
    let line = last_line(tail);
    let mut units = 0;
    let mut start = line.len();
    for (at, c) in line.char_indices().rev() {
        units += c.len_utf16();
        if units > LINE_TAIL {
            break;
        }
        start = at;
    }
    secret_prompt(&line[start..])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lines both rules are tested on: `yes|<line>|` or `no|<line>|`.
    const LINES: &str = include_str!("../tests/secret_prompt/lines.txt");

    #[test]
    fn decides_every_shared_line_as_the_renderer_does() {
        let mut seen = 0;
        for entry in LINES
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
        {
            let (expected, rest) = entry.split_once('|').expect("yes|line| or no|line|");
            let line = rest.strip_suffix('|').expect("a line ends with |");
            let expected = match expected {
                "yes" => true,
                "no" => false,
                other => panic!("not yes or no: {other}"),
            };
            assert_eq!(secret_prompt(line), expected, "{line:?}");
            seen += 1;
        }
        assert!(seen >= 30, "the shared lines were read: {seen}");
    }

    #[test]
    fn reads_the_last_line_of_output_without_its_escapes() {
        assert!(at_secret_prompt(b"$ su -\r\n\x1b[1mPassword: \x1b[0m"));
        assert!(at_secret_prompt(b"login: ops\r\nPassword:"));
        assert!(!at_secret_prompt(b"Password: \r\n$ "));
        assert!(!at_secret_prompt(b"Enter password: \r\nmysql> "));
        assert!(!at_secret_prompt(b""));
    }

    #[test]
    fn reads_only_the_end_of_a_long_line() {
        let long = format!("{}Password: ", "x ".repeat(400));
        assert!(at_secret_prompt(long.as_bytes()));
        // The keyword is past the 256 units read: as on the screen.
        let far = format!("Password:{}", " ".repeat(300));
        assert!(secret_prompt(&far));
        assert!(!at_secret_prompt(far.as_bytes()));
    }
}
