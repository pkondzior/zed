use anyhow::{Result, anyhow};
use gpui::{AsyncApp, SharedString};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::AgentPanelEvent;
use crate::conversation_view::ElicitationAnswerRequest;
use crate::thread_metadata_store::{ThreadId, ThreadMetadataStore};

use super::{McpTool, McpToolContext, ensure_workspace_trusted, require_non_empty};

/// Answer one or more pending elicitations (questions) on an open agent thread
/// in the current Zed workspace.
///
/// Only use this after the user explicitly asks or authorizes you to answer
/// questions on another thread. Call `get_thread` first to inspect pending
/// `elicitations`, their `elicitation_id`s, and each form's JSON `schema`.
///
/// ### Validation and atomicity
/// - All entries in `answers` are validated before any response is dispatched:
///   every `elicitation_id` must be pending, unique, and valid against its
///   schema. If any entry is invalid, no answers are sent.
/// - For `mode: "form"` elicitations, use `action: "accept"` with a `content`
///   object matching the elicitation's `schema`, or `action: "decline"` /
///   `"cancel"` without `content`.
/// - For `mode: "url"` elicitations (such as browser OAuth flows), `accept` is
///   rejected because user browser interaction is required; only `decline` or
///   `cancel` is allowed.
/// - Tool permission prompts (`pending_permissions` in `get_thread`) cannot be
///   approved with this tool and must be handled by the user in Zed.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct AnswerThreadInput {
    /// Thread ID (UUID) with pending elicitations, as returned by
    /// `list_threads`, `create_thread`, `fork_thread`, or `get_thread`.
    thread_id: String,
    /// One or more answers to pending elicitations on the target thread.
    answers: Vec<ElicitationAnswerRequest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct AnswerThreadOutput {
    status: &'static str,
    thread_id: ThreadId,
    answered_elicitation_ids: Vec<SharedString>,
}

pub(super) struct AnswerThreadTool;

impl McpTool for AnswerThreadTool {
    const NAME: &'static str = "answer_thread";
    type Input = AnswerThreadInput;
    type Output = AnswerThreadOutput;

    async fn run(
        input: Self::Input,
        context: McpToolContext,
        cx: &mut AsyncApp,
    ) -> Result<Self::Output> {
        require_non_empty("thread_id", &input.thread_id)?;
        let thread_id = ThreadId::parse(&input.thread_id)?;
        anyhow::ensure!(!input.answers.is_empty(), "`answers` must not be empty.");

        cx.update(|cx| {
            ensure_workspace_trusted(&context.project, cx)?;
            let store = ThreadMetadataStore::try_global(cx)
                .ok_or_else(|| anyhow!("Thread metadata store is not available"))?;
            let panel = context
                .panel
                .upgrade()
                .ok_or_else(|| anyhow!("Agent panel is no longer available"))?;

            let Some(conversation_view) = panel
                .read(cx)
                .conversation_view_for_id(&thread_id, cx)
                .cloned()
            else {
                let project_paths = context.project.read(cx).default_path_list(cx);
                let metadata = store
                    .read(cx)
                    .entry(thread_id)
                    .ok_or_else(|| anyhow!("Unknown thread id `{}`.", thread_id.to_key_string()))?;
                anyhow::ensure!(
                    metadata.folder_paths() == &project_paths,
                    "Thread `{}` does not belong to the current workspace.",
                    thread_id.to_key_string()
                );
                anyhow::bail!(
                    "Thread `{}` is not currently open and has no pending elicitations.",
                    thread_id.to_key_string()
                );
            };

            let answered_elicitation_ids = conversation_view
                .update(cx, |view, cx| view.answer_elicitations(input.answers, cx))?;

            store.update(cx, |store, cx| {
                store.update_interacted_at(&thread_id, chrono::Utc::now(), cx);
            });
            panel.update(cx, |_panel, cx| {
                cx.emit(AgentPanelEvent::ThreadInteracted { thread_id });
            });

            Ok(AnswerThreadOutput {
                status: "answered",
                thread_id,
                answered_elicitation_ids,
            })
        })
    }
}
