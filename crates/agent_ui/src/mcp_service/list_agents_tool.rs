use anyhow::Result;
use gpui::{AsyncApp, SharedString};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{McpTool, McpToolContext};

/// List the agents configured in the current Zed project.
///
/// Call this before `list_models` or `create_thread` to discover exact agent IDs.
/// Pass an exact returned `id` as the `agent` argument to those tools.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ListAgentsInput {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ConfiguredAgent {
    id: SharedString,
    name: SharedString,
}

#[derive(Serialize)]
pub(super) struct ListAgentsOutput {
    agents: Vec<ConfiguredAgent>,
}

pub(super) struct ListAgentsTool;

impl McpTool for ListAgentsTool {
    const NAME: &'static str = "list_agents";
    type Input = ListAgentsInput;
    type Output = ListAgentsOutput;

    async fn run(
        _input: Self::Input,
        context: McpToolContext,
        cx: &mut AsyncApp,
    ) -> Result<Self::Output> {
        let agents = cx.update(|cx| {
            let mut agents = vec![ConfiguredAgent {
                id: agent::ZED_AGENT_ID.0.clone(),
                name: agent::ZED_AGENT_ID.0.clone(),
            }];
            let agent_server_store = context.project.read(cx).agent_server_store().clone();
            let store = agent_server_store.read(cx);
            for agent_id in store.external_agents() {
                let name = store
                    .agent_display_name(agent_id)
                    .unwrap_or_else(|| agent_id.0.clone());
                agents.push(ConfiguredAgent {
                    id: agent_id.0.clone(),
                    name,
                });
            }
            agents.sort_by_cached_key(|agent| (agent.name.to_lowercase(), agent.id.clone()));
            agents
        });
        Ok(ListAgentsOutput { agents })
    }
}
