//! Prototype redaction path for running Reiki detection at the edge.
//!
//! The core logic is pure and reuses the existing plugin crates. The Worker
//! entry is a thin wasm32 fetch handler that forwards to [`process`].

use bytes::Bytes;
use http::{HeaderMap, Method};
use reiki_plugin::{Plugin, RequestCtx};
use serde::{Deserialize, Serialize};

#[cfg(target_arch = "wasm32")]
mod worker;

/// Name of the Worker environment variable or secret that holds the [`EdgeConfig`] JSON.
pub const CONFIG_VAR: &str = "REIKI_CONFIG";

/// Which plugins are enabled. It comes from the deployment, never from the request.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EdgeConfig {
    /// Enable the PHI/NPPI detector.
    pub phi: bool,
    /// Enable the financial identifier detector.
    pub finance: bool,
    /// Enable the controlled-content detector.
    pub controlled: bool,
    /// Enable placeholder masking for secrets and configured terms.
    pub placeholders: bool,
    /// Terms to mask when placeholders are enabled.
    pub placeholder_terms: Vec<String>,
}

impl EdgeConfig {
    /// Parses the deployment's JSON. A missing, invalid or empty config is refused, so a
    /// Worker that is not set up never passes a body through.
    pub fn from_json(raw: Option<&str>) -> Result<Self, EdgeError> {
        let raw = raw.ok_or_else(|| not_configured("is not set"))?;
        // The parse error is dropped: it can quote configured terms.
        let config: Self =
            serde_json::from_str(raw).map_err(|_| not_configured("is not a valid edge config"))?;
        config.check()?;
        Ok(config)
    }

    fn check(&self) -> Result<(), EdgeError> {
        if !(self.phi || self.finance || self.controlled || self.placeholders) {
            return Err(not_configured("enables nothing"));
        }
        if !self.placeholders && !self.placeholder_terms.is_empty() {
            return Err(not_configured("lists terms but placeholders is off"));
        }
        Ok(())
    }
}

fn not_configured(problem: &str) -> EdgeError {
    EdgeError::NotConfigured {
        message: format!("{CONFIG_VAR} {problem}"),
    }
}

/// The outcome of the edge redaction path.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EdgeResult {
    /// The request body may be forwarded, with any enabled masking applied.
    Redacted {
        /// The request body after redaction.
        body: serde_json::Value,
    },
    /// A plugin refused the request or failed on it. Only plugin names are reported.
    Blocked {
        /// Names of plugins that blocked the request.
        detectors: Vec<String>,
    },
}

/// Errors returned by the edge redaction path.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EdgeError {
    /// The input body was not valid JSON.
    InvalidJson { message: String },
    /// The input JSON is not a supported chat request shape.
    UnsupportedShape { message: String },
    /// The input body exceeded the size limit.
    Oversize { message: String },
    /// The deployment's config is missing, invalid or enables nothing.
    NotConfigured { message: String },
    /// A plugin could not be built, or its output could not be read back.
    Internal { message: String },
}

impl std::fmt::Display for EdgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidJson { message }
            | Self::UnsupportedShape { message }
            | Self::Oversize { message }
            | Self::NotConfigured { message }
            | Self::Internal { message } => f.write_str(message),
        }
    }
}

impl std::error::Error for EdgeError {}

/// Maximum request body size accepted by the edge prototype.
pub const MAX_BODY_BYTES: usize = 256 * 1024;

/// Evaluates the redaction path on a JSON chat request body.
///
/// Supported shapes are OpenAI-style `messages` and Anthropic-style `messages`
/// with optional top-level `system`. The function never returns matched text in
/// verdicts or errors.
pub fn process(body: &[u8], config: &EdgeConfig) -> Result<EdgeResult, EdgeError> {
    config.check()?;
    if body.len() > MAX_BODY_BYTES {
        return Err(EdgeError::Oversize {
            message: format!("request body exceeds {MAX_BODY_BYTES} bytes"),
        });
    }

    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| EdgeError::InvalidJson {
            message: format!("invalid JSON: {e}"),
        })?;
    validate_shape(&value)?;

    let encoded = serde_json::to_vec(&value).map_err(|_| EdgeError::Internal {
        message: "cannot encode the body".to_owned(),
    })?;
    evaluate(&plugins(config)?, Bytes::from(encoded))
}

