//! Assembling `index.json` from the pinned snapshot, the version listing, the
//! previous index and, for the verified tier, `oyzu tools resolve` and
//! `oyzu tools evidence`.
//!
//! The previous index is the job's only state: it carries first-seen dates
//! and already-verified records forward, so a record is downloaded and checked
//! once, when its version first appears.
use crate::attempts::{Attempts, Due};
use crate::config::{Config, CoreProvider};
use crate::index::{self, DateSource, Index, Released, ServingClass, Snapshot, Tool, Version};
use crate::registry;
use crate::resolve;
use crate::serving::serving_for_tool;
use crate::versions::{aqua_id, sort_key, Listed, Listing};
use anyhow::{Context, Result};
use jiff::Timestamp;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

pub struct Inputs<'a> {
    pub config: &'a Config,
    pub registry_path: PathBuf,
    pub listing: Listing,
    pub previous: Option<Index>,
    pub now: Timestamp,
    /// Runs `oyzu`; `None` skips the verified tier and carries records forward.
    pub oyzu: Option<resolve::Oyzu>,
    /// Restrict the run to these origins (`aqua:<package>`, `core:<provider>`).
    pub only: Option<BTreeSet<String>>,
    pub work: PathBuf,
    /// Versions that failed before (`index/attempts.json`).
    pub attempts: Attempts,
    /// The oyzu revision `oyzu` was built from; a change retries failures.
    pub engine_rev: Option<String>,
}

#[derive(Debug, Default, serde::Serialize)]
pub struct Report {
    pub tools: usize,
    pub versions: usize,
    pub verified_records: usize,
    pub verified_this_run: usize,
    pub verification_failed: Vec<String>,
    /// Versions over this run's budget, left for the next run.
    pub deferred: usize,
    /// Versions that failed recently and wait for their retry day.
    pub waiting_retry: usize,
    pub listing_errors: Vec<String>,
    /// Source archives found and hashed this run (`crate::sources`).
    pub sources_recorded: usize,
    /// Versions of `source_mirror` tools whose source archive was not found;
    /// a proxy serves them directly from upstream.
    pub source_failures: Vec<String>,
    pub excluded: Vec<String>,
    pub id_conflicts: Vec<String>,
    /// Versions marked withdrawn (`config/withdrawn.toml`).
    pub withdrawn: usize,
    /// Withdrawals naming a tool or version the built index does not list.
    pub withdrawals_not_indexed: Vec<String>,
}

const FILTER_PLATFORM: &str = "linux/amd64/gnu";

/// Why a version's records did not reach the verified tier: the first failed
/// check of the first record that has one, as `oyzu tools evidence` gave it.
fn failure_reason(records: &[Value]) -> String {
    records
        .iter()
        .find_map(|r| {
            r["verified"]["results"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|c| c["outcome"] == "failed")
                .map(|c| {
                    format!(
                        "{} {}: {}",
                        r["platform"].as_str().unwrap_or("?"),
                        c["evidence"].as_str().unwrap_or("?"),
                        c["detail"].as_str().unwrap_or("failed")
                    )
                })
        })
        .unwrap_or_else(|| "no record reached the verified tier".into())
}
/// Engine version recorded when no resolve ran and there is no previous index.
/// The evaluator digest, which identifies the rules, is always computed.
const ENGINE_FALLBACK_VERSION: &str = "0.1.0";

/// Newest first by version shape, then by date. Version order is used because
/// tag sources give no dates, and first-seen dates say nothing about order.
fn order(a: &Version, b: &Version) -> std::cmp::Ordering {
    crate::versions::sort_key(&b.version)
        .cmp(&crate::versions::sort_key(&a.version))
        .then_with(|| b.released.time.cmp(&a.released.time))
}

/// Normalized version for each listed tag the recipe covers, using the same
/// engine as the CLI: `version_prefix` and `version_filter` drop tags of other
/// packages in a shared repository and non-release tags.
fn normalize(
    snapshot: &oyzu_recipe::Snapshot,
    package: &str,
    tags: &[Listed],
) -> BTreeMap<String, String> {
    if tags.is_empty() {
        return BTreeMap::new();
    }
    let request = oyzu_recipe::Request {
        tools: vec![package.to_owned()],
        versions: tags.iter().map(|t| t.version.clone()).collect(),
        platforms: vec![FILTER_PLATFORM.to_owned()],
        limits: oyzu_recipe::Limits::default(),
    };
    match oyzu_recipe::evaluate(snapshot, &request) {
        Ok(records) => records
            .into_iter()
            .filter(|r| {
                r.reason
                    .as_ref()
                    .is_none_or(|r| r.code != "VERSION_NOT_COVERED")
            })
            .map(|r| (r.version.requested, r.version.normalized))
            .filter(|(_, n)| looks_like_version(n))
            .collect(),
        // The recipe cannot be evaluated at all: list what the publisher
        // tagged, normalized the plain way. A standalone client gets the same
        // error from local evaluation.
        Err(_) => tags
            .iter()
            .map(|t| {
                (
                    t.version.clone(),
                    t.version.trim_start_matches('v').to_owned(),
                )
            })
            .filter(|(_, n)| looks_like_version(n))
            .collect(),
    }
}

