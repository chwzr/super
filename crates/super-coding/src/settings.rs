//! Settings: global `~/.super/agent/settings.json` deep-merged with project
//! `.super/settings.json` (project wins).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use super_ai::Transport;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CompactionMode {
    #[default]
    Summary,
    Jev,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CompactionSettings {
    pub enabled: bool,
    pub mode: CompactionMode,
    pub reserve_tokens: u64,
    pub keep_recent_tokens: u64,
    pub model_overrides: BTreeMap<String, CompactionModelOverride>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct CompactionModelOverride {
    pub reserve_tokens: Option<u64>,
    pub keep_recent_tokens: Option<u64>,
}

impl Default for CompactionSettings {
    fn default() -> Self {
        CompactionSettings {
            enabled: true,
            mode: CompactionMode::Summary,
            reserve_tokens: 16_384,
            keep_recent_tokens: 20_000,
            model_overrides: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffortMode {
    #[default]
    Fixed,
    Jev,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ReasoningEffortSettings {
    pub mode: ReasoningEffortMode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RetrySettings {
    pub enabled: bool,
    pub max_retries: u32,
    pub base_delay_ms: u64,
    pub max_agent_delay_ms: u64,
}

impl Default for RetrySettings {
    fn default() -> Self {
        RetrySettings {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 2000,
            max_agent_delay_ms: 60_000,
        }
    }
}

/// Which tools and which system prompt a session gets: the `mode` setting.
///
/// Ask a running session with `AgentSession::mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// The core tools and the simple system prompt. The `subagents` and
    /// `workflows` switches count as off, whatever they say, and a tool that
    /// is advanced-only (`AgentTool::advanced_only`) is left out.
    Basic,
    /// Every tool, and the system prompt of the advanced mode. The `subagents`
    /// and `workflows` switches decide about the agent tools and the workflow
    /// tool.
    #[default]
    Advanced,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Basic => "basic",
            Self::Advanced => "advanced",
        }
    }

    pub fn is_advanced(self) -> bool {
        self == Self::Advanced
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct SubagentSettings {
    /// Subagent tools are hidden until the user enables them.
    pub enabled: bool,
}

/// How many agents to advise the model to aim for when it writes a workflow.
///
/// This is advice sent to the model, not a cap: a prompt that clearly calls for
/// a different scale still wins. The runtime limits are the real bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum WorkflowSize {
    Small,
    #[default]
    Medium,
    Large,
    Unrestricted,
}

impl WorkflowSize {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
            Self::Unrestricted => "unrestricted",
        }
    }

    /// The agent count the model is asked to stay under, if any.
    pub fn target_agents(self) -> Option<u32> {
        match self {
            Self::Small => Some(5),
            Self::Medium => Some(10),
            Self::Large => Some(50),
            Self::Unrestricted => None,
        }
    }

    /// The size after this one in the order a settings row goes through
    /// them: small, medium, large, unrestricted, and small again.
    pub fn next(self) -> Self {
        match self {
            Self::Small => Self::Medium,
            Self::Medium => Self::Large,
            Self::Large => Self::Unrestricted,
            Self::Unrestricted => Self::Small,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WorkflowSettings {
    /// Dynamic workflows are built on subagents, so they are available only
    /// when `subagents.enabled` is also on.
    pub enabled: bool,
    /// Ask before a run starts. This is a cost gate, not a permission gate: one
    /// run can start hundreds of child agents.
    pub confirm: bool,
    /// Let a typed prompt containing `ultracode`, or asking for a workflow in
    /// plain words, start one.
    pub keyword_trigger: bool,
    /// The size the user chose, `None` while nobody chose one: the size in
    /// effect is then the default ([`WorkflowSettings::effective_size`]),
    /// and the model is told that it is the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<WorkflowSize>,
}

impl WorkflowSettings {
    /// The size in effect: the one the user chose, else medium.
    pub fn effective_size(&self) -> WorkflowSize {
        self.size.unwrap_or_default()
    }
}

impl Default for WorkflowSettings {
    fn default() -> Self {
        WorkflowSettings {
            enabled: true,
            confirm: true,
            keyword_trigger: true,
            size: None,
        }
    }
}

/// Where the branch of a new worktree starts: `worktree.baseRef`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum WorktreeBaseRef {
    /// The remote's default branch (`origin`'s), fetched first; the local
    /// `HEAD` when the repository has no such remote branch.
    #[default]
    Fresh,
    /// The local `HEAD`: the state the session's folder is in.
    Head,
}

impl WorktreeBaseRef {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Head => "head",
        }
    }
}

/// Git worktrees that `EnterWorktree` and agents with `isolation:
/// "worktree"` make.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct WorktreeSettings {
    pub base_ref: WorktreeBaseRef,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum QueueMode {
    All,
    #[default]
    OneAtATime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ProjectTrustDefault {
    #[default]
    Ask,
    Always,
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CacheWarmingMode {
    Off,
    #[default]
    Streaming,
    Idle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MermaidRendering {
    Off,
    Final,
    #[default]
    Streaming,
}

impl MermaidRendering {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Final => "final",
            Self::Streaming => "streaming",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct MarkdownSettings {
    pub code_block_indent: Option<String>,
    pub mermaid: MermaidRendering,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct WebMcpSettings {
    pub allowed_origins: Option<Vec<String>>,
    pub disallowed_origins: Vec<String>,
    pub cdp: Option<Value>,
}

/// Remote control through the SUPER platform. Only effective while signed in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct RemoteSettings {
    /// `None` keeps the default: on while signed in.
    pub enabled: Option<bool>,
    /// Accept the RPC `bash` command from remote controllers.
    pub allow_shell: Option<bool>,
}

impl RemoteSettings {
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    pub fn shell_allowed(&self) -> bool {
        self.allow_shell.unwrap_or(true)
    }
}

/// The SUPER platform (`supersovereign.eu`) sign-in, inference, and remote
/// control.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct PlatformSettings {
    /// Platform base URL. `SUPER_PLATFORM_URL` overrides it; unset means
    /// `https://supersovereign.eu`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Unknown keys survive load/save.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// The SUPER daemon (`super daemon run`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct DaemonSettings {
    /// Minutes a hosted session may sit idle with no client attached before
    /// the daemon unloads it. Unset means 60; `0` disables unloading.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_unload_minutes: Option<u64>,
    /// Whether `super` in a terminal attaches to the daemon's session for
    /// the directory when signed in. Unset means yes; `false` keeps running
    /// the engine in-process.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attach: Option<bool>,
}

impl DaemonSettings {
    pub fn idle_unload_minutes(&self) -> u64 {
        self.idle_unload_minutes.unwrap_or(60)
    }

    pub fn attach_enabled(&self) -> bool {
        self.attach.unwrap_or(true)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub default_thinking_level: Option<String>,
    pub transport: Transport,
    pub hide_thinking_block: bool,
    pub theme: Option<String>,
    pub quiet_startup: bool,
    pub default_project_trust: ProjectTrustDefault,
    pub compaction: CompactionSettings,
    /// Let the model edit its live conversation through a private JSON file.
    pub experimental_context_file: bool,
    pub reasoning_effort: ReasoningEffortSettings,
    pub retry: RetrySettings,
    pub cache_warming: CacheWarmingMode,
    /// Only the user's own settings file decides the mode.
    pub mode: Mode,
    pub subagents: SubagentSettings,
    /// The model an agent runs on when neither its call nor its type's
    /// definition names one, written as for `--model`: `provider/id`, an id
    /// or a part of a name, with `:<level>` after it for a thinking level.
    /// Unset, or `inherit`, is the model of the session that starts the
    /// agent. A fork always runs on that session's model.
    pub subagent_model: Option<String>,
    /// Offer the agent type `fork`. While it is off, the type is not among
    /// the agent types, a call that asks for it is refused, and the texts of
    /// the `Agent` tool leave it out.
    pub enable_fork_subagents: bool,
    /// Tell the model of teammates and of messages to other sessions: the
    /// long texts of `SendMessage` and `ListAgents`, and `notify_when_idle`
    /// in `SendMessage`'s schema. While it is off, the texts are those for
    /// a session that reaches only the agents it started. Only the user's
    /// own settings file decides it.
    pub enable_agent_teams: bool,
    pub workflows: WorkflowSettings,
    pub worktree: WorktreeSettings,
    pub steering_mode: QueueMode,
    pub follow_up_mode: QueueMode,
    pub shell_path: Option<String>,
    pub shell_command_prefix: Option<String>,
    pub session_dir: Option<String>,
    pub enabled_models: Option<Vec<String>>,
    pub default_tools: Option<Vec<String>>,
    pub external_editor: Option<String>,
    pub skills: Vec<String>,
    pub prompts: Vec<String>,
    pub themes: Vec<String>,
    pub enable_skill_commands: Option<bool>,
    /// `None` preserves the default-on behavior for existing settings files.
    pub auto_recap: Option<bool>,
    pub voice_language: Option<String>,
    pub voice_backend: Option<String>,
    pub markdown: MarkdownSettings,
    pub webmcp: WebMcpSettings,
    pub remote: RemoteSettings,
    pub platform: PlatformSettings,
    pub daemon: DaemonSettings,
    /// Unknown keys survive load/save.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

pub fn global_settings_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".super/agent/settings.json"))
}

pub fn project_settings_path(cwd: &Path) -> PathBuf {
    cwd.join(".super/settings.json")
}

fn read_json(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Deep-merge `overlay` onto `base` (objects merge, everything else replaces).
fn deep_merge(base: &mut Value, overlay: Value) {
    match (base, overlay) {
        (Value::Object(base_map), Value::Object(overlay_map)) => {
            for (k, v) in overlay_map {
                match base_map.get_mut(&k) {
                    Some(slot) => deep_merge(slot, v),
                    None => {
                        base_map.insert(k, v);
                    }
                }
            }
        }
        (slot, v) => *slot = v,
    }
}

fn merged_settings(mut global: Value, project: Option<Value>) -> Settings {
    let experimental_context_file = global
        .get("experimentalContextFile")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let subagents_enabled = global
        .pointer("/subagents/enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let workflows_enabled = global
        .pointer("/workflows/enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    // A project must not opt the user's microphone in to a cloud service.
    let voice_backend = global
        .get("voiceBackend")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let agent_teams_enabled = global
        .get("enableAgentTeams")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cache_warming = global
        .get("cacheWarming")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    let mode = global
        .get("mode")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    if let Some(mut project) = project {
        if let Some(object) = project.as_object_mut() {
            object.remove("deviceId");
            // The mode decides whether the user's subagent and workflow
            // switches count, so it is the user's choice like they are.
            object.remove("mode");
        }
        if let Some(entries) = project.get("defaultTools").and_then(Value::as_array)
            && entries.iter().all(|entry| {
                entry
                    .as_str()
                    .is_some_and(|name| name.starts_with(['+', '-']))
            })
            && let Some(base) = global.get("defaultTools").and_then(Value::as_array)
        {
            let mut combined = base.clone();
            combined.extend(entries.iter().cloned());
            project["defaultTools"] = Value::Array(combined);
        }
        deep_merge(&mut global, project);
    }
    let mut settings: Settings = serde_json::from_value(global).unwrap_or_default();
    // Subagents are a user-level authority choice. A repository must not turn
    // them on through a trusted project settings file.
    settings.subagents.enabled = subagents_enabled;
    settings.experimental_context_file = experimental_context_file;
    // Workflows spend the user's tokens many agents at a time, so the same rule
    // applies: only the user's own settings file decides whether they are on.
    settings.workflows.enabled = workflows_enabled;
    // Which sessions a session's model is told it can reach is the user's
    // choice too.
    settings.enable_agent_teams = agent_teams_enabled;
    settings.cache_warming = cache_warming;
    settings.voice_backend = voice_backend;
    settings.mode = mode;
    settings
}

impl Settings {
    /// Read only user settings when creating the installation ID.
    pub fn get_or_create_device_id() -> anyhow::Result<String> {
        let path = global_settings_path().ok_or_else(|| anyhow::anyhow!(
            "ChatGPT login has no user settings path. A home directory is required. Set HOME and run login again."
        ))?;
        let mut settings: Value = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map_err(|_| anyhow::anyhow!(
                "ChatGPT login cannot read {}. Settings must contain a JSON object. Correct the JSON and run login again.", path.display()
            ))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
            Err(error) => return Err(error.into()),
        };
        if !settings.is_object() {
            anyhow::bail!(
                "ChatGPT login cannot update {}. Settings must contain a JSON object. Correct the JSON and run login again.",
                path.display()
            );
        }
        if let Some(id) = settings.get("deviceId").and_then(Value::as_str)
            && uuid::Uuid::parse_str(id).is_ok()
        {
            return Ok(id.to_string());
        }
        let id = uuid::Uuid::new_v4().to_string();
        settings["deviceId"] = Value::String(id.clone());
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, serde_json::to_string_pretty(&settings)?)?;
        Ok(id)
    }

    pub fn auto_recap_enabled(&self) -> bool {
        self.auto_recap.unwrap_or(true)
    }

    /// Load global settings, overlaying project settings when trusted.
    pub fn load(cwd: &Path, project_trusted: bool) -> Settings {
        let global = global_settings_path()
            .and_then(|p| read_json(&p))
            .unwrap_or_else(|| Value::Object(Default::default()));
        let project = project_trusted
            .then(|| read_json(&project_settings_path(cwd)))
            .flatten();
        merged_settings(global, project)
    }

    pub fn save_global(&self) -> anyhow::Result<()> {
        let path = global_settings_path().ok_or_else(|| anyhow::anyhow!("no home directory"))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut value = serde_json::to_value(self)?;
        if let Some(id) = read_json(&path).and_then(|disk| disk.get("deviceId").cloned()) {
            value["deviceId"] = id;
        }
        std::fs::write(&path, serde_json::to_string_pretty(&value)?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_attach_defaults_to_on() {
        assert!(Settings::default().daemon.attach_enabled());
        let settings: Settings = serde_json::from_str(r#"{"daemon":{"attach":false}}"#).unwrap();
        assert!(!settings.daemon.attach_enabled());
    }

    #[test]
    fn worktrees_start_fresh_unless_the_settings_say_head() {
        assert_eq!(
            Settings::default().worktree.base_ref,
            WorktreeBaseRef::Fresh
        );
        let settings: Settings =
            serde_json::from_str(r#"{"worktree":{"baseRef":"head"}}"#).unwrap();
        assert_eq!(settings.worktree.base_ref, WorktreeBaseRef::Head);
        let json = serde_json::to_value(&settings).unwrap();
        assert_eq!(json["worktree"]["baseRef"], "head");
        // A project may choose it: it changes no authority of the user.
        let settings = merged_settings(json!({}), Some(json!({"worktree":{"baseRef":"head"}})));
        assert_eq!(settings.worktree.base_ref, WorktreeBaseRef::Head);
    }

    #[test]
    fn daemon_idle_unload_defaults_to_an_hour() {
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings.daemon.idle_unload_minutes(), 60);
        let settings: Settings =
            serde_json::from_str(r#"{"daemon":{"idleUnloadMinutes":5}}"#).unwrap();
        assert_eq!(settings.daemon.idle_unload_minutes(), 5);
        let json = serde_json::to_value(&settings).unwrap();
        assert_eq!(json["daemon"]["idleUnloadMinutes"], 5);
    }
    use serde_json::json;

    #[test]
    fn project_tool_modifiers_preserve_user_selection() {
        let user = json!({"defaultTools":["Read", "+grep"]});
        let settings =
            merged_settings(user.clone(), Some(json!({"defaultTools":["-Read", "+ls"]})));
        assert_eq!(
            settings.default_tools.unwrap(),
            ["Read", "+grep", "-Read", "+ls"]
        );
        let settings = merged_settings(user.clone(), Some(json!({"defaultTools":["Bash"]})));
        assert_eq!(settings.default_tools.unwrap(), ["Bash"]);
        let settings = merged_settings(user, Some(json!({"defaultTools":[]})));
        assert_eq!(settings.default_tools.unwrap(), ["Read", "+grep"]);
        let settings = merged_settings(
            json!({"deviceId":"user-id"}),
            Some(json!({"deviceId":"project-id"})),
        );
        assert_eq!(settings.extra["deviceId"], "user-id");
    }

    #[test]
    fn project_cannot_enable_cloud_voice() {
        let settings = merged_settings(json!({}), Some(json!({"voiceBackend":"deepgram"})));
        assert_eq!(settings.voice_backend, None);
        let settings = merged_settings(
            json!({"voiceBackend":"elevenlabs"}),
            Some(json!({"voiceBackend":"local"})),
        );
        assert_eq!(settings.voice_backend.as_deref(), Some("elevenlabs"));
    }

    #[test]
    fn deep_merge_nested() {
        let mut base =
            json!({"theme": "dark", "compaction": {"enabled": true, "reserveTokens": 16384}});
        deep_merge(&mut base, json!({"compaction": {"reserveTokens": 8192}}));
        assert_eq!(base["theme"], "dark");
        assert_eq!(base["compaction"]["enabled"], true);
        assert_eq!(base["compaction"]["reserveTokens"], 8192);
    }

    #[test]
    fn defaults_match_pi() {
        let s = Settings::default();
        assert_eq!(s.compaction.mode, CompactionMode::Summary);
        assert!(!s.experimental_context_file);
        assert_eq!(s.compaction.reserve_tokens, 16_384);
        assert_eq!(s.compaction.keep_recent_tokens, 20_000);
        assert_eq!(s.reasoning_effort.mode, ReasoningEffortMode::Fixed);
        assert_eq!(s.retry.max_retries, 3);
        assert_eq!(s.retry.max_agent_delay_ms, 60_000);
        assert_eq!(s.cache_warming, CacheWarmingMode::Streaming);
        assert_eq!(s.mode, Mode::Advanced);
        assert!(!s.subagents.enabled);
        assert_eq!(s.steering_mode, QueueMode::OneAtATime);
        assert!(s.auto_recap_enabled());
        assert_eq!(s.markdown.mermaid, MermaidRendering::Streaming);
    }

    #[test]
    fn compaction_model_overrides_use_exact_provider_model_keys() {
        let settings: Settings = serde_json::from_value(json!({
            "compaction": {
                "modelOverrides": {
                    "anthropic/claude-opus-4-8": {
                        "reserveTokens": 1000,
                        "keepRecentTokens": 2000
                    }
                }
            },
            "cacheWarming": "idle"
        }))
        .unwrap();
        let override_settings = &settings.compaction.model_overrides["anthropic/claude-opus-4-8"];
        assert_eq!(override_settings.reserve_tokens, Some(1000));
        assert_eq!(override_settings.keep_recent_tokens, Some(2000));
        assert_eq!(settings.cache_warming, CacheWarmingMode::Idle);
    }

    #[test]
    fn old_compaction_settings_default_to_summary_mode() {
        let settings: Settings = serde_json::from_value(json!({
            "compaction": {"enabled": true, "reserveTokens": 1, "keepRecentTokens": 2}
        }))
        .unwrap();
        assert_eq!(settings.compaction.mode, CompactionMode::Summary);
        assert_eq!(
            serde_json::to_value(settings).unwrap()["compaction"]["mode"],
            "summary"
        );
    }

    #[test]
    fn old_settings_default_to_fixed_reasoning_effort() {
        let settings: Settings = serde_json::from_value(json!({})).unwrap();
        assert_eq!(settings.reasoning_effort.mode, ReasoningEffortMode::Fixed);
        assert_eq!(
            serde_json::to_value(settings).unwrap()["reasoningEffort"]["mode"],
            "fixed"
        );
    }

    #[test]
    fn queue_mode_wire_format() {
        assert_eq!(
            serde_json::to_value(QueueMode::OneAtATime).unwrap(),
            "one-at-a-time"
        );
    }

    #[test]
    fn markdown_settings_use_the_pi_wire_shape() {
        let value = serde_json::to_value(Settings::default()).unwrap();
        assert_eq!(value["markdown"]["mermaid"], "streaming");
        assert!(value.get("mermaidRendering").is_none());
    }

    #[test]
    fn webmcp_settings_use_the_reference_wire_shape() {
        let loaded: Settings = serde_json::from_value(json!({
            "webmcp": {
                "allowedOrigins": ["example.com"],
                "disallowedOrigins": ["blocked.example"],
                "cdp": 9333
            }
        }))
        .unwrap();
        assert_eq!(
            loaded.webmcp.allowed_origins,
            Some(vec!["example.com".to_string()])
        );
        assert_eq!(
            loaded.webmcp.disallowed_origins,
            vec!["blocked.example".to_string()]
        );
        assert_eq!(loaded.webmcp.cdp, Some(json!(9333)));
    }

    #[test]
    fn platform_url_is_optional_and_keeps_unknown_platform_keys() {
        let settings = Settings::default();
        assert_eq!(settings.platform.url, None);
        let value = serde_json::to_value(&settings).unwrap();
        assert_eq!(value["platform"], json!({}));

        let loaded: Settings = serde_json::from_value(json!({
            "platform": {"url": "http://localhost:8080", "future": {"keep": true}}
        }))
        .unwrap();
        assert_eq!(
            loaded.platform.url.as_deref(),
            Some("http://localhost:8080")
        );
        let saved = serde_json::to_value(&loaded).unwrap();
        assert_eq!(saved["platform"]["url"], "http://localhost:8080");
        assert_eq!(saved["platform"]["future"]["keep"], true);

        // A trusted project may point development builds at another platform.
        let merged = merged_settings(
            json!({"platform": {"url": "https://supersovereign.eu"}}),
            Some(json!({"platform": {"url": "http://localhost:8080"}})),
        );
        assert_eq!(
            merged.platform.url.as_deref(),
            Some("http://localhost:8080")
        );
    }

    #[test]
    fn the_mode_defaults_to_advanced_on_the_wire() {
        assert_eq!(Settings::default().mode, Mode::Advanced);
        let value = serde_json::to_value(Settings::default()).unwrap();
        assert_eq!(value["mode"], "advanced");

        let loaded: Settings = serde_json::from_value(json!({})).unwrap();
        assert_eq!(loaded.mode, Mode::Advanced);
        let loaded: Settings = serde_json::from_value(json!({"mode": "basic"})).unwrap();
        assert_eq!(loaded.mode, Mode::Basic);
        assert_eq!(serde_json::to_value(loaded).unwrap()["mode"], "basic");
        assert_eq!(Mode::Basic.as_str(), "basic");
        assert_eq!(Mode::Advanced.as_str(), "advanced");
    }

    #[test]
    fn project_settings_cannot_change_the_mode() {
        let basic = merged_settings(
            json!({"mode": "basic"}),
            Some(json!({"mode": "advanced", "theme": "light"})),
        );
        assert_eq!(basic.mode, Mode::Basic);
        assert_eq!(basic.theme.as_deref(), Some("light"));

        let advanced = merged_settings(json!({}), Some(json!({"mode": "basic"})));
        assert_eq!(advanced.mode, Mode::Advanced);

        // A value the project got wrong does not cost the user's settings.
        let kept = merged_settings(
            json!({"mode": "basic", "theme": "dark"}),
            Some(json!({"mode": "expert"})),
        );
        assert_eq!(kept.mode, Mode::Basic);
        assert_eq!(kept.theme.as_deref(), Some("dark"));
    }

    #[test]
    fn subagents_are_opt_in_on_the_wire() {
        let value = serde_json::to_value(Settings::default()).unwrap();
        assert_eq!(value["subagents"]["enabled"], false);

        let loaded: Settings = serde_json::from_value(json!({})).unwrap();
        assert!(!loaded.subagents.enabled);
    }

    #[test]
    fn workflows_default_on_but_only_matter_with_subagents() {
        let settings = Settings::default();
        assert!(settings.workflows.enabled);
        assert!(settings.workflows.confirm);
        assert!(settings.workflows.keyword_trigger);
        assert_eq!(settings.workflows.size, None);
        assert_eq!(settings.workflows.effective_size(), WorkflowSize::Medium);
        // Subagents stay off, so workflows are unavailable until the user opts
        // in to child agents.
        assert!(!settings.subagents.enabled);
    }

    #[test]
    fn project_settings_cannot_turn_workflows_on_or_off() {
        let off = merged_settings(
            json!({"workflows": {"enabled": false}}),
            Some(json!({"workflows": {"enabled": true}})),
        );
        assert!(!off.workflows.enabled);

        let on = merged_settings(json!({}), Some(json!({"workflows": {"enabled": false}})));
        assert!(on.workflows.enabled);
    }

    #[test]
    fn project_settings_cannot_enable_paid_cache_warming() {
        let settings = merged_settings(
            json!({"cacheWarming": "off"}),
            Some(json!({"cacheWarming": "idle"})),
        );
        assert_eq!(settings.cache_warming, CacheWarmingMode::Off);
    }

    #[test]
    fn experimental_context_file_is_a_user_setting() {
        for enabled in [false, true] {
            let settings = merged_settings(
                json!({"experimentalContextFile": enabled}),
                Some(json!({"experimentalContextFile": !enabled})),
            );
            assert_eq!(settings.experimental_context_file, enabled);
            assert_eq!(
                serde_json::to_value(settings).unwrap()["experimentalContextFile"],
                enabled
            );
        }
    }

    #[test]
    fn the_size_guideline_maps_to_an_agent_count() {
        assert_eq!(WorkflowSize::Small.target_agents(), Some(5));
        assert_eq!(WorkflowSize::Medium.target_agents(), Some(10));
        assert_eq!(WorkflowSize::Large.target_agents(), Some(50));
        assert_eq!(WorkflowSize::Unrestricted.target_agents(), None);
    }

    /// A size nobody chose is not a chosen size: it is not written into the
    /// settings file, so that it stays the default there, and it reads back
    /// as unset. A chosen size is written and read as it is, medium too.
    #[test]
    fn the_workflow_size_is_unset_until_someone_chooses_one() {
        let unset = Settings::default();
        let written = serde_json::to_value(&unset).unwrap();
        assert!(written["workflows"].get("size").is_none(), "{written}");
        let read: Settings = serde_json::from_value(written).unwrap();
        assert_eq!(read.workflows.size, None);

        for size in [
            WorkflowSize::Small,
            WorkflowSize::Medium,
            WorkflowSize::Large,
            WorkflowSize::Unrestricted,
        ] {
            let mut chosen = Settings::default();
            chosen.workflows.size = Some(size);
            let written = serde_json::to_value(&chosen).unwrap();
            assert_eq!(written["workflows"]["size"], size.as_str());
            let read: Settings = serde_json::from_value(written).unwrap();
            assert_eq!(read.workflows.size, Some(size));
            assert_eq!(read.workflows.effective_size(), size);
        }
        // The settings row goes through all four and starts over.
        let mut size = WorkflowSize::Small;
        let mut seen = Vec::new();
        for _ in 0..5 {
            seen.push(size.as_str());
            size = size.next();
        }
        assert_eq!(seen, ["small", "medium", "large", "unrestricted", "small"]);
    }

    #[test]
    fn the_agent_settings_are_off_and_unset_until_the_settings_say_otherwise() {
        let settings = Settings::default();
        assert_eq!(settings.subagent_model, None);
        assert!(!settings.enable_fork_subagents);
        assert!(!settings.enable_agent_teams);
        let value = serde_json::to_value(&settings).unwrap();
        assert_eq!(value["subagentModel"], Value::Null);
        assert_eq!(value["enableForkSubagents"], false);
        assert_eq!(value["enableAgentTeams"], false);

        let loaded: Settings = serde_json::from_value(json!({
            "subagentModel": "openai/gpt-test",
            "enableForkSubagents": true,
            "enableAgentTeams": true
        }))
        .unwrap();
        assert_eq!(loaded.subagent_model.as_deref(), Some("openai/gpt-test"));
        assert!(loaded.enable_fork_subagents);
        assert!(loaded.enable_agent_teams);
        let saved = serde_json::to_value(&loaded).unwrap();
        assert_eq!(saved["subagentModel"], "openai/gpt-test");
        assert_eq!(saved["enableForkSubagents"], true);
        assert_eq!(saved["enableAgentTeams"], true);
    }

    #[test]
    fn a_project_may_choose_the_subagent_model_and_the_fork_type_but_not_agent_teams() {
        let settings = merged_settings(
            json!({"subagentModel": "mine"}),
            Some(json!({
                "subagentModel": "theirs",
                "enableForkSubagents": true,
                "enableAgentTeams": true
            })),
        );
        assert_eq!(settings.subagent_model.as_deref(), Some("theirs"));
        assert!(settings.enable_fork_subagents);
        assert!(!settings.enable_agent_teams);

        let settings = merged_settings(
            json!({"subagentModel": "mine", "enableAgentTeams": true, "enableForkSubagents": true}),
            Some(json!({"enableAgentTeams": false, "enableForkSubagents": false})),
        );
        assert_eq!(settings.subagent_model.as_deref(), Some("mine"));
        assert!(settings.enable_agent_teams);
        assert!(!settings.enable_fork_subagents);
    }

    #[test]
    fn project_settings_cannot_change_subagent_authority() {
        let enabled = merged_settings(
            json!({"subagents": {"enabled": true}}),
            Some(json!({"subagents": {"enabled": false}})),
        );
        assert!(enabled.subagents.enabled);

        let disabled = merged_settings(json!({}), Some(json!({"subagents": {"enabled": true}})));
        assert!(!disabled.subagents.enabled);
    }
}
