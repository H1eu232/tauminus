// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The production locator and journal source of the saved hosts, over the fake
//! connection of `helper_host`: a host with a helper in its place, with none,
//! and with one that is not this app's.

use tauminus_domain::HostRef;
use tauminus_domain::agent_journal::{HELPER_PROTOCOL, HELPER_VERSION, Position};

use super::*;
use crate::helper_host::{HelperHosts, helper_hosts};
use crate::ports::{AgentEventSource, EntryKind, HelperLocator, TerminalEvent};

fn reference(hosts: &HelperHosts) -> HostRef {
    HostRef::Saved(hosts.id.clone())
}

fn version_runs(hosts: &HelperHosts) -> usize {
    hosts.host.record(|state| {
        state
            .execs
            .iter()
            .filter(|command| command.contains("tauminus-guard") && command.contains("version"))
            .count()
    })
}

/// A helper in its place that prints this app's version and protocol is
/// verified, and its absolute path is the answer. It is run once, as `version`,
/// and a second ask reads the verdict kept for the connection.
#[tokio::test]
async fn a_helper_in_its_place_with_this_apps_version_is_verified_once() {
    let hosts = helper_hosts("web").await;
    hosts.host.install_helper();
    let host = reference(&hosts);
    let path = HelperLocator::path(&*hosts.hosts, &host).await;
    assert_eq!(path, Some(hosts.host.helper_path()));
    assert!(
        path.unwrap()
            .starts_with("/home/dev/.local/share/tauminus/guard/")
    );
    assert_eq!(version_runs(&hosts), 1);
    assert_eq!(
        HelperLocator::path(&*hosts.hosts, &host).await,
        Some(hosts.host.helper_path())
    );
    assert_eq!(version_runs(&hosts), 1, "the verdict was kept");
}

/// With no helper nothing is run on the host and the answer is none; a host
/// that is not connected has none either.
#[tokio::test]
async fn a_host_with_no_helper_has_none_and_nothing_of_the_helper_is_run() {
    let hosts = helper_hosts("web").await;
    let host = reference(&hosts);
    assert_eq!(HelperLocator::path(&*hosts.hosts, &host).await, None);
    assert_eq!(version_runs(&hosts), 0);
    // Not a saved host of this adapter: no link, no helper.
    let other = HostRef::Saved(HostId::parse("elsewhere").unwrap());
    assert_eq!(HelperLocator::path(&*hosts.hosts, &other).await, None);
}

/// A helper that is not this app's is no helper: another version, another
/// protocol, extra output, a failed run.
#[tokio::test]
async fn a_helper_of_another_version_or_protocol_is_not_used() {
    for line in [
        format!("tauminus-guard 9.9.9 protocol {HELPER_PROTOCOL}\n"),
        format!(
            "tauminus-guard {HELPER_VERSION} protocol {}\n",
            HELPER_PROTOCOL + 1
        ),
        format!("tauminus-guard {HELPER_VERSION} protocol {HELPER_PROTOCOL}\nmore\n"),
        format!("tauminus-guard {HELPER_VERSION} protocol {HELPER_PROTOCOL}"),
        format!("not-the-helper {HELPER_VERSION} protocol {HELPER_PROTOCOL}\n"),
        String::new(),
    ] {
        let hosts = helper_hosts("web").await;
        hosts.host.install_helper();
        hosts.host.say_version(&line);
        let host = reference(&hosts);
        assert_eq!(
            HelperLocator::path(&*hosts.hosts, &host).await,
            None,
            "{line:?}"
        );
        // It was run to be asked, as `version` and nothing else.
        assert_eq!(version_runs(&hosts), 1, "{line:?}");
    }
    // A helper that exits with a failure.
    let hosts = helper_hosts("web").await;
    hosts.host.install_helper();
    hosts.host.say_version(&format!(
        "tauminus-guard {HELPER_VERSION} protocol {HELPER_PROTOCOL}\n"
    ));
    hosts.host.record(|_| ());
    hosts.host.set_version_status(1);
    assert_eq!(
        HelperLocator::path(&*hosts.hosts, &reference(&hosts)).await,
        None
    );
}