/// Runs every plugin over the body. Any error from a plugin blocks the request.
fn evaluate(plugins: &[Box<dyn Plugin>], mut body: Bytes) -> Result<EdgeResult, EdgeError> {
    let method = Method::POST;
    let mut blocked = Vec::new();
    for plugin in plugins {
        let mut headers = HeaderMap::new();
        let mut state = plugin.new_state();
        let mut ctx = RequestCtx::new(
            "edge",
            "upstream",
            &method,
            "/v1/chat/completions",
            &mut headers,
            &mut body,
            state.as_mut(),
        );
        if plugin.on_request(&mut ctx).is_err() {
            blocked.push(plugin.name().to_owned());
        }
    }

    if !blocked.is_empty() {
        return Ok(EdgeResult::Blocked { detectors: blocked });
    }

    let body = serde_json::from_slice(&body).map_err(|_| EdgeError::Internal {
        message: "the redacted body is not valid JSON".to_owned(),
    })?;
    Ok(EdgeResult::Redacted { body })
}

/// The enabled plugins: detectors first, so they see the body before masking.
fn plugins(config: &EdgeConfig) -> Result<Vec<Box<dyn Plugin>>, EdgeError> {
    let mut block = toml::Table::new();
    block.insert("mode".to_owned(), "block".into());
    let mut mask = toml::Table::new();
    mask.insert("builtin".to_owned(), true.into());
    if !config.placeholder_terms.is_empty() {
        mask.insert("terms".to_owned(), config.placeholder_terms.clone().into());
    }

    type Build = fn(&toml::Table) -> Result<Box<dyn Plugin>, String>;
    let available: [(bool, &str, Build, &toml::Table); 4] = [
        (config.phi, "phi", reiki_phi::build, &block),
        (config.finance, "finance", reiki_finance::build, &block),
        (
            config.controlled,
            "controlled",
            reiki_controlled::build,
            &block,
        ),
        (
            config.placeholders,
            "placeholders",
            reiki_placeholders::build,
            &mask,
        ),
    ];
    available
        .into_iter()
        .filter(|(enabled, ..)| *enabled)
        .map(|(_, name, build, table)| {
            // The build error is dropped: it can quote configured terms.
            build(table).map_err(|_| EdgeError::Internal {
                message: format!("{name}: cannot build the plugin"),
            })
        })
        .collect()
}

