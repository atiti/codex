//! Keep the issuing account selector confined to the marked local bridge.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use codex_api::ApiError;
use codex_api::AuthError;
use codex_api::AuthHeaderTelemetry;
use codex_api::AuthProvider;
use codex_api::AuthProviderFuture;
use codex_api::AuthRefreshFuture;
use codex_api::Provider as ApiProvider;
use codex_api::SharedAuthProvider;
use codex_api::TransportError;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientBuilder;
use codex_http_client::HttpClientFactory;
use codex_http_client::HttpTransport;
use codex_http_client::ReqwestTransport;
use codex_http_client::RouteAwareClientPool;
use codex_model_provider::SharedModelProvider;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::ThreadId;
use http::HeaderMap;
use http::HeaderValue;
use http::StatusCode;
use url::Host;
use url::Url;

const BRIDGE_MARKER: &str = "x-agentroute-guardian-bridge";
const PARENT_RESPONSE_HEADER: &str = "x-agentroute-guardian-parent-response";
const PARENT_THREAD_HEADER: &str = "x-agentroute-guardian-parent-thread";
pub(super) const GUARDIAN_BRIDGE_REVIEW_PATH: &str = "/guardian/review";
pub(super) const GUARDIAN_BRIDGE_VERIFY_PATH: &str = "/guardian/review/verify";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GuardianBridgeEndpoint(Url);

impl GuardianBridgeEndpoint {
    pub(crate) fn same_configured_route(
        actor: &ModelProviderInfo,
        reviewer: &ModelProviderInfo,
    ) -> bool {
        let canonical = |provider: &ModelProviderInfo| {
            let url = provider.base_url.as_deref()?.trim_end_matches('/');
            Url::parse(url).ok()
        };
        match (canonical(actor), canonical(reviewer)) {
            (Some(actor), Some(reviewer)) => actor == reviewer,
            _ => actor.base_url == reviewer.base_url,
        }
    }

    pub(crate) fn is_expected(provider_id: &str, provider: &ModelProviderInfo) -> bool {
        has_bridge_marker(provider)
            || matches!(provider_id, "agentroute-claude" | "agentroute-claude-fable")
    }

    pub(crate) fn from_provider(provider: &ModelProviderInfo) -> Option<Self> {
        if !has_bridge_marker(provider)
            || provider
                .http_headers
                .as_ref()
                .is_some_and(|headers| headers.len() != 1)
            || provider.requires_openai_auth
            || provider.supports_websockets
            || provider.env_key.is_some()
            || provider.experimental_bearer_token.is_some()
            || provider.auth.is_some()
            || provider.gateway_oauth.is_some()
            || provider.aws.is_some()
            || provider.is_gcp()
            || provider
                .env_http_headers
                .as_ref()
                .is_some_and(|headers| !headers.is_empty())
            || provider
                .query_params
                .as_ref()
                .is_some_and(|query| !query.is_empty())
        {
            return None;
        }
        let uri = provider.base_url.as_deref()?.trim_end_matches('/');
        let endpoint = Url::parse(uri).ok()?;
        let is_loopback = match endpoint.host()? {
            Host::Ipv4(address) => address.is_loopback(),
            Host::Ipv6(address) => address.is_loopback(),
            Host::Domain(_) => false,
        };
        (is_loopback
            && endpoint.scheme() == "http"
            && endpoint.path() == "/v1"
            && endpoint.username().is_empty()
            && endpoint.password().is_none()
            && endpoint.query().is_none()
            && endpoint.fragment().is_none())
        .then_some(Self(endpoint))
    }

    pub(super) fn matches_resolved_provider(&self, provider: &ApiProvider) -> bool {
        let mut endpoint = self.0.clone();
        endpoint.set_path("/v1/responses");
        Url::parse(&provider.url_for_path("/responses")).as_ref() == Ok(&endpoint)
    }
}