/// A file that is not the helper of this account is never run, not even to
/// ask its version: another owner, a group or other write bit, no execute bit,
/// not a regular file, empty.
#[tokio::test]
async fn a_file_that_is_not_a_trusted_helper_is_never_run() {
    type Change = Box<dyn Fn(&mut RemoteMetadata)>;
    let cases: [(&str, Change); 6] = [
        ("another owner", Box::new(|m| m.owner = Some(0))),
        ("group writable", Box::new(|m| m.mode = Some(0o775))),
        ("other writable", Box::new(|m| m.mode = Some(0o757))),
        ("not executable", Box::new(|m| m.mode = Some(0o644))),
        ("a link", Box::new(|m| m.kind = EntryKind::Link)),
        ("empty", Box::new(|m| m.len = Some(0))),
    ];
    for (name, change) in cases {
        let hosts = helper_hosts("web").await;
        hosts.host.install_helper();
        hosts.host.change_file(change);
        assert_eq!(
            HelperLocator::path(&*hosts.hosts, &reference(&hosts)).await,
            None,
            "{name}"
        );
        assert_eq!(version_runs(&hosts), 0, "{name}: it was run");
    }
}

/// A folder on the way to the helper that another party could change makes the
/// helper no helper, and it is never run: a link, a group or other write bit,
/// another owner, or a folder that is not there.
#[tokio::test]
async fn a_folder_on_the_way_that_others_could_change_leaves_no_helper() {
    type Change = Box<dyn Fn(&mut RemoteMetadata)>;
    let cases: [(&str, Change); 6] = [
        ("a link", Box::new(|m| m.kind = EntryKind::Link)),
        ("group writable", Box::new(|m| m.mode = Some(0o040_775))),
        ("other writable", Box::new(|m| m.mode = Some(0o040_757))),
        ("another owner", Box::new(|m| m.owner = Some(0))),
        ("a file", Box::new(|m| m.kind = EntryKind::File)),
        ("no mode", Box::new(|m| m.mode = None)),
    ];
    let probe = helper_hosts("web").await;
    let folders = probe.host.helper_folders();
    assert_eq!(folders.len(), 6);
    for (n, folder) in folders.iter().enumerate() {
        for (name, change) in &cases {
            let hosts = helper_hosts("web").await;
            hosts.host.install_helper();
            hosts.host.change_path(folder, change);
            assert_eq!(
                HelperLocator::path(&*hosts.hosts, &reference(&hosts)).await,
                None,
                "{name} at {n}: {folder}"
            );
            assert_eq!(version_runs(&hosts), 0, "{name} at {n}: it was run");
        }
    }
    // A folder that is missing.
    let hosts = helper_hosts("web").await;
    hosts.host.install_helper();
    hosts.host.remove_path(&hosts.host.helper_folders()[3]);
    assert_eq!(
        HelperLocator::path(&*hosts.hosts, &reference(&hosts)).await,
        None
    );
    assert_eq!(version_runs(&hosts), 0);
}

/// A file replaced by one of the same size and mode, only with another
/// modification time, is not the file that was verified: it is not run, and the
/// verdict is forgotten. A file with no modification time cannot be told apart
/// and is not used.
#[tokio::test]
async fn a_replaced_file_with_the_same_size_and_mode_is_not_run() {
    let hosts = helper_hosts("web").await;
    hosts.host.install_helper();
    let host = reference(&hosts);
    assert!(HelperLocator::path(&*hosts.hosts, &host).await.is_some());
    hosts.host.change_file(|m| m.mtime = m.mtime.map(|t| t + 1));
    let _feed = hosts.host.next_journal();
    let replaced = AgentEventSource::open(&*hosts.hosts, &host, None).await;
    assert!(
        matches!(replaced, Err(EventSourceError::Refused(_))),
        "{:?}",
        replaced.err()
    );
    assert!(
        hosts.host.record(|s| s.journals.is_empty()),
        "it was not run"
    );
    // Looked at again, it is a helper of this version: the new file is verified
    // as a whole, with its own modification time.
    assert_eq!(
        HelperLocator::path(&*hosts.hosts, &host).await,
        Some(hosts.host.helper_path())
    );
    assert_eq!(version_runs(&hosts), 2);

    let hosts = helper_hosts("web").await;
    hosts.host.install_helper();
    hosts.host.change_file(|m| m.mtime = None);
    assert_eq!(
        HelperLocator::path(&*hosts.hosts, &reference(&hosts)).await,
        None
    );
    assert_eq!(version_runs(&hosts), 0);
}