/// Repositories tag more than releases (`nightly-…`, `pkg/v3.1.0` for an SDK,
/// `chart-3.9.1`). A recipe without a `version_filter` lets them through, so
/// a version must start with a number (`1.2.3`, `2025-08-13T08-35-41Z`), or
/// be a word, a dot and a number, as MinIO tags every release
/// (`RELEASE.2025-08-13T08-35-41Z`).
fn looks_like_version(normalized: &str) -> bool {
    let start = index::word_prefix(normalized).map_or(normalized, |(_, rest)| rest);
    start.bytes().next().is_some_and(|b| b.is_ascii_digit())
        && !normalized.contains('/')
        && !normalized.contains('@')
}

/// Pre-releases kept per tool, beside `discovery.max_versions` releases.
const MAX_PRERELEASES: usize = 5;

/// Keeps the newest `max` versions, of which at most [`MAX_PRERELEASES`]
/// pre-releases. flyctl tags thousands of `v2026.9.26-pr5241.1` preview
/// builds that sort above its `v0.4.115` releases and would otherwise fill
/// the list.
fn keep_newest(versions: &mut Vec<Version>, max: usize) {
    let mut pre = 0;
    versions.retain(|v| {
        if index::prerelease(&v.version) {
            pre += 1;
            pre <= MAX_PRERELEASES
        } else {
            true
        }
    });
    versions.truncate(max);
}

/// Merges listed versions with the previous entry. A known version keeps its
/// date and records; a new one is dated by the publisher or first seen now.
fn merge(listed: &[(String, &Listed)], previous: Option<&Tool>, now: &str) -> Vec<Version> {
    let mut out: BTreeMap<String, Version> = BTreeMap::new();
    if let Some(prev) = previous {
        for v in &prev.versions {
            out.insert(v.version.clone(), v.clone());
        }
    }
    for (normalized, l) in listed {
        out.entry(normalized.clone()).or_insert_with(|| Version {
            version: normalized.clone(),
            released: Released {
                time: l.published_at.clone().unwrap_or_else(|| now.to_owned()),
                source: if l.published_at.is_some() {
                    DateSource::Publisher
                } else {
                    DateSource::FirstSeen
                },
            },
            sets: Vec::new(),
            source: None,
            withdrawn: None,
        });
    }
    let mut v: Vec<Version> = out.into_values().collect();
    v.sort_by(order);
    v
}

/// Marks the versions people withdrew (`config/withdrawn.toml`) and clears
/// the mark from any they no longer list. Runs after trimming: a withdrawn
/// version the previous index listed is put back even when upstream stopped
/// listing it or `max_versions` dropped it, so clients can still refuse it by
/// name.
fn withdraw(
    versions: &mut Vec<Version>,
    previous: Option<&Tool>,
    reasons: Option<&BTreeMap<&str, &str>>,
) {
    let reason_of = |v: &str| {
        reasons.and_then(|r| r.get(v)).map(|r| index::Withdrawn {
            reason: (*r).to_owned(),
        })
    };
    for v in versions.iter_mut() {
        v.withdrawn = reason_of(&v.version);
    }
    let Some(prev) = previous else { return };
    let mut added = false;
    for old in &prev.versions {
        if let Some(w) = reason_of(&old.version) {
            if !versions.iter().any(|v| v.version == old.version) {
                versions.push(Version {
                    withdrawn: Some(w),
                    ..old.clone()
                });
                added = true;
            }
        }
    }
    if added {
        versions.sort_by(order);
    }
}

/// The canonical id for a package, as the oyzu CLI spells it in the lock:
/// `oyzu:<name>` for a launch-set tool with a curated name, otherwise
/// `oyzu:<package>` lowercased.
pub fn canonical_id(package: &str, curated: Option<&str>) -> String {
    match curated {
        Some(name) => format!("oyzu:{name}"),
        None => format!("oyzu:{}", package.to_ascii_lowercase()),
    }
}

fn listing_for<'a>(listing: &'a Listing, origin: &str, report: &mut Report) -> &'a [Listed] {
    match listing.tools.get(origin) {
        Some(l) if l.error.is_none() => &l.versions,
        Some(l) => {
            report
                .listing_errors
                .push(format!("{origin}: {}", l.error.as_deref().unwrap_or("")));
            &[]
        }
        None => &[],
    }
}

struct Pending {
    tool: usize,
    source: PendingSource,
    /// Upstream tags to resolve, which `tools resolve` takes as `--version`;
    /// for a core provider, its exact versions.
    tags: Vec<String>,
    /// The normalized version of each tag, in the same order.
    versions: Vec<String>,
}

/// A version the run would like to verify, before the budget is applied.
struct Want {
    due: Due,
    /// Core providers first, then the launch set in file order.
    rank: usize,
    tool: usize,
    tag: String,
    version: String,
}

/// Where a pending tool's records come from.
enum PendingSource {
    /// A registry package: `oyzu tools resolve`, then `oyzu tools evidence`.
    Package(String),
    /// A core provider: `oyzu tools evidence --provider <name>`.
    Provider(String),
}

