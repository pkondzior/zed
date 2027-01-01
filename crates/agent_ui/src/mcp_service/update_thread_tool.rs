use anyhow::{Result, anyhow};
use gpui::{AsyncApp, SharedString};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::conversation_view::ThreadConfigOptionInfo;
use crate::thread_metadata_store::{ThreadId, ThreadMetadataStore};

use super::{McpTool, McpToolContext, ensure_workspace_trusted, require_non_empty};

/// Update safe settings on an existing agent thread in the current Zed
/// workspace, such as its title, model, reasoning effort, or speed.
///
/// Only use this after the user explicitly asks for or approves updating a
/// thread. Changes apply only to the target thread and do not overwrite the
/// user's global default settings.
///
/// ### Discovering valid options
/// Call `get_thread` with `include_options: true` first to inspect the thread's
/// current option `id`s, `kind` (`select` or `boolean`), and allowed `choices`.
///
/// ### Safety restrictions
/// - Only safe configuration categories (`model`, `model_config`,
///   `thought_level`, `speed`, and native `thinking`) can be modified.
/// - Permission and approval `mode` options (such as switching profiles or
///   permission policies) and read-only sessions cannot be modified via MCP.
///
/// ### Open vs closed threads
/// - `title` can be updated on both open and closed threads without waking a
///   closed thread.
/// - `options` can only be updated on an open, connected thread.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UpdateThreadInput {
    /// Thread ID (UUID) to update, as returned by `list_threads`,
    /// `create_thread`, or `fork_thread`.
    thread_id: String,
    /// Optional new title for the thread, shown in the sidebar.
    #[serde(default)]
    title: Option<String>,
    /// Optional map of option IDs to new values (string for `select` options,
    /// boolean for `boolean` options), matching `get_thread(include_options: true)`.
    #[serde(default)]
    options: Option<Map<String, Value>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct UpdateThreadOutput {
    status: &'static str,
    thread_id: ThreadId,
    title: SharedString,
    agent_id: SharedString,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<Vec<ThreadConfigOptionInfo>>,
}

pub(super) struct UpdateThreadTool;

impl McpTool for UpdateThreadTool {
    const NAME: &'static str = "update_thread";
    type Input = UpdateThreadInput;
    type Output = UpdateThreadOutput;

    async fn run(
        input: Self::Input,
        context: McpToolContext,
        cx: &mut AsyncApp,
    ) -> Result<Self::Output> {
        require_non_empty("thread_id", &input.thread_id)?;
        let thread_id = ThreadId::parse(&input.thread_id)?;

        let title = match input.title {
            Some(title) => {
                require_non_empty("title", &title)?;
                Some(SharedString::from(title.trim().to_string()))
            }
            None => None,
        };
        let options = input.options.unwrap_or_default();
        anyhow::ensure!(
            title.is_some() || !options.is_empty(),
            "Provide at least one of `title` or `options` to update."
        );
        let include_options_in_output = !options.is_empty();

        let (store, reload_task) = cx.update(|cx| {
            let store = ThreadMetadataStore::try_global(cx)
                .ok_or_else(|| anyhow!("Thread metadata store is not available"))?;
            let panel = context
                .panel
                .upgrade()
                .ok_or_else(|| anyhow!("Agent panel is not available"))?;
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

        let live_view = cx.update(|cx| {
            ensure_workspace_trusted(&context.project, cx)?;
            let panel = context
                .panel
                .upgrade()
                .ok_or_else(|| anyhow!("Agent panel is no longer available"))?;
            anyhow::Ok(
                panel
                    .read(cx)
                    .conversation_view_for_id(&thread_id, cx)
                    .cloned(),
            )
        })?;

        if let Some(conversation_view) = live_view {
            let update_task = context.window.update(cx, |_, window, cx| {
                ensure_workspace_trusted(&context.project, cx)?;
                anyhow::Ok(conversation_view.update(cx, |view, cx| {
                    view.update_thread_settings(title, options, window, cx)
                }))
            })??;
            update_task.await?;

            return cx.update(|cx| {
                let view = conversation_view.read(cx);
                let snapshot = view.live_thread_snapshot(include_options_in_output, cx);
                let (title, agent_id) = if let Some(metadata) = store.read(cx).entry(thread_id) {
                    (metadata.display_title(), metadata.agent_id.0.clone())
                } else {
                    (view.title(cx), view.agent_id().0)
                };
                Ok(UpdateThreadOutput {
                    status: "updated",
                    thread_id,
                    title,
                    agent_id,
                    model: snapshot.model,
                    options: snapshot.options,
                })
            });
        }

        cx.update(|cx| {
            ensure_workspace_trusted(&context.project, cx)?;
            let project_paths = context.project.read(cx).default_path_list(cx);
            let metadata = store
                .read(cx)
                .entry(thread_id)
                .cloned()
                .ok_or_else(|| anyhow!("Unknown thread id `{}`.", thread_id.to_key_string()))?;

            anyhow::ensure!(!metadata.archived, "Archived threads cannot be updated.");
            anyhow::ensure!(
                !metadata.is_draft(),
                "Draft threads without a started session cannot be updated."
            );
            anyhow::ensure!(
                metadata.remote_connection.is_none(),
                "Updating remote threads is not supported."
            );
            anyhow::ensure!(
                metadata.folder_paths() == &project_paths,
                "Thread `{}` does not belong to the current workspace.",
                thread_id.to_key_string()
            );
            anyhow::ensure!(
                options.is_empty(),
                "Thread `{}` is not currently open; configuration options can only be updated on an open thread.",
                thread_id.to_key_string()
            );

            let new_title = title.ok_or_else(|| {
                anyhow!("Provide at least one of `title` or `options` to update.")
            })?;
            store.update(cx, |store, cx| {
                store.set_title_override(thread_id, new_title.clone(), cx);
            });

            Ok(UpdateThreadOutput {
                status: "updated",
                thread_id,
                title: new_title,
                agent_id: metadata.agent_id.0,
                model: None,
                options: None,
            })
        })
    }
}