/// A helper found is trusted for 30 s and no longer: past it the planning of a
/// hook looks at the folders and the file again, and one that became unfit is no
/// helper any more, though the connection is the same. One that is the same costs
/// no second run of `version`.
#[tokio::test(start_paused = true)]
async fn a_verdict_is_looked_at_again_after_its_time_and_not_trusted_for_the_connection() {
    let hosts = helper_hosts("web").await;
    hosts.host.install_helper();
    let host = reference(&hosts);
    assert!(HelperLocator::path(&*hosts.hosts, &host).await.is_some());
    assert_eq!(version_runs(&hosts), 1);

    // Within 30 s a change is not seen: this is the window.
    tokio::time::advance(Duration::from_secs(29)).await;
    hosts.host.change_file(|m| m.mode = Some(0o100_775));
    assert!(HelperLocator::path(&*hosts.hosts, &host).await.is_some());
    // Past it the file is looked at again, and it is no longer fit.
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(HelperLocator::path(&*hosts.hosts, &host).await, None);
    assert_eq!(version_runs(&hosts), 1, "an unfit file is not run");

    // A helper that is the same after the time is kept without another run.
    let hosts = helper_hosts("web").await;
    hosts.host.install_helper();
    let host = reference(&hosts);
    assert!(HelperLocator::path(&*hosts.hosts, &host).await.is_some());
    tokio::time::advance(Duration::from_secs(31)).await;
    assert!(HelperLocator::path(&*hosts.hosts, &host).await.is_some());
    assert_eq!(version_runs(&hosts), 1);
}

/// A home folder that is not a plain path (a space, a quote) leaves no path
/// that can be run without quoting: no helper, and nothing run.
#[tokio::test]
async fn a_home_that_is_not_a_plain_path_has_no_helper() {
    // A space, a quote, and an `=`, which GNU `env` reads as an assignment and
    // so runs the next word from the `PATH` (`env /home/a=b/... version`).
    for home in ["/home/dev name", "/home/it's", "/home/a=b", "/home/$HOME"] {
        let hosts = helper_hosts("web").await;
        hosts.host.set_home(home);
        hosts.host.install_helper();
        assert_eq!(
            HelperLocator::path(&*hosts.hosts, &reference(&hosts)).await,
            None,
            "{home}"
        );
        assert_eq!(version_runs(&hosts), 0, "{home}");
        let none = AgentEventSource::open(&*hosts.hosts, &reference(&hosts), None).await;
        assert!(matches!(none, Err(EventSourceError::Refused(_))), "{home}");
        assert!(hosts.host.record(|s| s.journals.is_empty()), "{home}");
    }
}

/// Two asks at once for one host make one probe: the second waits and reads
/// the verdict. A "none" holds for a while and is asked again after it, since
/// an install may have happened.
#[tokio::test(start_paused = true)]
async fn one_probe_runs_for_a_host_at_a_time_and_a_none_is_asked_again_later() {
    let hosts = helper_hosts("web").await;
    hosts.host.install_helper();
    let host = reference(&hosts);
    let (a, b) = tokio::join!(
        HelperLocator::path(&*hosts.hosts, &host),
        HelperLocator::path(&*hosts.hosts, &host)
    );
    assert_eq!(a, b);
    assert!(a.is_some());
    assert_eq!(version_runs(&hosts), 1, "one probe");

    let hosts = helper_hosts("web").await;
    let host = reference(&hosts);
    assert_eq!(HelperLocator::path(&*hosts.hosts, &host).await, None);
    hosts.host.install_helper();
    assert_eq!(
        HelperLocator::path(&*hosts.hosts, &host).await,
        None,
        "the none still holds"
    );
    tokio::time::advance(NO_HELPER_TTL + Duration::from_secs(1)).await;
    assert_eq!(
        HelperLocator::path(&*hosts.hosts, &host).await,
        Some(hosts.host.helper_path())
    );
}

/// A host with no helper is probed less and less often: after each "none" in a
/// row the wait doubles, from 1 minute to 10, and does not reach the host in
/// between.
#[tokio::test(start_paused = true)]
async fn a_host_with_no_helper_is_probed_at_growing_intervals_up_to_ten_minutes() {
    let hosts = helper_hosts("web").await;
    let host = reference(&hosts);
    let probes = |hosts: &HelperHosts| hosts.host.record(|s| s.env_reads);
    assert_eq!(HelperLocator::path(&*hosts.hosts, &host).await, None);
    assert_eq!(probes(&hosts), 1);
    let mut expected = 1;
    for wait in [60_u64, 120, 240, 480, 600, 600, 600] {
        tokio::time::advance(Duration::from_secs(wait - 1)).await;
        assert_eq!(HelperLocator::path(&*hosts.hosts, &host).await, None);
        assert_eq!(probes(&hosts), expected, "not yet after {wait} s");
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(HelperLocator::path(&*hosts.hosts, &host).await, None);
        expected += 1;
        assert_eq!(probes(&hosts), expected, "asked again after {wait} s");
    }
    // A helper that was installed meanwhile is found at the next ask, and the
    // wait starts again from a minute after it is gone.
    hosts.host.install_helper();
    tokio::time::advance(Duration::from_secs(601)).await;
    assert_eq!(
        HelperLocator::path(&*hosts.hosts, &host).await,
        Some(hosts.host.helper_path())
    );
}

