#![cfg(test)]
//! Gate G10: the Guardian review route in `serial_local` is pinned to the selected parent, and a
//! route that cannot be pinned is refused with the offending key named.
//!
//! These exercise the function every reviewer session passes through, on configs that differ only
//! in the one thing under test, so each refusal is attributable to one key. Nothing here can carry
//! a credential: the assertions are about key names and sanitized service labels.

use codex_config::config_toml::SubagentExecutionMode;
use codex_guardian_reviewer::ReviewModel;
use pretty_assertions::assert_eq;

use crate::config::Config;
use crate::config::test_config;

use super::pin_serial_local_review_route;

const PARENT_URL: &str = "http://127.0.0.1:8080/v1";
const PARENT_MODEL: &str = "gpt-5.5";
const REVIEWER_MODEL: &str = "codex-auto-review";

async fn serial_parent() -> Config {
    let mut config = test_config().await;
    config.subagent_execution_mode = SubagentExecutionMode::SerialLocal;
    config.model = Some(PARENT_MODEL.to_string());
    config.model_provider.base_url = Some(PARENT_URL.to_string());
    config
}

fn reviewer(model: &str, model_overridden: bool) -> ReviewModel {
    ReviewModel {
        model: model.to_string(),
        reasoning_effort: Some(codex_protocol::openai_models::ReasoningEffort::Low),
        default_review_model_id: REVIEWER_MODEL.to_string(),
        catalog_contains_auto_review: true,
        model_overridden,
        model_override: model_overridden.then(|| model.to_string()),
    }
}

/// The default case: an inherited route with a catalog-advertised reviewer model. The endpoint is
/// confirmed against the resolved provider (not against `guardian_model_provider` being unset) and
/// the model is pinned to the parent's, because a single-model local service has no other route.
#[tokio::test]
async fn serial_local_guardian_route_pins_endpoint_and_model() {
    let parent = serial_parent().await;
    let mut review = parent.clone();
    // A different path on the same origin is the same service: the gate key ignores the path.
    review.model_provider.base_url = Some("http://127.0.0.1:8080/backend-api/codex".to_string());
    let mut model = reviewer(REVIEWER_MODEL, /*model_overridden*/ false);

    let route = pin_serial_local_review_route(&parent, PARENT_MODEL, &mut review, &mut model)
        .expect("an inherited route on the parent's own service must be accepted")
        .expect("serial local mode always pins");

    assert_eq!(route.service, "http://127.0.0.1:8080", "{route:?}");
    assert_eq!(route.model, PARENT_MODEL, "{route:?}");
    assert!(route.model_pinned, "{route:?}");
    assert_eq!(model.model, PARENT_MODEL);
    assert_eq!(review.model.as_deref(), Some(PARENT_MODEL));
    assert_eq!(review.model_provider, parent.model_provider);
    assert_eq!(review.model_provider_id, parent.model_provider_id);
}

/// Another endpoint is another inference service, which breaks the one-generation guarantee and is
/// not the route the operator selected. Refused, naming both the key and the manual alternative.
#[tokio::test]
async fn serial_local_guardian_route_rejects_other_endpoint() {
    let parent = serial_parent().await;
    let mut review = parent.clone();
    review.model_provider.base_url = Some("https://api.example-cloud.com/v1".to_string());
    let mut model = reviewer(REVIEWER_MODEL, /*model_overridden*/ false);

    let err = pin_serial_local_review_route(&parent, PARENT_MODEL, &mut review, &mut model)
        .expect_err("a second inference service is not a pinnable route")
        .to_string();
    assert!(
        err.contains("https://api.example-cloud.com"),
        "the refusal should name the route it refused: {err}"
    );
    assert!(
        err.contains("guardian_model_provider"),
        "the refusal should name the key that selects the Guardian route: {err}"
    );
    assert!(
        err.contains("approvals_reviewer") && err.contains("\"user\""),
        "the refusal should give the manual-approval alternative: {err}"
    );
}

/// Same service, different provider entry: still not the selected route, because the credentials
/// and the provider identity are what the operator pinned.
#[tokio::test]
async fn serial_local_guardian_route_rejects_other_provider_entry() {
    let parent = serial_parent().await;
    let mut review = parent.clone();
    review.model_provider_id = "guardian_mirror".to_string();
    review
        .model_providers
        .insert("guardian_mirror".to_string(), review.model_provider.clone());
    let mut model = reviewer(REVIEWER_MODEL, /*model_overridden*/ false);

    let err = pin_serial_local_review_route(&parent, PARENT_MODEL, &mut review, &mut model)
        .expect_err("the reviewer must use the selected provider entry")
        .to_string();
    assert!(err.contains("guardian_mirror"), "{err}");
    assert!(err.contains("approvals_reviewer"), "{err}");
}

/// A credential source that differs is a different route even on one origin: it may reach a
/// different account, and the plan requires the same credentials as the parent.
#[tokio::test]
async fn serial_local_guardian_route_rejects_other_credentials() {
    let parent = serial_parent().await;
    let mut review = parent.clone();
    review.model_provider.env_key = Some("GUARDIAN_API_KEY".to_string());
    let mut model = reviewer(REVIEWER_MODEL, /*model_overridden*/ false);

    let err = pin_serial_local_review_route(&parent, PARENT_MODEL, &mut review, &mut model)
        .expect_err("the reviewer may not carry its own credential source")
        .to_string();
    assert!(
        err.contains("env_key"),
        "the refusal should name the credential key: {err}"
    );
    assert!(
        !err.contains("GUARDIAN_API_KEY"),
        "a refusal carries key names, never the configured value: {err}"
    );
}

/// An operator-pinned reviewer model is a decision, not a routing accident: refuse it and say
/// which key to change, rather than silently substituting the parent's model.
#[tokio::test]
async fn serial_local_guardian_route_rejects_pinned_reviewer_model() {
    let parent = serial_parent().await;
    let mut review = parent.clone();
    let mut model = reviewer("reviewer-of-choice", /*model_overridden*/ true);

    let err = pin_serial_local_review_route(&parent, PARENT_MODEL, &mut review, &mut model)
        .expect_err("an explicit reviewer model cannot be pinned away silently")
        .to_string();
    assert!(
        err.contains("auto_review_model_override"),
        "the refusal should name the override that pinned the model: {err}"
    );
    assert!(err.contains("reviewer-of-choice"), "{err}");
    assert!(err.contains("approvals_reviewer"), "{err}");
}

/// With the mode absent nothing is pinned, nothing is refused and nothing is changed: an ordinary
/// session keeps its existing review routing bit for bit.
#[tokio::test]
async fn serial_local_guardian_route_native_mode_is_untouched() {
    let mut parent = serial_parent().await;
    parent.subagent_execution_mode = SubagentExecutionMode::Native;
    parent.model_provider.base_url = Some(PARENT_URL.to_string());
    let mut review = parent.clone();
    review.model_provider_id = "someone-else".to_string();
    review.model_provider.base_url = Some("https://api.example-cloud.com/v1".to_string());
    let mut model = reviewer(REVIEWER_MODEL, /*model_overridden*/ false);

    let route = pin_serial_local_review_route(&parent, PARENT_MODEL, &mut review, &mut model)
        .expect("native mode never refuses a review route");
    assert!(route.is_none(), "native mode pins nothing");
    assert_eq!(
        model.model, REVIEWER_MODEL,
        "native review keeps its reviewer model"
    );
    assert_eq!(
        review.model_provider.base_url.as_deref(),
        Some("https://api.example-cloud.com/v1"),
        "native review keeps its own provider"
    );
}
