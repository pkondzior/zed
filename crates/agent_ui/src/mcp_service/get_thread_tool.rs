use anyhow::{Result, anyhow};
use gpui::{AsyncApp, SharedString};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::conversation_view::{
    PendingElicitationInfo, ThreadConfigOptionInfo, ThreadPlanEntryInfo, ThreadTokenUsageInfo,
};
use crate::thread_metadata_store::{ThreadId, ThreadMetadataStore};

use super::{McpTool, McpToolContext, ensure_workspace_trusted, require_non_empty};

/// Inspect the current status and pending elicitations (questions) of an agent
/// thread in the current Zed workspace without waking closed threads or reading
/// conversation transcripts.
///
/// ### When to use
/// - Check whether a thread you started, forked, or messaged is `loading`,
///   `generating`, `idle`, `waiting_for_input`, `closed`, or in an error state.
/// - Inspect pending `elicitations` (structured questions) that can be answered
///   with `answer_thread`.
/// - Check `pending_permissions` to see if the thread is blocked waiting for
///   the human user to approve a tool call in Zed (tool permissions cannot be
///   approved via MCP).
/// - Pass `include_options: true` to discover the live configuration options
///   (model, mode, reasoning effort, speed, and any agent-specific options) and
///   their available values on an open thread before calling `update_thread`.
///
/// ### Target thread selection
/// Pass a `thread_id` (UUID) for a non-archived, local thread in the current
/// workspace (for example, one returned by `list_threads`, `create_thread`, or
/// `fork_thread`). Cross-workspace, archived, draft, and remote threads are not
/// accessible.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct GetThreadInput {
    /// Thread ID (UUID) to inspect, as returned by `list_threads`,
    /// `create_thread`, or `fork_thread`.
    thread_id: String,
    /// When true, include the thread's live configuration options and their
    /// available choices. Omitted by default to keep status polling compact.
    /// Only populated when the thread is open and connected.
    #[serde(default)]
    include_options: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct GetThreadOutput {
    thread_id: ThreadId,
    title: SharedString,
    agent_id: SharedString,
    is_current: bool,
    updated_at: String,
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    queued_messages: usize,
    pending_permissions: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<Vec<ThreadPlanEntryInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_usage: Option<ThreadTokenUsageInfo>,
    elicitations: Vec<PendingElicitationInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<Vec<ThreadConfigOptionInfo>>,
}

pub(super) struct GetThreadTool;

impl McpTool for GetThreadTool {
    const NAME: &'static str = "get_thread";
    type Input = GetThreadInput;
    type Output = GetThreadOutput;

    async fn run(
        input: Self::Input,
        context: McpToolContext,
        cx: &mut AsyncApp,
    ) -> Result<Self::Output> {
        require_non_empty("thread_id", &input.thread_id)?;
        let thread_id = ThreadId::parse(&input.thread_id)?;

        let (store, reload_task) = cx.update(|cx| {
            let store = ThreadMetadataStore::try_global(cx)
                .ok_or_else(|| anyhow!("Thread metadata store is not available"))?;
            let panel = context
                .panel
                .upgrade()
                .ok_or_else(|| anyhow!("Agent panel is no longer available"))?;
            let is_live = panel
                .read(cx)
                .conversation_view_for_id(&thread_id, cx)
                .is_some();
            let reload_task = (!is_live).then(|| store.read(cx).reload_task());
            anyhow::Ok((store, reload_task))
        })?;

        if let Some(reload_task) = reload_task {
            reload_task.await;
        }

        cx.update(|cx| {
            ensure_workspace_trusted(&context.project, cx)?;
            let panel = context
                .panel
                .upgrade()
                .ok_or_else(|| anyhow!("Agent panel is no longer available"))?;

            if let Some(conversation_view) = panel
                .read(cx)
                .conversation_view_for_id(&thread_id, cx)
                .cloned()
            {
                let view = conversation_view.read(cx);
                let snapshot = view.live_thread_snapshot(input.include_options, cx);
                let (title, agent_id, updated_at, is_current) =
                    if let Some(metadata) = store.read(cx).entry(thread_id) {
                        let timestamp = metadata.interacted_at.unwrap_or(metadata.updated_at);
                        let is_current = context.calling_session_id.is_some()
                            && metadata.session_id == context.calling_session_id;
                        (
                            metadata.display_title(),
                            metadata.agent_id.0.clone(),
                            timestamp.to_rfc3339(),
                            is_current,
                        )
                    } else {
                        let is_current = context.calling_session_id.as_ref().is_some_and(|id| {
                            view.root_thread(cx)
                                .is_some_and(|thread| thread.read(cx).session_id() == id)
                        });
                        (
                            view.title(cx),
                            view.agent_id().0,
                            chrono::Utc::now().to_rfc3339(),
                            is_current,
                        )
                    };

                return Ok(GetThreadOutput {
                    thread_id,
                    title,
                    agent_id,
                    is_current,
                    updated_at,
                    state: snapshot.state,
                    model: snapshot.model,
                    mode: snapshot.mode,
                    queued_messages: snapshot.queued_messages,
                    pending_permissions: snapshot.pending_permissions,
                    error: snapshot.error,
                    plan: snapshot.plan,
                    token_usage: snapshot.token_usage,
                    elicitations: snapshot.elicitations,
                    options: snapshot.options,
                });
            }

            let project_paths = context.project.read(cx).default_path_list(cx);
            let metadata = store
                .read(cx)
                .entry(thread_id)
                .cloned()
                .ok_or_else(|| anyhow!("Unknown thread id `{}`.", thread_id.to_key_string()))?;

            anyhow::ensure!(!metadata.archived, "Archived threads cannot be inspected.");
            anyhow::ensure!(
                !metadata.is_draft(),
                "Draft threads without a started session cannot be inspected."
            );
            anyhow::ensure!(
                metadata.remote_connection.is_none(),
                "Inspecting remote threads is not supported."
            );
            anyhow::ensure!(
                metadata.folder_paths() == &project_paths,
                "Thread `{}` does not belong to the current workspace.",
                thread_id.to_key_string()
            );

            let timestamp = metadata.interacted_at.unwrap_or(metadata.updated_at);
            let is_current = context.calling_session_id.is_some()
                && metadata.session_id == context.calling_session_id;

            Ok(GetThreadOutput {
                thread_id,
                title: metadata.display_title(),
                agent_id: metadata.agent_id.0,
                is_current,
                updated_at: timestamp.to_rfc3339(),
                state: "closed",
                model: None,
                mode: None,
                queued_messages: 0,
                pending_permissions: 0,
                error: None,
                plan: None,
                token_usage: None,
                elicitations: Vec::new(),
                options: None,
            })
        })
    }
}
