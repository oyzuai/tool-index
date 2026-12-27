//! Collect publisher support facts during the unsigned index build.
use crate::config::IndexConfig;
use crate::support::{self, Catalog, EndDate, ToolSupport};
use crate::versions::{DOTNET_METADATA, NODE_CATALOG};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

const NODE_SCHEDULE: &str = "https://raw.githubusercontent.com/nodejs/Release/main/schedule.json";
const FEED_TIMEOUT: Duration = Duration::from_secs(10);
const BUILD_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Dates {
    tools: BTreeMap<String, BTreeMap<String, EndDate>>,
}

/// A failed refresh never replaces the last reviewed copy.
pub async fn update(config: &IndexConfig, source: &Path, out: &Path) -> Result<()> {
    let bytes = match support::read_bounded(source, support::MAX_BYTES) {
        Ok(bytes) => bytes,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(())
        }
        Err(error) => return Err(error),
    };
    let dates: Dates = toml::from_str(std::str::from_utf8(&bytes)?)
        .with_context(|| format!("parsing {}", source.display()))?;
    let mut tools = BTreeMap::new();
    for (name, lines) in dates.tools {
        let core = config
            .core
            .get(&name)
            .with_context(|| format!("support.toml names unknown core tool {name:?}"))?;
        ensure!(
            !matches!(name.as_str(), "dotnet" | "node"),
            "{name} dates come from its release feed"
        );
        let id = core.names.first().unwrap_or(&name);
        tools.insert(
            format!("oyzu:{id}"),
            ToolSupport {
                lines,
                fixes: BTreeMap::new(),
            },
        );
    }
    let client = reqwest::Client::builder()
        .user_agent("oyzu-tool-index")
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(FEED_TIMEOUT)
        .build()?;
    let collected = async {
        if let Some(core) = config.core.get("node") {
            let oldest = core
                .oldest
                .as_deref()
                .context("Node.js support needs core.node.oldest")?;
            let schedule = get(&client, NODE_SCHEDULE, 64 << 10).await?;
            let releases = get(&client, NODE_CATALOG, 2 << 20).await?;
            let node = node_support(oldest, &schedule, &releases)?;
            if !node.lines.is_empty() {
                tools.insert("oyzu:node".into(), node);
            }
        }
        if let Some(core) = config.core.get("dotnet") {
            let oldest = core
                .oldest
                .as_deref()
                .context(".NET support needs core.dotnet.oldest")?;
            let dotnet = dotnet_support(&client, oldest).await?;
            if !dotnet.lines.is_empty() {
                tools.insert("oyzu:dotnet".into(), dotnet);
            }
        }
        Ok::<(), anyhow::Error>(())
    };
    tokio::time::timeout(BUILD_TIMEOUT, collected)
        .await
        .context("support feed collection timed out")??;
    let catalog = Catalog::from_tools(tools);
    catalog.check()?;
    let mut file = tempfile::NamedTempFile::new_in(out)?;
    file.write_all(&catalog.to_bytes()?)?;
    file.persist(out.join(support::FILE))?;
    Ok(())
}

async fn get(client: &reqwest::Client, url: &str, limit: usize) -> Result<Vec<u8>> {
    let fetch = async {
        let mut response = client.get(url).send().await?;
        ensure!(response.status().is_success(), "HTTP {}", response.status());
        let too_large = || format!("feed exceeds {limit} bytes");
        ensure!(
            response.content_length().is_none_or(|n| n <= limit as u64),
            "{}",
            too_large()
        );
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(chunk.len() <= limit - body.len(), "{}", too_large());
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    };
    fetch.await.with_context(|| format!("reading {url}"))
}

