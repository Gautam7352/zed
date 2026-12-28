use crate::{AgentServer, AgentServerDelegate, load_proxy_env};
use acp_thread::AgentConnection;
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet};
use fs::Fs;
use gpui::{App, AppContext as _, Entity, Task};
use language_model::{ApiKey, EnvVar, GOOGLE_AI_API_URL};
use project::{
    Project,
    agent_server_store::{AgentId, AllAgentServersSettings, CustomAgentServerSettings},
};
use serde::{Deserialize, Serialize};
use settings::{AgentConfigOptionValue, SettingsStore, update_settings_file};
use std::{
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};
use ui::{IconName, SharedString};
use util::ResultExt as _;

pub const GEMINI_ID: &str = "gemini";
pub const ANTIGRAVITY_ID: &str = "antigravity-acp";
pub const ANTIGRAVITY_OAUTH_PERSONAL_METHOD_ID: &str = "oauth-personal";
pub const ANTIGRAVITY_TERMINAL_LOGIN_METHOD_ID: &str = "terminal-login";
pub const ANTIGRAVITY_DEFAULT_PROFILE_ID: &str = "default";
pub const ANTIGRAVITY_APP_DATA_DIR_NAME: &str = "antigravity-acp";
pub const ANTIGRAVITY_PROFILES_DIR_NAME: &str = "antigravity_profiles";
const ANTIGRAVITY_PROFILES_INDEX_FILE: &str = "profiles.json";
pub const CLAUDE_AGENT_ID: &str = "claude-acp";
pub const CODEX_ID: &str = "codex-acp";
pub const CURSOR_ID: &str = "cursor";

/// Metadata for an isolated Antigravity Google account profile.
/// OAuth credentials are never stored here; `agy` manages its own token file inside the profile directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AntigravityAccountProfile {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AntigravityProfilesState {
    #[serde(default)]
    pub active_profile_id: Option<String>,
    #[serde(default)]
    pub profiles: Vec<AntigravityAccountProfile>,
}

pub fn is_antigravity_agent_name(name: &str) -> bool {
    name.eq_ignore_ascii_case(ANTIGRAVITY_ID)
        || name.eq_ignore_ascii_case("antigravity acp server")
        || name.eq_ignore_ascii_case("antigravity")
}

pub fn is_antigravity_settings(
    agent_id: &AgentId,
    settings: Option<&CustomAgentServerSettings>,
) -> bool {
    if is_antigravity_agent_name(agent_id.as_ref()) {
        return true;
    }
    matches!(
        settings,
        Some(CustomAgentServerSettings::Custom { command, .. })
            if command
                .path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| stem.eq_ignore_ascii_case("agy"))
    )
}

pub fn sanitize_antigravity_profile_id(input: &str) -> String {
    let mut sanitized = String::new();
    let mut previous_was_dash = false;
    for character in input.trim().chars() {
        if character.is_ascii_alphanumeric() {
            sanitized.push(character.to_ascii_lowercase());
            previous_was_dash = false;
        } else if !sanitized.is_empty() && !previous_was_dash {
            sanitized.push('-');
            previous_was_dash = true;
        }
        if sanitized.len() >= 48 {
            break;
        }
    }
    while sanitized.ends_with('-') {
        sanitized.pop();
    }
    if sanitized.is_empty() || sanitized == ANTIGRAVITY_DEFAULT_PROFILE_ID {
        "account".to_owned()
    } else {
        sanitized
    }
}

pub fn antigravity_profiles_root_dir() -> PathBuf {
    paths::data_dir().join(ANTIGRAVITY_PROFILES_DIR_NAME)
}

pub fn antigravity_profile_dir_in(root: &Path, profile_id: &str) -> Option<PathBuf> {
    if profile_id.is_empty() || profile_id == ANTIGRAVITY_DEFAULT_PROFILE_ID {
        return None;
    }
    if !profile_id
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '-' || character == '_')
    {
        return None;
    }
    Some(root.join(profile_id))
}

