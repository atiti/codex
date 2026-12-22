//! Process-local proof for a configured, directly authenticated provider request.

use std::collections::HashMap;
use std::fmt;
use std::sync::OnceLock;

use codex_api::AuthError;
use codex_api::AuthHeadersFuture;
use codex_api::AuthProvider;
use codex_api::Provider;
use codex_api::SharedAuthProvider;
use codex_model_provider_info::ModelProviderInfo;
use http::HeaderMap;
use http::HeaderName;
use url::Host;
use url::Url;

use crate::ModelProvider;
use crate::auth::bearer_auth_for_provider;

const CREDENTIAL_HEADERS: [&str; 3] = ["authorization", "api-key", "x-api-key"];
const UNVERIFIABLE_HEADERS: [&str; 4] = [
    "cookie",
    "host",
    "proxy-authorization",
    "x-agentroute-guardian-bridge",
];

/// Opaque identity of a directly configured credential and destination.
///
/// The process key prevents correlation across restarts. The identity has no
/// serialization API and its debug output never prints credential material.
#[derive(Clone, PartialEq, Eq)]
pub struct StaticGuardianCredential(blake3::Hash);

impl fmt::Debug for StaticGuardianCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StaticGuardianCredential")
            .finish_non_exhaustive()
    }
}

impl StaticGuardianCredential {
    /// Capture the current static keys and configured destination without resolving a login.
    pub fn capture(provider: &dyn ModelProvider) -> Option<Self> {
        if !provider.supports_static_guardian_credentials() {
            return None;
        }
        Self::configured(provider.info())
    }

    /// Whether this provider still resolves the same static credentials and destination.
    pub fn is_current(&self, provider: &dyn ModelProvider) -> bool {
        Self::capture(provider).as_ref() == Some(self)
    }

    fn configured(info: &ModelProviderInfo) -> Option<Self> {
        let (provider, headers) = Self::configured_headers(info)?;
        Self::from_headers(info, &provider, &headers)
    }

    fn configured_headers(info: &ModelProviderInfo) -> Option<(Provider, HeaderMap)> {
        let provider = info.to_api_provider(/*auth_mode*/ None).ok()?;
        let mut headers = provider.headers.clone();
        if let Some(bearer) = bearer_auth_for_provider(info).ok()? {
            // An invalid value is otherwise silently omitted by BearerAuthProvider.
            if !bearer.to_auth_headers().ok()?.contains_key("authorization") {
                return None;
            }
            bearer.add_auth_headers(&mut headers).ok()?;
        }
        Some((provider, headers))
    }

    pub(crate) fn from_resolved(
        info: &ModelProviderInfo,
        provider: &Provider,
        auth: &dyn AuthProvider,
    ) -> Option<Self> {
        let mut headers = provider.headers.clone();
        auth.add_auth_headers(&mut headers).ok()?;
        Self::from_headers(info, provider, &headers)
    }

    fn from_headers(
        info: &ModelProviderInfo,
        provider: &Provider,
        headers: &HeaderMap,
    ) -> Option<Self> {
        static PROCESS_KEY: OnceLock<[u8; 32]> = OnceLock::new();
        let key = PROCESS_KEY.get_or_init(rand::random);
        let material = Self::material(info, provider, headers)?;
        Some(Self(blake3::keyed_hash(key, &material)))
    }

    /// The raw credential and destination this proof covers, for a keyed digest that outlives
    /// the process. It contains the configured keys, so never store or log it.
    pub(crate) fn durable_material(&self, provider: &dyn ModelProvider) -> Option<Vec<u8>> {
        if !provider.supports_static_guardian_credentials() {
            return None;
        }
        let info = provider.info();
        let (api_provider, headers) = Self::configured_headers(info)?;
        (Self::from_headers(info, &api_provider, &headers).as_ref() == Some(self))
            .then(|| Self::material(info, &api_provider, &headers))?
    }

