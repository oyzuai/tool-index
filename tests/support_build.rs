use oyzu_tool_index::registry::digest;
use serde_json::{json, Value};
use std::fs;
use std::process::Command;

#[test]
fn support_dates_have_no_effect_on_index_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let config = root.join("config");
    fs::create_dir(&config).unwrap();
    let registry = b"packages: []\n";
    fs::write(root.join("registry.yaml"), registry).unwrap();
    fs::write(root.join("NOTICE"), "fixture notice\n").unwrap();
    fs::write(config.join("launch-set.toml"), "tool = []\n").unwrap();
    fs::write(config.join("serving.toml"), "").unwrap();
    let index_config = fs::read_to_string("config/index.toml").unwrap();
    let index_config = index_config.split("[core.java]").next().unwrap();
    let index_config = index_config.replace(
        "sha256:52a43b0b2817a56fe7566625809d7cca41a1178ccae2b152941221b516e70228",
        &digest(registry),
    );
    fs::write(
        config.join("index.toml"),
        format!(
            "{index_config}\n[core.go]\nnames = [\"go\"]\nmax_versions = 3\n\
             [core.zig]\nnames = [\"zig\"]\nmax_versions = 3\n"
        ),
    )
    .unwrap();
    let mut listing = json!({
        "listed_at": "2026-12-27T00:00:00Z",
        "tools": {
            "core:go": {"source":"test", "versions":[{"version":"1.22.1", "prerelease":false},{"version":"1.26.1", "prerelease":false}]},
            "core:zig": {"source":"test", "versions":[{"version":"0.15.1", "prerelease":false}]}
        }
    });
    fs::write(root.join("listing.json"), listing.to_string()).unwrap();

    let build = |tool: &std::path::Path, out: &str| {
        let run = Command::new(tool)
            .current_dir(root)
            .args([
                "build",
                "--work",
                ".",
                "--listing",
                "listing.json",
                "--now",
                "2026-12-27T00:00:00Z",
                "--out",
                out,
            ])
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
    };
    let tool = std::path::Path::new(env!("CARGO_BIN_EXE_tool-index"));
    build(tool, "without");
    let support_config = r#"
[tools.go."1.22"]
ends = "2025-02-11"
source = "https://go.dev/doc/devel/release#go1.24.0"
[tools.go."1.26"]
ends = "2027-02-11"
source = "https://example.com/go-fixture"
"#;
    fs::write(config.join("support.toml"), support_config).unwrap();
    build(tool, "with");
    assert_eq!(
        fs::read(root.join("without/index.json")).unwrap(),
        fs::read(root.join("with/index.json")).unwrap()
    );
    if let Some(base) = std::env::var_os("BASE_TOOL_INDEX") {
        build(std::path::Path::new(&base), "base");
        assert_eq!(
            fs::read(root.join("base/index.json")).unwrap(),
            fs::read(root.join("with/index.json")).unwrap()
        );
    }
    let support: Value = serde_json::from_slice(
        &fs::read(root.join("with/support.json"))
            .expect("build must write a separate support catalog"),
    )
    .unwrap();
    assert_eq!(
        support["tools"]["oyzu:go"]["lines"]["1.22"]["ends"],
        "2025-02-11"
    );
    assert_eq!(
        support["tools"]["oyzu:go"]["lines"]["1.26"]["ends"],
        "2027-02-11"
    );
    assert!(
        support["tools"].get("oyzu:zig").is_none(),
        "a tool without dates is absent"
    );

    fs::write(config.join("support.toml"), "this is broken TOML").unwrap();
    build(tool, "with");
    assert_eq!(
        fs::read(root.join("without/index.json")).unwrap(),
        fs::read(root.join("with/index.json")).unwrap()
    );
    let after_failure: Value =
        serde_json::from_slice(&fs::read(root.join("with/support.json")).unwrap()).unwrap();
    assert_eq!(
        support, after_failure,
        "failed collection leaves committed facts in place"
    );

    listing["tools"]["core:go"]["versions"]
        .as_array_mut()
        .unwrap()
        .push(json!({"version":"1.26.2", "prerelease":false}));
    fs::write(root.join("listing.json"), listing.to_string()).unwrap();
    fs::write(config.join("support.toml"), support_config).unwrap();
    build(tool, "daily");
    assert_eq!(
        fs::read(root.join("with/support.json")).unwrap(),
        fs::read(root.join("daily/support.json")).unwrap()
    );
    let daily = Command::new(tool)
        .current_dir(root)
        .args([
            "review",
            "--previous",
            "with/index.json",
            "--next",
            "daily/index.json",
            "--previous-support",
            "with/support.json",
            "--next-support",
            "daily/support.json",
        ])
        .output()
        .unwrap();
    assert!(
        daily.status.success(),
        "{}",
        String::from_utf8_lossy(&daily.stderr)
    );
    let review: Value = serde_json::from_slice(&daily.stdout).unwrap();
    assert_eq!(review["decision"], "routine", "{review}");
}
