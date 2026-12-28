//! Listing upstream versions. `oyzu tools resolve` needs exact versions and
//! never lists them, so the job lists them here and writes a listing file
//! that `build` consumes. Listing is the only network step besides evidence.
//!
//! Sources:
//! - GitHub GraphQL (production): releases with publish dates, or tags for
//!   `version_source: github_tag` packages, batched many repositories per
//!   query so a daily run fits the Actions token's rate limit.
//! - `git ls-remote` (fallback, no token): tags only, no dates.
//! - Adoptium for the Java core provider; the Node.js dist catalog, the Go
//!   download catalog and python-build-standalone's current release for the
//!   Node, Go and Python core providers; Apache's Maven and Ant archives, Gradle's
//!   version catalog and the npm registry for Maven, Gradle, npm and pnpm (the
//!   same feeds the CLI reads); and the publisher's git tags for Helm, kubectl,
//!   k3d, Liquibase, Tailscale and Rust, whose CLI installs ask the publisher
//!   only for one exact version.
//! - Zig's download catalog for stable native Zig releases.
use crate::python::{self, Earlier};
use crate::registry::Package;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::Semaphore;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Listing {
    pub listed_at: String,
    /// Keyed by tool id.
    pub tools: BTreeMap<String, ToolListing>,
    /// Python versions the publisher's current release no longer ships, and
    /// the earlier release that has each.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub earlier_python: BTreeMap<String, Earlier>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ToolListing {
    pub source: String,
    /// Newest first, as the source orders them.
    pub versions: Vec<Listed>,
    /// Set when listing failed; `build` then keeps the previous versions.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Listed {
    pub version: String,
    pub published_at: Option<String>,
    pub prerelease: bool,
    /// What follows the first three numbers in the publisher's newest repair
    /// release of this version: `[1]` for Java 21.0.13.1, which oyzu names
    /// 21.0.13, and `[0, 2]` for 27.0.1.0.2.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repair: Vec<u64>,
}

pub fn aqua_id(package: &str) -> String {
    format!("aqua:{package}")
}

