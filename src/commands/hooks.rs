use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Subcommand;
use serde_json::json;

use crate::effects::Effects;
use crate::error::ExitError;
use crate::hooks::HookRegistry;

pub const PI_EDICT_HOOKS_EXTENSION: &str = include_str!("../templates/extensions/edict-hooks.ts");

#[derive(Debug, Subcommand)]
pub enum HooksCommand {
    /// Install/update global agent hooks in ~/.claude/settings.json
    Install {
        #[arg(long, hide = true)]
        project_root: Option<PathBuf>,
        #[arg(long, hide = true)]
        allow_live_hooks: bool,
    },
    /// Remove global agent hooks from ~/.claude/settings.json
    Uninstall,
    /// Audit hook registrations and report issues
    Audit {
        /// Project root directory
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Output format
        #[arg(long, value_enum, default_value_t = super::doctor::OutputFormat::Pretty)]
        format: super::doctor::OutputFormat,
    },
    /// Run a hook directly (called by Claude Code / Pi hooks infrastructure)
    Run {
        /// Hook name (session-start, post-tool-call, session-end)
        hook_name: String,
        /// Project root directory (deprecated, ignored — hooks auto-detect context)
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Release claims (for Pi session shutdown)
        #[arg(long)]
        release: bool,
    },
}

impl HooksCommand {
    /// Dispatch and run the selected hooks subcommand.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the underlying install/uninstall/audit/run operation fails.
    pub fn execute(&self) -> anyhow::Result<()> {
        match self {
            Self::Install { .. } => install_hooks(),
            Self::Uninstall => uninstall_hooks(),
            Self::Audit {
                project_root,
                format,
            } => audit_hooks(project_root.as_deref(), *format),
            Self::Run {
                hook_name, release, ..
            } => run_hook(hook_name, *release),
        }
    }
}

/// Install global agent hooks into ~/.claude/settings.json (and Pi extensions).
fn install_hooks() -> Result<()> {
    install_global_hooks(&Effects::apply())?;

    println!("Hooks installed successfully");
    Ok(())
}

/// Install the global (per-user, not per-project) agent hooks.
///
/// These are the Claude Code hooks in `~/.claude/settings.json` and the Pi
/// extension. Every write goes through `fx`, so `edict init --dry-run` plans
/// them instead.
///
/// # Errors
///
/// Returns `Err` if the home directory is unknown or a write fails.
pub fn install_global_hooks(fx: &Effects) -> Result<()> {
    let home = dirs::home_dir().context("could not determine home directory")?;
    let settings_path = home.join(".claude/settings.json");
    install_global_claude_hooks(fx, &settings_path)?;
    fx.report(format!(
        "Installed global hooks in {}",
        settings_path.display()
    ));

    let pi_ext_path = home.join(".pi/agent/extensions/edict-hooks.ts");
    install_pi_extension(fx, &pi_ext_path)?;
    fx.report(format!(
        "Installed Pi extension at {}",
        pi_ext_path.display()
    ));
    Ok(())
}

/// Remove global agent hooks from ~/.claude/settings.json and Pi extensions.
fn uninstall_hooks() -> Result<()> {
    let home = dirs::home_dir().context("could not determine home directory")?;

    // Remove from ~/.claude/settings.json
    let settings_path = home.join(".claude/settings.json");
    if settings_path.exists() {
        let content = fs::read_to_string(&settings_path)
            .with_context(|| format!("reading {}", settings_path.display()))?;
        let mut settings: serde_json::Value =
            serde_json::from_str(&content).unwrap_or_else(|_| json!({}));

        if let Some(hooks) = settings.get_mut("hooks").and_then(|h| h.as_object_mut()) {
            for (_event, entries) in hooks.iter_mut() {
                if let Some(arr) = entries.as_array_mut() {
                    arr.retain(|entry| !is_botbox_hook_entry(entry));
                }
            }
            // Remove empty event arrays
            hooks.retain(|_, v| v.as_array().is_none_or(|a| !a.is_empty()));
        }

        // Remove hooks key entirely if empty
        if settings
            .get("hooks")
            .and_then(|h| h.as_object())
            .is_some_and(serde_json::Map::is_empty)
        {
            settings
                .as_object_mut()
                .expect("settings is a JSON object")
                .remove("hooks");
        }

        fs::write(&settings_path, serde_json::to_string_pretty(&settings)?)?;
        println!("Removed botbox hooks from {}", settings_path.display());
    }

    // Remove Pi extension
    let pi_ext_path = home.join(".pi/agent/extensions/edict-hooks.ts");
    if pi_ext_path.exists() {
        fs::remove_file(&pi_ext_path)?;
        println!("Removed {}", pi_ext_path.display());
    }

    println!("Hooks uninstalled successfully");
    Ok(())
}

