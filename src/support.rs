//! The support facts reviewed in `index/support.json`, and their release envelope.
use crate::index;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

pub const FILE: &str = "support.json";
pub const BUNDLE: &str = "support.json.sigstore.json";
pub const MAX_BYTES: usize = 2 << 20;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub format: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serial: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
    pub tools: BTreeMap<String, ToolSupport>,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolSupport {
    pub lines: BTreeMap<String, EndDate>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fixes: BTreeMap<String, String>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndDate {
    pub ends: String,
    pub source: String,
}

pub fn number(part: &str) -> Option<u32> {
    if part.is_empty()
        || (part.len() > 1 && part.starts_with('0'))
        || !part.bytes().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    part.parse().ok()
}

pub fn line(value: &str) -> Option<(u32, Option<u32>)> {
    match value.split_once('.') {
        Some((major, minor)) => Some((number(major)?, Some(number(minor)?))),
        None => Some((number(value)?, None)),
    }
}

pub fn version(value: &str) -> Option<[u32; 3]> {
    let mut parts = value.split('.');
    let version = [
        number(parts.next()?)?,
        number(parts.next()?)?,
        number(parts.next()?)?,
    ];
    parts.next().is_none().then_some(version)
}

pub fn check_date(value: &str) -> Result<()> {
    let bytes = value.as_bytes();
    ensure!(
        bytes.len() == 10
            && bytes.iter().enumerate().all(|(i, b)| {
                if matches!(i, 4 | 7) {
                    *b == b'-'
                } else {
                    b.is_ascii_digit()
                }
            }),
        "invalid date {value:?}, expected YYYY-MM-DD"
    );
    let year: u32 = value[..4].parse()?;
    let month: u32 = value[5..7].parse()?;
    let day: u32 = value[8..].parse()?;
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let last = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28 + u32::from(leap),
        _ => 0,
    };
    ensure!(
        year > 0 && (1..=last).contains(&day),
        "invalid calendar date {value:?}"
    );
    Ok(())
}

impl EndDate {
    pub fn check(&self) -> Result<()> {
        check_date(&self.ends)?;
        ensure!(
            self.source.starts_with("https://")
                && self.source.len() <= 2048
                && self
                    .source
                    .bytes()
                    .all(|c| c.is_ascii_graphic() && c != b'\\'),
            "support source must be an HTTPS URL"
        );
        let url = url::Url::parse(&self.source).context("invalid support source URL")?;
        ensure!(
            url.host_str().is_some() && url.username().is_empty() && url.password().is_none(),
            "support source must name an HTTPS host without credentials"
        );
        Ok(())
    }
}

impl Catalog {
    pub fn from_tools(tools: BTreeMap<String, ToolSupport>) -> Self {
        Self {
            format: 1,
            serial: None,
            expires: None,
            tools,
        }
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() <= MAX_BYTES,
            "support.json exceeds {MAX_BYTES} bytes"
        );
        let catalog: Self = serde_json::from_slice(bytes).context("parsing support.json")?;
        catalog.check()?;
        Ok(catalog)
    }

    pub fn check(&self) -> Result<()> {
        ensure!(
            self.format == 1,
            "unknown support.json format {}",
            self.format
        );
        for (id, tool) in &self.tools {
            ensure!(index::valid_id(id), "invalid support tool {id:?}");
            ensure!(!tool.lines.is_empty(), "{id} has no support dates");
            for (key, date) in &tool.lines {
                ensure!(line(key).is_some(), "{id} invalid support line {key:?}");
                date.check().with_context(|| format!("{id} {key}"))?;
            }
            for (from, to) in &tool.fixes {
                let older = version(from)
                    .with_context(|| format!("{id} invalid security version {from:?}"))?;
                let [major, minor, ..] = older;
                let target = version(to)
                    .with_context(|| format!("{id} {from} invalid security update {to:?}"))?;
                let same_line = match id.as_str() {
                    "oyzu:node" => {
                        target[0] == major
                            && target > older
                            && tool.lines.contains_key(&major.to_string())
                    }
                    "oyzu:dotnet" => {
                        target[..2] == [major, minor]
                            && tool.lines.contains_key(&format!("{major}.{minor}"))
                    }
                    _ => false,
                };
                ensure!(
                    same_line && from != to && !tool.fixes.contains_key(to),
                    "{id} {from} security update must point to a fixed release in the same line"
                );
            }
        }
        Ok(())
    }

    pub fn decode_committed(bytes: &[u8]) -> Result<Self> {
        let catalog = Self::decode(bytes)?;
        ensure!(
            catalog.serial.is_none() && catalog.expires.is_none(),
            "committed support.json already carries serial or expires"
        );
        Ok(catalog)
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        ensure!(
            bytes.len() <= MAX_BYTES,
            "support.json exceeds {MAX_BYTES} bytes"
        );
        Ok(bytes)
    }

    pub fn stamp(mut self, serial: u64, expires: String) -> Result<Vec<u8>> {
        ensure!(!self.tools.is_empty(), "no support dates to publish");
        self.serial = Some(serial);
        self.expires = Some(expires);
        self.to_bytes()
    }

    pub fn check_release(bytes: &[u8], serial: u64, expires: &str) -> Result<()> {
        let catalog = Self::decode(bytes)?;
        ensure!(!catalog.tools.is_empty(), "no support dates to publish");
        ensure!(
            catalog.serial == Some(serial),
            "support.json serial differs from index.json"
        );
        ensure!(
            catalog.expires.as_deref() == Some(expires),
            "support.json expiry differs from index.json"
        );
        Ok(())
    }
}

pub fn read_bounded(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let read = || -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= limit, "file exceeds {limit} bytes");
        Ok(bytes)
    };
    read().with_context(|| format!("reading {}", path.display()))
}

pub fn read_committed(path: &Path) -> Result<Catalog> {
    Catalog::decode_committed(&read_bounded(path, MAX_BYTES)?)
        .with_context(|| format!("checking {}", path.display()))
}

pub fn read_optional(path: &Path) -> Result<Option<Catalog>> {
    match read_committed(path) {
        Ok(catalog) => Ok(Some(catalog)),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}
