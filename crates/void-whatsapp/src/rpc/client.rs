//! WhatsApp RPC client — used by CLI commands when the sync daemon is running.

use std::path::Path;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use void_core::mentions::{Member, MentionTarget};
use void_core::models::MessageContent;
use void_core::own_messages::{DeleteRequest, EditRequest, EditedMessage};
use void_core::reactions::{ReactionChange, ReactionRequest};
use void_core::read_state::ReadRequest;
use void_core::scheduled::{OpError, ScheduleOp, ScheduleReply};

use super::path::endpoint_path;
use super::protocol::{
    message_content_to_rpc, RpcContent, RpcDownloadParams, RpcEmailFields, RpcMethod, RpcRequest,
    RpcResponse, RpcResponseBody, RpcResult,
};

pub async fn send_message(
    store_path: &Path,
    connection_id: &str,
    to: &str,
    content: MessageContent,
) -> anyhow::Result<String> {
    let request = RpcRequest {
        connection_id: connection_id.to_string(),
        method: RpcMethod::Send {
            to: to.to_string(),
            content: message_content_to_rpc(&content),
        },
    };
    match call_content(store_path, request).await? {
        RpcResult::MessageId { message_id } => Ok(message_id),
        other => anyhow::bail!("unexpected RPC result for send: {other:?}"),
    }
}

pub async fn reply_message(
    store_path: &Path,
    connection_id: &str,
    message_id: &str,
    content: MessageContent,
    in_thread: bool,
) -> anyhow::Result<String> {
    let request = RpcRequest {
        connection_id: connection_id.to_string(),
        method: RpcMethod::Reply {
            message_id: message_id.to_string(),
            content: message_content_to_rpc(&content),
            in_thread,
        },
    };
    match call_content(store_path, request).await? {
        RpcResult::MessageId { message_id } => Ok(message_id),
        other => anyhow::bail!("unexpected RPC result for reply: {other:?}"),
    }
}

/// [`call`] for a message. A daemon hangs up on a content it does not know,
/// without sending anything.
async fn call_content(store_path: &Path, request: RpcRequest) -> anyhow::Result<RpcResult> {
    let several_files = matches!(
        &request.method,
        RpcMethod::Send {
            content: RpcContent::Files { .. },
            ..
        } | RpcMethod::Reply {
            content: RpcContent::Files { .. },
            ..
        }
    );
    call(store_path, request).await.map_err(|e| {
        let hung_up = e
            .downcast_ref::<serde_json::Error>()
            .is_some_and(serde_json::Error::is_eof);
        if several_files && hung_up {
            anyhow::anyhow!(
                "the sync daemon hung up without an answer. If it runs an older version of void, \
                 it cannot send several files in one message, and nothing was sent: restart it \
                 with `void sync restart`"
            )
        } else {
            e
        }
    })
}

/// Forward a stored message through the daemon's connection.
pub async fn forward_message(
    store_path: &Path,
    connection_id: &str,
    external_id: &str,
    conversation_external_id: &str,
    to: &str,
    options: void_core::connector::ForwardOptions<'_>,
) -> anyhow::Result<String> {
    let request = RpcRequest {
        connection_id: connection_id.to_string(),
        method: RpcMethod::Forward {
            external_id: external_id.to_string(),
            conversation_external_id: conversation_external_id.to_string(),
            to: to.to_string(),
            email: RpcEmailFields::from_forward_options(&options),
        },
    };
    match call(store_path, request).await? {
        RpcResult::MessageId { message_id } => Ok(message_id),
        other => anyhow::bail!("unexpected RPC result for forward: {other:?}"),
    }
}

/// Add or remove a reaction through the daemon's connection.
pub async fn react(
    store_path: &Path,
    connection_id: &str,
    request: ReactionRequest,
) -> anyhow::Result<Option<ReactionChange>> {
    let request = RpcRequest {
        connection_id: connection_id.to_string(),
        method: RpcMethod::React { request },
    };
    match call_recent(store_path, request, "send reactions").await? {
        RpcResult::Reacted { change } => Ok(change),
        other => anyhow::bail!("unexpected RPC result for react: {other:?}"),
    }
}