fn has_bridge_marker(provider: &ModelProviderInfo) -> bool {
    provider.http_headers.as_ref().is_some_and(|headers| {
        headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case(BRIDGE_MARKER) && value.as_str() == "1")
    })
}

#[derive(Debug, thiserror::Error)]
#[error("Guardian cannot verify the issuing response on the Claude bridge")]
pub(crate) struct GuardianBridgeReviewUnavailable;

/// One immutable issuing response bound to a concrete bridge destination.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GuardianBridgeReviewBinding {
    pub(super) endpoint: GuardianBridgeEndpoint,
    response: HeaderValue,
    thread: HeaderValue,
}

impl GuardianBridgeReviewBinding {
    pub(crate) fn new(
        endpoint: GuardianBridgeEndpoint,
        thread: ThreadId,
        response: &str,
    ) -> Result<Self, GuardianBridgeReviewUnavailable> {
        if !response.strip_prefix("resp_").is_some_and(|suffix| {
            suffix.len() == 24
                && suffix
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        }) {
            return Err(GuardianBridgeReviewUnavailable);
        }
        let mut response =
            HeaderValue::from_str(response).map_err(|_| GuardianBridgeReviewUnavailable)?;
        response.set_sensitive(true);
        let mut thread = HeaderValue::from_str(&thread.to_string())
            .map_err(|_| GuardianBridgeReviewUnavailable)?;
        thread.set_sensitive(true);
        Ok(Self {
            endpoint,
            response,
            thread,
        })
    }

    pub(super) fn insert_headers(&self, headers: &mut HeaderMap) {
        headers.insert(PARENT_RESPONSE_HEADER, self.response.clone());
        headers.insert(PARENT_THREAD_HEADER, self.thread.clone());
    }

    pub(crate) fn classifier_client(
        &self,
        info: &ModelProviderInfo,
        factory: &HttpClientFactory,
    ) -> Option<codex_api::ResponsesClient<ReqwestTransport>> {
        if GuardianBridgeEndpoint::from_provider(info).as_ref() != Some(&self.endpoint) {
            return None;
        }
        let provider = info.to_api_provider(None).ok()?;
        self.endpoint.matches_resolved_provider(&provider).then(|| {
            codex_api::ResponsesClient::new(
                direct_bridge_transport(factory),
                provider,
                codex_model_provider::unauthenticated_auth_provider(),
            )
            .with_path(GUARDIAN_BRIDGE_REVIEW_PATH)
        })
    }

    pub(crate) fn classifier_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        self.insert_headers(&mut headers);
        headers.insert("x-openai-subagent", HeaderValue::from_static("guardian"));
        headers
    }

    pub(crate) async fn verify_classifier(
        &self,
        provider: &dyn codex_model_provider::ModelProvider,
        factory: &HttpClientFactory,
    ) -> bool {
        if GuardianBridgeEndpoint::from_provider(provider.info()).as_ref() != Some(&self.endpoint) {
            return false;
        }
        let Ok(route) = provider.info().to_api_provider(None) else {
            return false;
        };
        if !self.endpoint.matches_resolved_provider(&route) {
            return false;
        }
        let mut request = route.build_request(http::Method::POST, GUARDIAN_BRIDGE_VERIFY_PATH);
        request.headers.extend(self.classifier_headers());
        request.response_body_limit_bytes = Some(1024);
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            direct_bridge_transport(factory).execute(request),
        )
        .await
        .is_ok_and(|result| result.is_ok_and(|response| response.status == StatusCode::NO_CONTENT))
    }
}

#[derive(Debug)]
pub(super) struct BoundGuardianBridgeReview {
    pub(super) binding: Arc<GuardianBridgeReviewBinding>,
    pub(super) unavailable: AtomicBool,
}

