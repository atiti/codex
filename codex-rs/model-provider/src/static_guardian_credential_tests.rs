use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use codex_login::CodexAuth;
use codex_login::default_client::ClientRedirectPolicy;
use http::HeaderValue;
use pretty_assertions::assert_eq;

use super::*;
use crate::create_model_provider;
use crate::resolve_request;

#[tokio::test]
async fn static_guardian_credential_checks_resolved_and_attached_auth() {
    for bearer in [false, true] {
        assert_resolved_credential(bearer).await;
    }
}

async fn assert_resolved_credential(bearer: bool) {
    let mut info = ModelProviderInfo {
        name: "Azure".into(),
        base_url: Some("https://azure.example.invalid/openai/v1".into()),
        ..Default::default()
    };
    if bearer {
        info.experimental_bearer_token = Some("test-azure-key".into());
    } else {
        info.http_headers = Some([("api-key".into(), "test-azure-key".into())].into());
    }

    let ambient = codex_login::test_support::auth_manager_from_optional_auth(Some(
        CodexAuth::from_api_key("ambient-login"),
    ));
    let route = create_model_provider(info.clone(), Some(ambient.clone()));
    let expected = StaticGuardianCredential::capture(route.as_ref()).unwrap();
    assert!(expected.is_current(route.as_ref()));
    assert!(!format!("{expected:?}").contains("test-azure-key"));

    let mut request = resolve_request(
        route.as_ref(),
        /*scope*/ None,
        /*routing*/ None,
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    )
    .await
    .unwrap();
    assert!(request.auth_owner.is_none());
    assert!(crate::request_auth_owner(route.as_ref()).is_none());
    assert_eq!(
        request.static_guardian_credential(route.as_ref()),
        Some(expected.clone())
    );
    request
        .require_static_guardian_credential(route.as_ref(), &expected)
        .unwrap();
    assert!(matches!(
        request.redirect_policy,
        ClientRedirectPolicy::Reject
    ));

    let headers = request.api_provider.headers.clone();
    let attached = request
        .api_auth
        .apply_auth_headers(headers.clone())
        .await
        .unwrap();
    if bearer {
        assert_eq!(attached["authorization"], "Bearer test-azure-key");
    } else {
        assert_eq!(attached["api-key"], "test-azure-key");
    }

    ambient.logout().await.unwrap();
    assert!(expected.is_current(route.as_ref()));

    // Alternate auth added after request resolution must never be accepted.
    let mut conflicting = headers;
    conflicting.insert(
        if bearer { "api-key" } else { "authorization" },
        HeaderValue::from_static("other-test-credential"),
    );
    assert!(
        request
            .api_auth
            .apply_auth_headers(conflicting)
            .await
            .is_err()
    );

    info.base_url = Some("https://other.example.invalid/openai/v1".into());
    let different_destination = create_model_provider(info, /*auth_manager*/ None);
    assert!(!expected.is_current(different_destination.as_ref()));
}

#[tokio::test]
async fn unauthenticated_managed_route_has_no_request_owner() {
    let manager = codex_login::test_support::auth_manager_from_optional_auth(None);
    let route = create_model_provider(
        ModelProviderInfo::create_openai_provider(/*base_url*/ None),
        Some(manager),
    );
    let request = resolve_request(
        route.as_ref(),
        /*scope*/ None,
        /*routing*/ None,
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    )
    .await
    .unwrap();
    assert!(request.auth_owner.is_none());
    assert!(crate::request_auth_owner(route.as_ref()).is_none());
    assert!(!request.api_auth.auth_header_telemetry().unwrap().attached);
}

#[test]
fn static_guardian_credential_fails_closed_for_anonymous_or_unresolved_env_auth() {
    let info = ModelProviderInfo {
        name: "mock".into(),
        base_url: Some("http://127.0.0.1:8080/v1".into()),
        ..Default::default()
    };
    let anonymous = create_model_provider(info.clone(), /*auth_manager*/ None);
    assert!(StaticGuardianCredential::capture(anonymous.as_ref()).is_none());
    let missing_key = create_model_provider(
        ModelProviderInfo {
            env_key: Some("CODEX_TEST_MISSING_STATIC_GUARDIAN_CREDENTIAL".into()),
            ..info
        },
        /*auth_manager*/ None,
    );
    assert!(StaticGuardianCredential::capture(missing_key.as_ref()).is_none());
}

#[test]
fn only_a_bare_loopback_route_is_credential_free() {
    let bare = ModelProviderInfo {
        name: "local".into(),
        base_url: Some("http://127.0.0.1:8080/v1".into()),
        ..Default::default()
    };
    let is_free = |info: ModelProviderInfo| {
        is_credential_free_loopback_route(
            create_model_provider(info, /*auth_manager*/ None).as_ref(),
        )
    };
    assert!(is_free(bare.clone()));
    for info in [
        ModelProviderInfo {
            base_url: Some("https://models.example.invalid/v1".into()),
            ..bare.clone()
        },
        ModelProviderInfo {
            base_url: Some("http://user:secret@127.0.0.1:8080/v1".into()),
            ..bare.clone()
        },
        ModelProviderInfo {
            env_key: Some("CODEX_TEST_MISSING_STATIC_GUARDIAN_CREDENTIAL".into()),
            ..bare.clone()
        },
        ModelProviderInfo {
            experimental_bearer_token: Some("token".into()),
            ..bare.clone()
        },
        ModelProviderInfo {
            http_headers: Some([("x-team-key".into(), "secret".into())].into()),
            ..bare.clone()
        },
        ModelProviderInfo {
            query_params: Some([("key".into(), "secret".into())].into()),
            ..bare.clone()
        },
        ModelProviderInfo {
            requires_openai_auth: true,
            ..bare.clone()
        },
    ] {
        assert!(!is_free(info.clone()), "{info:?}");
    }
}
