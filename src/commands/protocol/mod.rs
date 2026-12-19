pub mod adapters;
pub mod cleanup;
pub mod context;
pub mod executor;
pub mod exit_policy;
pub mod finish;
pub mod merge;
pub mod render;
pub mod resume;
pub mod review;
pub mod review_gate;
pub mod review_round;
pub mod review_select;
pub mod shell;

use std::io::IsTerminal;
use std::path::PathBuf;

use anyhow::Context;
use clap::Subcommand;

use super::doctor::OutputFormat;
use crate::config::Config;

/// Shared flags for all protocol subcommands.
#[derive(Debug, clap::Args)]
pub struct ProtocolArgs {
    /// Agent name (default: $AGENT or config defaultAgent)
    #[arg(long)]
    pub agent: Option<String>,
    /// Project name (default: from .edict.toml)
    #[arg(long)]
    pub project: Option<String>,
    /// Project root directory
    #[arg(long)]
    pub project_root: Option<PathBuf>,
    /// Output format
    #[arg(long, value_enum)]
    pub format: Option<OutputFormat>,
}

impl ProtocolArgs {
    /// Resolve the effective agent name from flag, env, or config.
    #[must_use]
    pub fn resolve_agent(&self, config: &crate::config::Config) -> String {
        if let Some(ref agent) = self.agent {
            return agent.clone();
        }
        if let Ok(agent) = std::env::var("AGENT") {
            return agent;
        }
        if let Ok(agent) = std::env::var("RITE_AGENT") {
            return agent;
        }
        config.default_agent()
    }

    /// Resolve the effective project name from flag or config.
    #[must_use]
    pub fn resolve_project(&self, config: &crate::config::Config) -> String {
        if let Some(ref project) = self.project {
            return project.clone();
        }
        config.project.name.clone()
    }

    /// Resolve the effective output format from flag or TTY detection.
    #[must_use]
    pub fn resolve_format(&self) -> OutputFormat {
        self.format.unwrap_or_else(|| {
            if std::io::stdout().is_terminal() {
                OutputFormat::Pretty
            } else {
                OutputFormat::Text
            }
        })
    }
}

#[derive(Debug, Subcommand)]
pub enum ProtocolCommand {
    /// Check state and output commands to start working on a bone
    Start {
        /// Bone ID to start working on
        bone_id: String,
        /// Omit rite send announcement (for dispatched workers)
        #[arg(long)]
        dispatched: bool,
        /// Execute the steps immediately instead of outputting guidance
        #[arg(long)]
        execute: bool,
        #[command(flatten)]
        args: ProtocolArgs,
    },
    /// Check state and output commands to finish a bone
    Finish {
        /// Bone ID to finish
        bone_id: String,
        /// Omit maw ws merge step (for dispatched workers whose lead handles merge)
        #[arg(long)]
        no_merge: bool,
        /// Output finish commands even without review approval
        #[arg(long)]
        force: bool,
        /// Execute finish commands directly instead of outputting them
        #[arg(long)]
        execute: bool,
        #[command(flatten)]
        args: ProtocolArgs,
    },
    /// Check state and output commands to request review
    Review {
        /// Bone ID to review
        bone_id: String,
        /// Override reviewer list (comma-separated)
        #[arg(long)]
        reviewers: Option<String>,
        /// Reference an existing review ID (skip creation)
        #[arg(long)]
        review_id: Option<String>,
        /// Execute the review commands instead of just outputting them
        #[arg(long)]
        execute: bool,
        #[command(flatten)]
        args: ProtocolArgs,
    },
    /// Report which round a security review is in and the commit its reviewer last voted on
    ///
    /// Uses Seal rounds (legacy fallback: event log). `round` is the reviewer's votes so far plus one;
    /// `prev_target` is the base of the delta a re-review checks. Used by
    /// .agents/edict/security-review.md's Launch contract.
    ReviewRound {
        /// Review ID (cr-...)
        review_id: String,
        /// Workspace that holds the review
        #[arg(long)]
        workspace: String,
        /// Reviewer whose votes count (default: <project>-security)
        #[arg(long)]
        reviewer: Option<String>,
        /// Check Seal's focused verification scope against this HEAD before launch.
        #[arg(long)]
        verify_head: Option<String>,
        #[command(flatten)]
        args: ProtocolArgs,
    },
    /// Check for held resources and output cleanup commands
    Cleanup {
        /// Execute cleanup steps instead of outputting them
        #[arg(long)]
        execute: bool,
        #[command(flatten)]
        args: ProtocolArgs,
    },
    /// Check for in-progress work from a previous session
    Resume {
        #[command(flatten)]
        args: ProtocolArgs,
    },
    /// Check preconditions and output commands to merge a worker's completed workspace
    Merge {
        /// Workspace name to merge
        workspace: String,
        /// Commit message for the merge (e.g. "feat: add login flow"). Use conventional commit
        /// prefix: feat:, fix:, chore:, etc. Required; opens $EDITOR on TTY if omitted.
        #[arg(long, short = 'm')]
        message: Option<String>,
        /// Merge even if bone is not closed or review is not approved
        #[arg(long)]
        force: bool,
        /// Execute merge commands directly instead of outputting them
        #[arg(long)]
        execute: bool,
        #[command(flatten)]
        args: ProtocolArgs,
    },
}