fn validate_shape(value: &serde_json::Value) -> Result<(), EdgeError> {
    let obj = value
        .as_object()
        .ok_or_else(|| EdgeError::UnsupportedShape {
            message: "request body must be a JSON object".to_owned(),
        })?;
    let has_messages = obj
        .get("messages")
        .map(serde_json::Value::is_array)
        .unwrap_or(false);
    let has_system = obj.contains_key("system");
    if has_messages || has_system {
        if let Some(messages) = obj.get("messages")
            && !messages.is_array()
        {
            return Err(EdgeError::UnsupportedShape {
                message: "messages must be an array".to_owned(),
            });
        }
        if let Some(system) = obj.get("system") {
            let ok = system.is_string() || system.is_array() || system.is_null();
            if !ok {
                return Err(EdgeError::UnsupportedShape {
                    message: "system must be a string, array, or null".to_owned(),
                });
            }
        }
        return Ok(());
    }
    Err(EdgeError::UnsupportedShape {
        message: "request body must contain messages or system".to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use reiki_plugin::PluginError;

    fn fake(prefix: &str, body: &str) -> String {
        format!("{prefix}{body}")
    }

    fn openai_body(content: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "model": "gpt-test",
            "messages": [{"role": "user", "content": content}]
        }))
        .unwrap()
    }

    fn anthropic_body(system: &str, content: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-test",
            "system": system,
            "messages": [{"role": "user", "content": content}]
        }))
        .unwrap()
    }

    fn assert_no_match_text(text: &str, secrets: &[&str]) {
        for secret in secrets {
            assert!(!text.contains(secret), "matched text leaked: {secret}");
        }
    }

    #[derive(Clone, Copy)]
    enum Expect {
        Block(&'static str),
        Redacted,
    }

    struct Case {
        name: &'static str,
        body: Vec<u8>,
        config: EdgeConfig,
        expect: Expect,
        secrets: Vec<String>,
    }

    #[test]
    fn table_driven_redaction_path() {
        let ssn = fake("123-45-", "6789");
        let card = fake("4111 1111 1111 ", "1111");
        let api_key = fake("ghp_", "0123456789abcdef0123456789abcdef0123");
        let token = fake("ghp_", "abcdefghijklmnopqrstuvwxyz0123456789ABCD");

        let cases = vec![
            Case {
                name: "ssn-blocked-by-phi",
                body: openai_body(&format!("patient ssn {ssn}")),
                config: EdgeConfig {
                    phi: true,
                    ..Default::default()
                },
                expect: Expect::Block("phi"),
                secrets: vec![ssn.clone()],
            },
            Case {
                name: "card-blocked-by-phi",
                body: openai_body(&format!("pay {card} now")),
                config: EdgeConfig {
                    phi: true,
                    ..Default::default()
                },
                expect: Expect::Block("phi"),
                secrets: vec![card.clone()],
            },
            Case {
                name: "api-key-redacted-by-placeholders",
                body: openai_body(&format!("use token {api_key}")),
                config: EdgeConfig {
                    placeholders: true,
                    ..Default::default()
                },
                expect: Expect::Redacted,
                secrets: vec![api_key.clone()],
            },
            Case {
                name: "token-shape-in-anthropic-system-redacted",
                body: anthropic_body(&format!("api key {token}"), "hello"),
                config: EdgeConfig {
                    placeholders: true,
                    ..Default::default()
                },
                expect: Expect::Redacted,
                secrets: vec![token.clone()],
            },
            Case {
                name: "unicode-content-blocked",
                body: serde_json::to_vec(&serde_json::json!({
                    "messages": [{"role": "user", "content": format!("café patient ssn {ssn}")}]
                }))
                .unwrap(),
                config: EdgeConfig {
                    phi: true,
                    ..Default::default()
                },
                expect: Expect::Block("phi"),
                secrets: vec![ssn.clone()],
            },
            Case {
                name: "escaped-json-redacted",
                body: serde_json::to_vec(&serde_json::json!({
                    "messages": [{"role": "user", "content": format!("line\n{api_key}\tend")}]
                }))
                .unwrap(),
                config: EdgeConfig {
                    placeholders: true,
                    ..Default::default()
                },
                expect: Expect::Redacted,
                secrets: vec![api_key.clone()],
            },
        ];

        for case in cases {
            let result = process(&case.body, &case.config)
                .unwrap_or_else(|e| panic!("{}: {e:?}", case.name));
            let serialized = serde_json::to_string(&result).unwrap();
            let secret_refs: Vec<&str> = case.secrets.iter().map(String::as_str).collect();
            assert_no_match_text(&serialized, &secret_refs);
            match (case.expect, result) {
                (Expect::Block(detector), EdgeResult::Blocked { detectors }) => {
                    assert!(
                        detectors.contains(&detector.to_owned()),
                        "{}: {detectors:?}",
                        case.name
                    );
                    for d in &detectors {
                        assert!(
                            ["phi", "finance", "controlled", "placeholders"].contains(&d.as_str()),
                            "{}: unexpected detector {d}",
                            case.name
                        );
                    }
                }
                (Expect::Redacted, EdgeResult::Redacted { body }) => {
                    let text = serde_json::to_string(&body).unwrap();
                    assert_no_match_text(&text, &secret_refs);
                    if case.name.contains("redacted") {
                        assert!(
                            text.contains("[[REIKI_"),
                            "{}: expected placeholder: {text}",
                            case.name
                        );
                    }
                }
                (expect, got) => panic!(
                    "{}: expected {:?}, got {got:?}",
                    case.name,
                    match expect {
                        Expect::Block(d) => d,
                        Expect::Redacted => "redacted",
                    }
                ),
            }
        }
    }

    #[test]
    fn oversize_bodies_are_rejected() {
        let big = "a".repeat(MAX_BODY_BYTES + 1);
        let body = serde_json::to_vec(&serde_json::json!({
            "messages": [{"role": "user", "content": big}]
        }))
        .unwrap();
        let err = process(&body, &all()).unwrap_err();
        assert!(matches!(err, EdgeError::Oversize { .. }));
        let serialized = serde_json::to_string(&err).unwrap();
        assert!(!serialized.is_empty());
    }

    #[test]
    fn invalid_json_is_rejected() {
        let err = process(b"{", &all()).unwrap_err();
        assert!(matches!(err, EdgeError::InvalidJson { .. }));
    }

    #[test]
    fn unsupported_shape_is_rejected() {
        let err = process(br#"{"not":"a chat request"}"#, &all()).unwrap_err();
        assert!(matches!(err, EdgeError::UnsupportedShape { .. }));
    }

    #[test]
    fn block_verdict_never_contains_matched_text() {
        let ssn = fake("123-45-", "6789");
        let card = fake("4111 1111 1111 ", "1111");
        let body = openai_body(&format!("ssn {ssn} card {card}"));
        let config = EdgeConfig {
            phi: true,
            finance: true,
            ..Default::default()
        };
        let result = process(&body, &config).unwrap();
        let serialized = serde_json::to_string(&result).unwrap();
        assert_no_match_text(&serialized, &[&ssn, &card]);
        assert!(matches!(result, EdgeResult::Blocked { .. }));
    }

    fn all() -> EdgeConfig {
        EdgeConfig::from_json(Some(
            r#"{"phi":true,"finance":true,"controlled":true,"placeholders":true}"#,
        ))
        .unwrap()
    }

    #[test]
    fn a_missing_invalid_or_empty_config_is_refused() {
        for raw in [
            None,
            Some(""),
            Some("not json"),
            Some("{}"),
            Some(r#"{"phi":false}"#),
            Some(r#"{"toolpolicy":true,"phi":true}"#),
            Some(r#"{"phi":true,"placeholder_terms":["Project Falcon"]}"#),
        ] {
            let err = EdgeConfig::from_json(raw).unwrap_err();
            assert!(matches!(err, EdgeError::NotConfigured { .. }), "{raw:?}");
            assert!(!err.to_string().contains("Falcon"));
        }
        let err = process(&openai_body("hello"), &EdgeConfig::default()).unwrap_err();
        assert!(matches!(err, EdgeError::NotConfigured { .. }));
    }

    struct Failing(fn() -> PluginError);

    impl Plugin for Failing {
        fn name(&self) -> &str {
            "failing"
        }

        fn on_request(&self, _ctx: &mut RequestCtx<'_>) -> Result<(), PluginError> {
            Err((self.0)())
        }
    }

    #[test]
    fn any_plugin_error_blocks_the_request() {
        let errors: [fn() -> PluginError; 2] = [
            || PluginError::Skip("did not apply".to_owned()),
            || PluginError::Reject(http::StatusCode::BAD_REQUEST, "no".to_owned()),
        ];
        for error in errors {
            let plugins: [Box<dyn Plugin>; 1] = [Box::new(Failing(error))];
            let result = evaluate(&plugins, Bytes::from(openai_body("hello"))).unwrap();
            assert_eq!(
                result,
                EdgeResult::Blocked {
                    detectors: vec!["failing".to_owned()]
                }
            );
        }
    }
}
