use super::{
    analyze_corpus, build_llm_context_output, build_matcher, build_memory_index, chunk_graph_stats,
    compute_corpus_fingerprint, debug_phrase_matches, export_chunk_graph_cytoscape_html,
    export_chunk_graph_dot, export_chunk_graph_json, export_entity_graph_cytoscape_html,
    export_entity_graph_dot, export_entity_graph_json, export_graph_cytoscape_html,
    export_graph_dot, export_graph_json, export_ontology_json, load_cached_query_index,
    memory_index_pipeline_options, query_cache_lexical_dir, save_cached_query_index,
    show_concepts_by_section, show_tier1_entities, show_tier1_terms, write_tier0_index,
    CacheSettings, QueryOutput, DEFAULT_QUERY_TOP_K, LLM_CONTEXT_CANDIDATE_TOP_K, MAX_RESULT_COUNT,
};
use crate::aggregation::build_aggregate_output;
use crate::cli::{GraphExportFormat, GraphLevel, IndexInspectView};
use crate::config::load_config;
use crate::graph::Graph;
#[cfg(feature = "agy")]
use crate::integrations::agy::hooks::{run_hook as run_agy_hook, AgyHookKind};
#[cfg(feature = "agy")]
use crate::integrations::agy::{
    install_hook_settings as install_agy_hook_settings,
    install_memory_skill as install_agy_memory_skill,
    install_user_config as install_agy_user_config, run_server as run_agy_server, AgyServerOptions,
};
#[cfg(feature = "claude-code")]
use crate::integrations::claude_code::hooks::{run_hook, ClaudeHookKind};
#[cfg(feature = "claude-code")]
use crate::integrations::claude_code::{
    install_desktop_config, install_hook_settings, install_local_config, install_memory_skill,
    run_desktop_server, run_server, run_status_line, uninstall as uninstall_claude,
    uninstall_desktop_config, ClaudeCodeServerOptions,
};
#[cfg(feature = "codex")]
use crate::integrations::codex::hooks::{run_hook as run_codex_hook, CodexHookKind};
#[cfg(feature = "codex")]
use crate::integrations::codex::{
    install_hook_settings as install_codex_hook_settings,
    install_memory_policy as install_codex_memory_policy,
    install_user_config as install_codex_user_config, run_server as run_codex_server,
    run_status_line as run_codex_status_line, uninstall as uninstall_codex, CodexServerOptions,
};
#[cfg(feature = "gemini-cli")]
use crate::integrations::gemini_cli::hooks::{run_hook as run_gemini_hook, GeminiHookKind};
#[cfg(feature = "gemini-cli")]
use crate::integrations::gemini_cli::install_hook_settings as install_gemini_hook_settings;
#[cfg(feature = "gemini-cli")]
use crate::integrations::gemini_cli::{
    install_user_config as install_gemini_user_config, run_server as run_gemini_server,
    GeminiCliServerOptions,
};
#[cfg(feature = "hermes")]
use crate::integrations::hermes::{
    install_memory_skill as install_hermes_memory_skill,
    install_user_config as install_hermes_user_config, run_server as run_hermes_server,
    HermesServerOptions,
};
#[cfg(feature = "muse-code")]
use crate::integrations::muse_code::{
    hooks::run_hook as run_muse_hook, hooks::MuseHookKind,
    install_hook_settings as install_muse_hook_settings,
    install_memory_policy as install_muse_memory_policy,
    install_user_config as install_muse_user_config, run_server as run_muse_server,
    MuseServerOptions,
};
#[cfg(feature = "openclaw")]
use crate::integrations::openclaw::hooks::{run_hook as run_openclaw_hook, OpenClawHookKind};
#[cfg(feature = "openclaw")]
use crate::integrations::openclaw::{
    install_hooks as install_openclaw_hooks, install_memory_skill as install_openclaw_memory_skill,
    install_plugin as install_openclaw_plugin,
    install_plugin_config as install_openclaw_plugin_config,
    install_user_config as install_openclaw_user_config, run_server as run_openclaw_server,
    OpenClawServerOptions,
};
use crate::query_plan::PreparedQuery;
use crate::report::Report;
use crate::rules::cross_refs::check_cross_refs;
use crate::rules::orphan_pages::check_orphans;
use anyhow::Result;
use std::collections::HashSet;
use std::path::Path;
use std::time::Instant;

