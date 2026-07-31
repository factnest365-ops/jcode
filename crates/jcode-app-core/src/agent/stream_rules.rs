use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Configuration loaded from stream-rules.json
#[derive(Debug, Clone, Deserialize)]
pub struct StreamRulesConfig {
    pub rules: Vec<StreamRule>,
}

/// What portion of the accumulated output a rule tests its pattern against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MatchOn {
    /// The whole accumulated output since the last turn retry (default).
    #[default]
    Buffer,
    /// Only text appended since the previous check. Lets a rule fire on a
    /// phrase the moment it appears without re-matching earlier output.
    Delta,
    /// Only the last line of the accumulated output.
    Line,
}

/// What the engine does when a rule matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RuleAction {
    /// Inject `inject` as a system reminder, clear the buffered output, and
    /// retry the turn (legacy behavior).
    #[default]
    Inject,
    /// Rewrite the matched text in the buffered output with `replacement`
    /// (group-expanded) and continue streaming without a retry.
    Replace,
    /// Halt the turn with `stop_message` surfaced to the caller.
    Stop,
}

/// A single stream rule definition.
///
/// Templates (`inject`, `replacement`, `stop_message`) may reference regex
/// capture groups as `$1`, `$2`, ... which are expanded from the match.
#[derive(Debug, Clone, Deserialize)]
pub struct StreamRule {
    pub name: String,
    /// Regex pattern to match against the selected output portion.
    pub pattern: String,
    /// Text injected as a system reminder when an `inject` rule fires.
    #[serde(default)]
    pub inject: String,
    /// Which portion of the output to test (default: buffer).
    #[serde(default)]
    pub match_on: MatchOn,
    /// What to do on a match (default: inject).
    #[serde(default)]
    pub action: RuleAction,
    /// Replacement text for the `replace` action (group-expanded).
    #[serde(default)]
    pub replacement: String,
    /// Message surfaced when a `stop` action fires (group-expanded).
    #[serde(default)]
    pub stop_message: String,
    /// Only fire once per turn (default: false).
    #[serde(default)]
    pub once_per_turn: bool,
    /// Minimum seconds between fires, persisted across turns and restarts.
    #[serde(default)]
    pub cooldown_secs: u64,
    /// Maximum fires per turn; 0 means unlimited (default: 0).
    #[serde(default)]
    pub max_fires_per_turn: usize,
    /// Set to false to disable the rule without deleting it (default: true).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// "warning" or "error" (default: "warning").
    #[serde(default = "default_severity")]
    pub severity: String,
}

fn default_true() -> bool {
    true
}

fn default_severity() -> String {
    "warning".to_string()
}

/// A compiled (regex compiled) stream rule.
struct CompiledRule {
    name: String,
    pattern: Regex,
    inject: String,
    match_on: MatchOn,
    action: RuleAction,
    replacement: String,
    stop_message: String,
    once_per_turn: bool,
    cooldown_secs: u64,
    max_fires_per_turn: usize,
    enabled: bool,
    #[allow(dead_code)]
    severity: String,
}

/// Result of a successful stream rule match.
#[derive(Debug)]
pub struct CheckResult {
    pub name: String,
    pub action: RuleAction,
    /// For `Inject`: the system reminder text (group-expanded). For `Stop`:
    /// the message to surface. Empty for `Replace`.
    pub message: String,
    /// For `Replace`: the corrected buffered output (group-expanded).
    pub replacement: Option<String>,
}

/// Durable per-rule counters persisted across turns and restarts.
#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedRuleCounters {
    total_fires: u64,
    /// Unix seconds of the last time this rule fired.
    last_fired_unix: Option<u64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedRuleState {
    rules: HashMap<String, PersistedRuleCounters>,
}

/// Engine that checks accumulated text output against stream rules.
///
/// On each check, the engine tests the selected portion of the buffer against
/// every enabled rule. The first match is returned, and the engine tracks
/// which rules have already fired this turn (`once_per_turn`,
/// `max_fires_per_turn`) as well as a persisted wall-clock cooldown
/// (`cooldown_secs`) stored in `~/.jcode/stream-rules-state.json`.
pub struct StreamRuleEngine {
    rules: Vec<CompiledRule>,
    triggered_this_turn: HashSet<String>,
    fires_this_turn: HashMap<String, usize>,
    last_checked_len: usize,
    baseline_established: bool,
    persisted: PersistedRuleState,
    state_path: Option<PathBuf>,
}

impl StreamRuleEngine {
    /// Create an empty engine with no rules loaded.
    pub fn new() -> Self {
        Self {
            rules: Vec::new(),
            triggered_this_turn: HashSet::new(),
            fires_this_turn: HashMap::new(),
            last_checked_len: 0,
            baseline_established: false,
            persisted: PersistedRuleState::default(),
            state_path: None,
        }
    }

