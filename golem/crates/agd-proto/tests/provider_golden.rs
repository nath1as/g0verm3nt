//! Golden fixtures for the provider credential shapes. `UPDATE_GOLDEN=1` regenerates them.

use std::fmt::Debug;
use std::path::PathBuf;

use agd_proto::{ModelInfo, ProviderStatus, Request, Response, Secret};
use serde::Serialize;
use serde::de::DeserializeOwned;

fn check<T: Serialize + DeserializeOwned + PartialEq + Debug>(name: &str, value: &T) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("tests/golden/{name}.json"));
    let mut json = serde_json::to_string_pretty(value).expect("serialize");
    json.push('\n');
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &json).expect("write golden");
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "missing golden {}: {e} (run with UPDATE_GOLDEN=1)",
            path.display()
        )
    });
    assert_eq!(json, expected, "golden mismatch for {name}");
    let back: T = serde_json::from_str(&expected).expect("deserialize golden");
    assert_eq!(&back, value, "golden roundtrip mismatch for {name}");
}

#[test]
fn provider_requests() {
    check("provider_request.list", &Request::ProviderList);
    check(
        "provider_request.set_credential",
        &Request::ProviderSetCredential {
            provider: "synthetic".into(),
            secret: Secret::new("sk-FAKE-not-a-real-key-0000"),
        },
    );
    check(
        "provider_request.clear",
        &Request::ProviderClear {
            provider: "synthetic".into(),
        },
    );
}

#[test]
fn provider_response() {
    check(
        "provider_response.list",
        &Response::ProviderList {
            providers: vec![
                ProviderStatus {
                    id: "synthetic".into(),
                    configured: true,
                    source: Some("vault".into()),
                    default_model: Some("synthetic:syn:small:text".into()),
                },
                ProviderStatus {
                    id: "openai".into(),
                    configured: false,
                    source: None,
                    default_model: None,
                },
            ],
        },
    );
}

#[test]
fn model_shapes() {
    check("model_request.list", &Request::ListModels);
    check(
        "model_request.set",
        &Request::SetModel {
            model: "synthetic:hf:zai-org/GLM-5.3".into(),
        },
    );
    check(
        "model_response.list",
        &Response::ModelList {
            active: "synthetic:syn:small:text".into(),
            models: vec![
                ModelInfo {
                    spec: "synthetic:syn:small:text".into(),
                    provider: "synthetic".into(),
                    aliases: vec!["small".into()],
                    available: true,
                    is_default: true,
                    note: Some("live catalogue unavailable; showing built-in models".into()),
                    context_length: None,
                    input_per_mtok_usd: None,
                    output_per_mtok_usd: None,
                },
                ModelInfo {
                    spec: "openai:gpt-x".into(),
                    provider: "openai".into(),
                    aliases: vec![],
                    available: false,
                    is_default: false,
                    note: None,
                    context_length: None,
                    input_per_mtok_usd: None,
                    output_per_mtok_usd: None,
                },
            ],
        },
    );
}

#[test]
fn secret_debug_and_display_are_redacted_everywhere_it_can_be_formatted() {
    let key = "sk-FAKE-not-a-real-key-0000";
    let req = Request::ProviderSetCredential {
        provider: "p".into(),
        secret: Secret::new(key),
    };
    for text in [
        format!("{req:?}"),
        format!("{req:#?}"),
        format!("{:?}", Secret::new(key)),
        Secret::new(key).to_string(),
    ] {
        assert!(!text.contains(key), "{text}");
    }
    assert!(format!("{req:?}").contains("<redacted>"));
}
