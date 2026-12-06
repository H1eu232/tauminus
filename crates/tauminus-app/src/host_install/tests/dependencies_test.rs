// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::host_install::dependencies::{DependencyAction, DependencyStatus, dependencies};
use crate::inventory::{
    Reason, RuntimeFact, RuntimeState, ScanFacts, SessionRecord, SessionScanner,
};
use tauminus_domain::{DiscoveredSession, RuntimeId, RuntimeInstance, RuntimeKind, SessionKey};

pub(super) struct Scanner;
impl SessionScanner for Scanner {
    fn argv(&self, family: OsFamily) -> Option<Vec<String>> {
        Some(crate::preflight::probe_argv(family, "os", None))
    }

    fn parse(&self, host: &HostRef, family: OsFamily, _: &ExecOutput) -> Result<ScanFacts, Reason> {
        let sessions = ["build", "review"]
            .into_iter()
            .enumerate()
            .map(|(index, name)| SessionRecord {
                session: DiscoveredSession {
                    key: SessionKey::new(
                        host.clone(),
                        RuntimeInstance::tmux(921, 11),
                        RuntimeId::parse(&format!("${index}")).unwrap(),
                    ),
                    name: name.into(),
                    os: family,
                    home: None,
                    windows: vec![],
                },
                witness: 12,
                attached: 1,
                panes: vec![],
                space: None,
                metadata_unavailable: false,
            })
            .collect();
        Ok(ScanFacts {
            sessions,
            skipped: 0,
            runtimes: vec![RuntimeFact {
                kind: RuntimeKind::Tmux,
                state: RuntimeState::Running,
                version: Some("3.4".into()),
                observed_ms: None,
                session_list_complete: None,
            }],
        })
    }
}

fn facts(installed: &str, candidate: &str, relation: &str) -> String {
    format!(
        "{FACTS_APT_USER}tmux\t/usr/bin/tmux\towned\ncandidate\t{candidate}\t\npackage\t{installed}\t{relation}\n"
    )
}

#[tokio::test]
async fn update_requires_review_of_live_sessions_and_verifies_the_exact_package() {
    for installed_afterwards in [false, true] {
        let r = rig(&facts("3.4-1", "3.4-2", "newer"));
        r.host.set_runtimes(Ok(TMUX_34));
        let inventory = r.installs.check_dependencies(&r.web).await.unwrap();
        let rows = dependencies(&inventory);
        assert_eq!(rows[0].action, Some(DependencyAction::Update));
        assert_eq!(rows[0].available_version.as_deref(), Some("3.4-2"));
        let plan = r
            .installs
            .update_plan(&r.web, InstallRuntime::Tmux)
            .await
            .unwrap();
        assert!(plan.update);
        assert!(plan.changes.contains("3.4-1 to 3.4-2"));
        assert_eq!(plan.sessions, ["build", "review"]);
        assert!(
            plan.commands
                .iter()
                .any(|cmd| cmd.contains("--only-upgrade") && cmd.contains("tmux=3.4-2"))
        );
        assert_eq!(r.host.steps_run().len(), 0);
        assert_eq!(
            r.installs.check_dependencies(&r.web).await.unwrap_err(),
            Refusal::InProgress
        );
        if installed_afterwards {
            let weak_host = Arc::downgrade(&r.host);
            r.host.on_step(move |args| {
                if args.iter().any(|a| a == "--only-upgrade") {
                    weak_host
                        .upgrade()
                        .unwrap()
                        .set_facts(&facts("3.4-2", "3.4-2", "equal"));
                }
                Reply::Exit(0, "")
            });
        }
        let end = r.run(&plan.id).await.unwrap();
        let outcome = end.outcome.unwrap();
        let saved = dependencies(&r.installs.dependency_inventory(&r.web).await.unwrap());
        if installed_afterwards {
            assert!(outcome.outcome.is_success());
            assert!(
                end.log
                    .contains("Verified package tmux 3.4-2. The running tmux server reports 3.3a.")
            );
            assert!(end.log.trim_end().ends_with("Verified tmux 3.4"));
            assert_eq!(saved[0].status, DependencyStatus::UpToDate);
        } else {
            assert_eq!(outcome.outcome, Outcome::CheckFailed);
            assert!(outcome.retry);
            assert_eq!(saved[0].status, DependencyStatus::UpdateAvailable);
        }
        assert!(
            r.host
                .steps_run()
                .iter()
                .flatten()
                .all(|w| !matches!(w.as_str(), "kill-server" | "restart"))
        );
    }
}