impl ProtocolCommand {
    /// Dispatch the protocol subcommand to its handler.
    ///
    /// # Errors
    ///
    /// Returns an error if config loading, state collection, or the underlying
    /// subcommand handler fails.
    pub fn execute(&self) -> anyhow::Result<()> {
        match self {
            Self::Start {
                bone_id,
                dispatched,
                execute,
                args,
            } => Self::execute_start(bone_id, *dispatched, *execute, args),
            Self::Finish {
                bone_id,
                no_merge,
                force,
                execute,
                args,
            } => Self::execute_finish(bone_id, *no_merge, *force, *execute, args),
            Self::Review {
                bone_id,
                reviewers,
                review_id,
                execute,
                args,
            } => Self::execute_review(
                bone_id,
                reviewers.as_deref(),
                review_id.as_deref(),
                *execute,
                args,
            ),
            Self::ReviewRound {
                review_id,
                workspace,
                reviewer,
                verify_head,
                args,
            } => Self::execute_review_round(
                review_id,
                workspace,
                reviewer.as_deref(),
                verify_head.as_deref(),
                args,
            ),
            Self::Cleanup { execute, args } => Self::execute_cleanup(*execute, args),
            Self::Merge {
                workspace,
                message,
                force,
                execute,
                args,
            } => Self::execute_merge(workspace, message.as_deref(), *force, *execute, args),
            Self::Resume { args } => Self::execute_resume(args),
        }
    }

    /// Determine the project root from args or the current directory.
    fn resolve_project_root(args: &ProtocolArgs) -> anyhow::Result<PathBuf> {
        args.project_root.clone().map_or_else(
            || std::env::current_dir().context("could not determine current directory"),
            Ok,
        )
    }

    /// Handle the `Finish` subcommand.
    fn execute_finish(
        bone_id: &str,
        no_merge: bool,
        force: bool,
        execute: bool,
        args: &ProtocolArgs,
    ) -> anyhow::Result<()> {
        let project_root = Self::resolve_project_root(args)?;
        let (config_path, _) = crate::config::find_config_in_project(&project_root)?;
        let config = Config::load(&config_path)?;

        let project = args.resolve_project(&config);
        let agent = args.resolve_agent(&config);
        let format = args.resolve_format();
        let layout = crate::layout::Layout::detect(&project_root);

        finish::execute(&finish::ExecuteParams {
            bone_id,
            no_merge,
            force,
            execute,
            agent: &agent,
            project: &project,
            config: &config,
            format,
            layout,
        })
    }

    /// Handle the `Review` subcommand.
    fn execute_review(
        bone_id: &str,
        reviewers: Option<&str>,
        review_id: Option<&str>,
        execute: bool,
        args: &ProtocolArgs,
    ) -> anyhow::Result<()> {
        let project_root = Self::resolve_project_root(args)?;
        let (config_path, _) = crate::config::find_config_in_project(&project_root)?;
        let config = Config::load(&config_path)?;

        let agent = args.resolve_agent(&config);
        let project = args.resolve_project(&config);
        let format = args.resolve_format();
        let layout = crate::layout::Layout::detect(&project_root);

        review::execute(&review::ReviewParams {
            bone_id,
            reviewers_override: reviewers,
            review_id_flag: review_id,
            execute,
            agent: &agent,
            project: &project,
            config: &config,
            format,
            layout,
        })
    }

    /// Handle the `ReviewRound` subcommand.
    fn execute_review_round(
        review_id: &str,
        workspace: &str,
        reviewer: Option<&str>,
        verify_head: Option<&str>,
        args: &ProtocolArgs,
    ) -> anyhow::Result<()> {
        let project_root = Self::resolve_project_root(args)?;
        let (config_path, _) = crate::config::find_config_in_project(&project_root)?;
        let config = Config::load(&config_path)?;
        let project = args.resolve_project(&config);
        let reviewer =
            reviewer.map_or_else(|| shell::security_reviewer_name(&project), str::to_string);
        review_round::execute(
            review_id,
            workspace,
            &reviewer,
            verify_head,
            args.resolve_format(),
        )
    }