/// Pre-release by SemVer shape, for sources that do not say (tags).
pub fn looks_prerelease(tag: &str) -> bool {
    let t = tag.rsplit('/').next().unwrap_or(tag);
    let t = t.trim_start_matches(|c: char| !c.is_ascii_digit());
    match t.split_once('-') {
        Some((core, pre)) => {
            core.split('.')
                .all(|p| p.chars().all(|c| c.is_ascii_digit()))
                && pre.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        }
        None => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Mode {
    Releases,
    Tags,
}

fn mode(p: &Package) -> Mode {
    if p.version_source.as_deref() == Some("github_tag") {
        Mode::Tags
    } else {
        Mode::Releases
    }
}

/// Repositories to list, each with the packages that share it.
fn by_repository(packages: &[Package]) -> BTreeMap<(String, Mode), Vec<String>> {
    let mut out: BTreeMap<(String, Mode), Vec<String>> = BTreeMap::new();
    for p in packages {
        if let Some(repo) = &p.repository {
            out.entry((repo.clone(), mode(p)))
                .or_default()
                .push(p.name.clone());
        }
    }
    out
}

fn graphql_string(s: &str) -> String {
    serde_json::to_string(s).expect("strings serialize")
}

fn batch_query(batch: &[(String, Mode)]) -> String {
    let mut q = String::from("query {\n");
    for (i, (repo, mode)) in batch.iter().enumerate() {
        let (owner, name) = repo.split_once('/').unwrap_or((repo, ""));
        let body = match mode {
            Mode::Releases => "releases(first: 100, orderBy: {field: CREATED_AT, direction: DESC}) { nodes { tagName publishedAt isPrerelease isDraft } }",
            Mode::Tags => "refs(refPrefix: \"refs/tags/\", first: 100, orderBy: {field: TAG_COMMIT_DATE, direction: DESC}) { nodes { name } }",
        };
        q.push_str(&format!(
            "  r{i}: repository(owner: {}, name: {}) {{ {body} }}\n",
            graphql_string(owner),
            graphql_string(name)
        ));
    }
    q.push_str("  rateLimit { remaining resetAt }\n}\n");
    q
}

fn parse_batch_node(node: &Value, mode: Mode) -> Vec<Listed> {
    match mode {
        Mode::Releases => node["releases"]["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| !r["isDraft"].as_bool().unwrap_or(false))
            .filter_map(|r| {
                Some(Listed {
                    version: r["tagName"].as_str()?.to_owned(),
                    published_at: r["publishedAt"].as_str().map(str::to_owned),
                    prerelease: r["isPrerelease"].as_bool().unwrap_or(false),
                    repair: Vec::new(),
                })
            })
            .collect(),
        Mode::Tags => node["refs"]["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r["name"].as_str())
            .map(|t| Listed {
                version: t.to_owned(),
                published_at: None,
                prerelease: looks_prerelease(t),
                repair: Vec::new(),
            })
            .collect(),
    }
}

/// Lists through the GitHub GraphQL API, `batch` repositories per query.
pub async fn list_github(
    packages: &[Package],
    endpoint: &str,
    token: &str,
    batch: usize,
) -> Result<BTreeMap<String, ToolListing>> {
    let client = reqwest::Client::builder()
        .user_agent("oyzu-tool-index")
        .timeout(std::time::Duration::from_secs(120))
        .build()?;
    let repos = by_repository(packages);
    let keys: Vec<(String, Mode)> = repos.keys().cloned().collect();
    let mut out = BTreeMap::new();
    for chunk in keys.chunks(batch.max(1)) {
        let response = client
            .post(endpoint)
            .bearer_auth(token)
            .json(&json!({ "query": batch_query(chunk) }))
            .send()
            .await
            .context("GitHub GraphQL request")?;
        let status = response.status();
        let body: Value = response.json().await.context("GitHub GraphQL response")?;
        if !status.is_success() {
            bail!("GitHub GraphQL returned HTTP {status}: {body}");
        }
        // Per-repository errors (renamed or deleted repositories) arrive in
        // `errors` with a path; the rest of the batch still has data.
        let mut failed: BTreeMap<String, String> = BTreeMap::new();
        for e in body["errors"].as_array().into_iter().flatten() {
            if let Some(alias) = e["path"][0].as_str() {
                failed.insert(
                    alias.to_owned(),
                    e["message"].as_str().unwrap_or("error").to_owned(),
                );
            }
        }
        for (i, key) in chunk.iter().enumerate() {
            let alias = format!("r{i}");
            let node = &body["data"][&alias];
            let listing = if node.is_null() {
                ToolListing {
                    source: source_name(key.1).into(),
                    versions: Vec::new(),
                    error: Some(
                        failed
                            .get(&alias)
                            .cloned()
                            .unwrap_or_else(|| "not found".into()),
                    ),
                }
            } else {
                ToolListing {
                    source: source_name(key.1).into(),
                    versions: parse_batch_node(node, key.1),
                    error: None,
                }
            };
            for package in &repos[key] {
                out.insert(aqua_id(package), listing.clone());
            }
        }
    }
    Ok(out)
}

fn source_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Releases => "github-releases",
        Mode::Tags => "github-tags",
    }
}

/// Whether a GraphQL error is an owner's IP allow list refusing the token.
/// Those repositories are listed again with `git ls-remote`.
pub fn is_ip_allow_list(message: &str) -> bool {
    message.contains("IP allow list")
}

/// Parses `git ls-remote --tags --refs` output.
pub fn parse_ls_remote(output: &str) -> Vec<Listed> {
    let mut tags: Vec<Listed> = output
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter_map(|(_, r)| r.strip_prefix("refs/tags/"))
        .map(|t| Listed {
            version: t.to_owned(),
            published_at: None,
            prerelease: looks_prerelease(t),
            repair: Vec::new(),
        })
        .collect();
    // No dates: order by version, newest first, so `max_versions` keeps the
    // newest. Tags that are not versions sort last.
    tags.sort_by_key(|t| std::cmp::Reverse(sort_key(&t.version)));
    tags
}

pub fn sort_key(tag: &str) -> (bool, Vec<u64>, String) {
    let t = tag.rsplit('/').next().unwrap_or(tag);
    let digits = t.trim_start_matches(|c: char| !c.is_ascii_digit());
    let core = digits.split(['-', '+']).next().unwrap_or("");
    let parts: Option<Vec<u64>> = core.split('.').map(|p| p.parse().ok()).collect();
    match parts {
        // A release sorts above its pre-releases: `true` for no suffix.
        Some(p) if !p.is_empty() => (
            true,
            p,
            if digits.len() == core.len() {
                "~".into()
            } else {
                digits[core.len()..].to_owned()
            },
        ),
        _ => (false, Vec::new(), tag.to_owned()),
    }
}

/// Lists tags with `git ls-remote`, which needs no token and no API access.
pub async fn list_git(
    packages: &[Package],
    parallel: usize,
) -> Result<BTreeMap<String, ToolListing>> {
    let repos = by_repository(packages);
    let sem = Arc::new(Semaphore::new(parallel.max(1)));
    let mut tasks = Vec::new();
    for ((repo, _), names) in repos {
        let sem = sem.clone();
        tasks.push(tokio::spawn(async move {
            let _permit = sem.acquire_owned().await.expect("semaphore open");
            let result = tokio::process::Command::new("git")
                .args([
                    "ls-remote",
                    "--tags",
                    "--refs",
                    &format!("https://github.com/{repo}"),
                ])
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .await;
            let listing = match result {
                Ok(o) if o.status.success() => ToolListing {
                    source: "git-tags".into(),
                    versions: parse_ls_remote(&String::from_utf8_lossy(&o.stdout)),
                    error: None,
                },
                Ok(o) => ToolListing {
                    source: "git-tags".into(),
                    versions: Vec::new(),
                    error: Some(String::from_utf8_lossy(&o.stderr).trim().to_owned()),
                },
                Err(e) => ToolListing {
                    source: "git-tags".into(),
                    versions: Vec::new(),
                    error: Some(e.to_string()),
                },
            };
            (names, listing)
        }));
    }
    let mut out = BTreeMap::new();
    for t in tasks {
        let (names, listing) = t.await?;
        for n in names {
            out.insert(aqua_id(&n), listing.clone());
        }
    }
    Ok(out)
}

/// Java (Eclipse Temurin) GA releases from the Adoptium API, back to the major
/// `oldest`.
pub async fn list_adoptium(base: &str, oldest: u64) -> Result<ToolListing> {
    let client = reqwest::Client::builder()
        .user_agent("oyzu-tool-index")
        .build()?;
    let mut releases: Vec<Value> = Vec::new();
    for page in 0..ADOPTIUM_PAGES {
        let url = format!(
            "{base}/v3/info/release_versions?release_type=ga&vendor=eclipse&image_type=jdk&page={page}&page_size={ADOPTIUM_PAGE}&sort_order=DESC"
        );
        let mut body: Value = client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let found = match body["versions"].take() {
            Value::Array(found) => found,
            _ => bail!("Adoptium's page {page} has no list of versions"),
        };
        let last =
            found.len() < ADOPTIUM_PAGE || found.iter().any(|v| !java_line_listed(v, oldest));
        releases.extend(found);
        if last {
            return Ok(parse_adoptium(&json!({ "versions": releases }), oldest));
        }
    }
    bail!("Adoptium lists more than {ADOPTIUM_PAGES} pages of releases")
}

/// Releases per page: the most Adoptium gives.
const ADOPTIUM_PAGE: usize = 50;
/// Far more than Adoptium has, so that a list without an end stops.
const ADOPTIUM_PAGES: usize = 20;

fn java_line_listed(release: &Value, oldest: u64) -> bool {
    release["major"].as_u64().is_none_or(|m| m >= oldest)
}

/// The numbers after the first three in a Java version such as
/// `21.0.13.1+2-LTS`. None when it is not a version.
pub fn java_repair(version: &str) -> Option<Vec<u64>> {
    let numbers = version.split(['+', '-']).next()?;
    let numbers: Vec<u64> = numbers
        .split('.')
        .map(|n| n.parse().ok())
        .collect::<Option<_>>()?;
    Some(numbers.get(3..).unwrap_or_default().to_vec())
}

/// The repair numbers of one release in Adoptium's list. `patch` holds only
/// the fourth number; the version text also has a fifth.
fn adoptium_repair(release: &Value) -> Vec<u64> {
    let patch = release["patch"].as_u64().filter(|n| *n > 0);
    let text = release["openjdk_version"].as_str().and_then(java_repair);
    text.unwrap_or_default().max(patch.into_iter().collect())
}

pub fn parse_adoptium(body: &Value, oldest: u64) -> ToolListing {
    let mut versions: Vec<Listed> = Vec::new();
    let releases = body["versions"].as_array().into_iter().flatten();
    for v in releases.filter(|v| java_line_listed(v, oldest)) {
        let (Some(major), Some(minor), Some(security)) = (
            v["major"].as_u64(),
            v["minor"].as_u64(),
            v["security"].as_u64(),
        ) else {
            continue;
        };
        let version = format!("{major}.{minor}.{security}");
        // Oyzu names a release by its first three numbers, so 21.0.13 and its
        // repair 21.0.13.1 are one version here: keep the highest repair.
        let repair = adoptium_repair(v);
        match versions.iter_mut().find(|l| l.version == version) {
            Some(l) => l.repair = std::mem::take(&mut l.repair).max(repair),
            None => versions.push(Listed {
                version,
                published_at: None,
                prerelease: false,
                repair,
            }),
        }
    }
    ToolListing {
        source: "adoptium".into(),
        versions,
        error: None,
    }
}

async fn get(url: &str, max: usize) -> Result<Vec<u8>> {
    let client = reqwest::Client::builder()
        .user_agent("oyzu-tool-index")
        .build()?;
    let body = client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    anyhow::ensure!(body.len() <= max, "{url} is larger than {max} bytes");
    Ok(body.to_vec())
}

// The check lives in `config` so the release tool, which includes `config.rs`
// by path but not this module, can validate pins with it.
pub(crate) use crate::config::exact_release;

fn listing(source: &str, versions: Vec<Listed>) -> ToolListing {
    ToolListing {
        source: source.into(),
        versions,
        error: None,
    }
}

pub const NODE_CATALOG: &str = "https://nodejs.org/dist/index.json";
pub(crate) const DOTNET_METADATA: &str =
    "https://builds.dotnet.microsoft.com/dotnet/release-metadata";
pub const GO_CATALOG: &str = "https://go.dev/dl/?mode=json&include=all";
pub const PYTHON_RELEASE: &str = "https://raw.githubusercontent.com/astral-sh/python-build-standalone/latest-release/latest-release.json";
pub const ZIG_CATALOG: &str = "https://ziglang.org/download/index.json";

/// SDK versions, never runtime release versions. Only canonical Microsoft
/// channel URLs are followed; evidence collection owns archive admission.
pub async fn list_dotnet() -> Result<ToolListing> {
    const BASE: &str = DOTNET_METADATA;
    let index: Value =
        serde_json::from_slice(&get(&format!("{BASE}/releases-index.json"), 1 << 20).await?)?;
    let mut versions = BTreeMap::new();
    for channel in index["releases-index"]
        .as_array()
        .context("missing .NET release index")?
    {
        let name = channel["channel-version"]
            .as_str()
            .context("missing .NET channel")?;
        if !exact_release(&format!("{name}.0")) {
            continue;
        }
        let url = format!("{BASE}/{name}/releases.json");
        anyhow::ensure!(
            channel["releases.json"] == url,
            "unexpected .NET channel URL"
        );
        let feed: Value = serde_json::from_slice(&get(&url, 64 << 20).await?)?;
        for sdk in parse_dotnet(&feed)?.versions {
            versions.entry(sdk.version.clone()).or_insert(sdk);
        }
    }
    let mut versions: Vec<_> = versions.into_values().collect();
    versions.sort_by_key(|v| std::cmp::Reverse(sort_key(&v.version)));
    Ok(listing("builds.dotnet.microsoft.com", versions))
}

pub fn parse_dotnet(feed: &Value) -> Result<ToolListing> {
    let mut versions = BTreeMap::new();
    for release in feed["releases"]
        .as_array()
        .context("missing .NET releases")?
    {
        let date = release["release-date"]
            .as_str()
            .filter(|d| d.parse::<jiff::civil::Date>().is_ok())
            .map(|d| format!("{d}T00:00:00Z"));
        for sdk in release["sdks"]
            .as_array()
            .into_iter()
            .flatten()
            .chain(release.get("sdk"))
        {
            let version = sdk["version"]
                .as_str()
                .context("missing .NET SDK version")?;
            if exact_release(version) {
                versions.entry(version.to_owned()).or_insert(Listed {
                    version: version.into(),
                    published_at: date.clone(),
                    prerelease: false,
                    repair: Vec::new(),
                });
            }
        }
    }
    let mut versions: Vec<_> = versions.into_values().collect();
    versions.sort_by_key(|v| std::cmp::Reverse(sort_key(&v.version)));
    Ok(listing("builds.dotnet.microsoft.com", versions))
}

/// Stable Zig releases from the same publisher catalog the CLI reads.
/// Platform archives and checksums remain owned by provider evidence.
pub async fn list_zig(url: &str) -> Result<ToolListing> {
    let body: Value = serde_json::from_slice(&get(url, 8 << 20).await?)?;
    Ok(parse_zig(&body))
}

pub fn parse_zig(body: &Value) -> ToolListing {
    let mut versions: Vec<Listed> = body
        .as_object()
        .into_iter()
        .flatten()
        // Match the client's canonical stable MAJOR.MINOR.PATCH keys:
        // no master, dev, pre-release, build suffix, or leading zeroes.
        .filter(|(version, _)| {
            exact_release(version)
                && version
                    .split('.')
                    .all(|p| p.parse::<u64>().is_ok() && (p == "0" || !p.starts_with('0')))
        })
        .map(|(version, release)| Listed {
            version: version.to_owned(),
            published_at: release["date"]
                .as_str()
                .filter(|d| d.parse::<jiff::civil::Date>().is_ok())
                .map(|d| format!("{d}T00:00:00Z")),
            prerelease: false,
            repair: Vec::new(),
        })
        .collect();
    versions.sort_by_key(|l| std::cmp::Reverse(sort_key(&l.version)));
    listing("ziglang.org", versions)
}

/// Node.js releases from the dist catalog, with their release days.
pub async fn list_node(url: &str) -> Result<ToolListing> {
    let body: Value = serde_json::from_slice(&get(url, 16 << 20).await?)?;
    Ok(parse_node(&body))
}

pub fn parse_node(body: &Value) -> ToolListing {
    let versions = body
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let version = r["version"].as_str()?.strip_prefix('v')?;
            exact_release(version).then(|| Listed {
                version: version.to_owned(),
                published_at: r["date"]
                    .as_str()
                    .filter(|d| d.parse::<jiff::civil::Date>().is_ok())
                    .map(|d| format!("{d}T00:00:00Z")),
                prerelease: false,
                repair: Vec::new(),
            })
        })
        .collect();
    listing("nodejs.org", versions)
}