#[tokio::test]
async fn offline_and_failed_checks_preserve_data_and_block_actions() {
    let r = rig(&facts("3.4-1", "3.4-2", "newer"));
    r.host.set_runtimes(Ok(TMUX_34));
    r.installs.check_dependencies(&r.web).await.unwrap();
    for online in [true, false] {
        r.leases.live.store(online, Ordering::SeqCst);
        r.host.set_runtimes(Err(ExecError::TimedOut));
        let checked = r.installs.check_dependencies(&r.web).await.unwrap();
        let row = dependencies(&checked).remove(0);
        assert_eq!(row.version.as_deref(), Some("3.4"));
        assert_eq!(row.available_version.as_deref(), Some("3.4-2"));
        assert_eq!(row.status, DependencyStatus::CheckFailed);
        assert_eq!(row.action, None);
    }
}

#[tokio::test]
async fn permission_and_manual_source_are_refused_even_when_asked_directly() {
    for (facts, refusal) in [
        (
            facts("3.4-1", "3.4-2", "newer").replace("sudo\tyes", "sudo\tno"),
            Refusal::NeedsRoot,
        ),
        (
            facts("3.4-1", "3.4-2", "newer").replace("\towned", "\tmanual"),
            Refusal::ManagedOutside,
        ),
    ] {
        let r = rig(&facts);
        r.host.set_runtimes(Ok(TMUX_34));
        let row = dependencies(&r.installs.check_dependencies(&r.web).await.unwrap()).remove(0);
        assert_eq!(row.action, None);
        assert_eq!(row.reason.as_deref(), Some(refusal.message()));
        assert_eq!(
            r.installs
                .update_plan(&r.web, InstallRuntime::Tmux)
                .await
                .unwrap_err()
                .refusal,
            refusal
        );
        assert_eq!(r.host.steps_run().len(), 0);
    }
}

#[tokio::test]
async fn a_different_candidate_after_review_does_not_run_the_old_approval() {
    let r = rig(&facts("3.4-1", "3.4-2", "newer"));
    r.host.set_runtimes(Ok(TMUX_34));
    r.installs.check_dependencies(&r.web).await.unwrap();
    let plan = r
        .installs
        .update_plan(&r.web, InstallRuntime::Tmux)
        .await
        .unwrap();
    r.host.set_facts(&facts("3.4-1", "3.4-3", "newer"));
    assert_eq!(
        r.run(&plan.id).await.unwrap_err().refusal,
        Refusal::NeedsCheck
    );
    assert_eq!(r.host.steps_run().len(), 0);
}

#[tokio::test]
async fn an_absent_core_and_a_present_core_without_a_source_have_different_states() {
    let r = rig(FACTS_APT_USER);
    let absent = dependencies(&r.installs.check_dependencies(&r.web).await.unwrap());
    assert_eq!(absent[1].status, DependencyStatus::NotInstalled);
    r.host.set_runtimes(Ok(
        "found\therdr-core\t/usr/bin/herdr-core\therdr-core 0.1.22\u{1f}0\u{1f}\tunknown\tno\n",
    ));
    let present = dependencies(&r.installs.check_dependencies(&r.web).await.unwrap());
    assert_eq!(present[1].status, DependencyStatus::Unsupported);
    assert_eq!(present[1].action, None);
    assert!(present[1].instructions.is_some());
}

