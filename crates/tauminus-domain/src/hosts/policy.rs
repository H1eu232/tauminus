// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Policy revisions: which version of a host's effective guard policy is
//! current (ADR 0045, plan item `M6-02`). A host's revision takes the next
//! value whenever its effective policy changes: its own guard settings or
//! `prod` tag, a group's guard settings, a move to another group, or a
//! sync or import that does any of these. An edit that leaves the
//! effective policy as it was, such as a new address or a removed group
//! whose patterns its members take over, keeps the revision.
//!
//! The revision is local to this device and never synced: each device
//! numbers the policies it hands to its own brokers.
//!
//! Revisions are monotonic per device, across hosts: the inventory
//! keeps the highest revision it has handed out (its high water), and a
//! host new to an inventory, including one removed and added again under
//! the same id, starts above it. An approval bound to a removed host's
//! revision then never applies to the policy of the host that replaces it.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use super::{GroupId, GuardSettings, Host, HostId, HostsError, Inventory, PROD_TAG};
use crate::guard::{Pattern, PolicyRevision};

impl Inventory {
    /// The revision of a host's policy. O(log H).
    pub fn policy_revision(&self, id: &HostId) -> Result<PolicyRevision, HostsError> {
        if !self.hosts.contains_key(id) {
            return Err(HostsError::NoSuchHost(id.clone()));
        }
        Ok(self.revision_of(id))
    }

    /// Sets a host's revision as a saved file holds it. O(log H).
    pub fn set_policy_revision(
        &mut self,
        id: &HostId,
        revision: PolicyRevision,
    ) -> Result<(), HostsError> {
        if !self.hosts.contains_key(id) {
            return Err(HostsError::NoSuchHost(id.clone()));
        }
        if revision == PolicyRevision::FIRST {
            self.revisions.remove(id);
        } else {
            self.revisions.insert(id.clone(), revision);
        }
        Ok(())
    }

    /// The highest revision this device has handed out: to a host here,
    /// or to one removed since. `None` before the first host. O(R) for R
    /// revisions past the first.
    pub fn policy_high_water(&self) -> Option<PolicyRevision> {
        let live = self.revisions.values().max().copied();
        let first = (!self.hosts.is_empty()).then_some(PolicyRevision::FIRST);
        self.high_water.max(live).max(first)
    }

    /// The part of the high water a saved file holds: the revisions of
    /// hosts here are saved with them. O(1).
    pub fn stored_high_water(&self) -> Option<PolicyRevision> {
        self.high_water
    }

    /// Raises the high water to `revision`, as a saved file holds it. A
    /// lower value changes nothing: the high water never falls. O(1).
    pub fn raise_high_water(&mut self, revision: PolicyRevision) {
        self.high_water = self.high_water.max(Some(revision));
    }

    /// Hosts whose revision is past the first, for the store. O(R).
    pub fn policy_revisions(&self) -> impl Iterator<Item = (&HostId, PolicyRevision)> {
        self.revisions.iter().map(|(id, revision)| (id, *revision))
    }

    /// Makes this inventory, the result of a change to `before`, carry the
    /// revisions on: each host keeps the higher of its revision here and in
    /// `before`, and takes the next one when its effective policy differs
    /// from the one it had in `before`. A host new here, absent from
    /// `before`, starts above `before`'s high water unless its own revision
    /// already is, so a host removed and added again never repeats a
    /// revision. Returns the hosts whose revision changed.
    ///
    /// A host whose revision is at [`PolicyRevision::MAX`] and whose policy
    /// changes, or a new host with the high water there, fails the whole
    /// change with [`HostsError::PolicyRevisions`]: a revision never wraps
    /// or repeats.
    ///
    /// The work is done per group, not per host: for H hosts in G groups,
    /// d ≤ 16 levels and p ≤ 100 patterns a level, each pair of a group
    /// here and the group its hosts had in `before` compares its levels
    /// once, O(d·p), and when they differ merges both chains once, O(d·p)
    /// each, into the patterns one chain holds and the other does not
    /// (Δ). A host whose own settings did not change then costs
    /// O(|Δ|·log p); one whose settings changed merges its patterns with
    /// the chains, O(d·p). O(G·d·p + H·(|Δ|·log p + log H)) for a group
    /// edit, the most a root edit costs.
    pub fn carry_policy_revisions(&mut self, before: &Self) -> Result<Vec<HostId>, HostsError> {
        self.carry(before, false)
    }