/// Stable Go releases from the full download catalog (`go1.25.1`; releases
/// without a patch number, such as `go1.20`, are not installable versions).
pub async fn list_go(url: &str) -> Result<ToolListing> {
    let body: Value = serde_json::from_slice(&get(url, 16 << 20).await?)?;
    Ok(parse_go(&body))
}

pub fn parse_go(body: &Value) -> ToolListing {
    let versions = body
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["stable"].as_bool() == Some(true))
        .filter_map(|r| {
            let version = r["version"].as_str()?.strip_prefix("go")?;
            exact_release(version).then(|| Listed {
                version: version.to_owned(),
                published_at: None,
                prerelease: false,
                repair: Vec::new(),
            })
        })
        .collect();
    listing("go.dev", versions)
}

/// The most a release's `SHA256SUMS` may hold.
const PYTHON_SUMS_MAX: usize = 8 << 20;

/// The python-build-standalone release triples the CLI installs; a version
/// is listed only when the release ships it for all of them.
const PYTHON_TRIPLES: [&str; 4] = [
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
];

/// CPython versions in python-build-standalone's releases: the release pointer
/// names the current tag, whose `SHA256SUMS` lists the distributions. Versions
/// only an earlier release ships come with that release.
pub async fn list_python(pointer: &str) -> Result<(ToolListing, BTreeMap<String, Earlier>)> {
    let index: Value = serde_json::from_slice(&get(pointer, 64 << 10).await?)?;
    let tag = index["tag"]
        .as_str()
        .filter(|t| python::valid_tag(t))
        .context("the python-build-standalone release pointer names no tag")?;
    let prefix = index["asset_url_prefix"]
        .as_str()
        .context("the python-build-standalone release pointer names no asset location")?;
    let sums = get(&format!("{prefix}/SHA256SUMS"), PYTHON_SUMS_MAX).await?;
    let mut listed = parse_python(tag, &String::from_utf8_lossy(&sums));
    let mut earlier = BTreeMap::new();
    for (tag, sums) in earlier_python_sums(tag).await? {
        python::add(&tag, &sums, &mut earlier);
    }
    add_earlier_python(&mut listed, &mut earlier);
    Ok((listed, earlier))
}