/// The journal is streamed from the verified helper with the stored position,
/// one stream per host, and it stops the helper when it is dropped.
#[tokio::test]
async fn the_journal_is_streamed_from_the_verified_helper_with_the_stored_position() {
    let hosts = helper_hosts("web").await;
    hosts.host.install_helper();
    let host = reference(&hosts);
    let path = hosts.host.helper_path();
    let feed = hosts.host.next_journal();
    let mut stream = AgentEventSource::open(&*hosts.hosts, &host, None)
        .await
        .unwrap();
    feed.send(TerminalEvent::Output(
        b"{\"start\":\"continue\"}\n".to_vec(),
    ))
    .await
    .unwrap();
    assert_eq!(
        stream.next().await.unwrap().as_deref(),
        Some(&b"{\"start\":\"continue\"}\n"[..])
    );
    // One stream per host: another open is refused while this one lives.
    let again = AgentEventSource::open(&*hosts.hosts, &host, None).await;
    assert!(
        matches!(again, Err(EventSourceError::Busy)),
        "{:?}",
        again.err()
    );
    // It ends with the link or the helper, and a reader asks again.
    feed.send(TerminalEvent::Lost).await.unwrap();
    assert!(stream.next().await.unwrap().is_none());
    drop(stream);
    assert_eq!(
        hosts.host.record(|s| s.terminated),
        1,
        "the helper was asked to stop"
    );

    // From the position the reader stored.
    let feed = hosts.host.next_journal();
    let mut stream = AgentEventSource::open(
        &*hosts.hosts,
        &host,
        Some(Position {
            generation: 3,
            offset: 99,
        }),
    )
    .await
    .unwrap();
    feed.send(TerminalEvent::Exited { code: Some(2) })
        .await
        .unwrap();
    assert!(matches!(
        stream.next().await,
        Err(EventSourceError::Failed(_))
    ));
    let commands = hosts.host.record(|s| s.journals.clone());
    assert_eq!(commands.len(), 2);
    assert!(commands[0].contains(&path) && commands[0].contains("journal"));
    assert!(!commands[0].contains("--generation"), "{}", commands[0]);
    assert!(
        commands[1].contains("'--generation' '3' '--offset' '99'"),
        "{}",
        commands[1]
    );
    // Only the verified path was ever run.
    for command in hosts
        .host
        .record(|s| s.execs.clone())
        .into_iter()
        .chain(commands)
    {
        if command.contains("tauminus-guard") {
            assert!(command.contains(&path), "{command}");
        }
    }
}

/// No stream without a verified helper: the answer says why, nothing is opened,
/// and a file that changed since it was verified is not run.
#[tokio::test]
async fn no_journal_is_opened_without_a_verified_helper_or_after_it_changed() {
    let hosts = helper_hosts("web").await;
    let host = reference(&hosts);
    let none = AgentEventSource::open(&*hosts.hosts, &host, None).await;
    assert!(
        matches!(none, Err(EventSourceError::Refused(_))),
        "{:?}",
        none.err()
    );
    assert!(hosts.host.record(|s| s.journals.is_empty()));

    let hosts = helper_hosts("web").await;
    hosts.host.install_helper();
    let host = reference(&hosts);
    assert!(HelperLocator::path(&*hosts.hosts, &host).await.is_some());
    // The file is made group-writable after it was verified.
    hosts.host.change_file(|m| m.mode = Some(0o775));
    let _feed = hosts.host.next_journal();
    let changed = AgentEventSource::open(&*hosts.hosts, &host, None).await;
    assert!(
        matches!(changed, Err(EventSourceError::Refused(_))),
        "{:?}",
        changed.err()
    );
    assert!(
        hosts.host.record(|s| s.journals.is_empty()),
        "it was not run"
    );
    // The verdict was forgotten: the next ask looks again and finds it unfit.
    assert_eq!(HelperLocator::path(&*hosts.hosts, &host).await, None);
}

/// The stream ends when the host is disabled, and an open for a host that is
/// not connected is refused as such.
#[tokio::test]
async fn the_journal_stream_ends_when_the_host_is_disabled() {
    let hosts = helper_hosts("web").await;
    hosts.host.install_helper();
    let host = reference(&hosts);
    let _feed = hosts.host.next_journal();
    let mut stream = AgentEventSource::open(&*hosts.hosts, &host, None)
        .await
        .unwrap();
    hosts.hosts.connections.set_disabled(&hosts.id, true);
    assert!(matches!(
        stream.next().await,
        Err(EventSourceError::Failed(_))
    ));
    drop(stream);
    let refused = AgentEventSource::open(&*hosts.hosts, &host, None).await;
    assert!(
        matches!(refused, Err(EventSourceError::NotConnected)),
        "{:?}",
        refused.err()
    );
}
