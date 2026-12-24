//! IPC for WhatsApp send/reply/download through the sync daemon connection.

mod client;
mod path;
mod protocol;
mod server;

#[cfg(test)]
mod tests;

pub use client::{
    delete, download_media, download_media_to_file, download_message, download_message_to_file,
    edit, forward_message, mark_read, members, react, reply_message, scheduling, send_mentioning,
    send_message, send_scheduled,
};
pub use protocol::{
    check_rpc_content, message_content_to_rpc, rpc_to_message_content, RpcContent,
    RpcDownloadParams, RpcEmailFields, RpcMethod, RpcRequest, RpcResponse, RpcResult,
};
pub use server::Server;
