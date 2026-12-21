//! Model-owned effort normalization shared by native requests and configuration update items.
//!
//! UI aliases resolve through the same model defaults and fallbacks in both paths.

use super::ModelInfo;
use super::ReasoningEffort;

impl ModelInfo {
    /// Resolves a selected effort to the value sent in an ordinary inference request.
    pub fn resolve_reasoning_effort(&self, effort: ReasoningEffort) -> ReasoningEffort {
        match effort {
            ReasoningEffort::Ultra => self
                .multi_agent_reasoning_effort
                .as_ref()
                .filter(|effort| {
                    *effort != &ReasoningEffort::Ultra
                        && self
                            .supported_reasoning_levels
                            .iter()
                            .any(|preset| &preset.effort == *effort)
                })
                .cloned()
                .or_else(|| {
                    self.supported_reasoning_levels
                        .iter()
                        .find(|preset| preset.effort == ReasoningEffort::Max)
                        .or_else(|| {
                            self.supported_reasoning_levels
                                .iter()
                                .rev()
                                .find(|preset| preset.effort != ReasoningEffort::Ultra)
                        })
                        .map(|preset| preset.effort.clone())
                })
                .unwrap_or(ReasoningEffort::Medium),
            // Keep "persistent" in local settings; the Responses API calls it "disabled".
            // A model switch can carry the selection to a model that does not accept it.
            ReasoningEffort::Persistent
                if self.supported_reasoning_levels.is_empty()
                    || self
                        .supported_reasoning_levels
                        .iter()
                        .any(|preset| preset.effort == ReasoningEffort::Persistent) =>
            {
                ReasoningEffort::Custom("disabled".to_string())
            }
            // Persistent asks for sustained work, so take the highest listed effort.
            ReasoningEffort::Persistent => self
                .supported_reasoning_levels
                .iter()
                .find(|preset| preset.effort == ReasoningEffort::Max)
                .or_else(|| {
                    self.supported_reasoning_levels
                        .iter()
                        .rev()
                        .find(|preset| preset.effort != ReasoningEffort::Ultra)
                })
                .map(|preset| preset.effort.clone())
                .unwrap_or(ReasoningEffort::Medium),
            effort => effort,
        }
    }
}
#[cfg(test)]
#[path = "reasoning_effort_tests.rs"]
mod tests;