#[tokio::test]
async fn postpone_releases_only_the_same_unclaimed_offer() {
    let r = rig(FACTS_APT_USER).checked().await;
    let stale = r.plan().await.unwrap();
    let latest = r.plan().await.unwrap();
    assert_eq!(
        r.installs.postpone(&r.web, &stale.id),
        Err(Refusal::PlanGone)
    );
    r.installs.postpone(&r.web, &latest.id).unwrap();
    assert_eq!(r.installs.status(&r.web).phase, PhaseName::Idle);
    let offered = r.plan().await.unwrap();
    let _claimed = r.installs.claim(&r.web, &offered.id, None).unwrap();
    assert_eq!(
        r.installs.postpone(&r.web, &offered.id),
        Err(Refusal::PlanGone)
    );
    assert_eq!(r.installs.status(&r.web).phase, PhaseName::Running);
}

#[tokio::test]
async fn a_check_retires_only_an_unclaimed_offer_on_the_old_endpoint_or_past_its_expiry() {
    for repointed in [true, false] {
        let r = rig(FACTS_APT_USER).checked().await;
        let offer = r.plan().await.unwrap();
        if repointed {
            *locked(&r.bind.0) = Some("b2".into());
            *locked(&r.leases.binding) = Some("b2".into());
        } else {
            r.clock.0.fetch_add(PLAN_TTL_MS + 1, Ordering::SeqCst);
        }
        assert!(r.installs.check_dependencies(&r.web).await.is_ok());
        assert_eq!(r.installs.status_now(&r.web).await.phase, PhaseName::Idle);
        assert_eq!(
            r.installs.postpone(&r.web, &offer.id),
            Err(Refusal::PlanGone)
        );
    }
    let r = rig(FACTS_APT_USER).checked().await;
    let expired = r.plan().await.unwrap();
    r.clock.0.fetch_add(PLAN_TTL_MS + 1, Ordering::SeqCst);
    assert_eq!(r.installs.status_now(&r.web).await.phase, PhaseName::Idle);
    assert_eq!(
        r.installs.postpone(&r.web, &expired.id),
        Err(Refusal::PlanGone)
    );
    let offered = r.plan().await.unwrap();
    let _run = r.installs.claim(&r.web, &offered.id, None).unwrap();
    *locked(&r.bind.0) = Some("b2".into());
    *locked(&r.leases.binding) = Some("b2".into());
    assert_eq!(
        r.installs.check_dependencies(&r.web).await.unwrap_err(),
        Refusal::InProgress
    );
    assert_eq!(r.installs.status(&r.web).phase, PhaseName::Running);
}

#[tokio::test]
async fn an_updated_binary_does_not_make_the_existing_old_server_ready() {
    let r = rig(&facts("3.4-1", "3.4-2", "newer"));
    r.host.set_runtimes(Ok(TMUX_34));
    *locked(&r.host.server) = "3.1c\n".into();
    r.installs.check_dependencies(&r.web).await.unwrap();
    let plan = r
        .installs
        .update_plan(&r.web, InstallRuntime::Tmux)
        .await
        .unwrap();
    let host = Arc::downgrade(&r.host);
    r.host.on_step(move |args| {
        if args.iter().any(|a| a == "--only-upgrade") {
            host.upgrade()
                .unwrap()
                .set_facts(&facts("3.4-2", "3.4-2", "equal"));
        }
        Reply::Exit(0, "")
    });
    let end = r.run(&plan.id).await.unwrap();
    assert!(!end.ready);
    let outcome = end.outcome.unwrap();
    assert!(matches!(outcome.outcome, Outcome::ServerTooOld { .. }));
    assert!(outcome.message.contains("3.4") && outcome.message.contains("3.1c"));
    assert!(!outcome.retry);
    let saved = r.installs.dependency_inventory(&r.web).await.unwrap();
    assert!(saved.tmux_control().needs_update);
    assert_eq!(
        dependencies(&saved)[0].status,
        DependencyStatus::Unsupported
    );
    r.installs.dismiss(&r.web).unwrap();
    *locked(&r.host.server) = "3.4\n".into();
    let checked = r.installs.check_dependencies(&r.web).await.unwrap();
    assert_eq!(dependencies(&checked)[0].status, DependencyStatus::UpToDate);
    assert!(!checked.tmux_control().needs_update);
}