/// Run the lint pipeline using CLI arguments.
///
/// This is the main entry point used by the CLI wrapper in `main.rs`.
pub fn run(args: crate::cli::Args) -> Result<()> {
    #[cfg(feature = "agent-integrations")]
    {
        if args.global_setup {
            return crate::integrations::project_manager::setup_global();
        }
        if args.manager_serve {
            return crate::integrations::project_manager::run_server();
        }
    }
    #[cfg(not(feature = "agent-integrations"))]
    if args.global_setup || args.manager_serve {
        anyhow::bail!("global project manager requires agent integrations");
    }
    if let Some(command) = args.unknown_command.as_deref() {
        anyhow::bail!("unrecognized command or bare path: {command}; see `membrick --help`");
    }
    if args.provider_config.is_some()
        || args.provider_settings.is_some()
        || args.provider_skills_dir.is_some()
        || args.provider_hooks_dir.is_some()
        || args.provider_plugin_dir.is_some()
        || args.force_skill
    {
        anyhow::bail!(
            "provider options must be used with a supported provider command; see `membrick --help`"
        );
    }

    if args.resident_server {
        #[cfg(feature = "agent-integrations")]
        return crate::executables::run("server");
        #[cfg(not(feature = "agent-integrations"))]
        anyhow::bail!("resident server requires agent integrations");
    }
    if args.status {
        return show_project_status(Path::new(&args.path));
    }
    if let Some(index_path) = args.inspect_index.as_deref() {
        return inspect_index_store(Path::new(index_path), args.inspect_view);
    }
    if args.export_pack.is_some() || args.import_pack.is_some() {
        return run_pack_command(&args);
    }

    if args.recall_server.is_some() {
        #[cfg(any(
            feature = "claude-code",
            feature = "codex",
            feature = "agy",
            feature = "copilot-cli"
        ))]
        {
            let root = args.recall_server.as_deref().expect("checked above");
            let cfg = load_config(
                args.config.as_deref(),
                root,
                args.strict_config,
                args.max_config_bytes,
            )
            .map_err(|err| anyhow::anyhow!(err))?;
            return crate::integrations::recall::run_recall_server(
                Path::new(root),
                &cfg.ignore_paths,
                args.max_bytes,
                args.max_files,
                args.max_depth,
                args.max_total_bytes,
            );
        }
        #[cfg(not(any(
            feature = "claude-code",
            feature = "codex",
            feature = "agy",
            feature = "copilot-cli"
        )))]
        {
            anyhow::bail!("recall server requires the Claude Code or Codex feature");
        }
    }

    if args.recall.is_some() {
        #[cfg(any(
            feature = "claude-code",
            feature = "codex",
            feature = "gemini-cli",
            feature = "agy",
            feature = "copilot-cli",
            feature = "openclaw",
            feature = "hermes",
            feature = "muse-code"
        ))]
        {
            let query = args.recall.as_deref().expect("checked above");
            // Without the configured ignores the top hit of a project root is a
            // vendored node_modules README rather than anything the caller asked
            // about, so the config is loaded even though nothing is linted here.
            let cfg = load_config(
                args.config.as_deref(),
                &args.path,
                args.strict_config,
                args.max_config_bytes,
            )
            .map_err(|err| anyhow::anyhow!(err))?;
            let memory_name = crate::integrations::mcp_index::SHARED_MEMORY_DIR;
            let output =
                crate::integrations::recall::recall(&crate::integrations::recall::RecallOptions {
                    root: Path::new(&args.path),
                    query,
                    result_count: args.result_count.clamp(1, MAX_RESULT_COUNT),
                    ignore_paths: &cfg.ignore_paths,
                    max_bytes: args.max_bytes,
                    max_files: args.max_files,
                    max_depth: args.max_depth,
                    max_total_bytes: args.max_total_bytes,
                    memory_name,
                })?;
            println!("{}", serde_json::to_string_pretty(&output)?);
            return Ok(());
        }
        #[cfg(not(any(
            feature = "claude-code",
            feature = "codex",
            feature = "gemini-cli",
            feature = "agy",
            feature = "copilot-cli",
            feature = "openclaw",
            feature = "hermes",
            feature = "muse-code"
        )))]
        {
            anyhow::bail!("recall requires the Claude Code or Codex feature");
        }
    }

    if args.promote_session.is_some() {
        #[cfg(any(
            feature = "claude-code",
            feature = "codex",
            feature = "gemini-cli",
            feature = "agy",
            feature = "copilot-cli",
            feature = "openclaw",
            feature = "hermes",
            feature = "muse-code"
        ))]
        {
            let session_id = args.promote_session.as_deref().expect("checked above");
            let provider = match args.session_provider {
                crate::cli::SessionProvider::Claude => {
                    crate::integrations::session_recording::RecordingProvider::Claude
                }
                crate::cli::SessionProvider::Codex => {
                    crate::integrations::session_recording::RecordingProvider::Codex
                }
                crate::cli::SessionProvider::Gemini => {
                    crate::integrations::session_recording::RecordingProvider::Gemini
                }
                crate::cli::SessionProvider::Agy => {
                    crate::integrations::session_recording::RecordingProvider::Agy
                }
                crate::cli::SessionProvider::Copilot => {
                    crate::integrations::session_recording::RecordingProvider::Copilot
                }
                #[cfg(feature = "muse-code")]
                crate::cli::SessionProvider::Muse => {
                    crate::integrations::session_recording::RecordingProvider::Muse
                }
                crate::cli::SessionProvider::OpenClaw => {
                    crate::integrations::session_recording::RecordingProvider::OpenClaw
                }
                #[cfg(feature = "hermes")]
                crate::cli::SessionProvider::Hermes => {
                    crate::integrations::session_recording::RecordingProvider::Hermes
                }
            };
            let report = crate::integrations::session_recording::promote_recorded_session(
                provider,
                Path::new(&args.path),
                args.session_root.as_deref().map(Path::new),
                session_id,
                crate::integrations::mcp_tools::MemoryBackend::Resident,
            )?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            return Ok(());
        }
        #[cfg(not(any(
            feature = "claude-code",
            feature = "codex",
            feature = "gemini-cli",
            feature = "agy",
            feature = "copilot-cli",
            feature = "openclaw",
            feature = "hermes",
            feature = "muse-code"
        )))]
        {
            anyhow::bail!("session promotion requires the Claude Code or Codex feature");
        }
    }

    if let Some(session_id) = args.recapture_session.as_deref() {
        #[cfg(any(
            feature = "claude-code",
            feature = "codex",
            feature = "agy",
            feature = "copilot-cli"
        ))]
        {
            return run_recapture_session(&args, session_id);
        }
        #[cfg(not(any(
            feature = "claude-code",
            feature = "codex",
            feature = "agy",
            feature = "copilot-cli"
        )))]
        {
            let _ = session_id;
            anyhow::bail!("session recapture requires the Claude Code, Codex or AGY feature");
        }
    }

    if args.replay_session.is_some() {
        #[cfg(any(
            feature = "claude-code",
            feature = "codex",
            feature = "gemini-cli",
            feature = "agy",
            feature = "copilot-cli",
            feature = "openclaw",
            feature = "hermes",
            feature = "muse-code"
        ))]
        {
            let session_id = args.replay_session.as_deref().expect("checked above");
            let provider = match args.session_provider {
                crate::cli::SessionProvider::Claude => {
                    crate::integrations::session_recording::RecordingProvider::Claude
                }
                crate::cli::SessionProvider::Codex => {
                    crate::integrations::session_recording::RecordingProvider::Codex
                }
                crate::cli::SessionProvider::Gemini => {
                    crate::integrations::session_recording::RecordingProvider::Gemini
                }
                crate::cli::SessionProvider::Agy => {
                    crate::integrations::session_recording::RecordingProvider::Agy
                }
                crate::cli::SessionProvider::Copilot => {
                    crate::integrations::session_recording::RecordingProvider::Copilot
                }
                #[cfg(feature = "muse-code")]
                crate::cli::SessionProvider::Muse => {
                    crate::integrations::session_recording::RecordingProvider::Muse
                }
                crate::cli::SessionProvider::OpenClaw => {
                    crate::integrations::session_recording::RecordingProvider::OpenClaw
                }
                #[cfg(feature = "hermes")]
                crate::cli::SessionProvider::Hermes => {
                    crate::integrations::session_recording::RecordingProvider::Hermes
                }
            };
            let report = crate::integrations::session_recording::replay_recorded_session(
                provider,
                Path::new(&args.path),
                args.session_root.as_deref().map(Path::new),
                session_id,
                args.replay_enable_membrick,
            )?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            return Ok(());
        }
        #[cfg(not(any(
            feature = "claude-code",
            feature = "codex",
            feature = "gemini-cli",
            feature = "agy",
            feature = "copilot-cli",
            feature = "openclaw",
            feature = "hermes",
            feature = "muse-code"
        )))]
        {
            anyhow::bail!("session replay requires the Claude Code or Codex feature");
        }
    }

    #[cfg(feature = "claude-code")]
    if args.claude_code_statusline {
        return run_status_line();
    }

    #[cfg(feature = "claude-code")]
    if let Some(hook) = args.claude_code_hook {
        let kind = match hook {
            crate::cli::ClaudeCodeHook::SessionStart => ClaudeHookKind::SessionStart,
            crate::cli::ClaudeCodeHook::UserPromptSubmit => ClaudeHookKind::UserPromptSubmit,
            crate::cli::ClaudeCodeHook::UserPromptExpansion => ClaudeHookKind::UserPromptExpansion,
            crate::cli::ClaudeCodeHook::PreToolUse => ClaudeHookKind::PreToolUse,
            crate::cli::ClaudeCodeHook::PostToolUse => ClaudeHookKind::PostToolUse,
            crate::cli::ClaudeCodeHook::PreCompact => ClaudeHookKind::PreCompact,
            crate::cli::ClaudeCodeHook::Stop => ClaudeHookKind::Stop,
            crate::cli::ClaudeCodeHook::SessionEnd => ClaudeHookKind::SessionEnd,
            crate::cli::ClaudeCodeHook::SubagentStart => ClaudeHookKind::SubagentStart,
            crate::cli::ClaudeCodeHook::SubagentStop => ClaudeHookKind::SubagentStop,
        };
        return run_hook(kind, Path::new(&args.path));
    }

    #[cfg(feature = "codex")]
    if args.codex_statusline {
        return run_codex_status_line();
    }

    #[cfg(feature = "codex")]
    if let Some(hook) = args.codex_hook {
        let kind = match hook {
            crate::cli::CodexHook::SessionStart => CodexHookKind::SessionStart,
            crate::cli::CodexHook::UserPromptSubmit => CodexHookKind::UserPromptSubmit,
            crate::cli::CodexHook::PreToolUse => CodexHookKind::PreToolUse,
            crate::cli::CodexHook::PostToolUse => CodexHookKind::PostToolUse,
            crate::cli::CodexHook::UserPromptExpansion => CodexHookKind::UserPromptExpansion,
            crate::cli::CodexHook::PreCompact => CodexHookKind::PreCompact,
            crate::cli::CodexHook::PostCompact => CodexHookKind::PostCompact,
            crate::cli::CodexHook::Stop => CodexHookKind::Stop,
            crate::cli::CodexHook::SessionEnd => CodexHookKind::SessionEnd,
            crate::cli::CodexHook::SubagentStart => CodexHookKind::SubagentStart,
            crate::cli::CodexHook::SubagentStop => CodexHookKind::SubagentStop,
        };
        return run_codex_hook(kind, Path::new(&args.path));
    }

    #[cfg(feature = "gemini-cli")]
    if let Some(hook) = args.gemini_cli_hook {
        let kind = match hook {
            crate::cli::GeminiCliHook::SessionStart => GeminiHookKind::SessionStart,
            crate::cli::GeminiCliHook::BeforeAgent => GeminiHookKind::BeforeAgent,
            crate::cli::GeminiCliHook::AfterAgent => GeminiHookKind::AfterAgent,
            crate::cli::GeminiCliHook::BeforeModel => GeminiHookKind::BeforeModel,
            crate::cli::GeminiCliHook::BeforeToolSelection => GeminiHookKind::BeforeToolSelection,
            crate::cli::GeminiCliHook::BeforeTool => GeminiHookKind::BeforeTool,
            crate::cli::GeminiCliHook::AfterTool => GeminiHookKind::AfterTool,
            crate::cli::GeminiCliHook::PreCompress => GeminiHookKind::PreCompress,
            crate::cli::GeminiCliHook::SessionEnd => GeminiHookKind::SessionEnd,
        };
        return run_gemini_hook(kind, Path::new(&args.path));
    }

    #[cfg(feature = "agy")]
    if let Some(hook) = args.agy_hook {
        let kind = match hook {
            crate::cli::AgyHook::SessionStart => AgyHookKind::SessionStart,
            crate::cli::AgyHook::PreToolUse => AgyHookKind::PreToolUse,
            crate::cli::AgyHook::PostToolUse => AgyHookKind::PostToolUse,
            crate::cli::AgyHook::PreInvocation => AgyHookKind::PreInvocation,
            crate::cli::AgyHook::PostInvocation => AgyHookKind::PostInvocation,
            crate::cli::AgyHook::Stop => AgyHookKind::Stop,
        };
        return run_agy_hook(kind, Path::new(&args.path));
    }

    #[cfg(feature = "openclaw")]
    if let Some(hook) = args.openclaw_hook {
        let kind = match hook {
            crate::cli::OpenClawHook::Bootstrap => OpenClawHookKind::Bootstrap,
            crate::cli::OpenClawHook::AgentEnd => OpenClawHookKind::AgentEnd,
            crate::cli::OpenClawHook::BeforeReset => OpenClawHookKind::BeforeReset,
            crate::cli::OpenClawHook::SessionStart => OpenClawHookKind::SessionStart,
            crate::cli::OpenClawHook::SessionEnd => OpenClawHookKind::SessionEnd,
            crate::cli::OpenClawHook::Shutdown => OpenClawHookKind::Shutdown,
        };
        return run_openclaw_hook(kind, Path::new(&args.path));
    }

    #[cfg(feature = "roo-runtime")]
    if let Some(hook) = args.roo_runtime_hook {
        return crate::integrations::roo_runtime::run_hook(hook);
    }

    #[cfg(feature = "roo-runtime")]
    if args.roo_runtime_serve {
        let cfg = load_config(
            args.config.as_deref(),
            &args.path,
            args.strict_config,
            args.max_config_bytes,
        )
        .map_err(|err| anyhow::anyhow!(err))?;
        crate::integrations::gemini_cli::run_server_for(
            Path::new(&args.path),
            crate::integrations::session_recording::RecordingProvider::RooRuntime,
            "rooagi_runtime",
            "RooAGI Runtime",
            crate::integrations::gemini_cli::GeminiCliServerOptions {
                max_bytes: args.max_bytes,
                max_files: args.max_files,
                max_depth: args.max_depth,
                max_total_bytes: args.max_total_bytes,
                ignore_paths: &cfg.ignore_paths,
            },
        )?;
        return Ok(());
    }

    #[cfg(feature = "roo-runtime")]
    if args.roo_runtime_install {
        let written = crate::integrations::roo_runtime::install_hooks(
            args.roo_runtime_config.as_deref().map(Path::new),
        )?;
        println!("Wrote RooAGI Runtime hooks to {}", written.display());
        return Ok(());
    }

    #[cfg(feature = "claude-code")]
    if args.claude_code_uninstall {
        uninstall_claude(
            Path::new(&args.path),
            args.claude_code_config.as_deref().map(Path::new),
            args.claude_code_settings.as_deref().map(Path::new),
        )?;
        crate::integrations::project_registry::unregister(Path::new(&args.path), "claude")?;
        println!(
            "Removed the Claude Code Membrick integration. Project memory data and the Membrick executable were kept."
        );
        return Ok(());
    }

    #[cfg(feature = "claude-code")]
    if args.claude_desktop_uninstall {
        uninstall_desktop_config(
            Path::new(&args.path),
            args.claude_desktop_config.as_deref().map(Path::new),
        )?;
        crate::integrations::project_registry::unregister(Path::new(&args.path), "claude-desktop")?;
        println!(
            "Removed the Claude Desktop Membrick entry. Project memory data and the Membrick executable were kept."
        );
        return Ok(());
    }

    #[cfg(feature = "codex")]
    if args.codex_uninstall {
        uninstall_codex(
            Path::new(&args.path),
            args.codex_config.as_deref().map(Path::new),
            args.codex_settings.as_deref().map(Path::new),
        )?;
        crate::integrations::project_registry::unregister(Path::new(&args.path), "codex")?;
        println!(
            "Removed the Codex Membrick integration. Project memory data and the Membrick executable were kept."
        );
        return Ok(());
    }

    #[cfg(feature = "agy")]
    if args.agy_uninstall {
        crate::integrations::agy::uninstall(
            Path::new(&args.path),
            args.agy_config.as_deref().map(Path::new),
            args.agy_settings.as_deref().map(Path::new),
        )?;
        crate::integrations::project_registry::unregister(Path::new(&args.path), "agy")?;
        println!(
            "Removed the AGY Membrick integration. Project memory data and the Membrick executable were kept."
        );
        return Ok(());
    }

    #[cfg(feature = "copilot-cli")]
    if args.copilot_uninstall {
        crate::integrations::copilot_cli::uninstall(
            Path::new(&args.path),
            args.copilot_config.as_deref().map(Path::new),
            args.copilot_settings.as_deref().map(Path::new),
        )?;
        println!(
            "Removed the Copilot CLI Membrick integration. Project memory data and the Membrick executable were kept."
        );
        return Ok(());
    }

    #[cfg(feature = "claude-code")]
    if args.claude_code_install {
        let settings = crate::state_paths::initialize_project_state(Path::new(&args.path))?;
        println!(
            "Initialized Membrick project settings at {}",
            settings.display()
        );
        let written = install_memory_skill(Path::new(&args.path))?;
        println!("Wrote Claude Code memory skill to {}", written.display());
        let config_path = args.claude_code_config.as_deref().map(Path::new);
        let written = install_local_config(Path::new(&args.path), config_path)?;
        println!(
            "Wrote Claude Code project-local MCP config to {}",
            written.display()
        );
        let settings_path = args.claude_code_settings.as_deref().map(Path::new);
        let written = install_hook_settings(Path::new(&args.path), settings_path)?;
        println!("Wrote Claude Code hook settings to {}", written.display());
        crate::integrations::project_registry::register(Path::new(&args.path), "claude")?;
        return Ok(());
    }

    #[cfg(feature = "claude-code")]
    if args.claude_desktop_install {
        let settings = crate::state_paths::initialize_project_state(Path::new(&args.path))?;
        println!(
            "Initialized Membrick project settings at {}",
            settings.display()
        );
        let config_path = args.claude_desktop_config.as_deref().map(Path::new);
        let written = install_desktop_config(Path::new(&args.path), config_path)?;
        println!("Wrote Claude Desktop MCP config to {}", written.display());
        println!("Quit and reopen Claude Desktop so it picks up the membrick server.");
        crate::integrations::project_registry::register(Path::new(&args.path), "claude-desktop")?;
        return Ok(());
    }

    #[cfg(feature = "codex")]
    if args.codex_install {
        let settings = crate::state_paths::initialize_project_state(Path::new(&args.path))?;
        println!(
            "Initialized Membrick project settings at {}",
            settings.display()
        );
        let config_path = args.codex_config.as_deref().map(Path::new);
        let written = install_codex_user_config(Path::new(&args.path), config_path)?;
        println!("Wrote Codex config to {}", written.display());
        let written = crate::integrations::codex::install_project_config(Path::new(&args.path))?;
        println!("Wrote Codex project config to {}", written.display());
        let skill = crate::integrations::codex::install_memory_skill(Path::new(&args.path))?;
        println!("{skill}");
        let settings_path = args.codex_settings.as_deref().map(Path::new);
        let written = install_codex_hook_settings(Path::new(&args.path), settings_path)?;
        println!("Wrote Codex hook settings to {}", written.display());
        let written = install_codex_memory_policy(Path::new(&args.path))?;
        println!("Wrote Codex memory policy to {}", written.display());
        crate::integrations::project_registry::register(Path::new(&args.path), "codex")?;
        return Ok(());
    }

    #[cfg(feature = "muse-code")]
    if args.muse_install {
        let settings = crate::state_paths::initialize_project_state(Path::new(&args.path))?;
        println!(
            "Initialized Membrick project settings at {}",
            settings.display()
        );
        let config_path = args.muse_config.as_deref().map(Path::new);
        let written = install_muse_user_config(Path::new(&args.path), config_path)?;
        println!("Wrote Muse Code config to {}", written.display());
        let written = install_muse_hook_settings(Path::new(&args.path), config_path)?;
        println!("Wrote Muse Code hook settings to {}", written.display());
        let written = install_muse_memory_policy(Path::new(&args.path))?;
        println!("Wrote Muse Code memory policy to {}", written.display());
        return Ok(());
    }

    #[cfg(feature = "muse-code")]
    if let Some(hook) = args.muse_hook {
        let kind = match hook {
            crate::cli::MuseHook::SessionStart => MuseHookKind::SessionStart,
            crate::cli::MuseHook::UserPromptSubmit => MuseHookKind::UserPromptSubmit,
            crate::cli::MuseHook::PreToolUse => MuseHookKind::PreToolUse,
            crate::cli::MuseHook::PostToolUse => MuseHookKind::PostToolUse,
            crate::cli::MuseHook::PostToolUseFailure => MuseHookKind::PostToolUseFailure,
            crate::cli::MuseHook::Stop => MuseHookKind::Stop,
            crate::cli::MuseHook::SessionEnd => MuseHookKind::SessionEnd,
        };
        return run_muse_hook(kind, Path::new(&args.path));
    }

    #[cfg(feature = "gemini-cli")]
    if args.gemini_cli_install {
        let settings = crate::state_paths::initialize_project_state(Path::new(&args.path))?;
        println!(
            "Initialized Membrick project settings at {}",
            settings.display()
        );
        let written = install_gemini_user_config(
            Path::new(&args.path),
            args.gemini_cli_config.as_deref().map(Path::new),
        )?;
        println!("Wrote Gemini CLI config to {}", written.display());
        let written = install_gemini_hook_settings(
            Path::new(&args.path),
            args.gemini_cli_settings.as_deref().map(Path::new),
        )?;
        println!("Wrote Gemini CLI hook settings to {}", written.display());
        return Ok(());
    }

    #[cfg(feature = "gemini-cli")]
    if args.gemini_cli_serve {
        let cfg = load_config(
            args.config.as_deref(),
            &args.path,
            args.strict_config,
            args.max_config_bytes,
        )
        .map_err(|err| anyhow::anyhow!(err))?;
        run_gemini_server(
            Path::new(&args.path),
            GeminiCliServerOptions {
                max_bytes: args.max_bytes,
                max_files: args.max_files,
                max_depth: args.max_depth,
                max_total_bytes: args.max_total_bytes,
                ignore_paths: &cfg.ignore_paths,
            },
        )?;
        return Ok(());
    }

    #[cfg(feature = "gemini-cli")]
    if args.gemini_cli_verify_mcp {
        crate::integrations::mcp_health::verify(
            Path::new(&args.path),
            "--gemini-cli-serve",
            args.mcp_timeout_ms,
        )?;
        return Ok(());
    }

    #[cfg(feature = "agy")]
    if args.agy_install {
        let settings = crate::state_paths::initialize_project_state(Path::new(&args.path))?;
        println!(
            "Initialized Membrick project settings at {}",
            settings.display()
        );
        let skill = install_agy_memory_skill(Path::new(&args.path), args.agy_force_skill)?;
        println!("{skill}");
        let agy_config = args.agy_config.as_deref().map(Path::new);
        let previous = crate::integrations::agy::installed_project_root(agy_config)?;
        let written = install_agy_user_config(Path::new(&args.path), agy_config)?;
        println!("Wrote AGY MCP config to {}", written.display());
        let written = install_agy_hook_settings(
            Path::new(&args.path),
            args.agy_settings.as_deref().map(Path::new),
        )?;
        println!("Wrote AGY hook settings to {}", written.display());
        let written = crate::integrations::agy::install_update_permission(None)?;
        println!("Configured AGY update approval in {}", written.display());
        let displaced =
            crate::integrations::agy::register_install(Path::new(&args.path), previous.as_deref())?;
        println!(
            "AGY has one global `membrick` MCP server, and it now serves this project in every \
             folder in place of the project manager. Run `membrick uninstall agy {}` to restore \
             the manager.",
            args.path
        );
        if let Some(displaced) = displaced {
            println!(
                "This replaced the AGY install for {}, which no longer has AGY memory tools. AGY \
                 hooks are global, so they still run there while it has .membrick data.",
                displaced.display()
            );
        }
        return Ok(());
    }

    #[cfg(feature = "agy")]
    if args.agy_serve {
        let cfg = load_config(
            args.config.as_deref(),
            &args.path,
            args.strict_config,
            args.max_config_bytes,
        )
        .map_err(|err| anyhow::anyhow!(err))?;
        run_agy_server(
            Path::new(&args.path),
            AgyServerOptions {
                max_bytes: args.max_bytes,
                max_files: args.max_files,
                max_depth: args.max_depth,
                max_total_bytes: args.max_total_bytes,
                ignore_paths: &cfg.ignore_paths,
            },
        )?;
        return Ok(());
    }

    #[cfg(feature = "agy")]
    if args.agy_verify_mcp {
        crate::integrations::mcp_health::verify(
            Path::new(&args.path),
            "--agy-serve",
            args.mcp_timeout_ms,
        )?;
        return Ok(());
    }

    #[cfg(feature = "copilot-cli")]
    if let Some(hook) = args.copilot_hook {
        use crate::integrations::copilot_cli::copilot_hooks::{run_hook, CopilotHookKind};
        let kind = match hook {
            crate::cli::CopilotHook::SessionStart => CopilotHookKind::SessionStart,
            crate::cli::CopilotHook::UserPromptTransformed => {
                CopilotHookKind::UserPromptTransformed
            }
            crate::cli::CopilotHook::PostToolUse => CopilotHookKind::PostToolUse,
            crate::cli::CopilotHook::PostToolUseFailure => CopilotHookKind::PostToolUseFailure,
            crate::cli::CopilotHook::PreCompact => CopilotHookKind::PreCompact,
            crate::cli::CopilotHook::AgentStop => CopilotHookKind::AgentStop,
            crate::cli::CopilotHook::SubagentStop => CopilotHookKind::SubagentStop,
            crate::cli::CopilotHook::SessionEnd => CopilotHookKind::SessionEnd,
        };
        return run_hook(kind, Path::new(&args.path));
    }

    #[cfg(feature = "copilot-cli")]
    if args.copilot_install {
        let settings = crate::state_paths::initialize_project_state(Path::new(&args.path))?;
        println!(
            "Initialized Membrick project settings at {}",
            settings.display()
        );
        for step in crate::integrations::copilot_cli::install(
            Path::new(&args.path),
            args.copilot_config.as_deref().map(Path::new),
            args.copilot_settings.as_deref().map(Path::new),
            args.copilot_force_skill,
        )? {
            println!("{step}");
        }
        println!("Restart Copilot CLI if it was already open.");
        return Ok(());
    }

    #[cfg(feature = "copilot-cli")]
    if args.copilot_serve {
        let cfg = load_config(
            args.config.as_deref(),
            &args.path,
            args.strict_config,
            args.max_config_bytes,
        )
        .map_err(|err| anyhow::anyhow!(err))?;
        return crate::integrations::copilot_cli::run_server(
            Path::new(&args.path),
            crate::integrations::gemini_cli::GeminiCliServerOptions {
                max_bytes: args.max_bytes,
                max_files: args.max_files,
                max_depth: args.max_depth,
                max_total_bytes: args.max_total_bytes,
                ignore_paths: &cfg.ignore_paths,
            },
        );
    }

    #[cfg(feature = "copilot-cli")]
    if args.copilot_verify_mcp {
        crate::integrations::mcp_health::verify(
            Path::new(&args.path),
            "--copilot-serve",
            args.mcp_timeout_ms,
        )?;
        return Ok(());
    }

    #[cfg(feature = "openclaw")]
    if args.openclaw_install {
        let settings = crate::state_paths::initialize_project_state(Path::new(&args.path))?;
        println!(
            "Initialized Membrick project settings at {}",
            settings.display()
        );
        let written = install_openclaw_memory_skill(
            args.openclaw_skill_dir.as_deref().map(Path::new),
            args.openclaw_force_skill,
        )?;
        println!("Wrote OpenClaw memory skill to {}", written.display());
        let written = install_openclaw_hooks(
            args.openclaw_hooks_dir.as_deref().map(Path::new),
            Path::new(&args.path),
            args.openclaw_force_skill,
        )?;
        println!("Wrote OpenClaw hook wrapper to {}", written.display());
        let written = install_openclaw_plugin(
            args.openclaw_plugin_dir.as_deref().map(Path::new),
            args.openclaw_force_skill,
        )?;
        println!("Wrote OpenClaw typed plugin to {}", written.display());
        let written = install_openclaw_plugin_config(
            Path::new(&args.path),
            args.openclaw_config.as_deref().map(Path::new),
        )?;
        println!("Wrote OpenClaw plugin config to {}", written.display());
        let written = install_openclaw_user_config(
            Path::new(&args.path),
            args.openclaw_config.as_deref().map(Path::new),
        )?;
        println!("Wrote OpenClaw MCP config to {}", written.display());
        return Ok(());
    }

    #[cfg(feature = "hermes")]
    if args.hermes_install {
        let settings = crate::state_paths::initialize_project_state(Path::new(&args.path))?;
        println!(
            "Initialized Membrick project settings at {}",
            settings.display()
        );
        let written = install_hermes_memory_skill(
            args.hermes_skill_dir.as_deref().map(Path::new),
            args.hermes_force_skill,
        )?;
        println!("Wrote Hermes memory skill to {}", written.display());
        let written = install_hermes_user_config(
            Path::new(&args.path),
            args.hermes_config.as_deref().map(Path::new),
        )?;
        println!("Wrote Hermes MCP config to {}", written.display());
        return Ok(());
    }

    #[cfg(feature = "openclaw")]
    if args.openclaw_serve {
        let cfg = load_config(
            args.config.as_deref(),
            &args.path,
            args.strict_config,
            args.max_config_bytes,
        )
        .map_err(|err| anyhow::anyhow!(err))?;
        run_openclaw_server(
            Path::new(&args.path),
            OpenClawServerOptions {
                max_bytes: args.max_bytes,
                max_files: args.max_files,
                max_depth: args.max_depth,
                max_total_bytes: args.max_total_bytes,
                ignore_paths: &cfg.ignore_paths,
            },
        )?;
        return Ok(());
    }

    #[cfg(feature = "hermes")]
    if args.hermes_serve {
        let cfg = load_config(
            args.config.as_deref(),
            &args.path,
            args.strict_config,
            args.max_config_bytes,
        )
        .map_err(|err| anyhow::anyhow!(err))?;
        run_hermes_server(
            Path::new(&args.path),
            HermesServerOptions {
                max_bytes: args.max_bytes,
                max_files: args.max_files,
                max_depth: args.max_depth,
                max_total_bytes: args.max_total_bytes,
                ignore_paths: &cfg.ignore_paths,
            },
        )?;
        return Ok(());
    }

    #[cfg(feature = "openclaw")]
    if args.openclaw_verify_mcp {
        crate::integrations::mcp_health::verify(
            Path::new(&args.path),
            "--openclaw-serve",
            args.mcp_timeout_ms,
        )?;
        return Ok(());
    }

    #[cfg(feature = "hermes")]
    if args.hermes_verify_mcp {
        crate::integrations::mcp_health::verify(
            Path::new(&args.path),
            "--hermes-serve",
            args.mcp_timeout_ms,
        )?;
        return Ok(());
    }

    #[cfg(feature = "claude-code")]
    if args.claude_code_serve {
        let cfg = load_config(
            args.config.as_deref(),
            &args.path,
            args.strict_config,
            args.max_config_bytes,
        )
        .map_err(|err| anyhow::anyhow!(err))?;
        run_server(
            Path::new(&args.path),
            ClaudeCodeServerOptions {
                max_bytes: args.max_bytes,
                max_files: args.max_files,
                max_depth: args.max_depth,
                max_total_bytes: args.max_total_bytes,
                ignore_paths: &cfg.ignore_paths,
            },
        )?;
        return Ok(());
    }

    #[cfg(feature = "claude-code")]
    if args.claude_code_verify_mcp {
        crate::integrations::mcp_health::verify(
            Path::new(&args.path),
            "--claude-code-serve",
            args.mcp_timeout_ms,
        )?;
        return Ok(());
    }

    #[cfg(feature = "claude-code")]
    if args.claude_desktop_serve {
        let cfg = load_config(
            args.config.as_deref(),
            &args.path,
            args.strict_config,
            args.max_config_bytes,
        )
        .map_err(|err| anyhow::anyhow!(err))?;
        run_desktop_server(
            Path::new(&args.path),
            ClaudeCodeServerOptions {
                max_bytes: args.max_bytes,
                max_files: args.max_files,
                max_depth: args.max_depth,
                max_total_bytes: args.max_total_bytes,
                ignore_paths: &cfg.ignore_paths,
            },
        )?;
        return Ok(());
    }

    #[cfg(feature = "claude-code")]
    if args.claude_desktop_verify_mcp {
        crate::integrations::mcp_health::verify(
            Path::new(&args.path),
            "--claude-desktop-serve",
            args.mcp_timeout_ms,
        )?;
        return Ok(());
    }

    let cfg = load_config(
        args.config.as_deref(),
        &args.path,
        args.strict_config,
        args.max_config_bytes,
    )
    .map_err(|err| anyhow::anyhow!(err))?;
    if args.query.is_some() || args.llm_context.is_some() {
        let cache_settings = CacheSettings {
            root_path: &args.path,
            ner_provider: &args.tier1_ner_provider,
            term_ranker: &args.tier1_term_ranker,
            spacy_model: &args.spacy_model,
            lang: &args.lang,
            chunk_strategy: &args.chunk_strategy,
            chunk_lines: args.chunk_lines,
            chunk_overlap: args.chunk_overlap,
            chunk_target_tokens: args.chunk_target_tokens,
            chunk_max_tokens: args.chunk_max_tokens,
        };
        let corpus_fingerprint = compute_corpus_fingerprint(
            &args.path,
            args.max_files,
            args.max_depth,
            args.max_total_bytes,
        );
        let lexical_dir = query_cache_lexical_dir(&cache_settings);
        let graph = Graph::build(
            &args.path,
            args.max_bytes,
            args.max_files,
            args.max_depth,
            args.max_total_bytes,
        )?;
        let graph = crate::adapters::apply_ignore_paths(graph, &cfg.ignore_paths);
        let index = if let Some(cached) =
            load_cached_query_index(&cache_settings, &corpus_fingerprint)
        {
            cached
        } else {
            let built = build_memory_index(
                &graph,
                &args.tier1_ner_provider,
                &args.spacy_model,
                &args.tier1_term_ranker,
                &args.chunk_strategy,
                args.chunk_lines,
                args.chunk_overlap,
                args.chunk_target_tokens,
                args.chunk_max_tokens,
                &args.lang,
                Some(&lexical_dir),
            )?;
            if let Err(err) = save_cached_query_index(&cache_settings, &corpus_fingerprint, &built)
            {
                tracing::warn!("unable to persist query cache: {}", err);
            }
            built
        };
        let query_options = memory_index_pipeline_options(
            &args.tier1_ner_provider,
            &args.spacy_model,
            &args.tier1_term_ranker,
            &args.chunk_strategy,
            args.chunk_lines,
            args.chunk_overlap,
            args.chunk_target_tokens,
            args.chunk_max_tokens,
            &args.lang,
            Some(&lexical_dir),
        );
        let mut service = crate::MemoryService::from_query_index(index, query_options)?;
        let query_value = args.llm_context.as_deref().or(args.query.as_deref());
        if let Some(query) = query_value {
            let started = Instant::now();
            let prepared = PreparedQuery::new(query);
            let analysis = prepared.analysis().clone();
            if args.llm_context.is_some() {
                let requested = args.result_count.clamp(1, MAX_RESULT_COUNT);
                let candidate_top_k = requested.max(LLM_CONTEXT_CANDIDATE_TOP_K);
                let candidate_results = service.search_with_filters(
                    query,
                    "cli",
                    None,
                    candidate_top_k,
                    &Default::default(),
                    None,
                )?;
                let elapsed_ms = started.elapsed().as_millis();
                let index = service
                    .query_index()
                    .expect("CLI query service owns a single index snapshot");
                let payload = build_llm_context_output(
                    index,
                    query,
                    &args.path,
                    elapsed_ms,
                    &candidate_results,
                    &args.llm_chunk_strategy,
                    requested,
                );
                if args.simplified {
                    let top_text = payload
                        .top_chunks
                        .iter()
                        .map(|c| c.text.clone())
                        .collect::<Vec<_>>();
                    let mut value = serde_json::to_value(&payload)?;
                    if let Some(obj) = value.as_object_mut() {
                        obj.insert("top_chunks".to_string(), serde_json::json!(top_text));
                    }
                    println!("{}", serde_json::to_string_pretty(&value)?);
                } else {
                    println!("{}", serde_json::to_string_pretty(&payload)?);
                }
            } else {
                let results = service.search_with_filters(
                    query,
                    "cli",
                    None,
                    DEFAULT_QUERY_TOP_K,
                    &Default::default(),
                    None,
                )?;
                let elapsed_ms = started.elapsed().as_millis();
                let index = service
                    .query_index()
                    .expect("CLI query service owns a single index snapshot");
                let aggregation =
                    build_aggregate_output(index, query, &results, DEFAULT_QUERY_TOP_K);
                let payload = QueryOutput {
                    query: query.to_string(),
                    elapsed_ms,
                    result_count: results.len(),
                    analysis,
                    results,
                    aggregation,
                };
                println!("{}", serde_json::to_string_pretty(&payload)?);
            }
        }
        return Ok(());
    }

    let graph = Graph::build(
        &args.path,
        args.max_bytes,
        args.max_files,
        args.max_depth,
        args.max_total_bytes,
    )?;
    let graph = crate::adapters::apply_ignore_paths(graph, &cfg.ignore_paths);
    if args.show_tier0 {
        println!("{}", serde_json::to_string_pretty(&graph.tier0_records)?);
        return Ok(());
    }
    if args.show_tier1_entities {
        show_tier1_entities(&graph, &args.tier1_ner_provider, &args.spacy_model)?;
        return Ok(());
    }
    if args.show_tier1_terms {
        show_tier1_terms(&graph, &args.tier1_term_ranker)?;
        return Ok(());
    }
    if args.index || args.index_redacted {
        let cache_settings = CacheSettings {
            root_path: &args.path,
            ner_provider: &args.tier1_ner_provider,
            term_ranker: &args.tier1_term_ranker,
            spacy_model: &args.spacy_model,
            lang: &args.lang,
            chunk_strategy: &args.chunk_strategy,
            chunk_lines: args.chunk_lines,
            chunk_overlap: args.chunk_overlap,
            chunk_target_tokens: args.chunk_target_tokens,
            chunk_max_tokens: args.chunk_max_tokens,
        };
        let corpus_fingerprint = compute_corpus_fingerprint(
            &args.path,
            args.max_files,
            args.max_depth,
            args.max_total_bytes,
        );
        let lexical_dir = query_cache_lexical_dir(&cache_settings);
        let index = build_memory_index(
            &graph,
            &args.tier1_ner_provider,
            &args.spacy_model,
            &args.tier1_term_ranker,
            &args.chunk_strategy,
            args.chunk_lines,
            args.chunk_overlap,
            args.chunk_target_tokens,
            args.chunk_max_tokens,
            &args.lang,
            Some(&lexical_dir),
        )?;
        if let Err(err) = save_cached_query_index(&cache_settings, &corpus_fingerprint, &index) {
            tracing::warn!("unable to persist query cache: {}", err);
        }
        if args.index_redacted {
            println!(
                "{}",
                serde_json::to_string_pretty(&index.redacted_for_export())?
            );
        } else {
            println!("{}", serde_json::to_string_pretty(&index)?);
        }
        return Ok(());
    }
    if let Some(out_path) = args.tier0_index_out.as_deref() {
        let written_path = write_tier0_index(out_path, &graph.tier0_records, &args.path)?;
        println!(
            "Wrote Tier 0 index ({} documents) to {}",
            graph.tier0_records.len(),
            written_path
        );
        return Ok(());
    }

    #[cfg(feature = "codex")]
    if args.codex_serve {
        let cfg = load_config(
            args.config.as_deref(),
            &args.path,
            args.strict_config,
            args.max_config_bytes,
        )
        .map_err(|err| anyhow::anyhow!(err))?;
        run_codex_server(
            Path::new(&args.path),
            CodexServerOptions {
                max_bytes: args.max_bytes,
                max_files: args.max_files,
                max_depth: args.max_depth,
                max_total_bytes: args.max_total_bytes,
                ignore_paths: &cfg.ignore_paths,
            },
        )?;
        return Ok(());
    }

    #[cfg(feature = "codex")]
    if args.codex_verify_mcp {
        crate::integrations::mcp_health::verify(
            Path::new(&args.path),
            "--codex-serve",
            args.mcp_timeout_ms,
        )?;
        return Ok(());
    }

    #[cfg(feature = "muse-code")]
    if args.muse_serve {
        let cfg = load_config(
            args.config.as_deref(),
            &args.path,
            args.strict_config,
            args.max_config_bytes,
        )
        .map_err(|err| anyhow::anyhow!(err))?;
        run_muse_server(
            Path::new(&args.path),
            MuseServerOptions {
                max_bytes: args.max_bytes,
                max_files: args.max_files,
                max_depth: args.max_depth,
                max_total_bytes: args.max_total_bytes,
                ignore_paths: &cfg.ignore_paths,
            },
        )?;
        return Ok(());
    }

    #[cfg(feature = "muse-code")]
    if args.muse_verify_mcp {
        crate::integrations::mcp_health::verify(
            Path::new(&args.path),
            "--muse-serve",
            args.mcp_timeout_ms,
        )?;
        return Ok(());
    }
    if args.show_concepts {
        show_concepts_by_section(&graph, &cfg);
        return Ok(());
    }
    if args.analyze {
        analyze_corpus(&graph, &cfg);
        return Ok(());
    }
    if args.debug_matches {
        let (ac, forms, form_to_concept) = build_matcher(&graph, &cfg);
        let ac = match ac {
            Some(ac) => ac,
            None => return Ok(()),
        };
        for page in &graph.pages {
            println!("{}", page.rel_path);
            let matches = debug_phrase_matches(&page.content, &ac, &forms, &form_to_concept, &cfg);
            for (line, concept, start, end) in matches {
                println!("match [{}..{}]: {} -> {}", start, end, concept, line.trim());
            }
        }
        return Ok(());
    }
    if args.show_headings {
        for page in &graph.pages {
            println!("{}", page.rel_path);
            for heading in &page.headings {
                println!("- {}", heading);
            }
        }
        return Ok(());
    }
    if args.show_chunk_graph_stats {
        println!(
            "{}",
            serde_json::to_string_pretty(&chunk_graph_stats(&graph))?
        );
        return Ok(());
    }
    if let Some(format) = args.export_graph.as_ref() {
        let written = match (&args.graph_level, format) {
            (GraphLevel::Doc, GraphExportFormat::Dot) => export_graph_dot(&graph, &args.graph_out)?,
            (GraphLevel::Doc, GraphExportFormat::Json) => {
                export_graph_json(&graph, &args.graph_out)?
            }
            (GraphLevel::Doc, GraphExportFormat::CytoscapeHtml) => {
                export_graph_cytoscape_html(&graph, &args.graph_out)?
            }
            (GraphLevel::Chunk, GraphExportFormat::Dot) => {
                export_chunk_graph_dot(&graph, &args.graph_out)?
            }
            (GraphLevel::Chunk, GraphExportFormat::Json) => {
                export_chunk_graph_json(&graph, &args.graph_out)?
            }
            (GraphLevel::Chunk, GraphExportFormat::CytoscapeHtml) => {
                export_chunk_graph_cytoscape_html(&graph, &args.graph_out)?
            }
            (GraphLevel::Entity, GraphExportFormat::Dot) => {
                export_entity_graph_dot(&graph, &args.graph_out)?
            }
            (GraphLevel::Entity, GraphExportFormat::Json) => {
                export_entity_graph_json(&graph, &args.graph_out)?
            }
            (GraphLevel::Entity, GraphExportFormat::CytoscapeHtml) => {
                export_entity_graph_cytoscape_html(&graph, &args.graph_out)?
            }
        };
        println!(
            "Wrote graph export ({:?}, level={:?}) with {} pages to {}",
            format,
            args.graph_level,
            graph.pages.len(),
            written
        );
        return Ok(());
    }
    if args.export_ontology {
        let index = build_memory_index(
            &graph,
            &args.tier1_ner_provider,
            &args.spacy_model,
            &args.tier1_term_ranker,
            &args.chunk_strategy,
            args.chunk_lines,
            args.chunk_overlap,
            args.chunk_target_tokens,
            args.chunk_max_tokens,
            &args.lang,
            None,
        )?;
        let written = export_ontology_json(&index, &args.ontology_out, &args.path)?;
        println!(
            "Wrote ontology export with {} docs to {}",
            index.docs.len(),
            written
        );
        return Ok(());
    }

    // Explicit review requests run the project lint checks with the search
    // index prepared for review consumers.
    let cache_settings = CacheSettings {
        root_path: &args.path,
        ner_provider: &args.tier1_ner_provider,
        term_ranker: &args.tier1_term_ranker,
        spacy_model: &args.spacy_model,
        lang: &args.lang,
        chunk_strategy: &args.chunk_strategy,
        chunk_lines: args.chunk_lines,
        chunk_overlap: args.chunk_overlap,
        chunk_target_tokens: args.chunk_target_tokens,
        chunk_max_tokens: args.chunk_max_tokens,
    };
    let corpus_fingerprint = compute_corpus_fingerprint(
        &args.path,
        args.max_files,
        args.max_depth,
        args.max_total_bytes,
    );
    let lexical_dir = query_cache_lexical_dir(&cache_settings);
    let _review_index = if let Some(cached) =
        load_cached_query_index(&cache_settings, &corpus_fingerprint)
    {
        cached
    } else {
        let built = build_memory_index(
            &graph,
            &args.tier1_ner_provider,
            &args.spacy_model,
            &args.tier1_term_ranker,
            &args.chunk_strategy,
            args.chunk_lines,
            args.chunk_overlap,
            args.chunk_target_tokens,
            args.chunk_max_tokens,
            &args.lang,
            Some(&lexical_dir),
        )?;
        if let Err(err) = save_cached_query_index(&cache_settings, &corpus_fingerprint, &built) {
            tracing::warn!("unable to persist review search index: {}", err);
        }
        built
    };
    let mut report = Report::new();

    check_orphans(&graph, &mut report);
    check_cross_refs(&graph, &mut report, &cfg);

    report.print();
    Ok(())
}