/// Parses a stable release or validates and skips a prerelease.
fn stable(value: &str) -> Result<Option<[u32; 3]>> {
    let (base, pre) = value
        .split_once('-')
        .map_or((value, None), |(base, pre)| (base, Some(pre)));
    let version = support::version(base).with_context(|| format!("invalid version {value:?}"))?;
    if let Some(pre) = pre {
        ensure!(
            pre.len() <= 64
                && pre.split('.').all(|part| {
                    !part.is_empty()
                        && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                        && (!part.bytes().all(|b| b.is_ascii_digit())
                            || support::number(part).is_some())
                }),
            "invalid prerelease {value:?}"
        );
    }
    Ok(pre.is_none().then_some(version))
}

fn version_string([major, minor, patch]: [u32; 3]) -> String {
    format!("{major}.{minor}.{patch}")
}

#[derive(Deserialize)]
struct NodeLine {
    end: Option<String>,
}

#[derive(Deserialize)]
struct NodeRelease {
    version: String,
    date: String,
    security: bool,
}

fn node_support(oldest: &str, schedule: &[u8], releases: &[u8]) -> Result<ToolSupport> {
    let oldest = support::number(oldest).context("invalid core.node.oldest")?;
    let schedule: BTreeMap<String, NodeLine> =
        serde_json::from_slice(schedule).with_context(|| format!("parsing {NODE_SCHEDULE}"))?;
    let releases: Vec<NodeRelease> =
        serde_json::from_slice(releases).with_context(|| format!("parsing {NODE_CATALOG}"))?;
    ensure!(!schedule.is_empty(), "{NODE_SCHEDULE} has no lines");
    ensure!(!releases.is_empty(), "{NODE_CATALOG} has no releases");
    let mut result = ToolSupport::default();
    for (key, row) in schedule {
        let (major, minor) = key
            .strip_prefix('v')
            .and_then(support::line)
            .with_context(|| format!("{NODE_SCHEDULE} invalid line {key:?}"))?;
        if let Some(ends) = row.end {
            support::check_date(&ends).with_context(|| format!("{NODE_SCHEDULE} line {key}"))?;
            if major >= oldest {
                ensure!(
                    minor.is_none(),
                    "{NODE_SCHEDULE} expected a major for line {key}"
                );
                result.lines.insert(
                    major.to_string(),
                    EndDate {
                        ends,
                        source: NODE_SCHEDULE.into(),
                    },
                );
            }
        }
    }
    let mut lines = BTreeMap::<u32, BTreeMap<[u32; 3], bool>>::new();
    for release in releases {
        let version = (|| -> Result<_> {
            support::check_date(&release.date)?;
            stable(
                release
                    .version
                    .strip_prefix('v')
                    .context("version needs a v prefix")?,
            )
        })()
        .with_context(|| format!("{NODE_CATALOG} release {:?}", release.version))?;
        if let Some(version) = version {
            if result.lines.contains_key(&version[0].to_string()) {
                ensure!(
                    lines
                        .entry(version[0])
                        .or_default()
                        .insert(version, release.security)
                        .is_none(),
                    "{NODE_CATALOG} repeats release {}",
                    release.version
                );
            }
        }
    }
    for releases in lines.values() {
        if let Some((&fixed, _)) = releases.iter().rev().find(|(_, security)| **security) {
            for &older in releases.range(..fixed).map(|(version, _)| version) {
                result
                    .fixes
                    .insert(version_string(older), version_string(fixed));
            }
        }
    }
    Ok(result)
}

