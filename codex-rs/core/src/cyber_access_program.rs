//! Pair ChatGPT Daybreak model requests with their program, leaving entitlement to the server.

use codex_api::AccessPrograms;
use codex_features::Feature;
use codex_login::CodexAuth;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::turn_input::CyberAccessProgram;
use std::sync::Arc;

pub use crate::session::turn_context::ContinuationCyberAccessProgram;
pub use crate::session::turn_context::prepare_prediction;
pub(crate) use crate::session::turn_context::record_prediction_source;

/// Host requirement for every model request issued by this thread.
///
/// Install in thread extension data before startup and reapply on cold resume.
/// Core snapshots it before extension callbacks; it is not inherited or persisted.
/// Every request must resolve to one listed program; backend authorization remains authoritative.
#[derive(Clone, Debug)]
pub struct RequiredCyberAccessPrograms {
    pub allowed: Vec<CyberAccessProgram>,
}

pub(crate) struct RequiredCyberAccessProgramsSnapshot(pub Arc<RequiredCyberAccessPrograms>);

impl RequiredCyberAccessPrograms {
    /// Read Core's startup snapshot, independent of later edits to the public attachment.
    pub fn for_thread(data: &codex_extension_api::ExtensionData) -> Option<Arc<Self>> {
        data.get::<RequiredCyberAccessProgramsSnapshot>()
            .map(|snapshot| Arc::clone(&snapshot.0))
    }
}

/// Configured support for explicit Cyber programs on API-key requests.
#[derive(Clone, Copy, Debug)]
pub enum ApiKeyCyberAccessPrograms {
    UnsupportedProvider,
    Disabled,
    Enabled,
}

impl ApiKeyCyberAccessPrograms {
    /// Captures the same provider and feature policy used by ordinary model requests.
    pub fn from_config(config: &crate::config::Config) -> Self {
        Self::for_provider(
            &config.model_provider,
            &config.model_provider_id,
            &config.features,
        )
    }

    /// Resolves API-key policy for the provider that will receive the request.
    pub fn for_provider(
        provider: &codex_model_provider_info::ModelProviderInfo,
        provider_id: &str,
        features: &codex_features::Features,
    ) -> Self {
        if !provider.supports_cyber_access_programs(provider_id) {
            Self::UnsupportedProvider
        } else if features.enabled(Feature::ApiKeyCyberAccessPrograms) {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }
}

pub(crate) fn for_provider(
    config: &crate::config::Config,
    program: Option<CyberAccessProgram>,
) -> Option<CyberAccessProgram> {
    program.filter(|_| {
        config
            .model_provider
            .supports_cyber_access_programs(&config.model_provider_id)
    })
}

/// Resolves an explicit program using the request's current authentication.
pub fn for_auth(
    auth: Option<&CodexAuth>,
    provider: &ModelProviderInfo,
    model: &str,
    provider_id: Option<&str>,
    program: Option<CyberAccessProgram>,
    policy: ApiKeyCyberAccessPrograms,
) -> Result<Option<AccessPrograms>> {
    if !provider.is_openai() {
        return Ok(None);
    }
    let Some(auth) = auth else {
        return Ok(None);
    };
    if auth.is_chatgpt_auth() || matches!(auth, CodexAuth::Headers(_)) {
        // A routing hook can select this model after the turn's explicit program was captured.
        // Resolve against the actual request model so ordinary subsequent turns do not inherit it.
        let program = program.or_else(|| {
            (provider_id == Some(OPENAI_PROVIDER_ID) && model == "gpt-daybreak-blue-latest")
                .then_some(CyberAccessProgram::DaybreakBlue)
        });
        return Ok(program.map(Into::into));
    }
    let Some(program) = program else {
        return Ok(None);
    };
    if !auth.is_api_key_auth() {
        return Ok(None);
    }
    match policy {
        ApiKeyCyberAccessPrograms::UnsupportedProvider => Ok(None),
        ApiKeyCyberAccessPrograms::Disabled => Err(CodexErr::InvalidRequest(
            "Cyber access programs are disabled for this API-key session.".to_owned(),
        )),
        ApiKeyCyberAccessPrograms::Enabled => Ok(Some(program.into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_programs_require_both_chatgpt_auth_and_openai_destination() {
        let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
        let openai = ModelProviderInfo::create_openai_provider(/*base_url*/ None);
        let azure = ModelProviderInfo {
            name: "agentroute-azure-direct".to_string(),
            base_url: Some("https://resource.cognitiveservices.azure.com/openai/v1".to_string()),
            ..Default::default()
        };
        let program = Some(CyberAccessProgram::DaybreakBlue);

        assert!(
            for_auth(
                Some(&auth),
                &openai,
                "gpt-5.1",
                Some(OPENAI_PROVIDER_ID),
                program,
                ApiKeyCyberAccessPrograms::Enabled
            )
            .unwrap()
            .is_some()
        );
        assert!(
            for_auth(
                Some(&auth),
                &azure,
                "gpt-daybreak-blue-latest",
                Some("azure"),
                program,
                ApiKeyCyberAccessPrograms::Enabled
            )
            .unwrap()
            .is_none()
        );
        assert!(
            for_auth(
                /*auth*/ None,
                &openai,
                "gpt-daybreak-blue-latest",
                Some(OPENAI_PROVIDER_ID),
                program,
                ApiKeyCyberAccessPrograms::Enabled
            )
            .unwrap()
            .is_none()
        );
    }
}