/// Mark as read, or as unread, through the daemon's connection. Returns a
/// warning to show.
pub async fn mark_read(
    store_path: &Path,
    connection_id: &str,
    request: ReadRequest,
    unread: bool,
) -> anyhow::Result<Option<String>> {
    let request = RpcRequest {
        connection_id: connection_id.to_string(),
        method: RpcMethod::MarkRead { request, unread },
    };
    match call_recent(store_path, request, "mark messages as read").await? {
        RpcResult::Marked { warning } => Ok(warning),
        other => anyhow::bail!("unexpected RPC result for a read mark: {other:?}"),
    }
}

/// Send or reply through the daemon's connection, notifying `mentions`.
pub async fn send_mentioning(
    store_path: &Path,
    connection_id: &str,
    target: MentionTarget,
    content: RpcContent,
    mentions: Vec<String>,
) -> anyhow::Result<String> {
    let request = RpcRequest {
        connection_id: connection_id.to_string(),
        method: RpcMethod::SendMentioning {
            target,
            content,
            mentions,
        },
    };
    match call_recent(store_path, request, "send mentions").await? {
        RpcResult::MessageId { message_id } => Ok(message_id),
        other => anyhow::bail!("unexpected RPC result for a send with mentions: {other:?}"),
    }
}

/// Who is in a conversation, asked through the daemon's connection.
pub async fn members(
    store_path: &Path,
    connection_id: &str,
    conversation_external_id: &str,
) -> anyhow::Result<Vec<Member>> {
    let request = RpcRequest {
        connection_id: connection_id.to_string(),
        method: RpcMethod::Members {
            conversation_external_id: conversation_external_id.to_string(),
        },
    };
    match call_recent(store_path, request, "list members").await? {
        RpcResult::Members { members } => Ok(members),
        other => anyhow::bail!("unexpected RPC result for members: {other:?}"),
    }
}

/// Edit a message the user sent through the daemon's connection.
pub async fn edit(
    store_path: &Path,
    connection_id: &str,
    request: EditRequest,
) -> anyhow::Result<EditedMessage> {
    let request = RpcRequest {
        connection_id: connection_id.to_string(),
        method: RpcMethod::Edit { request },
    };
    match call_recent(store_path, request, "edit messages").await? {
        RpcResult::Edited { edited } => Ok(edited),
        other => anyhow::bail!("unexpected RPC result for edit: {other:?}"),
    }
}

/// Delete a message the user sent through the daemon's connection.
pub async fn delete(
    store_path: &Path,
    connection_id: &str,
    request: DeleteRequest,
) -> anyhow::Result<()> {
    let request = RpcRequest {
        connection_id: connection_id.to_string(),
        method: RpcMethod::Delete { request },
    };
    match call_recent(store_path, request, "delete messages").await? {
        RpcResult::Deleted => Ok(()),
        other => anyhow::bail!("unexpected RPC result for delete: {other:?}"),
    }
}

/// Have the daemon send a scheduled message of its store now. How it went is in
/// the store, unless the service held it back.
pub async fn send_scheduled(
    store_path: &Path,
    connection_id: &str,
    id: &str,
) -> anyhow::Result<Option<OpError>> {
    let request = RpcRequest {
        connection_id: connection_id.to_string(),
        method: RpcMethod::SendScheduled { id: id.to_string() },
    };
    match call_recent(store_path, request, "send scheduled messages").await? {
        RpcResult::ScheduledTried { held } => Ok(held),
        other => anyhow::bail!("unexpected RPC result for a scheduled message: {other:?}"),
    }
}

