use super::*;
use serde_json::json;

#[test]
fn dotnet_security_follows_releases_and_prefers_the_sdk_band() {
    let feed = json!({"channel-version":"10.0", "releases":[
        {"release-version":"10.0.17","release-date":"2026-12-22","security":false,
         "sdks":[{"version":"10.0.117"},{"version":"10.0.407"}]},
        {"release-version":"10.0.16","release-date":"2026-12-08","security":true,
         "sdk":{"version":"10.0.405"},
         "sdks":[{"version":"10.0.116"},{"version":"10.0.405"}]},
        {"release-version":"10.0.15","release-date":"2026-11-10","security":true,
         "sdks":[{"version":"10.0.115"},{"version":"10.0.404"},{"version":"10.0.309"}]}
    ]});
    let fixes = dotnet_fixes("10.0", &serde_json::to_vec(&feed).unwrap()).unwrap();
    assert_eq!(
        fixes,
        BTreeMap::from([
            ("10.0.115".into(), "10.0.116".into()),
            ("10.0.404".into(), "10.0.405".into()),
            ("10.0.309".into(), "10.0.407".into()),
        ])
    );
}

#[test]
fn node_security_keeps_the_oldest_fixed_release_in_each_line() {
    let schedule = br#"{"v20":{"end":"2026-04-30"},"v22":{"end":"2027-04-30"}}"#;
    let dist = br#"[
      {"version":"v20.9.9","date":"2026-02-01","security":false},
      {"version":"v20.11.0","date":"2026-03-01","security":false},
      {"version":"v20.10.0","date":"2026-02-22","security":true},
      {"version":"v22.8.1","date":"2026-02-20","security":true},
      {"version":"v22.9.0-rc.1","date":"2026-02-21","security":false}
    ]"#;
    let result = node_support("20", schedule, dist).unwrap();
    assert_eq!(result.lines["20"].ends, "2026-04-30");
    assert_eq!(result.lines["22"].ends, "2027-04-30");
    assert_eq!(
        result.fixes,
        BTreeMap::from([("20.9.9".into(), "20.10.0".into())])
    );
}

#[test]
fn malformed_feed_errors_name_the_release_line() {
    let schedule = br#"{"v22":{"end":"2027-02-30"}}"#;
    let dist = br#"[{"version":"v22.8.1","date":"2026-02-20","security":true}]"#;
    let err = node_support("22", schedule, dist).unwrap_err();
    assert!(format!("{err:#}").contains("v22"), "{err:#}");

    let sdk = br#"{"channel-version":"10.0","releases":[
        {"release-version":"10.0.16","release-date":"2026-12-08","security":true,
         "sdks":[{"version":"10.0.0405"}]}
    ]}"#;
    let err = dotnet_fixes("10.0", sdk).unwrap_err();
    assert!(format!("{err:#}").contains("10.0.0405"), "{err:#}");
}

#[tokio::test]
async fn unresponsive_and_oversized_feeds_fail_with_the_address() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/dotnet/10.0/releases.json",
        listener.local_addr().unwrap()
    );
    let server = std::thread::spawn(move || {
        let (mut connection, _) = listener.accept().unwrap();
        connection
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let _ = connection.read(&mut [0; 1024]);
        // No length hint. The reader must enforce the size as it streams.
        connection
            .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n123456789")
            .unwrap();
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let err = get(&client, &url, 8).await.unwrap_err();
    assert!(format!("{err:#}").contains("10.0/releases.json"), "{err:#}");
    assert!(format!("{err:#}").contains("exceeds 8 bytes"), "{err:#}");
    server.join().unwrap();
    let err = get(&client, &url, 8).await.unwrap_err();
    assert!(format!("{err:#}").contains("10.0/releases.json"), "{err:#}");
}
