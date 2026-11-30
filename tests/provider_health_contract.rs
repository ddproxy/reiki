use std::path::Path;

fn repo(path: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(path)
}

fn read_json(path: &str) -> serde_json::Value {
    let text =
        std::fs::read_to_string(repo(path)).unwrap_or_else(|e| panic!("cannot read {path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("cannot parse {path}: {e}"))
}

fn golden_examples() -> Vec<(String, String)> {
    let dir = repo("tests/golden/provider-health");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().into_string().ok()?;
            name.ends_with(".json").then_some(name)
        })
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let path = format!("tests/golden/provider-health/{name}");
            let text = std::fs::read_to_string(repo(&path))
                .unwrap_or_else(|e| panic!("cannot read {path}: {e}"));
            (name, text)
        })
        .collect()
}

fn parse_health(text: &str) -> Result<reiki_health::Health, String> {
    reiki_health::Health::from_json(text)
}

fn add_unknown_fields(value: &mut serde_json::Value) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    obj.insert(
        "unknown_top_level".to_owned(),
        serde_json::json!({"future": true}),
    );
    if let Some(upstreams) = obj.get_mut("upstreams").and_then(|v| v.as_array_mut()) {
        for upstream in upstreams {
            if let Some(u) = upstream.as_object_mut() {
                u.insert("unknown_upstream".to_owned(), serde_json::json!(1));
                if let Some(keys) = u.get_mut("keys").and_then(|v| v.as_array_mut()) {
                    for key in keys {
                        if let Some(k) = key.as_object_mut() {
                            k.insert("unknown_key".to_owned(), serde_json::json!(true));
                        }
                    }
                }
            }
        }
    }
    if let Some(observed) = obj.get_mut("observed").and_then(|v| v.as_array_mut()) {
        for entry in observed {
            if let Some(o) = entry.as_object_mut() {
                o.insert("unknown_observed".to_owned(), serde_json::json!("x"));
                if let Some(quota) = o.get_mut("quota").and_then(|v| v.as_object_mut()) {
                    quota.insert("unknown_quota".to_owned(), serde_json::json!(0));
                }
            }
        }
    }
    if let Some(gateway) = obj.get_mut("gateway").and_then(|v| v.as_object_mut()) {
        gateway.insert("unknown_gateway".to_owned(), serde_json::json!(0));
    }
    if let Some(streams) = obj.get_mut("streams").and_then(|v| v.as_object_mut()) {
        streams.insert("unknown_streams".to_owned(), serde_json::json!(0));
    }
}

fn strip_optional_fields(value: &mut serde_json::Value) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    for key in [
        "host",
        "sessions",
        "gateway",
        "streams",
        "requestlog_export_dropped_total",
    ] {
        obj.remove(key);
    }
    if let Some(upstreams) = obj.get_mut("upstreams").and_then(|v| v.as_array_mut()) {
        for upstream in upstreams {
            if let Some(u) = upstream.as_object_mut() {
                for key in [
                    "capacity_group",
                    "keys",
                    "requests_1h",
                    "limited_1h",
                    "request_buckets",
                    "tokens_1h",
                    "token_buckets",
                    "request_minutes",
                    "token_minutes",
                ] {
                    u.remove(key);
                }
            }
        }
    }
    // observed.cooldown_class is required in the contract (present, may be null).
}

fn required_paths(schema: &serde_json::Value) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    collect_required(schema, &[], &mut out);
    out
}

fn collect_required(schema: &serde_json::Value, path: &[String], out: &mut Vec<Vec<String>>) {
    let Some(obj) = schema.as_object() else {
        return;
    };
    if let Some(required) = obj.get("required").and_then(|v| v.as_array()) {
        for key in required.iter().filter_map(|v| v.as_str()) {
            let mut p = path.to_vec();
            p.push(key.to_owned());
            out.push(p);
        }
    }
    if let Some(props) = obj.get("properties").and_then(|v| v.as_object()) {
        for (name, child) in props {
            let mut p = path.to_vec();
            p.push(name.clone());
            collect_required(child, &p, out);
        }
    }
    if let Some(items) = obj.get("items") {
        let mut p = path.to_vec();
        p.push("[]".to_owned());
        collect_required(items, &p, out);
    }
}

fn has_path(value: &serde_json::Value, path: &[String]) -> bool {
    match path {
        [] => true,
        [key, rest @ ..] if key == "[]" => value
            .as_array()
            .map(|arr| arr.iter().all(|item| has_path(item, rest)))
            .unwrap_or(false),
        [key, rest @ ..] => value
            .get(key)
            .map(|child| has_path(child, rest))
            .unwrap_or(false),
    }
}

fn remove_path(value: &mut serde_json::Value, path: &[String]) -> bool {
    match path {
        [] => false,
        [key] if key != "[]" => value
            .as_object_mut()
            .map(|obj| obj.remove(key).is_some())
            .unwrap_or(false),
        [key, rest @ ..] if key == "[]" => {
            let Some(arr) = value.as_array_mut() else {
                return false;
            };
            let mut removed = false;
            for item in arr {
                removed |= remove_path(item, rest);
            }
            removed
        }
        [key, rest @ ..] => value
            .get_mut(key)
            .map(|child| remove_path(child, rest))
            .unwrap_or(false),
    }
}

#[test]
fn provider_health_examples_parse_and_tolerate_unknown_and_missing_optional() {
    let examples = golden_examples();
    assert!(
        !examples.is_empty(),
        "golden provider-health examples must exist"
    );
    for (name, text) in &examples {
        parse_health(text).unwrap_or_else(|e| panic!("{name} should parse: {e}"));

        let mut with_unknown: serde_json::Value = serde_json::from_str(text).unwrap();
        add_unknown_fields(&mut with_unknown);
        parse_health(&with_unknown.to_string())
            .unwrap_or_else(|e| panic!("{name} with unknown fields should parse: {e}"));

        let mut without_optional: serde_json::Value = serde_json::from_str(text).unwrap();
        strip_optional_fields(&mut without_optional);
        parse_health(&without_optional.to_string())
            .unwrap_or_else(|e| panic!("{name} without optional fields should parse: {e}"));
    }
}

#[test]
fn provider_health_contract_rejects_removed_required_fields() {
    let openapi = read_json("docs/provider-health.openapi.json");
    let schema = &openapi["paths"]["/v1/health"]["get"]["responses"]["200"]["content"]["application/json"]
        ["schema"];
    let required = required_paths(schema);
    assert!(
        !required.is_empty(),
        "schema should declare required fields"
    );

    let examples = golden_examples();
    for (name, text) in &examples {
        let base: serde_json::Value = serde_json::from_str(text).unwrap();
        for path in &required {
            if !has_path(&base, path) {
                continue;
            }
            let mut mutated = base.clone();
            if !remove_path(&mut mutated, path) {
                continue;
            }
            let result = parse_health(&mutated.to_string());
            assert!(
                result.is_err(),
                "removing required field {path:?} from {name} should fail"
            );
        }
    }
}

#[test]
fn provider_health_examples_match_openapi_schema_examples() {
    let openapi = read_json("docs/provider-health.openapi.json");
    let examples = openapi["paths"]["/v1/health"]["get"]["responses"]["200"]["content"]
        ["application/json"]["examples"]
        .as_object()
        .expect("schema examples");
    for (name, example) in examples {
        let value = example.get("value").expect("example value");
        let text = serde_json::to_string(value).unwrap();
        parse_health(&text).unwrap_or_else(|e| panic!("schema example {name} should parse: {e}"));
    }
}
