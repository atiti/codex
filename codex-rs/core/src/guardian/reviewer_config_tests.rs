use super::*;
use codex_guardian_reviewer::select_review_model;
use codex_model_provider::create_model_provider;
use codex_models_manager::model_info::model_info_from_slug;
use pretty_assertions::assert_eq;

fn routed_provider(reviewer: Option<&str>) -> ModelProviderInfo {
    ModelProviderInfo {
        name: "routed-provider".to_string(),
        base_url: Some("https://routed.example.invalid/v1".to_string()),
        approval_review_model: reviewer.map(str::to_owned),
        ..Default::default()
    }
}

/// Mirrors production selection with an empty reviewer catalog, so explicit
/// overrides are honored and defaults otherwise fall back to the parent model.
fn select_from(parent_model: &ModelInfo, provider_info: ModelProviderInfo) -> String {
    let provider = create_model_provider(provider_info, /*auth_manager*/ None);
    let (review_model, _) = select_review_model(
        &review_parent_model(parent_model, provider.info()),
        /*parent_reasoning_effort*/ None,
        default_review_model_id(parent_model, provider.as_ref()),
        Vec::new(),
    );
    review_model.model
}

#[test]
fn routed_provider_supplies_reviewer_when_model_has_none() {
    let parent_model = model_info_from_slug("deepseek-v4-pro");

    assert_eq!(
        select_from(&parent_model, routed_provider(Some("deepseek-flash"))),
        "deepseek-flash"
    );
}

#[test]
fn explicit_model_reviewer_remains_binding_over_provider_config() {
    let mut parent_model = model_info_from_slug("deepseek-v4-pro");
    parent_model.auto_review_model_override = Some("explicit-reviewer".to_string());

    assert!(matches!(
        review_parent_model(&parent_model, &routed_provider(Some("deepseek-flash"))),
        Cow::Borrowed(_)
    ));
    assert_eq!(
        select_from(&parent_model, routed_provider(Some("deepseek-flash"))),
        "explicit-reviewer"
    );
}

#[test]
fn routed_provider_without_reviewer_keeps_parent_fallback() {
    let parent_model = model_info_from_slug("deepseek-v4-pro");
    for reviewer in [None, Some(""), Some("   ")] {
        assert!(matches!(
            review_parent_model(&parent_model, &routed_provider(reviewer)),
            Cow::Borrowed(_)
        ));
        assert_eq!(
            select_from(&parent_model, routed_provider(reviewer)),
            "deepseek-v4-pro"
        );
    }
}

#[test]
fn built_in_providers_keep_their_reviewer_selection() {
    let parent_model = model_info_from_slug("gpt-5.5");
    for mut provider_info in [
        ModelProviderInfo::create_openai_provider(/*base_url*/ None),
        ModelProviderInfo::create_gcp_provider(),
        ModelProviderInfo::create_amazon_bedrock_provider(/*aws*/ None),
    ] {
        provider_info.approval_review_model = Some("must-not-apply".to_string());
        let provider = create_model_provider(provider_info.clone(), /*auth_manager*/ None);

        assert!(matches!(
            review_parent_model(&parent_model, &provider_info),
            Cow::Borrowed(_)
        ));
        assert_eq!(
            default_review_model_id(&parent_model, provider.as_ref()),
            provider.approval_review_preferred_model()
        );
        assert_ne!(select_from(&parent_model, provider_info), "must-not-apply");
    }
}
