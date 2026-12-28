//! GitHub Copilot CLI integration.
//!
//! Hooks and the MCP server are installed once per user, in Copilot's own
//! folder. Both find the project from the folder Copilot runs in, so one
//! installation serves every project that has Membrick.

pub(crate) mod copilot_events;
pub mod copilot_hooks;

use crate::integrations::gemini_cli::GeminiCliServerOptions;
use crate::integrations::session_recording::RecordingProvider;
use crate::integrations::{project_policy, project_registry, project_skill};
use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use std::env;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const SERVER_NAME: &str = "membrick";
const SERVE_ARG: &str = "--copilot-serve";
const HOOK_ARG: &str = "--copilot-hook";
/// Captures wait for the resident; the rest has to stay out of the way.
const CAPTURE_TIMEOUT_SECONDS: u64 = 60;
const HOOK_TIMEOUT_SECONDS: u64 = 45;

/// `preToolUse` is left out on purpose: Copilot blocks the tool when that
/// hook fails, and Membrick has nothing to decide there.
const HOOK_EVENTS: &[(&str, &str, u64)] = &[
    ("sessionStart", "session-start", HOOK_TIMEOUT_SECONDS),
    (
        "userPromptTransformed",
        "user-prompt-transformed",
        HOOK_TIMEOUT_SECONDS,
    ),
    ("postToolUse", "post-tool-use", HOOK_TIMEOUT_SECONDS),
    (
        "postToolUseFailure",
        "post-tool-use-failure",
        HOOK_TIMEOUT_SECONDS,
    ),
    ("preCompact", "pre-compact", CAPTURE_TIMEOUT_SECONDS),
    ("agentStop", "agent-stop", CAPTURE_TIMEOUT_SECONDS),
    ("subagentStop", "subagent-stop", HOOK_TIMEOUT_SECONDS),
    ("sessionEnd", "session-end", CAPTURE_TIMEOUT_SECONDS),
];

/// `COPILOT_HOME`, or `~/.copilot`.
pub(crate) fn copilot_home() -> Result<PathBuf> {
    if let Some(home) = env::var_os("COPILOT_HOME").filter(|home| !home.is_empty()) {
        return Ok(PathBuf::from(home));
    }
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(|home| PathBuf::from(home).join(".copilot"))
        .context("unable to determine user home directory")
}

fn config_path(path: Option<&Path>) -> Result<PathBuf> {
    match path {
        Some(path) => Ok(path.to_path_buf()),
        None => Ok(copilot_home()?.join("mcp-config.json")),
    }
}

/// A file of our own, so the person's hook files are never edited.
fn hooks_path(path: Option<&Path>) -> Result<PathBuf> {
    match path {
        Some(path) => Ok(path.to_path_buf()),
        None => Ok(copilot_home()?.join("hooks").join("membrick.json")),
    }
}

/// Add the MCP server. It carries no project path: see [`run_server`].
pub fn install_user_config(path: Option<&Path>) -> Result<PathBuf> {
    let path = config_path(path)?;
    let executable = env::current_exe().context("failed to locate membrick executable")?;
    let mut config = read_json_object(&path)?;
    config
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("Copilot mcpServers must be an object")?
        .insert(
            SERVER_NAME.into(),
            json!({
                "type": "local",
                "command": executable,
                "args": [SERVE_ARG],
                "tools": ["*"],
            }),
        );
    write_json(&path, &Value::Object(config))?;
    Ok(path)
}

pub fn install_hook_settings(path: Option<&Path>) -> Result<PathBuf> {
    let path = hooks_path(path)?;
    let executable = env::current_exe().context("failed to locate membrick executable")?;
    let hooks: Map<String, Value> = HOOK_EVENTS
        .iter()
        .map(|(event, name, timeout)| {
            // `exec` runs the program without a shell, so a path needs no
            // quoting on any system.
            let hook = json!({
                "type": "command",
                "exec": executable,
                "args": [HOOK_ARG, name],
                "timeoutSec": timeout,
            });
            (event.to_string(), json!([hook]))
        })
        .collect();
    write_json(&path, &json!({"version": 1, "hooks": hooks}))?;
    Ok(path)
}