    /// Handle the `Cleanup` subcommand.
    fn execute_cleanup(execute: bool, args: &ProtocolArgs) -> anyhow::Result<()> {
        let project_root = Self::resolve_project_root(args)?;
        let (config_path, _) = crate::config::find_config_in_project(&project_root)?;
        let config = crate::config::Config::load(&config_path)?;

        let agent = args.resolve_agent(&config);
        let project = args.resolve_project(&config);
        let format = args.resolve_format();
        let layout = crate::layout::Layout::detect(&project_root);
        cleanup::execute(execute, &agent, &project, format, layout)
    }

    /// Handle the `Merge` subcommand.
    fn execute_merge(
        workspace: &str,
        message: Option<&str>,
        force: bool,
        execute: bool,
        args: &ProtocolArgs,
    ) -> anyhow::Result<()> {
        let project_root = Self::resolve_project_root(args)?;
        let (config_path, _) = crate::config::find_config_in_project(&project_root)?;
        let config = Config::load(&config_path)?;

        let project = args.resolve_project(&config);
        let agent = args.resolve_agent(&config);
        let format = args.resolve_format();
        let layout = crate::layout::Layout::detect(&project_root);

        let resolved_message = merge::resolve_message(message)?;

        merge::execute(
            workspace,
            &resolved_message,
            force,
            execute,
            &agent,
            &project,
            &config,
            format,
            layout,
        )
    }

    /// Handle the `Resume` subcommand.
    fn execute_resume(args: &ProtocolArgs) -> anyhow::Result<()> {
        let project_root = Self::resolve_project_root(args)?;
        let (config_path, _) = crate::config::find_config_in_project(&project_root)?;
        let config = crate::config::Config::load(&config_path)?;

        let agent = args.resolve_agent(&config);
        let project = args.resolve_project(&config);
        let format = args.resolve_format();
        let layout = crate::layout::Layout::detect(&project_root);
        resume::execute(&agent, &project, &config, format, layout)
    }

    /// Execute the `edict protocol start <bone-id>` command.
    ///
    /// Analyzes bone status and outputs shell commands to start work.
    /// All status outcomes (ready, blocked, resumable) exit 0 with status in stdout.
    /// Operational failures (config missing, tool unavailable) exit 1 via `ProtocolExitError`.
    ///
    /// If `execute` is true and status is Ready, runs the steps directly via the executor.
    fn execute_start(
        bone_id: &str,
        dispatched: bool,
        execute: bool,
        args: &ProtocolArgs,
    ) -> anyhow::Result<()> {
        // Determine project root and load config
        let project_root = match args.project_root.clone() {
            Some(p) => p,
            None => std::env::current_dir().context("could not determine current directory")?,
        };

        let config = match crate::config::find_config_in_project(&project_root) {
            Ok((config_path, _)) => Config::load(&config_path)?,
            Err(_) => {
                return Err(exit_policy::ProtocolExitError::operational(
                    "start",
                    format!(
                        "no .edict.toml or .botbox.toml found in {} or {}/ws/default",
                        project_root.display(),
                        project_root.display()
                    ),
                )
                .into_exit_error()
                .into());
            }
        };

        let project = args.resolve_project(&config);
        let agent = args.resolve_agent(&config);
        let format = args.resolve_format();
        let layout = crate::layout::Layout::detect(&project_root);

        // Collect state from rite and maw
        let ctx = context::ProtocolContext::collect(&project, &agent)?;

        // Check if bone exists and get its status
        let Ok(bone_info) = ctx.bone_status(bone_id) else {
            let mut guidance = render::ProtocolGuidance::new("start");
            guidance.set_layout(layout);
            guidance.blocked(format!(
                "bone {bone_id} not found. Check the ID with: maw exec default -- bn show {bone_id}"
            ));
            return exit_policy::render_guidance(&guidance, format);
        };

        let mut guidance = render::ProtocolGuidance::new("start");
        guidance.set_layout(layout);
        guidance.bone = Some(render::BoneRef {
            id: bone_id.to_string(),
            title: bone_info.title.clone(),
        });

        // Status check: is bone done?
        if bone_info.state == "done" {
            guidance.blocked("bone is already done".to_string());
            return exit_policy::render_guidance(&guidance, format);
        }

        // Check for claim conflicts
        match ctx.check_bone_claim_conflict(bone_id) {
            Ok(Some(other_agent)) => {
                guidance.blocked(format!("bone already claimed by agent '{other_agent}'"));
                guidance.diagnostic(
                    "Check current claims with: rite claims list --format json".to_string(),
                );
                return exit_policy::render_guidance(&guidance, format);
            }
            Err(e) => {
                guidance.blocked(format!("failed to check claim conflict: {e}"));
                return exit_policy::render_guidance(&guidance, format);
            }
            Ok(None) => {
                // No conflict, proceed
            }
        }

        // Check if agent already holds a bone claim for this ID
        let held_workspace = ctx.workspace_for_bone(bone_id);

        if let Some(ws_name) = held_workspace {
            // RESUMABLE: agent already has this bone and workspace
            guidance.status = render::ProtocolStatus::Resumable;
            guidance.workspace = Some(ws_name.to_string());
            guidance.advise(format!(
                "Resume work in workspace {ws_name} with: edict protocol resume"
            ));
            return exit_policy::render_guidance(&guidance, format);
        }

        // READY: generate start commands
        guidance.status = render::ProtocolStatus::Ready;

        // Build command steps: claim, create workspace, announce
        let steps =
            Self::build_start_steps(bone_id, &bone_info.title, &agent, &project, dispatched);

        guidance.steps(steps);
        guidance.advise(
            "Stake bone claim first, then create workspace, stake workspace claim, update bone status, and announce on rite.".to_string()
        );

        // If --execute is set and status is Ready, execute the steps
        if execute && guidance.status == render::ProtocolStatus::Ready {
            let report = executor::execute_steps(&guidance.steps)
                .map_err(|e| anyhow::anyhow!("step execution failed: {e}"))?;

            let output = executor::render_report(&report, format);
            println!("{output}");

            // Return error if any step failed
            if !report.remaining.is_empty() || report.results.iter().any(|r| !r.success) {
                return Err(exit_policy::ProtocolExitError::operational(
                    "start",
                    "one or more steps failed during execution".to_string(),
                )
                .into_exit_error()
                .into());
            }

            Ok(())
        } else {
            // Otherwise, render guidance as usual
            exit_policy::render_guidance(&guidance, format)
        }
    }

