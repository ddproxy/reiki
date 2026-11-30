#![cfg(feature = "plugin-wasm")]

use std::path::Path;
use std::process::Command;

use sha2::{Digest, Sha256};

const FIXTURES: &[&str] = &["no-grant", "body-edit"];

fn sha256(bytes: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(bytes);
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn fixture(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("crates/reiki-wasm/tests/fixtures")
        .join(format!("{name}.wasm"))
        .display()
        .to_string()
}

fn run(args: &[&str]) -> std::process::Output {
    let output = Command::new(env!("CARGO_BIN_EXE_reiki"))
        .args(args)
        .output()
        .expect("run reiki");
    assert!(
        output.status.success(),
        "reiki {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn plugin_inspect_prints_text_and_json_for_both_fixtures() {
    for name in FIXTURES {
        let file = fixture(name);
        let expected = sha256(&std::fs::read(&file).unwrap());
        let text = String::from_utf8(run(&["plugin", "inspect", &file]).stdout).unwrap();
        assert!(text.contains(&format!("sha256: {expected}")), "{text}");
        assert!(text.contains(&format!("name: {name}")), "{text}");
        assert!(
            text.contains("pin: manifest-present=true section=reiki-manifest"),
            "{text}"
        );

        let json = run(&["plugin", "inspect", &file, "--json"]).stdout;
        let report: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(report["name"].as_str(), Some(*name));
        assert_eq!(report["sha256"].as_str(), Some(expected.as_str()));
        assert!(report["derived_capabilities"].is_array());
        assert!(
            report["derived_capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .all(|cap| cap.as_str() != Some("types")),
            "{report}"
        );
        if *name == "body-edit" {
            let gated = report["requested_gated_capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .map(|cap| cap.as_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(
                gated,
                vec![
                    "finding:detail-vocab",
                    "request-body:edit",
                    "request-body:read"
                ]
            );
        } else {
            assert_eq!(
                report["requested_gated_capabilities"],
                serde_json::json!([])
            );
        }
    }
}