/// Versions to verify this run: on a tool's first run only the newest
/// `backfill`, afterwards every version the previous index did not list.
/// Withdrawn versions are never candidates.
/// A version counts as done once every platform is settled
/// ([`index::complete`]), so one whose Linux records failed is retried.
/// Returns the candidates' normalized versions, newest first.
fn candidates(
    versions: &[Version],
    previous: Option<&Tool>,
    cfg: &crate::config::Verified,
    backfill: usize,
    pins: &[String],
) -> Vec<String> {
    let first_run = previous.is_none_or(|p| p.versions.iter().all(|v| v.sets.is_empty()));
    let known: BTreeSet<&str> = previous
        .into_iter()
        .flat_map(|p| &p.versions)
        .map(|v| v.version.as_str())
        .collect();
    versions
        .iter()
        // A withdrawn version is never verified again; it keeps the records
        // it has.
        .filter(|v| v.withdrawn.is_none())
        .filter(|v| cfg.include_prereleases || !index::prerelease(&v.version))
        .enumerate()
        .filter(|(i, v)| {
            !index::complete(v)
                && (pins.contains(&v.version)
                    || *i < backfill
                    || (!first_run && !known.contains(v.version.as_str())))
        })
        .map(|(_, v)| v.version.clone())
        .collect()
}

/// Keep a core provider's newest `max_versions` versions overall or per line,
/// starting at `oldest` when set.
fn keep_lines(versions: &mut Vec<Version>, core: &CoreProvider) {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let oldest = core.oldest.as_deref().map(|oldest| sort_key(oldest).1);
    versions.retain(|v| {
        if core.pin.contains(&v.version) {
            return true;
        }
        let line = core.line_of(&v.version).unwrap_or("");
        if oldest
            .as_ref()
            .is_some_and(|oldest| sort_key(line).1 < *oldest)
        {
            return false;
        }
        let n = counts.entry(line.to_owned()).or_default();
        *n += 1;
        *n <= core.max_versions
    });
}

/// [`candidates`] for a core provider: per release line when it counts by
/// line, so a line without records gets its backfill even when newer lines
/// have records. Lines take turns, so a short budget reaches every line.
fn core_candidates(
    versions: &[Version],
    previous: Option<&Tool>,
    core: &CoreProvider,
    cfg: &crate::config::Verified,
) -> Vec<String> {
    let backfill = core.backfill.unwrap_or(cfg.backfill);
    if core.line.is_none() {
        return candidates(versions, previous, cfg, backfill, &core.pin);
    }
    let mut lines: Vec<(&str, Vec<Version>)> = Vec::new();
    for v in versions {
        let line = core.line_of(&v.version).unwrap_or("");
        match lines.iter_mut().find(|(l, _)| *l == line) {
            Some((_, group)) => group.push(v.clone()),
            None => lines.push((line, vec![v.clone()])),
        }
    }
    let per_line: Vec<Vec<String>> = lines
        .iter()
        .map(|(line, group)| {
            let previous = previous.map(|p| Tool {
                versions: p
                    .versions
                    .iter()
                    .filter(|v| core.line_of(&v.version) == Some(line))
                    .cloned()
                    .collect(),
                ..p.clone()
            });
            candidates(group, previous.as_ref(), cfg, backfill, &core.pin)
        })
        .collect();
    let longest = per_line.iter().map(Vec::len).max().unwrap_or(0);
    (0..longest)
        .flat_map(|i| per_line.iter().filter_map(move |c| c.get(i).cloned()))
        .collect()
}

/// A core provider's settled versions with records on a platform the job's
/// oyzu now installs but whose record says an earlier oyzu did not
/// (`verified.recheck_platforms`), newest first.
fn recheck(versions: &[Version], platforms: &[String]) -> Vec<String> {
    versions
        .iter()
        .filter(|v| v.withdrawn.is_none() && index::complete(v))
        .filter(|v| index::engine_unsupported(v, platforms))
        .map(|v| v.version.clone())
        .collect()
}

/// The repair numbers in a Temurin record's download address: `[1]` for
/// `jdk-21.0.13.1+2`, none for `jdk-21.0.13+9`. None for any other record.
fn repair_of(record: &Value) -> Option<Vec<u64>> {
    let urls = record["urls"].as_array()?;
    urls.iter().filter_map(|u| u["url"].as_str()).find_map(|u| {
        let (_, rest) = u.split_once("-binaries/releases/download/jdk-")?;
        crate::versions::java_repair(rest.split_once('/')?.0)
    })
}

/// Whether the publisher repaired this version after a record was made, so
/// the record names an older download.
fn repaired_since(v: &Version, repairs: &BTreeMap<String, Vec<u64>>) -> bool {
    let Some(newest) = repairs.get(&v.version) else {
        return false;
    };
    v.withdrawn.is_none()
        && v.sets
            .iter()
            .filter(|r| index::record_verified(r))
            .any(|r| repair_of(r).is_some_and(|n| n < *newest))
}

/// Whether a published verified record stays in place of a new one. Only a
/// verified record of a later repair replaces it.
fn keeps_published(old: &Value, new: &Value) -> bool {
    !(index::record_verified(new)
        && matches!((repair_of(old), repair_of(new)), (Some(o), Some(n)) if n > o))
}

/// Keep the newest records overall or per release line. Withdrawals and pins
/// retain their records without counting toward the limit.
fn keep_records(tool: &mut Tool, keep: usize, core: Option<&crate::config::CoreProvider>) {
    let mut kept = BTreeMap::new();
    for v in tool.versions.iter_mut().filter(|v| {
        !v.sets.is_empty()
            && v.withdrawn.is_none()
            && core.is_none_or(|c| !c.pin.contains(&v.version))
    }) {
        let line = core.and_then(|c| c.line_of(&v.version)).unwrap_or("");
        let n = kept.entry(line.to_owned()).or_insert(0);
        if *n < keep {
            *n += 1;
        } else {
            v.sets.clear();
        }
    }
}