/// Adds the versions only an earlier release ships. They carry no publisher
/// date, so a new one is dated when first seen: a release is named by its tag,
/// and an old-looking tag must not let a new version skip the client's wait.
fn add_earlier_python(listed: &mut ToolListing, earlier: &mut BTreeMap<String, Earlier>) {
    earlier.retain(|version, _| !listed.versions.iter().any(|l| l.version == *version));
    listed.versions.extend(earlier.keys().map(|version| Listed {
        version: version.clone(),
        published_at: None,
        prerelease: false,
        repair: Vec::new(),
    }));
    listed
        .versions
        .sort_by_key(|l| std::cmp::Reverse(sort_key(&l.version)));
}

/// `SHA256SUMS` of every python-build-standalone release before `current`,
/// newest first. A few tags have no such file. Any other failure, after three
/// tries, fails the listing: leaving a release out could pick a worse one.
async fn earlier_python_sums(current: &str) -> Result<Vec<(String, String)>> {
    let output = tokio::process::Command::new("git")
        .args([
            "ls-remote",
            "--tags",
            "--refs",
            &format!("https://github.com/{}", python::REPOSITORY),
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    let client = reqwest::Client::builder()
        .user_agent("oyzu-tool-index")
        .build()?;
    let limit = Arc::new(Semaphore::new(8));
    let mut tasks = Vec::new();
    for tag in python::earlier_tags(&String::from_utf8_lossy(&output.stdout), current) {
        let (client, limit) = (client.clone(), limit.clone());
        tasks.push(tokio::spawn(async move {
            let _permit = limit.acquire_owned().await.expect("semaphore open");
            let mut attempt = 1;
            loop {
                match earlier_sums(&client, &tag).await {
                    Ok(sums) => return anyhow::Ok(sums.map(|s| (tag, s))),
                    Err(e) if attempt == 3 => return Err(e),
                    Err(_) => tokio::time::sleep(std::time::Duration::from_secs(2 * attempt)).await,
                }
                attempt += 1;
            }
        }));
    }
    let mut out = Vec::new();
    for task in tasks {
        out.extend(task.await??);
    }
    Ok(out)
}

/// The `SHA256SUMS` of release `tag`, or `None` when it has no such file.
async fn earlier_sums(client: &reqwest::Client, tag: &str) -> Result<Option<String>> {
    let url = python::checksums_url(tag);
    let mut response = client.get(&url).send().await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    response.error_for_status_ref()?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
        anyhow::ensure!(
            body.len() <= PYTHON_SUMS_MAX,
            "{url} is larger than {PYTHON_SUMS_MAX} bytes"
        );
    }
    Ok(Some(String::from_utf8(body)?))
}

pub fn parse_python(tag: &str, sums: &str) -> ToolListing {
    let mut found: BTreeMap<String, usize> = BTreeMap::new();
    for name in sums.lines().filter_map(|l| l.split_whitespace().nth(1)) {
        let Some(rest) = name
            .strip_prefix("cpython-")
            .and_then(|r| r.strip_suffix("-install_only.tar.gz"))
        else {
            continue;
        };
        let Some((version, triple)) = rest.split_once('+').and_then(|(v, r)| {
            r.strip_prefix(tag)
                .and_then(|r| r.strip_prefix('-'))
                .map(|t| (v, t))
        }) else {
            continue;
        };
        if exact_release(version) && PYTHON_TRIPLES.contains(&triple) {
            *found.entry(version.to_owned()).or_default() += 1;
        }
    }
    let mut versions: Vec<Listed> = found
        .into_iter()
        .filter(|(_, n)| *n == PYTHON_TRIPLES.len())
        .map(|(version, _)| Listed {
            version,
            published_at: None,
            prerelease: false,
            repair: Vec::new(),
        })
        .collect();
    versions.sort_by_key(|l| std::cmp::Reverse(sort_key(&l.version)));
    listing("python-build-standalone", versions)
}

pub const MAVEN_LISTINGS: [&str; 2] = [
    "https://archive.apache.org/dist/maven/maven-3/",
    "https://archive.apache.org/dist/maven/maven-4/",
];
pub const ANT_LISTING: &str = "https://archive.apache.org/dist/ant/binaries/";
pub const GRADLE_CATALOG: &str = "https://services.gradle.org/versions/all";
pub const NPM_REGISTRY: &str = "https://registry.npmjs.org";

/// Maven releases from Apache's archive directory listings (`3.9.11/`).
pub async fn list_maven(urls: &[&str]) -> Result<ToolListing> {
    let mut pages = Vec::new();
    for url in urls {
        pages.push(String::from_utf8_lossy(&get(url, 1 << 20).await?).into_owned());
    }
    Ok(parse_maven(&pages))
}

pub fn parse_maven(pages: &[String]) -> ToolListing {
    let mut versions: Vec<Listed> = Vec::new();
    for page in pages {
        for part in page.split("href=\"").skip(1) {
            let Some(version) = part.split('"').next().and_then(|h| h.strip_suffix('/')) else {
                continue;
            };
            if exact_release(version) && !versions.iter().any(|l| l.version == version) {
                versions.push(Listed {
                    version: version.to_owned(),
                    published_at: None,
                    prerelease: false,
                    repair: Vec::new(),
                });
            }
        }
    }
    versions.sort_by_key(|l| std::cmp::Reverse(sort_key(&l.version)));
    listing("archive.apache.org", versions)
}

/// Ant releases from Apache's flat binaries listing, one
/// `apache-ant-<version>-bin.tar.gz` link per release (`.zip`, checksum and
/// signature siblings and pre-releases are not releases).
pub async fn list_ant(url: &str) -> Result<ToolListing> {
    let page = String::from_utf8_lossy(&get(url, 1 << 20).await?).into_owned();
    Ok(parse_ant(&page))
}

pub fn parse_ant(page: &str) -> ToolListing {
    let mut versions: Vec<Listed> = Vec::new();
    for part in page.split("href=\"").skip(1) {
        let Some(version) = part
            .split('"')
            .next()
            .and_then(|h| h.strip_prefix("apache-ant-"))
            .and_then(|h| h.strip_suffix("-bin.tar.gz"))
        else {
            continue;
        };
        if exact_release(version) && !versions.iter().any(|l| l.version == version) {
            versions.push(Listed {
                version: version.to_owned(),
                published_at: None,
                prerelease: false,
                repair: Vec::new(),
            });
        }
    }
    versions.sort_by_key(|l| std::cmp::Reverse(sort_key(&l.version)));
    listing("archive.apache.org", versions)
}

/// Final Gradle releases from Gradle's version catalog. Gradle names some
/// releases with two components (`8.14`), so those count as exact here.
pub async fn list_gradle(url: &str) -> Result<ToolListing> {
    let body: Value = serde_json::from_slice(&get(url, 8 << 20).await?)?;
    Ok(parse_gradle(&body))
}

pub fn parse_gradle(body: &Value) -> ToolListing {
    let flag = |r: &Value, k: &str| r[k].as_bool() == Some(true);
    let named = |r: &Value, k: &str| r[k].as_str().is_some_and(|s| !s.is_empty());
    let mut versions: Vec<Listed> = body
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| {
            !["snapshot", "nightly", "releaseNightly", "broken"]
                .iter()
                .any(|k| flag(r, k))
                && !named(r, "rcFor")
                && !named(r, "milestoneFor")
        })
        .filter_map(|r| {
            let version = r["version"].as_str()?;
            let parts: Vec<&str> = version.split('.').collect();
            let numeric = (2..=3).contains(&parts.len())
                && parts
                    .iter()
                    .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
            numeric.then(|| Listed {
                version: version.to_owned(),
                // `buildTime` is `20250704133624+0000`; the day is enough.
                published_at: r["buildTime"]
                    .as_str()
                    .and_then(|t| t.get(..8))
                    .and_then(|d| {
                        format!("{}-{}-{}", &d[..4], &d[4..6], &d[6..])
                            .parse::<jiff::civil::Date>()
                            .ok()
                    })
                    .map(|d| format!("{d}T00:00:00Z")),
                prerelease: false,
                repair: Vec::new(),
            })
        })
        .collect();
    versions.sort_by_key(|l| std::cmp::Reverse(sort_key(&l.version)));
    listing("services.gradle.org", versions)
}

