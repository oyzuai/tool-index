//! `tool-index-gate CHANGED PREVIOUS NEXT [PREVIOUS_SUPPORT NEXT_SUPPORT]`: whether a pull request's change to
//! the index needs a person. `CHANGED` lists the paths the merge would change,
//! each ended by a NUL (`git diff --name-only -z`); `PREVIOUS` and `NEXT` are
//! `index/index.json` on main and after the merge. Prints the decision as JSON.
//!
//! It only reads these files. Everything in the pull request is data here.
#[allow(dead_code)]
#[path = "../../src/index.rs"]
mod index;
#[allow(dead_code)]
#[path = "../../src/review.rs"]
mod review;
#[allow(dead_code)]
#[path = "../../src/support.rs"]
mod support;

use anyhow::{bail, ensure, Context, Result};
use index::Index;
use review::{Decision, Review};
use std::path::Path;

/// What the daily build commits. Only these may change without a person.
const SUPPORT: &str = "index/support.json";
const INDEX_FILES: [&str; 4] = [
    "index/NOTICE",
    "index/attempts.json",
    "index/index.json",
    SUPPORT,
];

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let (changed, previous, next, support_paths) = match args.as_slice() {
        [changed, previous, next] => (changed, previous, next, None),
        [changed, previous, next, before, after] => (
            changed,
            previous,
            next,
            Some((Path::new(before), Path::new(after))),
        ),
        _ => bail!("usage: tool-index-gate CHANGED PREVIOUS NEXT [PREVIOUS_SUPPORT NEXT_SUPPORT]"),
    };
    let changed = std::fs::read_to_string(changed).context("reading the changed paths")?;
    let r = gate(
        &changed,
        Path::new(previous),
        Path::new(next),
        support_paths,
    )?;
    println!("{}", serde_json::to_string_pretty(&r)?);
    Ok(())
}

fn gate(
    changed: &str,
    previous: &Path,
    next: &Path,
    support_paths: Option<(&Path, &Path)>,
) -> Result<Review> {
    let changed: Vec<&str> = changed.split_terminator('\0').collect();
    let (index, other): (Vec<&str>, Vec<&str>) = changed
        .iter()
        .partition(|path| path.starts_with("index/") || **path == "index");
    if index.is_empty() {
        return Ok(Review {
            decision: Decision::NoChange,
            reasons: Vec::new(),
            added_versions: 0,
            added_records: 0,
            tools_with_new_versions: Vec::new(),
            notes: Vec::new(),
        });
    }
    let next = Index::read(next)?;
    ensure!(
        !next.stamped(),
        "the index under review carries serial or expires; only release copies are stamped"
    );
    let mut r = review::review(Some(&Index::read(previous)?), &next);
    if index.contains(&SUPPORT) {
        let (before, after) =
            support_paths.context("support.json changed without comparison inputs")?;
        let before = support::read_optional(before)?;
        let after = support::read_optional(after)?;
        ensure!(
            before.is_some() || after.is_some(),
            "support.json changed without either copy"
        );
        review::support_changes(&mut r, before.as_ref(), after.as_ref());
    }
    let unexpected = index.iter().filter(|path| !INDEX_FILES.contains(path));
    r.reasons
        .extend(unexpected.map(|path| format!("{path:?} is not a file of the index")));
    // It names the registry snapshot and its license, which a person accepts.
    if index.contains(&"index/NOTICE") {
        r.reasons.push("index/NOTICE changes".into());
    }
    if !other.is_empty() {
        r.reasons.push(format!(
            "changes the index together with {} other files, such as {:?}",
            other.len(),
            other[0]
        ));
    }
    if !r.reasons.is_empty() {
        r.decision = Decision::Review;
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn index(versions: &[&str]) -> Value {
        let versions: Vec<Value> = versions
            .iter()
            .map(|v| {
                json!({"version": v, "sets": [],
                       "released": {"time": "2026-11-01T00:00:00Z", "source": "publisher"}})
            })
            .collect();
        json!({"format": 1, "kind": "tool-index", "engine": {},
               "snapshot": {"source": "s", "tag": null, "commit": null, "form": "f", "digest": "d"},
               "tools": [{"id": "oyzu:tool", "origin": "aqua:acme/tool",
                          "serving_class": "direct", "versions": versions}]})
    }

    fn decide(changed: &[&str], next: &str) -> Result<Review> {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("index-gate-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("previous"), index(&["1.0.0"]).to_string())?;
        std::fs::write(dir.join("next"), next)?;
        let changed: String = changed.iter().map(|p| format!("{p}\0")).collect();
        let r = gate(&changed, &dir.join("previous"), &dir.join("next"), None);
        std::fs::remove_dir_all(&dir)?;
        r
    }

    #[test]
    fn only_a_routine_change_of_the_index_files_alone_needs_nobody() {
        let next = index(&["1.1.0", "1.0.0"]).to_string();
        let r = decide(&["index/attempts.json", "index/index.json"], &next).unwrap();
        assert_eq!(r.decision, Decision::Routine, "{:?}", r.reasons);
        for with in [
            "index/NOTICE",
            "src/review.rs",
            "index/other",
            "index",
            "a\nindex/index.json",
        ] {
            let r = decide(&["index/index.json", with], &next).unwrap();
            assert_eq!(r.decision, Decision::Review, "{with}");
        }
    }

    #[test]
    fn other_changes_are_not_index_reviews() {
        let r = decide(&["src/build.rs", "indexes/x"], "not read").unwrap();
        assert_eq!(r.decision, Decision::NoChange);
    }

    #[test]
    fn a_missing_broken_or_stamped_index_is_an_error() {
        let mut stamped = index(&["1.0.0"]);
        stamped["serial"] = json!(7);
        for next in ["", "../src/main.rs", &stamped.to_string()] {
            assert!(decide(&["index/index.json"], next).is_err(), "{next}");
        }
    }
}
