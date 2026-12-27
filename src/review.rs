//! Deciding whether the job's pull request may merge on its own (decided
//! 2026-10-09): routine version additions for indexed tools merge
//! automatically; a new tool or a new download place (a host, or a repository on
//! a host that many publishers share) waits for a person.
//!
//! Anything else that changes what clients trust also waits: a new registry
//! snapshot or resolve engine, a changed origin or serving class, a removed tool or
//! version, a version withdrawn or no longer withdrawn (`config/withdrawn.toml`),
//! and above all a changed record for a version already verified.
//!
//! The release fields `serial` and `expires` are ignored, so a daily re-stamp
//! never needs review.
use crate::index::{
    place, record_places, record_verified, verified, Index, Tool, Version, TAGGED_SOURCE,
};
use crate::support::{self, Catalog};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Serialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
pub enum Decision {
    Routine,
    Review,
    NoChange,
}

#[derive(Debug, Serialize)]
pub struct Review {
    pub decision: Decision,
    /// Why a person must review; empty when routine.
    pub reasons: Vec<String>,
    pub added_versions: usize,
    pub added_records: usize,
    pub tools_with_new_versions: Vec<String>,
    /// For the pull request body; they do not change the decision.
    pub notes: Vec<String>,
}

/// The reason line for a change in a version's `withdrawn`, if any.
fn withdrawal_change(id: &str, old: Option<&Version>, new: &Version) -> Option<String> {
    let before = old.and_then(|o| o.withdrawn.as_ref());
    match (before, &new.withdrawn) {
        (None, Some(w)) => Some(format!("{id} {} is withdrawn: {}", new.version, w.reason)),
        (Some(_), None) => Some(format!("{id} {} is no longer withdrawn", new.version)),
        (Some(a), Some(b)) if a != b => Some(format!(
            "{id} {} changes its withdrawal reason to: {}",
            new.version, b.reason
        )),
        _ => None,
    }
}

fn places(tool: &Tool) -> BTreeSet<String> {
    let records = tool.versions.iter().flat_map(|v| &v.sets);
    records.flat_map(record_places).collect()
}

fn source_places(tool: &Tool) -> BTreeSet<String> {
    let sources = tool.versions.iter().filter_map(|v| v.source.as_ref());
    sources.map(|s| place(&s.url)).collect()
}

pub fn review(previous: Option<&Index>, next: &Index) -> Review {
    decide(previous, next)
}

/// [`review`], also noting withdrawals (`config/withdrawn.toml`) that name a
/// tool or version `next` does not list: the build ignores them, so a person
/// should correct or remove the entry.
pub fn review_with(previous: Option<&Index>, next: &Index, not_indexed: &[String]) -> Review {
    let mut r = decide(previous, next);
    r.notes.extend(
        not_indexed
            .iter()
            .map(|w| format!("config/withdrawn.toml names {w}, which the index does not list")),
    );
    r
}

fn support_page(source: &str) -> &str {
    source.split_once('#').map_or(source, |(page, _)| page)
}

/// Review committed support facts using the same decision as the tools index.
pub fn support_changes(r: &mut Review, previous: Option<&Catalog>, next: Option<&Catalog>) {
    if previous == next {
        return;
    }
    if r.decision == Decision::NoChange {
        r.decision = Decision::Routine;
    }
    for (id, old) in previous.into_iter().flat_map(|c| &c.tools) {
        let new = next.and_then(|c| c.tools.get(id));
        for (line, before) in &old.lines {
            match new.and_then(|tool| tool.lines.get(line)) {
                None => r
                    .reasons
                    .push(format!("{id} {line} support end date disappears")),
                Some(after) => {
                    if after.ends < before.ends {
                        r.reasons.push(format!(
                            "{id} {line} support ends earlier, from {} to {}",
                            before.ends, after.ends
                        ));
                    }
                    if support_page(&after.source) != support_page(&before.source) {
                        r.reasons.push(format!(
                            "{id} {line} changes support source to {}",
                            after.source
                        ));
                    }
                }
            }
        }
        for (version, before) in &old.fixes {
            match new.and_then(|tool| tool.fixes.get(version)) {
                Some(after) if after != before => {
                    let advances = matches!(
                        (support::version(before), support::version(after)),
                        (Some(before), Some(after)) if after > before
                    );
                    if !advances {
                        r.reasons.push(format!(
                            "{id} {version} changes security update from {before} to {after}"
                        ));
                    }
                }
                None => r.reasons.push(format!(
                    "{id} {version} loses the recommendation to update to {before}"
                )),
                _ => {}
            }
        }
    }
    for (id, new) in next.into_iter().flat_map(|c| &c.tools) {
        let old = previous.and_then(|c| c.tools.get(id));
        for (version, target) in &new.fixes {
            if old.is_none_or(|tool| !tool.fixes.contains_key(version))
                && support::version(target) < support::version(version)
            {
                r.reasons.push(format!(
                    "{id} {version} gets a security update to an older version, {target}"
                ));
            }
        }
        let sources: BTreeSet<_> = old
            .into_iter()
            .flat_map(|tool| tool.lines.values())
            .map(|date| support_page(&date.source))
            .collect();
        for (line, date) in &new.lines {
            if old.is_none_or(|tool| !tool.lines.contains_key(line))
                && !sources.contains(support_page(&date.source))
            {
                r.reasons.push(format!(
                    "{id} {line} has a new support source, {}",
                    date.source
                ));
            }
        }
    }
    if !r.reasons.is_empty() {
        r.decision = Decision::Review;
    }
}

