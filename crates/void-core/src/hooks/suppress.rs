//! Insert messages without firing `new_message` hooks.
//!
//! Connectors wrap history backfills and the storage of messages void sent
//! itself in [`without_hooks`] (async) or [`without_hooks_sync`], so only
//! messages that really just arrived wake an agent.

use std::future::Future;

tokio::task_local! {
    static SUPPRESSED: ();
}

/// Run `fut` with `new_message` hooks disabled for every message it stores.
pub async fn without_hooks<F: Future>(fut: F) -> F::Output {
    SUPPRESSED.scope((), fut).await
}

/// Run `f` with `new_message` hooks disabled for every message it stores.
pub fn without_hooks_sync<R>(f: impl FnOnce() -> R) -> R {
    SUPPRESSED.sync_scope((), f)
}

/// Whether the current task is inside [`without_hooks`] / [`without_hooks_sync`].
pub(crate) fn hooks_suppressed() -> bool {
    SUPPRESSED.try_with(|_| ()).is_ok()
}