    /// Load rules from `~/.jcode/stream-rules.json` (global) and
    /// `.jcode/stream-rules.json` under the working directory (project-local).
    ///
    /// Project-local rules are loaded *after* global rules, so they can
    /// override or supplement them. Both files are optional. Persisted rule
    /// counters are loaded from `~/.jcode/stream-rules-state.json`.
    pub fn load(working_dir: Option<&Path>) -> Self {
        let mut engine = Self::new();

        // Durable per-rule state (cooldown timestamps, total fire counts).
        if let Ok(jcode_dir) = crate::storage::jcode_dir() {
            let state_path = jcode_dir.join("stream-rules-state.json");
            if let Ok(content) = std::fs::read_to_string(&state_path) {
                if let Ok(state) = serde_json::from_str::<PersistedRuleState>(&content) {
                    engine.persisted = state;
                    engine.state_path = Some(state_path);
                }
            } else {
                engine.state_path = Some(state_path);
            }
        }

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
                match_on: rule.match_on,
                action: rule.action,
                replacement: rule.replacement,
                stop_message: rule.stop_message,
                once_per_turn: rule.once_per_turn,
                cooldown_secs: rule.cooldown_secs,
                max_fires_per_turn: rule.max_fires_per_turn,
                enabled: rule.enabled,
                severity: rule.severity,
            });
        }
    }

    /// Check the accumulated text buffer against all rules.
    ///
    /// The buffer is the full text emitted since the last turn retry; the
    /// engine derives the appended delta internally from the previous call.
    /// Returns `Some(CheckResult)` with the rule name, action, and
    /// group-expanded payload. Rules that are disabled, on cooldown, or past
    /// their per-turn limits are skipped until [`reset_turn`] is called.
    pub fn check(&mut self, buffer: &str) -> Option<CheckResult> {
        let delta = if !self.baseline_established {
            // First check establishes the watch baseline: text already in the
            // buffer is pre-existing output, not newly streamed text.
            self.baseline_established = true;
            ""
        } else if buffer.len() >= self.last_checked_len {
            &buffer[self.last_checked_len..]
        } else {
            // The buffer was cleared or replaced since the last check.
            buffer
        };
        self.last_checked_len = buffer.len();

        let now_unix = unix_now_secs();
        for rule in &self.rules {
            if !rule.enabled {
                continue;
            }
            if rule.once_per_turn && self.triggered_this_turn.contains(&rule.name) {
                continue;
            }
            if rule.max_fires_per_turn > 0
                && self.fires_this_turn.get(&rule.name).copied().unwrap_or(0)
                    >= rule.max_fires_per_turn
            {
                continue;
            }
            if rule.cooldown_secs > 0 {
                if let Some(last) = self
                    .persisted
                    .rules
                    .get(&rule.name)
                    .and_then(|counters| counters.last_fired_unix)
                {
                    if now_unix.saturating_sub(last) < rule.cooldown_secs {
                        continue;
                    }
                }
            }

            let target = match rule.match_on {
                MatchOn::Buffer => buffer,
                MatchOn::Delta => delta,
                MatchOn::Line => buffer.lines().next_back().unwrap_or_default(),
            };
            let Some(captures) = rule.pattern.captures(target) else {
                continue;
            };

            // Build the full result from immutable rule data first, then
            // mutate engine bookkeeping, so the borrow checker is satisfied.
            let name = rule.name.clone();
            let action = rule.action;
            let expanded = |template: &str| expand_template(&captures, template);
            let result = match action {
                RuleAction::Inject => CheckResult {
                    name: name.clone(),
                    action: RuleAction::Inject,
                    message: expanded(&rule.inject),
                    replacement: None,
                },
                RuleAction::Replace => CheckResult {
                    name: name.clone(),
                    action: RuleAction::Replace,
                    message: String::new(),
                    // Substitute the matched region inside the whole buffer
                    // (regex handles $1-style group references natively).
                    replacement: Some(
                        rule.pattern
                            .replace(buffer, &rule.replacement)
                            .into_owned(),
                    ),
                },
                RuleAction::Stop => CheckResult {
                    name: name.clone(),
                    action: RuleAction::Stop,
                    message: expanded(&rule.stop_message),
                    replacement: None,
                },
            };

            self.triggered_this_turn.insert(name.clone());
            let fires = self.fires_this_turn.entry(name.clone()).or_insert(0);
            *fires += 1;
            self.persist_fire(&name, now_unix);
            return Some(result);
        }
        None
    }

    /// Reset per-turn triggered-rule tracking (call at the start of each turn).
    pub fn reset_turn(&mut self) {
        self.triggered_this_turn.clear();
        self.fires_this_turn.clear();
        self.last_checked_len = 0;
        self.baseline_established = false;
    }

    /// Persist a fire: bump the total counter and record the wall-clock
    /// timestamp so `cooldown_secs` survives turn retries and restarts.
    fn persist_fire(&mut self, name: &str, now_unix: u64) {
        let counters = self.persisted.rules.entry(name.to_string()).or_default();
        counters.total_fires += 1;
        counters.last_fired_unix = Some(now_unix);

        let Some(state_path) = self.state_path.as_ref() else {
            return;
        };
        if let Ok(json) = serde_json::to_string_pretty(&self.persisted) {
            if let Err(e) = std::fs::write(state_path, json) {
                crate::logging::warn(&format!(
                    "Failed to persist stream rule state to {:?}: {}",
                    state_path, e
                ));
            }
        }
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Expand `$1`, `$2`, ... capture-group references in a template from a
/// successful regex match. Unknown or out-of-range references are left as-is.
fn expand_template(captures: &regex::Captures<'_>, template: &str) -> String {
    let mut out = template.to_string();
    for idx in 1..captures.len() {
        if let Some(group) = captures.get(idx) {
            out = out.replace(&format!("${}", idx), group.as_str());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_home() -> (tempfile::TempDir, std::path::PathBuf) {
        let home = tempfile::tempdir().expect("home");
        let prev_home = std::env::var_os("JCODE_HOME");
        crate::env::set_var("JCODE_HOME", home.path());
        (home, prev_home.map(|value| value.into()).unwrap_or_default())
    }

    fn restore_home(prev: std::path::PathBuf) {
        if prev.as_os_str().is_empty() {
            crate::env::remove_var("JCODE_HOME");
        } else {
            crate::env::set_var("JCODE_HOME", prev);
        }
    }

    #[test]
    fn legacy_config_fields_still_work() {
        let mut engine = StreamRuleEngine::new();
        let path = std::env::temp_dir().join(format!(
            "stream-rules-legacy-{}.json",
            std::process::id()
        ));
        let mut file = std::fs::File::create(&path).expect("create rules file");
        writeln!(
            file,
            r#"{{"rules":[{{"name":"warn-secrets","pattern":"sk-[a-z0-9]+","inject":"Do not print secrets","once_per_turn":true,"severity":"error"}}]}}"#
        )
        .expect("write rules");
        engine.load_from_file(&path);
        let _ = std::fs::remove_file(&path);

        let result = engine.check("my token is sk-abc123").expect("rule fires");
        assert_eq!(result.name, "warn-secrets");
        assert_eq!(result.action, RuleAction::Inject);
        assert_eq!(result.message, "Do not print secrets");
        // once_per_turn suppresses a second fire this turn
        assert!(engine.check("another sk-xyz789").is_none());
    }

    #[test]
    fn inject_template_expands_capture_groups() {
        let mut engine = StreamRuleEngine::new();
        let path = std::env::temp_dir().join(format!(
            "stream-rules-groups-{}.json",
            std::process::id()
        ));
        let mut file = std::fs::File::create(&path).expect("create rules file");
        writeln!(
            file,
            r#"{{"rules":[{{"name":"capture","pattern":"error in ([a-z]+):(\\d+)","inject":"Fix $1 at line $2"}}]}}"#
        )
        .expect("write rules");
        engine.load_from_file(&path);
        let _ = std::fs::remove_file(&path);

        let result = engine
            .check("build failed: error in parser:42")
            .expect("rule fires");
        assert_eq!(result.message, "Fix parser at line 42");
    }

    #[test]
    fn match_on_delta_only_fires_on_new_text() {
        let mut engine = StreamRuleEngine::new();
        let path = std::env::temp_dir().join(format!(
            "stream-rules-delta-{}.json",
            std::process::id()
        ));
        let mut file = std::fs::File::create(&path).expect("create rules file");
        writeln!(
            file,
            r#"{{"rules":[{{"name":"delta-only","pattern":"oops","match_on":"delta","inject":"watch it"}}]}}"#
        )
        .expect("write rules");
        engine.load_from_file(&path);
        let _ = std::fs::remove_file(&path);

        // The first check establishes the baseline: "oops" already in the
        // buffer is pre-existing output, so it must not fire the rule.
        assert!(engine.check("something oops here").is_none());
        // New text containing "oops" triggers the rule.
        assert!(engine.check("something oops here and now oops").is_some());
    }

    #[test]
    fn match_on_line_only_matches_last_line() {
        let mut engine = StreamRuleEngine::new();
        let path = std::env::temp_dir().join(format!(
            "stream-rules-line-{}.json",
            std::process::id()
        ));
        let mut file = std::fs::File::create(&path).expect("create rules file");
        writeln!(
            file,
            r#"{{"rules":[{{"name":"line-only","pattern":"danger","match_on":"line","inject":"halt"}}]}}"#
        )
        .expect("write rules");
        engine.load_from_file(&path);
        let _ = std::fs::remove_file(&path);

        // "danger" appears only in the first line, not the last.
        assert!(engine.check("danger\nall clear").is_none());
        assert!(engine.check("all clear\ndanger").is_some());
    }

    #[test]
    fn replace_action_returns_corrected_buffer() {
        let mut engine = StreamRuleEngine::new();
        let path = std::env::temp_dir().join(format!(
            "stream-rules-replace-{}.json",
            std::process::id()
        ));
        let mut file = std::fs::File::create(&path).expect("create rules file");
        writeln!(
            file,
            r#"{{"rules":[{{"name":"sanitize","pattern":"secret-([a-z0-9]+)","action":"replace","replacement":"***-$1"}}]}}"#
        )
        .expect("write rules");
        engine.load_from_file(&path);
        let _ = std::fs::remove_file(&path);

        let result = engine
            .check("the value is secret-abc123 here")
            .expect("rule fires");
        assert_eq!(result.action, RuleAction::Replace);
        assert_eq!(
            result.replacement.as_deref(),
            Some("the value is ***-abc123 here")
        );
    }

    #[test]
    fn stop_action_returns_message() {
        let mut engine = StreamRuleEngine::new();
        let path = std::env::temp_dir().join(format!(
            "stream-rules-stop-{}.json",
            std::process::id()
        ));
        let mut file = std::fs::File::create(&path).expect("create rules file");
        writeln!(
            file,
            r#"{{"rules":[{{"name":"forbidden","pattern":"rm -rf /","action":"stop","stop_message":"Refusing output"}}]}}"#
        )
        .expect("write rules");
        engine.load_from_file(&path);
        let _ = std::fs::remove_file(&path);

        let result = engine.check("you should never rm -rf / now").expect("fires");
        assert_eq!(result.action, RuleAction::Stop);
        assert_eq!(result.message, "Refusing output");
    }

    #[test]
    fn disabled_rule_never_fires() {
        let mut engine = StreamRuleEngine::new();
        let path = std::env::temp_dir().join(format!(
            "stream-rules-disabled-{}.json",
            std::process::id()
        ));
        let mut file = std::fs::File::create(&path).expect("create rules file");
        writeln!(
            file,
            r#"{{"rules":[{{"name":"off","pattern":"boom","inject":"x","enabled":false}}]}}"#
        )
        .expect("write rules");
        engine.load_from_file(&path);
        let _ = std::fs::remove_file(&path);

        assert!(engine.check("boom").is_none());
    }

    #[test]
    fn max_fires_per_turn_limits_fires() {
        let mut engine = StreamRuleEngine::new();
        let path = std::env::temp_dir().join(format!(
            "stream-rules-max-{}.json",
            std::process::id()
        ));
        let mut file = std::fs::File::create(&path).expect("create rules file");
        writeln!(
            file,
            r#"{{"rules":[{{"name":"twice","pattern":"hit","inject":"x","max_fires_per_turn":2}}]}}"#
        )
        .expect("write rules");
        engine.load_from_file(&path);
        let _ = std::fs::remove_file(&path);

        assert!(engine.check("hit").is_some());
        assert!(engine.check("hit").is_some());
        assert!(engine.check("hit").is_none(), "third fire must be blocked");
        engine.reset_turn();
        assert!(engine.check("hit").is_some(), "limit resets per turn");
    }

    #[test]
    fn cooldown_persists_via_state_file() {
        let (home, prev_home) = temp_home();
        let rules_path = home.path().join("stream-rules.json");
        std::fs::write(
            &rules_path,
            r#"{"rules":[{"name":"cooldown","pattern":"warn","inject":"x","cooldown_secs":3600}]}"#,
        )
        .expect("write rules");

        let mut engine = StreamRuleEngine::load(None);
        assert!(engine.check("warn").is_some());

        // A fresh engine instance (simulating a new turn/restart) must honor
        // the persisted cooldown: the same rule cannot fire again immediately.
        let mut engine2 = StreamRuleEngine::load(None);
        assert!(
            engine2.check("warn").is_none(),
            "cooldown must survive engine restarts via the state file"
        );

        restore_home(prev_home);
    }
}
