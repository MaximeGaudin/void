mod execute;
mod hook_fs;
mod model;
mod placeholders;
mod runner;
mod suppress;

#[cfg(test)]
mod tests;

pub use execute::{execute_hook_public, HookExecOptions, HookExecResult, HOOK_ENV_VAR};
pub use hook_fs::{
    delete_hook, find_hook, hook_files, hooks_dir, hooks_dir_for, load_hooks, save_hook, slugify,
    update_hook_enabled,
};
pub use model::{
    validate_agent, ActiveWindow, Hook, HookLog, HookLogInsert, HookRunSummary, PromptConfig,
    Trigger, Weekday, DEFAULT_MAX_MESSAGE_AGE_SECS, DEFAULT_TIMEOUT_SECS, SUPPORTED_AGENTS,
};
pub use placeholders::expand_placeholders_public;
pub use runner::{AgentExecutor, Clock, HookExecutor, HookRunner, SystemClock};
pub use suppress::{without_hooks, without_hooks_sync};
