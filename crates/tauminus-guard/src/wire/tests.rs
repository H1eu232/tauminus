// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;

const AGENT: &str = "0123456789abcdef0123456789abcdef";

fn frame(json: &str) -> Vec<u8> {
    let mut bytes = u32::try_from(json.len()).unwrap().to_be_bytes().to_vec();
    bytes.extend_from_slice(json.as_bytes());
    bytes
}

fn check_json(command: &str) -> String {
    serde_json::json!({
        "type": "check",
        "protocol": 1,
        "agent": AGENT,
        "session": null,
        "cwd": "/srv",
        "command": command,
    })
    .to_string()
}

/// A reader that fails the test if more than `allowed` bytes are taken.
struct Guarded<'a> {
    bytes: &'a [u8],
    allowed: usize,
}

impl Read for Guarded<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let n = buffer.len().min(self.bytes.len());
        assert!(self.allowed >= n, "read past the length prefix");
        self.allowed -= n;
        buffer[..n].copy_from_slice(&self.bytes[..n]);
        self.bytes = &self.bytes[n..];
        Ok(n)
    }
}

#[test]
fn frames_round_trip_up_to_the_limit() {
    let body = "x".repeat(100);
    let json = format!("\"{body}\"");
    let bytes = frame(&json);
    assert_eq!(
        read_frame(&mut bytes.as_slice(), json.len()).unwrap(),
        json.as_bytes()
    );
    assert_eq!(
        read_frame(&mut bytes.as_slice(), json.len() - 1),
        Err(FrameError::TooLong)
    );
}

#[test]
fn an_oversized_prefix_is_refused_before_the_body_is_read() {
    let mut bytes = u32::MAX.to_be_bytes().to_vec();
    bytes.extend_from_slice(&[b'x'; 64]);
    let mut reader = Guarded {
        bytes: &bytes,
        allowed: 4,
    };
    assert_eq!(
        read_frame(&mut reader, SOCKET_FRAME),
        Err(FrameError::TooLong)
    );
    let limit = u32::try_from(SOCKET_FRAME + 1).unwrap().to_be_bytes();
    let mut reader = Guarded {
        bytes: &limit,
        allowed: 4,
    };
    assert_eq!(
        read_frame(&mut reader, SOCKET_FRAME),
        Err(FrameError::TooLong)
    );
}

#[test]
fn end_of_input_is_closed_before_a_frame_and_truncated_inside_one() {
    assert_eq!(read_frame(&mut [].as_slice(), 10), Err(FrameError::Closed));
    assert_eq!(
        read_frame(&mut [0, 0].as_slice(), 10),
        Err(FrameError::Truncated)
    );
    assert_eq!(
        read_frame(&mut [0, 0, 0, 5, b'a'].as_slice(), 10),
        Err(FrameError::Truncated)
    );
}

#[test]
fn encode_refuses_a_body_over_the_limit() {
    let reply = Reply::deny(crate::reason::Reason::NoAnswer);
    let bytes = encode(&reply, SOCKET_FRAME).unwrap();
    let length = bytes.len() - 4;
    assert!(encode(&reply, length).is_some());
    assert!(encode(&reply, length - 1).is_none());
    assert_eq!(&bytes[..4], &u32::try_from(length).unwrap().to_be_bytes());
}

#[test]
fn a_valid_check_parses() {
    let request: Request = parse(check_json("ls -la").as_bytes()).unwrap();
    let Request::Check {
        agent,
        session,
        command,
        ..
    } = request
    else {
        panic!("not a check");
    };
    assert_eq!(agent.as_str(), AGENT);
    assert_eq!(session, None);
    assert_eq!(command.as_str(), "ls -la");
}