    /// As [`Inventory::carry_policy_revisions`] for a list loaded from the
    /// store after a save lost to another window, with `before` the list
    /// this window held. A host whose revision in the file is above the
    /// one here keeps it whatever its policy: the window that saved it
    /// handed that revision out for the policy the file holds, so taking
    /// the next one would hand out a revision that window may give to
    /// another policy. A revision this call does create must be saved
    /// before it is published. Same cost.
    pub fn adopt_policy_revisions(&mut self, before: &Self) -> Result<Vec<HostId>, HostsError> {
        self.carry(before, true)
    }

    fn carry(&mut self, before: &Self, adopt: bool) -> Result<Vec<HostId>, HostsError> {
        let mut revisions = BTreeMap::new();
        let mut changed = Vec::new();
        let mark = before.policy_high_water();
        let mut compare = Compare::new(self, before);
        for (id, host) in &self.hosts {
            let own = self.revision_of(id);
            let revision = match before.hosts.get(id) {
                Some(old) => {
                    let theirs = before.revision_of(id);
                    let revision = own.max(theirs);
                    if (adopt && own > theirs) || compare.same_policy(host, old) {
                        revision
                    } else {
                        revision
                            .next()
                            .ok_or_else(|| HostsError::PolicyRevisions(id.clone()))?
                    }
                }
                None => match mark {
                    Some(mark) if own <= mark => mark
                        .next()
                        .ok_or_else(|| HostsError::PolicyRevisions(id.clone()))?,
                    _ => own,
                },
            };
            if revision != own {
                changed.push(id.clone());
            }
            if revision != PolicyRevision::FIRST {
                revisions.insert(id.clone(), revision);
            }
        }
        self.revisions = revisions;
        // `before`'s stored high water, and the revisions of its hosts that
        // this list dropped (a merge, a removal), stay handed out. O(H_before).
        let dropped = before
            .hosts
            .keys()
            .filter(|id| !self.hosts.contains_key(*id))
            .map(|id| before.revision_of(id))
            .max();
        self.high_water = self.high_water.max(before.high_water).max(dropped);
        Ok(changed)
    }

    /// Whether both hold the same groups, hosts, and explicit host order,
    /// whatever their device-local policy revisions: a list merged by sync
    /// carries none until it is saved. O(H + G).
    pub fn same_lists(&self, other: &Self) -> bool {
        self.groups == other.groups
            && self.hosts == other.hosts
            && self.host_order == other.host_order
    }

    pub(super) fn revision_of(&self, id: &HostId) -> PolicyRevision {
        self.revisions
            .get(id)
            .copied()
            .unwrap_or(PolicyRevision::FIRST)
    }
}

/// A group chain's guard settings merged: the nearest `enabled`, and the
/// patterns of every level, sorted and without repeats.
#[derive(Default)]
struct Chain<'a> {
    enabled: Option<bool>,
    allow: Vec<&'a Pattern>,
    deny: Vec<&'a Pattern>,
}

/// The merged chain of each group in one inventory, built on first use.
/// A group merges its own patterns into its parent's chain: O(P) for the
/// P ≤ d·p patterns the chain holds, once per group.
struct Chains<'a> {
    inventory: &'a Inventory,
    merged: BTreeMap<&'a GroupId, Chain<'a>>,
    empty: Chain<'a>,
}

impl<'a> Chains<'a> {
    fn new(inventory: &'a Inventory) -> Self {
        Self {
            inventory,
            merged: BTreeMap::new(),
            empty: Chain::default(),
        }
    }

    fn get(&mut self, group: Option<&'a GroupId>) -> &Chain<'a> {
        let Some(id) = group else {
            return &self.empty;
        };
        let missing: Vec<_> = self
            .inventory
            .ancestry(Some(id))
            .take_while(|g| !self.merged.contains_key(&g.id))
            .collect();
        for group in missing.into_iter().rev() {
            let parent = group
                .parent
                .as_ref()
                .and_then(|p| self.merged.get(p))
                .unwrap_or(&self.empty);
            let own = &group.settings.guard;
            let chain = Chain {
                enabled: own.enabled.or(parent.enabled),
                allow: union(own.allow().iter(), parent.allow.iter().copied()).collect(),
                deny: union(own.deny().iter(), parent.deny.iter().copied()).collect(),
            };
            self.merged.insert(&group.id, chain);
        }
        self.merged.get(id).unwrap_or(&self.empty)
    }
}

/// How the chain of a group here differs from that of a group in
/// `before`: each side's `enabled`, and the patterns one side holds and
/// the other does not.
struct Delta<'a> {
    enabled: (Option<bool>, Option<bool>),
    allow: Vec<&'a Pattern>,
    deny: Vec<&'a Pattern>,
}

