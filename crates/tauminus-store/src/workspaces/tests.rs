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
                        folder: None,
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
        folder: None,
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
        folder: Some("/work/project".into()),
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

fn session(instance: &str, id: &str, witness: u64) -> PaneTree {
    PaneTree::Pane(PaneLaunch::Session {
        host: "web".into(),
        instance: instance.into(),
        runtime_id: id.into(),
        witness,
        detached: false,
    })
}

#[test]
fn a_session_pane_round_trips_and_keeps_every_part_of_its_key() {
    for (instance, id, witness) in [
        ("tmux:4242:1700000000", "$0", 1_700_000_005),
        ("tmux:1:1", "$12345", 0),
        ("tmux:4294967295:18446744073709551615", "$9", (1 << 53) - 1),
        ("herdr:core-1", "t7", 42),
    ] {
        let tree = session(instance, id, witness);
        let text = JsonPaneTrees.encode(&tree);
        // The writer's own text reads back, and what reads back passes the
        // bound the use case checks before it opens anything.
        let back = JsonPaneTrees.decode(&text).unwrap();
        assert_eq!(back, tree, "{text}");
        assert_eq!(back.check().unwrap(), tree);
    }
}

#[test]
fn a_detached_session_pane_keeps_the_bit_and_an_older_text_reads_as_attached() {
    let detached = PaneTree::Pane(PaneLaunch::Session {
        host: "web".into(),
        instance: "tmux:1:1".into(),
        runtime_id: "$0".into(),
        witness: 5,
        detached: true,
    });
    let text = JsonPaneTrees.encode(&detached);
    assert!(text.contains(r#""detached":true"#), "{text}");
    assert_eq!(JsonPaneTrees.decode(&text).unwrap(), detached);
    // Attached writes nothing extra, and a text without the field is attached.
    let attached = session("tmux:1:1", "$0", 5);
    assert!(!JsonPaneTrees.encode(&attached).contains("detached"));
    let old = r#"{"version":1,"tree":{"pane":{"kind":"session","host":"web","instance":"tmux:1:1","runtimeId":"$0","witness":5}}}"#;
    assert_eq!(JsonPaneTrees.decode(old).unwrap(), attached);
}

#[test]
fn the_text_of_a_session_pane_is_tagged_and_holds_no_name_or_window() {
    let text = JsonPaneTrees.encode(&session("tmux:4242:1700000000", "$3", 1_700_000_005));
    assert_eq!(
        text,
        r#"{"version":1,"tree":{"pane":{"kind":"session","host":"web","instance":"tmux:4242:1700000000","runtimeId":"$3","witness":1700000005}}}"#
    );
}

#[test]
fn hostile_session_text_is_refused_by_the_reader_or_the_bound_never_opened() {
    // A field the writer never writes fails to read.
    for text in [
        r#"{"version":1,"tree":{"pane":{"kind":"session","host":"web","instance":"tmux:1:1","runtimeId":"$0","witness":1,"name":"work"}}}"#,
        r#"{"version":1,"tree":{"pane":{"kind":"session","host":"web","instance":"tmux:1:1","runtimeId":"$0"}}}"#,
        r#"{"version":1,"tree":{"pane":{"kind":"session","host":"web","instance":"tmux:1:1","runtimeId":"$0","witness":-1}}}"#,
        r#"{"version":1,"tree":{"pane":{"kind":"session","host":"web","instance":"tmux:1:1","runtimeId":"$0","witness":1.5}}}"#,
        r#"{"version":1,"tree":{"pane":{"kind":"session","host":"web","instance":"tmux:1:1","runtimeId":"$0","witness":"1"}}}"#,
        r#"{"version":1,"tree":{"pane":{"kind":"session","host":"web","instance":"tmux:1:1","witness":1}}}"#,
    ] {
        assert!(JsonPaneTrees.decode(text).is_err(), "{text}");
    }
    // A field that reads but that no runtime would write passes the reader
    // and fails the bound, which the restore applies to every tree it reads.
    for (instance, id, witness) in [
        ("", "$0", "1"),
        ("tmux:1", "$0", "1"),
        ("tmux:1:1", "bad id", "1"),
        ("tmux:1:1", "$0", "9007199254740992"),
    ] {
        let text = format!(
            r#"{{"version":1,"tree":{{"pane":{{"kind":"session","host":"web","instance":"{instance}","runtimeId":"{id}","witness":{witness}}}}}}}"#
        );
        let read = JsonPaneTrees.decode(&text).unwrap();
        assert!(read.check().is_err(), "{text}");
    }
}

#[test]
fn a_split_saved_with_the_removed_tmux_transport_keeps_its_siblings_and_ratios() {
    // Bytes written by the build before the runtime tabs.
    let old = r#"{"version":1,"tree":{"split":{"direction":"row","sizes":[25.0,50.0,25.0],"children":[
        {"pane":{"kind":"local","folder":"/srv/api"}},
        {"pane":{"kind":"host","host":"web","transport":"tmux"}},
        {"split":{"direction":"column","sizes":[1.0,3.0],"children":[
            {"pane":{"kind":"host","host":"db","transport":"ssh"}},
            {"pane":{"kind":"host","host":"web","transport":"tmux"}}]}}]}}}"#;
    let tree = JsonPaneTrees.decode(old).unwrap();
    let unavailable = PaneTree::Pane(PaneLaunch::Unavailable {
        label: "tmux session from an earlier version".into(),
        reason: UnavailableReason::NotRestorable,
    });
    assert_eq!(
        tree,
        PaneTree::Split {
            direction: Direction::Row,
            sizes: vec![25.0, 50.0, 25.0],
            children: vec![
                PaneTree::Pane(PaneLaunch::Local {
                    folder: Some("/srv/api".into())
                }),
                unavailable.clone(),
                PaneTree::Split {
                    direction: Direction::Column,
                    sizes: vec![1.0, 3.0],
                    children: vec![
                        PaneTree::Pane(PaneLaunch::Host {
                            folder: None,
                            host: "db".into(),
                            transport: Transport::Ssh
                        }),
                        unavailable,
                    ],
                },
            ],
        }
    );
    // It saves again, and what it saves reads back the same and holds no
    // tmux transport.
    let text = JsonPaneTrees.encode(&tree);
    assert!(!text.contains(r#""transport":"tmux""#), "{text}");
    assert_eq!(JsonPaneTrees.decode(&text).unwrap(), tree);
}

#[test]
fn a_legacy_workspace_with_a_tmux_pane_is_kept_with_its_siblings() {
    let text = r#"[{"id":"ws-1","name":"Dev","tabs":[
      {"kind":"split","direction":"row","sizes":[40,60],"children":[
        {"kind":"pane","spec":{"kind":"tmux","hostId":"web","session":"work"}},
        {"kind":"pane","spec":{"kind":"local"}}]}]}]"#;
    let payload = parse_legacy_workspaces(text).unwrap();
    assert!(payload.skipped.is_empty(), "{:?}", payload.skipped);
    let LegacyTree::Split {
        children, sizes, ..
    } = &payload.workspaces[0].tabs[0]
    else {
        panic!("a split reads as a split");
    };
    assert_eq!(sizes, &[40.0, 60.0]);
    assert_eq!(children[0], LegacyTree::Pane(LegacyPane::Tmux));
    assert_eq!(children[1], LegacyTree::Pane(LegacyPane::Local));
}