#[test]
fn strict_parsing_refuses_every_malformed_request() {
    let session = "fedcba9876543210fedcba9876543210";
    let cases = [
        // Unknown, missing and repeated fields.
        format!(
            r#"{{"type":"check","protocol":1,"agent":"{AGENT}","session":null,"cwd":"/","command":"ls","x":1}}"#
        ),
        format!(r#"{{"type":"check","protocol":1,"agent":"{AGENT}","session":null,"cwd":"/"}}"#),
        format!(r#"{{"type":"check","protocol":1,"agent":"{AGENT}","cwd":"/","command":"ls"}}"#),
        format!(
            r#"{{"type":"check","protocol":1,"agent":"{AGENT}","session":null,"cwd":"/","command":"ls","command":"rm"}}"#
        ),
        format!(
            r#"{{"type":"check","type":"probe","protocol":1,"agent":"{AGENT}","session":null}}"#
        ),
        format!(r#"{{"protocol":1,"agent":"{AGENT}","session":null}}"#),
        format!(r#"{{"type":"other","protocol":1,"agent":"{AGENT}","session":null}}"#),
        // Wrong types and numbers out of range.
        format!(r#"{{"type":"probe","protocol":"1","agent":"{AGENT}","session":null}}"#),
        format!(r#"{{"type":"probe","protocol":1.0,"agent":"{AGENT}","session":null}}"#),
        format!(r#"{{"type":"probe","protocol":-1,"agent":"{AGENT}","session":null}}"#),
        format!(
            r#"{{"type":"probe","protocol":9007199254740992,"agent":"{AGENT}","session":null}}"#
        ),
        format!(r#"{{"type":"probe","protocol":1,"agent":"{AGENT}","session":5}}"#),
        // Keys: upper case, short, long.
        format!(
            r#"{{"type":"probe","protocol":1,"agent":"{}","session":null}}"#,
            AGENT.to_uppercase()
        ),
        format!(
            r#"{{"type":"probe","protocol":1,"agent":"{}","session":null}}"#,
            &AGENT[1..]
        ),
        format!(r#"{{"type":"probe","protocol":1,"agent":"{AGENT}0","session":null}}"#),
        format!(r#"{{"type":"probe","protocol":1,"agent":"{AGENT}","session":"{session}x"}}"#),
        // Escapes other than control characters.
        format!(
            r#"{{"type":"probe","protocol":1,"agent":"{AGENT}","session":"\u0066{}"}}"#,
            &session[1..]
        ),
        check_json("ls").replace("ls", r"l\u0073"),
        check_json("ls").replace("ls", r"\ud83d\ude00"),
        check_json("ls").replace("ls", r"\u00zz"),
        check_json("ls").replace("ls", r"\u00"),
        // Not one object.
        "[]".to_owned(),
        "null".to_owned(),
        String::new(),
        format!("{} {}", check_json("a"), check_json("b")),
    ];
    for case in &cases {
        assert!(
            parse::<Request>(case.as_bytes()).is_err(),
            "accepted {case}"
        );
    }
    assert!(parse::<Request>(&[0x7b, 0xff, 0x7d]).is_err());
}

#[test]
fn control_escapes_and_escaped_backslashes_pass() {
    let request = check_json("a\u{1}b\\u0041\tc");
    let Ok(Request::Check { command, .. }) = parse::<Request>(request.as_bytes()) else {
        panic!("refused {request}");
    };
    assert_eq!(command.as_str(), "a\u{1}b\\u0041\tc");
    assert!(escapes_are_controls(r#""\u001f\u0000\\u0041""#));
    assert!(!escapes_are_controls(r#""\u0020""#));
    assert!(!escapes_are_controls("\"\\"));
}

#[test]
fn field_limits_hold_at_their_boundary() {
    let command = "x".repeat(MAX_COMMAND);
    assert!(parse::<Request>(check_json(&command).as_bytes()).is_ok());
    assert!(parse::<Request>(check_json(&format!("{command}x")).as_bytes()).is_err());
    let cwd = |length: usize| {
        check_json("ls").replace("\"/srv\"", &format!("\"/{}\"", "c".repeat(length - 1)))
    };
    assert!(parse::<Request>(cwd(MAX_CWD).as_bytes()).is_ok());
    assert!(parse::<Request>(cwd(MAX_CWD + 1).as_bytes()).is_err());
    let register = |name: &str| {
        serde_json::json!({"type": "register", "agent": AGENT, "session": null, "name": name})
            .to_string()
    };
    assert!(parse::<FromDesktop>(register(&"n".repeat(MAX_NAME)).as_bytes()).is_ok());
    assert!(parse::<FromDesktop>(register(&"n".repeat(MAX_NAME + 1)).as_bytes()).is_err());
    assert!(parse::<FromDesktop>(register("a\u{7}").as_bytes()).is_err());
    let missing = format!(r#"{{"type":"register","agent":"{AGENT}","name":"x"}}"#);
    assert!(parse::<FromDesktop>(missing.as_bytes()).is_err());
}

#[test]
fn every_desktop_frame_parses() {
    let frames = [
        r#"{"type":"hello","protocol":1}"#.to_owned(),
        r#"{"type":"policy","revision":3,"active":true,"allow":["ls *"],"deny":[]}"#.to_owned(),
        r#"{"type":"heartbeat","seq":4,"revision":3}"#.to_owned(),
        format!(r#"{{"type":"register","agent":"{AGENT}","session":"{AGENT}","name":"claude"}}"#),
        format!(r#"{{"type":"unregister","agent":"{AGENT}"}}"#),
        r#"{"type":"answer","id":9,"revision":3,"decision":"allow"}"#.to_owned(),
        format!(r#"{{"type":"spool-ack","epoch":"{AGENT}","upto":12}}"#),
    ];
    for json in &frames {
        assert!(parse::<FromDesktop>(json.as_bytes()).is_ok(), "{json}");
    }
    assert!(
        parse::<FromDesktop>(br#"{"type":"answer","id":9,"revision":3,"decision":"maybe"}"#)
            .is_err()
    );
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|&s| s.to_owned()).collect()
}

#[test]
fn policy_frames_are_checked_as_the_domain_would() {
    assert!(policy(Num(0), true, &[], &[]).is_none());
    let snapshot = policy(
        Num(7),
        true,
        &strings(&["rm -rf /tmp/*"]),
        &strings(&["shutdown*"]),
    )
    .unwrap();
    assert_eq!(snapshot.revision.get(), 7);
    assert!(policy(Num(1), true, &strings(&["*"]), &[]).is_none());
    assert!(policy(Num(1), true, &strings(&["r?m x"]), &[]).is_none());
    assert!(policy(Num(1), true, &strings(&["ls\u{1}"]), &[]).is_none());
    assert!(policy(Num(1), true, &[], &strings(&[""])).is_none());
    let many: Vec<String> = (0..MAX_WIRE_PATTERNS).map(|i| format!("cmd{i}")).collect();
    assert!(policy(Num(1), true, &many[..200], &many[200..]).is_some());
    let more: Vec<String> = (0..=MAX_WIRE_PATTERNS).map(|i| format!("cmd{i}")).collect();
    assert!(policy(Num(1), true, &more[..200], &more[200..]).is_none());
    let long = format!("ls {}", "é".repeat(MAX_PATTERN_BYTES / 2));
    assert!(policy(Num(1), true, &[], &[long]).is_none());
}

#[test]
fn the_writer_escapes_only_control_characters() {
    let mut text = String::new();
    for code in (0..0x80).chain([0xe9, 0x2028, 0xd7ff, 0xe000, 0x1f600]) {
        text.push(char::from_u32(code).unwrap());
    }
    let reply = Request::Check {
        protocol: Num(1),
        agent: Key::new(AGENT).unwrap(),
        session: None,
        cwd: Text::new("/".to_owned()).unwrap(),
        command: Text::new(text).unwrap(),
    };
    let bytes = encode(&reply, SOCKET_FRAME).unwrap();
    let body = std::str::from_utf8(&bytes[4..]).unwrap();
    assert!(escapes_are_controls(body));
    assert_eq!(parse::<Request>(body.as_bytes()).unwrap(), reply);
}

/// xorshift64*: a fixed seed gives the same cases on every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).unwrap()
    }
}

/// Every random string of these characters round trips through the writer
/// and the strict reader.
#[test]
fn property_requests_round_trip() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let alphabet: Vec<char> = "ab \"\\\n\t\u{0}\u{1f}\u{7f}é€😀'$`;|&*?/u{}"
        .chars()
        .collect();
    for _ in 0..2000 {
        let length = rng.below(64);
        let text: String = (0..length)
            .map(|_| alphabet[rng.below(alphabet.len())])
            .collect();
        let request = Request::Check {
            protocol: Num(rng.next() & MAX_NUMBER),
            agent: Key::new(&format!("{:016x}{:016x}", rng.next(), rng.next())).unwrap(),
            session: None,
            cwd: Text::new(text.clone()).unwrap(),
            command: Text::new(text).unwrap(),
        };
        let bytes = encode(&request, SOCKET_FRAME).unwrap();
        let body = read_frame(&mut bytes.as_slice(), SOCKET_FRAME).unwrap();
        assert_eq!(parse::<Request>(&body).unwrap(), request);
    }
}

/// Random bytes and random edits of valid frames never panic the reader,
/// and whatever it accepts is a valid request that encodes again.
#[test]
fn property_the_parser_survives_mutated_frames() {
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    let seeds = [
        check_json("rm -rf /srv"),
        r#"{"type":"heartbeat","seq":4,"revision":3}"#.to_owned(),
        format!(r#"{{"type":"register","agent":"{AGENT}","session":null,"name":"n"}}"#),
        r#"{"type":"policy","revision":3,"active":true,"allow":["ls *"],"deny":["x"]}"#.to_owned(),
    ];
    let pieces: [&[u8]; 10] = [
        b"\\u0041",
        b"\\u0000",
        b"\"",
        b"{",
        b"}",
        b",",
        b"null",
        b"9007199254740993",
        b"\xff",
        b"\"type\":",
    ];
    for round in 0..20_000 {
        let mut bytes = seeds[round % seeds.len()].clone().into_bytes();
        for _ in 0..=rng.below(4) {
            let at = rng.below(bytes.len() + 1);
            match rng.below(4) {
                0 if at < bytes.len() => {
                    bytes.remove(at);
                }
                1 => {
                    let piece = pieces[rng.below(pieces.len())];
                    bytes.splice(at..at, piece.iter().copied());
                }
                2 if at < bytes.len() => bytes[at] = u8::try_from(rng.below(256)).unwrap(),
                _ => bytes.truncate(at),
            }
        }
        if let Ok(request) = parse::<Request>(&bytes) {
            let again = encode(&request, SOCKET_FRAME).unwrap();
            assert_eq!(parse::<Request>(&again[4..]).unwrap(), request);
        }
        let _ = parse::<FromDesktop>(&bytes);
        let _ = parse::<Reply>(&bytes);
        let mut framed = Vec::with_capacity(bytes.len() + 4);
        framed.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_be_bytes());
        framed.extend_from_slice(&bytes);
        framed.truncate(rng.below(framed.len() + 1));
        let _ = read_frame(&mut framed.as_slice(), SOCKET_FRAME);
    }
    for _ in 0..5_000 {
        let length = rng.below(200);
        let bytes: Vec<u8> = (0..length)
            .map(|_| u8::try_from(rng.below(256)).unwrap())
            .collect();
        assert!(parse::<Request>(&bytes).is_err() || bytes.first() == Some(&b'{'));
        let _ = read_frame(&mut bytes.as_slice(), 64);
    }
}