fn audit_hooks(_project_root: Option<&Path>, format: super::doctor::OutputFormat) -> Result<()> {
    let home = dirs::home_dir().context("could not determine home directory")?;
    let mut issues = Vec::new();

    // Check global settings.json
    let settings_path = home.join(".claude/settings.json");
    if settings_path.exists() {
        let content = fs::read_to_string(&settings_path)
            .with_context(|| format!("reading {}", settings_path.display()))?;
        let settings: serde_json::Value = serde_json::from_str(&content)
            .with_context(|| format!("parsing {}", settings_path.display()))?;

        for hook_entry in &HookRegistry::all() {
            let found = hook_entry.events.iter().any(|event| {
                settings["hooks"][event.as_str()]
                    .as_array()
                    .is_some_and(|arr| {
                        arr.iter().any(|entry| {
                            entry["hooks"].as_array().is_some_and(|hooks| {
                                hooks
                                    .iter()
                                    .any(|h| is_botbox_hook_command(h, hook_entry.name))
                            })
                        })
                    })
            });

            if !found {
                issues.push(format!(
                    "Hook '{}' not registered in ~/.claude/settings.json",
                    hook_entry.name
                ));
            }
        }
    } else {
        issues.push("Missing ~/.claude/settings.json".to_string());
    }

    match format {
        super::doctor::OutputFormat::Json => {
            let result = json!({
                "issues": issues,
                "status": if issues.is_empty() { "ok" } else { "issues_found" }
            });
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        super::doctor::OutputFormat::Pretty | super::doctor::OutputFormat::Text => {
            if issues.is_empty() {
                println!("✓ All hooks configured correctly");
            } else {
                eprintln!("Hook audit found {} issue(s):", issues.len());
                for issue in &issues {
                    eprintln!("  - {issue}");
                }
                return Err(ExitError::AuditFailed.into());
            }
        }
    }

    Ok(())
}

fn run_hook(hook_name: &str, release: bool) -> Result<()> {
    // Read stdin with a size limit for defense-in-depth. A PostToolUse
    // payload carries the tool's response and can run to hundreds of KB; a
    // truncated payload has no session id and would leave occupancy unrenewed.
    let stdin_input = {
        use std::io::Read;
        let mut buf = String::new();
        let mut handle = std::io::stdin().take(4 * 1024 * 1024);
        handle.read_to_string(&mut buf).ok();
        if buf.is_empty() { None } else { Some(buf) }
    };

    match hook_name {
        // "init-agent" | "check-jj" are backwards-compat aliases for "session-start"
        "session-start" | "init-agent" | "check-jj" => {
            crate::hooks::run_session_start(stdin_input.as_deref());
            Ok(())
        }
        // "check-rite-inbox" is a backwards-compat alias for "post-tool-call"
        "post-tool-call" | "check-rite-inbox" => {
            crate::hooks::run_post_tool_call(stdin_input.as_deref())
        }
        "session-end" => {
            crate::hooks::run_session_end(stdin_input.as_deref());
            Ok(())
        }
        "claim-agent" => {
            if release {
                crate::hooks::run_session_end(stdin_input.as_deref());
            } else {
                // claim-agent on SessionStart/PostToolUse — handled by session-start/post-tool-call
                crate::hooks::run_session_start(stdin_input.as_deref());
            }
            Ok(())
        }
        _ => Err(ExitError::Config(format!("unknown hook: {hook_name}")).into()),
    }
}

/// Install global Claude Code hooks into ~/.claude/settings.json
fn install_global_claude_hooks(fx: &Effects, settings_path: &Path) -> Result<()> {
    let hooks = HookRegistry::all();

    let mut hooks_config: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
    for hook_entry in &hooks {
        for event in hook_entry.events {
            let entry = json!({
                "matcher": "",
                "hooks": [{
                    "type": "command",
                    "command": format!("edict hooks run {}", hook_entry.name)
                }]
            });
            hooks_config
                .entry(event.as_str().to_string())
                .or_default()
                .push(entry);
        }
    }

    // Load existing settings or create new
    let mut settings = if fx.exists(settings_path) {
        let content = fx
            .read_to_string(settings_path)
            .with_context(|| format!("reading {}", settings_path.display()))?;
        serde_json::from_str::<serde_json::Value>(&content).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };

    // Merge: preserve non-botbox hooks, replace botbox hooks
    let existing_hooks = settings.get("hooks").cloned().unwrap_or_else(|| json!({}));
    let mut merged_hooks = existing_hooks.as_object().cloned().unwrap_or_default();

    for (event, new_entries) in &hooks_config {
        let existing_entries: Vec<serde_json::Value> = merged_hooks
            .get(event)
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter(|entry| !is_botbox_hook_entry(entry))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        let mut combined = existing_entries;
        combined.extend(new_entries.iter().cloned());
        merged_hooks.insert(event.clone(), serde_json::Value::Array(combined));
    }

    settings["hooks"] = serde_json::Value::Object(merged_hooks);

    if let Some(parent) = settings_path.parent() {
        fx.create_dir_all(parent)?;
    }

    fx.write(settings_path, serde_json::to_string_pretty(&settings)?)?;

    Ok(())
}

fn install_pi_extension(fx: &Effects, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fx.create_dir_all(parent)?;
    }
    fx.write(path, PI_EDICT_HOOKS_EXTENSION)
}

