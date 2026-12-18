//! Gate G10: the Guardian approval-review route in `agents.subagent_execution_mode = "serial_local"`.
//!
//! A serial local deployment is one inference service and one model. The plan's inference-routing
//! boundary says review must "use the explicitly selected local model and provider throughout" and
//! must "check the actual route at request time", not trust that a config field was left unset.
//! This module does exactly that on the way to every review path that builds a reviewer session
//! (`guardian_review_session_config` serves the blocking review, the attached review and the
//! prewarm), so there is no route a reviewer can take that was not checked.
//!
//! Two different failures are separated deliberately:
//!
//! - **Reject** anything that would put the reviewer on another *service*, or on the same service
//!   under another provider entry or another credential source. That is a configuration the operator
//!   or host chose (`guardian_model_provider` selects it, `[model_providers.<id>]` defines it), and
//!   serial local mode cannot honor it: a second service means a second generation gate, so the
//!   reviewer could decode while a worker decodes, and it would be a route the operator never
//!   selected. The error names the key and the supported manual alternative.
//! - **Pin** the model name. The default resolver prefers a dedicated reviewer slug
//!   (`codex-auto-review`) whenever the provider's catalog advertises one. On a single-model local
//!   service that slug is not a route the operator configured, and asking for it can only fail, so
//!   the parent's slug is used instead and the substitution is reported. A model the operator *did*
//!   choose deliberately - the catalog's `auto_review_model_override` - is not silently overridden:
//!   that combination is rejected with the key named, because silently changing a reviewer operator
//!   picked would be a policy change, not a route fix.
//!
//! Nothing here changes review policy: read-only investigation, evidence handling, timeouts,
//! assessment parsing and the nested-approval restrictions are untouched, and a rejected route is
//! returned as an ordinary review build failure, which existing policy already treats as
//! fail-closed. A refused review is never an approval.

use anyhow::anyhow;
use codex_config::config_toml::SubagentExecutionMode;
use codex_guardian_reviewer::ReviewModel;
use codex_model_provider_info::ModelProviderInfo;

use crate::config::Config;
use crate::serial_generation::service_key;

/// The review route this module settled on, for logging and diagnostics. Every field is a
/// sanitized label: a service origin, a provider id and a model slug.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedReviewRoute {
    pub service: String,
    pub provider_id: String,
    pub model: String,
    /// The reviewer resolved a different model and serial local mode replaced it with the parent's.
    pub model_pinned: bool,
}

/// Sanitized identity of one provider's route: what it dials and where its credentials come from.
///
/// Built so it is safe to print in an error: header *names* and the *presence* of a credential
/// source are compared, never a token, key or header value.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RouteIdentity {
    service: String,
    base_url_configured: bool,
    wire_api: String,
    env_key: Option<String>,
    bearer_token_configured: bool,
    auth_command_configured: bool,
    gateway_oauth_configured: bool,
    aws_configured: bool,
    requires_openai_auth: bool,
    header_names: Vec<String>,
    env_header_names: Vec<String>,
    catalog_url_configured: bool,
}

