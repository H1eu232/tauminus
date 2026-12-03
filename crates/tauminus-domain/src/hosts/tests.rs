// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::guard::{Pattern, PatternError, PolicyRevision, VerdictClass};
use crate::ssh::{EnvError, EnvVar, MAX_ENV, env_list};

fn gid(id: &str) -> GroupId {
    GroupId::parse(id).unwrap()
}

fn hid(id: &str) -> HostId {
    HostId::parse(id).unwrap()
}

fn group(id: &str, parent: Option<&str>) -> Group {
    Group {
        id: gid(id),
        name: Label::parse(id).unwrap(),
        parent: parent.map(gid),
        settings: Settings::default(),
    }
}

fn host(id: &str, group: Option<&str>) -> Host {
    let mut host = Host::new(
        hid(id),
        Label::parse(id).unwrap(),
        HostName::parse("db.example.com").unwrap(),
    );
    host.group = group.map(gid);
    host
}

fn user(name: &str) -> UserName {
    UserName::parse(name).unwrap()
}

fn displayed_ids(inventory: &Inventory) -> Vec<&str> {
    inventory
        .ordered_hosts()
        .iter()
        .map(|h| h.id.as_str())
        .collect()
}

#[test]
fn manually_added_hosts_go_first_but_edits_and_imports_keep_order() {
    let mut inventory =
        Inventory::new(vec![], vec![host("Beta", None), host("alpha", None)]).unwrap();
    assert_eq!(displayed_ids(&inventory), ["alpha", "Beta"]);
    inventory.put_host_first(host("zulu", None)).unwrap();
    inventory.put_host_first(host("Beta", None)).unwrap();
    inventory.put_host(host("Abel", None)).unwrap();
    assert_eq!(inventory.host_order(), [hid("zulu")]);
    assert_eq!(displayed_ids(&inventory), ["zulu", "Abel", "alpha", "Beta"]);
    inventory.remove_host(&hid("zulu")).unwrap();
    assert_eq!(inventory.host_order(), []);
}

#[test]
fn moving_a_host_stores_the_result_and_ignores_unknown_and_noop_moves() {
    let mut inventory = Inventory::new_with_order(
        vec![],
        ["alpha", "beta", "gamma"].map(|id| host(id, None)).to_vec(),
        ["beta", "missing", "beta"].map(hid).to_vec(),
    )
    .unwrap();
    assert_eq!(inventory.host_order(), [hid("beta")]);
    assert!(!inventory.move_host(&hid("beta"), &HostMoveTarget::AfterLocal));
    assert!(!inventory.move_host(&hid("beta"), &HostMoveTarget::After(hid("missing"))));
    assert!(!inventory.move_host(&hid("missing"), &HostMoveTarget::AfterLocal));
    assert!(!inventory.move_host(&hid("beta"), &HostMoveTarget::Before(hid("beta"))));
    assert!(inventory.move_host(&hid("beta"), &HostMoveTarget::After(hid("gamma"))));
    assert_eq!(
        inventory.host_order(),
        [hid("alpha"), hid("gamma"), hid("beta")]
    );
    assert!(inventory.move_host(&hid("beta"), &HostMoveTarget::Before(hid("gamma"))));
    assert_eq!(displayed_ids(&inventory), ["alpha", "beta", "gamma"]);
    assert!(inventory.move_host(&hid("gamma"), &HostMoveTarget::AfterLocal));
    assert_eq!(displayed_ids(&inventory), ["gamma", "alpha", "beta"]);
}

#[test]
fn a_move_uses_the_displayed_fallback_after_the_saved_hosts() {
    let mut accented = host("anh", None);
    accented.label = Label::parse("Ánh").unwrap();
    let mut inventory = Inventory::new_with_order(
        vec![],
        vec![
            host("saved", None),
            host("alpha", None),
            accented,
            host("zeta", None),
        ],
        vec![hid("saved")],
    )
    .unwrap();
    inventory.put_host(host("added", None)).unwrap();
    let target = HostMoveTarget::After(hid("zeta"));
    assert!(!inventory.move_host(&hid("anh"), &target));
    let fallback = ["alpha", "anh", "saved", "unknown", "anh", "zeta"].map(hid);
    assert!(inventory.move_host_with_fallback(&hid("anh"), target, &fallback));
    assert_eq!(
        displayed_ids(&inventory),
        ["saved", "alpha", "zeta", "anh", "added"]
    );
}

#[test]
fn names_ids_and_tags_are_validated() {
    assert!(HostId::parse("h-1_a").is_ok());
    for bad in ["", "a b", "a/b", &"x".repeat(65)] {
        assert!(HostId::parse(bad).is_err(), "{bad:?}");
    }
    assert_eq!(Label::parse("  Prod DB  ").unwrap().as_str(), "Prod DB");
    assert!(Label::parse("   ").is_err());
    assert!(Label::parse("a\u{1b}[31m").is_err());
    assert!(Label::parse("Máy chủ 🚀").is_ok());
    assert_eq!(Tag::parse(" Prod ").unwrap().as_str(), "prod");
    assert!(Tag::parse("eu west").is_err());
}

#[test]
fn duplicating_a_host_preserves_settings_and_chooses_an_unused_label() {
    let mut original = host("db", None);
    original.label = Label::parse(&"é".repeat(MAX_LABEL)).unwrap();
    original.origin = Some(Origin::parse("cloud:source").unwrap());
    original.settings.user = Some(user("ops"));
    original.startup = vec![SnippetId::parse("start").unwrap()];
    original
        .set_tags(vec![Tag::parse("prod").unwrap()])
        .unwrap();
    let mut inventory = Inventory::new(vec![], vec![original.clone()]).unwrap();

    for number in [2, 3] {
        let id = hid(&format!("db-{number}"));
        inventory.duplicate_host(&original.id, id.clone()).unwrap();
        let copy = inventory.host(&id).unwrap();
        let expected = format!("{} ({number})", "é".repeat(MAX_LABEL - 4));
        assert_eq!(copy.label.as_str(), expected);
        assert_eq!(copy.settings, original.settings);
        assert_eq!(copy.tags(), original.tags());
        assert_eq!(copy.origin, None);
        assert_eq!(copy.startup, []);
    }

    assert_eq!(inventory.host(&original.id), Some(&original));
}

#[test]
fn tags_are_sorted_unique_and_bounded() {
    let mut h = host("h", None);
    let tags = ["web", "prod", "web"]
        .map(|t| Tag::parse(t).unwrap())
        .to_vec();
    h.set_tags(tags).unwrap();
    assert_eq!(
        h.tags().iter().map(Tag::as_str).collect::<Vec<_>>(),
        ["prod", "web"]
    );
    let many = (0..=MAX_TAGS)
        .map(|i| Tag::parse(&format!("t{i}")).unwrap())
        .collect();
    assert_eq!(h.set_tags(many), Err(HostsError::TooManyTags));
}

#[test]
fn the_nearest_setting_wins_and_defaults_fill_the_rest() {
    let mut root = group("root", None);
    root.settings.user = Some(user("ops"));
    root.settings.port = Some(2222);
    root.settings.jumps = Some(vec![Hop {
        user: None,
        host: HostName::parse("bastion").unwrap(),
        port: None,
    }]);
    let mut team = group("team", Some("root"));
    team.settings.port = Some(2200);
    let mut h = host("h", Some("team"));
    h.settings.identities_only = Some(true);
    let inventory = Inventory::new(vec![root, team], vec![h]).unwrap();

    let target = inventory.resolve(&hid("h"), &user("me")).unwrap();
    assert_eq!(target.destination.to_string(), "ops@db.example.com:2200");
    assert_eq!(target.jumps.len(), 1);
    assert_eq!(
        target.jumps[0].to_string(),
        "me@bastion",
        "a hop without a user is the local user"
    );
    assert!(target.auth.identities_only);
    assert_eq!(target.auth.methods, AuthOptions::default().methods);
    assert_eq!(target.route, Route::Direct);
}