    /// Build the ordered shell command steps for starting work on a bone.
    fn build_start_steps(
        bone_id: &str,
        bone_title: &str,
        agent: &str,
        project: &str,
        dispatched: bool,
    ) -> Vec<String> {
        let mut steps = Vec::new();

        // 1. Stake bone claim
        steps.push(shell::claims_stake_cmd(
            agent,
            &format!("bone://{project}/{bone_id}"),
            bone_id,
        ));

        // 2. Create workspace named after the bone
        steps.push(shell::ws_create_cmd(
            bone_id,
            bone_title,
            shell::WorkspaceSource::Main,
        ));

        // 3. Stake workspace claim
        steps.push(shell::claims_stake_cmd(
            agent,
            &format!("workspace://{project}/{bone_id}"),
            bone_id,
        ));

        // 5. Update bone status
        steps.push(shell::bn_do_cmd(bone_id));

        // 5. Comment bone with workspace info
        steps.push(shell::bn_comment_cmd(
            bone_id,
            &format!("Started in workspace {bone_id}"),
        ));

        // 7. Announce on rite (unless --dispatched)
        if !dispatched {
            steps.push(shell::rite_send_cmd(
                agent,
                project,
                &format!("{bone_id}: {bone_title}"),
                "task-claim",
            ));
        }

        steps
    }
}

#[cfg(test)]
mod agent_placeholder_tests {
    /// bn-25cq: protocol commands once printed `--agent agent` because the
    /// shell builders were passed the literal `"agent"` instead of the resolved
    /// agent name. Guard every protocol source file (outside its tests).
    #[test]
    fn protocol_sources_never_pass_the_literal_agent_placeholder() {
        let sources = [
            ("cleanup.rs", include_str!("cleanup.rs")),
            ("finish.rs", include_str!("finish.rs")),
            ("merge.rs", include_str!("merge.rs")),
            ("resume.rs", include_str!("resume.rs")),
            ("review.rs", include_str!("review.rs")),
            ("review_select.rs", include_str!("review_select.rs")),
            ("render.rs", include_str!("render.rs")),
            ("exit_policy.rs", include_str!("exit_policy.rs")),
        ];
        for (name, src) in sources {
            let code = src.split("#[cfg(test)]").next().unwrap_or(src);
            for (i, line) in code.lines().enumerate() {
                let t = line.trim();
                assert!(
                    t != "\"agent\","
                        && !t.contains("_cmd(\"agent\"")
                        && !t.contains("--agent agent"),
                    "{name}:{}: placeholder agent in protocol output: {t}",
                    i + 1
                );
            }
        }
    }
}