/// Compares hosts' policies across a change, each pair of groups once.
struct Compare<'a> {
    now: Chains<'a>,
    before: Chains<'a>,
    deltas: BTreeMap<(Option<&'a GroupId>, Option<&'a GroupId>), Delta<'a>>,
}

impl<'a> Compare<'a> {
    fn new(now: &'a Inventory, before: &'a Inventory) -> Self {
        Self {
            now: Chains::new(now),
            before: Chains::new(before),
            deltas: BTreeMap::new(),
        }
    }

    /// The delta between `now`'s chain from `group` and `before`'s from
    /// `old`. Equal levels give an empty delta without merging: O(d·p).
    fn delta(&mut self, group: Option<&'a GroupId>, old: Option<&'a GroupId>) -> &Delta<'a> {
        self.deltas.entry((group, old)).or_insert_with(|| {
            let levels = |inventory: &'a Inventory, start: Option<&'a GroupId>| {
                inventory.ancestry(start).map(|g| &g.settings.guard)
            };
            let (now, before) = (self.now.inventory, self.before.inventory);
            if levels(now, group).eq(levels(before, old)) {
                let enabled = levels(now, group).find_map(|g| g.enabled);
                return Delta {
                    enabled: (enabled, enabled),
                    allow: Vec::new(),
                    deny: Vec::new(),
                };
            }
            let a = self.now.get(group);
            let (a_enabled, a_allow, a_deny) = (a.enabled, a.allow.clone(), a.deny.clone());
            let b = self.before.get(old);
            Delta {
                enabled: (a_enabled, b.enabled),
                allow: apart(&a_allow, &b.allow),
                deny: apart(&a_deny, &b.deny),
            }
        })
    }

    /// Whether `host` here has the policy `old` had in `before`: the same
    /// `prod` tag, the same `active`, and the same merged patterns, so
    /// patterns a removed group hands to its members change nothing.
    fn same_policy(&mut self, host: &'a Host, old: &'a Host) -> bool {
        let prod = |h: &Host| h.tags.iter().any(|t| t.as_str() == PROD_TAG);
        if prod(host) != prod(old) {
            return false;
        }
        let (mine, theirs) = (&host.settings.guard, &old.settings.guard);
        let delta = self.delta(host.group.as_ref(), old.group.as_ref());
        let active =
            |own: &GuardSettings, chain: Option<bool>| own.enabled.or(chain).unwrap_or(prod(host));
        if active(mine, delta.enabled.0) != active(theirs, delta.enabled.1) {
            return false;
        }
        if mine == theirs {
            // The host's own patterns cover the patterns only one chain
            // holds, or the merged lists differ.
            let covered = |list: &[&Pattern], own: &[Pattern]| {
                list.iter().all(|p| own.binary_search(p).is_ok())
            };
            return covered(&delta.allow, mine.allow()) && covered(&delta.deny, mine.deny());
        }
        let (a_allow, a_deny) = {
            let a = self.now.get(host.group.as_ref());
            (a.allow.clone(), a.deny.clone())
        };
        let b = self.before.get(old.group.as_ref());
        let merged = |own: &'a [Pattern], chain: &[&'a Pattern]| {
            union(own.iter(), chain.iter().copied()).collect::<Vec<_>>()
        };
        merged(mine.allow(), &a_allow) == merged(theirs.allow(), &b.allow)
            && merged(mine.deny(), &a_deny) == merged(theirs.deny(), &b.deny)
    }
}

/// The union of two sorted lists without repeats, sorted. O(a + b).
fn union<'a>(
    a: impl Iterator<Item = &'a Pattern>,
    b: impl Iterator<Item = &'a Pattern>,
) -> impl Iterator<Item = &'a Pattern> {
    let (mut a, mut b) = (a.peekable(), b.peekable());
    std::iter::from_fn(move || match (a.peek(), b.peek()) {
        (Some(x), Some(y)) => match x.cmp(y) {
            Ordering::Less => a.next(),
            Ordering::Greater => b.next(),
            Ordering::Equal => {
                b.next();
                a.next()
            }
        },
        (Some(_), None) => a.next(),
        (None, _) => b.next(),
    })
}

/// The patterns in exactly one of two sorted lists without repeats.
/// O(a + b).
fn apart<'a>(a: &[&'a Pattern], b: &[&'a Pattern]) -> Vec<&'a Pattern> {
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while i < a.len() && j < b.len() {
        match a[i].cmp(b[j]) {
            Ordering::Less => {
                out.push(a[i]);
                i += 1;
            }
            Ordering::Greater => {
                out.push(b[j]);
                j += 1;
            }
            Ordering::Equal => {
                i += 1;
                j += 1;
            }
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}