#[test]
fn the_identity_agent_comes_from_the_nearest_level() {
    let mut root = group("root", None);
    root.settings.identity_agent = Some(IdentityAgent::Path("~/secretive.ssh".into()));
    let inherits = host("a", Some("root"));
    let mut off = host("b", Some("root"));
    off.settings.identity_agent = Some(IdentityAgent::None);
    let unset = host("c", None);
    let inventory = Inventory::new(vec![root], vec![inherits, off, unset]).unwrap();
    let agent = |id: &str| {
        inventory
            .resolve(&hid(id), &user("me"))
            .unwrap()
            .auth
            .identity_agent
    };
    assert_eq!(
        agent("a"),
        Some(IdentityAgent::Path("~/secretive.ssh".into()))
    );
    assert_eq!(agent("b"), Some(IdentityAgent::None));
    assert_eq!(agent("c"), None, "unset is the app's default agent");
}

#[test]
fn identity_agent_values_read_as_ssh_config_writes_them() {
    for (text, agent) in [
        ("none", IdentityAgent::None),
        ("SSH_AUTH_SOCK", IdentityAgent::Environment),
        (" /run/a.sock ", IdentityAgent::Path("/run/a.sock".into())),
    ] {
        assert_eq!(IdentityAgent::parse(text), Ok(agent.clone()));
        assert_eq!(IdentityAgent::parse(&agent.to_config()), Ok(agent));
    }
    assert_eq!(
        IdentityAgent::parse("$SECRETIVE_SOCK"),
        Ok(IdentityAgent::Variable("SECRETIVE_SOCK".into()))
    );
    assert_eq!(
        IdentityAgent::parse("${SSH_AUTH_SOCK}"),
        Ok(IdentityAgent::Variable("SSH_AUTH_SOCK".into()))
    );
    for absolute in ["~", "~/a.sock", r"\\.\pipe\agent", r"C:\agent", "/run/a"] {
        assert!(IdentityAgent::parse(absolute).is_ok(), "{absolute}");
    }
    // Not a name, or not absolute: refused, never guessed at.
    for bad in [
        "$",
        "$1X",
        "$HOME/agent.sock",
        "${A",
        "agent.sock",
        "%d/agent",
        "~user/a",
    ] {
        assert!(IdentityAgent::parse(bad).is_err(), "{bad}");
    }
    assert!(IdentityAgent::parse(" ").is_err());
    assert!(IdentityAgent::parse("a\u{7}b").is_err());
    assert!(IdentityAgent::parse(&"a".repeat(4097)).is_err());
}

#[test]
fn an_empty_jump_list_overrides_a_group_s() {
    let mut root = group("root", None);
    root.settings.jumps = Some(vec![Hop {
        user: None,
        host: HostName::parse("bastion").unwrap(),
        port: None,
    }]);
    let mut h = host("h", Some("root"));
    h.settings.jumps = Some(vec![]);
    let inventory = Inventory::new(vec![root], vec![h]).unwrap();
    assert_eq!(
        inventory.resolve(&hid("h"), &user("me")).unwrap().jumps,
        Vec::<Endpoint>::new()
    );
}

#[test]
fn resolving_a_missing_host_says_so() {
    // Settings that cannot connect are refused when stored; see
    // `settings_no_level_may_hold_are_refused`.
    let inventory = Inventory::default();
    assert_eq!(
        inventory.resolve(&hid("missing"), &user("me")),
        Err(HostsError::NoSuchHost(hid("missing")))
    );
}

#[test]
fn construction_rejects_broken_references() {
    assert!(matches!(
        Inventory::new(vec![group("a", Some("ghost"))], vec![]),
        Err(HostsError::NoSuchGroup(_))
    ));
    assert!(matches!(
        Inventory::new(vec![], vec![host("h", Some("ghost"))]),
        Err(HostsError::NoSuchGroup(_))
    ));
    assert!(matches!(
        Inventory::new(vec![group("a", None), group("a", None)], vec![]),
        Err(HostsError::Duplicate(_))
    ));
    assert!(matches!(
        Inventory::new(vec![group("a", Some("b")), group("b", Some("a"))], vec![]),
        Err(HostsError::Cycle(_))
    ));
}

#[test]
fn moving_a_group_under_its_descendant_is_refused_and_changes_nothing() {
    let mut inventory = Inventory::new(
        vec![
            group("a", None),
            group("b", Some("a")),
            group("c", Some("b")),
        ],
        vec![],
    )
    .unwrap();
    let before = inventory.clone();
    assert_eq!(
        inventory.put_group(group("a", Some("c"))),
        Err(HostsError::Cycle(gid("a")))
    );
    assert_eq!(inventory, before);
    assert_eq!(
        inventory.put_group(group("a", Some("a"))),
        Err(HostsError::Cycle(gid("a")))
    );
    assert_eq!(inventory, before);
}

#[test]
fn depth_is_limited_also_for_a_subtree_that_moves() {
    let chain: Vec<Group> = (0..MAX_GROUP_DEPTH)
        .map(|i| {
            group(
                &format!("g{i}"),
                (i > 0).then(|| format!("g{}", i - 1)).as_deref(),
            )
        })
        .collect();
    let mut inventory = Inventory::new(chain, vec![]).unwrap();
    let deepest = format!("g{}", MAX_GROUP_DEPTH - 1);
    assert_eq!(
        inventory.put_group(group("one-more", Some(&deepest))),
        Err(HostsError::TooDeep)
    );

    // A two-level tree moved under the deepest group would exceed the limit
    // at its leaf, though its own root would not.
    let mut shallow =
        Inventory::new(vec![group("x", None), group("y", Some("x"))], vec![]).unwrap();
    for i in 0..MAX_GROUP_DEPTH - 1 {
        shallow
            .put_group(group(
                &format!("g{i}"),
                (i > 0).then(|| format!("g{}", i - 1)).as_deref(),
            ))
            .unwrap();
    }
    let before = shallow.clone();
    let parent = format!("g{}", MAX_GROUP_DEPTH - 2);
    assert_eq!(
        shallow.put_group(group("x", Some(&parent))),
        Err(HostsError::TooDeep)
    );
    assert_eq!(shallow, before);
}

#[test]
fn removing_a_group_moves_its_contents_to_its_parent() {
    let mut inventory = Inventory::new(
        vec![
            group("a", None),
            group("b", Some("a")),
            group("c", Some("b")),
        ],
        vec![host("h", Some("b")), host("k", Some("a"))],
    )
    .unwrap();
    inventory.remove_group(&gid("b")).unwrap();
    assert_eq!(inventory.group(&gid("c")).unwrap().parent, Some(gid("a")));
    assert_eq!(inventory.host(&hid("h")).unwrap().group, Some(gid("a")));
    assert_eq!(inventory.host(&hid("k")).unwrap().group, Some(gid("a")));
    inventory.remove_group(&gid("a")).unwrap();
    assert_eq!(inventory.host(&hid("h")).unwrap().group, None);
    assert_eq!(inventory.hosts().count(), 2, "no host is lost");
}

#[test]
fn hosts_need_an_existing_group() {
    let mut inventory = Inventory::default();
    assert_eq!(
        inventory.put_host(host("h", Some("g"))),
        Err(HostsError::NoSuchGroup(gid("g")))
    );
    inventory.put_group(group("g", None)).unwrap();
    inventory.put_host(host("h", Some("g"))).unwrap();
    assert_eq!(inventory.remove_host(&hid("h")).unwrap().id, hid("h"));
    assert_eq!(
        inventory.remove_host(&hid("h")),
        Err(HostsError::NoSuchHost(hid("h")))
    );
}

/// A small deterministic generator, so a failure replays exactly.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(self.0 >> 33).unwrap() % bound
    }
}

/// Every group's parent exists, there are no cycles, depth is bounded, and
/// every host's group exists.
fn assert_invariants(inventory: &Inventory, step: usize) {
    for g in inventory.groups() {
        let depth = inventory.check_ancestry(&g.id);
        assert!(
            depth.as_ref().is_ok_and(|&d| d <= MAX_GROUP_DEPTH),
            "step {step}: group {} {depth:?}",
            g.id
        );
    }
    for h in inventory.hosts() {
        assert!(
            h.group
                .as_ref()
                .is_none_or(|id| inventory.group(id).is_some()),
            "step {step}: host {}",
            h.id
        );
    }
}

