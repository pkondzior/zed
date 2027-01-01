use anyhow::{Result, anyhow};
use gpui::{AsyncApp, SharedString};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::thread_metadata_store::{ThreadId, ThreadMetadataStore};

use super::{McpTool, McpToolContext, ensure_workspace_trusted};

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;

/// List non-archived threads in the current Zed workspace, ordered from most
/// recently active to oldest.
///
/// Call this when you need a `thread_id` to pass to `get_thread`,
/// `fork_thread`, `message_thread`, `answer_thread`, or `update_thread` (or to
/// see existing threads in the current workspace). Draft threads without a
/// started session and archived or remote threads are excluded.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ListThreadsInput {
    /// Optional agent ID returned by `list_agents` to filter threads by agent.
    #[serde(default)]
    agent: Option<String>,
    /// Maximum number of threads to return (default 50, range 1..=200).
    #[serde(default)]
    #[schemars(range(min = 1, max = 200))]
    limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ListedThread {
    thread_id: ThreadId,
    title: SharedString,
    agent_id: SharedString,
    updated_at: String,
    is_current: bool,
}

#[derive(Serialize)]
pub(super) struct ListThreadsOutput {
    threads: Vec<ListedThread>,
    total: usize,
}

pub(super) struct ListThreadsTool;

impl McpTool for ListThreadsTool {
    const NAME: &'static str = "list_threads";
    type Input = ListThreadsInput;
    type Output = ListThreadsOutput;

    async fn run(
        input: Self::Input,
        context: McpToolContext,
        cx: &mut AsyncApp,
    ) -> Result<Self::Output> {
        let limit = match input.limit {
            Some(limit) if (1..=MAX_LIMIT).contains(&limit) => limit,
            Some(_) => anyhow::bail!("`limit` must be between 1 and {MAX_LIMIT}."),
            None => DEFAULT_LIMIT,
        };

        let (store, reload_task, agent_filter) = cx.update(|cx| {
            let agent_filter = match input.agent.as_deref() {
                Some(agent_id) => {
                    context.resolve_agent(agent_id, cx)?;
                    Some(agent_id.to_string())
                }
                None => None,
            };
            let store = ThreadMetadataStore::try_global(cx)
                .ok_or_else(|| anyhow!("Thread metadata store is not available"))?;
            let reload_task = store.read(cx).reload_task();
            anyhow::Ok((store, reload_task, agent_filter))
        })?;

        reload_task.await;

        cx.update(|cx| {
            ensure_workspace_trusted(&context.project, cx)?;
            let project_paths = context.project.read(cx).default_path_list(cx);
            let store = store.read(cx);

            let mut matching: Vec<_> = store
                .entries_for_path(&project_paths, None)
                .filter(|entry| !entry.is_draft())
                .filter(|entry| {
                    agent_filter
                        .as_deref()
                        .is_none_or(|agent_id| entry.agent_id.0.as_ref() == agent_id)
                })
                .collect();

            matching.sort_by(|left, right| {
                let left_time = left.interacted_at.unwrap_or(left.updated_at);
                let right_time = right.interacted_at.unwrap_or(right.updated_at);
                right_time.cmp(&left_time).then_with(|| {
                    left.thread_id
                        .to_key_string()
                        .cmp(&right.thread_id.to_key_string())
                })
            });

            let total = matching.len();
            let threads = matching
                .into_iter()
                .take(limit)
                .map(|entry| {
                    let timestamp = entry.interacted_at.unwrap_or(entry.updated_at);
                    let is_current = context.calling_session_id.is_some()
                        && entry.session_id == context.calling_session_id;
                    ListedThread {
                        thread_id: entry.thread_id,
                        title: entry.display_title(),
                        agent_id: entry.agent_id.0.clone(),
                        updated_at: timestamp.to_rfc3339(),
                        is_current,
                    }
                })
                .collect();

            Ok(ListThreadsOutput { threads, total })
        })
    }
}
