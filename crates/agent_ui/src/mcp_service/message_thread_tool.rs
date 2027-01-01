use agent_client_protocol::v2::schema as acp_v2;
use anyhow::{Result, anyhow};
use gpui::{AsyncApp, SharedString};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::conversation_view::PromptDelivery;
use crate::thread_metadata_store::{ThreadId, ThreadMetadataStore};
use crate::{Agent, AgentInitialContent, AgentPanelEvent, AgentThreadSource};

use super::{McpTool, McpToolContext, ensure_workspace_trusted, require_non_empty};

/// Send a follow-up prompt to an existing agent thread in the current Zed
/// workspace.
///
/// Only use this after the user explicitly asks for or approves messaging
/// another thread. This behaves like typing `prompt` into that thread and
/// pressing Enter — without disturbing any draft text in its composer or
/// stealing focus. You will NOT receive the thread's reply; inspect the thread
/// in Zed to see its output.
///
/// ### Delivery behavior
/// - If the thread is open and idle, Zed sends `prompt` immediately and returns
///   `"status": "sent"`.
/// - If the thread is open and currently busy, Zed adds `prompt` to its message
///   queue (to run automatically when the current turn finishes) and returns
///   `"status": "queued"`.
/// - If the thread is closed (only in thread history), Zed resumes it in the
///   background, submits `prompt` asynchronously, and returns
///   `"status": "scheduled"`.
/// - If the thread is still loading or failed to load, this tool returns an
///   error.
///
/// ### Target thread selection
/// Pass a `thread_id` (UUID) for a non-archived, local thread in the current
/// workspace (for example, one returned by `list_threads`, `create_thread`, or
/// `fork_thread`). Cross-workspace, archived, draft, and remote threads cannot
/// be messaged.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct MessageThreadInput {
    /// Thread ID (UUID) to message, as returned by `list_threads`,
    /// `create_thread`, or `fork_thread`.
    thread_id: String,
    /// Follow-up prompt to send or queue in the target thread.
    prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct MessageThreadOutput {
    status: &'static str,
    thread_id: ThreadId,
    title: SharedString,
    agent_id: SharedString,
}

pub(super) struct MessageThreadTool;

impl McpTool for MessageThreadTool {
    const NAME: &'static str = "message_thread";
    type Input = MessageThreadInput;
    type Output = MessageThreadOutput;

    async fn run(
        input: Self::Input,
        context: McpToolContext,
        cx: &mut AsyncApp,
    ) -> Result<Self::Output> {
        require_non_empty("thread_id", &input.thread_id)?;
        let thread_id = ThreadId::parse(&input.thread_id)?;
        require_non_empty("prompt", &input.prompt)?;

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

        context.window.update(cx, |_root, window, cx| {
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
                let delivery = conversation_view.update(cx, |view, cx| {
                    view.send_or_queue_prompt(input.prompt, window, cx)
                })?;

                let (title, agent_id) = store
                    .read(cx)
                    .entry(thread_id)
                    .map(|metadata| (metadata.display_title(), metadata.agent_id.0.clone()))
                    .unwrap_or_else(|| {
                        let view = conversation_view.read(cx);
                        (view.title(cx), view.agent_id().0)
                    });

                store.update(cx, |store, cx| {
                    store.update_interacted_at(&thread_id, chrono::Utc::now(), cx);
                });
                panel.update(cx, |_panel, cx| {
                    cx.emit(AgentPanelEvent::ThreadInteracted { thread_id });
                });

                let status = match delivery {
                    PromptDelivery::Sent => "sent",
                    PromptDelivery::Queued => "queued",
                };
                return Ok(MessageThreadOutput {
                    status,
                    thread_id,
                    title,
                    agent_id,
                });
            }

            let project_paths = context.project.read(cx).default_path_list(cx);
            let metadata = store
                .read(cx)
                .entry(thread_id)
                .cloned()
                .ok_or_else(|| anyhow!("Unknown thread id `{}`.", thread_id.to_key_string()))?;

            anyhow::ensure!(!metadata.archived, "Archived threads cannot be messaged.");
            anyhow::ensure!(
                !metadata.is_draft(),
                "Draft threads without a started session cannot be messaged."
            );
            anyhow::ensure!(
                metadata.remote_connection.is_none(),
                "Messaging remote threads is not supported."
            );
            anyhow::ensure!(
                metadata.folder_paths() == &project_paths,
                "Thread `{}` does not belong to the current workspace.",
                thread_id.to_key_string()
            );
            anyhow::ensure!(
                metadata.session_id.is_some(),
                "Thread has no session to resume yet."
            );

            let agent = Agent::from(metadata.agent_id.clone());
            if agent != Agent::NativeAgent && context.project.read(cx).is_via_collab() {
                anyhow::bail!("External agents are not yet supported in shared projects.");
            }

            let work_dirs = if metadata.folder_paths().is_empty() {
                project_paths
            } else {
                metadata.folder_paths().clone()
            };
            let title = metadata.display_title();
            let agent_id = metadata.agent_id.0;

            store.update(cx, |store, cx| {
                store.update_interacted_at(&thread_id, chrono::Utc::now(), cx);
            });

            let initial_content = AgentInitialContent::ContentBlock {
                blocks: vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    input.prompt,
                ))],
                auto_submit: true,
            };
            panel.update(cx, |panel, cx| {
                panel.schedule_resumed_thread(
                    agent,
                    thread_id,
                    Some(work_dirs),
                    Some(title.clone()),
                    Some(initial_content),
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                );
                cx.emit(AgentPanelEvent::ThreadInteracted { thread_id });
            });

            Ok(MessageThreadOutput {
                status: "scheduled",
                thread_id,
                title,
                agent_id,
            })
        })?
    }
}