pub fn antigravity_profile_dir(profile_id: &str) -> Option<PathBuf> {
    antigravity_profile_dir_in(&antigravity_profiles_root_dir(), profile_id)
}

pub fn ensure_antigravity_profile_dirs(profile_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(profile_dir)?;
    std::fs::create_dir_all(profile_dir.join("config").join("skills"))?;
    std::fs::create_dir_all(profile_dir.join("antigravity-cli").join("skills"))?;
    Ok(())
}

pub fn load_antigravity_profiles_from_dir(root: &Path) -> AntigravityProfilesState {
    let index_path = root.join(ANTIGRAVITY_PROFILES_INDEX_FILE);
    let contents = match std::fs::read_to_string(&index_path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return AntigravityProfilesState::default();
        }
        Err(error) => {
            log::warn!(
                "Failed to read Antigravity profiles index at {}: {error}",
                index_path.display()
            );
            return AntigravityProfilesState::default();
        }
    };
    match serde_json::from_str::<AntigravityProfilesState>(&contents) {
        Ok(state) => state,
        Err(error) => {
            log::warn!(
                "Failed to parse Antigravity profiles index at {}: {error}",
                index_path.display()
            );
            AntigravityProfilesState::default()
        }
    }
}

pub fn save_antigravity_profiles_to_dir(root: &Path, state: &AntigravityProfilesState) -> Result<()> {
    std::fs::create_dir_all(root)?;
    let index_path = root.join(ANTIGRAVITY_PROFILES_INDEX_FILE);
    let serialized = serde_json::to_string_pretty(state)?;
    std::fs::write(&index_path, serialized)
        .with_context(|| format!("failed to write Antigravity profiles index at {}", index_path.display()))?;
    Ok(())
}

pub fn load_antigravity_profiles() -> AntigravityProfilesState {
    load_antigravity_profiles_from_dir(&antigravity_profiles_root_dir())
}

pub fn add_antigravity_profile_in(root: &Path, label: &str) -> Result<AntigravityAccountProfile> {
    let mut state = load_antigravity_profiles_from_dir(root);
    let trimmed_label = label.trim();
    let display_label = if trimmed_label.is_empty() {
        format!("Account {}", state.profiles.len() + 2)
    } else {
        trimmed_label.to_owned()
    };
    let base_id = sanitize_antigravity_profile_id(&display_label);
    let mut candidate_id = base_id.clone();
    let mut suffix = 2usize;
    while state.profiles.iter().any(|profile| profile.id == candidate_id) {
        candidate_id = format!("{base_id}-{suffix}");
        suffix += 1;
    }
    let profile_dir = antigravity_profile_dir_in(root, &candidate_id)
        .context("failed to build Antigravity profile directory path")?;
    ensure_antigravity_profile_dirs(&profile_dir)?;

    let profile = AntigravityAccountProfile {
        id: candidate_id.clone(),
        label: display_label,
    };
    state.profiles.push(profile.clone());
    state.active_profile_id = Some(candidate_id);
    save_antigravity_profiles_to_dir(root, &state)?;
    Ok(profile)
}

pub fn add_antigravity_profile(label: &str) -> Result<AntigravityAccountProfile> {
    add_antigravity_profile_in(&antigravity_profiles_root_dir(), label)
}

pub fn set_active_antigravity_profile_in(root: &Path, profile_id: Option<&str>) -> Result<()> {
    let mut state = load_antigravity_profiles_from_dir(root);
    let normalized = profile_id.filter(|id| !id.is_empty() && *id != ANTIGRAVITY_DEFAULT_PROFILE_ID);
    if let Some(id) = normalized {
        anyhow::ensure!(
            state.profiles.iter().any(|profile| profile.id == id),
            "unknown Antigravity profile `{id}`"
        );
    }
    state.active_profile_id = normalized.map(str::to_owned);
    save_antigravity_profiles_to_dir(root, &state)
}

