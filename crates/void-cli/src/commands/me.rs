use tracing::debug;

use crate::service::reads;

pub fn run() -> anyhow::Result<()> {
    debug!("me");
    let db = crate::context::open_db()?;
    crate::output::emit_envelope(&reads::me(&db)?)
}