/// CLI index diagnostics use the same MemoryService boundary as serving paths.
/// `--recapture-session`: rebuild one session's documents from its transcript
/// and, with `--recapture-apply`, swap them in for the stored ones.
#[cfg(any(
    feature = "claude-code",
    feature = "codex",
    feature = "agy",
    feature = "copilot-cli"
))]
fn run_recapture_session(args: &crate::cli::Args, session_id: &str) -> Result<()> {
    use crate::memory_api::transcript_capture::{
        rebuild_session_documents, replace_session_documents, CaptureRequest,
    };
    use anyhow::Context;
    let provider = match args.session_provider {
        crate::cli::SessionProvider::Claude => "claude",
        crate::cli::SessionProvider::Codex => "codex",
        crate::cli::SessionProvider::Agy => "agy",
        crate::cli::SessionProvider::Copilot => "copilot",
        _ => {
            anyhow::bail!("recapture supports the claude, codex, agy and copilot session providers")
        }
    };
    let root = std::fs::canonicalize(&args.path)?;
    let transcript = std::fs::canonicalize(
        args.recapture_transcript
            .as_deref()
            .context("--recapture-transcript is required")?,
    )?;
    let request = CaptureRequest {
        provider: provider.into(),
        document_type: "outcome".into(),
        input: serde_json::json!({
            "session_id": session_id,
            "transcript_path": transcript,
            "cwd": root,
            "hook_event_name": "Stop",
        }),
    };
    let started = Instant::now();
    let rebuilt = rebuild_session_documents(&root, &request)?;
    let bytes: usize = rebuilt.documents.iter().map(|d| d.content.len()).sum();
    let largest = rebuilt
        .documents
        .iter()
        .map(|d| d.content.len())
        .max()
        .unwrap_or(0);
    let groups: HashSet<_> = rebuilt
        .documents
        .iter()
        .filter_map(|d| d.group_id.as_deref())
        .collect();
    let encoded = serde_json::to_vec(&rebuilt.documents)?.len();
    let mut report = serde_json::json!({
        "provider": provider,
        "session_id": session_id,
        "transcript_bytes": std::fs::metadata(&transcript)?.len(),
        "batches": rebuilt.batches,
        "documents": rebuilt.documents.len(),
        "content_bytes": bytes,
        "largest_document_bytes": largest,
        "groups": groups.len(),
        "request_body_bytes": encoded,
        "rebuild_ms": started.elapsed().as_millis() as u64,
        "applied": false,
    });
    if args.recapture_apply {
        replace_session_documents(&root, &request, rebuilt.documents)?;
        report["applied"] = serde_json::Value::Bool(true);
    }
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

/// `membrick export pack` / `membrick import pack`: shareable memory
/// packs over the project's shared memory store. A session pack is the
/// shareable form of a recorded session, alongside `membrick session
/// promote/replay` for local recorded-session work.
fn run_pack_command(args: &crate::cli::Args) -> Result<()> {
    use crate::memory_pack::{
        default_export_output, export_pack, import_pack, with_project_store, PackExportFormat,
        PackExportOptions, PackScope,
    };
    let root = Path::new(&args.path);
    if let Some(pack_path) = args.import_pack.as_deref() {
        let report =
            with_project_store(root, |service| import_pack(service, Path::new(pack_path)))?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    let name = args.export_pack.as_deref().expect("checked by caller");
    anyhow::ensure!(
        args.pack_group.is_none() || args.pack_session.is_none(),
        "--group and --session are mutually exclusive pack scopes"
    );
    let scope = if let Some(session) = &args.pack_session {
        PackScope::Session(session.clone())
    } else if let Some(group) = &args.pack_group {
        PackScope::Group(group.clone())
    } else {
        PackScope::All
    };
    let mut options = PackExportOptions::new(name, scope);
    options.description = args.pack_description.clone().unwrap_or_default();
    options.author = args.pack_author.clone().unwrap_or_default();
    options.source = args.pack_source.clone().unwrap_or_default();
    options.license = args.pack_license.clone().unwrap_or_default();
    if let Some(version) = &args.pack_version {
        options.version = version.clone();
    }
    options.tags = args
        .pack_tags
        .as_deref()
        .map(|tags| {
            tags.split(',')
                .map(|tag| tag.trim().to_string())
                .filter(|tag| !tag.is_empty())
                .collect()
        })
        .unwrap_or_default();
    options.origin_provider = args.pack_provider.clone();
    options.overwrite = args.pack_overwrite;
    if let Some(format) = &args.pack_format {
        options.format = PackExportFormat::parse(format)?;
    }
    if let Some(org) = &args.pack_org {
        options.harbor_org = org.clone();
    }
    let output = args
        .pack_output
        .as_deref()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| default_export_output(root, name, options.format));
    let report = with_project_store(root, |service| export_pack(service, &options, &output))?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn inspect_index_store(index_path: &Path, view: IndexInspectView) -> Result<()> {
    if !index_path.exists() {
        anyhow::bail!("index path does not exist: {}", index_path.display());
    }
    let records = read_persisted_records_read_only(index_path)?;
    let manifest_path = index_path.join("segments.json");
    let manifest = manifest_path
        .is_file()
        .then(|| std::fs::read(&manifest_path))
        .transpose()?
        .map(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes))
        .transpose()?;
    let inspection = serde_json::json!({
        "source_document_count": records.len(),
        "record_count": records.len(),
        "durable_generation": manifest.as_ref().and_then(|value| value["generation"].as_u64()),
        "segment_manifest": manifest,
    });
    let payload = match view {
        IndexInspectView::Summary => serde_json::json!({
            "index_path": index_path,
            "index_store": inspection,
            "read_only": true,
        }),
        IndexInspectView::SourceDocuments => serde_json::json!({
            "index_path": index_path,
            "source_documents": records.iter().map(crate::pipeline::source_document_from_record).collect::<Vec<_>>(),
            "read_only": true,
        }),
        IndexInspectView::Records => serde_json::json!({
            "index_path": index_path,
            "records": records,
            "read_only": true,
        }),
        IndexInspectView::Segments => serde_json::json!({
            "index_path": index_path,
            "segment_manifest": manifest,
            "read_only": true,
        }),
    };
    println!("{}", serde_json::to_string_pretty(&payload)?);
    Ok(())
}

/// Load checkpointed records without opening a writer or rebuilding lexical
/// indexes. Operational inspection intentionally reflects durable on-disk
/// state and may omit changes still pending in the resident's memory.
fn read_persisted_records_read_only(index_path: &Path) -> Result<Vec<crate::index::DocRecord>> {
    crate::pipeline::load_persisted_records(&index_path.join("semantic"))
}

fn show_project_status(project_root: &Path) -> Result<()> {
    let root = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let membrick_dir = root.join(".membrick");

    println!("Project: {}", root.display());
    println!(
        "Membrick data: {}",
        if membrick_dir.is_dir() {
            "present"
        } else {
            "not initialized"
        }
    );
    // The ad-hoc index/query path keeps its cache next to the corpus
    // (see engine::query_cache::query_cache_dir). Report it here so
    // `status` agrees with what `index` and `query` actually did,
    // instead of claiming a freshly indexed project has nothing.
    let query_cache_dir = root.join(".membrick-cache");
    if query_cache_dir.is_dir() {
        let cached_indexes = std::fs::read_dir(&query_cache_dir)
            .into_iter()
            .flatten()
            .filter_map(std::result::Result::ok)
            .filter(|entry| {
                entry.path().is_dir() && entry.file_name().to_string_lossy().ends_with(".tantivy")
            })
            .count();
        println!(
            "Query cache: {} ({} cached index(es))",
            query_cache_dir.display(),
            cached_indexes
        );
    }
    let mut index_paths = std::fs::read_dir(&membrick_dir)
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && path.join("metadata.json").is_file())
        .collect::<Vec<_>>();
    index_paths.sort();
    if index_paths.is_empty() {
        println!("Indexes: none found");
        return Ok(());
    }

    println!("Indexes: {}", index_paths.len());
    for index_path in index_paths {
        let records = read_persisted_records_read_only(&index_path)?;
        let manifest_path = index_path.join("segments.json");
        let segment_count = if manifest_path.is_file() {
            std::fs::read(&manifest_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|value| value["segments"].as_array().map(Vec::len))
                .unwrap_or_default()
        } else {
            0
        };
        let name = index_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("index");
        println!("\n{name} ({})", index_path.display());
        println!("  Checkpointed records: {}", records.len());
        println!("  Snapshot state: durable files (read-only)");
        if segment_count > 0 {
            println!("  Layout: segmented");
            println!("  Segments: {segment_count}");
        }
    }
    Ok(())
}
