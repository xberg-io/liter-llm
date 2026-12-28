//! The registry against the models.dev catalog that the sync job commits.
//!
//! `cost` tests run on a small pinned catalog, so these read the synced file themselves: a sync
//! that adds a provider fails here until the registry serves it or lists why it does not.

use serde_json::Value;

use super::{catalog_ids, keeps_hinted_model, route_model};
use crate::error::LiterLlmError;

const SYNCED_CATALOG: &str = include_str!("../../schemas/catalog.json");
const REGISTRY_JSON: &str = include_str!("../../schemas/providers.json");

fn json(text: &str) -> Value {
    serde_json::from_str(text).expect("embedded JSON parses")
}

fn entries(registry: &Value) -> &Vec<Value> {
    registry["providers"].as_array().expect("providers is an array")
}

/// The name of the registry entry that serves the catalog provider `id`.
fn owner<'a>(registry: &'a Value, id: &str) -> Option<&'a str> {
    let lists = |entry: &Value| {
        entry["catalog_ids"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|listed| listed == id))
    };
    entries(registry)
        .iter()
        .find(|entry| entry["name"] == id || lists(entry))
        .and_then(|entry| entry["name"].as_str())
}

/// Why `id` is neither served nor listed as unsupported, or is both.
fn coverage_problem(registry: &Value, id: &str) -> Option<String> {
    let routed = owner(registry, id).is_some_and(|name| matches!(route_model(&format!("{name}/m")), Ok(Some(_))));
    let unsupported = registry["unsupported_catalog_providers"].get(id).is_some();
    match (routed, unsupported) {
        (false, false) => Some(format!("{id}: add a registry entry or an unsupported reason")),
        (true, true) => Some(format!("{id}: has a route, so remove it from the unsupported list")),
        _ => None,
    }
}

#[test]
fn every_synced_catalog_provider_is_served_or_listed_as_unsupported() {
    let registry = json(REGISTRY_JSON);
    let catalog = json(SYNCED_CATALOG);
    let providers = catalog["providers"].as_object().expect("providers is an object");
    assert!(providers.len() > 300, "read only {} catalog providers", providers.len());

    let problems: Vec<String> = providers
        .keys()
        .filter_map(|id| coverage_problem(&registry, id))
        .collect();
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn the_coverage_check_reports_an_unknown_and_a_doubly_listed_provider() {
    let mut registry = json(REGISTRY_JSON);
    assert!(coverage_problem(&registry, "no-such-provider").is_some());
    registry["unsupported_catalog_providers"]["groq"] = Value::from("listed by mistake");
    assert!(coverage_problem(&registry, "groq").is_some());
}

#[test]
fn every_unsupported_provider_states_a_reason() {
    let registry = json(REGISTRY_JSON);
    let unsupported = registry["unsupported_catalog_providers"]
        .as_object()
        .expect("unsupported list");
    for (id, reason) in unsupported {
        assert!(
            reason.as_str().is_some_and(|text| !text.trim().is_empty()),
            "{id} has no reason"
        );
    }
}

#[test]
fn every_entry_added_from_the_catalog_sends_its_own_key_over_https() {
    const OTHER_COMPANIES: [&str; 4] = [
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
    ];
    // ~keep Entries whose default URL was withdrawn: the caller has to set `base_url`.
    const NEEDS_BASE_URL: [&str; 1] = ["uplinkswitch"];
    let registry = json(REGISTRY_JSON);
    let (withdrawn, added): (Vec<&Value>, Vec<&Value>) = entries(&registry)
        .iter()
        .filter(|entry| entry["from_catalog"] == true)
        .partition(|entry| NEEDS_BASE_URL.iter().any(|name| entry["name"] == *name));
    assert_eq!(withdrawn.len(), NEEDS_BASE_URL.len());
    for entry in withdrawn {
        assert!(
            entry["base_url"].is_null(),
            "{}: has a default URL again",
            entry["name"]
        );
    }
    assert!(added.len() > 200, "read only {} entries", added.len());
    for entry in added {
        let name = &entry["name"];
        let base_url = entry["base_url"].as_str().expect("base_url");
        assert!(base_url.starts_with("https://") && !base_url.ends_with('/'), "{name}");
        assert!(!base_url.contains(['$', '{']), "{name}: templated base_url");
        let env_var = entry["auth"]["env_var"].as_str().expect("env_var");
        assert!(!OTHER_COMPANIES.contains(&env_var), "{name}: {env_var}");
        let name = name.as_str().expect("name");
        let routed = route_model(&format!("{name}/m")).expect("route").expect("provider");
        assert_eq!(routed.name(), name);
        assert_eq!(routed.base_url(), base_url, "{name}");
    }
}

#[test]
fn a_models_dev_id_routes_to_the_entry_that_serves_it() {
    for (model, provider, sent) in [
        (
            "fireworks-ai/accounts/a/models/m",
            "fireworks_ai",
            "accounts/a/models/m",
        ),
        ("togetherai/meta-llama/m", "together_ai", "meta-llama/m"),
        ("moonshotai/kimi-k2", "moonshot", "kimi-k2"),
        ("greenpt/glm-5.3-flash", "greenpt", "glm-5.3-flash"),
        ("nvidia_nim/nvidia/nemotron-test", "nvidia_nim", "nvidia/nemotron-test"),
        ("nvidia/nvidia/nemotron-test", "nvidia_nim", "nvidia/nemotron-test"),
        ("nvidia/nemotron-test", "nvidia_nim", "nvidia/nemotron-test"),
    ] {
        let routed = route_model(model).expect("route").expect("provider");
        assert_eq!(routed.name(), provider, "{model}");
        assert_eq!(routed.strip_model_prefix(model), sent, "{model}");
    }
}

#[test]
fn a_models_dev_id_of_a_native_provider_is_refused_with_its_prefix() {
    for (model, prefix) in [("amazon-bedrock/m", "bedrock/"), ("google-vertex/m", "vertex_ai/")] {
        match route_model(model) {
            Err(LiterLlmError::BadRequest { message, .. }) => assert!(message.contains(prefix), "{message}"),
            other => panic!("{model}: expected a refusal, got {:?}", other.map(|_| ())),
        }
    }
}

#[test]
fn a_hinted_client_keeps_a_model_namespaced_by_another_company() {
    for (hinted, model, keeps) in [
        ("openrouter", "moonshotai/kimi-k2", true),
        ("openrouter", "chutes/m", false),
        ("openrouter", "openai/gpt-oss-test", true),
        ("openrouter", "openai/gpt-4o", false),
        ("openrouter", "openrouter/m", false),
        ("moonshot", "moonshotai/kimi-k2", false),
        ("openrouter", "gpt-4o", false),
    ] {
        assert_eq!(keeps_hinted_model(hinted, model), keeps, "{hinted} {model}");
    }
}

#[test]
fn provider_variables_fall_back_to_the_names_the_company_documents() {
    for (model, fallback) in [
        ("together_ai/m", "TOGETHER_API_KEY"),
        ("fireworks_ai/m", "FIREWORKS_API_KEY"),
        ("huggingface/m", "HF_TOKEN"),
    ] {
        let routed = route_model(model).expect("route").expect("provider");
        assert_eq!(routed.env_var_fallbacks(), [fallback], "{model}");
    }
    assert_eq!(catalog_ids("vertex_ai"), ["google-vertex", "google-vertex-anthropic"]);
}