/// [`void_core::connector::Connector::scheduling`] on the daemon's connection.
pub async fn scheduling(
    store_path: &Path,
    connection_id: &str,
    op: ScheduleOp,
) -> anyhow::Result<Result<ScheduleReply, OpError>> {
    let request = RpcRequest {
        connection_id: connection_id.to_string(),
        method: RpcMethod::Scheduling { op },
    };
    match call_recent(store_path, request, "schedule messages").await? {
        RpcResult::Scheduling { result } => Ok(result),
        other => anyhow::bail!("unexpected RPC result for a scheduled message: {other:?}"),
    }
}

/// [`call`] with a method that daemons of an earlier version do not know: they
/// hang up on it. `what` completes "the sync daemon cannot".
async fn call_recent(
    store_path: &Path,
    request: RpcRequest,
    what: &str,
) -> anyhow::Result<RpcResult> {
    call(store_path, request).await.map_err(|e| {
        let hung_up = e
            .downcast_ref::<serde_json::Error>()
            .is_some_and(serde_json::Error::is_eof);
        if !hung_up {
            return e;
        }
        anyhow::anyhow!(
            "the sync daemon cannot {what}: it runs an older version of void. \
             Restart it with `void sync restart`."
        )
    })
}

pub async fn download_media(
    store_path: &Path,
    connection_id: &str,
    params: RpcDownloadParams,
) -> anyhow::Result<Vec<u8>> {
    let request = RpcRequest {
        connection_id: connection_id.to_string(),
        method: RpcMethod::DownloadMedia { params },
    };
    match call(store_path, request).await? {
        RpcResult::MediaBytes { data_base64 } => STANDARD
            .decode(data_base64)
            .map_err(|e| anyhow::anyhow!("invalid base64 in RPC media response: {e}")),
        other => anyhow::bail!("unexpected RPC result for download: {other:?}"),
    }
}

/// Longest the daemon may take to answer: its own worst case for a send (the
/// capped media transfer, then the stanza write and the delivery barrier)
/// plus a margin. Past it the daemon is considered stuck.
pub(crate) const RPC_DEADLINE: std::time::Duration =
    std::time::Duration::from_secs(crate::connector::MAX_TRANSFER_TIMEOUT.as_secs() + 2 * 60);

/// Have the daemon download media straight into `out`, streaming, instead
/// of sending it back base64-encoded. `out` is made absolute against the
/// caller's working directory. Returns the number of bytes written.
pub async fn download_media_to_file(
    store_path: &Path,
    connection_id: &str,
    params: RpcDownloadParams,
    out: &Path,
) -> anyhow::Result<u64> {
    let out = std::path::absolute(out)?;
    let request = RpcRequest {
        connection_id: connection_id.to_string(),
        method: RpcMethod::DownloadMediaToFile {
            params,
            path: out.to_string_lossy().into_owned(),
        },
    };
    match call(store_path, request).await? {
        RpcResult::FileWritten { bytes, .. } => Ok(bytes),
        other => anyhow::bail!("unexpected RPC result for download: {other:?}"),
    }
}

/// Longest the daemon may take to download a message: Telegram files are up to
/// 4 GB, and its connector gives up after half an hour.
const DOWNLOAD_DEADLINE: std::time::Duration = std::time::Duration::from_secs(32 * 60);

/// The media of a stored message, through the daemon's connection.
pub async fn download_message(
    store_path: &Path,
    connection_id: &str,
    external_id: &str,
    conversation_external_id: &str,
) -> anyhow::Result<Vec<u8>> {
    let ids = (external_id, conversation_external_id);
    match call_download(store_path, connection_id, ids, None).await? {
        RpcResult::MediaBytes { data_base64 } => STANDARD
            .decode(data_base64)
            .map_err(|e| anyhow::anyhow!("invalid base64 in RPC media response: {e}")),
        other => anyhow::bail!("unexpected RPC result for download: {other:?}"),
    }
}

