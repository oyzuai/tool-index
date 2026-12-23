//! Python versions from python-build-standalone's earlier releases.
//!
//! A python-build-standalone release carries one patch of each minor, and
//! `oyzu tools evidence --provider python` reads only the current release. A
//! project that pins an older patch (`3.12.5`) needs a record from the newest
//! release that shipped it. This module finds that release and writes the
//! discovery record; `oyzu tools evidence --set` then downloads the archive and
//! checks it against that release's `SHA256SUMS`, as for a registry package.
use anyhow::{ensure, Context, Result};
use oyzu_recipe::{
    domain_digest, record_digests, Archive, ArchiveFile, Digests, Document, Engine, Evidence,
    Reason, Record, Release, SnapshotInfo, Status, Tier, Tool, UrlEntry, VersionInfo,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

pub const REPOSITORY: &str = "astral-sh/python-build-standalone";
/// The first release with `install_only` archives in one `SHA256SUMS` file.
const FIRST_TAG: &str = "20220227";
/// The rules oyzu's own Python records are built with: same archive, same layout.
const RULES: &[u8] = b"core:python\0python-build-standalone-install-only\0p1";
/// Index platforms and the publisher's names for them.
const TRIPLES: [(&str, &str); 5] = [
    ("linux/amd64/gnu", "x86_64-unknown-linux-gnu"),
    ("linux/arm64/gnu", "aarch64-unknown-linux-gnu"),
    ("darwin/arm64/native", "aarch64-apple-darwin"),
    ("darwin/amd64/native", "x86_64-apple-darwin"),
    ("windows/amd64/msvc", "x86_64-pc-windows-msvc"),
];

/// The newest earlier release that ships a version.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Earlier {
    pub tag: String,
    /// Index platforms it has an archive for.
    pub platforms: BTreeSet<String>,
    /// SHA-256 of the release's `SHA256SUMS`.
    pub snapshot: String,
}

impl Earlier {
    /// The release day; its tag is the date.
    pub fn date(&self) -> String {
        let (year, rest) = self.tag.split_at(4);
        let (month, day) = rest.split_at(2);
        format!("{year}-{month}-{day}T00:00:00Z")
    }
}

pub fn valid_tag(tag: &str) -> bool {
    tag.len() == 8 && tag.bytes().all(|b| b.is_ascii_digit())
}

pub fn checksums_url(tag: &str) -> String {
    format!("https://github.com/{REPOSITORY}/releases/download/{tag}/SHA256SUMS")
}

/// Release tags before `current` that can hold usable archives, newest first,
/// from `git ls-remote --tags --refs` output.
pub fn earlier_tags(ls_remote: &str, current: &str) -> Vec<String> {
    let mut tags: Vec<String> = ls_remote
        .lines()
        .filter_map(|l| l.rsplit_once("refs/tags/"))
        .map(|(_, tag)| tag.trim().to_owned())
        .filter(|t| valid_tag(t) && (FIRST_TAG..current).contains(&t.as_str()))
        .collect();
    tags.sort_by(|a, b| b.cmp(a));
    tags
}

/// The index platforms each exact version has an `install_only` archive for.
pub fn shipped(tag: &str, sums: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut found: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for name in sums.lines().filter_map(|l| l.split_whitespace().nth(1)) {
        let Some((version, triple)) = name
            .strip_prefix("cpython-")
            .and_then(|r| r.strip_suffix("-install_only.tar.gz"))
            .and_then(|r| r.split_once('+'))
            .and_then(|(v, r)| Some((v, r.strip_prefix(tag)?.strip_prefix('-')?)))
        else {
            continue;
        };
        let platform = TRIPLES.iter().find(|(_, t)| *t == triple);
        if let (true, Some((platform, _))) = (crate::config::exact_release(version), platform) {
            found
                .entry(version.to_owned())
                .or_default()
                .insert((*platform).to_owned());
        }
    }
    found
}

/// Adds what release `tag` ships to `out`. Call newest release first: a version
/// keeps the first release seen, unless a later call has more platforms for it.
/// A version without a Linux x86-64 archive is left out.
pub fn add(tag: &str, sums: &str, out: &mut BTreeMap<String, Earlier>) {
    let snapshot = format!("sha256:{}", oyzu_recipe::sha256_hex(sums.as_bytes()));
    for (version, platforms) in shipped(tag, sums) {
        let better = out
            .get(&version)
            .is_none_or(|known| known.platforms.len() < platforms.len());
        if better && platforms.contains("linux/amd64/gnu") {
            out.insert(
                version,
                Earlier {
                    tag: tag.to_owned(),
                    platforms,
                    snapshot: snapshot.clone(),
                },
            );
        }
    }
}

/// The discovery records of `versions`, for `oyzu tools evidence --set`.
pub fn discovery(
    versions: &[String],
    earlier: &BTreeMap<String, Earlier>,
    platforms: &[String],
) -> Result<Document> {
    let mut sets = Vec::new();
    for version in versions {
        let release = earlier
            .get(version)
            .with_context(|| format!("no python-build-standalone release ships {version}"))?;
        ensure!(valid_tag(&release.tag), "invalid tag {:?}", release.tag);
        for platform in platforms {
            sets.push(record(version, release, platform)?);
        }
    }
    let snapshots: String = earlier.values().map(|e| e.snapshot.as_str()).collect();
    Ok(Document {
        format: 1,
        kind: "artifact-sets".into(),
        engine: Engine {
            name: env!("CARGO_PKG_NAME").into(),
            version: env!("CARGO_PKG_VERSION").into(),
            evaluator_digest: oyzu_recipe::evaluator_digest(),
        },
        snapshot: SnapshotInfo {
            source: format!("https://github.com/{REPOSITORY}"),
            tag: None,
            commit: None,
            form: "merged-file".into(),
            digest: format!("sha256:{}", oyzu_recipe::sha256_hex(snapshots.as_bytes())),
        },
        supplements: None,
        limits: BTreeMap::new(),
        sets,
    })
}

