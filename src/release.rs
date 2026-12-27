//! The release step (Sigstore signing contract, decided 2026-10-10).
//!
//! A release of `oyzuai/tool-index` is tag `index-v<serial>`, marked latest,
//! with four assets in one flat directory: the stamped `index.json`, the same
//! bytes compressed with zstd (`index.json.zst`, which the CLI fetches; the
//! signature is over the decompressed bytes), its cosign bundle
//! `index.json.sigstore.json` and the registry's `NOTICE`. This
//! module checks a release directory and prints the plan; the workflow
//! publishes it with `gh release create` after `cosign verify-blob-attestation`.
//!
//! A release may also carry the plugin catalog, `plugins.json` and its bundle
//! `plugins.json.sigstore.json` (see `crate::plugins`). They are optional and
//! never stop the tools release: a pair that is missing, unsigned for this
//! `index.json`, expired or invalid is left out of the plan with the reason.
//! The optional support catalog also carries the index's exact expiry.
use crate::index::Index;
use crate::plugins;
use crate::support;
use anyhow::{bail, ensure, Context, Result};
use base64::Engine as _;
use jiff::Timestamp;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;

pub const INDEX: &str = "index.json";
pub const COMPRESSED: &str = "index.json.zst";
pub const BUNDLE: &str = "index.json.sigstore.json";
pub const NOTICE: &str = "NOTICE";
/// Every asset of a release, in upload order.
pub const ASSETS: [&str; 4] = [INDEX, COMPRESSED, BUNDLE, NOTICE];

pub const PLUGINS: &str = "plugins.json";
pub const PLUGINS_BUNDLE: &str = "plugins.json.sigstore.json";

pub const BUNDLE_MEDIA_TYPE: &str = "application/vnd.dev.sigstore.bundle.v0.3+json";
pub const PAYLOAD_TYPE: &str = "application/vnd.in-toto+json";

#[derive(Debug, Serialize)]
pub struct Plan {
    pub tag: String,
    pub serial: u64,
    pub expires: String,
    pub assets: Vec<Asset>,
    /// Assets not in the directory yet; a non-dry run refuses when any are.
    pub missing: Vec<String>,
    /// Whether the plugin catalog is part of this release.
    pub plugins: PluginsPlan,
    /// The command the release workflow runs, for review.
    pub command: String,
    pub dry_run: bool,
}

