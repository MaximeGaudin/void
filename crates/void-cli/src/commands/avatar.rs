//! `void avatar <reference>`: save a profile picture kept in the store.

use clap::Args;
use void_core::db::AVATAR_SCHEME;

#[derive(Debug, Args)]
pub struct AvatarArgs {
    /// `sender_avatar_url` of a message or `metadata.avatar_url` of a
    /// conversation, when it starts with `void-avatar:`
    pub reference: String,
    /// Output file (`-` for stdout)
    #[arg(long)]
    pub out: String,
}

pub fn run(args: &AvatarArgs) -> anyhow::Result<()> {
    if args.reference.starts_with("https://") {
        anyhow::bail!("this avatar is a link: open it directly");
    }
    if !args.reference.starts_with(AVATAR_SCHEME) {
        anyhow::bail!("not an avatar reference (expected `{AVATAR_SCHEME}...`)");
    }
    let data = crate::context::open_db()?
        .get_avatar(&args.reference)?
        .ok_or_else(|| anyhow::anyhow!("no such avatar in the store"))?;
    super::write_download(&args.out, &data)?;
    crate::output::emit_download(&args.out, data.len())
}
