//! Model routing: per-role model selection (OMP "model routing" equivalent).
//!
//! Different phases of agent work can use different models: execution,
//! review/advisor, fast/summary, planning, and search. Roles fall back through
//! a chain so a partially-configured `[agents.models]` table degrades
//! gracefully to the session's active model.

use crate::config::Config;
use std::sync::OnceLock;

/// A resolved model for a role: either an explicit override or the session
/// fallback. `model_key` may be a bare model id (session model implied) or a
/// fully-qualified `provider/model` key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModel {
    /// The model key to use (None = use the session's active model).
    pub model_key: Option<String>,
    /// Human-readable role this was resolved for.
    pub role: String,
}

impl ResolvedModel {
    pub fn explicit(key: impl Into<String>, role: impl Into<String>) -> Self {
        Self {
            model_key: Some(key.into()),
            role: role.into(),
        }
    }

    pub fn inherited(role: impl Into<String>) -> Self {
        Self {
            model_key: None,
            role: role.into(),
        }
    }
}

/// A router over the configured `[agents.models]` table.
#[derive(Debug, Clone, Default)]
pub struct ModelRouter {
    /// Optional per-role overrides. Mirrors `AgentsConfig::models`.
    pub models: crate::config::ModelRoutingConfig,
}

impl ModelRouter {
    /// Build a router from the live config.
    pub fn from_config(config: &Config) -> Self {
        Self {
            models: config.agents.models.clone(),
        }
    }

    /// Build a router from the ambient global config (calls `config::config()`).
    pub fn new() -> Self {
        Self::from_config(&crate::config::config())
    }

    /// Resolve the model for a named role.
    ///
    /// Returns `None` model_key when the role falls back to the session model.
    pub fn resolve(&self, role: &str) -> ResolvedModel {
        match self.models.for_role(role) {
            Some(key) => ResolvedModel::explicit(key, role),
            None => ResolvedModel::inherited(role),
        }
    }

    /// Resolve the model for a tool call (honors tool-level overrides).
    pub fn resolve_tool(&self, tool_name: &str) -> ResolvedModel {
        match self.models.for_tool(tool_name) {
            Some(key) => ResolvedModel::explicit(key, "tool"),
            None => ResolvedModel::inherited("tool"),
        }
    }

    /// True when a reviewer/advisor model is explicitly configured.
    pub fn has_reviewer(&self) -> bool {
        self.models.reviewer.is_some() || self.models.default.is_some()
    }
}

/// Global model router cached for cheap read access. Rebuilt lazily on first
/// use; config changes require a process restart (same as other config caches).
static GLOBAL_ROUTER: OnceLock<ModelRouter> = OnceLock::new();

/// Get the global model router, built from the ambient config.
pub fn model_router() -> &'static ModelRouter {
    GLOBAL_ROUTER.get_or_init(ModelRouter::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModelRoutingConfig;

    fn cfg(default: Option<&str>, reviewer: Option<&str>, fast: Option<&str>) -> ModelRouter {
        ModelRouter {
            models: ModelRoutingConfig {
                default: default.map(String::from),
                reviewer: reviewer.map(String::from),
                fast: fast.map(String::from),
                plan: None,
                searcher: None,
                tool_overrides: Default::default(),
            },
        }
    }

    #[test]
    fn resolves_reviewer_role() {
        let router = cfg(Some("exec-model"), Some("review-model"), None);
        assert_eq!(
            router.resolve("reviewer"),
            ResolvedModel::explicit("review-model", "reviewer")
        );
    }

    #[test]
    fn reviewer_falls_back_to_default() {
        let router = cfg(Some("exec-model"), None, None);
        assert_eq!(
            router.resolve("advisor"),
            ResolvedModel::explicit("exec-model", "advisor")
        );
    }

    #[test]
    fn unconfigured_returns_inherited() {
        let router = cfg(None, None, None);
        assert_eq!(router.resolve("reviewer"), ResolvedModel::inherited("reviewer"));
        assert!(!router.has_reviewer());
    }

    #[test]
    fn fast_role_resolves() {
        let router = cfg(Some("exec-model"), None, Some("fast-model"));
        assert_eq!(
            router.resolve("fast"),
            ResolvedModel::explicit("fast-model", "fast")
        );
    }
}