#[test]
fn random_edits_keep_every_invariant() {
    for seed in 0..200 {
        let mut rng = Lcg(seed);
        let mut inventory = Inventory::default();
        for step in 0..200 {
            let groups: Vec<GroupId> = inventory.groups().map(|g| g.id.clone()).collect();
            let some_group = |rng: &mut Lcg| {
                (!groups.is_empty() && rng.next(4) > 0)
                    .then(|| groups[rng.next(groups.len())].clone())
            };
            match rng.next(5) {
                0 | 1 => {
                    let id = format!("g{}", rng.next(24));
                    let parent = some_group(&mut rng);
                    let _ = inventory.put_group(Group {
                        parent,
                        ..group(&id, None)
                    });
                }
                2 => {
                    let mut h = host(&format!("h{}", rng.next(24)), None);
                    h.group = some_group(&mut rng);
                    let _ = inventory.put_host(h);
                }
                3 => {
                    if let Some(id) = some_group(&mut rng) {
                        inventory.remove_group(&id).unwrap();
                    }
                }
                _ => {
                    let _ = inventory.remove_host(&hid(&format!("h{}", rng.next(24))));
                }
            }
            assert_invariants(&inventory, step);
        }
    }
}

#[test]
fn hops_parse_like_ssh_j() {
    let hop = |text: &str| Hop::parse(text).unwrap();
    assert_eq!(
        hop("bastion"),
        Hop {
            user: None,
            host: HostName::parse("bastion").unwrap(),
            port: None
        }
    );
    assert_eq!(hop("ops@bastion:2222").user, Some(user("ops")));
    assert_eq!(hop("ops@bastion:2222").port, Some(2222));
    assert_eq!(hop("[2001:db8::1]:22").host.as_str(), "2001:db8::1");
    assert_eq!(hop("2001:db8::1").port, None);
    assert_eq!(hop("a@corp@bastion").user, Some(user("a@corp")));
    for bad in [
        "",
        "bastion:0",
        "bastion:x",
        "[::1",
        "[::1]x",
        "-oProxyCommand=x",
        "a;b",
    ] {
        assert!(Hop::parse(bad).is_err(), "{bad:?}");
    }
    assert_eq!(Hop::parse_list("none").unwrap(), vec![]);
    assert_eq!(Hop::parse_list("a, b@c:2").unwrap().len(), 2);
}