    fn material(
        info: &ModelProviderInfo,
        provider: &Provider,
        headers: &HeaderMap,
    ) -> Option<Vec<u8>> {
        if info.requires_openai_auth
            || info.auth.is_some()
            || info.gateway_oauth.is_some()
            || info.aws.is_some()
            || info.is_amazon_bedrock()
            || info.is_gcp()
            || UNVERIFIABLE_HEADERS
                .iter()
                .any(|name| headers.contains_key(*name))
            || !CREDENTIAL_HEADERS
                .iter()
                .any(|name| headers.get(*name).is_some_and(|value| !value.is_empty()))
        {
            return None;
        }
        let base_url = Url::parse(info.base_url.as_deref()?).ok()?;
        if (base_url.scheme() != "https"
            && !(base_url.scheme() == "http" && is_loopback(&base_url)))
            || !base_url.username().is_empty()
            || base_url.password().is_some()
            || base_url.query().is_some()
            || base_url.fragment().is_some()
            || provider.base_url != info.base_url.as_deref()?
        {
            return None;
        }

        let mut material = Vec::new();
        push_field(&mut material, base_url.as_str().as_bytes());
        let mut query = provider.query_params.iter().flatten().collect::<Vec<_>>();
        query.sort_unstable();
        material.extend_from_slice(&(query.len() as u64).to_le_bytes());
        for (name, value) in query {
            push_field(&mut material, name.as_bytes());
            push_field(&mut material, value.as_bytes());
        }
        let tracked_headers = credential_header_names(info)?;
        for name in tracked_headers {
            push_field(&mut material, name.as_str().as_bytes());
            let values = headers.get_all(name);
            material.extend_from_slice(&(values.iter().count() as u64).to_le_bytes());
            for value in values.iter() {
                push_field(&mut material, value.as_bytes());
            }
        }
        Some(material)
    }
}

/// Whether this is a local destination with nothing configured that could identify an account.
///
/// Such a route has no credential that could rotate. Anything that might carry one, including
/// custom headers, query parameters or a remote destination, does not qualify.
pub fn is_credential_free_loopback_route(provider: &dyn ModelProvider) -> bool {
    let info = provider.info();
    provider.supports_static_guardian_credentials()
        && !info.requires_openai_auth
        && info.env_key.is_none()
        && info.experimental_bearer_token.is_none()
        && info.auth.is_none()
        && info.gateway_oauth.is_none()
        && info.aws.is_none()
        && !info.is_amazon_bedrock()
        && !info.is_gcp()
        && info.query_params.as_ref().is_none_or(HashMap::is_empty)
        && info.http_headers.as_ref().is_none_or(HashMap::is_empty)
        && info.env_http_headers.as_ref().is_none_or(HashMap::is_empty)
        && info
            .base_url
            .as_deref()
            .and_then(|url| Url::parse(url).ok())
            .is_some_and(|url| {
                is_loopback(&url) && url.username().is_empty() && url.password().is_none()
            })
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        Some(Host::Domain(_)) | None => false,
    }
}

fn credential_header_names(info: &ModelProviderInfo) -> Option<Vec<HeaderName>> {
    let mut names = CREDENTIAL_HEADERS
        .into_iter()
        .map(HeaderName::from_static)
        .collect::<Vec<_>>();
    for name in info
        .http_headers
        .iter()
        .flat_map(|headers| headers.keys())
        .chain(
            info.env_http_headers
                .iter()
                .flat_map(|headers| headers.keys()),
        )
    {
        names.push(HeaderName::try_from(name).ok()?);
    }
    names.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
    names.dedup();
    Some(names)
}

/// Length prefixes keep adjacent fields from being read as one another.
pub(crate) fn push_field(material: &mut Vec<u8>, bytes: &[u8]) {
    material.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    material.extend_from_slice(bytes);
}

/// Validate actual merged headers at auth application, including retries and handshakes.
pub(crate) struct StaticGuardianRequestAuth {
    pub(crate) identity: StaticGuardianCredential,
    pub(crate) info: ModelProviderInfo,
    pub(crate) provider: Provider,
    pub(crate) inner: SharedAuthProvider,
}

impl AuthProvider for StaticGuardianRequestAuth {
    fn add_auth_headers(&self, headers: &mut HeaderMap) -> Result<(), AuthError> {
        self.inner.add_auth_headers(headers)
    }

    fn apply_auth_headers(&self, headers: HeaderMap) -> AuthHeadersFuture<'_> {
        Box::pin(async move {
            let headers = self.inner.apply_auth_headers(headers).await?;
            if StaticGuardianCredential::configured(&self.info).as_ref() != Some(&self.identity)
                || StaticGuardianCredential::from_headers(&self.info, &self.provider, &headers)
                    .as_ref()
                    != Some(&self.identity)
            {
                return Err(AuthError::Build(
                    "static Guardian request credentials changed".into(),
                ));
            }
            Ok(headers)
        })
    }
}

#[cfg(test)]
#[path = "static_guardian_credential_tests.rs"]
mod tests;
