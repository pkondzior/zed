mod answer_thread_tool;
mod create_thread_tool;
mod fork_thread_tool;
mod get_thread_tool;
mod list_agents_tool;
mod list_models_tool;
mod list_threads_tool;
mod message_thread_tool;
mod update_thread_tool;

use std::rc::Rc;

use agent_client_protocol::mcp_server::{McpOutcome, McpRequest};
use agent_client_protocol::v1::schema::McpError;
use agent_client_protocol::v2::schema as acp_v2;
use answer_thread_tool::AnswerThreadTool;
use anyhow::{Result, anyhow};
use context_server::types::Tool;
use create_thread_tool::CreateThreadTool;
use feature_flags::{CreateThreadToolFeatureFlag, FeatureFlagAppExt as _};
use fork_thread_tool::ForkThreadTool;
use get_thread_tool::GetThreadTool;
use gpui::{AnyWindowHandle, App, AsyncApp, Entity, Task, WeakEntity};
use list_agents_tool::ListAgentsTool;
use list_models_tool::ListModelsTool;
use list_threads_tool::ListThreadsTool;
use message_thread_tool::MessageThreadTool;
use project::Project;
use release_channel::AppVersion;
use schemars::JsonSchema;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use update_thread_tool::UpdateThreadTool;

use crate::Agent;
use crate::agent_panel::AgentPanel;

const ZED_MCP_SERVER_NAME: &str = "zed";
const MCP_PROTOCOL_VERSION: &str = "2026-07-28";

const JSON_RPC_METHOD_NOT_FOUND: i32 = -32601;
const JSON_RPC_INVALID_PARAMS: i32 = -32602;
const JSON_RPC_UNSUPPORTED_PROTOCOL_VERSION: i32 = -32022;

const RESTRICTED_WORKSPACE_ERROR: &str = "This workspace is in Restricted Mode. All Zed thread tools are disabled for every agent. Do not retry until workspace trust changes. If you trust this project, select Restricted Mode → Trust and Continue in Zed.";

pub(crate) fn zed_mcp_server(
    panel: WeakEntity<AgentPanel>,
    window: AnyWindowHandle,
) -> agent_servers::AcpMcpServer {
    agent_servers::AcpMcpServer {
        name: ZED_MCP_SERVER_NAME.into(),
        server_id: ZED_MCP_SERVER_NAME.into(),
        handler: Rc::new(move |request, calling_session_id, cx| {
            handle_request(panel.clone(), window, request, calling_session_id, cx)
        }),
    }
}

trait McpTool {
    const NAME: &'static str;
    type Input: DeserializeOwned + JsonSchema + 'static;
    type Output: Serialize;

    async fn run(
        input: Self::Input,
        context: McpToolContext,
        cx: &mut AsyncApp,
    ) -> Result<Self::Output>;
}

struct McpToolContext {
    panel: WeakEntity<AgentPanel>,
    project: Entity<Project>,
    window: AnyWindowHandle,
    calling_session_id: Option<acp_v2::SessionId>,
}

impl McpToolContext {
    fn resolve(
        panel: &WeakEntity<AgentPanel>,
        window: AnyWindowHandle,
        calling_session_id: Option<acp_v2::SessionId>,
        cx: &mut App,
    ) -> Result<Self> {
        let panel_entity = panel
            .upgrade()
            .ok_or_else(|| anyhow!("Agent panel is no longer available"))?;
        let project = panel_entity.read(cx).project().clone();
        ensure_workspace_trusted(&project, cx)?;
        Ok(Self {
            panel: panel.clone(),
            project,
            window,
            calling_session_id,
        })
    }

    fn resolve_agent(&self, agent_id: &str, cx: &App) -> Result<Agent> {
        require_non_empty("agent", agent_id)?;
        if agent_id == agent::ZED_AGENT_ID.as_ref() {
            return Ok(Agent::NativeAgent);
        }
        let store = self.project.read(cx).agent_server_store().clone();
        let known = store
            .read(cx)
            .external_agents()
            .any(|known_id| known_id.0.as_ref() == agent_id);
        anyhow::ensure!(known, "Unknown agent id {agent_id:?}.");
        Ok(Agent::Custom {
            id: project::AgentId(agent_id.to_string().into()),
        })
    }
}

type ToolRunner = fn(
    Value,
    WeakEntity<AgentPanel>,
    AnyWindowHandle,
    Option<acp_v2::SessionId>,
    &mut AsyncApp,
) -> Task<Result<McpOutcome, agent_client_protocol::Error>>;

fn invalid_params(detail: &str) -> Box<McpError> {
    Box::new(McpError::new(JSON_RPC_INVALID_PARAMS, "Invalid params").data(json!(detail)))
}

fn validate_modern_request(
    method: &str,
    params: Option<Map<String, Value>>,
) -> Result<Map<String, Value>, Box<McpError>> {
    if method == "initialize" {
        return Err(Box::new(
            McpError::new(JSON_RPC_METHOD_NOT_FOUND, "Method not found")
                .data(json!("native MCP requests do not use initialize")),
        ));
    }
    let params = params.ok_or_else(|| invalid_params("inner params._meta must be an object"))?;
    let meta = params
        .get("_meta")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid_params("inner params._meta must be an object"))?;
    let version = meta
        .get("io.modelcontextprotocol/protocolVersion")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            invalid_params("inner params._meta requires io.modelcontextprotocol/protocolVersion")
        })?;
    if version != MCP_PROTOCOL_VERSION {
        return Err(Box::new(
            McpError::new(
                JSON_RPC_UNSUPPORTED_PROTOCOL_VERSION,
                "Unsupported protocol version",
            )
            .data(json!({
                "requested": version,
                "supported": [MCP_PROTOCOL_VERSION],
            })),
        ));
    }
    if !meta
        .get("io.modelcontextprotocol/clientCapabilities")
        .is_some_and(Value::is_object)
    {
        return Err(invalid_params(
            "inner params._meta requires io.modelcontextprotocol/clientCapabilities object",
        ));
    }
    Ok(params)
}

fn tool_definition<T: McpTool>() -> Tool {
    let mut schema = language_model::tool_schema::root_schema_for::<T::Input>().to_value();
    let description = schema
        .get("description")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    language_model::tool_schema::normalize_tool_schema(&mut schema);
    Tool {
        name: T::NAME.to_string(),
        title: None,
        description,
        input_schema: schema,
        output_schema: None,
        annotations: None,
    }
}

fn tool_success<T: Serialize>(payload: &T) -> McpOutcome {
    match serde_json::to_value(payload) {
        Ok(structured) => {
            let text = serde_json::to_string(&structured).unwrap_or_else(|_| "{}".to_string());
            McpOutcome::Result(json!({
                "resultType": "complete",
                "isError": false,
                "content": [{ "type": "text", "text": text }],
                "structuredContent": structured,
            }))
        }
        Err(error) => tool_error(format!("Failed to serialize tool output: {error}")),
    }
}

fn tool_error(message: impl Into<String>) -> McpOutcome {
    let message = message.into();
    McpOutcome::Result(json!({
        "resultType": "complete",
        "isError": true,
        "content": [{ "type": "text", "text": message }],
    }))
}

fn normalize_tool_arguments(arguments: Option<Value>) -> Result<Value, Box<McpError>> {
    match arguments {
        None | Some(Value::Null) => Ok(Value::Object(Map::new())),
        Some(Value::Object(map)) => Ok(Value::Object(map)),
        Some(_) => Err(Box::new(McpError::new(
            JSON_RPC_INVALID_PARAMS,
            "Tool arguments must be a JSON object",
        ))),
    }
}

fn run_tool<T: McpTool>(
    arguments: Value,
    panel: WeakEntity<AgentPanel>,
    window: AnyWindowHandle,
    calling_session_id: Option<acp_v2::SessionId>,
    cx: &mut AsyncApp,
) -> Task<Result<McpOutcome, agent_client_protocol::Error>> {
    let input: T::Input = match serde_json::from_value(arguments) {
        Ok(input) => input,
        Err(error) => return Task::ready(Ok(tool_error(format!("Invalid arguments: {error}")))),
    };
    let context =
        match cx.update(|cx| McpToolContext::resolve(&panel, window, calling_session_id, cx)) {
            Ok(context) => context,
            Err(error) => return Task::ready(Ok(tool_error(format!("{error:#}")))),
        };
    cx.spawn(async move |cx| {
        Ok(match T::run(input, context, cx).await {
            Ok(output) => tool_success(&output),
            Err(error) => tool_error(format!("{error:#}")),
        })
    })
}

fn handle_request(
    panel: WeakEntity<AgentPanel>,
    window: AnyWindowHandle,
    request: McpRequest,
    calling_session_id: Option<acp_v2::SessionId>,
    cx: &mut AsyncApp,
) -> Task<Result<McpOutcome, agent_client_protocol::Error>> {
    let params = match validate_modern_request(&request.method, request.params) {
        Ok(params) => params,
        Err(error) => return Task::ready(Ok(McpOutcome::Error(*error))),
    };

    match request.method.as_str() {
        "server/discover" => {
            let version = cx.update(|cx| AppVersion::global(cx).to_string());
            Task::ready(Ok(McpOutcome::Result(json!({
                "resultType": "complete",
                "supportedVersions": [MCP_PROTOCOL_VERSION],
                "capabilities": {
                    "tools": {}
                },
                "ttlMs": 0,
                "cacheScope": "private",
                "_meta": {
                    "io.modelcontextprotocol/serverInfo": {
                        "name": ZED_MCP_SERVER_NAME,
                        "version": version,
                    }
                }
            }))))
        }
        "tools/list" => {
            let tools = vec![
                tool_definition::<ListAgentsTool>(),
                tool_definition::<ListModelsTool>(),
                tool_definition::<ListThreadsTool>(),
                tool_definition::<GetThreadTool>(),
                tool_definition::<CreateThreadTool>(),
                tool_definition::<ForkThreadTool>(),
                tool_definition::<MessageThreadTool>(),
                tool_definition::<AnswerThreadTool>(),
                tool_definition::<UpdateThreadTool>(),
            ];
            Task::ready(Ok(McpOutcome::Result(json!({
                "resultType": "complete",
                "ttlMs": 0,
                "cacheScope": "private",
                "tools": tools,
            }))))
        }
        "tools/call" => handle_tool_call(panel, window, calling_session_id, params, cx),
        other => Task::ready(Ok(McpOutcome::Error(McpError::new(
            JSON_RPC_METHOD_NOT_FOUND,
            format!("Method not found: {other}"),
        )))),
    }
}

fn handle_tool_call(
    panel: WeakEntity<AgentPanel>,
    window: AnyWindowHandle,
    calling_session_id: Option<acp_v2::SessionId>,
    mut params: Map<String, Value>,
    cx: &mut AsyncApp,
) -> Task<Result<McpOutcome, agent_client_protocol::Error>> {
    let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
        return Task::ready(Ok(McpOutcome::Error(McpError::new(
            JSON_RPC_INVALID_PARAMS,
            "tools/call requires a string `name` parameter",
        ))));
    };

    let runner: ToolRunner = match tool_name {
        ListAgentsTool::NAME => run_tool::<ListAgentsTool>,
        ListModelsTool::NAME => run_tool::<ListModelsTool>,
        ListThreadsTool::NAME => run_tool::<ListThreadsTool>,
        GetThreadTool::NAME => run_tool::<GetThreadTool>,
        CreateThreadTool::NAME => run_tool::<CreateThreadTool>,
        ForkThreadTool::NAME => run_tool::<ForkThreadTool>,
        MessageThreadTool::NAME => run_tool::<MessageThreadTool>,
        AnswerThreadTool::NAME => run_tool::<AnswerThreadTool>,
        UpdateThreadTool::NAME => run_tool::<UpdateThreadTool>,
        other => {
            return Task::ready(Ok(McpOutcome::Error(McpError::new(
                JSON_RPC_INVALID_PARAMS,
                format!("Unknown tool: {other}"),
            ))));
        }
    };

    let arguments = match normalize_tool_arguments(params.remove("arguments")) {
        Ok(arguments) => arguments,
        Err(error) => return Task::ready(Ok(McpOutcome::Error(*error))),
    };

    if !cx.update(|cx| cx.has_flag::<CreateThreadToolFeatureFlag>()) {
        return Task::ready(Ok(tool_error(
            "Thread orchestration tools are currently disabled.",
        )));
    }

    runner(arguments, panel, window, calling_session_id, cx)
}

fn ensure_workspace_trusted(project: &Entity<Project>, cx: &mut App) -> Result<()> {
    let worktree_store = project.read(cx).worktree_store();
    let worktree_ids = project
        .read(cx)
        .visible_worktrees(cx)
        .map(|worktree| worktree.read(cx).id())
        .collect::<Vec<_>>();
    if worktree_ids.is_empty() {
        anyhow::bail!("Zed thread tools require an open workspace folder.");
    }

    let Some(trusted_worktrees) = project::trusted_worktrees::TrustedWorktrees::try_get_global(cx)
    else {
        return Ok(());
    };

    let all_trusted = trusted_worktrees.update(cx, |store, cx| {
        let mut all_trusted = true;
        for worktree_id in worktree_ids {
            all_trusted &= store.can_trust(&worktree_store, worktree_id, cx);
        }
        all_trusted
    });

    anyhow::ensure!(all_trusted, "{RESTRICTED_WORKSPACE_ERROR}");
    Ok(())
}