#[test]
fn a_saved_hop_to_an_ipv6_literal_of_an_earlier_shape_still_reads() {
    for text in ["[1:2:3]:22", "ops@1:2:3", "[1:2:3:4:5:6:7]"] {
        assert!(Hop::parse(text).is_err(), "{text:?} is new input");
        let hop = Hop::parse_stored(text).unwrap();
        assert_eq!(Hop::parse_stored(&hop.to_string()), Ok(hop), "{text:?}");
    }
    assert_eq!(
        Hop::parse_stored("[1:2:3]:22").unwrap().host.as_str(),
        "1:2:3"
    );
    for bad in ["[1:2:3", "-oProxyCommand=x", "a;b", "[fe80::1%eth0]:22"] {
        assert!(Hop::parse_stored(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn hops_print_in_the_form_they_parse_from() {
    for text in [
        "bastion",
        "ops@bastion:2222",
        "[2001:db8::1]:22",
        "2001:db8::1",
        "a@corp@b",
    ] {
        assert_eq!(Hop::parse(text).unwrap().to_string(), text);
    }
}

#[test]
fn jumps_and_route_inherit_together() {
    let mut prod = group("prod", None);
    prod.settings.jumps = Some(vec![Hop::parse("bastion").unwrap()]);
    let mut legacy = host("legacy", Some("prod"));
    legacy.settings.route = Some(Route::ProxyCommand("nc %h %p".into()));
    let plain = host("plain", Some("prod"));
    let inventory = Inventory::new(vec![prod], vec![legacy, plain]).unwrap();
    let me = user("me");
    // The host's ProxyCommand replaces the group's jump hosts.
    let legacy = inventory.resolve(&hid("legacy"), &me).unwrap();
    assert_eq!(legacy.jumps, Vec::<Endpoint>::new());
    assert!(matches!(legacy.route, Route::ProxyCommand(_)));
    // A host that sets neither takes the group's.
    assert_eq!(
        inventory.resolve(&hid("plain"), &me).unwrap().jumps.len(),
        1
    );
}

#[test]
fn settings_no_level_may_hold_are_refused() {
    let mut inventory = Inventory::default();
    let mut zero = host("zero", None);
    zero.settings.port = Some(0);
    assert!(matches!(
        inventory.put_host(zero),
        Err(HostsError::Target(_))
    ));
    let mut both = host("both", None);
    both.settings.route = Some(Route::ProxyCommand("nc %h %p".into()));
    both.settings.jumps = Some(vec![Hop::parse("j").unwrap()]);
    assert!(matches!(
        inventory.put_host(both),
        Err(HostsError::Target(_))
    ));
    let mut many = group("many", None);
    many.settings.jumps = Some(
        (0..=SshTarget::MAX_JUMPS)
            .map(|i| Hop::parse(&format!("h{i}")).unwrap())
            .collect(),
    );
    assert!(matches!(
        inventory.put_group(many),
        Err(HostsError::Target(_))
    ));
    assert_eq!(inventory, Inventory::default());
}

#[test]
fn removing_a_group_keeps_how_its_hosts_connect() {
    let mut prod = group("prod", None);
    prod.settings.user = Some(user("deploy"));
    prod.settings.jumps = Some(vec![Hop::parse("bastion").unwrap()]);
    let mut own = host("own", Some("prod"));
    own.settings.user = Some(user("root"));
    let inherits = host("inherits", Some("prod"));
    let mut inventory = Inventory::new(vec![prod], vec![own, inherits]).unwrap();
    let me = user("me");
    let before: Vec<_> = ["own", "inherits"]
        .map(|h| inventory.resolve(&hid(h), &me).unwrap())
        .to_vec();
    inventory.remove_group(&gid("prod")).unwrap();
    let after: Vec<_> = ["own", "inherits"]
        .map(|h| inventory.resolve(&hid(h), &me).unwrap())
        .to_vec();
    assert_eq!(before, after);
}

#[test]
fn a_cycle_away_from_the_first_group_is_named_as_a_cycle() {
    let result = Inventory::new(
        vec![
            group("a", Some("b")),
            group("b", Some("c")),
            group("c", Some("b")),
        ],
        vec![],
    );
    assert!(matches!(result, Err(HostsError::Cycle(_))), "{result:?}");
}

fn guard(enabled: Option<bool>, allow: &[&str], deny: &[&str]) -> GuardSettings {
    let patterns = |list: &[&str]| list.iter().map(|p| Pattern::parse(p).unwrap()).collect();
    GuardSettings::new(enabled, patterns(allow), patterns(deny)).unwrap()
}

#[test]
fn the_guard_is_on_for_prod_hosts_unless_a_level_turns_it_off() {
    let mut inventory = Inventory::new(
        vec![group("root", None), group("team", Some("root"))],
        vec![host("db", Some("team")), host("web", None)],
    )
    .unwrap();
    assert!(!inventory.guard_policy(&hid("db")).unwrap().active);
    assert!(!inventory.guard_policy(&hid("db")).unwrap().prod);
    let mut db = inventory.host(&hid("db")).unwrap().clone();
    db.set_tags(vec![Tag::parse("prod").unwrap()]).unwrap();
    inventory.put_host(db.clone()).unwrap();
    assert!(inventory.guard_policy(&hid("db")).unwrap().active);
    // The policy carries the tag, so its verdicts are high impact.
    let policy = inventory.guard_policy(&hid("db")).unwrap();
    assert!(policy.prod);
    assert_eq!(policy.check("rm -rf /srv").class, VerdictClass::HighImpact);
    // A group can turn it off, and the host can turn it back on.
    let mut team = inventory.group(&gid("team")).unwrap().clone();
    team.settings.guard = guard(Some(false), &[], &[]);
    inventory.put_group(team).unwrap();
    assert!(!inventory.guard_policy(&hid("db")).unwrap().active);
    db.settings.guard = guard(Some(true), &[], &[]);
    inventory.put_host(db).unwrap();
    assert!(inventory.guard_policy(&hid("db")).unwrap().active);
    // An untagged host is guarded when a group says so.
    let mut web = inventory.host(&hid("web")).unwrap().clone();
    web.group = Some(gid("root"));
    inventory.put_host(web).unwrap();
    let mut root = inventory.group(&gid("root")).unwrap().clone();
    root.settings.guard = guard(Some(true), &[], &[]);
    inventory.put_group(root).unwrap();
    assert!(inventory.guard_policy(&hid("web")).unwrap().active);
    assert!(inventory.guard_policy(&hid("nope")).is_err());
}

#[test]
fn guard_patterns_add_up_through_the_groups() {
    let mut root = group("root", None);
    root.settings.guard = guard(None, &["ls *"], &["reboot*"]);
    let mut team = group("team", Some("root"));
    team.settings.guard = guard(None, &["rm -rf /tmp/*"], &[]);
    let mut db = host("db", Some("team"));
    db.settings.guard = guard(Some(true), &[], &["systemctl stop *"]);
    let mut inventory = Inventory::new(vec![root, team], vec![db]).unwrap();
    let policy = inventory.guard_policy(&hid("db")).unwrap();
    let strings = |list: &[Pattern]| {
        list.iter()
            .map(|p| p.as_str().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(strings(&policy.allow), ["ls *", "rm -rf /tmp/*"]);
    assert_eq!(strings(&policy.deny), ["reboot*", "systemctl stop *"]);
    // Removing a group keeps what its members inherited from it.
    inventory.remove_group(&gid("team")).unwrap();
    assert_eq!(inventory.guard_policy(&hid("db")).unwrap(), policy);
}

#[test]
fn removing_a_group_refuses_to_merge_past_the_pattern_limit() {
    let many = |prefix: &str| -> Vec<String> { (0..60).map(|n| format!("{prefix} {n}")).collect() };
    let (group_patterns, host_patterns) = (many("ls"), many("cat"));
    let group_strs: Vec<&str> = group_patterns.iter().map(String::as_str).collect();
    let host_strs: Vec<&str> = host_patterns.iter().map(String::as_str).collect();
    let mut team = group("team", None);
    team.settings.guard = guard(None, &group_strs, &[]);
    let mut db = host("db", Some("team"));
    db.settings.guard = guard(None, &host_strs, &[]);
    let mut inventory = Inventory::new(vec![team], vec![db]).unwrap();
    let before = inventory.clone();
    assert_eq!(
        inventory.remove_group(&gid("team")),
        Err(HostsError::Guard(PatternError::TooMany))
    );
    assert_eq!(inventory, before, "nothing changed");
}

fn env(pairs: &[(&str, &str)]) -> Vec<EnvVar> {
    env_list(
        pairs
            .iter()
            .map(|(n, v)| EnvVar::parse(n, v).unwrap())
            .collect(),
    )
    .unwrap()
}

#[test]
fn environment_variables_are_validated() {
    assert!(EnvVar::parse("LC_ALL", "C.UTF-8").is_ok());
    assert!(EnvVar::parse("_X1", "a\tb").is_ok());
    for name in ["", "1X", "A-B", "A B", &"A".repeat(65)] {
        assert!(EnvVar::parse(name, "v").is_err(), "{name:?}");
    }
    for value in ["a\nb", "a\u{1b}[31m", &"v".repeat(1025)] {
        assert!(EnvVar::parse("X", value).is_err(), "{value:?}");
    }
    let many = (0..=MAX_ENV)
        .map(|n| EnvVar::parse(&format!("V{n}"), "x").unwrap())
        .collect();
    assert_eq!(env_list(many), Err(EnvError::TooMany));
    // The first of a name wins.
    let list = env_list(vec![
        EnvVar::parse("B", "1").unwrap(),
        EnvVar::parse("A", "2").unwrap(),
        EnvVar::parse("B", "3").unwrap(),
    ])
    .unwrap();
    assert_eq!(
        list.iter()
            .map(|v| (v.name(), v.value()))
            .collect::<Vec<_>>(),
        [("A", "2"), ("B", "1")]
    );
}

#[test]
fn session_options_come_from_the_nearest_level() {
    let mut root = group("root", None);
    root.settings.forward_agent = Some(true);
    root.settings.env = env(&[("LANG", "C"), ("TEAM", "ops")]);
    let mut team = group("team", Some("root"));
    team.settings.env = env(&[("TEAM", "db")]);
    let mut db = host("db", Some("team"));
    db.settings.env = env(&[("ROLE", "primary")]);
    let mut web = host("web", Some("team"));
    web.settings.forward_agent = Some(false);
    let mut inventory = Inventory::new(vec![root, team], vec![db, web]).unwrap();
    let me = user("me");
    let target = inventory.resolve(&hid("db"), &me).unwrap();
    assert!(target.session.forward_agent);
    assert_eq!(
        target
            .session
            .env
            .iter()
            .map(|v| (v.name(), v.value()))
            .collect::<Vec<_>>(),
        [("LANG", "C"), ("ROLE", "primary"), ("TEAM", "db")]
    );
    assert!(
        !inventory
            .resolve(&hid("web"), &me)
            .unwrap()
            .session
            .forward_agent
    );
    // A jump host is a separate connect: nothing here reaches it.
    let before = inventory.resolve(&hid("db"), &me).unwrap().session;
    inventory.remove_group(&gid("team")).unwrap();
    assert_eq!(inventory.resolve(&hid("db"), &me).unwrap().session, before);
}

#[test]
fn unsorted_or_repeated_variables_are_refused() {
    let mut db = host("db", None);
    db.settings.env = vec![
        EnvVar::parse("B", "1").unwrap(),
        EnvVar::parse("A", "1").unwrap(),
    ];
    assert!(Inventory::new(vec![], vec![db]).is_err());
}

#[test]
fn more_than_32_variables_in_all_are_refused() {
    let many = |prefix: &str| -> Vec<EnvVar> {
        env_list(
            (0..20)
                .map(|n| EnvVar::parse(&format!("{prefix}{n}"), "x").unwrap())
                .collect(),
        )
        .unwrap()
    };
    let mut team = group("team", None);
    team.settings.env = many("G");
    let mut db = host("db", Some("team"));
    db.settings.env = many("H");
    let mut inventory = Inventory::new(vec![team], vec![db]).unwrap();
    // Connecting would send 40 variables: refused, while the route still resolves.
    assert_eq!(
        inventory.session(&hid("db")),
        Err(HostsError::Env(EnvError::TooMany))
    );
    assert!(inventory.resolve_route(&hid("db"), &user("me")).is_ok());
    // Removing the group would put 40 on the host: refused, nothing changed.
    let before = inventory.clone();
    assert_eq!(
        inventory.remove_group(&gid("team")),
        Err(HostsError::Env(EnvError::TooMany))
    );
    assert_eq!(inventory, before);
}

#[test]
fn history_is_on_unless_the_nearest_level_turns_it_off() {
    let mut root = group("root", None);
    root.settings.history = Some(false);
    let mut team = group("team", Some("root"));
    team.settings.history = Some(true);
    let quiet = host("quiet", Some("root"));
    let loud = host("loud", Some("team"));
    let mut off = host("off", Some("team"));
    off.settings.history = Some(false);
    let free = host("free", None);
    let inventory = Inventory::new(vec![root, team], vec![quiet, loud, off, free]).unwrap();
    let records = |id: &str| inventory.records_history(&hid(id)).unwrap();
    assert!(!records("quiet"));
    assert!(records("loud"));
    assert!(!records("off"));
    assert!(records("free"));
}

#[test]
fn tmux_tabs_are_off_unless_the_nearest_level_turns_them_on() {
    let mut root = group("root", None);
    root.settings.tmux_tabs = Some(true);
    let on = host("on", Some("root"));
    let mut off = host("off", Some("root"));
    off.settings.tmux_tabs = Some(false);
    let free = host("free", None);
    let inventory = Inventory::new(vec![root], vec![on, off, free]).unwrap();
    let tabs = |id: &str| inventory.shows_tmux_tabs(&hid(id)).unwrap();
    assert!(tabs("on"));
    assert!(!tabs("off"));
    assert!(!tabs("free"));
}

#[test]
fn a_host_starts_with_at_most_8_snippets_each_once() {
    use crate::{MAX_STARTUP, SnippetId};
    let id = |n: usize| SnippetId::parse(&format!("s{n}")).unwrap();
    let mut inventory = Inventory::default();
    let mut db = host("db", None);
    db.startup = (0..MAX_STARTUP).map(id).collect();
    inventory.put_host(db.clone()).unwrap();
    db.startup.push(id(MAX_STARTUP));
    assert_eq!(inventory.put_host(db.clone()), Err(HostsError::Startup));
    db.startup = vec![id(1), id(1)];
    assert_eq!(inventory.put_host(db), Err(HostsError::Startup));
}

#[test]
fn the_nearest_encoding_set_wins_and_utf8_is_the_default() {
    use crate::Encoding;
    let mut inventory = Inventory::default();
    let mut group = Group {
        id: GroupId::parse("g").unwrap(),
        name: Label::parse("g").unwrap(),
        parent: None,
        settings: Settings::default(),
    };
    group.settings.encoding = Some(Encoding::ShiftJis);
    inventory.put_group(group).unwrap();
    let plain = host("plain", None);
    let mut inside = host("inside", Some("g"));
    let mut own = host("own", Some("g"));
    own.settings.encoding = Some(Encoding::Koi8R);
    inventory.put_host(plain).unwrap();
    inventory.put_host(inside.clone()).unwrap();
    inventory.put_host(own).unwrap();
    assert_eq!(encoding(&inventory, "plain"), Encoding::Utf8);
    assert_eq!(encoding(&inventory, "inside"), Encoding::ShiftJis);
    assert_eq!(encoding(&inventory, "own"), Encoding::Koi8R);
    inside.settings.encoding = Some(Encoding::Utf8);
    inventory.put_host(inside).unwrap();
    assert_eq!(
        encoding(&inventory, "inside"),
        Encoding::Utf8,
        "a host can set UTF-8 back"
    );
}

#[test]
fn encodings_parse_by_label_ignoring_case() {
    use crate::Encoding;
    for encoding in Encoding::ALL {
        assert_eq!(Encoding::parse(encoding.label()), Some(encoding));
        assert_eq!(
            Encoding::parse(&encoding.label().to_lowercase()),
            Some(encoding)
        );
    }
    assert_eq!(Encoding::parse("UTF-16"), None);
    assert_eq!(Encoding::parse(""), None);
}

fn encoding(inventory: &Inventory, id: &str) -> Encoding {
    inventory
        .session(&HostId::parse(id).unwrap())
        .unwrap()
        .encoding
}

#[test]
fn a_telnet_host_connects_to_its_address_on_23_unless_a_port_is_set() {
    use crate::{Protocol, TELNET_PORT};
    let mut inventory = Inventory::default();
    let mut router = host("router", None);
    router.protocol = Protocol::Telnet;
    router.settings.encoding = Some(Encoding::Windows1252);
    inventory.put_host(router.clone()).unwrap();
    let id = HostId::parse("router").unwrap();
    let target = inventory.telnet_target(&id).unwrap();
    assert_eq!(target.port, TELNET_PORT);
    assert_eq!(target.encoding, Encoding::Windows1252);
    assert_eq!(target.host, router.address);
    router.settings.port = Some(2323);
    inventory.put_host(router).unwrap();
    assert_eq!(inventory.telnet_target(&id).unwrap().port, 2323);
    // An SSH host has no Telnet target.
    inventory.put_host(host("db", None)).unwrap();
    assert!(
        inventory
            .telnet_target(&HostId::parse("db").unwrap())
            .is_err()
    );
}

#[test]
fn ssh_never_reaches_a_telnet_host_and_telnet_never_bypasses_a_route() {
    use crate::Protocol;
    let mut inventory = Inventory::default();
    let mut group = Group {
        id: GroupId::parse("lab").unwrap(),
        name: Label::parse("lab").unwrap(),
        parent: None,
        settings: Settings::default(),
    };
    group.settings.port = Some(22);
    inventory.put_group(group.clone()).unwrap();
    let mut switch = host("switch", Some("lab"));
    switch.protocol = Protocol::Telnet;
    inventory.put_host(switch).unwrap();
    let id = HostId::parse("switch").unwrap();
    let me = UserName::parse("me").unwrap();
    assert!(
        inventory.resolve(&id, &me).is_err(),
        "no SSH to a Telnet host"
    );
    // The group's port is an SSH port; Telnet keeps 23.
    assert_eq!(inventory.telnet_target(&id).unwrap().port, TELNET_PORT);
    group.settings.jumps = Some(vec![Hop::parse("bastion").unwrap()]);
    inventory.put_group(group).unwrap();
    assert!(
        inventory.telnet_target(&id).is_err(),
        "a jump host is not silently skipped"
    );
}

#[test]
fn a_host_joins_its_groups_tmux_session_unless_it_turns_it_off() {
    use crate::{Tmux, TmuxSession};
    let mut inventory = Inventory::default();
    let mut group = Group {
        id: GroupId::parse("ops").unwrap(),
        name: Label::parse("ops").unwrap(),
        parent: None,
        settings: Settings::default(),
    };
    group.settings.tmux = Some(Tmux::Join(TmuxSession::parse("work").unwrap()));
    inventory.put_group(group).unwrap();
    inventory.put_host(host("web", Some("ops"))).unwrap();
    let mut db = host("db", Some("ops"));
    db.settings.tmux = Some(Tmux::Off);
    inventory.put_host(db).unwrap();
    let tmux = |id: &str| inventory.session(&HostId::parse(id).unwrap()).unwrap().tmux;
    assert_eq!(
        tmux("web").unwrap().command(true),
        r#"exec "$SHELL" -lc 'exec tmux -u new-session -A -s work'"#
    );
    assert_eq!(
        tmux("web").unwrap().command(false),
        r#"exec "$SHELL" -lc 'exec tmux new-session -A -s work'"#
    );
    assert_eq!(
        tmux("web").unwrap().control_command(),
        r#"exec "$SHELL" -lc 'exec tmux -u -C new-session -A -s work'"#
    );
    assert_eq!(tmux("db"), None);
    let id = |id: &str| HostId::parse(id).unwrap();
    assert_eq!(
        inventory.tmux(&id("web")).unwrap().map(TmuxSession::as_str),
        Some("work")
    );
    assert_eq!(inventory.tmux(&id("db")).unwrap(), None);

    // A nested group can turn its parent's session off for all below it.
    let mut quiet = Group {
        id: GroupId::parse("quiet").unwrap(),
        name: Label::parse("quiet").unwrap(),
        parent: Some(GroupId::parse("ops").unwrap()),
        settings: Settings::default(),
    };
    quiet.settings.tmux = Some(Tmux::Off);
    inventory.put_group(quiet).unwrap();
    inventory.put_host(host("cache", Some("quiet"))).unwrap();
    assert_eq!(inventory.tmux(&id("cache")).unwrap(), None);
    assert_eq!(inventory.session(&id("cache")).unwrap().tmux, None);
    assert!(TmuxSession::parse("a;b").is_err());
    assert!(TmuxSession::parse("").is_err());
}

#[test]
fn a_mosh_host_signs_in_over_ssh_and_has_no_telnet_target() {
    use crate::Protocol;
    let mut inventory = Inventory::default();
    let mut db = host("db", None);
    db.protocol = Protocol::Mosh;
    inventory.put_host(db).unwrap();
    let id = HostId::parse("db").unwrap();
    let me = UserName::parse("me").unwrap();
    // The bootstrap, files, and forwards all use this.
    assert!(inventory.resolve_route(&id, &me).is_ok());
    assert!(inventory.telnet_target(&id).is_err());
    // A Mosh host does not join tmux: only an SSH terminal runs it.
    assert_eq!(inventory.tmux(&id).unwrap(), None);
}

fn sets(ids: &[&str]) -> Vec<TriggerSetId> {
    ids.iter()
        .map(|id| TriggerSetId::parse(id).unwrap())
        .collect()
}

#[test]
fn highlight_sets_add_up_from_the_host_through_every_group_nearest_first() {
    let mut root = group("root", None);
    root.settings.triggers = sets(&["logs", "base"]);
    let mut team = group("team", Some("root"));
    team.settings.triggers = sets(&["db", "logs"]);
    let mut db = host("db", Some("team"));
    db.settings.triggers = sets(&["mine"]);
    let mut inventory = Inventory::new(vec![root, team], vec![db, host("web", None)]).unwrap();
    assert_eq!(
        inventory.triggers(&hid("db")).unwrap(),
        sets(&["mine", "db", "logs", "base"])
    );
    assert_eq!(inventory.triggers(&hid("web")).unwrap(), vec![]);
    // A removed group's sets move to what it held, so nothing changes.
    inventory.remove_group(&gid("team")).unwrap();
    assert_eq!(
        inventory.triggers(&hid("db")).unwrap(),
        sets(&["mine", "db", "logs", "base"])
    );
}

#[test]
fn a_level_names_a_few_sets_each_once() {
    let mut db = host("db", None);
    db.settings.triggers = sets(&["a", "a"]);
    assert_eq!(Inventory::new(vec![], vec![db]), Err(HostsError::Triggers));
    let mut db = host("db", None);
    db.settings.triggers = sets(&["a", "b", "c", "d", "e", "f", "g", "h", "i"]);
    assert_eq!(Inventory::new(vec![], vec![db]), Err(HostsError::Triggers));
    // Removing a group would put more than the limit on its host: refused.
    let mut team = group("team", None);
    team.settings.triggers = sets(&["a", "b", "c", "d", "e"]);
    let mut db = host("db", Some("team"));
    db.settings.triggers = sets(&["f", "g", "h", "i"]);
    let mut inventory = Inventory::new(vec![team], vec![db]).unwrap();
    let before = inventory.clone();
    assert_eq!(
        inventory.remove_group(&gid("team")),
        Err(HostsError::Triggers)
    );
    assert_eq!(inventory, before);
}

fn parented(id: &str, parent: Option<&str>) -> Group {
    group(id, parent)
}

#[test]
fn two_moves_that_close_a_cycle_are_repaired_alike_in_any_order() {
    // Device A put g1 under g2 while device B put g2 under g1.
    let groups = vec![parented("g1", Some("g2")), parented("g2", Some("g1"))];
    let hosts = vec![host("h", Some("g2"))];
    let (one, repairs) = Inventory::repaired(groups.clone(), hosts.clone()).unwrap();
    let mut reversed = groups;
    reversed.reverse();
    let (two, _) = Inventory::repaired(reversed, hosts).unwrap();
    assert_eq!(one, two, "the same lists repair the same way");
    // The lowest id in the cycle loses its parent.
    assert_eq!(
        repairs,
        [Repair::GroupToRoot(GroupId::parse("g1").unwrap())]
    );
    assert_eq!(
        one.group(&GroupId::parse("g2").unwrap()).unwrap().parent,
        Some(GroupId::parse("g1").unwrap())
    );
}

#[test]
fn gone_parents_and_groups_move_to_the_root() {
    let (inventory, repairs) = Inventory::repaired(
        vec![parented("g1", Some("gone"))],
        vec![host("h", Some("deleted"))],
    )
    .unwrap();
    assert_eq!(
        inventory
            .group(&GroupId::parse("g1").unwrap())
            .unwrap()
            .parent,
        None
    );
    assert_eq!(inventory.hosts().next().unwrap().group, None);
    assert_eq!(repairs.len(), 2);
}

#[test]
fn a_chain_too_deep_is_cut_where_it_passes_the_limit() {
    // g0 <- g1 <- ... <- g19, each under the one before.
    let groups: Vec<Group> = (0..20)
        .map(|i| {
            let parent = (i > 0).then(|| format!("g{:02}", i - 1));
            parented(&format!("g{i:02}"), parent.as_deref())
        })
        .collect();
    let (inventory, repairs) = Inventory::repaired(groups, vec![]).unwrap();
    // g16, the 17th level, moves to the root; g17 to g19 stay under it.
    assert_eq!(repairs, [Repair::GroupToRoot(gid("g16"))]);
    assert_eq!(inventory.groups().count(), 20);
}

#[test]
fn a_merge_past_the_limits_is_refused_not_cut() {
    let hosts: Vec<Host> = (0..=MAX_HOSTS)
        .map(|i| host(&format!("h{i}"), None))
        .collect();
    assert_eq!(
        Inventory::repaired(vec![], hosts).err(),
        Some(HostsError::TooMany)
    );
}

#[test]
fn exposure_lists_every_level_and_ignores_names_and_tags() {
    let mut top = group("top", None);
    top.settings.route = Some(Route::ProxyCommand("nc %h %p".into()));
    let mut inner = group("inner", Some("top"));
    inner.settings.forward_agent = Some(true);
    let mut h = host("h", Some("inner"));
    h.settings.port = Some(2222);
    h.startup = vec![SnippetId::parse("s1").unwrap()];
    let inventory = Inventory::new(vec![top, inner], vec![h.clone()]).unwrap();
    let lines = inventory.exposure(&hid("h")).unwrap();
    let fields: Vec<_> = lines.iter().map(|l| (l.level, l.field)).collect();
    assert_eq!(
        fields,
        [
            (0, "address"),
            (0, "protocol"),
            (0, "startup"),
            (0, "port"),
            (1, "forward_agent"),
            (2, "route"),
        ]
    );
    assert!(lines[5].value.contains("nc %h %p"), "{:?}", lines[5]);
    assert_eq!(lines[5].place, "top");

    // A rename, a tag, or a move to an identical group changes nothing.
    let mut renamed = h.clone();
    renamed.label = Label::parse("Renamed").unwrap();
    renamed.set_tags(vec![Tag::parse("web").unwrap()]).unwrap();
    let mut other = inventory.clone();
    other.put_host(renamed).unwrap();
    let strip = |lines: Vec<Exposed>| {
        lines
            .into_iter()
            .map(|l| (l.level, l.field, l.value))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        strip(other.exposure(&hid("h")).unwrap()),
        strip(inventory.exposure(&hid("h")).unwrap())
    );
    // `prod` turns the guard on: it is listed.
    let mut tagged = h.clone();
    tagged.set_tags(vec![Tag::parse("prod").unwrap()]).unwrap();
    let mut prod = inventory.clone();
    prod.put_host(tagged).unwrap();
    let lines = prod.exposure(&hid("h")).unwrap();
    assert!(lines.iter().any(|l| l.field == "tag" && l.value == "prod"));
    assert!(matches!(
        inventory.exposure(&hid("gone")),
        Err(HostsError::NoSuchHost(_))
    ));
}

#[test]
fn an_origin_is_plain_ascii_of_a_bounded_length() {
    for good in [
        "aws-ec2:123456789012:eu-west-1:i-0abc",
        "aws-lightsail:arn:aws:lightsail:us-east-1:1:Instance/a-b",
        "do:12345",
        "azure:/subscriptions/x/resourceGroups/rg/providers/Microsoft.Compute/virtualMachines/vm1",
        "gcp:my-project:1234567890",
        "azure:/subscriptions/x/resourcegroups/rg(prod)/providers/microsoft.compute/virtualmachines/vm1",
    ] {
        assert_eq!(Origin::parse(good).unwrap().as_str(), good);
    }
    // An Azure id of a 90-character group and a 64-character name fits.
    let azure = format!(
        "azure:/subscriptions/{}/resourcegroups/{}/providers/microsoft.compute/virtualmachines/{}",
        "0".repeat(36),
        "g".repeat(90),
        "v".repeat(64)
    );
    assert!(Origin::parse(&azure).is_ok());
    let long = "a".repeat(MAX_ORIGIN + 1);
    for bad in ["", "a b", "x\ny", "é", "a;b", long.as_str()] {
        assert_eq!(Origin::parse(bad), Err(HostsError::Origin), "{bad}");
    }
}

#[test]
fn move_host_with_fallback_steps_up_and_down_against_current_order() {
    let make = |id, label| {
        Host::new(
            hid(id),
            Label::parse(label).unwrap(),
            HostName::parse("host.test").unwrap(),
        )
    };
    let mut inventory = Inventory::new(
        vec![],
        vec![
            make("alpha", "alpha"),
            make("anh", "Ánh"),
            make("zeta", "zeta"),
        ],
    )
    .unwrap();
    let fallback = [hid("alpha"), hid("anh"), hid("zeta")];

    assert!(!inventory.move_host_with_fallback(&hid("alpha"), HostMoveTarget::StepUp, &fallback));
    assert!(!inventory.move_host_with_fallback(&hid("zeta"), HostMoveTarget::StepDown, &fallback));
    assert!(inventory.move_host_with_fallback(&hid("anh"), HostMoveTarget::StepDown, &fallback));
    assert_eq!(
        inventory.host_order(),
        [hid("alpha"), hid("zeta"), hid("anh")]
    );
    assert!(inventory.move_host_with_fallback(&hid("anh"), HostMoveTarget::StepUp, &[]));
    assert_eq!(
        inventory.host_order(),
        [hid("alpha"), hid("anh"), hid("zeta")]
    );
}

/// Applies `change` to a copy of `inventory` and carries the revisions
/// on, as the host book does for every edit. Returns the hosts whose
/// revision changed.
fn carried(
    inventory: &mut Inventory,
    change: impl FnOnce(&mut Inventory),
) -> Result<Vec<HostId>, HostsError> {
    let before = inventory.clone();
    let mut next = inventory.clone();
    change(&mut next);
    let changed = next.carry_policy_revisions(&before)?;
    *inventory = next;
    Ok(changed)
}

fn revision(inventory: &Inventory, id: &str) -> u64 {
    let revision = inventory.policy_revision(&hid(id)).unwrap();
    assert_eq!(inventory.guard_policy(&hid(id)).unwrap().revision, revision);
    revision.get()
}

fn revisions_inventory() -> Inventory {
    Inventory::new(
        vec![
            group("root", None),
            group("team", Some("root")),
            group("ops", None),
        ],
        vec![
            host("db", Some("team")),
            host("web", Some("root")),
            host("lone", None),
        ],
    )
    .unwrap()
}

#[test]
fn a_policy_revision_changes_with_the_hosts_own_guard_and_prod_tag() {
    let mut inventory = revisions_inventory();
    assert_eq!(revision(&inventory, "db"), 1);
    // An edit that leaves the guard alone keeps the revision.
    let changed = carried(&mut inventory, |i| {
        let mut db = i.host(&hid("db")).unwrap().clone();
        db.address = HostName::parse("db2.example.com").unwrap();
        db.label = Label::parse("Database").unwrap();
        db.set_tags(vec![Tag::parse("eu").unwrap()]).unwrap();
        i.put_host(db).unwrap();
    })
    .unwrap();
    assert_eq!(changed, Vec::<HostId>::new());
    assert_eq!(revision(&inventory, "db"), 1);
    // Its own patterns.
    let changed = carried(&mut inventory, |i| {
        let mut db = i.host(&hid("db")).unwrap().clone();
        db.settings.guard = guard(None, &[], &["reboot*"]);
        i.put_host(db).unwrap();
    })
    .unwrap();
    assert_eq!(changed, [hid("db")]);
    assert_eq!(revision(&inventory, "db"), 2);
    assert_eq!(revision(&inventory, "web"), 1);
    // The `prod` tag, which turns the guard on and makes findings high impact.
    carried(&mut inventory, |i| {
        let mut db = i.host(&hid("db")).unwrap().clone();
        db.set_tags(vec![Tag::parse(PROD_TAG).unwrap()]).unwrap();
        i.put_host(db).unwrap();
    })
    .unwrap();
    assert_eq!(revision(&inventory, "db"), 3);
    // The same settings saved again change nothing.
    carried(&mut inventory, |i| {
        let db = i.host(&hid("db")).unwrap().clone();
        i.put_host(db).unwrap();
    })
    .unwrap();
    assert_eq!(revision(&inventory, "db"), 3);
}

#[test]
fn a_group_change_moves_the_revision_of_every_member_whose_policy_it_changes() {
    let mut inventory = revisions_inventory();
    // `team` is under `root`: a root pattern reaches db and web.
    let changed = carried(&mut inventory, |i| {
        let mut root = i.group(&gid("root")).unwrap().clone();
        root.settings.guard = guard(None, &["ls *"], &[]);
        i.put_group(root).unwrap();
    })
    .unwrap();
    assert_eq!(changed, [hid("db"), hid("web")]);
    assert_eq!(revision(&inventory, "lone"), 1);
    // A team pattern reaches db only.
    carried(&mut inventory, |i| {
        let mut team = i.group(&gid("team")).unwrap().clone();
        team.settings.guard = guard(Some(true), &[], &[]);
        i.put_group(team).unwrap();
    })
    .unwrap();
    assert_eq!(
        (revision(&inventory, "db"), revision(&inventory, "web")),
        (3, 2)
    );
    // Renaming a group changes no policy.
    let changed = carried(&mut inventory, |i| {
        let mut team = i.group(&gid("team")).unwrap().clone();
        team.name = Label::parse("Team").unwrap();
        i.put_group(team).unwrap();
    })
    .unwrap();
    assert_eq!(changed, Vec::<HostId>::new());
    // Moving a host into a group with other patterns changes its policy.
    carried(&mut inventory, |i| {
        let mut lone = i.host(&hid("lone")).unwrap().clone();
        lone.group = Some(gid("root"));
        i.put_host(lone).unwrap();
    })
    .unwrap();
    assert_eq!(revision(&inventory, "lone"), 2);
    // Moving it into an empty group, with an empty parent, changes it back.
    carried(&mut inventory, |i| {
        let mut lone = i.host(&hid("lone")).unwrap().clone();
        lone.group = Some(gid("ops"));
        i.put_host(lone).unwrap();
    })
    .unwrap();
    assert_eq!(revision(&inventory, "lone"), 3);
    // Moving a whole group changes its members' policies.
    carried(&mut inventory, |i| {
        let mut team = i.group(&gid("team")).unwrap().clone();
        team.parent = Some(gid("ops"));
        i.put_group(team).unwrap();
    })
    .unwrap();
    assert_eq!(revision(&inventory, "db"), 4);
    // Removing a group hands its patterns to its members: no change.
    let changed = carried(&mut inventory, |i| {
        i.remove_group(&gid("team")).unwrap();
    })
    .unwrap();
    assert_eq!(changed, Vec::<HostId>::new());
    assert_eq!(revision(&inventory, "db"), 4);
}

#[test]
fn a_new_host_starts_above_every_revision_handed_out() {
    let mut inventory = revisions_inventory();
    assert_eq!(inventory.policy_high_water(), Some(PolicyRevision::FIRST));
    carried(&mut inventory, |i| {
        let mut db = i.host(&hid("db")).unwrap().clone();
        db.settings.guard = guard(Some(true), &[], &[]);
        i.put_host(db).unwrap();
        i.put_host(host("new", Some("team"))).unwrap();
    })
    .unwrap();
    assert_eq!(revision(&inventory, "db"), 2);
    // The high water before the change was 1.
    assert_eq!(revision(&inventory, "new"), 2);
    assert_eq!(inventory.policy_high_water(), PolicyRevision::new(2));
    carried(&mut inventory, |i| {
        i.remove_host(&hid("db")).unwrap();
    })
    .unwrap();
    assert!(inventory.policy_revision(&hid("db")).is_err());
    // The removed host's revision stays in the high water.
    assert_eq!(inventory.policy_high_water(), PolicyRevision::new(2));
    // A list rebuilt without revisions, as sync merges one, keeps them.
    carried(&mut inventory, |i| {
        let mut web = i.host(&hid("web")).unwrap().clone();
        web.settings.guard = guard(None, &[], &["halt"]);
        i.put_host(web).unwrap();
    })
    .unwrap();
    let before = inventory.clone();
    let mut merged = Inventory::new(
        before.groups().cloned().collect(),
        before.hosts().cloned().collect(),
    )
    .unwrap();
    assert_eq!(revision(&merged, "web"), 1);
    assert!(
        merged
            .carry_policy_revisions(&before)
            .unwrap()
            .contains(&hid("web"))
    );
    assert_eq!(merged, before);
}

#[test]
fn a_new_host_past_the_last_revision_fails_the_change() {
    let mut inventory = revisions_inventory();
    inventory.raise_high_water(PolicyRevision::MAX);
    let before = inventory.clone();
    let result = carried(&mut inventory, |i| {
        i.put_host(host("new", None)).unwrap();
    });
    assert_eq!(result, Err(HostsError::PolicyRevisions(hid("new"))));
    assert_eq!(inventory, before);
}

/// A host removed and added again under the same id must not repeat a
/// revision it had: an approval bound to that revision would then hold
/// for the new host's policy.
#[test]
fn a_host_removed_and_added_again_takes_a_revision_above_its_old_ones() {
    let mut inventory = revisions_inventory();
    for _ in 0..3 {
        carried(&mut inventory, |i| {
            let mut db = i.host(&hid("db")).unwrap().clone();
            let flip = db.settings.guard.enabled != Some(true);
            db.settings.guard = guard(Some(flip), &[], &[]);
            i.put_host(db).unwrap();
        })
        .unwrap();
    }
    let old = revision(&inventory, "db");
    assert_eq!(old, 4);
    let db = inventory.host(&hid("db")).unwrap().clone();
    carried(&mut inventory, |i| {
        i.remove_host(&hid("db")).unwrap();
    })
    .unwrap();
    // A list rebuilt without revisions in between, as a sync merge.
    carried(&mut inventory, |i| {
        *i = Inventory::new(i.groups().cloned().collect(), i.hosts().cloned().collect()).unwrap();
    })
    .unwrap();
    carried(&mut inventory, |i| i.put_host(db.clone()).unwrap()).unwrap();
    assert!(revision(&inventory, "db") > old, "{inventory:?}");
    // Removed and added in one change, the host keeps its revision: the
    // change does not show it was ever gone.
    let kept = revision(&inventory, "db");
    carried(&mut inventory, |i| {
        let db = i.remove_host(&hid("db")).unwrap();
        i.put_host(db).unwrap();
    })
    .unwrap();
    assert_eq!(revision(&inventory, "db"), kept);
    carried(&mut inventory, |i| {
        let mut db = i.host(&hid("db")).unwrap().clone();
        db.settings.guard = guard(Some(true), &["ls"], &[]);
        i.put_host(db).unwrap();
    })
    .unwrap();
    let kept = revision(&inventory, "db");
    // A list rebuilt without the host, as a sync merge drops one, keeps
    // its revision handed out too.
    let before = inventory.clone();
    let mut merged = Inventory::new(
        inventory.groups().cloned().collect(),
        inventory
            .hosts()
            .filter(|h| h.id != hid("db"))
            .cloned()
            .collect(),
    )
    .unwrap();
    merged.carry_policy_revisions(&before).unwrap();
    let mut back = merged.clone();
    back.put_host(db).unwrap();
    back.carry_policy_revisions(&merged).unwrap();
    assert!(revision(&back, "db") > kept, "{back:?}");
}

#[test]
fn a_policy_revision_never_wraps_or_repeats() {
    let mut inventory = revisions_inventory();
    inventory
        .set_policy_revision(&hid("db"), PolicyRevision::MAX)
        .unwrap();
    // An unrelated edit at the last revision still saves.
    carried(&mut inventory, |i| {
        let mut db = i.host(&hid("db")).unwrap().clone();
        db.label = Label::parse("Last").unwrap();
        i.put_host(db).unwrap();
    })
    .unwrap();
    // A policy change past it fails as a whole, with nothing applied.
    let before = inventory.clone();
    let result = carried(&mut inventory, |i| {
        let mut db = i.host(&hid("db")).unwrap().clone();
        db.settings.guard = guard(Some(true), &[], &[]);
        i.put_host(db).unwrap();
    });
    assert_eq!(result, Err(HostsError::PolicyRevisions(hid("db"))));
    assert_eq!(inventory, before);
    assert_eq!(
        inventory.policy_revision(&hid("db")).unwrap(),
        PolicyRevision::MAX
    );
    assert!(
        inventory
            .set_policy_revision(&hid("nope"), PolicyRevision::FIRST)
            .is_err()
    );
}

#[test]
fn same_lists_ignores_policy_revisions_and_nothing_else() {
    let plain = revisions_inventory();
    let mut moved = plain.clone();
    moved
        .set_policy_revision(&hid("db"), PolicyRevision::new(5).unwrap())
        .unwrap();
    moved.raise_high_water(PolicyRevision::new(9).unwrap());
    assert_ne!(moved, plain, "equality still sees the revision");
    assert!(moved.same_lists(&plain));
    let mut reordered = plain.clone();
    assert!(reordered.move_host(&hid("web"), &HostMoveTarget::AfterLocal));
    assert!(!reordered.same_lists(&plain));
    let mut edited = plain.clone();
    edited.put_host(host("new", None)).unwrap();
    assert!(!edited.same_lists(&plain));
}

/// A group pattern a host already holds changes no merged policy; one it
/// does not hold changes it; with the host's own patterns edited in the
/// same change, the merged lists decide.
#[test]
fn a_group_pattern_moves_only_the_hosts_it_changes() {
    let mut inventory = revisions_inventory();
    carried(&mut inventory, |i| {
        let mut db = i.host(&hid("db")).unwrap().clone();
        db.settings.guard = guard(None, &[], &["halt"]);
        i.put_host(db).unwrap();
    })
    .unwrap();
    assert_eq!(revision(&inventory, "db"), 2);
    let root = |i: &mut Inventory, deny: &[&str]| {
        let mut g = i.group(&gid("root")).unwrap().clone();
        g.settings.guard = guard(None, &[], deny);
        i.put_group(g).unwrap();
    };
    let changed = carried(&mut inventory, |i| root(i, &["halt"])).unwrap();
    assert_eq!(changed, [hid("web")]);
    let changed = carried(&mut inventory, |i| root(i, &["halt", "reboot"])).unwrap();
    assert_eq!(changed, [hid("db"), hid("web")]);
    // db drops "halt" from its own list as root keeps it: the same policy.
    let changed = carried(&mut inventory, |i| {
        let mut db = i.host(&hid("db")).unwrap().clone();
        db.settings.guard = guard(None, &[], &[]);
        i.put_host(db).unwrap();
    })
    .unwrap();
    assert!(changed.is_empty(), "{changed:?}");
    // Turning the guard on at the root moves every host it reaches.
    let changed = carried(&mut inventory, |i| {
        let mut g = i.group(&gid("root")).unwrap().clone();
        g.settings.guard = guard(Some(true), &[], &["halt", "reboot"]);
        i.put_group(g).unwrap();
    })
    .unwrap();
    assert_eq!(changed, [hid("db"), hid("web")]);
}

/// The largest list a carry may face: [`MAX_HOSTS`] hosts under a chain
/// of [`MAX_GROUP_DEPTH`] groups, every host holding [`MAX_PATTERNS`]
/// allow and deny patterns and every group one fewer, so the root has
/// room for one more.
fn largest_inventory() -> Inventory {
    use crate::guard::MAX_PATTERNS;
    let level = |name: &str, count: usize| {
        let list = |kind: &str| -> Vec<String> {
            (0..count).map(|i| format!("{name}-{kind}-{i} *")).collect()
        };
        let patterns = |kind: &str| -> Vec<Pattern> {
            list(kind)
                .iter()
                .map(|p| Pattern::parse(p).unwrap())
                .collect()
        };
        GuardSettings::new(None, patterns("allow"), patterns("deny")).unwrap()
    };
    let groups = (0..MAX_GROUP_DEPTH)
        .map(|d| {
            let parent = (d > 0).then(|| format!("g{}", d - 1));
            let mut g = group(&format!("g{d}"), parent.as_deref());
            g.settings.guard = level(&format!("g{d}"), MAX_PATTERNS - 1);
            g
        })
        .collect();
    let leaf = format!("g{}", MAX_GROUP_DEPTH - 1);
    let hosts = (0..MAX_HOSTS)
        .map(|i| {
            let mut h = host(&format!("h{i}"), Some(&leaf));
            h.settings.guard = level(&format!("h{i}"), MAX_PATTERNS);
            h
        })
        .collect();
    Inventory::new(groups, hosts).unwrap()
}

/// Two root edits on the largest list: one adds a deny pattern another
/// level already holds, so every merged policy stays as it was and each
/// must be compared in full; the other adds a new one and moves every
/// host on. Each carry stays within the bound `docs/prod-guard.md`
/// gives. Run with
///
/// ```text
/// cargo test --release -p tauminus-domain --lib a_root_edit_on_the_largest
/// ```
#[test]
#[cfg_attr(debug_assertions, ignore = "times a release build")]
fn a_root_edit_on_the_largest_list_carries_within_the_bound() {
    const BOUND: std::time::Duration = std::time::Duration::from_millis(100);
    let before = largest_inventory();
    for (added, moved) in [("g15-deny-0 *", 0), ("other *", MAX_HOSTS)] {
        let mut edited = before.clone();
        let mut root = edited.group(&gid("g0")).unwrap().clone();
        let mut deny = root.settings.guard.deny().to_vec();
        deny.push(Pattern::parse(added).unwrap());
        let allow = root.settings.guard.allow().to_vec();
        root.settings.guard = GuardSettings::new(None, allow, deny).unwrap();
        edited.put_group(root).unwrap();
        let mut took = std::time::Duration::MAX;
        for _ in 0..3 {
            let mut next = edited.clone();
            let started = std::time::Instant::now();
            let changed = next.carry_policy_revisions(&before).unwrap();
            took = took.min(started.elapsed());
            assert_eq!(changed.len(), moved, "{added}");
        }
        assert!(took < BOUND, "{added}: {took:?}");
    }
}
