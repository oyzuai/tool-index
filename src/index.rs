//! The index document (`index.json`, format 1). The contract is owned by the
//! oyzu client: `docs/contracts/tools-v1/tool-index.schema.json` (oyzu PR
//! #186). This is the producer's model of it and must stay field-for-field
//! compatible, because the client parses with `deny_unknown_fields`.
//!
//! Artifact-set records are carried as the JSON `oyzu tools evidence`
//! emitted, untouched, so their digests still recompute.
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;

pub const FORMAT: u32 = 1;
pub const KIND: &str = "tool-index";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Index {
    pub format: u32,
    pub kind: String,
    /// Release counter, stamped on the published copy only (see
    /// `crate::stamp`). The committed `index/index.json` never carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<u64>,
    /// RFC 3339 UTC expiry, stamped with `serial`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
    /// The `engine` object of the artifact-set documents the records came from.
    pub engine: Value,
    pub snapshot: Snapshot,
    pub tools: Vec<Tool>,
}

/// The same object as an artifact-set document's `snapshot`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub source: String,
    pub tag: Option<String>,
    pub commit: Option<String>,
    pub form: String,
    pub digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Tool {
    /// Canonical id: `oyzu:<name>` or `oyzu:<owner>/<repo>`.
    pub id: String,
    /// Where the records came from (`aqua:<package>`, `core:<provider>`);
    /// every record's `tool.id` equals it.
    pub origin: String,
    pub serving_class: ServingClass,
    /// The license is copyleft and the tool is served from Oyzu's host, so a
    /// copy may be served only beside its source archive: a proxy serves a
    /// version without `source` directly from upstream instead.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub source_mirror: bool,
    /// Newest first.
    pub versions: Vec<Version>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub enum ServingClass {
    Cache,
    CacheSourceAvailable,
    Direct,
    Excluded,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Version {
    /// Normalized: no tag prefix, no leading `v`; equals each record's
    /// `version.normalized`.
    pub version: String,
    pub released: Released,
    /// One record per platform, sorted by platform. Empty for tools at the
    /// discovery tier and for versions whose records have aged out.
    pub sets: Vec<Value>,
    /// The upstream source archive for this version, fetched and hashed by
    /// the job, for tools with `source_mirror`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    /// Set when people withdrew the version (`config/withdrawn.toml`). It
    /// keeps its records, so a client can match a digest to it and refuse it
    /// by name; resolving a constraint skips it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withdrawn: Option<Withdrawn>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Withdrawn {
    /// Why, for the people the client refuses: 1 to
    /// [`MAX_WITHDRAWN_REASON`] characters.
    pub reason: String,
}

/// Longest withdrawal reason, in characters.
pub const MAX_WITHDRAWN_REASON: usize = 512;

/// A withdrawal reason is non-empty and at most [`MAX_WITHDRAWN_REASON`]
/// characters.
pub fn valid_withdrawn_reason(reason: &str) -> bool {
    !reason.is_empty() && reason.chars().count() <= MAX_WITHDRAWN_REASON
}

/// A source archive a proxy mirrors beside a copyleft binary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Source {
    /// https URL of the archive.
    pub url: String,
    /// `sha256:<hex>` of the bytes the job downloaded.
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Released {
    pub time: String,
    pub source: DateSource,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum DateSource {
    /// The publisher dated the release.
    Publisher,
    /// The first job run that saw the version (decided 2026-10-10).
    FirstSeen,
}

/// `oyzu:<name>` or `oyzu:<owner>/<repo>[/<name>]`: at most three lowercase
/// segments of `[a-z0-9._-]`, as the JSON schema requires.
pub fn valid_id(id: &str) -> bool {
    id.strip_prefix("oyzu:").is_some_and(|rest| {
        let segments: Vec<&str> = rest.split('/').collect();
        segments.len() <= 3
            && segments.iter().all(|s| {
                !s.is_empty()
                    && *s != "."
                    && *s != ".."
                    && s.bytes().all(|b| {
                        b.is_ascii_lowercase()
                            || b.is_ascii_digit()
                            || matches!(b, b'.' | b'_' | b'-')
                    })
            })
    })
}

impl Index {
    pub fn read(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let index: Index = serde_json::from_slice(&bytes)
            .with_context(|| format!("parsing {}", path.display()))?;
        index.check()?;
        Ok(index)
    }

    /// The client's structural rules, so the job never publishes a file the
    /// client would refuse. Digest recomputation is left to the client and to
    /// `oyzu tools evidence`, which produced the records.
    pub fn check(&self) -> Result<()> {
        ensure!(
            self.format == FORMAT && self.kind == KIND,
            "not a format-1 tool index"
        );
        let mut previous: Option<&str> = None;
        for tool in &self.tools {
            ensure!(valid_id(&tool.id), "{:?} is not an oyzu: tool id", tool.id);
            ensure!(
                previous.is_none_or(|p| p < tool.id.as_str()),
                "tools are not sorted by id, or {} is listed twice",
                tool.id
            );
            previous = Some(&tool.id);
            ensure!(
                tool.serving_class != ServingClass::Excluded,
                "{} is excluded and must not be indexed",
                tool.id
            );
            let mut seen = BTreeSet::new();
            for v in &tool.versions {
                ensure!(
                    !v.version.is_empty() && seen.insert(&v.version),
                    "{} lists {:?} twice or empty",
                    tool.id,
                    v.version
                );
                if let Some(s) = &v.source {
                    ensure!(
                        tool.source_mirror
                            && s.url.starts_with("https://")
                            && s.sha256.len() == 71
                            && s.sha256.starts_with("sha256:"),
                        "{} {} has a malformed source, or one without source_mirror",
                        tool.id,
                        v.version
                    );
                }
                if let Some(w) = &v.withdrawn {
                    ensure!(
                        valid_withdrawn_reason(&w.reason),
                        "{} {} has a withdrawal reason that is empty or over {} characters",
                        tool.id,
                        v.version,
                        MAX_WITHDRAWN_REASON
                    );
                }
                let mut platform: Option<&str> = None;
                for r in &v.sets {
                    let p = r["platform"].as_str().unwrap_or_default();
                    ensure!(
                        platform.is_none_or(|q| q < p),
                        "{} {} records are not sorted by platform",
                        tool.id,
                        v.version
                    );
                    platform = Some(p);
                    ensure!(
                        r["tool"]["id"] == tool.origin.as_str()
                            && r["version"]["normalized"] == v.version.as_str(),
                        "a {} {} record names {} {}",
                        tool.id,
                        v.version,
                        r["tool"]["id"],
                        r["version"]["normalized"]
                    );
                }
            }
        }
        Ok(())
    }

    /// Stable bytes: one field per line and a trailing newline, so the reviewed
    /// pull request shows a readable diff. One space of indentation keeps the
    /// file further below the 100 MB that GitHub accepts.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let format = serde_json::ser::PrettyFormatter::with_indent(b" ");
        self.serialize(&mut serde_json::Serializer::with_formatter(
            &mut out, format,
        ))?;
        out.push(b'\n');
        Ok(out)
    }

    /// Whether this is a published copy carrying `serial` or `expires`.
    pub fn stamped(&self) -> bool {
        self.serial.is_some() || self.expires.is_some()
    }

    /// The same document without `serial` and `expires`: what review compares.
    pub fn unstamped(&self) -> Index {
        Index {
            serial: None,
            expires: None,
            ..self.clone()
        }
    }

    pub fn by_origin(&self, origin: &str) -> Option<&Tool> {
        self.tools.iter().find(|t| t.origin == origin)
    }

    pub fn tool(&self, id: &str) -> Option<&Tool> {
        self.tools
            .binary_search_by(|t| t.id.as_str().cmp(id))
            .ok()
            .map(|i| &self.tools[i])
    }
}

/// A pre-release version (`1.2.0-rc.1`), as the client decides it.
pub fn prerelease(version: &str) -> bool {
    let core = word_prefix(version).map_or(version, |(_, rest)| rest);
    !date_version(core) && core.contains('-')
}

/// A version spelled `WORD.<number>…`, as MinIO tags every release
/// (`RELEASE.2025-08-13T08-35-41Z`): the word and the rest.
pub fn word_prefix(version: &str) -> Option<(&str, &str)> {
    let (word, rest) = version.split_once('.')?;
    (!word.is_empty()
        && word.bytes().all(|b| b.is_ascii_alphabetic())
        && rest.bytes().next().is_some_and(|b| b.is_ascii_digit()))
    .then_some((word, rest))
}

/// A release named by its date, `2025-08-13` or `2025-08-13T08-35-41Z`,
/// whose hyphens are not a pre-release suffix.
fn date_version(v: &str) -> bool {
    let b = v.as_bytes();
    let digits =
        |r: std::ops::Range<usize>| b.get(r).is_some_and(|s| s.iter().all(u8::is_ascii_digit));
    b.len() >= 10
        && digits(0..4)
        && b[4] == b'-'
        && digits(5..7)
        && b[7] == b'-'
        && digits(8..10)
        && (b.len() == 10
            || (b[10] == b'T'
                && b[11..]
                    .iter()
                    .all(|c| c.is_ascii_digit() || matches!(c, b'-' | b':' | b'Z'))))
}

/// Whether a version's bytes were checked: a verified record, or only
/// `unsupported` records (nothing to download).
pub fn verified(v: &Version) -> bool {
    v.sets.iter().any(|r| r["tier"] == "verified")
        || (!v.sets.is_empty() && v.sets.iter().all(|r| r["status"] == "unsupported"))
}

/// Whether a record's bytes passed verification.
pub fn record_verified(r: &Value) -> bool {
    r["tier"] == "verified" && r["verified"]["status"] == "ok"
}

/// Whether every platform of a version is settled: verified, or
/// `unsupported` (the recipe ships nothing for it). A version with some
/// platforms still at the discovery tier is retried like a failed one.
pub fn complete(v: &Version) -> bool {
    !v.sets.is_empty()
        && v.sets
            .iter()
            .all(|r| record_verified(r) || r["status"] == "unsupported")
}

/// Whether a version has records on one of `platforms` that say the oyzu
/// which wrote them does not install the tool there (`PLATFORM_UNSUPPORTED`).
/// A newer oyzu may, so the job checks these again (`verified.recheck_platforms`).
pub fn engine_unsupported(v: &Version, platforms: &[String]) -> bool {
    v.sets.iter().any(|r| {
        r["status"] == "unsupported"
            && r["reason"]["code"] == "PLATFORM_UNSUPPORTED"
            && r["platform"]
                .as_str()
                .is_some_and(|p| platforms.iter().any(|q| q == p))
    })
}

/// Hosts that many publishers share and that no rule below reads. A download
/// from one of them never counts as a known place.
const UNREAD_HOSTS: [&str; 8] = [
    "bitbucket.org",
    "codeberg.org",
    "codeload.github.com",
    "ghcr.io",
    "gitlab.com",
    "raw.githubusercontent.com",
    "s3.amazonaws.com",
    "storage.googleapis.com",
];

/// Where a download comes from: its host, or the publisher's own part of a
/// host that many share. On github.com that is a repository's release files,
/// or its tagged source, never a commit or an attachment: anyone can put those
/// under another's repository. An address no rule reads is its own place, so
/// it never matches a known one.
pub fn place(address: &str) -> String {
    let odd = || format!("{address:?}");
    let Ok(url) = url::Url::parse(address) else {
        return odd();
    };
    let plain = url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none();
    let Some(host) = url.host_str().filter(|_| plain) else {
        return odd();
    };
    let path: Vec<&str> = url.path().split('/').skip(1).collect();
    match (host, path.as_slice()) {
        // A tag may hold slashes: `@biomejs/biome@2.6.10`.
        ("github.com", [owner, repo, "releases", "download", rest @ ..])
            if rest.len() >= 2 && ![owner, repo].iter().any(|s| s.is_empty()) =>
        {
            format!("github.com/{owner}/{repo}").to_ascii_lowercase()
        }
        ("github.com", [owner, repo, "archive", "refs", "tags", tag, ..])
            if ![owner, repo, tag].iter().any(|s| s.is_empty()) =>
        {
            format!("github.com/{owner}/{repo}{TAGGED_SOURCE}").to_ascii_lowercase()
        }
        ("api.github.com", ["repos", owner, repo, "releases", ..])
            if ![owner, repo].iter().any(|s| s.is_empty()) =>
        {
            format!("api.github.com/repos/{owner}/{repo}").to_ascii_lowercase()
        }
        // npm tells names apart by case.
        ("registry.npmjs.org", [scope, name, "-", _]) if scope.starts_with('@') => {
            format!("registry.npmjs.org/{scope}/{name}")
        }
        ("registry.npmjs.org", [name, "-", _]) if !name.is_empty() => {
            format!("registry.npmjs.org/{name}")
        }
        ("github.com" | "api.github.com" | "registry.npmjs.org", _) => odd(),
        _ if UNREAD_HOSTS.contains(&host) => odd(),
        _ => host.to_owned(),
    }
}

/// Ends the [`place`] of a repository's tagged source archives.
pub const TAGGED_SOURCE: &str = "/archive/refs/tags";

/// Every place a record downloads from, for the review rule on new ones.
pub fn record_places(record: &Value) -> BTreeSet<String> {
    record["urls"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|u| place(u["url"].as_str().unwrap_or_default()))
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn dated_releases_are_not_prereleases() {
        use super::prerelease;
        assert!(prerelease("1.3.0-rc.1"));
        assert!(!prerelease("1.3.0"));
        assert!(!prerelease("RELEASE.2025-08-13T08-35-41Z"));
        assert!(!prerelease("2025-08-13T08-35-41Z"));
        assert!(!prerelease("2025-08-13"));
        assert!(prerelease("2025-08-13-beta"));
        assert!(prerelease("RELEASE.1.0-rc1"));
    }

    use super::*;

    #[test]
    fn places() {
        let known = place("https://github.com/acme/tool/releases/download/v1/t.tar.gz");
        assert_eq!(known, "github.com/acme/tool");
        for (address, expected) in [
            (
                "https://GitHub.com/Acme/Tool/releases/download/v2/x",
                "github.com/acme/tool",
            ),
            (
                "https://github.com/acme/tool/releases/download/@acme/tool@1/x",
                "github.com/acme/tool",
            ),
            (
                "https://github.com/acme/tool/archive/refs/tags/v1.tar.gz",
                "github.com/acme/tool/archive/refs/tags",
            ),
            (
                "https://api.github.com/repos/acme/tool/releases/tags/v1",
                "api.github.com/repos/acme/tool",
            ),
            ("https://nodejs.org/dist/v1/n.zip", "nodejs.org"),
            (
                "https://registry.npmjs.org/npm/-/npm-11.21.1.tgz",
                "registry.npmjs.org/npm",
            ),
            (
                "https://registry.npmjs.org/@acme/tool/-/tool-1.tgz",
                "registry.npmjs.org/@acme/tool",
            ),
        ] {
            assert_eq!(place(address), expected);
        }
        for other in [
            "https://github.com/evil/tool/releases/download/v1/t.tar.gz",
            "https://github.com/acme/tool/releases/download/../../../../evil/tool/releases/download/v1/x",
            "https://github.com/acme/tool/archive/0123456789abcdef0123456789abcdef01234567.tar.gz",
            "https://github.com/acme/tool/files/1/x.zip",
            "https://github.com//acme/tool/releases/download/v1/x",
            "https://github.com/acme/tool%2fx/releases/download/v1/x",
            "https://github.com:444/acme/tool/releases/download/v1/x",
            "https://github.com@evil.example/acme/tool/releases/download/v1/x",
            "https://acme@github.com/acme/tool/releases/download/v1/x",
            "http://github.com/acme/tool/releases/download/v1/x",
            "github.com/acme/tool",
            "",
        ] {
            assert_ne!(place(other), known, "{other}");
        }
        // Never the same place twice.
        for host in ["raw.githubusercontent.com", "gitlab.com", "ghcr.io"] {
            let at = |file: &str| place(&format!("https://{host}/acme/tool/{file}"));
            assert_ne!(at("a"), at("b"));
        }
        assert_ne!(
            place("https://registry.npmjs.org/Tool/-/t-1.tgz"),
            place("https://registry.npmjs.org/tool/-/t-1.tgz")
        );
    }

    #[test]
    fn ids() {
        assert!(valid_id("oyzu:terraform"));
        assert!(valid_id("oyzu:kubernetes/kubernetes/kubectl"));
        assert!(valid_id("oyzu:burntsushi/ripgrep"));
        assert!(!valid_id("oyzu:BurntSushi/ripgrep"));
        assert!(!valid_id("oyzu:burntsushi/RipGrep"));
        assert!(!valid_id("aqua:cli/cli"));
        assert!(!valid_id("oyzu:a/b/c/d"));
        assert!(!valid_id("oyzu:../x"));
    }
}