#[derive(Debug, Serialize)]
pub struct PluginsPlan {
    pub published: bool,
    /// Why the catalog is absent from this release, when it is.
    pub skipped: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Asset {
    pub name: String,
    pub bytes: u64,
}

/// Checks a release directory and returns what would be published.
///
/// The stamped index must be valid and unexpired at `now`. When the bundle is
/// present, its statement must name `index.json`'s SHA-256 (the signature
/// itself is checked by `cosign verify-blob-attestation` in the workflow). Without
/// `dry_run`, every tools asset must exist. The plugin catalog is judged
/// separately and can only be left out, never fail the plan.
pub fn plan(dir: &Path, now: Timestamp, dry_run: bool) -> Result<Plan> {
    let index_bytes = std::fs::read(dir.join(INDEX))
        .with_context(|| format!("reading {}", dir.join(INDEX).display()))?;
    let index: Index = serde_json::from_slice(&index_bytes).context("parsing index.json")?;
    index.check()?;
    let (Some(serial), Some(expires)) = (index.serial, index.expires.clone()) else {
        bail!("index.json is not stamped; run `tool-index stamp` first");
    };
    let expiry: Timestamp = expires.parse().context("index.json expires")?;
    ensure!(expiry > now, "index.json expired at {expires}");

    let mut assets = Vec::new();
    let mut missing = Vec::new();
    for name in ASSETS {
        match std::fs::metadata(dir.join(name)) {
            Ok(m) if m.is_file() => assets.push(Asset {
                name: name.into(),
                bytes: m.len(),
            }),
            _ => missing.push(name.to_string()),
        }
    }
    if !missing.contains(&COMPRESSED.to_string()) {
        check_compressed(&std::fs::read(dir.join(COMPRESSED))?, &index_bytes)?;
    }
    if !missing.contains(&BUNDLE.to_string()) {
        check_bundle(&std::fs::read(dir.join(BUNDLE))?, &index_bytes)?;
    }
    if !dry_run && !missing.is_empty() {
        bail!("{} is missing {}", dir.display(), missing.join(", "));
    }
    let plugins = plugins_plan(dir, serial, now, dry_run, &mut assets, &mut missing);
    add_support_assets(dir, serial, &expires, &mut assets);
    let tag = format!("index-v{serial}");
    let files: Vec<String> = ASSETS
        .iter()
        .copied()
        .chain(
            [PLUGINS, PLUGINS_BUNDLE, support::FILE, support::BUNDLE]
                .into_iter()
                .filter(|n| assets.iter().any(|a| a.name == *n)),
        )
        .map(|a| dir.join(a).display().to_string())
        .collect();
    Ok(Plan {
        command: format!(
            "gh release create {tag} --latest --title {tag} --notes 'Index serial {serial}, expires {expires}' {}",
            files.join(" ")
        ),
        tag,
        serial,
        expires,
        assets,
        missing,
        plugins,
        dry_run,
    })
}

/// The support pair follows the stamped index's serial and expiry. As with
/// plugins, the step verifies the signature and the plan checks its subject.
fn add_support_assets(dir: &Path, serial: u64, expires: &str, assets: &mut Vec<Asset>) {
    let catalog = dir.join(support::FILE);
    let bundle = dir.join(support::BUNDLE);
    if !catalog.is_file() || !bundle.is_file() {
        return;
    }
    let pair = || -> Result<_> {
        let catalog = support::read_bounded(&catalog, support::MAX_BYTES)?;
        let bundle = support::read_bounded(&bundle, support::MAX_BYTES)?;
        support::Catalog::check_release(&catalog, serial, expires)?;
        check_bundle_for(&bundle, &catalog, support::FILE)?;
        Ok([
            (support::FILE, catalog.len()),
            (support::BUNDLE, bundle.len()),
        ])
    };
    match pair() {
        Ok(pair) => assets.extend(pair.map(|(name, bytes)| Asset {
            name: name.into(),
            bytes: bytes as u64,
        })),
        Err(error) => eprintln!("support.json omitted from release: {error:#}"),
    }
}

/// Adds `plugins.json` and its bundle to the plan when both belong to this
/// release. The catalog must decode and pass the contract's rules, carry the
/// index's serial, be unexpired, and the bundle's statement must name
/// `plugins.json`'s exact bytes. In a dry run an unsigned `plugins.json` is
/// reported as a missing bundle instead of being skipped.
fn plugins_plan(
    dir: &Path,
    serial: u64,
    now: Timestamp,
    dry_run: bool,
    assets: &mut Vec<Asset>,
    missing: &mut Vec<String>,
) -> PluginsPlan {
    let skip = |why: String| PluginsPlan {
        published: false,
        skipped: Some(why),
    };
    let catalog = std::fs::read(dir.join(PLUGINS));
    let bundle = std::fs::read(dir.join(PLUGINS_BUNDLE));
    let (catalog, bundle) = match (catalog, bundle) {
        (Err(_), Err(_)) => return skip("no plugins.json in the release directory".into()),
        (Ok(c), Err(_)) if dry_run => {
            if let Err(e) = plugins::check_release(&c, serial, now) {
                return skip(format!("{e:#}"));
            }
            assets.push(Asset {
                name: PLUGINS.into(),
                bytes: c.len() as u64,
            });
            missing.push(PLUGINS_BUNDLE.into());
            return PluginsPlan {
                published: false,
                skipped: Some(format!("{PLUGINS_BUNDLE} is not signed yet")),
            };
        }
        (Ok(_), Err(_)) => return skip(format!("{PLUGINS_BUNDLE} is missing")),
        (Err(_), Ok(_)) => return skip(format!("{PLUGINS} is missing")),
        (Ok(c), Ok(b)) => (c, b),
    };
    if let Err(e) = plugins::check_release(&catalog, serial, now)
        .and_then(|_| check_bundle_for(&bundle, &catalog, PLUGINS))
    {
        return skip(format!("{e:#}"));
    }
    for (name, bytes) in [(PLUGINS, catalog.len()), (PLUGINS_BUNDLE, bundle.len())] {
        assets.push(Asset {
            name: name.into(),
            bytes: bytes as u64,
        });
    }
    PluginsPlan {
        published: true,
        skipped: None,
    }
}

/// `index.json.zst` decompresses to exactly the stamped `index.json`.
pub fn check_compressed(compressed: &[u8], index: &[u8]) -> Result<()> {
    use std::io::Read as _;
    let decoder = ruzstd::decoding::StreamingDecoder::new(compressed)
        .map_err(|e| anyhow::anyhow!("{COMPRESSED} is not zstd: {e}"))?;
    let mut bytes = Vec::new();
    decoder
        .take(index.len() as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("decompressing {COMPRESSED}"))?;
    ensure!(
        bytes == index,
        "{COMPRESSED} does not decompress to index.json"
    );
    Ok(())
}

/// The bundle is a v0.3 DSSE bundle whose in-toto statement names the
/// index's exact bytes. This catches a bundle for a different file before
/// anything is uploaded; it does not verify the signature.
pub fn check_bundle(bundle: &[u8], index: &[u8]) -> Result<()> {
    check_bundle_named(bundle, index, None)
}

/// [`check_bundle`] for a named file: the statement's subject must also carry
/// that name (the plugin catalog's is `plugins.json`).
pub fn check_bundle_for(bundle: &[u8], bytes: &[u8], name: &str) -> Result<()> {
    check_bundle_named(bundle, bytes, Some(name))
}

fn check_bundle_named(bundle: &[u8], index: &[u8], name: Option<&str>) -> Result<()> {
    let bundle: Value = serde_json::from_slice(bundle).context("parsing the bundle")?;
    ensure!(
        bundle["mediaType"] == BUNDLE_MEDIA_TYPE,
        "the bundle is not {BUNDLE_MEDIA_TYPE}"
    );
    let envelope = &bundle["dsseEnvelope"];
    ensure!(
        envelope["payloadType"] == PAYLOAD_TYPE,
        "the bundle's DSSE payload is not an in-toto statement"
    );
    let payload = base64::engine::general_purpose::STANDARD
        .decode(envelope["payload"].as_str().unwrap_or_default())
        .context("decoding the DSSE payload")?;
    let statement: Value = serde_json::from_slice(&payload).context("parsing the statement")?;
    let digest = hex::encode(Sha256::digest(index));
    let names_index = statement["subject"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|s| s["digest"]["sha256"] == digest.as_str() && name.is_none_or(|n| s["name"] == n));
    ensure!(
        names_index,
        "the bundle does not sign {} (sha256 {digest})",
        name.unwrap_or("index.json")
    );
    Ok(())
}