impl RouteIdentity {
    fn of(provider: &ModelProviderInfo) -> Self {
        let mut header_names = provider
            .http_headers
            .as_ref()
            .map(|headers| headers.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let mut env_header_names = provider
            .env_http_headers
            .as_ref()
            .map(|headers| headers.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        header_names.sort();
        env_header_names.sort();
        Self {
            service: provider
                .base_url
                .as_deref()
                .map(service_key)
                .unwrap_or_else(|| "provider-default-backend".to_string()),
            base_url_configured: provider.base_url.is_some(),
            wire_api: provider.wire_api.to_string(),
            env_key: provider.env_key.clone(),
            bearer_token_configured: provider.experimental_bearer_token.is_some(),
            auth_command_configured: provider.auth.is_some(),
            gateway_oauth_configured: provider.gateway_oauth.is_some(),
            aws_configured: provider.aws.is_some(),
            requires_openai_auth: provider.requires_openai_auth,
            header_names,
            env_header_names,
            catalog_url_configured: provider.model_catalog_url.is_some(),
        }
    }

    /// The keys that differ, as a comma-separated list of configuration key names.
    fn differences(&self, other: &Self) -> Vec<&'static str> {
        let mut diffs = Vec::new();
        if self.service != other.service {
            diffs.push("base_url");
        }
        if self.wire_api != other.wire_api {
            diffs.push("wire_api");
        }
        if self.env_key != other.env_key
            || self.bearer_token_configured != other.bearer_token_configured
        {
            diffs.push("env_key");
        }
        if self.auth_command_configured != other.auth_command_configured {
            diffs.push("auth");
        }
        if self.gateway_oauth_configured != other.gateway_oauth_configured {
            diffs.push("gateway_oauth");
        }
        if self.aws_configured != other.aws_configured {
            diffs.push("aws");
        }
        if self.requires_openai_auth != other.requires_openai_auth {
            diffs.push("requires_openai_auth");
        }
        if self.header_names != other.header_names
            || self.env_header_names != other.env_header_names
        {
            diffs.push("http_headers");
        }
        if self.catalog_url_configured != other.catalog_url_configured {
            diffs.push("model_catalog_url");
        }
        diffs
    }
}

/// Suffix every refusal carries: the supported alternative, so a refusal is actionable and never
/// reads like a dead end.
const MANUAL_ALTERNATIVE: &str = "Set `guardian_model_provider` to the same provider as \
                                  `model_provider`, or keep manual approvals with \
                                  `approvals_reviewer = \"user\"` - the panel prompt stays \
                                  available in serial local mode.";

/// Pins the Guardian review route to the parent's for `serial_local`, or refuses the combination.
///
/// Returns `None` when the mode is native (nothing is pinned and nothing is rejected, so an
/// ordinary session behaves bit-identically), and the settled route otherwise. Called on the way
/// to every reviewer session, so the check is per request rather than inferred from a config
/// field.
pub(crate) fn pin_serial_local_review_route(
    parent: &Config,
    parent_model: &str,
    review: &mut Config,
    review_model: &mut ReviewModel,
) -> anyhow::Result<Option<PinnedReviewRoute>> {
    if parent.subagent_execution_mode != SubagentExecutionMode::SerialLocal {
        return Ok(None);
    }

    let parent_route = RouteIdentity::of(&parent.model_provider);
    let review_route = RouteIdentity::of(&review.model_provider);
    let mut reasons = Vec::new();
    if parent_route.service != review_route.service {
        reasons.push(format!(
            "the reviewer would dial {} while the selected parent dials {}",
            review_route.service, parent_route.service
        ));
    }
    if parent.model_provider_id != review.model_provider_id {
        reasons.push(format!(
            "the reviewer resolves provider `{}` while the parent uses `{}`",
            review.model_provider_id, parent.model_provider_id
        ));
    }
    let diffs = parent_route.differences(&review_route);
    if !diffs.is_empty() {
        reasons.push(format!(
            "the reviewer's provider differs in {}",
            diffs
                .iter()
                .map(|key| format!("`model_providers.<reviewer>.{key}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !reasons.is_empty() {
        return Err(anyhow!(
            "serial local mode pins Guardian approval review to the selected parent's provider, \
             endpoint and credentials, but {reasons}. {MANUAL_ALTERNATIVE}",
            reasons = reasons.join("; "),
        ));
    }

    let model_pinned = review_model.model != parent_model;
    if model_pinned {
        if review_model.model_overridden {
            // An explicitly chosen reviewer model is a policy decision, not a routing accident.
            return Err(anyhow!(
                "serial local mode pins Guardian approval review to the model the parent selected \
                 (`{parent_model}`), but the model catalog pins the reviewer to `{reviewer}` \
                 through `auto_review_model_override`. Remove that override for `{parent_model}`, \
                 or keep manual approvals with `approvals_reviewer = \"user\"`.",
                reviewer = review_model.model,
            ));
        }
        // The effort came from the reviewer slug's own presets; the parent's model may not
        // advertise it, and a local server that rejects an unknown effort fails the review. Leave
        // it to the provider default instead of sending a value the pinned model never declared.
        review_model.reasoning_effort = None;
        review_model.model = parent_model.to_string();
    }

    // Pin, rather than only verify: whatever the reviewer config carried on the way in is replaced
    // by the parent's resolved route, so the request that follows cannot drift from what this
    // function just checked.
    review
        .model_provider_id
        .clone_from(&parent.model_provider_id);
    review.model_provider = parent.model_provider.clone();
    review.model_providers = parent.model_providers.clone();
    review.guardian_model_provider = None;
    review.model = Some(review_model.model.clone());

    Ok(Some(PinnedReviewRoute {
        service: parent_route.service,
        provider_id: parent.model_provider_id.clone(),
        model: review_model.model.clone(),
        model_pinned,
    }))
}

#[cfg(test)]
#[path = "serial_route_tests.rs"]
mod tests;
