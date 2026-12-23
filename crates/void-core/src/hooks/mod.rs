mod agents;
mod container;
mod cron;
mod execute;
mod filter;
mod hook_fs;
mod journal;
mod log_queries;
mod model;
mod permissions;
mod placeholders;
mod runner;
mod runner_config;
mod suppress;

#[cfg(test)]
mod tests;

pub use agents::AgentKind;
pub use container::{remove_leftover_containers, CommandOutput, HookCommands};
pub use cron::{next_cron_fire, next_cron_fire_in};
pub use execute::{
    HookExecOptions, HookExecResult, HOOK_CONFIG_ENV_VAR, HOOK_CONTAINER_ENV_VAR, HOOK_ENV_VAR,
    HOOK_RUN_ENV_VAR, HOOK_STORE_ENV_VAR,
};
pub use filter::{MessageFilter, MessageMatcher, Rejection};
pub use hook_fs::{
    create_hook, delete_hook, find_hook, find_hook_file, hook_files, hooks_dir, hooks_dir_for,
    invalid_hook_files, load_hook_files, load_hooks, replace_hook, save_hook, slugify,
    update_hook_enabled,
};
pub use journal::{ActionCounts, ActionOutcome, HookAction, RunTrigger};
pub use log_queries::HookLogQuery;
pub(crate) use model::is_own_message;
pub use model::{
    validate_agent, ActiveWindow, Hook, HookLog, HookLogInsert, HookRunStart, HookRunSummary,
    PromptConfig, RunStatus, Trigger, Weekday, DEFAULT_MAX_MESSAGE_AGE_SECS, DEFAULT_TIMEOUT_SECS,
    SUPPORTED_AGENTS,
};
pub use permissions::{needs_own_name, HookPermissions, InvitationAnswer};
pub use placeholders::expand_placeholders;
pub use runner::{
    run_recorded, AgentExecutor, Clock, HookExecutor, HookRunner, SystemClock, TriggerKind,
};
pub use runner_config::{ContainerRunner, Runner};
pub use suppress::{without_hooks, without_hooks_sync};