/// Same, written by the daemon to `out`. Returns the number of bytes.
pub async fn download_message_to_file(
    store_path: &Path,
    connection_id: &str,
    external_id: &str,
    conversation_external_id: &str,
    out: &Path,
) -> anyhow::Result<u64> {
    let ids = (external_id, conversation_external_id);
    let out = std::path::absolute(out)?;
    match call_download(store_path, connection_id, ids, Some(&out)).await? {
        RpcResult::FileWritten { bytes, .. } => Ok(bytes),
        other => anyhow::bail!("unexpected RPC result for download: {other:?}"),
    }
}

async fn call_download(
    store_path: &Path,
    connection_id: &str,
    (external_id, conversation_external_id): (&str, &str),
    out: Option<&Path>,
) -> anyhow::Result<RpcResult> {
    let request = RpcRequest {
        connection_id: connection_id.to_string(),
        method: RpcMethod::DownloadMessage {
            external_id: external_id.to_string(),
            conversation_external_id: conversation_external_id.to_string(),
            path: out.map(|p| p.to_string_lossy().into_owned()),
        },
    };
    let answer = call_with_deadline(store_path, request, DOWNLOAD_DEADLINE).await;
    answer.map_err(|e| {
        // A daemon hangs up on a method it does not know.
        let hung_up = e
            .downcast_ref::<serde_json::Error>()
            .is_some_and(serde_json::Error::is_eof);
        if hung_up {
            anyhow::anyhow!(
                "the sync daemon cannot download this file: it runs an older version of void. \
                 Restart it with `void sync restart`."
            )
        } else {
            e
        }
    })
}

async fn call(store_path: &Path, request: RpcRequest) -> anyhow::Result<RpcResult> {
    call_with_deadline(store_path, request, RPC_DEADLINE).await
}

pub(crate) async fn call_with_deadline(
    store_path: &Path,
    request: RpcRequest,
    deadline: std::time::Duration,
) -> anyhow::Result<RpcResult> {
    let response = tokio::time::timeout(deadline, transport_round_trip(store_path, request))
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "the sync daemon did not answer within {}s. \
                 Delivery is unknown; check `void sync status` and the daemon log.",
                deadline.as_secs()
            )
        })??;
    match response.body {
        RpcResponseBody::Ok { result } => Ok(result),
        RpcResponseBody::Error { error } => anyhow::bail!("{error}"),
    }
}

#[cfg(unix)]
pub(crate) async fn transport_round_trip(
    store_path: &Path,
    request: RpcRequest,
) -> anyhow::Result<RpcResponse> {
    use tokio::net::UnixStream;
    let path = endpoint_path(store_path);
    if path.exists() && !super::path::endpoint_owned_by_us(&path) {
        anyhow::bail!(
            "refusing to use the WhatsApp RPC socket at {}: it is not owned by this user",
            path.display()
        );
    }
    let mut stream = UnixStream::connect(&path).await.map_err(|e| {
        anyhow::anyhow!(
            "failed to connect to WhatsApp RPC socket at {}: {e}",
            path.display()
        )
    })?;
    stream.write_all(request.encode_line()?.as_bytes()).await?;
    stream.shutdown().await.ok();
    let mut buf = String::new();
    stream.read_to_string(&mut buf).await?;
    RpcResponse::decode_line(&buf)
}

#[cfg(windows)]
pub(crate) async fn transport_round_trip(
    store_path: &Path,
    request: RpcRequest,
) -> anyhow::Result<RpcResponse> {
    use tokio::net::windows::named_pipe::ClientOptions;
    let pipe = endpoint_path(store_path);
    let mut client = ClientOptions::new()
        .open(&pipe)
        .map_err(|e| anyhow::anyhow!("failed to connect to WhatsApp RPC pipe at {pipe}: {e}"))?;
    client.write_all(request.encode_line()?.as_bytes()).await?;
    client.flush().await?;
    let mut buf = String::new();
    client.read_to_string(&mut buf).await?;
    RpcResponse::decode_line(&buf)
}