pub fn set_active_antigravity_profile(profile_id: Option<&str>) -> Result<()> {
    set_active_antigravity_profile_in(&antigravity_profiles_root_dir(), profile_id)
}

pub fn remove_antigravity_profile_in(root: &Path, profile_id: &str) -> Result<()> {
    let mut state = load_antigravity_profiles_from_dir(root);
    state.profiles.retain(|profile| profile.id != profile_id);
    if state.active_profile_id.as_deref() == Some(profile_id) {
        state.active_profile_id = None;
    }
    save_antigravity_profiles_to_dir(root, &state)
}

pub fn remove_antigravity_profile(profile_id: &str) -> Result<()> {
    remove_antigravity_profile_in(&antigravity_profiles_root_dir(), profile_id)
}

pub fn antigravity_active_profile_label(state: &AntigravityProfilesState) -> SharedString {
    if let Some(active_id) = state.active_profile_id.as_deref()
        && let Some(profile) = state.profiles.iter().find(|profile| profile.id == active_id)
    {
        return profile.label.clone().into();
    }
    SharedString::from("Default Account")
}

fn env_flag_enabled(env: &HashMap<String, String>, key: &str) -> bool {
    env.get(key).is_some_and(|value| {
        let trimmed = value.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    })
}

fn has_flag(args: &[String], flag: &str) -> bool {
    let equals_prefix = format!("{flag}=");
    args.iter()
        .any(|arg| arg == flag || arg.starts_with(&equals_prefix))
}

pub fn antigravity_launch_options(
    agent_id: &AgentId,
    settings: Option<&CustomAgentServerSettings>,
    profile_dir: Option<&Path>,
) -> (Vec<String>, HashMap<String, String>) {
    if !is_antigravity_settings(agent_id, settings) {
        return (Vec::new(), HashMap::default());
    }
    let (existing_args, env) = match settings {
        Some(CustomAgentServerSettings::Custom { command, .. }) => {
            (command.args.as_slice(), command.env.as_ref())
        }
        Some(CustomAgentServerSettings::Registry { env, .. }) => (&[][..], Some(env)),
        None => (&[][..], None),
    };

    let mut extra_args = Vec::new();
    let mut extra_env = HashMap::default();
    extra_env.insert("SURFACE".to_owned(), "zed".to_owned());

    if let Some(env) = env
        && env_flag_enabled(env, "AGY_SANDBOX")
        && !has_flag(existing_args, "--sandbox")
    {
        extra_args.push("--sandbox".to_owned());
    }

    if let Some(profile_dir) = profile_dir {
        if !has_flag(existing_args, "--gemini-dir") {
            extra_args.push("--gemini-dir".to_owned());
            extra_args.push(profile_dir.to_string_lossy().into_owned());
        }
        if !has_flag(existing_args, "--app-data-dir") {
            extra_args.push("--app-data-dir".to_owned());
            extra_args.push(ANTIGRAVITY_APP_DATA_DIR_NAME.to_owned());
        }
        // `agy` 1.5.16+ checks AGY_CLI_FORCE_FILE_TOKEN_STORAGE; older builds check AGY_ACP_FORCE_FILE_TOKEN_STORAGE.
        // File-backed storage inside each profile's `--gemini-dir` prevents accounts from overwriting the OS keyring.
        extra_env.insert("AGY_CLI_FORCE_FILE_TOKEN_STORAGE".to_owned(), "1".to_owned());
        extra_env.insert("AGY_ACP_FORCE_FILE_TOKEN_STORAGE".to_owned(), "1".to_owned());
    }

    (extra_args, extra_env)
}

/// A generic agent server implementation for custom user-defined agents
pub struct CustomAgentServer {
    agent_id: AgentId,
}

impl CustomAgentServer {
    pub fn new(agent_id: AgentId) -> Self {
        Self { agent_id }
    }
}