fn require_non_empty(field: &str, value: &str) -> Result<()> {
    anyhow::ensure!(!value.trim().is_empty(), "`{field}` must not be empty.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, UpdateGlobal as _, VisualContext as _};

    fn modern_meta() -> Value {
        json!({
            "io.modelcontextprotocol/protocolVersion": MCP_PROTOCOL_VERSION,
            "io.modelcontextprotocol/clientCapabilities": {}
        })
    }

    fn call_params(name: &str, arguments: Option<Value>) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("_meta".to_string(), modern_meta());
        map.insert("name".to_string(), json!(name));
        if let Some(arguments) = arguments {
            map.insert("arguments".to_string(), arguments);
        }
        map
    }

    fn enable_flag(cx: &mut TestAppContext, enabled: bool) {
        cx.update(|cx| {
            if !cx.has_global::<settings::SettingsStore>() {
                let mut store = settings::SettingsStore::test(cx);
                store.register_setting::<feature_flags::FeatureFlagsSettings>();
                cx.set_global(store);
                cx.update_flags(false, Vec::new());
            }
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |content| {
                    content.feature_flags.get_or_insert_default().insert(
                        <CreateThreadToolFeatureFlag as feature_flags::FeatureFlag>::NAME
                            .to_string(),
                        if enabled { "on" } else { "off" }.to_string(),
                    );
                });
            });
        });
    }

    async fn call_tool(
        server: &agent_servers::AcpMcpServer,
        name: &str,
        arguments: Option<Value>,
        cx: &mut AsyncApp,
    ) -> Value {
        call_tool_with_session(server, name, arguments, None, cx).await
    }

    async fn call_tool_with_session(
        server: &agent_servers::AcpMcpServer,
        name: &str,
        arguments: Option<Value>,
        calling_session_id: Option<acp_v2::SessionId>,
        cx: &mut AsyncApp,
    ) -> Value {
        let outcome = (server.handler)(
            McpRequest {
                method: "tools/call".to_string(),
                params: Some(call_params(name, arguments)),
            },
            calling_session_id,
            cx,
        )
        .await
        .expect("MCP call");
        let McpOutcome::Result(value) = outcome else {
            panic!("expected MCP tool result, got {outcome:?}");
        };
        value
    }

    async fn call_tool_ok(
        server: &agent_servers::AcpMcpServer,
        name: &str,
        arguments: Option<Value>,
        cx: &mut AsyncApp,
    ) -> Value {
        let value = call_tool(server, name, arguments, cx).await;
        assert_eq!(value["isError"], false, "expected success, got {value}");
        value
    }

    async fn call_tool_err_contains(
        server: &agent_servers::AcpMcpServer,
        name: &str,
        arguments: Option<Value>,
        expected: &str,
        cx: &mut AsyncApp,
    ) {
        let value = call_tool(server, name, arguments, cx).await;
        assert_eq!(value["isError"], true, "expected error, got {value}");
        let text = value["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            text.contains(expected),
            "expected error containing {expected:?}, got {text:?}"
        );
    }

    #[gpui::test]
    async fn test_discover_and_tools_list(cx: &mut TestAppContext) {
        let window = cx.add_empty_window().window_handle();
        let server = zed_mcp_server(WeakEntity::new_invalid(), window);

        let mut discover_params = Map::new();
        discover_params.insert("_meta".to_string(), modern_meta());
        let discover = (server.handler)(
            McpRequest {
                method: "server/discover".to_string(),
                params: Some(discover_params.clone()),
            },
            None,
            &mut cx.to_async(),
        )
        .await
        .expect("discover");
        let McpOutcome::Result(discover_value) = discover else {
            panic!("expected discover result");
        };
        assert_eq!(discover_value["resultType"], "complete");
        assert_eq!(
            discover_value["supportedVersions"],
            json!([MCP_PROTOCOL_VERSION])
        );
        assert_eq!(discover_value["ttlMs"], 0);
        assert_eq!(discover_value["cacheScope"], "private");
        assert_eq!(
            discover_value["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "zed"
        );

        let list = (server.handler)(
            McpRequest {
                method: "tools/list".to_string(),
                params: Some(discover_params),
            },
            None,
            &mut cx.to_async(),
        )
        .await
        .expect("tools/list");
        let McpOutcome::Result(list_value) = list else {
            panic!("expected tools/list result");
        };
        assert_eq!(list_value["resultType"], "complete");
        assert_eq!(list_value["ttlMs"], 0);
        assert_eq!(list_value["cacheScope"], "private");
        let tools = list_value["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 9);
        assert_eq!(tools[0]["name"], ListAgentsTool::NAME);
        assert_eq!(tools[1]["name"], ListModelsTool::NAME);
        assert_eq!(tools[2]["name"], ListThreadsTool::NAME);
        assert_eq!(tools[2]["inputSchema"]["properties"]["limit"]["minimum"], 1);
        assert_eq!(
            tools[2]["inputSchema"]["properties"]["limit"]["maximum"],
            200
        );
        assert_eq!(tools[3]["name"], GetThreadTool::NAME);
        assert_eq!(tools[4]["name"], CreateThreadTool::NAME);
        assert_eq!(tools[5]["name"], ForkThreadTool::NAME);
        assert_eq!(tools[6]["name"], MessageThreadTool::NAME);
        assert_eq!(tools[7]["name"], AnswerThreadTool::NAME);
        assert_eq!(tools[8]["name"], UpdateThreadTool::NAME);
        for tool in tools {
            assert!(
                tool["description"]
                    .as_str()
                    .is_some_and(|description| !description.is_empty()),
                "tool must carry description from Input doc comment"
            );
            assert!(
                tool["inputSchema"].get("description").is_none(),
                "normalized schema must not carry root description"
            );
        }
    }

    #[gpui::test]
    async fn test_protocol_validation_errors(cx: &mut TestAppContext) {
        let window = cx.add_empty_window().window_handle();
        let server = zed_mcp_server(WeakEntity::new_invalid(), window);

        let init_outcome = (server.handler)(
            McpRequest {
                method: "initialize".to_string(),
                params: None,
            },
            None,
            &mut cx.to_async(),
        )
        .await
        .expect("initialize outcome");
        assert!(matches!(
            init_outcome,
            McpOutcome::Error(error) if error.code == JSON_RPC_METHOD_NOT_FOUND
        ));

        let mut wrong_version = Map::new();
        wrong_version.insert(
            "_meta".to_string(),
            json!({
                "io.modelcontextprotocol/protocolVersion": "2024-11-05",
                "io.modelcontextprotocol/clientCapabilities": {}
            }),
        );
        let version_outcome = (server.handler)(
            McpRequest {
                method: "tools/list".to_string(),
                params: Some(wrong_version),
            },
            None,
            &mut cx.to_async(),
        )
        .await
        .expect("version outcome");
        assert!(matches!(
            version_outcome,
            McpOutcome::Error(error) if error.code == JSON_RPC_UNSUPPORTED_PROTOCOL_VERSION
        ));

        let unknown_tool = (server.handler)(
            McpRequest {
                method: "tools/call".to_string(),
                params: Some(call_params("no_such_tool", None)),
            },
            None,
            &mut cx.to_async(),
        )
        .await
        .expect("unknown tool outcome");
        assert!(matches!(
            unknown_tool,
            McpOutcome::Error(error) if error.code == JSON_RPC_INVALID_PARAMS
        ));

        enable_flag(cx, true);
        let array_args = (server.handler)(
            McpRequest {
                method: "tools/call".to_string(),
                params: Some(call_params(ListAgentsTool::NAME, Some(json!([])))),
            },
            None,
            &mut cx.to_async(),
        )
        .await
        .expect("array args outcome");
        assert!(matches!(
            array_args,
            McpOutcome::Error(error) if error.code == JSON_RPC_INVALID_PARAMS
        ));
    }

    #[gpui::test]
    async fn test_feature_gate_and_unknown_field_rejection(cx: &mut TestAppContext) {
        let window = cx.add_empty_window().window_handle();
        let server = zed_mcp_server(WeakEntity::new_invalid(), window);

        enable_flag(cx, false);
        call_tool_err_contains(
            &server,
            ListAgentsTool::NAME,
            None,
            "currently disabled",
            &mut cx.to_async(),
        )
        .await;

        enable_flag(cx, true);
        call_tool_err_contains(
            &server,
            ListAgentsTool::NAME,
            Some(json!({ "unexpected": true })),
            "Invalid arguments",
            &mut cx.to_async(),
        )
        .await;
    }

    mod panel_integration_tests {
        use super::*;
        use crate::Agent;
        use crate::conversation_view::tests::init_test;
        use crate::thread_metadata_store::{
            ThreadId, ThreadMetadata, ThreadMetadataStore, WorktreePaths,
        };
        use acp_thread::AcpThread;
        use agent_client_protocol::v2::schema as acp_v2;
        use agent_servers::AgentServer;
        use collections::{HashMap, HashSet};
        use fs::FakeFs;
        use gpui::{AppContext as _, SharedString, VisualTestContext};
        use project::AgentId;
        use project::trusted_worktrees::{
            PathTrust, TrustedWorktrees, TrustedWorktreesEvent, track_worktree_trust,
        };
        use settings::SettingsStore;
        use std::cell::RefCell;
        use std::path::{Path, PathBuf};
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        use workspace::{MultiWorkspace, PathList, Workspace};

        thread_local! {
            static LAST_CAPTURED_MCP_SERVER: RefCell<Option<agent_servers::AcpMcpServer>> =
                const { RefCell::new(None) };
        }

        #[derive(Clone)]
        struct TestExternalAgentConfig {
            agent_id: AgentId,
            preview_models: Option<Vec<(&'static str, &'static str)>>,
            session_models: Vec<(&'static str, &'static str)>,
            extra_session_options: Vec<acp_v2::SessionConfigOption>,
            initial_model: &'static str,
            read_only: bool,
            supports_fork: bool,
            normalize_to: Option<&'static str>,
            unauthenticated: Arc<AtomicBool>,
            set_config_gate: Option<(async_channel::Sender<()>, async_channel::Receiver<()>)>,
            connect_gate: Option<(async_channel::Sender<()>, async_channel::Receiver<()>)>,
            prompt_gate: Option<(async_channel::Sender<()>, async_channel::Receiver<()>)>,
            new_session_count: Arc<AtomicUsize>,
            close_session_count: Arc<AtomicUsize>,
            preview_options_count: Arc<AtomicUsize>,
            set_model_calls: Arc<parking_lot::Mutex<Vec<String>>>,
            received_prompts: Arc<parking_lot::Mutex<Vec<String>>>,
            fork_calls: Arc<parking_lot::Mutex<Vec<(acp_v2::SessionId, PathList, SharedString)>>>,
            loaded_sessions: Arc<parking_lot::Mutex<Vec<acp_v2::SessionId>>>,
        }

        impl TestExternalAgentConfig {
            fn new(agent_id: &str) -> Self {
                let models = vec![
                    ("claude-sonnet", "Claude Sonnet"),
                    ("claude-opus", "Claude Opus"),
                ];
                Self {
                    agent_id: AgentId::new(agent_id.to_string()),
                    preview_models: Some(models.clone()),
                    session_models: models,
                    extra_session_options: Vec::new(),
                    initial_model: "claude-sonnet",
                    read_only: false,
                    supports_fork: true,
                    normalize_to: None,
                    unauthenticated: Arc::new(AtomicBool::new(false)),
                    set_config_gate: None,
                    connect_gate: None,
                    prompt_gate: None,
                    new_session_count: Arc::new(AtomicUsize::new(0)),
                    close_session_count: Arc::new(AtomicUsize::new(0)),
                    preview_options_count: Arc::new(AtomicUsize::new(0)),
                    set_model_calls: Arc::new(parking_lot::Mutex::new(Vec::new())),
                    received_prompts: Arc::new(parking_lot::Mutex::new(Vec::new())),
                    fork_calls: Arc::new(parking_lot::Mutex::new(Vec::new())),
                    loaded_sessions: Arc::new(parking_lot::Mutex::new(Vec::new())),
                }
            }
        }

        fn build_model_config_option(
            current: &str,
            models: &[(&str, &str)],
        ) -> acp_v2::SessionConfigOption {
            acp_v2::SessionConfigOption::select(
                "model",
                "Model",
                current,
                models
                    .iter()
                    .map(|(id, name)| acp_v2::SessionConfigSelectOption::new(*id, *name))
                    .collect::<Vec<_>>(),
            )
            .category(acp_v2::SessionConfigOptionCategory::Model)
        }

        struct TestExternalAgentServer(TestExternalAgentConfig);

        impl AgentServer for TestExternalAgentServer {
            fn logo(&self) -> ui::IconName {
                ui::IconName::ZedAgent
            }

            fn agent_id(&self) -> AgentId {
                self.0.agent_id.clone()
            }

            fn connect(
                &self,
                delegate: agent_servers::AgentServerDelegate,
                _project: Entity<Project>,
                cx: &mut App,
            ) -> Task<Result<Rc<dyn acp_thread::AgentConnection>>> {
                LAST_CAPTURED_MCP_SERVER.with(|slot| *slot.borrow_mut() = delegate.mcp_server());
                let auth_status = self.0.unauthenticated.load(Ordering::SeqCst).then(|| {
                    watch::channel(Some(acp_v2::AuthStatusResponse::new(
                        acp_v2::AuthState::Unauthenticated,
                    )))
                });
                let connection = Rc::new(TestExternalAgentConnection {
                    config: self.0.clone(),
                    auth_status,
                    session_options: RefCell::new(HashMap::default()),
                });
                if let Some((started_tx, hold_rx)) = self.0.connect_gate.clone() {
                    return cx.spawn(async move |_| {
                        started_tx.send(()).await.ok();
                        let _ = hold_rx.recv().await;
                        Ok(connection as Rc<dyn acp_thread::AgentConnection>)
                    });
                }
                Task::ready(Ok(connection as Rc<dyn acp_thread::AgentConnection>))
            }

            fn into_any(self: Rc<Self>) -> Rc<dyn std::any::Any> {
                self
            }
        }

        struct TestExternalConfigOptions {
            config: TestExternalAgentConfig,
            options: Rc<RefCell<Vec<acp_v2::SessionConfigOption>>>,
        }

        impl acp_thread::AgentSessionConfigOptions for TestExternalConfigOptions {
            fn config_options(&self) -> Vec<acp_v2::SessionConfigOption> {
                self.options.borrow().clone()
            }

            fn is_read_only(&self) -> bool {
                self.config.read_only
            }

            fn set_config_option(
                &self,
                config_id: acp_v2::SessionConfigId,
                value: acp_v2::SessionConfigOptionValue,
                cx: &mut App,
            ) -> Task<Result<Vec<acp_v2::SessionConfigOption>>> {
                if config_id.0.as_ref() == "model"
                    && let acp_v2::SessionConfigOptionValue::Id { value: ref id } = value
                {
                    self.config.set_model_calls.lock().push(id.0.to_string());
                }
                let config = self.config.clone();
                let options = self.options.clone();
                cx.spawn(async move |_| {
                    if let Some((started_tx, hold_rx)) = &config.set_config_gate {
                        started_tx.send(()).await.ok();
                        let _ = hold_rx.recv().await;
                    }
                    let mut updated = options.borrow().clone();
                    let Some(option) = updated
                        .iter_mut()
                        .find(|option| option.config_id == config_id)
                    else {
                        anyhow::bail!("unknown config option {}", config_id.0);
                    };
                    match (&mut option.kind, value) {
                        (
                            acp_v2::SessionConfigKind::Select(select),
                            acp_v2::SessionConfigOptionValue::Id { value },
                        ) => {
                            let resulting = if config_id.0.as_ref() == "model" {
                                config
                                    .normalize_to
                                    .map(ToOwned::to_owned)
                                    .unwrap_or_else(|| value.0.to_string())
                            } else {
                                value.0.to_string()
                            };
                            select.current_value = acp_v2::SessionConfigValueId::new(resulting);
                        }
                        (
                            acp_v2::SessionConfigKind::Boolean(boolean),
                            acp_v2::SessionConfigOptionValue::Boolean { value },
                        ) => {
                            boolean.current_value = value;
                        }
                        _ => anyhow::bail!("mismatched value kind for {}", config_id.0),
                    }
                    *options.borrow_mut() = updated.clone();
                    Ok(updated)
                })
            }
        }

        struct TestExternalAgentConnection {
            config: TestExternalAgentConfig,
            auth_status: Option<(
                watch::Sender<Option<acp_v2::AuthStatusResponse>>,
                watch::Receiver<Option<acp_v2::AuthStatusResponse>>,
            )>,
            session_options:
                RefCell<HashMap<acp_v2::SessionId, Rc<RefCell<Vec<acp_v2::SessionConfigOption>>>>>,
        }

        impl acp_thread::AgentConnection for TestExternalAgentConnection {
            fn agent_id(&self) -> AgentId {
                self.config.agent_id.clone()
            }

            fn telemetry_id(&self) -> SharedString {
                self.config.agent_id.0.clone()
            }

            fn new_session(
                self: Rc<Self>,
                project: Entity<Project>,
                work_dirs: PathList,
                cx: &mut App,
            ) -> Task<Result<Entity<AcpThread>>> {
                if self.config.unauthenticated.load(Ordering::SeqCst) {
                    return Task::ready(Err(acp_thread::AuthRequired::new().into()));
                }
                let count = self.config.new_session_count.fetch_add(1, Ordering::SeqCst);
                let session_id = acp_v2::SessionId::new(format!("session-{count}"));
                let mut initial_options = vec![build_model_config_option(
                    self.config.initial_model,
                    &self.config.session_models,
                )];
                initial_options.extend(self.config.extra_session_options.clone());
                let options = Rc::new(RefCell::new(initial_options));
                self.session_options
                    .borrow_mut()
                    .insert(session_id.clone(), options);
                let action_log = cx.new(|_| action_log::ActionLog::new(project.clone()));
                let thread = cx.new(|cx| {
                    AcpThread::new(
                        None,
                        None,
                        Some(work_dirs),
                        self.clone(),
                        project,
                        action_log,
                        session_id,
                        watch::Receiver::constant(acp_v2::PromptCapabilities::default()),
                        cx,
                    )
                });
                Task::ready(Ok(thread))
            }

            fn preview_session_config_options(
                &self,
                _project: Entity<Project>,
                _work_dirs: PathList,
                _cx: &mut App,
            ) -> Option<Task<Result<Vec<acp_v2::SessionConfigOption>>>> {
                self.config
                    .preview_options_count
                    .fetch_add(1, Ordering::SeqCst);
                let models = self.config.preview_models.as_ref()?;
                let initial = models.first().map(|(id, _)| *id).unwrap_or("");
                Some(Task::ready(Ok(vec![build_model_config_option(
                    initial, models,
                )])))
            }

            fn supports_close_session(&self) -> bool {
                true
            }

            fn supports_load_session(&self) -> bool {
                true
            }

            fn load_session(
                self: Rc<Self>,
                session_id: acp_v2::SessionId,
                project: Entity<Project>,
                work_dirs: PathList,
                title: Option<SharedString>,
                cx: &mut App,
            ) -> Task<Result<Entity<AcpThread>>> {
                self.config.loaded_sessions.lock().push(session_id.clone());
                let action_log = cx.new(|_| action_log::ActionLog::new(project.clone()));
                let thread = cx.new(|cx| {
                    AcpThread::new(
                        None,
                        title,
                        Some(work_dirs),
                        self.clone(),
                        project,
                        action_log,
                        session_id,
                        watch::Receiver::constant(acp_v2::PromptCapabilities::default()),
                        cx,
                    )
                });
                Task::ready(Ok(thread))
            }

            fn fork(
                &self,
                session_id: &acp_v2::SessionId,
                _cx: &App,
            ) -> Option<Rc<dyn acp_thread::AgentSessionFork>> {
                if !self.config.supports_fork {
                    return None;
                }
                struct TestExternalSessionFork {
                    config: TestExternalAgentConfig,
                    source: acp_v2::SessionId,
                }
                impl acp_thread::AgentSessionFork for TestExternalSessionFork {
                    fn run(
                        &self,
                        work_dirs: PathList,
                        title: SharedString,
                        _cx: &mut App,
                    ) -> Task<Result<acp_v2::SessionId>> {
                        let mut calls = self.config.fork_calls.lock();
                        let index = calls.len();
                        calls.push((self.source.clone(), work_dirs, title));
                        Task::ready(Ok(acp_v2::SessionId::new(format!(
                            "{}-fork-{index}",
                            self.source.0
                        ))))
                    }
                }
                Some(Rc::new(TestExternalSessionFork {
                    config: self.config.clone(),
                    source: session_id.clone(),
                }))
            }

            fn should_close_sessions_on_release(&self) -> bool {
                false
            }

            fn close_session(
                self: Rc<Self>,
                _session_id: &acp_v2::SessionId,
                _cx: &mut App,
            ) -> Task<Result<()>> {
                self.config
                    .close_session_count
                    .fetch_add(1, Ordering::SeqCst);
                Task::ready(Ok(()))
            }

            fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
                &[]
            }

            fn auth_status(&self) -> Option<watch::Receiver<Option<acp_v2::AuthStatusResponse>>> {
                self.auth_status.as_ref().map(|(_, rx)| rx.clone())
            }

            fn authenticate(
                &self,
                _method: acp_v2::AuthMethodId,
                _cx: &mut App,
            ) -> Task<Result<()>> {
                Task::ready(Ok(()))
            }

            fn prompt(
                &self,
                params: acp_v2::PromptRequest,
                cx: &mut App,
            ) -> Task<Result<agent_client_protocol::v1::schema::PromptResponse>> {
                let text = params
                    .prompt
                    .iter()
                    .filter_map(|block| match block {
                        acp_v2::ContentBlock::Text(text) => Some(text.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                self.config.received_prompts.lock().push(text);
                if let Some((started_tx, hold_rx)) = self.config.prompt_gate.clone() {
                    return cx.spawn(async move |_| {
                        started_tx.send(()).await.ok();
                        let _ = hold_rx.recv().await;
                        Ok(agent_client_protocol::v1::schema::PromptResponse::new(
                            agent_client_protocol::v1::schema::StopReason::EndTurn,
                        ))
                    });
                }
                Task::ready(Ok(agent_client_protocol::v1::schema::PromptResponse::new(
                    agent_client_protocol::v1::schema::StopReason::EndTurn,
                )))
            }

            fn cancel(&self, _session_id: &acp_v2::SessionId, _cx: &mut App) -> Result<()> {
                Ok(())
            }

            fn session_config_options(
                &self,
                session_id: &acp_v2::SessionId,
                _cx: &App,
            ) -> Option<Rc<dyn acp_thread::AgentSessionConfigOptions>> {
                let options = self.session_options.borrow().get(session_id)?.clone();
                Some(Rc::new(TestExternalConfigOptions {
                    config: self.config.clone(),
                    options,
                }))
            }

            fn into_any(self: Rc<Self>) -> Rc<dyn std::any::Any> {
                self
            }
        }

        fn install_custom_agent(id: &str, cx: &mut App) {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |content| {
                    content.agent_servers.get_or_insert_default().insert(
                        id.to_string(),
                        settings::CustomAgentServerSettings::Custom {
                            path: PathBuf::from("/usr/bin/fake-agent"),
                            args: Vec::new(),
                            env: Default::default(),
                            default_mode: None,
                            default_config_options: Default::default(),
                            favorite_config_option_values: Default::default(),
                        },
                    );
                });
            });
        }

        async fn setup_panel_with_fs(
            cx: &mut TestAppContext,
            fs: Arc<FakeFs>,
            roots: &[&str],
            with_trust: bool,
            wait_for_git_scan: bool,
        ) -> (
            Entity<Project>,
            Entity<Workspace>,
            Entity<AgentPanel>,
            VisualTestContext,
        ) {
            let paths = roots.iter().map(Path::new).collect::<Vec<_>>();
            let project = if with_trust {
                Project::test_with_worktree_trust(fs, paths, cx).await
            } else {
                Project::test(fs, paths, cx).await
            };
            if wait_for_git_scan {
                project
                    .update(cx, |project, cx| project.git_scans_complete(cx))
                    .await;
            }
            let multi_workspace =
                cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
            let workspace = multi_workspace
                .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
                .expect("workspace");
            workspace.update(cx, |workspace, _| {
                workspace.set_random_database_id();
            });
            let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);
            cx.update(|_, cx| {
                cx.update_flags(
                    false,
                    vec![
                        <CreateThreadToolFeatureFlag as feature_flags::FeatureFlag>::NAME
                            .to_string(),
                    ],
                );
            });
            let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
                let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
                workspace.add_panel(panel.clone(), window, cx);
                panel
            });
            (project, workspace, panel, cx)
        }

        fn init_panel_test(cx: &mut TestAppContext, with_trust: bool) -> Arc<FakeFs> {
            init_test(cx);
            cx.update(|cx| {
                agent::ThreadStore::init_global(cx);
                language_model::LanguageModelRegistry::test(cx);
                if with_trust {
                    project::trusted_worktrees::init(HashMap::default(), cx);
                }
            });
            let fs = FakeFs::new(cx.executor());
            cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
            fs
        }

        async fn setup_panel(
            cx: &mut TestAppContext,
            roots: &[&str],
            with_trust: bool,
        ) -> (
            Arc<FakeFs>,
            Entity<Project>,
            Entity<Workspace>,
            Entity<AgentPanel>,
            VisualTestContext,
        ) {
            let fs = init_panel_test(cx, with_trust);
            for root in roots {
                fs.insert_tree(*root, json!({ "file.txt": "" })).await;
            }
            let (project, workspace, panel, cx) =
                setup_panel_with_fs(cx, fs.clone(), roots, with_trust, false).await;
            (fs, project, workspace, panel, cx)
        }

        async fn connect_agent(
            panel: &Entity<AgentPanel>,
            config: TestExternalAgentConfig,
            cx: &mut VisualTestContext,
        ) -> Option<agent_servers::AcpMcpServer> {
            let agent_id = config.agent_id.clone();
            cx.update(|_, cx| install_custom_agent(agent_id.0.as_ref(), cx));
            cx.run_until_parked();
            LAST_CAPTURED_MCP_SERVER.with(|slot| *slot.borrow_mut() = None);
            let entry = panel.update(cx, |panel, cx| {
                let server = Rc::new(TestExternalAgentServer(config));
                panel.connection_store().update(cx, |store, cx| {
                    store.request_connection(Agent::Custom { id: agent_id }, server, cx)
                })
            });
            entry
                .read_with(cx, |entry, _| entry.wait_for_connection())
                .await
                .expect("connect test external agent");
            cx.run_until_parked();
            LAST_CAPTURED_MCP_SERVER.with(|slot| slot.borrow_mut().take())
        }

        async fn schedule_thread(
            server: &agent_servers::AcpMcpServer,
            agent: &str,
            title: &str,
            prompt: &str,
            model: Option<&str>,
            cx: &mut VisualTestContext,
        ) -> (ThreadId, Value) {
            let mut args = json!({ "agent": agent, "title": title, "prompt": prompt });
            if let Some(model) = model {
                args["model"] = json!(model);
            }
            let value = call_tool_ok(
                server,
                CreateThreadTool::NAME,
                Some(args),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(value["structuredContent"]["status"], "scheduled");
            let thread_id = serde_json::from_value(value["structuredContent"]["thread_id"].clone())
                .expect("scheduled thread_id");
            (thread_id, value)
        }

        fn set_worktree_trust(
            project: &Entity<Project>,
            worktree_ids: &[project::WorktreeId],
            trusted: bool,
            cx: &mut VisualTestContext,
        ) {
            let worktree_store = project.read_with(cx, |project, _| project.worktree_store());
            cx.update(|_, cx| {
                let trust_store = TrustedWorktrees::try_get_global(cx).expect("trust store");
                trust_store.update(cx, |store, cx| {
                    let paths: HashSet<_> = worktree_ids
                        .iter()
                        .copied()
                        .map(PathTrust::Worktree)
                        .collect();
                    if trusted {
                        store.trust(&worktree_store, paths, cx);
                    } else {
                        store.restrict(worktree_store.downgrade(), paths, cx);
                    }
                });
            });
        }

        #[gpui::test]
        async fn test_external_mcp_end_to_end_list_agents_list_models_and_create_thread(
            cx: &mut TestAppContext,
        ) {
            let (_fs, _project, _workspace, panel, mut cx) =
                setup_panel(cx, &["/project"], false).await;

            let codex = TestExternalAgentConfig::new("codex-acp");
            let claude = TestExternalAgentConfig::new("claude-acp");
            let server = connect_agent(&panel, codex, &mut cx)
                .await
                .expect("AgentConnectionStore should attach AcpMcpServer when flag is enabled");
            connect_agent(&panel, claude.clone(), &mut cx).await;
            assert_eq!(server.name.as_ref(), "zed");
            assert_eq!(server.server_id.as_ref(), "zed");

            panel.update(&mut cx, |panel, _| {
                panel.set_selected_agent_for_tests(Agent::Custom {
                    id: AgentId::new("codex-acp"),
                });
            });

            // 1. list_agents accepts omitted/null/empty arguments and returns sorted agents
            for args in [None, Some(Value::Null), Some(json!({}))] {
                let agents_val =
                    call_tool_ok(&server, ListAgentsTool::NAME, args, &mut cx.to_async()).await;
                let agents = agents_val["structuredContent"]["agents"]
                    .as_array()
                    .expect("agents");
                let agent_names: Vec<String> = agents
                    .iter()
                    .filter_map(|entry| entry["name"].as_str().map(|name| name.to_lowercase()))
                    .collect();
                let mut sorted_names = agent_names.clone();
                sorted_names.sort();
                assert_eq!(agent_names, sorted_names);
                let agent_ids: Vec<&str> = agents
                    .iter()
                    .filter_map(|entry| entry["id"].as_str())
                    .collect();
                for expected in ["claude-acp", "codex-acp", agent::ZED_AGENT_ID.as_ref()] {
                    assert!(agent_ids.contains(&expected));
                }
            }

            // 2. list_models via session/options creates zero sessions
            let models_val = call_tool_ok(
                &server,
                ListModelsTool::NAME,
                Some(json!({ "agent": "claude-acp" })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(
                models_val["structuredContent"],
                json!({
                    "agent": "claude-acp",
                    "models": [
                        { "id": "claude-sonnet", "name": "Claude Sonnet" },
                        { "id": "claude-opus", "name": "Claude Opus" }
                    ]
                })
            );
            assert_eq!(claude.new_session_count.load(Ordering::SeqCst), 0);

            // Blank input fields (including blank model) are rejected up front
            call_tool_err_contains(
                &server,
                CreateThreadTool::NAME,
                Some(json!({
                    "agent": "claude-acp",
                    "title": "Blank model",
                    "prompt": "Run",
                    "model": "   "
                })),
                "`model` must not be empty",
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(claude.new_session_count.load(Ordering::SeqCst), 0);

            // 3. create_thread applies model, submits prompt, preserves title & selected_agent
            let (thread_id, create_val) = schedule_thread(
                &server,
                "claude-acp",
                "Investigate tests",
                "Find the root cause.",
                Some("claude-opus"),
                &mut cx,
            )
            .await;
            cx.run_until_parked();

            assert_eq!(create_val["structuredContent"]["agent_id"], "claude-acp");
            assert_eq!(
                create_val["structuredContent"]["requested_model"],
                "claude-opus"
            );
            assert_eq!(claude.set_model_calls.lock().as_slice(), &["claude-opus"]);
            assert_eq!(
                claude.received_prompts.lock().as_slice(),
                &["Find the root cause."]
            );

            let view = panel.read_with(&cx, |panel, cx| {
                assert_eq!(panel.retained_threads().len(), 1);
                assert_eq!(
                    panel.selected_agent(cx),
                    Agent::Custom {
                        id: AgentId::new("codex-acp")
                    }
                );
                panel.retained_threads()[&thread_id].clone()
            });
            let root_tv = view
                .read_with(&cx, |view, _| view.root_thread_view())
                .expect("root thread view");
            let root_thread = view
                .read_with(&cx, |view, cx| view.root_thread(cx))
                .expect("root thread");

            let check_title = |cx: &mut VisualTestContext| {
                assert_eq!(
                    view.read_with(cx, |view, cx| view.title(cx)),
                    "Investigate tests"
                );
                cx.update(|_, cx| {
                    let metadata = ThreadMetadataStore::global(cx)
                        .read(cx)
                        .entry(thread_id)
                        .expect("metadata");
                    assert_eq!(
                        metadata.title_override.as_deref(),
                        Some("Investigate tests")
                    );
                    assert_eq!(metadata.display_title().as_ref(), "Investigate tests");
                });
                assert_eq!(
                    root_tv.read_with(cx, |tv, cx| tv.title_editor.read(cx).text(cx)),
                    "Investigate tests"
                );
            };
            check_title(&mut cx);
            root_thread.update(&mut cx, |thread, cx| {
                thread.set_provisional_title("Agent-generated title".into(), cx);
            });
            cx.run_until_parked();
            check_title(&mut cx);
        }

        #[gpui::test]
        async fn test_external_create_thread_model_edges_and_v2_abandonment_close(
            cx: &mut TestAppContext,
        ) {
            let (_fs, _project, _workspace, panel, mut cx) =
                setup_panel(cx, &["/project"], false).await;

            let server = connect_agent(&panel, TestExternalAgentConfig::new("codex-acp"), &mut cx)
                .await
                .expect("mcp server");

            let bad_model = TestExternalAgentConfig::new("agent-bad-model");
            let mut normalized = TestExternalAgentConfig::new("agent-normalized");
            normalized.normalize_to = Some("claude-sonnet");
            let mut read_only = TestExternalAgentConfig::new("agent-readonly");
            read_only.read_only = true;
            let (drop_started_tx, drop_started_rx) = async_channel::bounded(1);
            let (drop_release_tx, drop_release_rx) = async_channel::bounded(1);
            let mut slow_drop = TestExternalAgentConfig::new("agent-slow-drop");
            slow_drop.set_config_gate = Some((drop_started_tx, drop_release_rx));

            for config in [
                bad_model.clone(),
                normalized.clone(),
                read_only.clone(),
                slow_drop.clone(),
            ] {
                connect_agent(&panel, config, &mut cx).await;
            }

            schedule_thread(
                &server,
                "agent-bad-model",
                "Bad model",
                "Never run",
                Some("nonexistent"),
                &mut cx,
            )
            .await;
            cx.run_until_parked();
            assert_eq!(bad_model.close_session_count.load(Ordering::SeqCst), 1);
            assert!(bad_model.received_prompts.lock().is_empty());

            schedule_thread(
                &server,
                "agent-bad-model",
                "Active model",
                "Run on active",
                Some("claude-sonnet"),
                &mut cx,
            )
            .await;
            cx.run_until_parked();
            assert!(bad_model.set_model_calls.lock().is_empty());
            assert_eq!(
                bad_model.received_prompts.lock().as_slice(),
                &["Run on active"]
            );

            schedule_thread(
                &server,
                "agent-normalized",
                "Normalized",
                "Never run",
                Some("claude-opus"),
                &mut cx,
            )
            .await;
            cx.run_until_parked();
            assert_eq!(normalized.close_session_count.load(Ordering::SeqCst), 1);
            assert!(normalized.received_prompts.lock().is_empty());

            schedule_thread(
                &server,
                "agent-readonly",
                "Readonly",
                "Never run",
                Some("claude-opus"),
                &mut cx,
            )
            .await;
            cx.run_until_parked();
            assert!(read_only.set_model_calls.lock().is_empty());
            assert_eq!(read_only.close_session_count.load(Ordering::SeqCst), 1);
            assert!(read_only.received_prompts.lock().is_empty());

            let (drop_id, _) = schedule_thread(
                &server,
                "agent-slow-drop",
                "Abandoned launch",
                "Must never submit",
                Some("claude-opus"),
                &mut cx,
            )
            .await;
            drop_started_rx
                .recv()
                .await
                .expect("set_config_option started");
            panel.update_in(&mut cx, |panel, window, cx| {
                panel.remove_thread_without_activating_draft(drop_id, window, cx);
            });
            let _ = drop_release_tx.send(()).await;
            cx.run_until_parked();
            assert_eq!(slow_drop.close_session_count.load(Ordering::SeqCst), 1);
            assert!(slow_drop.received_prompts.lock().is_empty());
        }

        #[gpui::test]
        async fn test_external_unauthenticated_and_native_model_errors_never_submit(
            cx: &mut TestAppContext,
        ) {
            let (_fs, _project, _workspace, panel, mut cx) =
                setup_panel(cx, &["/project"], false).await;

            let server = connect_agent(&panel, TestExternalAgentConfig::new("codex-acp"), &mut cx)
                .await
                .expect("mcp server");
            let unauth = TestExternalAgentConfig::new("agent-unauth");
            unauth.unauthenticated.store(true, Ordering::SeqCst);
            connect_agent(&panel, unauth.clone(), &mut cx).await;

            call_tool_err_contains(
                &server,
                ListModelsTool::NAME,
                Some(json!({ "agent": "agent-unauth" })),
                "Authentication required",
                &mut cx.to_async(),
            )
            .await;

            schedule_thread(
                &server,
                "agent-unauth",
                "Unauth",
                "Never submit",
                None,
                &mut cx,
            )
            .await;
            cx.run_until_parked();
            assert_eq!(unauth.new_session_count.load(Ordering::SeqCst), 0);
            assert!(unauth.received_prompts.lock().is_empty());

            // Bad native model follows the same uniform path as external agents:
            // schedules and lands in LoadError inside new_session_with_options without submitting.
            let (bad_native_id, _) = schedule_thread(
                &server,
                agent::ZED_AGENT_ID.as_ref(),
                "Bad native model",
                "Run",
                Some("fake/does-not-exist"),
                &mut cx,
            )
            .await;
            cx.run_until_parked();
            let bad_native_view = panel
                .read_with(&cx, |panel, _| {
                    panel.retained_threads().get(&bad_native_id).cloned()
                })
                .expect("bad native thread view");
            bad_native_view.read_with(&cx, |view, _| {
                assert!(view.root_thread_view().is_none());
                assert!(!view.is_loading());
            });

            // Native Zed Agent with no default model opens without silently choosing a model.
            cx.update(|_, cx| {
                language_model::LanguageModelRegistry::global(cx)
                    .update(cx, |registry, cx| registry.set_default_model(None, cx));
            });
            let (no_default_id, _) = schedule_thread(
                &server,
                agent::ZED_AGENT_ID.as_ref(),
                "No default",
                "Run",
                None,
                &mut cx,
            )
            .await;
            cx.run_until_parked();
            let no_default_view = panel
                .read_with(&cx, |panel, _| {
                    panel.retained_threads().get(&no_default_id).cloned()
                })
                .expect("no-default native thread view");
            no_default_view.read_with(&cx, |view, cx| {
                let native_thread = view.as_native_thread(cx).expect("native thread");
                assert!(native_thread.read(cx).model().is_none());
            });
        }

        #[gpui::test]
        async fn test_external_mcp_uniform_restriction_same_session_unlock_and_empty_workspace(
            cx: &mut TestAppContext,
        ) {
            let (fs, project, _workspace, panel, mut cx) =
                setup_panel(cx, &["/project"], true).await;

            let server = connect_agent(&panel, TestExternalAgentConfig::new("codex-acp"), &mut cx)
                .await
                .expect("mcp server");
            let claude = TestExternalAgentConfig::new("claude-acp");
            connect_agent(&panel, claude.clone(), &mut cx).await;

            for (tool, args) in [
                (ListAgentsTool::NAME, None),
                (ListModelsTool::NAME, Some(json!({ "agent": "Zed Agent" }))),
                (ListModelsTool::NAME, Some(json!({ "agent": "claude-acp" }))),
                (
                    CreateThreadTool::NAME,
                    Some(json!({ "agent": "Zed Agent", "title": "Blocked", "prompt": "No" })),
                ),
                (
                    CreateThreadTool::NAME,
                    Some(json!({ "agent": "claude-acp", "title": "Blocked", "prompt": "No" })),
                ),
            ] {
                call_tool_err_contains(
                    &server,
                    tool,
                    args,
                    RESTRICTED_WORKSPACE_ERROR,
                    &mut cx.to_async(),
                )
                .await;
            }
            assert_eq!(claude.new_session_count.load(Ordering::SeqCst), 0);
            assert_eq!(claude.preview_options_count.load(Ordering::SeqCst), 0);

            let worktree_id = project.read_with(&cx, |project, cx| {
                project
                    .visible_worktrees(cx)
                    .next()
                    .expect("worktree")
                    .read(cx)
                    .id()
            });
            set_worktree_trust(&project, &[worktree_id], true, &mut cx);

            let agents =
                call_tool_ok(&server, ListAgentsTool::NAME, None, &mut cx.to_async()).await;
            assert!(
                agents["structuredContent"]["agents"]
                    .as_array()
                    .unwrap()
                    .len()
                    >= 2
            );
            call_tool_ok(
                &server,
                ListModelsTool::NAME,
                Some(json!({ "agent": "Zed Agent" })),
                &mut cx.to_async(),
            )
            .await;
            let claude_models = call_tool_ok(
                &server,
                ListModelsTool::NAME,
                Some(json!({ "agent": "claude-acp" })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(
                claude_models["structuredContent"]["models"]
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
            assert_eq!(claude.preview_options_count.load(Ordering::SeqCst), 1);

            let empty_project = Project::test(fs, [], &mut cx).await;
            let err = cx
                .update(|_, cx| ensure_workspace_trusted(&empty_project, cx))
                .expect_err("empty workspace should be rejected");
            assert!(err.to_string().contains("open workspace folder"));
        }

        #[gpui::test]
        async fn test_external_mcp_active_trust_detection_and_multi_root(cx: &mut TestAppContext) {
            let (_fs, project, _workspace, panel, mut cx) =
                setup_panel(cx, &["/root-a", "/root-b"], false).await;
            let worktree_store = project.read_with(&cx, |project, _| project.worktree_store());
            let worktree_ids: Vec<_> = project.read_with(&cx, |project, cx| {
                project
                    .visible_worktrees(cx)
                    .map(|worktree| worktree.read(cx).id())
                    .collect()
            });
            assert_eq!(worktree_ids.len(), 2);

            let restricted_events = Rc::new(RefCell::new(Vec::new()));
            let _trust_sub = cx.update(|_, cx| {
                project::trusted_worktrees::init(HashMap::default(), cx);
                track_worktree_trust(worktree_store.clone(), None, None, None, cx);
                let trust_store = TrustedWorktrees::try_get_global(cx).expect("trust store");
                let restricted_events = restricted_events.clone();
                cx.subscribe(&trust_store, move |_, event, _| {
                    if let TrustedWorktreesEvent::Restricted(_, paths) = event {
                        restricted_events.borrow_mut().extend(paths.iter().cloned());
                    }
                })
            });
            assert!(!cx.update(|_, cx| {
                TrustedWorktrees::has_restricted_worktrees(&worktree_store, cx)
            }));

            let server = connect_agent(&panel, TestExternalAgentConfig::new("codex-acp"), &mut cx)
                .await
                .expect("mcp server");

            call_tool_err_contains(
                &server,
                ListAgentsTool::NAME,
                None,
                RESTRICTED_WORKSPACE_ERROR,
                &mut cx.to_async(),
            )
            .await;
            let recorded = cx.update(|_, cx| {
                TrustedWorktrees::try_get_global(cx)
                    .expect("trust store")
                    .read(cx)
                    .restricted_worktrees_for_store(&worktree_store)
            });
            assert_eq!(recorded.len(), 2);
            for id in &worktree_ids {
                assert!(recorded.contains(id));
                assert!(
                    restricted_events
                        .borrow()
                        .contains(&PathTrust::Worktree(*id))
                );
            }

            set_worktree_trust(&project, &[worktree_ids[0]], true, &mut cx);
            call_tool_err_contains(
                &server,
                ListAgentsTool::NAME,
                None,
                RESTRICTED_WORKSPACE_ERROR,
                &mut cx.to_async(),
            )
            .await;
            set_worktree_trust(&project, &[worktree_ids[1]], true, &mut cx);
            call_tool_ok(&server, ListAgentsTool::NAME, None, &mut cx.to_async()).await;
        }

        #[gpui::test]
        async fn test_external_mcp_trust_revocation_during_model_preview(cx: &mut TestAppContext) {
            let (_fs, project, _workspace, panel, mut cx) =
                setup_panel(cx, &["/project"], true).await;
            let worktree_id = project.read_with(&cx, |project, cx| {
                project
                    .visible_worktrees(cx)
                    .next()
                    .expect("worktree")
                    .read(cx)
                    .id()
            });

            let server = connect_agent(&panel, TestExternalAgentConfig::new("codex-acp"), &mut cx)
                .await
                .expect("mcp server");

            set_worktree_trust(&project, &[worktree_id], true, &mut cx);
            let (connect_started_tx, connect_started_rx) = async_channel::bounded(1);
            let (connect_release_tx, connect_release_rx) = async_channel::bounded(1);
            let mut slow_preview = TestExternalAgentConfig::new("slow-preview-acp");
            slow_preview.connect_gate = Some((connect_started_tx, connect_release_rx));
            cx.update(|_, cx| install_custom_agent("slow-preview-acp", cx));
            cx.run_until_parked();
            panel.update(&mut cx, |panel, cx| {
                panel.connection_store().update(cx, |store, cx| {
                    store.request_connection(
                        Agent::Custom {
                            id: AgentId::new("slow-preview-acp"),
                        },
                        Rc::new(TestExternalAgentServer(slow_preview.clone())),
                        cx,
                    )
                })
            });
            connect_started_rx.recv().await.expect("connect started");

            let list_models_task = (server.handler)(
                McpRequest {
                    method: "tools/call".to_string(),
                    params: Some(call_params(
                        ListModelsTool::NAME,
                        Some(json!({ "agent": "slow-preview-acp" })),
                    )),
                },
                None,
                &mut cx.to_async(),
            );
            cx.run_until_parked();
            set_worktree_trust(&project, &[worktree_id], false, &mut cx);
            connect_release_tx.send(()).await.expect("unblock connect");

            let McpOutcome::Result(revoked_preview) =
                list_models_task.await.expect("revoked preview")
            else {
                panic!("expected tool result");
            };
            assert_eq!(revoked_preview["isError"], true);
            assert!(
                revoked_preview["content"][0]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains(RESTRICTED_WORKSPACE_ERROR))
            );
            assert_eq!(slow_preview.preview_options_count.load(Ordering::SeqCst), 0);
        }

        #[gpui::test]
        async fn test_external_mcp_create_thread_worktree_cancel_clears_workspace_indicator(
            cx: &mut TestAppContext,
        ) {
            let fs = init_panel_test(cx, false);
            fs.insert_tree(
                "/root",
                json!({
                    "project": {
                        ".git": {},
                        "src": { "main.rs": "fn main() {}" },
                    },
                }),
            )
            .await;
            let (_project, workspace, panel, mut cx) =
                setup_panel_with_fs(cx, fs, &["/root/project"], false, true).await;

            let claude = TestExternalAgentConfig::new("claude-acp");
            let _register_new_workspace_panels = cx.update(|_, cx| {
                let claude = claude.clone();
                cx.observe_new(move |workspace: &mut Workspace, window, cx| {
                    if let Some(window) = window {
                        let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
                        let claude = claude.clone();
                        panel.update(cx, |panel, cx| {
                            panel.connection_store().update(cx, |store, cx| {
                                store.request_connection(
                                    Agent::Custom {
                                        id: AgentId::new("claude-acp"),
                                    },
                                    Rc::new(TestExternalAgentServer(claude)),
                                    cx,
                                );
                            });
                        });
                        workspace.add_panel(panel, window, cx);
                    }
                })
            });

            let server = connect_agent(&panel, TestExternalAgentConfig::new("codex-acp"), &mut cx)
                .await
                .expect("mcp server");
            connect_agent(&panel, claude.clone(), &mut cx).await;

            let (abort_handle, abort_registration) = futures::future::AbortHandle::new_pair();
            let aborted = Arc::new(AtomicBool::new(false));
            let _subscription = workspace.update_in(&mut cx, |workspace, window, cx| {
                let aborted = aborted.clone();
                let abort_handle = abort_handle.clone();
                cx.subscribe_in(
                    &workspace.weak_handle().upgrade().unwrap(),
                    window,
                    move |workspace, _emitter, event: &workspace::Event, window, cx| {
                        if matches!(event, workspace::Event::WorktreeCreationChanged)
                            && workspace.active_worktree_creation().label.is_some()
                            && !aborted.swap(true, Ordering::SeqCst)
                        {
                            let abort_handle = abort_handle.clone();
                            cx.defer_in(window, move |_, _, _| {
                                abort_handle.abort();
                            });
                        }
                    },
                )
            });

            let mut async_cx = cx.to_async();
            let handler_task = (server.handler)(
                McpRequest {
                    method: "tools/call".to_string(),
                    params: Some(call_params(
                        CreateThreadTool::NAME,
                        Some(json!({
                            "agent": "claude-acp",
                            "title": "Cancelled worktree thread",
                            "prompt": "Must not run after cancel",
                            "use_new_worktree": true,
                            "worktree_name": "acp-cancel-wt"
                        })),
                    )),
                },
                None,
                &mut async_cx,
            );
            let aborted_result =
                futures::future::Abortable::new(handler_task, abort_registration).await;
            assert!(
                matches!(aborted_result, Err(futures::future::Aborted)),
                "expected MCP handler to be aborted mid-worktree creation"
            );
            assert!(aborted.load(Ordering::SeqCst));
            cx.run_until_parked();

            let label_after_cancel = workspace.read_with(&cx, |workspace, _| {
                workspace.active_worktree_creation().label.clone()
            });
            let followup = call_tool(
                &server,
                CreateThreadTool::NAME,
                Some(json!({
                    "agent": "claude-acp",
                    "title": "Follow-up worktree thread",
                    "prompt": "Follow-up prompt",
                    "use_new_worktree": true,
                    "worktree_name": "acp-followup-wt"
                })),
                &mut cx.to_async(),
            )
            .await;
            cx.run_until_parked();

            assert_eq!(
                label_after_cancel, None,
                "cancelled external MCP create_thread must clear active_worktree_creation; follow-up was: {followup}"
            );
            assert_eq!(
                followup["isError"], false,
                "follow-up create_thread(use_new_worktree=true) must succeed after cancellation, got: {followup}"
            );
            assert_eq!(
                claude.received_prompts.lock().as_slice(),
                &["Follow-up prompt"],
                "follow-up thread should submit its prompt and cancelled thread must not"
            );
        }

        #[gpui::test]
        async fn test_external_mcp_fork_thread_calling_session_and_explicit_thread_id(
            cx: &mut TestAppContext,
        ) {
            let (_fs, project, _workspace, panel, mut cx) =
                setup_panel(cx, &["/project"], false).await;
            let claude = TestExternalAgentConfig::new("claude-acp");
            let server = connect_agent(&panel, claude.clone(), &mut cx)
                .await
                .expect("mcp server");

            let project_paths = project.read_with(&cx, |project, cx| project.default_path_list(cx));
            let source_thread_id = ThreadId::new();
            let source_session_id = acp_v2::SessionId::new("calling-sess-1");
            let source_timestamp = chrono::Utc::now() - chrono::Duration::minutes(15);
            cx.update(|_, cx| {
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    store.save(
                        ThreadMetadata {
                            thread_id: source_thread_id,
                            session_id: Some(source_session_id.clone()),
                            agent_id: AgentId::new("claude-acp"),
                            title: Some("Original thread".into()),
                            title_override: None,
                            updated_at: source_timestamp,
                            created_at: Some(source_timestamp),
                            interacted_at: Some(source_timestamp),
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: None,
                            archived: false,
                        },
                        cx,
                    );
                });
            });

            // 1. Fork calling session without prompt: creates sidebar fork only ("forked")
            // and keeps source's timestamp so it stays beside the source.
            let idle_fork = call_tool_with_session(
                &server,
                ForkThreadTool::NAME,
                Some(json!({})),
                Some(source_session_id.clone()),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(idle_fork["isError"], false, "got {idle_fork}");
            let idle_structured = &idle_fork["structuredContent"];
            assert_eq!(idle_structured["status"], "forked");
            assert_eq!(
                idle_structured["source_thread_id"],
                source_thread_id.to_key_string()
            );
            assert_eq!(idle_structured["title"], "Original thread (fork1)");
            assert_eq!(idle_structured["agent_id"], "claude-acp");
            let idle_fork_id = ThreadId::parse(
                idle_structured["thread_id"]
                    .as_str()
                    .expect("fork thread_id"),
            )
            .expect("valid uuid");
            assert!(claude.loaded_sessions.lock().is_empty());
            assert!(claude.received_prompts.lock().is_empty());
            cx.read(|cx| {
                let entry = ThreadMetadataStore::global(cx)
                    .read(cx)
                    .entry(idle_fork_id)
                    .expect("saved fork metadata");
                assert_eq!(
                    entry.session_id.as_ref().map(|id| id.0.as_ref()),
                    Some("calling-sess-1-fork-0")
                );
                assert_eq!(entry.display_title().as_ref(), "Original thread (fork1)");
                assert_eq!(entry.updated_at, source_timestamp);
                assert_eq!(entry.interacted_at, Some(source_timestamp));
            });

            // 2. Fork calling session with explicit title + prompt ("scheduled"):
            // loads the forked session in the background, submits the prompt,
            // and updates timestamps so it sorts as most recent.
            let active_fork = call_tool_with_session(
                &server,
                ForkThreadTool::NAME,
                Some(json!({
                    "title": "Alternative approach",
                    "prompt": "Try approach B"
                })),
                Some(source_session_id.clone()),
                &mut cx.to_async(),
            )
            .await;
            cx.run_until_parked();
            assert_eq!(active_fork["isError"], false, "got {active_fork}");
            let active_structured = &active_fork["structuredContent"];
            assert_eq!(active_structured["status"], "scheduled");
            assert_eq!(active_structured["title"], "Alternative approach");
            let active_fork_id = ThreadId::parse(
                active_structured["thread_id"]
                    .as_str()
                    .expect("active fork thread_id"),
            )
            .expect("valid uuid");
            cx.read(|cx| {
                let entry = ThreadMetadataStore::global(cx)
                    .read(cx)
                    .entry(active_fork_id)
                    .expect("saved active fork metadata");
                assert!(entry.updated_at > source_timestamp);
                assert!(entry.interacted_at.is_some_and(|ts| ts > source_timestamp));
            });
            let listed = call_tool_with_session(
                &server,
                ListThreadsTool::NAME,
                Some(json!({})),
                Some(source_session_id.clone()),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(
                listed["structuredContent"]["threads"][0]["thread_id"],
                active_fork_id.to_key_string(),
                "prompted fork must sort at the top of list_threads"
            );
            assert_eq!(
                *claude.loaded_sessions.lock(),
                vec![acp_v2::SessionId::new("calling-sess-1-fork-1")]
            );
            assert_eq!(
                *claude.received_prompts.lock(),
                vec!["Try approach B".to_string()]
            );

            // 3. Fork by explicit thread_id (without calling_session_id).
            let explicit_fork = call_tool_with_session(
                &server,
                ForkThreadTool::NAME,
                Some(json!({
                    "thread_id": active_fork_id.to_key_string(),
                    "title": "Fork of fork"
                })),
                None,
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(explicit_fork["isError"], false, "got {explicit_fork}");
            assert_eq!(explicit_fork["structuredContent"]["status"], "forked");
            assert_eq!(
                explicit_fork["structuredContent"]["source_thread_id"],
                active_fork_id.to_key_string()
            );
            assert_eq!(explicit_fork["structuredContent"]["title"], "Fork of fork");
        }

        #[gpui::test]
        async fn test_external_mcp_fork_thread_errors_and_isolation(cx: &mut TestAppContext) {
            let (_fs, project, _workspace, panel, mut cx) =
                setup_panel(cx, &["/project"], false).await;
            let mut no_fork = TestExternalAgentConfig::new("no-fork-acp");
            no_fork.supports_fork = false;
            let server = connect_agent(&panel, no_fork, &mut cx)
                .await
                .expect("mcp server");

            let project_paths = project.read_with(&cx, |project, cx| project.default_path_list(cx));
            let no_fork_thread_id = ThreadId::new();
            let other_project_thread_id = ThreadId::new();
            let remote_thread_id = ThreadId::new();
            cx.update(|_, cx| {
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    store.save(
                        ThreadMetadata {
                            thread_id: no_fork_thread_id,
                            session_id: Some(acp_v2::SessionId::new("no-fork-sess")),
                            agent_id: AgentId::new("no-fork-acp"),
                            title: Some("No fork".into()),
                            title_override: None,
                            updated_at: chrono::Utc::now(),
                            created_at: Some(chrono::Utc::now()),
                            interacted_at: None,
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: None,
                            archived: false,
                        },
                        cx,
                    );
                    store.save(
                        ThreadMetadata {
                            thread_id: other_project_thread_id,
                            session_id: Some(acp_v2::SessionId::new("other-proj-sess")),
                            agent_id: AgentId::new("no-fork-acp"),
                            title: Some("Other repo".into()),
                            title_override: None,
                            updated_at: chrono::Utc::now(),
                            created_at: Some(chrono::Utc::now()),
                            interacted_at: None,
                            worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[
                                Path::new("/other-repo"),
                            ])),
                            remote_connection: None,
                            archived: false,
                        },
                        cx,
                    );
                    store.save(
                        ThreadMetadata {
                            thread_id: remote_thread_id,
                            session_id: Some(acp_v2::SessionId::new("remote-sess")),
                            agent_id: AgentId::new("no-fork-acp"),
                            title: Some("Remote thread".into()),
                            title_override: None,
                            updated_at: chrono::Utc::now(),
                            created_at: Some(chrono::Utc::now()),
                            interacted_at: None,
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: Some(remote::RemoteConnectionOptions::Mock(
                                remote::MockConnectionOptions { id: 1 },
                            )),
                            archived: false,
                        },
                        cx,
                    );
                });
            });

            // Missing calling session with no explicit thread_id.
            call_tool_err_contains(
                &server,
                ForkThreadTool::NAME,
                Some(json!({})),
                "calling session",
                &mut cx.to_async(),
            )
            .await;

            // Invalid UUID, unknown thread_id, cross-project thread_id, and remote thread_id.
            call_tool_err_contains(
                &server,
                ForkThreadTool::NAME,
                Some(json!({ "thread_id": "not-a-uuid" })),
                "Invalid thread ID",
                &mut cx.to_async(),
            )
            .await;
            call_tool_err_contains(
                &server,
                ForkThreadTool::NAME,
                Some(json!({ "thread_id": ThreadId::new().to_key_string() })),
                "Unknown thread id",
                &mut cx.to_async(),
            )
            .await;
            call_tool_err_contains(
                &server,
                ForkThreadTool::NAME,
                Some(json!({ "thread_id": other_project_thread_id.to_key_string() })),
                "does not belong to the current workspace",
                &mut cx.to_async(),
            )
            .await;
            call_tool_err_contains(
                &server,
                ForkThreadTool::NAME,
                Some(json!({ "thread_id": remote_thread_id.to_key_string() })),
                "remote threads",
                &mut cx.to_async(),
            )
            .await;

            // Agent without fork capability fails cleanly and releases reserved fork title.
            call_tool_err_contains(
                &server,
                ForkThreadTool::NAME,
                Some(json!({ "thread_id": no_fork_thread_id.to_key_string() })),
                "not supported",
                &mut cx.to_async(),
            )
            .await;
            cx.update(|_, cx| {
                let next_title = ThreadMetadataStore::global(cx)
                    .update(cx, |store, _| store.reserve_fork_title("No fork"));
                assert_eq!(
                    next_title.as_ref(),
                    "No fork (fork1)",
                    "failed fork must release its reserved title"
                );
            });
        }

        #[gpui::test]
        async fn test_external_mcp_fork_thread_in_new_worktree(cx: &mut TestAppContext) {
            let fs = init_panel_test(cx, false);
            fs.insert_tree(
                "/root",
                json!({
                    "project": {
                        ".git": {},
                        "src": { "main.rs": "fn main() {}" },
                    },
                }),
            )
            .await;
            let (project, _workspace, panel, mut cx) =
                setup_panel_with_fs(cx, fs, &["/root/project"], false, true).await;

            let claude = TestExternalAgentConfig::new("claude-acp");
            let mut no_fork = TestExternalAgentConfig::new("no-fork-acp");
            no_fork.supports_fork = false;
            let new_workspaces = Arc::new(AtomicUsize::new(0));
            let _register_new_workspace_panels = cx.update(|_, cx| {
                let claude = claude.clone();
                let new_workspaces = new_workspaces.clone();
                cx.observe_new(move |workspace: &mut Workspace, window, cx| {
                    if let Some(window) = window {
                        new_workspaces.fetch_add(1, Ordering::SeqCst);
                        let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
                        let claude = claude.clone();
                        panel.update(cx, |panel, cx| {
                            panel.connection_store().update(cx, |store, cx| {
                                store.request_connection(
                                    Agent::Custom {
                                        id: AgentId::new("claude-acp"),
                                    },
                                    Rc::new(TestExternalAgentServer(claude)),
                                    cx,
                                );
                            });
                        });
                        workspace.add_panel(panel, window, cx);
                    }
                })
            });

            let server = connect_agent(&panel, claude.clone(), &mut cx)
                .await
                .expect("mcp server");
            connect_agent(&panel, no_fork, &mut cx).await;

            let project_paths = project.read_with(&cx, |project, cx| project.default_path_list(cx));
            let claude_thread_id = ThreadId::new();
            let claude_session_id = acp_v2::SessionId::new("wt-fork-src");
            let no_fork_thread_id = ThreadId::new();
            cx.update(|_, cx| {
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    store.save(
                        ThreadMetadata {
                            thread_id: claude_thread_id,
                            session_id: Some(claude_session_id.clone()),
                            agent_id: AgentId::new("claude-acp"),
                            title: Some("Main thread".into()),
                            title_override: None,
                            updated_at: chrono::Utc::now(),
                            created_at: Some(chrono::Utc::now()),
                            interacted_at: None,
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: None,
                            archived: false,
                        },
                        cx,
                    );
                    store.save(
                        ThreadMetadata {
                            thread_id: no_fork_thread_id,
                            session_id: Some(acp_v2::SessionId::new("no-fork-wt-src")),
                            agent_id: AgentId::new("no-fork-acp"),
                            title: Some("Unsupported thread".into()),
                            title_override: None,
                            updated_at: chrono::Utc::now(),
                            created_at: Some(chrono::Utc::now()),
                            interacted_at: None,
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: None,
                            archived: false,
                        },
                        cx,
                    );
                });
            });

            // 1. Unsupported agent fails BEFORE creating any worktree/workspace.
            let workspaces_before = new_workspaces.load(Ordering::SeqCst);
            call_tool_err_contains(
                &server,
                ForkThreadTool::NAME,
                Some(json!({
                    "thread_id": no_fork_thread_id.to_key_string(),
                    "use_new_worktree": true,
                    "worktree_name": "must-not-create-wt"
                })),
                "not supported",
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(
                new_workspaces.load(Ordering::SeqCst),
                workspaces_before,
                "unsupported fork must not create a worktree workspace"
            );

            // 2. Supported agent creates the linked worktree, passes its work_dirs to
            // session/fork, stores metadata against the new worktree, and runs the prompt there.
            let result = call_tool_with_session(
                &server,
                ForkThreadTool::NAME,
                Some(json!({
                    "title": "Worktree fork",
                    "prompt": "Explore in isolated worktree",
                    "use_new_worktree": true,
                    "worktree_name": "acp-fork-wt"
                })),
                Some(claude_session_id),
                &mut cx.to_async(),
            )
            .await;
            cx.run_until_parked();

            assert_eq!(result["isError"], false, "got {result}");
            assert_eq!(result["structuredContent"]["status"], "scheduled");
            assert_eq!(result["structuredContent"]["title"], "Worktree fork");
            let fork_thread_id = ThreadId::parse(
                result["structuredContent"]["thread_id"]
                    .as_str()
                    .expect("fork thread_id"),
            )
            .expect("valid uuid");

            let fork_calls = claude.fork_calls.lock();
            assert_eq!(fork_calls.len(), 1);
            let fork_dir = fork_calls[0]
                .1
                .ordered_paths()
                .next()
                .expect("fork worktree dir");
            assert!(
                fork_dir.to_string_lossy().contains("acp-fork-wt"),
                "expected session/fork cwd in new worktree, got {}",
                fork_dir.display()
            );
            assert_ne!(fork_calls[0].1, project_paths);
            drop(fork_calls);

            cx.read(|cx| {
                let entry = ThreadMetadataStore::global(cx)
                    .read(cx)
                    .entry(fork_thread_id)
                    .expect("saved worktree fork metadata");
                let saved_dir = entry
                    .folder_paths()
                    .ordered_paths()
                    .next()
                    .expect("saved folder path");
                assert!(
                    saved_dir.to_string_lossy().contains("acp-fork-wt"),
                    "expected saved metadata to target new worktree, got {}",
                    saved_dir.display()
                );
            });
            assert_eq!(
                *claude.loaded_sessions.lock(),
                vec![acp_v2::SessionId::new("wt-fork-src-fork-0")]
            );
            assert_eq!(
                *claude.received_prompts.lock(),
                vec!["Explore in isolated worktree".to_string()]
            );
        }

        #[gpui::test]
        async fn test_external_mcp_list_threads_ordering_filtering_and_isolation(
            cx: &mut TestAppContext,
        ) {
            let (_fs, project, _workspace, panel, mut cx) =
                setup_panel(cx, &["/project"], false).await;
            let claude = TestExternalAgentConfig::new("claude-acp");
            let server = connect_agent(&panel, claude, &mut cx)
                .await
                .expect("mcp server");

            let project_paths = project.read_with(&cx, |project, cx| project.default_path_list(cx));
            let now = chrono::Utc::now();
            let older_native_id = ThreadId::new();
            let newer_claude_id = ThreadId::new();
            let calling_session = acp_v2::SessionId::new("list-threads-calling");

            cx.update(|_, cx| {
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    // Included: older native thread.
                    store.save(
                        ThreadMetadata {
                            thread_id: older_native_id,
                            session_id: Some(acp_v2::SessionId::new("native-sess-1")),
                            agent_id: agent::ZED_AGENT_ID.clone(),
                            title: Some("Older native".into()),
                            title_override: None,
                            updated_at: now - chrono::Duration::minutes(10),
                            created_at: Some(now - chrono::Duration::minutes(10)),
                            interacted_at: Some(now - chrono::Duration::minutes(10)),
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: None,
                            archived: false,
                        },
                        cx,
                    );
                    // Included: newer claude thread (the calling session).
                    store.save(
                        ThreadMetadata {
                            thread_id: newer_claude_id,
                            session_id: Some(calling_session.clone()),
                            agent_id: AgentId::new("claude-acp"),
                            title: Some("Raw title".into()),
                            title_override: Some("Current Claude".into()),
                            updated_at: now - chrono::Duration::minutes(20),
                            created_at: Some(now - chrono::Duration::minutes(20)),
                            interacted_at: Some(now - chrono::Duration::minutes(1)),
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: None,
                            archived: false,
                        },
                        cx,
                    );
                    // Excluded: draft (no session_id).
                    store.save(
                        ThreadMetadata {
                            thread_id: ThreadId::new(),
                            session_id: None,
                            agent_id: AgentId::new("claude-acp"),
                            title: Some("Draft".into()),
                            title_override: None,
                            updated_at: now,
                            created_at: Some(now),
                            interacted_at: Some(now),
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: None,
                            archived: false,
                        },
                        cx,
                    );
                    // Excluded: archived.
                    store.save(
                        ThreadMetadata {
                            thread_id: ThreadId::new(),
                            session_id: Some(acp_v2::SessionId::new("archived-sess")),
                            agent_id: AgentId::new("claude-acp"),
                            title: Some("Archived".into()),
                            title_override: None,
                            updated_at: now,
                            created_at: Some(now),
                            interacted_at: Some(now),
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: None,
                            archived: true,
                        },
                        cx,
                    );
                    // Excluded: different workspace.
                    store.save(
                        ThreadMetadata {
                            thread_id: ThreadId::new(),
                            session_id: Some(acp_v2::SessionId::new("other-repo-sess")),
                            agent_id: AgentId::new("claude-acp"),
                            title: Some("Other repo".into()),
                            title_override: None,
                            updated_at: now,
                            created_at: Some(now),
                            interacted_at: Some(now),
                            worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[
                                Path::new("/other-repo"),
                            ])),
                            remote_connection: None,
                            archived: false,
                        },
                        cx,
                    );
                    // Excluded: remote thread.
                    store.save(
                        ThreadMetadata {
                            thread_id: ThreadId::new(),
                            session_id: Some(acp_v2::SessionId::new("remote-list-sess")),
                            agent_id: AgentId::new("claude-acp"),
                            title: Some("Remote".into()),
                            title_override: None,
                            updated_at: now,
                            created_at: Some(now),
                            interacted_at: Some(now),
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: Some(remote::RemoteConnectionOptions::Mock(
                                remote::MockConnectionOptions { id: 1 },
                            )),
                            archived: false,
                        },
                        cx,
                    );
                });
            });

            // Default list: ordered most recent first, excludes draft/archived/other-repo/remote.
            let all = call_tool_with_session(
                &server,
                ListThreadsTool::NAME,
                Some(json!({})),
                Some(calling_session.clone()),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(all["isError"], false, "got {all}");
            assert_eq!(all["structuredContent"]["total"], 2);
            let threads = all["structuredContent"]["threads"]
                .as_array()
                .expect("threads array");
            assert_eq!(threads.len(), 2);
            assert_eq!(threads[0]["thread_id"], newer_claude_id.to_key_string());
            assert_eq!(threads[0]["title"], "Current Claude");
            assert_eq!(threads[0]["agent_id"], "claude-acp");
            assert_eq!(threads[0]["is_current"], true);
            assert_eq!(threads[1]["thread_id"], older_native_id.to_key_string());
            assert_eq!(threads[1]["title"], "Older native");
            assert_eq!(threads[1]["agent_id"], agent::ZED_AGENT_ID.as_ref());
            assert_eq!(threads[1]["is_current"], false);

            // Agent filter + limit.
            let filtered = call_tool_with_session(
                &server,
                ListThreadsTool::NAME,
                Some(json!({ "agent": agent::ZED_AGENT_ID.as_ref() })),
                Some(calling_session.clone()),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(filtered["isError"], false, "got {filtered}");
            assert_eq!(filtered["structuredContent"]["total"], 1);
            assert_eq!(
                filtered["structuredContent"]["threads"][0]["thread_id"],
                older_native_id.to_key_string()
            );

            let limited = call_tool_with_session(
                &server,
                ListThreadsTool::NAME,
                Some(json!({ "limit": 1 })),
                Some(calling_session),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(limited["isError"], false, "got {limited}");
            assert_eq!(limited["structuredContent"]["total"], 2);
            assert_eq!(
                limited["structuredContent"]["threads"]
                    .as_array()
                    .expect("threads")
                    .len(),
                1
            );

            // Validation errors: limit out of range (0 and >200) and unknown agent.
            call_tool_err_contains(
                &server,
                ListThreadsTool::NAME,
                Some(json!({ "limit": 0 })),
                "between 1 and 200",
                &mut cx.to_async(),
            )
            .await;
            call_tool_err_contains(
                &server,
                ListThreadsTool::NAME,
                Some(json!({ "limit": 201 })),
                "between 1 and 200",
                &mut cx.to_async(),
            )
            .await;
            call_tool_err_contains(
                &server,
                ListThreadsTool::NAME,
                Some(json!({ "agent": "unknown-agent" })),
                "Unknown agent id",
                &mut cx.to_async(),
            )
            .await;
        }

        #[gpui::test]
        async fn test_external_mcp_message_thread_sent_queued_and_scheduled(
            cx: &mut TestAppContext,
        ) {
            let (_fs, project, _workspace, panel, mut cx) =
                setup_panel(cx, &["/project"], false).await;

            let (prompt_started_tx, prompt_started_rx) = async_channel::unbounded();
            let (prompt_release_tx, prompt_release_rx) = async_channel::unbounded();
            let mut config = TestExternalAgentConfig::new("claude-acp");
            config.prompt_gate = Some((prompt_started_tx, prompt_release_rx));
            let received_prompts = config.received_prompts.clone();
            let loaded_sessions = config.loaded_sessions.clone();
            let server = connect_agent(&panel, config, &mut cx)
                .await
                .expect("mcp server");

            // Start a live thread and let its initial turn finish.
            let created = call_tool(
                &server,
                CreateThreadTool::NAME,
                Some(json!({
                    "agent": "claude-acp",
                    "title": "Worker thread",
                    "prompt": "First prompt"
                })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(created["isError"], false, "got {created}");
            let live_thread_id = ThreadId::parse(
                created["structuredContent"]["thread_id"]
                    .as_str()
                    .expect("thread_id"),
            )
            .expect("valid uuid");

            prompt_started_rx
                .recv()
                .await
                .expect("first prompt started");
            prompt_release_tx
                .send(())
                .await
                .expect("release first prompt");
            cx.run_until_parked();
            assert_eq!(*received_prompts.lock(), vec!["First prompt".to_string()]);

            // Put draft text in the live thread's composer to ensure message_thread leaves it intact.
            let live_thread_view = panel.read_with(&cx, |panel, cx| {
                panel
                    .conversation_view_for_id(&live_thread_id, cx)
                    .expect("live view")
                    .read(cx)
                    .root_thread_view()
                    .expect("root thread view")
            });
            live_thread_view.update_in(&mut cx, |view, window, cx| {
                view.message_editor.update(cx, |editor, cx| {
                    editor.set_text("unsent user draft", window, cx);
                });
            });

            // 1. Live idle thread → sends immediately ("sent") without disturbing the draft.
            let sent = call_tool(
                &server,
                MessageThreadTool::NAME,
                Some(json!({
                    "thread_id": live_thread_id.to_key_string(),
                    "prompt": "Second prompt"
                })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(sent["isError"], false, "got {sent}");
            assert_eq!(sent["structuredContent"]["status"], "sent");
            assert_eq!(
                sent["structuredContent"]["thread_id"],
                live_thread_id.to_key_string()
            );
            assert_eq!(sent["structuredContent"]["agent_id"], "claude-acp");

            prompt_started_rx
                .recv()
                .await
                .expect("second prompt started");
            assert_eq!(
                *received_prompts.lock(),
                vec!["First prompt".to_string(), "Second prompt".to_string()]
            );
            let draft_text =
                live_thread_view.read_with(&cx, |view, cx| view.message_editor.read(cx).text(cx));
            assert_eq!(draft_text, "unsent user draft");

            // 2. Live busy thread (Second prompt still generating) → queues ("queued") and auto-sends once idle.
            let queued = call_tool(
                &server,
                MessageThreadTool::NAME,
                Some(json!({
                    "thread_id": live_thread_id.to_key_string(),
                    "prompt": "Third prompt (queued)"
                })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(queued["isError"], false, "got {queued}");
            assert_eq!(queued["structuredContent"]["status"], "queued");
            assert!(live_thread_view.read_with(&cx, |view, _| view.has_queued_messages()));
            assert_eq!(received_prompts.lock().len(), 2);

            // Release Second prompt; Third prompt should auto-dispatch from the queue.
            prompt_release_tx
                .send(())
                .await
                .expect("release second prompt");
            prompt_started_rx
                .recv()
                .await
                .expect("third queued prompt started");
            prompt_release_tx
                .send(())
                .await
                .expect("release third prompt");
            cx.run_until_parked();
            assert_eq!(
                *received_prompts.lock(),
                vec![
                    "First prompt".to_string(),
                    "Second prompt".to_string(),
                    "Third prompt (queued)".to_string(),
                ]
            );
            assert!(!live_thread_view.read_with(&cx, |view, _| view.has_queued_messages()));

            // 3. Closed thread in ThreadMetadataStore → resumes in background ("scheduled") and submits.
            let closed_thread_id = ThreadId::new();
            let now = chrono::Utc::now();
            cx.update(|_, cx| {
                let project_paths = project.read(cx).default_path_list(cx);
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    store.save(
                        ThreadMetadata {
                            thread_id: closed_thread_id,
                            session_id: Some(acp_v2::SessionId::new("closed-claude-sess")),
                            agent_id: AgentId::new("claude-acp"),
                            title: Some("Closed thread".into()),
                            title_override: None,
                            updated_at: now - chrono::Duration::hours(2),
                            created_at: Some(now - chrono::Duration::hours(2)),
                            interacted_at: Some(now - chrono::Duration::hours(2)),
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: None,
                            archived: false,
                        },
                        cx,
                    );
                });
            });

            let scheduled = call_tool(
                &server,
                MessageThreadTool::NAME,
                Some(json!({
                    "thread_id": closed_thread_id.to_key_string(),
                    "prompt": "Resume and continue"
                })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(scheduled["isError"], false, "got {scheduled}");
            assert_eq!(scheduled["structuredContent"]["status"], "scheduled");
            assert_eq!(scheduled["structuredContent"]["title"], "Closed thread");

            prompt_started_rx
                .recv()
                .await
                .expect("resumed prompt started");
            prompt_release_tx
                .send(())
                .await
                .expect("release resumed prompt");
            cx.run_until_parked();
            assert_eq!(
                *loaded_sessions.lock(),
                vec![acp_v2::SessionId::new("closed-claude-sess")]
            );
            assert_eq!(
                received_prompts.lock().last().map(String::as_str),
                Some("Resume and continue")
            );
        }

        #[gpui::test]
        async fn test_external_mcp_message_thread_errors_and_isolation(cx: &mut TestAppContext) {
            let (_fs, project, _workspace, panel, mut cx) =
                setup_panel(cx, &["/project"], false).await;
            let server = connect_agent(&panel, TestExternalAgentConfig::new("claude-acp"), &mut cx)
                .await
                .expect("mcp server");

            let (connect_started_tx, connect_started_rx) = async_channel::unbounded();
            let (connect_release_tx, connect_release_rx) = async_channel::unbounded();
            let mut slow_config = TestExternalAgentConfig::new("slow-acp");
            slow_config.connect_gate = Some((connect_started_tx, connect_release_rx));

            let other_workspace_id = ThreadId::new();
            let archived_id = ThreadId::new();
            let draft_id = ThreadId::new();
            let remote_id = ThreadId::new();
            let now = chrono::Utc::now();

            cx.update(|_, cx| {
                install_custom_agent("slow-acp", cx);
                let project_paths = project.read(cx).default_path_list(cx);
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    store.save(
                        ThreadMetadata {
                            thread_id: other_workspace_id,
                            session_id: Some(acp_v2::SessionId::new("other-ws-sess")),
                            agent_id: AgentId::new("claude-acp"),
                            title: Some("Other workspace".into()),
                            title_override: None,
                            updated_at: now,
                            created_at: Some(now),
                            interacted_at: Some(now),
                            worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[
                                Path::new("/other-repo"),
                            ])),
                            remote_connection: None,
                            archived: false,
                        },
                        cx,
                    );
                    store.save(
                        ThreadMetadata {
                            thread_id: archived_id,
                            session_id: Some(acp_v2::SessionId::new("archived-msg-sess")),
                            agent_id: AgentId::new("claude-acp"),
                            title: Some("Archived".into()),
                            title_override: None,
                            updated_at: now,
                            created_at: Some(now),
                            interacted_at: Some(now),
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: None,
                            archived: true,
                        },
                        cx,
                    );
                    store.save(
                        ThreadMetadata {
                            thread_id: draft_id,
                            session_id: None,
                            agent_id: AgentId::new("claude-acp"),
                            title: Some("Draft".into()),
                            title_override: None,
                            updated_at: now,
                            created_at: Some(now),
                            interacted_at: Some(now),
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: None,
                            archived: false,
                        },
                        cx,
                    );
                    store.save(
                        ThreadMetadata {
                            thread_id: remote_id,
                            session_id: Some(acp_v2::SessionId::new("remote-msg-sess")),
                            agent_id: AgentId::new("claude-acp"),
                            title: Some("Remote".into()),
                            title_override: None,
                            updated_at: now,
                            created_at: Some(now),
                            interacted_at: Some(now),
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: Some(remote::RemoteConnectionOptions::Mock(
                                remote::MockConnectionOptions { id: 1 },
                            )),
                            archived: false,
                        },
                        cx,
                    );
                });
            });

            // Input validation & unknown thread errors.
            call_tool_err_contains(
                &server,
                MessageThreadTool::NAME,
                Some(json!({ "thread_id": "   ", "prompt": "hi" })),
                "must not be empty",
                &mut cx.to_async(),
            )
            .await;
            call_tool_err_contains(
                &server,
                MessageThreadTool::NAME,
                Some(json!({ "thread_id": "not-a-uuid", "prompt": "hi" })),
                "Invalid thread ID",
                &mut cx.to_async(),
            )
            .await;
            call_tool_err_contains(
                &server,
                MessageThreadTool::NAME,
                Some(json!({ "thread_id": ThreadId::new().to_key_string(), "prompt": "hi" })),
                "Unknown thread id",
                &mut cx.to_async(),
            )
            .await;
            call_tool_err_contains(
                &server,
                MessageThreadTool::NAME,
                Some(json!({ "thread_id": other_workspace_id.to_key_string(), "prompt": "  " })),
                "must not be empty",
                &mut cx.to_async(),
            )
            .await;

            // Isolation & unsupported state checks.
            call_tool_err_contains(
                &server,
                MessageThreadTool::NAME,
                Some(json!({ "thread_id": other_workspace_id.to_key_string(), "prompt": "hi" })),
                "does not belong to the current workspace",
                &mut cx.to_async(),
            )
            .await;
            call_tool_err_contains(
                &server,
                MessageThreadTool::NAME,
                Some(json!({ "thread_id": archived_id.to_key_string(), "prompt": "hi" })),
                "Archived threads cannot be messaged",
                &mut cx.to_async(),
            )
            .await;
            call_tool_err_contains(
                &server,
                MessageThreadTool::NAME,
                Some(json!({ "thread_id": draft_id.to_key_string(), "prompt": "hi" })),
                "Draft threads without a started session cannot be messaged",
                &mut cx.to_async(),
            )
            .await;
            call_tool_err_contains(
                &server,
                MessageThreadTool::NAME,
                Some(json!({ "thread_id": remote_id.to_key_string(), "prompt": "hi" })),
                "Messaging remote threads is not supported",
                &mut cx.to_async(),
            )
            .await;

            // Live thread still in ServerState::Loading → returns clean error.
            panel.update(&mut cx, |panel, cx| {
                panel.connection_store().update(cx, |store, cx| {
                    store.request_connection(
                        Agent::Custom {
                            id: AgentId::new("slow-acp"),
                        },
                        Rc::new(TestExternalAgentServer(slow_config)),
                        cx,
                    );
                });
            });
            let loading = call_tool(
                &server,
                CreateThreadTool::NAME,
                Some(json!({
                    "agent": "slow-acp",
                    "title": "Still loading",
                    "prompt": "Boot"
                })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(loading["isError"], false, "got {loading}");
            let loading_thread_id = loading["structuredContent"]["thread_id"]
                .as_str()
                .expect("thread_id");
            connect_started_rx
                .recv()
                .await
                .expect("connect started and held");
            call_tool_err_contains(
                &server,
                MessageThreadTool::NAME,
                Some(json!({ "thread_id": loading_thread_id, "prompt": "Too early" })),
                "still loading",
                &mut cx.to_async(),
            )
            .await;
            connect_release_tx.send(()).await.ok();
            cx.run_until_parked();
        }

        #[gpui::test]
        async fn test_external_mcp_get_thread_states_and_elicitations(cx: &mut TestAppContext) {
            let (_fs, project, _workspace, panel, mut cx) =
                setup_panel(cx, &["/project"], false).await;

            let (prompt_started_tx, prompt_started_rx) = async_channel::unbounded();
            let (prompt_release_tx, prompt_release_rx) = async_channel::unbounded();
            let mut claude = TestExternalAgentConfig::new("claude-acp");
            claude.prompt_gate = Some((prompt_started_tx, prompt_release_rx));
            let loaded_sessions = claude.loaded_sessions.clone();
            let server = connect_agent(&panel, claude, &mut cx)
                .await
                .expect("mcp server");

            let (connect_started_tx, connect_started_rx) = async_channel::unbounded();
            let (connect_release_tx, connect_release_rx) = async_channel::unbounded();
            let mut slow = TestExternalAgentConfig::new("slow-acp");
            slow.connect_gate = Some((connect_started_tx, connect_release_rx));
            cx.update(|_, cx| install_custom_agent("slow-acp", cx));
            panel.update(&mut cx, |panel, cx| {
                panel.connection_store().update(cx, |store, cx| {
                    store.request_connection(
                        Agent::Custom {
                            id: AgentId::new("slow-acp"),
                        },
                        Rc::new(TestExternalAgentServer(slow)),
                        cx,
                    );
                });
            });

            // 1. Loading thread state.
            let loading_created = call_tool(
                &server,
                CreateThreadTool::NAME,
                Some(json!({
                    "agent": "slow-acp",
                    "title": "Booting thread",
                    "prompt": "Boot"
                })),
                &mut cx.to_async(),
            )
            .await;
            let loading_id = loading_created["structuredContent"]["thread_id"]
                .as_str()
                .expect("thread_id")
                .to_string();
            connect_started_rx.recv().await.expect("connect held");

            let loading_status = call_tool(
                &server,
                GetThreadTool::NAME,
                Some(json!({ "thread_id": loading_id })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(loading_status["isError"], false, "got {loading_status}");
            assert_eq!(loading_status["structuredContent"]["state"], "loading");
            assert_eq!(
                loading_status["structuredContent"]["elicitations"],
                json!([])
            );
            connect_release_tx.send(()).await.ok();
            cx.run_until_parked();

            // 2. Generating thread with queued message.
            let created = call_tool(
                &server,
                CreateThreadTool::NAME,
                Some(json!({
                    "agent": "claude-acp",
                    "title": "Active worker",
                    "prompt": "Work"
                })),
                &mut cx.to_async(),
            )
            .await;
            let worker_id = ThreadId::parse(
                created["structuredContent"]["thread_id"]
                    .as_str()
                    .expect("thread_id"),
            )
            .expect("uuid");
            prompt_started_rx.recv().await.expect("work started");

            let queued = call_tool(
                &server,
                MessageThreadTool::NAME,
                Some(json!({
                    "thread_id": worker_id.to_key_string(),
                    "prompt": "Queued follow-up"
                })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(queued["structuredContent"]["status"], "queued");

            let busy_status = call_tool(
                &server,
                GetThreadTool::NAME,
                Some(json!({ "thread_id": worker_id.to_key_string() })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(busy_status["isError"], false, "got {busy_status}");
            assert_eq!(busy_status["structuredContent"]["state"], "generating");
            assert_eq!(busy_status["structuredContent"]["model"], "claude-sonnet");
            assert_eq!(busy_status["structuredContent"]["queued_messages"], 1);
            assert_eq!(busy_status["structuredContent"]["pending_permissions"], 0);

            // Finish both turns so the thread becomes idle.
            prompt_release_tx.send(()).await.expect("release first");
            prompt_started_rx.recv().await.expect("queued started");
            prompt_release_tx.send(()).await.expect("release queued");
            cx.run_until_parked();

            // 3. Idle thread with plan + token_usage.
            let root_thread = panel.read_with(&cx, |panel, cx| {
                panel
                    .conversation_view_for_id(&worker_id, cx)
                    .expect("live view")
                    .read(cx)
                    .root_thread(cx)
                    .expect("root thread")
            });
            root_thread.update(&mut cx, |thread, cx| {
                thread
                    .update_plan(
                        agent_client_protocol::v1::schema::Plan::new(vec![
                            agent_client_protocol::v1::schema::PlanEntry::new(
                                "Inspect code",
                                agent_client_protocol::v1::schema::PlanEntryPriority::High,
                                agent_client_protocol::v1::schema::PlanEntryStatus::Completed,
                            ),
                            agent_client_protocol::v1::schema::PlanEntry::new(
                                "Write patch",
                                agent_client_protocol::v1::schema::PlanEntryPriority::Medium,
                                agent_client_protocol::v1::schema::PlanEntryStatus::InProgress,
                            ),
                        ]),
                        cx,
                    )
                    .expect("plan updated");
                thread.update_token_usage(
                    Some(acp_thread::TokenUsage {
                        used_tokens: 1200,
                        max_tokens: 100_000,
                        input_tokens: 1000,
                        output_tokens: 200,
                        max_output_tokens: None,
                    }),
                    cx,
                );
            });

            let idle_status = call_tool(
                &server,
                GetThreadTool::NAME,
                Some(json!({ "thread_id": worker_id.to_key_string() })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(idle_status["isError"], false, "got {idle_status}");
            assert_eq!(idle_status["structuredContent"]["state"], "idle");
            assert_eq!(idle_status["structuredContent"]["queued_messages"], 0);
            assert_eq!(
                idle_status["structuredContent"]["token_usage"],
                json!({ "used_tokens": 1200, "max_tokens": 100_000 })
            );
            assert_eq!(
                idle_status["structuredContent"]["plan"],
                json!([
                    { "content": "Inspect code", "status": "completed" },
                    { "content": "Write patch", "status": "in_progress" }
                ])
            );

            // 4. Waiting for input with pending form + URL elicitations.
            let (form_id, _form_task) = root_thread.update(&mut cx, |thread, cx| {
                let session_id = thread.session_id().clone();
                thread
                    .request_elicitation_with_id(
                        acp_v2::CreateElicitationRequest::new(
                            acp_v2::ElicitationFormMode::new(
                                acp_v2::ElicitationSessionScope::new(session_id),
                                acp_v2::ElicitationSchema::new().string("target", true),
                            ),
                            "Which target?",
                        ),
                        cx,
                    )
                    .expect("form elicitation")
            });
            let (url_id, _url_task) = root_thread.update(&mut cx, |thread, cx| {
                let session_id = thread.session_id().clone();
                thread
                    .request_elicitation_with_id(
                        acp_v2::CreateElicitationRequest::new(
                            acp_v2::ElicitationUrlMode::new(
                                acp_v2::ElicitationSessionScope::new(session_id),
                                acp_v2::ElicitationId::new("oauth-1"),
                                "https://example.com/auth",
                            ),
                            "Sign in via browser",
                        ),
                        cx,
                    )
                    .expect("url elicitation")
            });

            let waiting_status = call_tool(
                &server,
                GetThreadTool::NAME,
                Some(json!({ "thread_id": worker_id.to_key_string() })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(waiting_status["isError"], false, "got {waiting_status}");
            assert_eq!(
                waiting_status["structuredContent"]["state"],
                "waiting_for_input"
            );
            let elicitations = waiting_status["structuredContent"]["elicitations"]
                .as_array()
                .expect("elicitations array");
            assert_eq!(elicitations.len(), 2);
            assert_eq!(elicitations[0]["elicitation_id"], form_id.0.as_ref());
            assert_eq!(elicitations[0]["mode"], "form");
            assert_eq!(elicitations[0]["message"], "Which target?");
            assert!(elicitations[0]["schema"]["properties"]["target"].is_object());
            assert_eq!(elicitations[1]["elicitation_id"], url_id.0.as_ref());
            assert_eq!(elicitations[1]["mode"], "url");
            assert_eq!(elicitations[1]["url"], "https://example.com/auth");

            // 5. Closed thread reports "closed" without loading the session.
            let closed_id = ThreadId::new();
            let archived_id = ThreadId::new();
            let other_ws_id = ThreadId::new();
            let now = chrono::Utc::now();
            cx.update(|_, cx| {
                let project_paths = project.read(cx).default_path_list(cx);
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    store.save(
                        ThreadMetadata {
                            thread_id: closed_id,
                            session_id: Some(acp_v2::SessionId::new("closed-get-sess")),
                            agent_id: AgentId::new("claude-acp"),
                            title: Some("Closed thread".into()),
                            title_override: None,
                            updated_at: now,
                            created_at: Some(now),
                            interacted_at: Some(now),
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: None,
                            archived: false,
                        },
                        cx,
                    );
                    store.save(
                        ThreadMetadata {
                            thread_id: archived_id,
                            session_id: Some(acp_v2::SessionId::new("archived-get-sess")),
                            agent_id: AgentId::new("claude-acp"),
                            title: Some("Archived".into()),
                            title_override: None,
                            updated_at: now,
                            created_at: Some(now),
                            interacted_at: Some(now),
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: None,
                            archived: true,
                        },
                        cx,
                    );
                    store.save(
                        ThreadMetadata {
                            thread_id: other_ws_id,
                            session_id: Some(acp_v2::SessionId::new("other-ws-get-sess")),
                            agent_id: AgentId::new("claude-acp"),
                            title: Some("Other repo".into()),
                            title_override: None,
                            updated_at: now,
                            created_at: Some(now),
                            interacted_at: Some(now),
                            worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[
                                Path::new("/other-repo"),
                            ])),
                            remote_connection: None,
                            archived: false,
                        },
                        cx,
                    );
                });
            });

            let closed_status = call_tool(
                &server,
                GetThreadTool::NAME,
                Some(json!({ "thread_id": closed_id.to_key_string() })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(closed_status["isError"], false, "got {closed_status}");
            assert_eq!(closed_status["structuredContent"]["state"], "closed");
            assert_eq!(
                closed_status["structuredContent"]["elicitations"],
                json!([])
            );
            assert!(
                loaded_sessions.lock().is_empty(),
                "get_thread must not wake closed threads"
            );

            call_tool_err_contains(
                &server,
                GetThreadTool::NAME,
                Some(json!({ "thread_id": archived_id.to_key_string() })),
                "Archived threads cannot be inspected",
                &mut cx.to_async(),
            )
            .await;
            call_tool_err_contains(
                &server,
                GetThreadTool::NAME,
                Some(json!({ "thread_id": other_ws_id.to_key_string() })),
                "does not belong to the current workspace",
                &mut cx.to_async(),
            )
            .await;
        }

        #[gpui::test]
        async fn test_external_mcp_answer_thread_atomic_batch_and_validation(
            cx: &mut TestAppContext,
        ) {
            let (_fs, project, _workspace, panel, mut cx) =
                setup_panel(cx, &["/project"], false).await;
            let server = connect_agent(&panel, TestExternalAgentConfig::new("claude-acp"), &mut cx)
                .await
                .expect("mcp server");

            let created = call_tool(
                &server,
                CreateThreadTool::NAME,
                Some(json!({
                    "agent": "claude-acp",
                    "title": "Question thread",
                    "prompt": "Start"
                })),
                &mut cx.to_async(),
            )
            .await;
            let thread_id = ThreadId::parse(
                created["structuredContent"]["thread_id"]
                    .as_str()
                    .expect("thread_id"),
            )
            .expect("uuid");
            cx.run_until_parked();

            let root_thread = panel.read_with(&cx, |panel, cx| {
                panel
                    .conversation_view_for_id(&thread_id, cx)
                    .expect("live view")
                    .read(cx)
                    .root_thread(cx)
                    .expect("root thread")
            });

            // Create two pending form elicitations and one URL elicitation.
            let (form_1_id, form_1_task) = root_thread.update(&mut cx, |thread, cx| {
                let session_id = thread.session_id().clone();
                let mut schema = acp_v2::ElicitationSchema::new();
                schema.properties.insert(
                    "db".to_string(),
                    acp_v2::ElicitationPropertySchema::String(
                        acp_v2::StringPropertySchema::new()
                            .enum_values(vec!["postgres".to_string(), "sqlite".to_string()]),
                    ),
                );
                schema.properties.insert(
                    "retries".to_string(),
                    acp_v2::ElicitationPropertySchema::Integer(
                        acp_v2::IntegerPropertySchema::new().minimum(1).maximum(5),
                    ),
                );
                schema.required = Some(vec!["db".to_string(), "retries".to_string()]);
                thread
                    .request_elicitation_with_id(
                        acp_v2::CreateElicitationRequest::new(
                            acp_v2::ElicitationFormMode::new(
                                acp_v2::ElicitationSessionScope::new(session_id),
                                schema,
                            ),
                            "Configure database",
                        ),
                        cx,
                    )
                    .expect("form 1")
            });
            let (form_2_id, form_2_task) = root_thread.update(&mut cx, |thread, cx| {
                let session_id = thread.session_id().clone();
                thread
                    .request_elicitation_with_id(
                        acp_v2::CreateElicitationRequest::new(
                            acp_v2::ElicitationFormMode::new(
                                acp_v2::ElicitationSessionScope::new(session_id),
                                acp_v2::ElicitationSchema::new().string("notes", true),
                            ),
                            "Any notes?",
                        ),
                        cx,
                    )
                    .expect("form 2")
            });
            let (url_id, url_task) = root_thread.update(&mut cx, |thread, cx| {
                let session_id = thread.session_id().clone();
                thread
                    .request_elicitation_with_id(
                        acp_v2::CreateElicitationRequest::new(
                            acp_v2::ElicitationUrlMode::new(
                                acp_v2::ElicitationSessionScope::new(session_id),
                                acp_v2::ElicitationId::new("oauth-2"),
                                "https://example.com/login",
                            ),
                            "Open browser to authenticate",
                        ),
                        cx,
                    )
                    .expect("url elicitation")
            });

            // Empty answers and duplicate IDs fail.
            call_tool_err_contains(
                &server,
                AnswerThreadTool::NAME,
                Some(json!({ "thread_id": thread_id.to_key_string(), "answers": [] })),
                "must not be empty",
                &mut cx.to_async(),
            )
            .await;
            call_tool_err_contains(
                &server,
                AnswerThreadTool::NAME,
                Some(json!({
                    "thread_id": thread_id.to_key_string(),
                    "answers": [
                        { "elicitation_id": form_1_id.0.as_ref(), "action": "decline" },
                        { "elicitation_id": form_1_id.0.as_ref(), "action": "cancel" }
                    ]
                })),
                "Duplicate `elicitation_id`",
                &mut cx.to_async(),
            )
            .await;

            // URL elicitation cannot be accepted; decline cannot include content.
            call_tool_err_contains(
                &server,
                AnswerThreadTool::NAME,
                Some(json!({
                    "thread_id": thread_id.to_key_string(),
                    "answers": [{ "elicitation_id": url_id.0.as_ref(), "action": "accept" }]
                })),
                "requires user interaction in a browser",
                &mut cx.to_async(),
            )
            .await;
            call_tool_err_contains(
                &server,
                AnswerThreadTool::NAME,
                Some(json!({
                    "thread_id": thread_id.to_key_string(),
                    "answers": [{
                        "elicitation_id": form_2_id.0.as_ref(),
                        "action": "decline",
                        "content": { "notes": "unexpected" }
                    }]
                })),
                "`content` is only allowed when `action` is `accept`",
                &mut cx.to_async(),
            )
            .await;

            // Atomic validation: valid form_1 + invalid form_2 (missing required field) must NOT answer form_1.
            call_tool_err_contains(
                &server,
                AnswerThreadTool::NAME,
                Some(json!({
                    "thread_id": thread_id.to_key_string(),
                    "answers": [
                        {
                            "elicitation_id": form_1_id.0.as_ref(),
                            "action": "accept",
                            "content": { "db": "postgres", "retries": 3 }
                        },
                        {
                            "elicitation_id": form_2_id.0.as_ref(),
                            "action": "accept",
                            "content": {}
                        }
                    ]
                })),
                "is required",
                &mut cx.to_async(),
            )
            .await;

            // Invalid enum option rejected as well.
            call_tool_err_contains(
                &server,
                AnswerThreadTool::NAME,
                Some(json!({
                    "thread_id": thread_id.to_key_string(),
                    "answers": [{
                        "elicitation_id": form_1_id.0.as_ref(),
                        "action": "accept",
                        "content": { "db": "mysql", "retries": 3 }
                    }]
                })),
                "must be one of the provided options",
                &mut cx.to_async(),
            )
            .await;

            // All three elicitations must still be pending after failed validations.
            let still_waiting = call_tool(
                &server,
                GetThreadTool::NAME,
                Some(json!({ "thread_id": thread_id.to_key_string() })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(
                still_waiting["structuredContent"]["elicitations"]
                    .as_array()
                    .expect("elicitations")
                    .len(),
                3
            );

            // Batch answer all three in one call: accept form_1, decline form_2, cancel url.
            let answered = call_tool(
                &server,
                AnswerThreadTool::NAME,
                Some(json!({
                    "thread_id": thread_id.to_key_string(),
                    "answers": [
                        {
                            "elicitation_id": form_1_id.0.as_ref(),
                            "action": "accept",
                            "content": { "db": "postgres", "retries": 3 }
                        },
                        {
                            "elicitation_id": form_2_id.0.as_ref(),
                            "action": "decline"
                        },
                        {
                            "elicitation_id": url_id.0.as_ref(),
                            "action": "cancel"
                        }
                    ]
                })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(answered["isError"], false, "got {answered}");
            assert_eq!(answered["structuredContent"]["status"], "answered");
            assert_eq!(
                answered["structuredContent"]["answered_elicitation_ids"],
                json!([
                    form_1_id.0.as_ref(),
                    form_2_id.0.as_ref(),
                    url_id.0.as_ref()
                ])
            );

            let form_1_response = form_1_task.await;
            match form_1_response.action {
                acp_v2::ElicitationAction::Accept(accept) => {
                    let content = accept.content.expect("accepted content");
                    assert_eq!(
                        content.get("db"),
                        Some(&acp_v2::ElicitationContentValue::String(
                            "postgres".to_string()
                        ))
                    );
                    assert_eq!(
                        content.get("retries"),
                        Some(&acp_v2::ElicitationContentValue::Integer(3))
                    );
                }
                other => panic!("expected Accept for form_1, got {other:?}"),
            }
            assert!(matches!(
                form_2_task.await.action,
                acp_v2::ElicitationAction::Decline
            ));
            assert!(matches!(
                url_task.await.action,
                acp_v2::ElicitationAction::Cancel
            ));

            // After answering all three, get_thread shows idle with no pending elicitations.
            let after = call_tool(
                &server,
                GetThreadTool::NAME,
                Some(json!({ "thread_id": thread_id.to_key_string() })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(after["structuredContent"]["state"], "idle");
            assert_eq!(after["structuredContent"]["elicitations"], json!([]));

            // Closed thread cannot be answered.
            let closed_id = ThreadId::new();
            let now = chrono::Utc::now();
            cx.update(|_, cx| {
                let project_paths = project.read(cx).default_path_list(cx);
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    store.save(
                        ThreadMetadata {
                            thread_id: closed_id,
                            session_id: Some(acp_v2::SessionId::new("closed-answer-sess")),
                            agent_id: AgentId::new("claude-acp"),
                            title: Some("Closed".into()),
                            title_override: None,
                            updated_at: now,
                            created_at: Some(now),
                            interacted_at: Some(now),
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: None,
                            archived: false,
                        },
                        cx,
                    );
                });
            });
            call_tool_err_contains(
                &server,
                AnswerThreadTool::NAME,
                Some(json!({
                    "thread_id": closed_id.to_key_string(),
                    "answers": [{ "elicitation_id": "x", "action": "decline" }]
                })),
                "is not currently open",
                &mut cx.to_async(),
            )
            .await;
        }

        #[gpui::test]
        async fn test_external_mcp_get_thread_include_options(cx: &mut TestAppContext) {
            let (_fs, project, _workspace, panel, mut cx) =
                setup_panel(cx, &["/project"], false).await;

            let mut claude = TestExternalAgentConfig::new("claude-acp");
            claude.extra_session_options = vec![
                acp_v2::SessionConfigOption::select(
                    "thought_level",
                    "Thinking Effort",
                    "medium",
                    acp_v2::SessionConfigSelectOptions::Grouped(vec![
                        acp_v2::SessionConfigSelectGroup::new(
                            "standard",
                            "Standard",
                            vec![
                                acp_v2::SessionConfigSelectOption::new("low", "Low")
                                    .description("Fast responses"),
                                acp_v2::SessionConfigSelectOption::new("medium", "Medium"),
                            ],
                        ),
                        acp_v2::SessionConfigSelectGroup::new(
                            "deep",
                            "Deep",
                            vec![acp_v2::SessionConfigSelectOption::new("high", "High")],
                        ),
                    ]),
                )
                .description("Controls reasoning budget")
                .category(acp_v2::SessionConfigOptionCategory::ThoughtLevel),
                acp_v2::SessionConfigOption::boolean("fast_mode", "Fast Mode", true)
                    .category(acp_v2::SessionConfigOptionCategory::Speed),
            ];
            let loaded_sessions = claude.loaded_sessions.clone();
            let server = connect_agent(&panel, claude, &mut cx)
                .await
                .expect("mcp server");

            let created = call_tool(
                &server,
                CreateThreadTool::NAME,
                Some(json!({
                    "agent": "claude-acp",
                    "title": "Options worker",
                    "prompt": "Hello"
                })),
                &mut cx.to_async(),
            )
            .await;
            cx.run_until_parked();
            let thread_id = created["structuredContent"]["thread_id"]
                .as_str()
                .expect("thread_id")
                .to_string();

            // Default get_thread omits options to keep polling compact.
            let compact = call_tool(
                &server,
                GetThreadTool::NAME,
                Some(json!({ "thread_id": thread_id })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(compact["isError"], false, "got {compact}");
            assert!(compact["structuredContent"].get("options").is_none());

            // include_options: true exposes all live config options.
            let detailed = call_tool(
                &server,
                GetThreadTool::NAME,
                Some(json!({
                    "thread_id": thread_id,
                    "include_options": true
                })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(detailed["isError"], false, "got {detailed}");
            assert_eq!(
                detailed["structuredContent"]["options"],
                json!([
                    {
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "kind": "select",
                        "current_value": "claude-sonnet",
                        "read_only": false,
                        "choices": [
                            { "value": "claude-sonnet", "name": "Claude Sonnet" },
                            { "value": "claude-opus", "name": "Claude Opus" }
                        ]
                    },
                    {
                        "id": "thought_level",
                        "name": "Thinking Effort",
                        "description": "Controls reasoning budget",
                        "category": "thought_level",
                        "kind": "select",
                        "current_value": "medium",
                        "read_only": false,
                        "choices": [
                            {
                                "value": "low",
                                "name": "Low",
                                "description": "Fast responses",
                                "group": "Standard"
                            },
                            {
                                "value": "medium",
                                "name": "Medium",
                                "group": "Standard"
                            },
                            {
                                "value": "high",
                                "name": "High",
                                "group": "Deep"
                            }
                        ]
                    },
                    {
                        "id": "fast_mode",
                        "name": "Fast Mode",
                        "category": "speed",
                        "kind": "boolean",
                        "current_value": true,
                        "read_only": false
                    }
                ])
            );

            // Read-only agent options report read_only: true.
            let mut readonly = TestExternalAgentConfig::new("readonly-acp");
            readonly.read_only = true;
            connect_agent(&panel, readonly, &mut cx)
                .await
                .expect("readonly server");
            let readonly_created = call_tool(
                &server,
                CreateThreadTool::NAME,
                Some(json!({
                    "agent": "readonly-acp",
                    "title": "Readonly worker",
                    "prompt": "Hello"
                })),
                &mut cx.to_async(),
            )
            .await;
            cx.run_until_parked();
            let readonly_id = readonly_created["structuredContent"]["thread_id"]
                .as_str()
                .expect("thread_id")
                .to_string();
            let readonly_detailed = call_tool(
                &server,
                GetThreadTool::NAME,
                Some(json!({
                    "thread_id": readonly_id,
                    "include_options": true
                })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(
                readonly_detailed["isError"], false,
                "got {readonly_detailed}"
            );
            assert_eq!(
                readonly_detailed["structuredContent"]["options"][0]["read_only"],
                true
            );

            // Closed thread with include_options: true still omits options and does not wake.
            let closed_id = ThreadId::new();
            let now = chrono::Utc::now();
            cx.update(|_, cx| {
                let project_paths = project.read(cx).default_path_list(cx);
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    store.save(
                        ThreadMetadata {
                            thread_id: closed_id,
                            session_id: Some(acp_v2::SessionId::new("closed-options-sess")),
                            agent_id: AgentId::new("claude-acp"),
                            title: Some("Closed options".into()),
                            title_override: None,
                            updated_at: now,
                            created_at: Some(now),
                            interacted_at: Some(now),
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: None,
                            archived: false,
                        },
                        cx,
                    );
                });
            });
            let closed_result = call_tool(
                &server,
                GetThreadTool::NAME,
                Some(json!({
                    "thread_id": closed_id.to_key_string(),
                    "include_options": true
                })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(closed_result["isError"], false, "got {closed_result}");
            assert_eq!(closed_result["structuredContent"]["state"], "closed");
            assert!(closed_result["structuredContent"].get("options").is_none());
            assert!(loaded_sessions.lock().is_empty());
        }

        #[gpui::test]
        async fn test_external_mcp_update_thread_options_and_safety(cx: &mut TestAppContext) {
            let (_fs, project, _workspace, panel, mut cx) =
                setup_panel(cx, &["/project"], false).await;

            let mut claude = TestExternalAgentConfig::new("claude-acp");
            claude.extra_session_options = vec![
                acp_v2::SessionConfigOption::select(
                    "mode",
                    "Mode",
                    "default",
                    vec![
                        acp_v2::SessionConfigSelectOption::new("default", "Default"),
                        acp_v2::SessionConfigSelectOption::new(
                            "bypassPermissions",
                            "Bypass Permissions",
                        ),
                    ],
                )
                .category(acp_v2::SessionConfigOptionCategory::Mode),
                acp_v2::SessionConfigOption::select(
                    "thought_level",
                    "Thinking Effort",
                    "medium",
                    vec![
                        acp_v2::SessionConfigSelectOption::new("low", "Low"),
                        acp_v2::SessionConfigSelectOption::new("medium", "Medium"),
                        acp_v2::SessionConfigSelectOption::new("high", "High"),
                    ],
                )
                .category(acp_v2::SessionConfigOptionCategory::ThoughtLevel),
                acp_v2::SessionConfigOption::boolean("fast_mode", "Fast Mode", false)
                    .category(acp_v2::SessionConfigOptionCategory::Speed),
                acp_v2::SessionConfigOption::select(
                    "sandbox_policy",
                    "Sandbox Policy",
                    "restricted",
                    vec![
                        acp_v2::SessionConfigSelectOption::new("restricted", "Restricted"),
                        acp_v2::SessionConfigSelectOption::new("danger-full-access", "Full"),
                    ],
                )
                .category(acp_v2::SessionConfigOptionCategory::Other(
                    "sandbox".to_string(),
                )),
            ];
            let set_model_calls = claude.set_model_calls.clone();
            let loaded_sessions = claude.loaded_sessions.clone();
            let server = connect_agent(&panel, claude, &mut cx)
                .await
                .expect("mcp server");

            let created = call_tool(
                &server,
                CreateThreadTool::NAME,
                Some(json!({
                    "agent": "claude-acp",
                    "title": "Initial worker",
                    "prompt": "Hello"
                })),
                &mut cx.to_async(),
            )
            .await;
            cx.run_until_parked();
            let thread_id = created["structuredContent"]["thread_id"]
                .as_str()
                .expect("thread_id")
                .to_string();

            // Empty update or blank title is rejected.
            call_tool_err_contains(
                &server,
                UpdateThreadTool::NAME,
                Some(json!({ "thread_id": thread_id })),
                "at least one of `title` or `options`",
                &mut cx.to_async(),
            )
            .await;
            call_tool_err_contains(
                &server,
                UpdateThreadTool::NAME,
                Some(json!({ "thread_id": thread_id, "title": "   " })),
                "`title` must not be empty",
                &mut cx.to_async(),
            )
            .await;

            // Mode and uncategorized/custom sandbox options are rejected for safety,
            // even when combined with a valid model change (model must not be mutated).
            call_tool_err_contains(
                &server,
                UpdateThreadTool::NAME,
                Some(json!({
                    "thread_id": thread_id,
                    "title": "Should not rename",
                    "options": {
                        "model": "claude-opus",
                        "mode": "bypassPermissions"
                    }
                })),
                "cannot be modified via MCP for safety reasons",
                &mut cx.to_async(),
            )
            .await;
            call_tool_err_contains(
                &server,
                UpdateThreadTool::NAME,
                Some(json!({
                    "thread_id": thread_id,
                    "options": { "sandbox_policy": "danger-full-access" }
                })),
                "cannot be modified via MCP for safety reasons",
                &mut cx.to_async(),
            )
            .await;
            assert!(set_model_calls.lock().is_empty());

            // Unknown option, invalid choice, and wrong value type are rejected.
            call_tool_err_contains(
                &server,
                UpdateThreadTool::NAME,
                Some(json!({
                    "thread_id": thread_id,
                    "options": { "nonexistent": "x" }
                })),
                "Unknown option `nonexistent`",
                &mut cx.to_async(),
            )
            .await;
            call_tool_err_contains(
                &server,
                UpdateThreadTool::NAME,
                Some(json!({
                    "thread_id": thread_id,
                    "options": { "thought_level": "ultra" }
                })),
                "Invalid value `ultra`",
                &mut cx.to_async(),
            )
            .await;
            call_tool_err_contains(
                &server,
                UpdateThreadTool::NAME,
                Some(json!({
                    "thread_id": thread_id,
                    "options": { "fast_mode": "yes" }
                })),
                "expects a boolean value",
                &mut cx.to_async(),
            )
            .await;

            // Valid update changes title, model, thought_level, and fast_mode together.
            let updated = call_tool(
                &server,
                UpdateThreadTool::NAME,
                Some(json!({
                    "thread_id": thread_id,
                    "title": "Renamed Opus worker",
                    "options": {
                        "model": "claude-opus",
                        "thought_level": "high",
                        "fast_mode": true
                    }
                })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(updated["isError"], false, "got {updated}");
            assert_eq!(updated["structuredContent"]["status"], "updated");
            assert_eq!(updated["structuredContent"]["title"], "Renamed Opus worker");
            assert_eq!(updated["structuredContent"]["model"], "claude-opus");
            assert_eq!(*set_model_calls.lock(), vec!["claude-opus".to_string()]);

            let returned_options = updated["structuredContent"]["options"]
                .as_array()
                .expect("options array");
            let find_value = |id: &str| {
                returned_options
                    .iter()
                    .find(|option| option["id"] == id)
                    .map(|option| option["current_value"].clone())
            };
            assert_eq!(find_value("model"), Some(json!("claude-opus")));
            assert_eq!(find_value("thought_level"), Some(json!("high")));
            assert_eq!(find_value("fast_mode"), Some(json!(true)));
            assert_eq!(find_value("mode"), Some(json!("default")));

            // Read-only session rejects options updates, but still allows title rename.
            let mut readonly = TestExternalAgentConfig::new("readonly-acp");
            readonly.read_only = true;
            connect_agent(&panel, readonly, &mut cx)
                .await
                .expect("readonly server");
            let readonly_created = call_tool(
                &server,
                CreateThreadTool::NAME,
                Some(json!({
                    "agent": "readonly-acp",
                    "title": "Readonly worker",
                    "prompt": "Hello"
                })),
                &mut cx.to_async(),
            )
            .await;
            cx.run_until_parked();
            let readonly_id = readonly_created["structuredContent"]["thread_id"]
                .as_str()
                .expect("thread_id")
                .to_string();
            call_tool_err_contains(
                &server,
                UpdateThreadTool::NAME,
                Some(json!({
                    "thread_id": readonly_id,
                    "options": { "model": "claude-opus" }
                })),
                "read-only",
                &mut cx.to_async(),
            )
            .await;

            // Closed thread allows title update without waking, and rejects options updates.
            let closed_id = ThreadId::new();
            let now = chrono::Utc::now();
            cx.update(|_, cx| {
                let project_paths = project.read(cx).default_path_list(cx);
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    store.save(
                        ThreadMetadata {
                            thread_id: closed_id,
                            session_id: Some(acp_v2::SessionId::new("closed-update-sess")),
                            agent_id: AgentId::new("claude-acp"),
                            title: Some("Old closed title".into()),
                            title_override: None,
                            updated_at: now,
                            created_at: Some(now),
                            interacted_at: Some(now),
                            worktree_paths: WorktreePaths::from_folder_paths(&project_paths),
                            remote_connection: None,
                            archived: false,
                        },
                        cx,
                    );
                });
            });
            call_tool_err_contains(
                &server,
                UpdateThreadTool::NAME,
                Some(json!({
                    "thread_id": closed_id.to_key_string(),
                    "title": "Should not rename closed",
                    "options": { "model": "claude-opus" }
                })),
                "not currently open",
                &mut cx.to_async(),
            )
            .await;
            let closed_renamed = call_tool(
                &server,
                UpdateThreadTool::NAME,
                Some(json!({
                    "thread_id": closed_id.to_key_string(),
                    "title": "New closed title"
                })),
                &mut cx.to_async(),
            )
            .await;
            assert_eq!(closed_renamed["isError"], false, "got {closed_renamed}");
            assert_eq!(
                closed_renamed["structuredContent"]["title"],
                "New closed title"
            );
            assert!(closed_renamed["structuredContent"].get("options").is_none());
            assert!(loaded_sessions.lock().is_empty());
        }
    }
}