/// Check if a hook entry is edict-managed (current or legacy botbox)
fn is_botbox_hook_entry(entry: &serde_json::Value) -> bool {
    entry["hooks"].as_array().is_some_and(|hooks| {
        hooks.iter().any(|h| {
            let cmd = &h["command"];
            cmd.as_str().map_or_else(
                || {
                    cmd.as_array().is_some_and(|cmd_arr| {
                        cmd_arr.len() >= 3
                            && (cmd_arr[0].as_str() == Some("edict")
                                || cmd_arr[0].as_str() == Some("botbox"))
                            && cmd_arr[1].as_str() == Some("hooks")
                            && cmd_arr[2].as_str() == Some("run")
                    })
                },
                |cmd_str| {
                    cmd_str.contains("edict hooks run") || cmd_str.contains("botbox hooks run")
                },
            )
        })
    })
}

/// Check if a specific hook command matches a hook name (edict or legacy botbox)
fn is_botbox_hook_command(h: &serde_json::Value, name: &str) -> bool {
    let cmd = &h["command"];
    cmd.as_str().map_or_else(
        || {
            cmd.as_array().is_some_and(|cmd_arr| {
                cmd_arr.len() >= 4
                    && (cmd_arr[0].as_str() == Some("edict")
                        || cmd_arr[0].as_str() == Some("botbox"))
                    && cmd_arr[1].as_str() == Some("hooks")
                    && cmd_arr[2].as_str() == Some("run")
                    && cmd_arr[3].as_str() == Some(name)
            })
        },
        |cmd_str| cmd_str.contains(&format!("run {name}")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_botbox_hook_entry_detects_edict_string_command() {
        let entry = json!({
            "matcher": "",
            "hooks": [{"type": "command", "command": "edict hooks run session-start"}]
        });
        assert!(is_botbox_hook_entry(&entry));
    }

    #[test]
    fn is_botbox_hook_entry_detects_edict_array_command() {
        let entry = json!({
            "matcher": "",
            "hooks": [{"type": "command", "command": ["edict", "hooks", "run", "session-start"]}]
        });
        assert!(is_botbox_hook_entry(&entry));
    }

    #[test]
    fn is_botbox_hook_entry_detects_legacy_botbox_string_command() {
        let entry = json!({
            "matcher": "",
            "hooks": [{"type": "command", "command": "botbox hooks run session-start"}]
        });
        assert!(is_botbox_hook_entry(&entry));
    }

    #[test]
    fn is_botbox_hook_entry_detects_legacy_botbox_array_command() {
        let entry = json!({
            "matcher": "",
            "hooks": [{"type": "command", "command": ["botbox", "hooks", "run", "session-start"]}]
        });
        assert!(is_botbox_hook_entry(&entry));
    }

    #[test]
    fn is_botbox_hook_entry_preserves_non_botbox() {
        let entry = json!({
            "matcher": "",
            "hooks": [{"type": "command", "command": "my-custom-hook"}]
        });
        assert!(!is_botbox_hook_entry(&entry));
    }

    #[test]
    fn is_botbox_hook_entry_detects_old_format() {
        let entry = json!({
            "matcher": "",
            "hooks": [{"type": "command", "command": "botbox hooks run init-agent --project-root /tmp"}]
        });
        assert!(is_botbox_hook_entry(&entry));
    }
}
