//! Process-local proof for a configured, directly authenticated provider request.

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
        let provider = info.to_api_provider(/*auth_mode*/ None).ok()?;
        let mut headers = provider.headers.clone();
        if let Some(bearer) = bearer_auth_for_provider(info).ok()? {
            // An invalid value is otherwise silently omitted by BearerAuthProvider.
            if !bearer.to_auth_headers().ok()?.contains_key("authorization") {
                return None;
            }
            bearer.add_auth_headers(&mut headers).ok()?;
        }
        Self::from_headers(info, &provider, &headers)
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
        let loopback = match base_url.host()? {
            Host::Ipv4(address) => address.is_loopback(),
            Host::Ipv6(address) => address.is_loopback(),
            Host::Domain(_) => false,
        };
        if (base_url.scheme() != "https" && !(base_url.scheme() == "http" && loopback))
            || !base_url.username().is_empty()
            || base_url.password().is_some()
            || base_url.query().is_some()
            || base_url.fragment().is_some()
            || provider.base_url != info.base_url.as_deref()?
        {
            return None;
        }

        static PROCESS_KEY: OnceLock<[u8; 32]> = OnceLock::new();
        let mut hash = blake3::Hasher::new_keyed(PROCESS_KEY.get_or_init(rand::random));
        hash_field(&mut hash, base_url.as_str().as_bytes());
        let mut query = provider.query_params.iter().flatten().collect::<Vec<_>>();
        query.sort_unstable();
        hash.update(&(query.len() as u64).to_le_bytes());
        for (name, value) in query {
            hash_field(&mut hash, name.as_bytes());
            hash_field(&mut hash, value.as_bytes());
        }
        let tracked_headers = credential_header_names(info)?;
        for name in tracked_headers {
            hash_field(&mut hash, name.as_str().as_bytes());
            let values = headers.get_all(name);
            hash.update(&(values.iter().count() as u64).to_le_bytes());
            for value in values.iter() {
                hash_field(&mut hash, value.as_bytes());
            }
        }
        Some(Self(hash.finalize()))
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

fn hash_field(hash: &mut blake3::Hasher, bytes: &[u8]) {
    hash.update(&(bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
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
