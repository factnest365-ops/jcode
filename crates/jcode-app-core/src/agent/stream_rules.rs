use regex::Regex;
use std::collections::HashSet;
use std::path::Path;

/// Configuration loaded from stream-rules.json
#[derive(Debug, Clone, serde::Deserialize)]
pub struct StreamRulesConfig {
    pub rules: Vec<StreamRule>,
}

/// A single stream rule definition
#[derive(Debug, Clone, serde::Deserialize)]
pub struct StreamRule {
    pub name: String,
    /// Regex pattern to match against the accumulated output buffer
    pub pattern: String,
    /// Text injected as a system reminder when the rule fires
    pub inject: String,
    /// Only fire once per turn (default: false)
    #[serde(default)]
    pub once_per_turn: bool,
    /// "warning" or "error" (default: "warning")
    #[serde(default = "default_severity")]
    pub severity: String,
}

fn default_severity() -> String {
    "warning".to_string()
}

/// A compiled (regex compiled) stream rule
struct CompiledRule {
    name: String,
    pattern: Regex,
    inject: String,
    once_per_turn: bool,
    #[allow(dead_code)]
    severity: String,
}

/// Result of a successful stream rule match.
#[derive(Debug)]
pub struct CheckResult {
    pub name: String,
    pub inject: String,
}

/// Engine that checks accumulated text output against stream rules.
///
/// On each check, the engine tests the full accumulated buffer against every
/// compiled rule pattern. The first match is returned, and the engine tracks
/// which rules have already fired this turn to support `once_per_turn`.
pub struct StreamRuleEngine {
    rules: Vec<CompiledRule>,
    triggered_this_turn: HashSet<String>,
}

impl StreamRuleEngine {
    /// Create an empty engine with no rules loaded.
    pub fn new() -> Self {
        Self {
            rules: Vec::new(),
            triggered_this_turn: HashSet::new(),
        }
    }

    /// Load rules from `~/.jcode/stream-rules.json` (global) and
    /// `.jcode/stream-rules.json` under the working directory (project-local).
    ///
    /// Project-local rules are loaded *after* global rules, so they can
    /// override or supplement them. Both files are optional.
    pub fn load(working_dir: Option<&Path>) -> Self {
        let mut engine = Self::new();

        // Load global rules from ~/.jcode/stream-rules.json
        if let Ok(jcode_dir) = crate::storage::jcode_dir() {
            let global_path = jcode_dir.join("stream-rules.json");
            engine.load_from_file(&global_path);
        }

        // Load project-local rules from .jcode/stream-rules.json
        if let Some(wd) = working_dir {
            let project_path = wd.join(".jcode").join("stream-rules.json");
            engine.load_from_file(&project_path);
        }

        engine
    }

    /// Append rules from a JSON file.
    fn load_from_file(&mut self, path: &Path) {
        let content = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                crate::logging::warn(&format!(
                    "Failed to read stream rules file {:?}: {}",
                    path, e
                ));
                return;
            }
        };

        let config: StreamRulesConfig = match serde_json::from_str(&content) {
            Ok(c) => c,
            Err(e) => {
                crate::logging::warn(&format!(
                    "Failed to parse stream rules file {:?}: {}",
                    path, e
                ));
                return;
            }
        };

        for rule in config.rules {
            let pattern = match Regex::new(&rule.pattern) {
                Ok(re) => re,
                Err(e) => {
                    crate::logging::warn(&format!(
                        "Invalid regex pattern in stream rule '{}': {}",
                        rule.name, e
                    ));
                    continue;
                }
            };
            self.rules.push(CompiledRule {
                name: rule.name,
                pattern,
                inject: rule.inject,
                once_per_turn: rule.once_per_turn,
                severity: rule.severity,
            });
        }
    }

    /// Check the accumulated text buffer against all rules.
    ///
    /// Returns `Some(CheckResult)` with the rule name and injection text.
    /// Rules with `once_per_turn: true` that have already fired this turn are
    /// skipped until [`reset_turn`] is called.
    pub fn check(&mut self, buffer: &str) -> Option<CheckResult> {
        for rule in &self.rules {
            if rule.once_per_turn && self.triggered_this_turn.contains(&rule.name) {
                continue;
            }
            if rule.pattern.is_match(buffer) {
                self.triggered_this_turn.insert(rule.name.clone());
                return Some(CheckResult {
                    name: rule.name.clone(),
                    inject: rule.inject.clone(),
                });
            }
        }
        None
    }

    /// Reset per-turn triggered-rule tracking (call at the start of each turn).
    pub fn reset_turn(&mut self) {
        self.triggered_this_turn.clear();
    }
}