fn record(version: &str, release: &Earlier, platform: &str) -> Result<Record> {
    let tag = &release.tag;
    let mut record = Record {
        tool: Tool {
            id: "core:python".into(),
            name: "python".into(),
            publisher: "Astral (python-build-standalone)".into(),
            repository: Some(REPOSITORY.into()),
        },
        source_kind: "github_release".into(),
        version: VersionInfo {
            requested: version.into(),
            normalized: version.into(),
            source: "requested".into(),
            branch: None,
        },
        platform: platform.into(),
        status: Status::Unsupported,
        reason: None,
        urls: vec![],
        archive: None,
        evidence: vec![],
        release: Release {
            time: None,
            precision: None,
            source: "none".into(),
        },
        recipe_digest: domain_digest("oyzu.provider", RULES),
        snapshot_digest: release.snapshot.clone(),
        tier: Tier::Discovery,
        verified: None,
        digests: Digests {
            declared: String::new(),
            full: String::new(),
        },
    };
    let triple = TRIPLES
        .iter()
        .find(|(p, _)| *p == platform && release.platforms.contains(platform));
    if let Some((_, triple)) = triple {
        let name = format!("cpython-{version}+{tag}-{triple}-install_only.tar.gz");
        let (minor, _) = version.rsplit_once('.').context("exact version")?;
        record.status = Status::Resolved;
        record.urls = vec![
            UrlEntry {
                role: "artifact".into(),
                url: format!("https://github.com/{REPOSITORY}/releases/download/{tag}/{name}"),
            },
            UrlEntry {
                role: "checksum".into(),
                url: checksums_url(tag),
            },
        ];
        record.archive = Some(Archive {
            format: "tar.gz".into(),
            layout_kind: "tar.gz".into(),
            files: vec![ArchiveFile {
                name: "python".into(),
                src: if platform.starts_with("windows/") {
                    "python/python.exe".into()
                } else {
                    format!("python/bin/python{minor}")
                },
                origin: "default".into(),
            }],
        });
        record.evidence = vec![Evidence {
            id: "checksum#0".into(),
            method: "checksum".into(),
            subject: "artifact".into(),
            origin: "recipe".into(),
            lock_kind: "digest-only".into(),
            uses: vec!["checksum".into()],
            params: json!({"algorithm": "sha256", "entry_name": name}),
            egress_hosts: vec![],
            supplement: None,
        }];
    } else {
        record.reason = Some(Reason {
            code: "NO_PLATFORM_ARTIFACT".into(),
            detail: Some(format!(
                "python-build-standalone {tag} has no Python {version} for {platform}"
            )),
        });
    }
    let (declared, full) = record_digests(&record);
    record.digests = Digests { declared, full };
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sums(tag: &str, version: &str, triples: &[&str]) -> String {
        triples
            .iter()
            .map(|t| {
                format!(
                    "{}  cpython-{version}+{tag}-{t}-install_only.tar.gz\n",
                    "a".repeat(64)
                )
            })
            .collect()
    }

    #[test]
    fn earlier_tags_are_dates_before_the_current_release() {
        let refs = "1\trefs/tags/20210101\n2\trefs/tags/20240814\n3\trefs/tags/20250115\n\
                    4\trefs/tags/20261215\n5\trefs/tags/latest\n";
        assert_eq!(earlier_tags(refs, "20261215"), ["20250115", "20240814"]);
    }

    #[test]
    fn a_version_uses_its_newest_and_most_complete_release() {
        let all: Vec<&str> = TRIPLES.iter().map(|(_, t)| *t).collect();
        let mut out = BTreeMap::new();
        add(
            "20250115",
            &(sums("20250115", "3.12.8", &all) + &sums("20250115", "3.9.1", &all[1..2])),
            &mut out,
        );
        add(
            "20240909",
            &(sums("20240909", "3.12.8", &all) + &sums("20240909", "3.12.6", &all[..4])),
            &mut out,
        );
        add("20240814", &sums("20240814", "3.12.6", &all), &mut out);
        assert_eq!(out["3.12.8"].tag, "20250115");
        assert_eq!(out["3.12.6"].tag, "20240814", "it has every platform");
        assert_eq!(out["3.12.6"].date(), "2024-08-14T00:00:00Z");
        assert!(!out.contains_key("3.9.1"), "no Linux x86-64 archive");
    }

    #[test]
    fn records_name_the_archive_and_say_what_is_missing() {
        let mut earlier = BTreeMap::new();
        let text = sums("20240224", "3.12.2", &["x86_64-unknown-linux-gnu"]);
        add("20240224", &text, &mut earlier);
        let platforms = ["linux/amd64/gnu".into(), "windows/amd64/msvc".into()];
        let doc = discovery(&["3.12.2".into()], &earlier, &platforms).unwrap();
        let [linux, windows] = &doc.sets[..] else {
            panic!("two records")
        };
        assert_eq!(
            linux.urls[0].url,
            "https://github.com/astral-sh/python-build-standalone/releases/download/20240224/cpython-3.12.2+20240224-x86_64-unknown-linux-gnu-install_only.tar.gz"
        );
        assert_eq!(
            linux.archive.as_ref().unwrap().files[0].src,
            "python/bin/python3.12"
        );
        assert_eq!(windows.status, Status::Unsupported);
        assert_eq!(
            windows.reason.as_ref().unwrap().code,
            "NO_PLATFORM_ARTIFACT"
        );
        assert!(discovery(&["3.12.99".into()], &earlier, &platforms).is_err());
    }
}