fn decide(previous: Option<&Index>, next: &Index) -> Review {
    let mut reasons = Vec::new();
    let mut added_versions = 0;
    let mut added_records = 0;
    let mut touched = BTreeSet::new();
    let Some(prev) = previous else {
        let mut reasons = vec!["first index: every tool is new".to_owned()];
        for t in &next.tools {
            reasons.extend(
                t.versions
                    .iter()
                    .filter_map(|v| withdrawal_change(&t.id, None, v)),
            );
        }
        return Review {
            decision: Decision::Review,
            reasons,
            added_versions: next.tools.iter().map(|t| t.versions.len()).sum(),
            added_records: next
                .tools
                .iter()
                .flat_map(|t| &t.versions)
                .map(|v| v.sets.len())
                .sum(),
            tools_with_new_versions: next
                .tools
                .iter()
                .filter(|t| !t.versions.is_empty())
                .map(|t| t.id.clone())
                .collect(),
            notes: Vec::new(),
        };
    };
    if prev.snapshot != next.snapshot {
        reasons.push(format!(
            "registry snapshot changes from {} to {}",
            prev.snapshot
                .tag
                .as_deref()
                .unwrap_or(&prev.snapshot.digest),
            next.snapshot
                .tag
                .as_deref()
                .unwrap_or(&next.snapshot.digest)
        ));
    }
    if prev.engine["evaluator_digest"] != next.engine["evaluator_digest"] {
        reasons.push("the resolve engine's evaluator changed".into());
    } else if prev.engine != next.engine {
        reasons.push("the resolve engine changed".into());
    }
    let before: BTreeMap<&str, &Tool> = prev.tools.iter().map(|t| (t.id.as_str(), t)).collect();
    let after: BTreeMap<&str, &Tool> = next.tools.iter().map(|t| (t.id.as_str(), t)).collect();
    for id in before.keys().filter(|id| !after.contains_key(*id)) {
        reasons.push(format!("{id} is removed"));
    }
    for (id, new) in &after {
        let Some(old) = before.get(id) else {
            reasons.push(format!("{id} is a new tool"));
            continue;
        };
        if old.origin != new.origin {
            reasons.push(format!(
                "{id} changes origin from {} to {}",
                old.origin, new.origin
            ));
        }
        if old.serving_class != new.serving_class {
            reasons.push(format!(
                "{id} changes serving class from {:?} to {:?}",
                old.serving_class, new.serving_class
            ));
        }
        if old.source_mirror != new.source_mirror {
            reasons.push(format!(
                "{id} changes whether its source archives are mirrored"
            ));
        }
        for p in places(new).difference(&places(old)) {
            reasons.push(format!("{id} downloads from a new place, {p}"));
        }
        // Source comes from where it did, or from the repository whose
        // releases the tool is downloaded from.
        let old_places = places(old);
        for p in source_places(new).difference(&source_places(old)) {
            let repository = p.strip_suffix(TAGGED_SOURCE);
            if !repository.is_some_and(|r| old_places.contains(r)) {
                reasons.push(format!("{id} takes its source from a new place, {p}"));
            }
        }
        let old_versions: BTreeMap<&str, _> = old
            .versions
            .iter()
            .map(|v| (v.version.as_str(), v))
            .collect();
        let new_versions: BTreeSet<&str> =
            new.versions.iter().map(|v| v.version.as_str()).collect();
        // Clients read the first version as the newest.
        let was = old.versions.iter().map(|v| v.version.as_str());
        let is = new.versions.iter().map(|v| v.version.as_str());
        if !was
            .filter(|v| new_versions.contains(v))
            .eq(is.filter(|v| old_versions.contains_key(v)))
        {
            reasons.push(format!("{id} lists its versions in another order"));
        }
        for v in old_versions.keys().filter(|v| !new_versions.contains(*v)) {
            // Discovery tools keep only their newest versions; dropping the
            // oldest is routine. A verified version disappearing is not.
            if verified(old_versions[v]) {
                reasons.push(format!("{id} {v} is removed after it was verified"));
            } else if old_versions[v].withdrawn.is_some() {
                reasons.push(format!("{id} {v} is removed while withdrawn"));
            }
        }
        let mut newer_has_records = false;
        for v in &new.versions {
            let old = old_versions.get(v.version.as_str()).copied();
            if let Some(change) = withdrawal_change(id, old, v) {
                reasons.push(change);
            }
            let unlisted = new.origin.starts_with("aqua:")
                && v.sets
                    .iter()
                    .filter(|r| old.is_none_or(|o| !o.sets.contains(r)))
                    .any(|r| r["snapshot_digest"] != next.snapshot.digest.as_str());
            if unlisted {
                reasons.push(format!(
                    "{id} {} has a record made from another registry snapshot",
                    v.version
                ));
            }
            if old.is_some_and(|o| !o.sets.is_empty()) && v.sets.is_empty() && !newer_has_records {
                reasons.push(format!(
                    "{id} {} loses its records and no newer version has any",
                    v.version
                ));
            }
            newer_has_records |= !v.sets.is_empty();
            match old {
                None => {
                    added_versions += 1;
                    added_records += v.sets.len();
                    touched.insert(id.to_string());
                }
                Some(o) => {
                    if o.source.is_some() && o.source != v.source {
                        reasons.push(format!("{id} {} changes its source archive", v.version));
                    }
                    if o.released != v.released {
                        reasons.push(format!("{id} {} changes its release date", v.version));
                    }
                    // Records age out of the index (`keep_records`); dropping
                    // them removes information and adds no trust. A platform
                    // that did not reach the verified tier is retried
                    // (`index/attempts.json`), and its new record is judged
                    // like a new version's: new places still need review.
                    if v.sets.is_empty() || o.sets == v.sets {
                        continue;
                    }
                    // Per platform: a record that was verified must stay as
                    // published; any other may be replaced, and counts as
                    // added.
                    let mut changed_verified = false;
                    for r in &v.sets {
                        match o.sets.iter().find(|x| x["platform"] == r["platform"]) {
                            Some(x) if x == r => {}
                            Some(x) if record_verified(x) => changed_verified = true,
                            _ => added_records += 1,
                        }
                    }
                    changed_verified |= o.sets.iter().any(|x| {
                        record_verified(x) && !v.sets.iter().any(|r| r["platform"] == x["platform"])
                    });
                    if changed_verified {
                        reasons.push(format!(
                            "{id} {} changes records that were already published",
                            v.version
                        ));
                    }
                }
            }
        }
    }
    // `serial` and `expires` are stamped at release time and change on every
    // re-sign, so they never make a change (see `crate::stamp`).
    let changed = added_versions > 0
        || added_records > 0
        || !reasons.is_empty()
        || prev.unstamped() != next.unstamped();
    Review {
        decision: if !reasons.is_empty() {
            Decision::Review
        } else if changed {
            Decision::Routine
        } else {
            Decision::NoChange
        },
        reasons,
        added_versions,
        added_records,
        tools_with_new_versions: touched.into_iter().collect(),
        notes: Vec::new(),
    }
}

/// The pull request body. A person reviewing reads the reasons first.
pub fn markdown(r: &Review) -> String {
    let mut s = String::new();
    match r.decision {
        Decision::Routine => {
            s.push_str("Routine index update. This merges automatically once checks pass.\n\n")
        }
        Decision::Review => {
            s.push_str("This update needs a person to review it before it merges, because:\n\n")
        }
        Decision::NoChange => s.push_str("No change.\n"),
    }
    for reason in &r.reasons {
        s.push_str(&format!("- {reason}\n"));
    }
    if r.decision != Decision::NoChange {
        s.push_str(&format!(
            "\n{} new versions and {} new records across {} tools.\n",
            r.added_versions,
            r.added_records,
            r.tools_with_new_versions.len()
        ));
    }
    if !r.notes.is_empty() {
        s.push_str("\nNotes:\n\n");
        for note in &r.notes {
            s.push_str(&format!("- {note}\n"));
        }
    }
    s
}