/// The npm registry package whose versions list a package manager. pnpm
/// ships per-platform executables released together, so the linux/amd64
/// package lists them.
pub fn npm_package(provider: &str) -> Option<&'static str> {
    match provider {
        "npm" => Some("npm"),
        "pnpm" => Some("@pnpm/linux-x64"),
        _ => None,
    }
}

/// Releases of one npm registry package, from its abbreviated metadata.
pub async fn list_npm(registry: &str, package: &str) -> Result<ToolListing> {
    let client = reqwest::Client::builder()
        .user_agent("oyzu-tool-index")
        .build()?;
    let url = format!("{registry}/{}", package.replace('/', "%2f"));
    let body = client
        .get(&url)
        .header("accept", "application/vnd.npm.install-v1+json")
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    anyhow::ensure!(body.len() <= 64 << 20, "{url} is larger than 64 MiB");
    Ok(parse_npm(&serde_json::from_slice(&body)?))
}

pub fn parse_npm(body: &Value) -> ToolListing {
    let mut versions: Vec<Listed> = body["versions"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(v, _)| v.as_str())
        .filter(|v| exact_release(v))
        .map(|version| Listed {
            version: version.to_owned(),
            published_at: None,
            prerelease: false,
            repair: Vec::new(),
        })
        .collect();
    versions.sort_by_key(|l| std::cmp::Reverse(sort_key(&l.version)));
    listing("registry.npmjs.org", versions)
}