#[derive(Deserialize)]
struct DotnetIndex {
    #[serde(rename = "releases-index")]
    channels: Vec<DotnetChannel>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct DotnetChannel {
    channel_version: String,
    eol_date: Option<String>,
    #[serde(rename = "releases.json")]
    release_url: String,
}

async fn dotnet_support(client: &reqwest::Client, oldest: &str) -> Result<ToolSupport> {
    let oldest = support::line(oldest)
        .filter(|(_, minor)| minor.is_some())
        .context("invalid core.dotnet.oldest")?;
    let source = format!("{DOTNET_METADATA}/releases-index.json");
    let index: DotnetIndex = serde_json::from_slice(&get(client, &source, 128 << 10).await?)
        .with_context(|| format!("parsing {source}"))?;
    ensure!(!index.channels.is_empty(), "{source} has no channels");
    let mut result = ToolSupport::default();
    let mut seen = BTreeSet::new();
    for row in index.channels {
        let line = row.channel_version;
        let key = support::line(&line)
            .filter(|(_, minor)| minor.is_some())
            .with_context(|| format!("{source} invalid channel {line:?}"))?;
        ensure!(seen.insert(key), "{source} repeats channel {line}");
        let url = format!("{DOTNET_METADATA}/{line}/releases.json");
        ensure!(
            row.release_url == url,
            "{source} channel {line} has an unexpected feed URL"
        );
        if let Some(ends) = row.eol_date {
            support::check_date(&ends).with_context(|| format!("{source} channel {line}"))?;
            if key >= oldest {
                let bytes = get(client, &url, 8 << 20).await?;
                result.fixes.extend(dotnet_fixes(&line, &bytes)?);
                result.lines.insert(
                    line,
                    EndDate {
                        ends,
                        source: source.clone(),
                    },
                );
            }
        }
    }
    Ok(result)
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct DotnetFeed {
    channel_version: String,
    releases: Vec<DotnetRelease>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct DotnetRelease {
    release_version: String,
    release_date: String,
    security: bool,
    sdk: Option<Sdk>,
    #[serde(default)]
    sdks: Vec<Sdk>,
}

#[derive(Deserialize)]
struct Sdk {
    version: String,
}

fn dotnet_fixes(line: &str, bytes: &[u8]) -> Result<BTreeMap<String, String>> {
    let feed: DotnetFeed =
        serde_json::from_slice(bytes).with_context(|| format!("parsing .NET channel {line}"))?;
    ensure!(
        feed.channel_version == line && !feed.releases.is_empty(),
        ".NET channel {line} has missing releases or a different channel-version"
    );
    let (major, Some(minor)) = support::line(line).context("invalid .NET channel")? else {
        anyhow::bail!("invalid .NET channel {line}");
    };
    let mut latest_security = None;
    let mut sdks = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for release in feed.releases {
        let context = || format!(".NET channel {line} release {:?}", release.release_version);
        support::check_date(&release.release_date).with_context(context)?;
        let version = stable(&release.release_version).with_context(context)?;
        if let Some(version) = version {
            ensure!(
                version[..2] == [major, minor] && seen.insert(version),
                "{} is out of line or repeated",
                context()
            );
            if release.security {
                latest_security = latest_security.max(Some(version));
            }
        }
        for sdk in release.sdks.into_iter().chain(release.sdk) {
            let sdk = stable(&sdk.version).with_context(context)?;
            if let (Some(sdk), Some(version)) = (sdk, version) {
                ensure!(
                    sdk[..2] == [major, minor],
                    "{} has an out-of-line SDK {}",
                    context(),
                    version_string(sdk)
                );
                let prior = sdks.insert(sdk, version);
                ensure!(
                    prior.is_none_or(|prior| prior == version),
                    "{} repeats SDK {} from another release",
                    context(),
                    version_string(sdk)
                );
            }
        }
    }
    let Some(fixed) = latest_security else {
        return Ok(BTreeMap::new());
    };
    // BTreeMap order gives the lowest eligible SDK per feature band and the
    // highest eligible SDK across the line. Release versions decide eligibility.
    let mut bands = BTreeMap::new();
    let mut newest = None;
    for (&sdk, _) in sdks.iter().filter(|(_, release)| **release >= fixed) {
        bands.entry(sdk[2] / 100).or_insert(sdk);
        newest = Some(sdk);
    }
    let newest = newest.with_context(|| {
        format!(".NET channel {line} has no SDK with the latest security fixes")
    })?;
    Ok(sdks
        .into_iter()
        .filter(|(_, release)| *release < fixed)
        .map(|(sdk, _)| {
            let target = bands.get(&(sdk[2] / 100)).copied().unwrap_or(newest);
            (version_string(sdk), version_string(target))
        })
        .collect())
}

#[cfg(test)]
#[path = "support_feed_tests.rs"]
mod tests;
