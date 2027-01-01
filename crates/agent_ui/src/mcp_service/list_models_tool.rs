use agent_client_protocol::v2::schema as acp_v2;
use anyhow::{Result, anyhow};
use gpui::{AsyncApp, SharedString};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::Agent;

use super::{McpTool, McpToolContext, ensure_workspace_trusted};

/// List the models available for a specific agent configured in Zed.
///
/// Call this before `create_thread` if you need to pick a non-default model (for
/// example, to use a cheaper or faster model for lightweight work). If you are
/// happy with the destination agent's current default, you do not need to call
/// this — just omit `model` in `create_thread`.
///
/// May start or connect to the target agent if it is not already running, and
/// does not create a conversation. Some external agents do not support
/// prospective model discovery and will return an empty list with a note.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ListModelsInput {
    /// Exact agent ID returned by `list_agents`.
    agent: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ProspectiveModel {
    id: String,
    name: SharedString,
}

#[derive(Serialize)]
pub(super) struct ListModelsOutput {
    agent: String,
    models: Vec<ProspectiveModel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

pub(super) struct ListModelsTool;

impl McpTool for ListModelsTool {
    const NAME: &'static str = "list_models";
    type Input = ListModelsInput;
    type Output = ListModelsOutput;

    async fn run(
        input: Self::Input,
        context: McpToolContext,
        cx: &mut AsyncApp,
    ) -> Result<Self::Output> {
        let agent = cx.update(|cx| context.resolve_agent(&input.agent, cx))?;
        if agent == Agent::NativeAgent {
            let models = cx.update(|cx| {
                agent::available_native_agent(cx)
                    .models
                    .into_iter()
                    .map(|model| ProspectiveModel {
                        id: model.id,
                        name: model.name,
                    })
                    .collect()
            });
            return Ok(ListModelsOutput {
                agent: input.agent,
                models,
                note: None,
            });
        }

        let agent_id = input.agent;
        let (work_dirs, connect_result) = context.panel.update(cx, |panel, cx| {
            let server = agent.server(panel.fs().clone(), panel.thread_store().clone());
            let entry = panel
                .connection_store()
                .update(cx, |store, cx| store.request_connection(agent, server, cx));
            (
                context.project.read(cx).default_path_list(cx),
                entry.read(cx).wait_for_connection(),
            )
        })?;

        let connection = connect_result
            .await
            .map_err(|error| anyhow!("{error}"))?
            .connection;
        if crate::agent_connection_store::unauthenticated_auth_status(&connection, cx)
            .await
            .is_some()
        {
            return Err(auth_required_error(&agent_id));
        }

        let Some(preview_task) = cx.update(|cx| {
            ensure_workspace_trusted(&context.project, cx)?;
            anyhow::Ok(connection.preview_session_config_options(
                context.project.clone(),
                work_dirs,
                cx,
            ))
        })?
        else {
            return Ok(ListModelsOutput {
                agent: agent_id.clone(),
                models: Vec::new(),
                note: Some(format!(
                    "Agent `{agent_id}` does not support prospective model discovery. Omit `model` in `create_thread` to use its default."
                )),
            });
        };

        let options = match preview_task.await {
            Ok(options) => options,
            Err(error) => {
                if acp_thread::AuthRequired::from_error(&error).is_some() {
                    return Err(auth_required_error(&agent_id));
                }
                return Err(error);
            }
        };

        let models = extract_prospective_models(&options);
        Ok(ListModelsOutput {
            agent: agent_id,
            models,
            note: None,
        })
    }
}

fn extract_prospective_models(options: &[acp_v2::SessionConfigOption]) -> Vec<ProspectiveModel> {
    let Some(select) = options.iter().find_map(|option| {
        if option.category != Some(acp_v2::SessionConfigOptionCategory::Model) {
            return None;
        }
        match &option.kind {
            acp_v2::SessionConfigKind::Select(select) => Some(select),
            _ => None,
        }
    }) else {
        return Vec::new();
    };
    let to_model = |item: &acp_v2::SessionConfigSelectOption| ProspectiveModel {
        id: item.value.0.to_string(),
        name: item.name.clone().into(),
    };
    match &select.options {
        acp_v2::SessionConfigSelectOptions::Ungrouped(items) => {
            items.iter().map(to_model).collect()
        }
        acp_v2::SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .flat_map(|group| group.options.iter().map(to_model))
            .collect(),
        _ => Vec::new(),
    }
}

fn auth_required_error(agent_id: &str) -> anyhow::Error {
    anyhow!("Authentication required for `{agent_id}`. Sign in to `{agent_id}` in Zed and retry.")
}