/// The repository whose release tags list a provider's versions, for the
/// providers whose CLI install asks the publisher only for one exact version.
pub fn tag_repository(provider: &str) -> Option<&'static str> {
    match provider {
        "helm" => Some("helm/helm"),
        "kubectl" => Some("kubernetes/kubernetes"),
        "k3d" => Some("k3d-io/k3d"),
        "liquibase" => Some("liquibase/liquibase"),
        "tailscale" => Some("tailscale/tailscale"),
        "rust" => Some("rust-lang/rust"),
        _ => None,
    }
}

/// Exact releases from a repository's tags (`git ls-remote`, no token).
pub async fn list_tags(provider: &str, repository: &str) -> Result<ToolListing> {
    let output = tokio::process::Command::new("git")
        .args([
            "ls-remote",
            "--tags",
            "--refs",
            &format!("https://github.com/{repository}"),
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(parse_tags(
        provider,
        &String::from_utf8_lossy(&output.stdout),
    ))
}

/// Tags that name an exact release (`v3.19.0`, Rust's `1.90.0`). Tailscale's
/// odd minors are its unstable track, which the CLI does not install.
pub fn parse_tags(provider: &str, output: &str) -> ToolListing {
    let versions = parse_ls_remote(output)
        .into_iter()
        .filter_map(|l| {
            let version = l.version.strip_prefix('v').unwrap_or(&l.version);
            let stable = provider != "tailscale"
                || version
                    .split('.')
                    .nth(1)
                    .and_then(|m| m.parse::<u64>().ok())
                    .is_some_and(|m| m % 2 == 0);
            (exact_release(version) && stable).then(|| Listed {
                version: version.to_owned(),
                published_at: None,
                prerelease: false,
                repair: Vec::new(),
            })
        })
        .collect();
    listing("git-tags", versions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prerelease_shapes() {
        assert!(looks_prerelease("v1.2.3-rc.1"));
        assert!(looks_prerelease("cli/v2.0.0-beta"));
        assert!(!looks_prerelease("v1.2.3"));
        assert!(!looks_prerelease("2024-01-01"));
    }

    #[test]
    fn ip_allow_list_errors_are_recognized() {
        assert!(is_ip_allow_list("Although you appear to have the correct authorization credentials, the `Shopify` organization has an IP allow list enabled, and your IP address is not permitted to access this resource."));
        assert!(!is_ip_allow_list(
            "Could not resolve to a Repository with the name 'RoseSecurity/Kuzco'."
        ));
    }

    #[test]
    fn ls_remote_sorts_newest_first() {
        let out = "a\trefs/tags/v1.9.0\nb\trefs/tags/v1.10.0\nc\trefs/tags/v1.10.0-rc.1\nd\trefs/tags/latest\n";
        let v: Vec<_> = parse_ls_remote(out)
            .into_iter()
            .map(|l| l.version)
            .collect();
        assert_eq!(v, ["v1.10.0", "v1.10.0-rc.1", "v1.9.0", "latest"]);
    }

    #[test]
    fn graphql_batch_groups_shared_repositories() {
        let p = |name: &str, repo: &str| Package {
            name: name.into(),
            source_kind: "http".into(),
            repository: Some(repo.into()),
            version_source: None,
        };
        let packages = [
            p("kubernetes/kubernetes/kubectl", "kubernetes/kubernetes"),
            p("kubernetes/kubernetes/kubeadm", "kubernetes/kubernetes"),
        ];
        let repos = by_repository(&packages);
        assert_eq!(repos.len(), 1);
        let q = batch_query(&repos.keys().cloned().collect::<Vec<_>>());
        assert!(q.contains("r0: repository(owner: \"kubernetes\", name: \"kubernetes\")"));
        let node = json!({"releases": {"nodes": [
            {"tagName": "v1.31.0", "publishedAt": "2024-08-13T00:00:00Z", "isPrerelease": false, "isDraft": false},
            {"tagName": "v1.32.0", "publishedAt": null, "isPrerelease": false, "isDraft": true}
        ]}});
        let listed = parse_batch_node(&node, Mode::Releases);
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].published_at.as_deref(),
            Some("2024-08-13T00:00:00Z")
        );
    }

    #[test]
    fn adoptium_versions_drop_the_build() {
        let body = json!({"versions": [
            {"major": 21, "minor": 0, "security": 8, "build": 9},
            {"major": 21, "minor": 0, "security": 8, "build": 7},
            {"major": 17, "minor": 0, "security": 16, "build": 8}
        ]});
        let l = parse_adoptium(&body, 17);
        assert_eq!(
            l.versions
                .iter()
                .map(|v| v.version.as_str())
                .collect::<Vec<_>>(),
            ["21.0.8", "17.0.16"]
        );
    }

    /// Answers each request with the body `page` gives for its page number.
    async fn adoptium(page: fn(usize) -> Value) -> Result<ToolListing> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", server.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = server.accept().await.unwrap();
                let mut request = vec![0; 4096];
                let n = socket.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..n]).into_owned();
                let number = request.split("&page=").nth(1).unwrap();
                let number = number.split('&').next().unwrap().parse().unwrap();
                let body = page(number).to_string();
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(head.as_bytes()).await.unwrap();
                socket.write_all(body.as_bytes()).await.unwrap();
            }
        });
        list_adoptium(&base, 17).await
    }

    #[tokio::test]
    async fn adoptium_lists_an_old_line_beyond_the_first_page() {
        let listed = adoptium(|page| {
            let one = |major, security| json!({"major": major, "minor": 0, "security": security});
            json!({"versions": match page {
                0 => (0..50).rev().map(|n| one(21, n)).collect::<Vec<_>>(),
                1 => (0..50).rev().map(|n| if n > 47 { one(17, n) } else { one(11, n) }).collect(),
                _ => panic!("nothing older is wanted"),
            }})
        })
        .await
        .unwrap();
        assert_eq!(listed.versions.len(), 52);
        assert_eq!(listed.versions[50].version, "17.0.49");
        assert_eq!(listed.versions[51].version, "17.0.48");
    }

    #[test]
    fn adoptium_lists_lines_back_to_the_oldest() {
        let release = |major: u64| json!({ "major": major, "minor": 0, "security": 1 });
        let body = json!({ "versions": [release(21), release(17), release(11), release(8)] });
        let listed = |oldest| -> Vec<_> {
            let versions = parse_adoptium(&body, oldest).versions;
            versions.into_iter().map(|v| v.version).collect()
        };
        assert_eq!(listed(17), ["21.0.1", "17.0.1"]);
        assert_eq!(listed(11), ["21.0.1", "17.0.1", "11.0.1"]);
    }

    #[tokio::test]
    async fn adoptium_without_a_list_is_an_error() {
        assert!(adoptium(|_| json!({"message": "busy"})).await.is_err());
    }

    #[test]
    fn adoptium_repair_releases_are_noted_on_their_version() {
        let body = json!({"versions": [
            {"major": 21, "minor": 0, "security": 13, "patch": 1, "build": 2},
            {"major": 21, "minor": 0, "security": 13, "build": 9},
            {"major": 21, "minor": 0, "security": 12, "patch": null, "build": 8},
            {"major": 27, "minor": 0, "security": 1, "openjdk_version": "27.0.1+9"},
            {"major": 27, "minor": 0, "security": 1, "patch": 0,
             "openjdk_version": "27.0.1.0.2+1-LTS"}
        ]});
        let listed: Vec<_> = parse_adoptium(&body, 17)
            .versions
            .into_iter()
            .map(|v| (v.version, v.repair))
            .collect();
        assert_eq!(
            listed,
            [
                ("21.0.13".into(), vec![1]),
                ("21.0.12".into(), vec![]),
                ("27.0.1".into(), vec![0, 2])
            ]
        );
    }

    #[test]
    fn earlier_python_versions_have_no_publisher_date() {
        let mut listed = listing("python-build-standalone", vec![]);
        let mut earlier = BTreeMap::new();
        let name = "cpython-3.9.99+20240815-x86_64-unknown-linux-gnu-install_only.tar.gz";
        let sums = format!("{}  {name}\n", "a".repeat(64));
        python::add("20240815", &sums, &mut earlier);
        add_earlier_python(&mut listed, &mut earlier);
        assert_eq!(listed.versions[0].version, "3.9.99");
        assert_eq!(listed.versions[0].published_at, None);
    }

    #[test]
    fn node_go_and_python_list_exact_stable_releases() {
        let node = parse_node(&json!([
            {"version": "v24.9.0", "date": "2025-09-25"},
            {"version": "v22.20.0", "date": "2025-09-24"},
            {"version": "v0.1.14", "date": "2011-08-26"},
            {"version": "nightly"}
        ]));
        assert_eq!(node.versions.len(), 3);
        assert_eq!(node.versions[1].version, "22.20.0");
        assert_eq!(
            node.versions[1].published_at.as_deref(),
            Some("2025-09-24T00:00:00Z")
        );

        let go = parse_go(&json!([
            {"version": "go1.26rc1", "stable": false},
            {"version": "go1.25.1", "stable": true},
            {"version": "go1.20", "stable": true}
        ]));
        let names: Vec<_> = go.versions.iter().map(|v| v.version.as_str()).collect();
        assert_eq!(names, ["1.25.1"]);

        let tag = "20250918";
        let mut sums = String::new();
        for triple in PYTHON_TRIPLES {
            for version in ["3.13.7", "3.9.23"] {
                sums.push_str(&format!(
                    "{}  cpython-{version}+{tag}-{triple}-install_only.tar.gz\n",
                    "a".repeat(64)
                ));
            }
        }
        sums.push_str(&format!(
            "{}  cpython-3.14.0+{tag}-x86_64-unknown-linux-gnu-install_only.tar.gz\n",
            "b".repeat(64)
        ));
        sums.push_str(&format!(
            "{}  cpython-3.13.7+{tag}-x86_64-unknown-linux-gnu-debug-full.tar.zst\n",
            "c".repeat(64)
        ));
        let python = parse_python(tag, &sums);
        let names: Vec<_> = python.versions.iter().map(|v| v.version.as_str()).collect();
        assert_eq!(names, ["3.13.7", "3.9.23"], "3.14.0 lacks two platforms");
    }

    #[test]
    fn ant_lists_final_tarball_releases_only() {
        let ant = parse_ant(concat!(
            r#"<a href="apache-ant-1.10.17-bin.tar.gz">x</a>"#,
            r#"<a href="apache-ant-1.10.17-bin.tar.gz.sha512">x</a>"#,
            r#"<a href="apache-ant-1.10.18-bin.tar.gz">x</a>"#,
            r#"<a href="apache-ant-1.10.18-bin.zip">x</a>"#,
            r#"<a href="apache-ant-1.9.16-bin.tar.gz">x</a>"#,
            r#"<a href="apache-ant-1.10.0RC1-bin.tar.gz">x</a>"#,
            r#"<a href="apache-ant-1.8-bin.tar.gz">x</a>"#,
        ));
        let names: Vec<_> = ant.versions.iter().map(|v| v.version.as_str()).collect();
        assert_eq!(names, ["1.10.18", "1.10.17", "1.9.16"]);
        assert_eq!(ant.source, "archive.apache.org");
    }

    #[test]
    fn maven_gradle_and_npm_list_final_releases() {
        let maven = parse_maven(&[
            r#"<a href="../">../</a><a href="3.9.10/">3.9.10/</a><a href="3.9.11/">3.9.11/</a><a href="3.0-alpha-1/">x</a>"#.into(),
            r#"<a href="4.0.0-rc-4/">4.0.0-rc-4/</a><a href="4.0.0/">4.0.0/</a>"#.into(),
        ]);
        let names: Vec<_> = maven.versions.iter().map(|v| v.version.as_str()).collect();
        assert_eq!(names, ["4.0.0", "3.9.11", "3.9.10"]);

        let gradle = parse_gradle(&json!([
            {"version": "9.2.0-20251020", "snapshot": true},
            {"version": "9.1.0", "buildTime": "20250918084416+0000"},
            {"version": "9.1.0-rc-1", "rcFor": "9.1.0"},
            {"version": "8.14", "buildTime": "20250425090241+0000"},
            {"version": "8.13", "broken": true}
        ]));
        let names: Vec<_> = gradle.versions.iter().map(|v| v.version.as_str()).collect();
        assert_eq!(names, ["9.1.0", "8.14"]);
        assert_eq!(
            gradle.versions[0].published_at.as_deref(),
            Some("2025-09-18T00:00:00Z")
        );

        let npm = parse_npm(&json!({"versions": {
            "10.9.3": {}, "11.6.2": {}, "11.0.0-pre.1": {}, "9.9.4": {}
        }}));
        let names: Vec<_> = npm.versions.iter().map(|v| v.version.as_str()).collect();
        assert_eq!(names, ["11.6.2", "10.9.3", "9.9.4"]);
    }

    #[test]
    fn zig_catalog_lists_only_canonical_stable_releases_newest_first() {
        let zig = parse_zig(&json!({
            "master": {"version": "0.18.0-dev.1+abc", "date": "2026-10-20"},
            "0.9.1": {"date": "2022-02-15"},
            "0.14.1": {"date": "2025-05-23"},
            "0.10.0": {"date": "invalid"},
            "0.1.0": {},
            "0.18.0-dev.1": {},
            "0.18.0-rc.1": {},
            "0.18.0+build": {},
            "0.18": {},
            "v0.18.0": {},
            "00.18.0": {},
            "0.018.0": {},
            "0.18.00": {},
            "18446744073709551616.0.0": {}
        }));
        assert_eq!(zig.source, "ziglang.org");
        assert!(zig.error.is_none());
        assert_eq!(
            zig.versions
                .iter()
                .map(|v| v.version.as_str())
                .collect::<Vec<_>>(),
            ["0.14.1", "0.10.0", "0.9.1", "0.1.0"]
        );
        assert_eq!(
            zig.versions[0].published_at.as_deref(),
            Some("2025-05-23T00:00:00Z")
        );
        assert_eq!(zig.versions[1].published_at, None);
        assert_eq!(zig.versions[3].published_at, None);
        assert!(zig.versions.iter().all(|v| !v.prerelease));
    }

    #[test]
    fn release_tags_drop_pre_releases_and_tailscale_unstable() {
        let out = "a\trefs/tags/v3.19.0\nb\trefs/tags/v3.19.0-rc.1\nc\trefs/tags/v4.0.1\nd\trefs/tags/1.90.0\n";
        let helm = parse_tags("helm", out);
        let names: Vec<_> = helm.versions.iter().map(|v| v.version.as_str()).collect();
        assert_eq!(names, ["4.0.1", "3.19.0", "1.90.0"]);

        let out = "a\trefs/tags/v1.88.3\nb\trefs/tags/v1.89.1\nc\trefs/tags/v1.86.0\n";
        let tailscale = parse_tags("tailscale", out);
        let names: Vec<_> = tailscale
            .versions
            .iter()
            .map(|v| v.version.as_str())
            .collect();
        assert_eq!(names, ["1.88.3", "1.86.0"]);
    }
}
#[test]
fn dotnet_lists_sdk_versions_instead_of_runtime_releases() {
    let feed = parse_dotnet(&json!({"releases":[
            {"release-version":"10.0.13","release-date":"2026-08-11",
             "sdk":{"version":"10.0.401"},"sdks":[{"version":"10.0.401"},{"version":"10.0.100-preview.1"}]},
            {"release-version":"10.0.14","release-date":"2026-09-08","sdks":[{"version":"10.0.402"}]}
        ]})).unwrap();
    assert_eq!(
        feed.versions
            .iter()
            .map(|v| v.version.as_str())
            .collect::<Vec<_>>(),
        ["10.0.402", "10.0.401"]
    );
    assert_eq!(
        feed.versions[1].published_at.as_deref(),
        Some("2026-08-11T00:00:00Z")
    );
    assert!(parse_dotnet(&json!({})).is_err());
}
