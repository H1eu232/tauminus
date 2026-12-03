// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;

fn every_kind() -> PaneTree {
    let mut port = SerialSettings::new("/dev/ttyUSB0", 115_200, 7).unwrap();
    port.parity = Parity::Even;
    port.stop_bits = StopBits::Two;
    port.flow = SerialFlow::Hardware;
    port.encoding = Encoding::Koi8R;
    PaneTree::Split {
        direction: Direction::Row,
        sizes: vec![30.0, 70.0],
        children: vec![
            PaneTree::Pane(PaneLaunch::Local {
                folder: Some("/srv/api".into()),
            }),
            PaneTree::Split {
                direction: Direction::Column,
                sizes: vec![1.0, 1.0, 1.0, 1.0],
                children: vec![
                    PaneTree::Pane(PaneLaunch::Host {
                        host: "web".into(),
                        transport: Transport::Mosh,
                    }),
                    PaneTree::Pane(PaneLaunch::Serial(port)),
                    PaneTree::Pane(PaneLaunch::Unavailable {
                        label: "SSH connection typed in by hand".into(),
                        reason: UnavailableReason::ConnectionNotSaved,
                    }),
                    PaneTree::Pane(PaneLaunch::Local { folder: None }),
                ],
            },
        ],
    }
}

#[test]
fn every_kind_of_pane_round_trips() {
    let tree = every_kind();
    let text = JsonPaneTrees.encode(&tree);
    assert_eq!(JsonPaneTrees.decode(&text).unwrap(), tree);
}

#[test]
fn the_text_is_versioned_and_tagged() {
    let text = JsonPaneTrees.encode(&PaneTree::Pane(PaneLaunch::Host {
        host: "web".into(),
        transport: Transport::Ssh,
    }));
    assert_eq!(
        text,
        r#"{"version":1,"tree":{"pane":{"kind":"host","host":"web","transport":"ssh"}}}"#
    );
}

#[test]
fn an_explicit_plain_ssh_pane_round_trips_without_a_tmux_join() {
    let plain = PaneTree::Pane(PaneLaunch::Host {
        host: "web".into(),
        transport: Transport::PlainSsh,
    });
    let text = JsonPaneTrees.encode(&plain);
    assert!(text.contains("plainSsh"));
    assert_eq!(JsonPaneTrees.decode(&text).unwrap(), plain);
}

#[test]
fn unknown_text_does_not_decode() {
    for text in [
        "",
        "[]",
        r#"{"version":2,"tree":{"pane":{"kind":"local"}}}"#,
        r#"{"version":1,"tree":{"pane":{"kind":"ssh","destination":"x"}}}"#,
        r#"{"version":1,"tree":{"pane":{"kind":"local","command":"rm"}}}"#,
        r#"{"version":1,"tree":{"pane":{"kind":"serial","path":"/dev/x","baud":3,"dataBits":8,"parity":"none","stopBits":1,"flow":"none","encoding":"UTF-8"}}}"#,
    ] {
        assert!(JsonPaneTrees.decode(text).is_err(), "{text}");
    }
}

const LEGACY: &str = r#"[
  {"id":"ws-1","name":"Dev","tabs":[
    {"kind":"pane","spec":{"kind":"local"}},
    {"kind":"split","direction":"row","sizes":[40,60],"children":[
      {"kind":"pane","spec":{"kind":"host","hostId":"web"}},
      {"kind":"pane","spec":{"kind":"ssh","destination":{"user":"me","host":"db","port":2222},
        "jumps":[{"user":"","host":"bastion","port":22}],"proxyCommand":"nc %h %p"}}
    ]}
  ]},
  {"id":"ws-2","name":"Ops","tabs":[
    {"kind":"pane","spec":{"kind":"serial","port":{"path":"COM3","baud":9600,"dataBits":8,
      "parity":"none","stopBits":1,"flow":"software","encoding":null}}}
  ]},
  {"id":"ws-3","name":"Broken","tabs":[{"kind":"pane","spec":{"kind":"telepathy"}}]},
  "not a workspace"
]"#;

#[test]
fn legacy_workspaces_read_with_their_reasons() {
    let payload = parse_legacy_workspaces(LEGACY).unwrap();
    let names: Vec<&str> = payload.workspaces.iter().map(|w| w.name.as_str()).collect();
    assert_eq!(names, ["Dev", "Ops"]);
    let LegacyTree::Split {
        children, sizes, ..
    } = &payload.workspaces[0].tabs[1]
    else {
        panic!("a split reads as a split");
    };
    assert_eq!(sizes, &[40.0, 60.0]);
    assert_eq!(
        children[0],
        LegacyTree::Pane(LegacyPane::Host("web".into()))
    );
    assert_eq!(
        children[1],
        LegacyTree::Pane(LegacyPane::Ssh {
            endpoint: "me@db:2222 via bastion:22".into()
        })
    );
    let LegacyTree::Pane(LegacyPane::Serial(port)) = &payload.workspaces[1].tabs[0] else {
        panic!("a serial port reads as one");
    };
    assert_eq!(port.describe(), "COM3 9600 8N1");
    assert_eq!(port.flow, SerialFlow::Software);

    let skipped: Vec<&str> = payload
        .skipped
        .iter()
        .map(|s| s.workspace.as_str())
        .collect();
    assert_eq!(skipped, ["Broken", "Workspace 4"]);
}

#[test]
fn legacy_text_that_is_not_a_list_does_not_read() {
    assert!(parse_legacy_workspaces("{}").is_err());
    assert!(parse_legacy_workspaces("not json").is_err());
    assert_eq!(
        parse_legacy_workspaces("[]").unwrap(),
        LegacyPayload::default()
    );
}

#[test]
fn legacy_nesting_is_bounded() {
    let mut tab = r#"{"kind":"pane","spec":{"kind":"local"}}"#.to_owned();
    for _ in 0..=MAX_LEGACY_DEPTH {
        tab = format!(r#"{{"kind":"split","direction":"row","sizes":[1],"children":[{tab}]}}"#);
    }
    let raw = format!(r#"[{{"id":"a","name":"Deep","tabs":[{tab}]}}]"#);
    let payload = parse_legacy_workspaces(&raw).unwrap();
    assert_eq!(payload.workspaces.len(), 0);
    assert_eq!(payload.skipped[0].workspace, "Deep");
}