pub fn build(inputs: Inputs<'_>) -> Result<(Index, Report, Attempts)> {
    let cfg = &inputs.config.index;
    let registry_bytes = std::fs::read(&inputs.registry_path)
        .with_context(|| format!("reading {}", inputs.registry_path.display()))?;
    registry::check_digest(&registry_bytes, &cfg.aqua_registry.digest)?;
    let snapshot = oyzu_recipe::Snapshot::parse(&registry_bytes, &oyzu_recipe::Limits::default())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let curated = inputs.config.launch_names();
    let launch = inputs.config.launch_packages();
    let now = inputs.now.to_string();
    let wanted = |origin: &str| inputs.only.as_ref().is_none_or(|o| o.contains(origin));
    let previous = |origin: &str| inputs.previous.as_ref().and_then(|p| p.by_origin(origin));
    let withdrawn = inputs.config.withdrawn.by_tool();

    let mut report = Report::default();
    let mut tools: Vec<Tool> = Vec::new();
    let mut ids: BTreeSet<String> = BTreeSet::new();
    let mut attempts = inputs.attempts.clone();
    let engine_rev = inputs.engine_rev.as_deref();
    let due = |origin: &str, version: &str| {
        attempts.due(
            origin,
            version,
            inputs.now,
            engine_rev,
            cfg.verified.retry_after_days,
        )
    };
    let recheckable = |origin: &str, v: &Version| {
        origin.starts_with("core:") && index::engine_unsupported(v, &cfg.verified.recheck_platforms)
    };
    // Budget order: core providers, then the launch set as the file lists it
    // (its groups put the most used tools first), not registry order.
    let ranks: BTreeMap<String, usize> = cfg
        .core
        .keys()
        .map(|p| format!("core:{p}"))
        .chain(
            inputs
                .config
                .launch_set
                .tools
                .iter()
                .map(|t| aqua_id(&t.package)),
        )
        .enumerate()
        .map(|(i, o)| (o, i))
        .collect();
    let rank_of = |origin: &str| ranks.get(origin).copied().unwrap_or(usize::MAX);
    let mut wants: Vec<Want> = Vec::new();
    let mut sources: BTreeMap<usize, PendingSource> = BTreeMap::new();
    // Versions whose publisher made a repair release, by tool origin.
    let mut repairs: BTreeMap<String, BTreeMap<String, Vec<u64>>> = BTreeMap::new();

    // Core providers first, so they own their short names (`java`).
    for (provider, core) in &cfg.core {
        let origin = format!("core:{provider}");
        if !wanted(&origin) {
            continue;
        }
        let serving = serving_for_tool(&origin, inputs.config.serving.tools.get(&origin));
        if serving.class == ServingClass::Excluded {
            report.excluded.push(origin);
            continue;
        }
        let listed: Vec<(String, &Listed)> = listing_for(&inputs.listing, &origin, &mut report)
            .iter()
            .map(|l| (l.version.clone(), l))
            .collect();
        let id = format!(
            "oyzu:{}",
            core.names.first().map(String::as_str).unwrap_or(provider)
        );
        let mut versions = merge(&listed, previous(&origin), &now);
        keep_lines(&mut versions, core);
        withdraw(&mut versions, previous(&origin), withdrawn.get(id.as_str()));
        ids.insert(id.clone());
        if core.verified {
            // Records come from `oyzu tools evidence --provider`, with the
            // record id `core:<provider>` the index carries as the origin.
            let mut chosen = core_candidates(&versions, previous(&origin), core, &cfg.verified);
            for v in &chosen {
                wants.push(Want {
                    due: due(&origin, v),
                    rank: rank_of(&origin),
                    tool: tools.len(),
                    tag: v.clone(),
                    version: v.clone(),
                });
            }
            // Settled versions an older oyzu could not install on a platform
            // this one can, checked once per oyzu revision.
            for v in recheck(&versions, &cfg.verified.recheck_platforms) {
                let checked = attempts
                    .get(&origin, &v)
                    .is_some_and(|a| a.engine.as_deref() == engine_rev);
                if !checked && !chosen.contains(&v) {
                    chosen.push(v.clone());
                    wants.push(Want {
                        due: Due::Retry,
                        rank: rank_of(&origin),
                        tool: tools.len(),
                        tag: v.clone(),
                        version: v,
                    });
                }
            }
            // Settled versions the publisher has repaired since.
            let newest: BTreeMap<String, Vec<u64>> = listed
                .iter()
                .filter(|(_, l)| !l.repair.is_empty())
                .map(|(v, l)| (v.clone(), l.repair.clone()))
                .collect();
            for v in versions.iter().filter(|v| repaired_since(v, &newest)) {
                if !chosen.contains(&v.version) {
                    chosen.push(v.version.clone());
                    wants.push(Want {
                        due: due(&origin, &v.version),
                        rank: rank_of(&origin),
                        tool: tools.len(),
                        tag: v.version.clone(),
                        version: v.version.clone(),
                    });
                }
            }
            repairs.insert(origin.clone(), newest);
            sources.insert(tools.len(), PendingSource::Provider(provider.clone()));
        } else {
            for v in &mut versions {
                v.sets.clear();
            }
        }
        tools.push(Tool {
            id,
            origin,
            serving_class: serving.class,
            source_mirror: serving.source_mirror,
            versions,
        });
    }

    for package in registry::packages(&registry_bytes)? {
        let origin = aqua_id(&package.name);
        let is_launch = launch.contains(&package.name);
        if !wanted(&origin)
            || (!is_launch && !cfg.discovery.source_kinds.contains(&package.source_kind))
        {
            continue;
        }
        let serving = serving_for_tool(&origin, inputs.config.serving.tools.get(&origin));
        if serving.class == ServingClass::Excluded {
            report.excluded.push(origin);
            continue;
        }
        let mut id = canonical_id(
            &package.name,
            curated.get(&package.name).map(String::as_str),
        );
        if ids.contains(&id) {
            let long = format!("oyzu:{}", package.name.to_ascii_lowercase());
            report
                .id_conflicts
                .push(format!("{origin}: {id} is taken, using {long}"));
            id = long;
        }
        if !index::valid_id(&id) || !ids.insert(id.clone()) {
            report
                .id_conflicts
                .push(format!("{origin}: no usable id ({id}); left out"));
            continue;
        }
        let prev = previous(&origin);
        let tags = listing_for(&inputs.listing, &origin, &mut report);
        let normalized = normalize(&snapshot, &package.name, tags);
        // The newest tag wins when two tags normalize alike (`v1.0`, `1.0`).
        let mut tag_of: BTreeMap<String, String> = BTreeMap::new();
        let mut listed: Vec<(String, &Listed)> = Vec::new();
        for l in tags {
            if let Some(n) = normalized.get(&l.version) {
                if !tag_of.contains_key(n) {
                    tag_of.insert(n.clone(), l.version.clone());
                    listed.push((n.clone(), l));
                }
            }
        }
        let mut versions = merge(&listed, prev, &now);
        keep_newest(&mut versions, cfg.discovery.max_versions);
        withdraw(&mut versions, prev, withdrawn.get(id.as_str()));
        if !is_launch {
            for v in &mut versions {
                v.sets.clear();
            }
        } else {
            // Verify versions with no verified records yet: on a tool's first
            // run only the newest few, afterwards every new version.
            for v in candidates(&versions, prev, &cfg.verified, cfg.verified.backfill, &[]) {
                if let Some(tag) = tag_of.get(&v) {
                    wants.push(Want {
                        due: due(&origin, &v),
                        rank: rank_of(&origin),
                        tool: tools.len(),
                        tag: tag.clone(),
                        version: v,
                    });
                }
            }
            sources.insert(tools.len(), PendingSource::Package(package.name.clone()));
        }
        tools.push(Tool {
            id,
            origin,
            serving_class: serving.class,
            source_mirror: serving.source_mirror,
            versions,
        });
    }

    // New versions first (a tool's first records, then new releases), then
    // retries that are due; within each, core providers and the launch set in
    // order, newest version first. Recent failures wait for their retry day.
    report.waiting_retry = wants.iter().filter(|w| w.due == Due::Wait).count();
    wants.retain(|w| w.due != Due::Wait);
    wants.sort_by_key(|w| (w.due, w.rank));
    report.deferred += wants
        .len()
        .saturating_sub(cfg.verified.max_versions_per_run);
    wants.truncate(cfg.verified.max_versions_per_run);
    let mut pending: Vec<Pending> = Vec::new();
    for w in wants {
        // Python's earlier releases are verified another way, so they are
        // pending on their own.
        let earlier = |tag: &str| {
            matches!(&sources[&w.tool], PendingSource::Provider(p) if p == "python")
                && inputs.listing.earlier_python.contains_key(tag)
        };
        match pending
            .iter_mut()
            .find(|p| p.tool == w.tool && earlier(&p.tags[0]) == earlier(&w.tag))
        {
            Some(p) => {
                p.tags.push(w.tag);
                p.versions.push(w.version);
            }
            None => pending.push(Pending {
                tool: w.tool,
                source: match &sources[&w.tool] {
                    PendingSource::Package(p) => PendingSource::Package(p.clone()),
                    PendingSource::Provider(p) => PendingSource::Provider(p.clone()),
                },
                tags: vec![w.tag],
                versions: vec![w.version],
            }),
        }
    }

    let mut engine: Option<Value> = None;
    if let Some(oyzu) = &inputs.oyzu {
        std::fs::create_dir_all(&inputs.work)?;
        for p in &pending {
            let tool = &mut tools[p.tool];
            let result = match &p.source {
                PendingSource::Package(package) => resolve::resolve_and_verify(
                    oyzu,
                    &inputs.registry_path,
                    &cfg.aqua_registry,
                    package,
                    &p.tags,
                    &cfg.platforms,
                    &inputs.work,
                ),
                // Versions only an earlier publisher release ships.
                PendingSource::Provider(provider)
                    if provider == "python"
                        && inputs.listing.earlier_python.contains_key(&p.tags[0]) =>
                {
                    resolve::earlier_python_evidence(
                        oyzu,
                        &p.tags,
                        &inputs.listing.earlier_python,
                        &cfg.platforms,
                        &inputs.work,
                    )
                }
                PendingSource::Provider(provider) => resolve::provider_evidence(
                    oyzu,
                    provider,
                    &p.tags,
                    &cfg.platforms,
                    &inputs.work,
                ),
            };
            let doc = match result {
                Ok(d) => d,
                Err(e) => {
                    report
                        .verification_failed
                        .push(format!("{}: {e:#}", tool.origin));
                    let reason: String = format!("{e:#}").chars().take(300).collect();
                    for v in &p.versions {
                        attempts.failed(&tool.origin, v, inputs.now, engine_rev, reason.clone());
                    }
                    continue;
                }
            };
            // A set this job wrote itself names this job, not the engine.
            if doc["engine"]["name"] != env!("CARGO_PKG_NAME") {
                engine.get_or_insert_with(|| doc["engine"].clone());
            }
            let mut by_version: BTreeMap<String, Vec<Value>> = BTreeMap::new();
            for record in doc["sets"].as_array().into_iter().flatten() {
                let normalized = record["version"]["normalized"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                by_version
                    .entry(normalized)
                    .or_default()
                    .push(record.clone());
            }
            let mut updated = BTreeSet::new();
            for v in &mut tool.versions {
                if let Some(mut records) = by_version.remove(&v.version) {
                    updated.insert(v.version.clone());
                    // A platform that verified before keeps its published
                    // record; a retry only fills in the ones that did not. A
                    // later repair release replaces it, which review stops
                    // for a person.
                    for r in &mut records {
                        if let Some(old) = v
                            .sets
                            .iter()
                            .find(|o| o["platform"] == r["platform"] && index::record_verified(o))
                            .filter(|o| keeps_published(o, r))
                        {
                            *r = old.clone();
                        }
                    }
                    records.sort_by(|a, b| a["platform"].as_str().cmp(&b["platform"].as_str()));
                    v.sets = records;
                    report.verified_this_run += 1;
                    if index::complete(v) && recheckable(&tool.origin, v) {
                        // Remember the check so this oyzu does not repeat it.
                        attempts.failed(
                            &tool.origin,
                            &v.version,
                            inputs.now,
                            engine_rev,
                            "this oyzu does not install it on a rechecked platform".into(),
                        );
                    } else if repairs
                        .get(&tool.origin)
                        .is_some_and(|n| repaired_since(v, n))
                    {
                        attempts.failed(
                            &tool.origin,
                            &v.version,
                            inputs.now,
                            engine_rev,
                            "a platform has no verified record of the newest repair release".into(),
                        );
                    } else if index::complete(v) {
                        attempts.clear(&tool.origin, &v.version);
                    } else {
                        let reason = failure_reason(&v.sets);
                        report
                            .verification_failed
                            .push(format!("{} {}: {reason}", tool.origin, v.version));
                        attempts.failed(&tool.origin, &v.version, inputs.now, engine_rev, reason);
                    }
                }
            }
            for v in &p.versions {
                if !updated.contains(v) {
                    attempts.failed(
                        &tool.origin,
                        v,
                        inputs.now,
                        engine_rev,
                        "oyzu returned no record for this version".into(),
                    );
                }
            }
        }
    } else {
        report.deferred += pending.iter().map(|p| p.tags.len()).sum::<usize>();
    }

    // Records are kept for the newest versions only, which bounds the single
    // index file. An organization that approved an older version keeps the
    // digest it adopted; dropping records never adds trust, so it is routine.
    // A core provider that counts by release line keeps them per line. A
    // withdrawn version keeps its records and does not count, so clients can
    // still match a digest to it.
    for tool in &mut tools {
        let core = tool
            .origin
            .strip_prefix("core:")
            .and_then(|p| cfg.core.get(p));
        let keep = core
            .and_then(|c| c.keep_records)
            .unwrap_or(cfg.verified.keep_records);
        keep_records(tool, keep, core);
        // A source archive goes with the records it backs, and only for a
        // tool that still needs one.
        for v in &mut tool.versions {
            if !tool.source_mirror || v.sets.is_empty() {
                v.source = None;
            }
        }
    }

    // Forget failures for versions that are verified now, withdrawn (never
    // retried) or left the index.
    {
        let by_origin: BTreeMap<&str, &Tool> =
            tools.iter().map(|t| (t.origin.as_str(), t)).collect();
        attempts.retain(|origin, version| {
            by_origin.get(origin).is_some_and(|t| {
                t.versions.iter().any(|v| {
                    v.version == version
                        && v.withdrawn.is_none()
                        && (!index::complete(v)
                            || recheckable(origin, v)
                            || repairs.get(origin).is_some_and(|n| repaired_since(v, n)))
                })
            }) || inputs.only.as_ref().is_some_and(|o| !o.contains(origin))
        });
    }

    tools.sort_by(|a, b| a.id.cmp(&b.id));
    let engine = engine
        .or_else(|| inputs.previous.as_ref().map(|p| p.engine.clone()))
        .unwrap_or_else(|| {
            json!({
                "name": "oyzu",
                "version": ENGINE_FALLBACK_VERSION,
                "evaluator_digest": oyzu_recipe::evaluator_digest()
            })
        });
    report.tools = tools.len();
    report.versions = tools.iter().map(|t| t.versions.len()).sum();
    report.verified_records = tools
        .iter()
        .flat_map(|t| &t.versions)
        .flat_map(|v| &v.sets)
        .filter(|r| r["tier"] == "verified")
        .count();
    let index = Index {
        format: index::FORMAT,
        kind: index::KIND.into(),
        // Never stamped here: `stamp` adds these to the release copy only.
        serial: None,
        expires: None,
        engine,
        snapshot: Snapshot {
            source: cfg.aqua_registry.source.clone(),
            tag: Some(cfg.aqua_registry.tag.clone()),
            commit: cfg.aqua_registry.commit.clone(),
            form: snapshot.form.to_owned(),
            digest: cfg.aqua_registry.digest.clone(),
        },
        tools,
    };
    index.check()?;
    report.withdrawn = index
        .tools
        .iter()
        .flat_map(|t| &t.versions)
        .filter(|v| v.withdrawn.is_some())
        .count();
    report.withdrawals_not_indexed = inputs.config.withdrawn.not_indexed(&index);
    Ok((index, report, attempts))
}

#[cfg(test)]
mod tests {
    use super::{
        canonical_id, core_candidates, failure_reason, keep_lines, keep_newest, keep_records,
        looks_like_version,
    };
    use crate::config::{CoreProvider, Verified};
    use crate::index::{DateSource, Released, ServingClass, Tool, Version};
    use serde_json::json;

    fn version(v: &str, verified: bool) -> Version {
        Version {
            version: v.into(),
            released: Released {
                time: "2025-09-01T00:00:00Z".into(),
                source: DateSource::Publisher,
            },
            sets: if verified {
                vec![json!({"tier": "verified", "status": "resolved"})]
            } else {
                vec![]
            },
            source: None,
            withdrawn: None,
        }
    }

    fn node() -> CoreProvider {
        CoreProvider {
            names: vec!["node".into()],
            max_versions: 2,
            verified: true,
            line: Some(1),
            keep_records: Some(2),
            oldest: Some("20".into()),
            backfill: None,
            pin: Vec::new(),
        }
    }

    const VERIFIED: Verified = Verified {
        backfill: 1,
        max_versions_per_run: 150,
        keep_records: 10,
        include_prereleases: false,
        retry_after_days: 7,
        recheck_platforms: Vec::new(),
    };

    #[test]
    fn helm_3_stays_with_four_newer_lines() {
        let config = crate::config::Config::load(std::path::Path::new("config")).unwrap();
        let helm = &config.index.core["helm"];
        let mut versions = ["4.3.0", "4.2.0", "4.1.0", "4.0.0", "3.16.0", "3.15.0"]
            .map(|v| version(v, false))
            .to_vec();
        keep_lines(&mut versions, helm);
        let kept: Vec<_> = versions.iter().map(|v| v.version.as_str()).collect();
        assert_eq!(kept, ["4.3.0", "4.2.0", "4.1.0", "4.0.0", "3.16.0"]);
    }

    #[test]
    fn adding_a_release_line_preserves_existing_lines() {
        let config = crate::config::Config::load(std::path::Path::new("config")).unwrap();
        let go = &config.index.core["go"];
        let mut versions = ["1.27.0", "1.26.0", "1.25.0", "1.24.0"]
            .map(|v| version(v, false))
            .to_vec();
        keep_lines(&mut versions, go);
        let mut next = vec![version("1.28.0", false)];
        next.extend(versions.clone());
        keep_lines(&mut next, go);
        assert_eq!(next[1..], versions);
    }

    #[test]
    fn release_lines_keep_their_own_versions_and_backfill() {
        let names = |vs: &[Version]| vs.iter().map(|v| v.version.clone()).collect::<Vec<_>>();
        let listed = [
            "24.9.0", "24.8.0", "24.7.0", "22.20.0", "22.19.0", "20.19.5", "9.11.2",
        ];
        let mut versions: Vec<Version> = listed.iter().map(|v| version(v, false)).collect();
        keep_lines(&mut versions, &node());
        assert_eq!(
            names(&versions),
            ["24.9.0", "24.8.0", "22.20.0", "22.19.0", "20.19.5"]
        );

        // Line 24 has records; line 22 was listed before but never got any.
        // By line, 22 gets its backfill while 24 verifies only its new release.
        let previous = Tool {
            id: "oyzu:node".into(),
            origin: "core:node".into(),
            serving_class: ServingClass::Direct,
            source_mirror: false,
            versions: vec![
                version("24.8.0", true),
                version("22.20.0", false),
                version("22.19.0", false),
            ],
        };
        let versions = vec![
            version("24.9.0", false),
            version("24.8.0", true),
            version("22.20.0", false),
            version("22.19.0", false),
        ];
        assert_eq!(
            core_candidates(&versions, Some(&previous), &node(), &VERIFIED),
            ["24.9.0", "22.20.0"]
        );
        // A provider's own backfill reaches older releases, also in a line
        // that already has records.
        let mut deep = node();
        deep.backfill = Some(2);
        assert_eq!(
            core_candidates(&versions, Some(&previous), &deep, &VERIFIED),
            // The helper's records for 24.8.0 aren't settled, so it is retried.
            ["24.9.0", "22.20.0", "24.8.0", "22.19.0"]
        );
        // Counted overall, the newer line's records leave 22 without any.
        let mut flat = node();
        flat.line = None;
        flat.oldest = None;
        flat.keep_records = None;
        assert_eq!(
            core_candidates(&versions, Some(&previous), &flat, &VERIFIED),
            ["24.9.0"]
        );
    }

    #[test]
    fn pins_survive_version_limits_and_receive_backfill() {
        for line in [None, Some(2)] {
            let core = CoreProvider {
                names: vec!["dotnet".into()],
                max_versions: 1,
                verified: true,
                line,
                keep_records: None,
                oldest: line.map(|_| "11.0".into()),
                backfill: None,
                pin: vec!["10.0.400".into(), "10.0.401".into()],
            };
            let mut versions: Vec<_> = [
                "13.0.2", "13.0.1", "12.0.1", "11.0.1", "10.0.402", "10.0.401", "10.0.400",
            ]
            .into_iter()
            .map(|v| version(v, false))
            .collect();
            keep_lines(&mut versions, &core);
            let names: Vec<_> = versions.iter().map(|v| v.version.as_str()).collect();
            let expected = if line.is_some() {
                vec!["13.0.2", "12.0.1", "11.0.1", "10.0.401", "10.0.400"]
            } else {
                vec!["13.0.2", "10.0.401", "10.0.400"]
            };
            assert_eq!(names, expected);
            // Already-listed pins with empty records still need backfill.
            let previous = Tool {
                id: "oyzu:dotnet".into(),
                origin: "core:dotnet".into(),
                serving_class: ServingClass::Direct,
                source_mirror: false,
                versions: versions.clone(),
            };
            for v in versions
                .iter_mut()
                .filter(|v| !core.pin.contains(&v.version))
            {
                v.sets = vec![json!({"tier": "verified", "verified": {"status": "ok"}})];
            }
            assert_eq!(
                core_candidates(&versions, Some(&previous), &core, &VERIFIED),
                ["10.0.401", "10.0.400"]
            );
        }
    }

    #[test]
    fn preview_builds_do_not_crowd_out_releases() {
        let mut versions: Vec<Version> = (0..40)
            .map(|i| format!("2026.9.{i}-pr5241.1"))
            .chain(["0.4.115".to_owned(), "0.4.114".to_owned()])
            .map(|v| {
                let released = json!({"time": "2026-10-01", "source": "publisher"});
                serde_json::from_value(json!({"version": v, "released": released, "sets": []}))
                    .unwrap()
            })
            .collect();
        keep_newest(&mut versions, 6);
        let kept: Vec<_> = versions.iter().map(|v| v.version.as_str()).collect();
        assert_eq!(kept.len(), 6);
        assert_eq!(&kept[5..], ["0.4.115"]);
    }

    #[test]
    fn release_tags_look_like_versions_and_others_do_not() {
        for v in [
            "1.2.3",
            "2025-08-13T08-35-41Z",
            "RELEASE.2025-08-13T08-35-41Z",
        ] {
            assert!(looks_like_version(v), "{v}");
        }
        for v in [
            "nightly-2025",
            "chart-3.9.1",
            "pkg/v3.1.0",
            "@biomejs/biome@2.0.0",
            "lsp.x",
        ] {
            assert!(!looks_like_version(v), "{v}");
        }
    }

    #[test]
    fn a_failed_version_reports_its_first_failed_check() {
        let records = [json!({
            "platform": "linux/amd64/gnu",
            "verified": {"results": [
                {"evidence": "checksum#0", "outcome": "verified", "detail": null},
                {"evidence": "github-attestation#0", "outcome": "failed", "detail": "no inline bundle"}
            ]}
        })];
        assert_eq!(
            failure_reason(&records),
            "linux/amd64/gnu github-attestation#0: no inline bundle"
        );
        assert_eq!(failure_reason(&[]), "no record reached the verified tier");
    }

    #[test]
    fn ids_use_the_curated_name_then_the_package() {
        assert_eq!(canonical_id("cli/cli", Some("gh")), "oyzu:gh");
        assert_eq!(
            canonical_id("BurntSushi/ripgrep", None),
            "oyzu:burntsushi/ripgrep"
        );
    }

    #[test]
    fn pins_keep_records_without_using_the_retention_budget() {
        for line in [None, Some(2)] {
            let core: crate::config::CoreProvider = toml::from_str(
                "names = ['dotnet']\nmax_versions = 1\nverified = true\npin = ['10.0.403', '10.0.400']"
            ).unwrap();
            let core = crate::config::CoreProvider { line, ..core };
            let versions = ["10.0.403", "10.0.402", "10.0.401", "10.0.400"].map(|version| {
                serde_json::json!({
                    "version": version,
                    "released": {"time": "2026-11-01T00:00:00Z", "source": "publisher"},
                    "sets": [{"tier": "verified", "verified": {"status": "ok"}}]
                })
            });
            let mut tool: Tool = serde_json::from_value(serde_json::json!({
                "id": "oyzu:dotnet", "origin": "core:dotnet", "serving_class": "direct",
                "versions": versions
            }))
            .unwrap();
            keep_records(&mut tool, 1, Some(&core));
            let retained: Vec<_> = tool
                .versions
                .iter()
                .filter(|v| !v.sets.is_empty())
                .map(|v| v.version.as_str())
                .collect();
            assert_eq!(retained, ["10.0.403", "10.0.402", "10.0.400"]);
        }
    }
}