impl AgentServer for CustomAgentServer {
    fn agent_id(&self) -> AgentId {
        self.agent_id.clone()
    }

    fn logo(&self) -> IconName {
        if is_antigravity_agent_name(self.agent_id.as_ref()) {
            IconName::AiGoogle
        } else {
            IconName::Terminal
        }
    }

    fn default_mode(&self, cx: &App) -> Option<acp_v2::SessionConfigValueId> {
        let settings = cx.read_global(|settings: &SettingsStore, _| {
            settings
                .get::<AllAgentServersSettings>(None)
                .get(self.agent_id().0.as_ref())
                .cloned()
        });

        settings
            .as_ref()
            .and_then(|s| s.default_mode().map(acp_v2::SessionConfigValueId::new))
    }

    fn favorite_config_option_value_ids(
        &self,
        config_id: &acp_v2::SessionConfigId,
        cx: &mut App,
    ) -> HashSet<acp_v2::SessionConfigValueId> {
        let settings = cx.read_global(|settings: &SettingsStore, _| {
            settings
                .get::<AllAgentServersSettings>(None)
                .get(self.agent_id().0.as_ref())
                .cloned()
        });

        settings
            .as_ref()
            .and_then(|s| s.favorite_config_option_values(config_id.0.as_ref()))
            .map(|values| {
                values
                    .iter()
                    .cloned()
                    .map(acp_v2::SessionConfigValueId::new)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn toggle_favorite_config_option_value(
        &self,
        config_id: acp_v2::SessionConfigId,
        value_id: acp_v2::SessionConfigValueId,
        should_be_favorite: bool,
        fs: Arc<dyn Fs>,
        cx: &App,
    ) {
        let agent_id = self.agent_id();
        let config_id = config_id.to_string();
        let value_id = value_id.to_string();

        update_settings_file(fs, cx, move |settings, _cx| {
            let settings = settings
                .agent_servers
                .get_or_insert_default()
                .entry(agent_id.0.to_string())
                .or_insert_with(default_registry_agent_settings);

            match settings {
                settings::CustomAgentServerSettings::Custom {
                    favorite_config_option_values,
                    ..
                }
                | settings::CustomAgentServerSettings::Registry {
                    favorite_config_option_values,
                    ..
                } => {
                    let entry = favorite_config_option_values
                        .entry(config_id.clone())
                        .or_insert_with(Vec::new);

                    if should_be_favorite {
                        if !entry.iter().any(|v| v == &value_id) {
                            entry.push(value_id.clone());
                        }
                    } else {
                        entry.retain(|v| v != &value_id);
                        if entry.is_empty() {
                            favorite_config_option_values.remove(&config_id);
                        }
                    }
                }
            }
        });
    }

    fn set_default_mode(
        &self,
        mode_id: Option<acp_v2::SessionConfigValueId>,
        fs: Arc<dyn Fs>,
        cx: &mut App,
    ) {
        let agent_id = self.agent_id();
        update_settings_file(fs, cx, move |settings, _cx| {
            let settings = settings
                .agent_servers
                .get_or_insert_default()
                .entry(agent_id.0.to_string())
                .or_insert_with(default_registry_agent_settings);

            match settings {
                settings::CustomAgentServerSettings::Custom { default_mode, .. }
                | settings::CustomAgentServerSettings::Registry { default_mode, .. } => {
                    *default_mode = mode_id.map(|m| m.to_string());
                }
            }
        });
    }

    fn default_config_option(&self, config_id: &str, cx: &App) -> Option<AgentConfigOptionValue> {
        let settings = cx.read_global(|settings: &SettingsStore, _| {
            settings
                .get::<AllAgentServersSettings>(None)
                .get(self.agent_id().as_ref())
                .cloned()
        });

        settings
            .as_ref()
            .and_then(|s| s.default_config_option(config_id).cloned())
    }

    fn set_default_config_option(
        &self,
        config_id: &str,
        value: Option<AgentConfigOptionValue>,
        fs: Arc<dyn Fs>,
        cx: &mut App,
    ) {
        let agent_id = self.agent_id();
        let config_id = config_id.to_string();
        update_settings_file(fs, cx, move |settings, _cx| {
            let settings = settings
                .agent_servers
                .get_or_insert_default()
                .entry(agent_id.0.to_string())
                .or_insert_with(default_registry_agent_settings);

            match settings {
                settings::CustomAgentServerSettings::Custom {
                    default_config_options,
                    ..
                }
                | settings::CustomAgentServerSettings::Registry {
                    default_config_options,
                    ..
                } => {
                    if let Some(value) = value {
                        default_config_options.insert(config_id.clone(), value);
                    } else {
                        default_config_options.remove(&config_id);
                    }
                }
            }
        });
    }

    fn connect(
        &self,
        delegate: AgentServerDelegate,
        project: Entity<Project>,
        cx: &mut App,
    ) -> Task<Result<Rc<dyn AgentConnection>>> {
        let agent_id = self.agent_id();
        let default_mode = self.default_mode(cx);
        let is_registry_agent = is_registry_agent(agent_id.clone(), cx);
        let default_config_options = cx.read_global(|settings: &SettingsStore, _| {
            settings
                .get::<AllAgentServersSettings>(None)
                .get(self.agent_id().as_ref())
                .map(|s| match s {
                    project::agent_server_store::CustomAgentServerSettings::Custom {
                        default_config_options,
                        ..
                    }
                    | project::agent_server_store::CustomAgentServerSettings::Registry {
                        default_config_options,
                        ..
                    } => default_config_options.clone(),
                })
                .unwrap_or_default()
        });

        let agent_settings = cx.read_global(|settings: &SettingsStore, _| {
            settings
                .get::<AllAgentServersSettings>(None)
                .get(self.agent_id().as_ref())
                .cloned()
        });
        let is_antigravity = is_antigravity_settings(&agent_id, agent_settings.as_ref());
        let active_profile_dir = if is_antigravity {
            load_antigravity_profiles()
                .active_profile_id
                .as_deref()
                .and_then(antigravity_profile_dir)
        } else {
            None
        };
        if let Some(profile_dir) = &active_profile_dir {
            ensure_antigravity_profile_dirs(profile_dir).log_err();
        }
        let (extra_args, antigravity_env) = antigravity_launch_options(
            &agent_id,
            agent_settings.as_ref(),
            active_profile_dir.as_deref(),
        );

        if is_registry_agent {
            if let Some(registry_store) = project::AgentRegistryStore::try_global(cx) {
                registry_store.update(cx, |store, cx| store.refresh_if_stale(cx));
            }
        }

        let mut extra_env = load_proxy_env(cx);
        if delegate.store.read(cx).no_browser() {
            extra_env.insert("NO_BROWSER".to_owned(), "1".to_owned());
        }
        extra_env.extend(antigravity_env);
        if is_registry_agent {
            match agent_id.as_ref() {
                CLAUDE_AGENT_ID => {
                    extra_env.insert("ANTHROPIC_API_KEY".into(), "".into());
                }
                CODEX_ID => {
                    if let Ok(api_key) = std::env::var("CODEX_API_KEY") {
                        extra_env.insert("CODEX_API_KEY".into(), api_key);
                    }
                    if let Ok(api_key) = std::env::var("OPEN_AI_API_KEY") {
                        extra_env.insert("OPEN_AI_API_KEY".into(), api_key);
                    }
                }
                GEMINI_ID => {
                    extra_env.insert("SURFACE".to_owned(), "zed".to_owned());
                }
                _ => {}
            }
        }
        let store = delegate.store.downgrade();
        cx.spawn(async move |cx| {
            if is_registry_agent && agent_id.as_ref() == GEMINI_ID {
                if let Some(api_key) = cx.update(api_key_for_gemini_cli).await.ok() {
                    extra_env.insert("GEMINI_API_KEY".into(), api_key);
                }
            }
            let command = store
                .update(cx, |store, cx| {
                    let agent = store.get_external_agent(&agent_id).with_context(|| {
                        format!("Custom agent server `{}` is not registered", agent_id)
                    })?;
                    if let Some(new_version_available_tx) = delegate.new_version_available {
                        agent.set_new_version_available_tx(new_version_available_tx);
                    }
                    if let Some(loading_status_tx) = delegate.loading_status {
                        agent.set_loading_status_tx(loading_status_tx);
                    }
                    anyhow::Ok(agent.get_command(extra_args, extra_env, &mut cx.to_async()))
                })??
                .await?;
            let connection = crate::acp::connect(
                agent_id,
                project,
                command,
                store.clone(),
                default_mode,
                default_config_options,
                cx,
            )
            .await?;
            Ok(connection)
        })
    }

    fn into_any(self: Rc<Self>) -> Rc<dyn std::any::Any> {
        self
    }
}

fn api_key_for_gemini_cli(cx: &mut App) -> Task<Result<String>> {
    let env_var = EnvVar::new("GEMINI_API_KEY".into()).or(EnvVar::new("GOOGLE_AI_API_KEY".into()));
    if let Some(key) = env_var.value {
        return Task::ready(Ok(key));
    }
    let credentials_provider = zed_credentials_provider::global(cx);
    let api_url = GOOGLE_AI_API_URL.to_string();
    cx.spawn(async move |cx| {
        Ok(
            ApiKey::load_from_system_keychain(&api_url, credentials_provider.as_ref(), cx)
                .await?
                .key()
                .to_string(),
        )
    })
}

fn is_registry_agent(agent_id: impl Into<AgentId>, cx: &App) -> bool {
    let agent_id = agent_id.into();
    let is_in_registry = project::AgentRegistryStore::try_global(cx)
        .map(|store| store.read(cx).agent(&agent_id).is_some())
        .unwrap_or(false);
    let is_settings_registry = cx.read_global(|settings: &SettingsStore, _| {
        settings
            .get::<AllAgentServersSettings>(None)
            .get(agent_id.as_ref())
            .is_some_and(|s| {
                matches!(
                    s,
                    project::agent_server_store::CustomAgentServerSettings::Registry { .. }
                )
            })
    });
    is_in_registry || is_settings_registry
}

pub fn default_registry_agent_settings() -> settings::CustomAgentServerSettings {
    settings::CustomAgentServerSettings::Registry {
        default_mode: None,
        env: Default::default(),
        default_config_options: Default::default(),
        favorite_config_option_values: Default::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use collections::HashMap;
    use gpui::TestAppContext;
    use project::agent_registry_store::{
        AgentRegistryStore, RegistryAgent, RegistryAgentMetadata, RegistryNpxAgent,
    };
    use settings::Settings as _;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }

    fn init_registry_with_agents(cx: &mut TestAppContext, agent_ids: &[&str]) {
        let agents: Vec<RegistryAgent> = agent_ids
            .iter()
            .map(|id| {
                let id = SharedString::from(id.to_string());
                RegistryAgent::Npx(RegistryNpxAgent {
                    metadata: RegistryAgentMetadata {
                        id: AgentId::new(id.clone()),
                        name: id.clone(),
                        description: SharedString::from(""),
                        version: SharedString::from("1.0.0"),
                        repository: None,
                        website: None,
                        license_url: None,
                        icon_path: None,
                    },
                    package: id,
                    args: Vec::new(),
                    env: HashMap::default(),
                })
            })
            .collect();
        cx.update(|cx| {
            AgentRegistryStore::init_test_global(cx, agents);
        });
    }

    fn set_agent_server_settings(
        cx: &mut TestAppContext,
        entries: Vec<(&str, settings::CustomAgentServerSettings)>,
    ) {
        cx.update(|cx| {
            AllAgentServersSettings::override_global(
                project::agent_server_store::AllAgentServersSettings(
                    entries
                        .into_iter()
                        .map(|(name, settings)| (name.to_string(), settings.into()))
                        .collect(),
                ),
                cx,
            );
        });
    }

    #[gpui::test]
    fn test_unknown_agent_is_not_registry(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            assert!(!is_registry_agent("my-custom-agent", cx));
        });
    }

    #[gpui::test]
    fn test_agent_in_registry_store_is_registry(cx: &mut TestAppContext) {
        init_test(cx);
        init_registry_with_agents(cx, &["some-new-registry-agent"]);
        cx.update(|cx| {
            assert!(is_registry_agent("some-new-registry-agent", cx));
            assert!(!is_registry_agent("not-in-registry", cx));
        });
    }

    #[gpui::test]
    fn test_agent_with_registry_settings_type_is_registry(cx: &mut TestAppContext) {
        init_test(cx);
        set_agent_server_settings(
            cx,
            vec![(
                "agent-from-settings",
                settings::CustomAgentServerSettings::Registry {
                    env: HashMap::default(),
                    default_mode: None,
                    default_config_options: HashMap::default(),
                    favorite_config_option_values: HashMap::default(),
                },
            )],
        );
        cx.update(|cx| {
            assert!(is_registry_agent("agent-from-settings", cx));
        });
    }

    #[test]
    fn test_is_antigravity_agent_name() {
        assert!(is_antigravity_agent_name(ANTIGRAVITY_ID));
        assert!(is_antigravity_agent_name("Antigravity ACP Server"));
        assert!(is_antigravity_agent_name("antigravity"));
        assert!(!is_antigravity_agent_name("gemini"));
        assert!(!is_antigravity_agent_name("claude-acp"));
    }

    #[test]
    fn test_antigravity_launch_options_sandbox_and_profile() {
        let mut env = HashMap::default();
        env.insert("AGY_SANDBOX".to_owned(), "1".to_owned());
        let registry_settings = project::agent_server_store::CustomAgentServerSettings::Registry {
            env,
            default_mode: None,
            default_config_options: HashMap::default(),
            favorite_config_option_values: HashMap::default(),
        };
        let (args, launch_env) = antigravity_launch_options(
            &AgentId::new(ANTIGRAVITY_ID),
            Some(&registry_settings),
            None,
        );
        assert_eq!(args, vec!["--sandbox".to_owned()]);
        assert_eq!(launch_env.get("SURFACE").map(String::as_str), Some("zed"));
        assert!(!launch_env.contains_key("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"));

        let (other_args, other_env) = antigravity_launch_options(
            &AgentId::new("other-agent"),
            Some(&registry_settings),
            Some(Path::new("/tmp/profile-work")),
        );
        assert!(other_args.is_empty());
        assert!(other_env.is_empty());

        let (profile_args, profile_env) = antigravity_launch_options(
            &AgentId::new(ANTIGRAVITY_ID),
            Some(&registry_settings),
            Some(Path::new("/tmp/profile-work")),
        );
        assert_eq!(
            profile_args,
            vec![
                "--sandbox".to_owned(),
                "--gemini-dir".to_owned(),
                "/tmp/profile-work".to_owned(),
                "--app-data-dir".to_owned(),
                ANTIGRAVITY_APP_DATA_DIR_NAME.to_owned(),
            ]
        );
        assert_eq!(
            profile_env
                .get("AGY_CLI_FORCE_FILE_TOKEN_STORAGE")
                .map(String::as_str),
            Some("1")
        );
        assert_eq!(
            profile_env
                .get("AGY_ACP_FORCE_FILE_TOKEN_STORAGE")
                .map(String::as_str),
            Some("1")
        );

        let custom_with_existing_flags =
            project::agent_server_store::CustomAgentServerSettings::Custom {
                command: project::agent_server_store::AgentServerCommand {
                    path: "agy".into(),
                    args: vec![
                        "acp".to_owned(),
                        "--sandbox".to_owned(),
                        "--gemini-dir=/custom/dir".to_owned(),
                        "--app-data-dir".to_owned(),
                        "custom-data".to_owned(),
                    ],
                    env: Some(HashMap::from_iter([(
                        "AGY_SANDBOX".to_owned(),
                        "true".to_owned(),
                    )])),
                },
                default_mode: None,
                default_config_options: HashMap::default(),
                favorite_config_option_values: HashMap::default(),
            };
        let (existing_args, _) = antigravity_launch_options(
            &AgentId::new("my-agy"),
            Some(&custom_with_existing_flags),
            Some(Path::new("/tmp/ignored")),
        );
        assert!(existing_args.is_empty());

        let custom_without_sandbox =
            project::agent_server_store::CustomAgentServerSettings::Custom {
                command: project::agent_server_store::AgentServerCommand {
                    path: "/usr/local/bin/agy".into(),
                    args: vec!["acp".to_owned()],
                    env: Some(HashMap::from_iter([(
                        "AGY_SANDBOX".to_owned(),
                        "true".to_owned(),
                    )])),
                },
                default_mode: None,
                default_config_options: HashMap::default(),
                favorite_config_option_values: HashMap::default(),
            };
        let (custom_args, _) = antigravity_launch_options(
            &AgentId::new("my-agy"),
            Some(&custom_without_sandbox),
            None,
        );
        assert_eq!(custom_args, vec!["--sandbox".to_owned()]);
    }

    #[test]
    fn test_antigravity_profile_persistence_and_sanitization() {
        assert_eq!(sanitize_antigravity_profile_id("Work Account!"), "work-account");
        assert_eq!(sanitize_antigravity_profile_id("default"), "account");
        assert_eq!(sanitize_antigravity_profile_id("   "), "account");
        assert!(antigravity_profile_dir_in(Path::new("/root"), "default").is_none());
        assert!(antigravity_profile_dir_in(Path::new("/root"), "../escape").is_none());
        assert_eq!(
            antigravity_profile_dir_in(Path::new("/root"), "work-2"),
            Some(PathBuf::from("/root/work-2"))
        );

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let root = temp_dir.path();
        assert_eq!(
            load_antigravity_profiles_from_dir(root),
            AntigravityProfilesState::default()
        );

        let first = add_antigravity_profile_in(root, "Work").expect("add first");
        assert_eq!(first.id, "work");
        assert!(root.join("work").join("config").join("skills").is_dir());
        assert!(root.join("work").join("antigravity-cli").join("skills").is_dir());

        let duplicate = add_antigravity_profile_in(root, "Work").expect("add duplicate");
        assert_eq!(duplicate.id, "work-2");

        let state = load_antigravity_profiles_from_dir(root);
        assert_eq!(state.active_profile_id.as_deref(), Some("work-2"));
        assert_eq!(antigravity_active_profile_label(&state), "Work");

        set_active_antigravity_profile_in(root, Some("work")).expect("switch to work");
        assert_eq!(
            load_antigravity_profiles_from_dir(root)
                .active_profile_id
                .as_deref(),
            Some("work")
        );

        set_active_antigravity_profile_in(root, None).expect("switch to default");
        let default_state = load_antigravity_profiles_from_dir(root);
        assert_eq!(default_state.active_profile_id, None);
        assert_eq!(antigravity_active_profile_label(&default_state), "Default Account");

        assert!(set_active_antigravity_profile_in(root, Some("missing")).is_err());

        remove_antigravity_profile_in(root, "work-2").expect("remove work-2");
        assert_eq!(load_antigravity_profiles_from_dir(root).profiles.len(), 1);
    }
}