/// Verifies a Claude actor before a distinct reviewer receives its evidence.
/// The receipt headers stay on requests sent directly to the actor's bridge.
#[derive(Debug)]
pub(crate) struct ExternalGuardianActorBridge {
    binding: GuardianBridgeReviewBinding,
    actor: SharedModelProvider,
    factory: HttpClientFactory,
    pub(super) unavailable: AtomicBool,
}

impl ExternalGuardianActorBridge {
    pub(crate) fn new(
        binding: GuardianBridgeReviewBinding,
        actor: SharedModelProvider,
        factory: HttpClientFactory,
    ) -> Self {
        Self {
            binding,
            actor,
            factory,
            unavailable: AtomicBool::new(false),
        }
    }

    pub(super) async fn verify(&self) -> Result<(), GuardianBridgeReviewUnavailable> {
        if self.unavailable.load(Ordering::Acquire)
            || !self
                .binding
                .verify_classifier(self.actor.as_ref(), &self.factory)
                .await
        {
            self.unavailable.store(true, Ordering::Release);
            return Err(GuardianBridgeReviewUnavailable);
        }
        Ok(())
    }

    pub(super) fn guard_http_auth(
        self: &Arc<Self>,
        reviewer_auth: SharedAuthProvider,
    ) -> SharedAuthProvider {
        Arc::new(VerifiedExternalGuardianAuth {
            actor_bridge: Arc::clone(self),
            reviewer_auth,
        })
    }
}

struct VerifiedExternalGuardianAuth {
    actor_bridge: Arc<ExternalGuardianActorBridge>,
    reviewer_auth: SharedAuthProvider,
}

impl AuthProvider for VerifiedExternalGuardianAuth {
    fn add_auth_headers(&self, _headers: &mut HeaderMap) -> Result<(), AuthError> {
        Err(AuthError::Build(
            GuardianBridgeReviewUnavailable.to_string(),
        ))
    }

    fn auth_header_telemetry(&self) -> Result<AuthHeaderTelemetry, AuthError> {
        self.reviewer_auth.auth_header_telemetry()
    }

    fn apply_auth(&self, request: codex_client::Request) -> AuthProviderFuture<'_> {
        Box::pin(async move {
            self.actor_bridge
                .verify()
                .await
                .map_err(|error| AuthError::Build(error.to_string()))?;
            self.reviewer_auth.apply_auth(request).await
        })
    }

    fn refresh_after_unauthorized(&self, headers: HeaderMap) -> AuthRefreshFuture<'_> {
        self.reviewer_auth.refresh_after_unauthorized(headers)
    }
}

/// The exact loopback bridge must be the HTTP peer, including when a proxy is configured.
pub(super) fn direct_bridge_transport(factory: &HttpClientFactory) -> ReqwestTransport {
    let builder = HttpClientBuilder::new()
        .without_redirects()
        .without_request_logging();
    let pool = RouteAwareClientPool::with_builder(factory.clone(), ClientRouteClass::Api, builder)
        .with_direct_proxy();
    ReqwestTransport::from_http_client(pool.into_client())
}

pub(super) fn is_binding_unavailable(error: &ApiError) -> bool {
    let ApiError::Transport(TransportError::Http { status, body, .. }) = error else {
        return false;
    };
    *status == StatusCode::NOT_FOUND
        || status.is_redirection()
        || body.as_deref().is_some_and(has_binding_unavailable_code)
}

pub(super) fn has_binding_unavailable_code(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .is_ok_and(|value| value["error"]["code"].as_str() == Some("guardian_binding_unavailable"))
}

pub(super) fn sse_binding_unavailable(event: &str) -> bool {
    if !event.contains("guardian_binding_unavailable") {
        return false;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(event) else {
        return false;
    };
    let error = match value["type"].as_str() {
        Some("response.failed") => &value["response"]["error"],
        Some("error") => &value["error"],
        _ => return false,
    };
    error["code"].as_str() == Some("guardian_binding_unavailable")
        || error["type"].as_str() == Some("guardian_binding_unavailable")
}