/// Install everything for `root` and describe each step.
pub fn install(
    root: &Path,
    config: Option<&Path>,
    hooks: Option<&Path>,
    force_skill: bool,
) -> Result<Vec<String>> {
    let steps = vec![
        project_skill::install(root, "Copilot CLI", force_skill)?,
        format!(
            "Wrote Copilot CLI memory policy to {}",
            project_policy::install(root)?.display()
        ),
        format!(
            "Wrote Copilot CLI MCP config to {}",
            install_user_config(config)?.display()
        ),
        format!(
            "Wrote Copilot CLI hooks to {}",
            install_hook_settings(hooks)?.display()
        ),
    ];
    project_registry::register(root, RecordingProvider::Copilot.as_str())?;
    Ok(steps)
}

/// Remove Copilot support from `root`. The user-wide hooks and server go with
/// the last project that uses them. Project memory and the executable stay.
pub fn uninstall(root: &Path, config: Option<&Path>, hooks: Option<&Path>) -> Result<()> {
    let provider = RecordingProvider::Copilot.as_str();
    project_policy::remove(root, provider)?;
    project_skill::remove(root, provider)?;
    project_registry::unregister(root, provider)?;
    if project_registry::list()?
        .iter()
        .any(|project| project.providers.iter().any(|name| name == provider))
    {
        return Ok(());
    }
    remove_user_setup(&config_path(config)?, &hooks_path(hooks)?)
}

fn remove_user_setup(config_path: &Path, hooks_path: &Path) -> Result<()> {
    match fs::remove_file(hooks_path) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            return Err(error).with_context(|| format!("failed to remove {}", hooks_path.display()))
        }
        _ => {}
    }
    let mut config = read_json_object(config_path)?;
    let removed = config
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .filter(|servers| servers.get(SERVER_NAME).is_some_and(is_our_server))
        .and_then(|servers| servers.remove(SERVER_NAME));
    if removed.is_some() {
        write_json(config_path, &Value::Object(config))?;
    }
    Ok(())
}

fn is_our_server(entry: &Value) -> bool {
    entry
        .get("args")
        .and_then(Value::as_array)
        .is_some_and(|args| args.iter().any(|arg| arg.as_str() == Some(SERVE_ARG)))
}

/// Serve the project that `start` is in. Outside of any project the same
/// server offers the tools that install one.
pub fn run_server(start: &Path, options: GeminiCliServerOptions<'_>) -> Result<()> {
    match crate::state_paths::find_project_root(start)? {
        Some(root) => crate::integrations::gemini_cli::run_server_for(
            &root,
            RecordingProvider::Copilot,
            RecordingProvider::Copilot.as_str(),
            "Copilot CLI",
            options,
        ),
        None => crate::integrations::project_manager::run_server(),
    }
}

fn read_json_object(path: &Path) -> Result<Map<String, Value>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()))
        }
    };
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    serde_json::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))
}

fn write_json(path: &Path, value: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, format!("{}\n", serde_json::to_string_pretty(value)?))
        .with_context(|| format!("failed to write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_user_wide_setup_keeps_other_servers_and_can_be_removed() {
        let folder = env::temp_dir().join(format!("membrick-copilot-setup-{}", std::process::id()));
        let (config, hooks) = (
            folder.join("mcp-config.json"),
            folder.join("hooks/membrick.json"),
        );
        write_json(
            &config,
            &json!({"mcpServers":{"other":{"command":"x"}},"kept":1}),
        )
        .unwrap();

        for _ in 0..2 {
            install_user_config(Some(&config)).unwrap();
            install_hook_settings(Some(&hooks)).unwrap();
        }
        let written = read_json_object(&config).unwrap();
        assert_eq!(
            written["mcpServers"]["membrick"]["args"],
            json!([SERVE_ARG])
        );
        assert_eq!(written["mcpServers"]["other"]["command"], "x");
        let written = read_json_object(&hooks).unwrap();
        let events = written["hooks"].as_object().unwrap();
        assert_eq!(events.len(), HOOK_EVENTS.len());
        assert!(!events.contains_key("preToolUse"));
        assert_eq!(
            events["agentStop"][0]["args"],
            json!([HOOK_ARG, "agent-stop"])
        );

        remove_user_setup(&config, &hooks).unwrap();
        remove_user_setup(&config, &hooks).unwrap();
        assert!(!hooks.exists());
        let left = Value::Object(read_json_object(&config).unwrap());
        assert_eq!(
            left,
            json!({"mcpServers":{"other":{"command":"x"}},"kept":1})
        );
        fs::remove_dir_all(folder).unwrap();
    }
}
