//! 基于 pi-coding-agent SDK 的进程内子 agent 执行器。
//!
//! [`SdkSubagentRunner`] 实现 [`pi_extensions::subagent::SubagentRunner`]：
//! 每个 subagent task 创建一个独立的内存 `AgentSession`（`persist_session:
//! false`），用 `create_agent_session` 跑一轮 `Task: {task}`，把 `message_end`
//! 事件转成 `SubagentRunOutput.messages`，并支持父级 abort 传播。
//!
//! 宿主可通过 [`SdkSubagentRunner::with_extension_factory`] 定制子会话的
//! 扩展 registry（例如挂上 GUI 的审批网关）；默认工厂使用
//! [`crate::core::extensions::builtin_extension_registry_with_runner`]，因此
//! 嵌套子代理继续走同一个执行器。

use std::path::Path;
use std::sync::Arc;

use pi_extensions::subagent::{
    BoxedSubagentRunner, SubagentRunContext, SubagentRunFuture, SubagentRunOutput, SubagentRunSpec,
    SubagentRunner,
};

use crate::core::agent_session::AgentSessionEvent;
use crate::core::extensions::{
    builtin_extension_registry_with_runner, resolve_web_search_config, ExtensionRegistry,
};
use crate::core::model_registry::ModelRegistry;
use crate::core::model_resolver::resolve_cli_model;
use crate::core::sdk::{create_agent_session, CreateAgentSessionOptions};
use crate::core::settings_manager::SettingsManager;

/// 子会话扩展 registry 工厂：宿主可注入自己的 [`HookHandler`]（如审批网关）。
///
/// [`HookHandler`]: pi_extension_api::HookHandler
pub type SubagentChildRegistryFactory = Arc<
    dyn Fn(&SettingsManager, &ModelRegistry, BoxedSubagentRunner) -> ExtensionRegistry
        + Send
        + Sync,
>;

/// 进程内执行子 agent 的 [`SubagentRunner`] 实现。
///
/// 子会话的 `cwd` 取 [`SubagentRunSpec::cwd`]，配置/凭据/模型目录取
/// `agent_dir`（与父会话相同的 agent 配置目录）。
#[derive(Clone)]
pub struct SdkSubagentRunner {
    agent_dir: String,
    extension_factory: SubagentChildRegistryFactory,
}

impl SdkSubagentRunner {
    /// 以默认的子会话 registry 工厂构造执行器。
    #[must_use]
    pub fn new(agent_dir: impl Into<String>) -> Self {
        let extension_factory: SubagentChildRegistryFactory =
            Arc::new(|settings, model_registry, runner| {
                let web_search = resolve_web_search_config(settings, model_registry);
                builtin_extension_registry_with_runner(
                    true,
                    &settings.get_extensions_enabled(),
                    &web_search,
                    &settings.get_web_fetch_config(),
                    runner,
                )
                .unwrap_or_default()
            });
        Self {
            agent_dir: agent_dir.into(),
            extension_factory,
        }
    }

    /// 替换子会话的扩展 registry 工厂。
    #[must_use]
    pub fn with_extension_factory(mut self, factory: SubagentChildRegistryFactory) -> Self {
        self.extension_factory = factory;
        self
    }

    /// 转成 [`SubagentExtension::with_runner`] 接受的共享句柄。
    ///
    /// [`SubagentExtension::with_runner`]: pi_extensions::subagent::SubagentExtension::with_runner
    #[must_use]
    pub fn boxed(self) -> BoxedSubagentRunner {
        Arc::new(self)
    }

    async fn run_session(
        &self,
        spec: SubagentRunSpec,
        context: SubagentRunContext,
    ) -> SubagentRunOutput {
        let SubagentRunContext { abort, on_message } = context;
        if !Path::new(&spec.cwd).is_dir() {
            return SubagentRunOutput {
                exit_code: 1,
                stderr: format!("Invalid cwd (not a directory): {}", spec.cwd),
                ..Default::default()
            };
        }
        if abort.as_ref().is_some_and(|rx| *rx.borrow()) {
            return SubagentRunOutput {
                stop_reason: Some("aborted".to_string()),
                error_message: Some("Subagent was aborted".to_string()),
                ..Default::default()
            };
        }

        let settings = SettingsManager::create(&spec.cwd, Some(&self.agent_dir));
        let mut model_registry = ModelRegistry::new_with_models_path(
            ModelRegistry::builtin_models_list(),
            &Path::new(&self.agent_dir).join("models.json"),
        );
        model_registry.wire_auth_resolver(Path::new(&self.agent_dir).join("auth.json"));

        let resolved = spec
            .model
            .as_deref()
            .map(|pattern| resolve_cli_model(None, Some(pattern), &model_registry));
        let resolved_model = match resolved.as_ref() {
            Some(result) => match result.model.clone() {
                Some(model) => Some(model),
                None => {
                    let error = result.error.clone().unwrap_or_else(|| {
                        format!(
                            "No model found matching \"{}\".",
                            spec.model.as_deref().unwrap_or_default()
                        )
                    });
                    return SubagentRunOutput {
                        exit_code: 1,
                        stderr: error,
                        ..Default::default()
                    };
                }
            },
            None => None,
        };
        let thinking_level = spec
            .thinking_level
            .clone()
            .or_else(|| resolved.as_ref().and_then(|r| r.thinking_level.clone()));

        let child_runner: BoxedSubagentRunner = Arc::new(self.clone());
        let extension_registry = (self.extension_factory)(&settings, &model_registry, child_runner);
        let tools = spec.tools.clone().filter(|tools| !tools.is_empty());
        let append_system_prompt = if spec.system_prompt.trim().is_empty() {
            None
        } else {
            Some(spec.system_prompt.clone())
        };
        let options = CreateAgentSessionOptions {
            cwd: spec.cwd.clone(),
            agent_dir: Some(self.agent_dir.clone()),
            model: resolved_model,
            thinking_level,
            tools,
            append_system_prompt,
            extension_registry: Some(extension_registry),
            enable_extensions: true,
            persist_session: false,
            settings_manager: Some(settings),
            model_registry: Some(model_registry),
            ..Default::default()
        };
        let (session, _) = match create_agent_session(options).await {
            Ok(created) => created,
            Err(error) => {
                return SubagentRunOutput {
                    exit_code: 1,
                    stderr: format!("Failed to create subagent session: {error}"),
                    ..Default::default()
                };
            }
        };

        let subscription = session.subscribe(Arc::new(move |event: AgentSessionEvent| {
            if let AgentSessionEvent::MessageEnd { message } = event {
                if let Ok(value) = serde_json::to_value(&message) {
                    on_message(value);
                }
            }
        }));

        let prompt_text = format!("Task: {}", spec.task);
        let mut abort_rx = abort;
        let prompt_fut = session.prompt(&prompt_text, None);
        tokio::pin!(prompt_fut);
        let abort_fut = async {
            pi_extension_api::wait_aborted(&mut abort_rx).await;
            session.abort().await;
        };
        tokio::pin!(abort_fut);
        let mut abort_done = false;
        let mut aborted = false;
        let prompt_result = loop {
            tokio::select! {
                res = &mut prompt_fut => break res,
                () = &mut abort_fut, if !abort_done => {
                    abort_done = true;
                    aborted = true;
                }
            }
        };
        subscription.unsubscribe();

        let mut output = SubagentRunOutput::default();
        for message in session.get_messages().await {
            if let Ok(value) = serde_json::to_value(&message) {
                output.messages.push(value);
            }
        }
        if let Err(error) = prompt_result {
            output.exit_code = 1;
            output.stderr = error;
        }
        if aborted {
            output.exit_code = 0;
            output.stop_reason = Some("aborted".to_string());
            output.error_message = Some("Subagent was aborted".to_string());
        }

        #[cfg(feature = "mcp")]
        let connections = session.mcp_connections();
        session.dispatch_shutdown("quit", None).await;
        session.dispose_inner().await;
        #[cfg(feature = "mcp")]
        for connection in connections {
            connection.close().await;
        }
        output
    }
}

impl SubagentRunner for SdkSubagentRunner {
    fn run(&self, spec: SubagentRunSpec, context: SubagentRunContext) -> SubagentRunFuture {
        let runner = self.clone();
        Box::pin(async move { runner.run_session(spec, context).await })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::sync::atomic::{AtomicUsize, Ordering};

    use pi_extension_api::{ExtensionContext, ExtensionUIContext, RuntimeHandle, ToolInvocation};
    use serde_json::{json, Value};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::core::extensions::{
        builtin_extension_registry_with_runner, resolve_web_search_config,
    };

    async fn mock_server() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&bodies);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let sink = Arc::clone(&sink);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 32768];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    sink.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[..n]).to_string());
                    let body = "data: {\"id\":\"1\",\"model\":\"mock-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}/v1"), bodies)
    }

    async fn stall_server() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 32768];
            let _ = socket.read(&mut buf).await;
            let body = "data: {\"id\":\"1\",\"model\":\"mock-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n";
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{body}");
            let _ = socket.write_all(resp.as_bytes()).await;
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });
        format!("http://{addr}/v1")
    }

    fn fixture(dir: &tempfile::TempDir, base_url: &str) -> (String, String) {
        let agent_dir = dir.path().join("agent");
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(agent_dir.join("agents")).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(
            agent_dir.join("agents/general.md"),
            "---\nname: general\ndescription: test\n---\nYou are a helper.",
        )
        .unwrap();
        std::fs::write(
            agent_dir.join("settings.json"),
            json!({
                "defaultProvider": "mock",
                "defaultModel": "mock-model",
                "defaultThinkingLevel": "off",
                "extensionsEnabled": { "subagent": true, "web_search": false }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            agent_dir.join("models.json"),
            json!({
                "providers": { "mock": {
                    "baseUrl": base_url,
                    "api": "openai-completions",
                    "apiKey": "test-key",
                    "models": [{
                        "id": "mock-model",
                        "name": "Mock",
                        "reasoning": false,
                        "input": ["text"],
                        "cost": { "input": 0, "output": 0 },
                        "contextWindow": 128000,
                        "maxTokens": 4096
                    }]
                }}
            })
            .to_string(),
        )
        .unwrap();
        (
            agent_dir.to_string_lossy().to_string(),
            cwd.to_string_lossy().to_string(),
        )
    }

    fn context(agent_dir: &str, cwd: &str) -> ExtensionContext {
        let mut handle = RuntimeHandle::noop();
        let agent_dir = agent_dir.to_string();
        handle.get_agent_dir = Arc::new(move || agent_dir.clone());
        let cwd = cwd.to_string();
        handle.get_cwd = Arc::new(move || cwd.clone());
        handle.get_model = Arc::new(|| "mock/mock-model".to_string());
        handle.get_thinking_level = Arc::new(|| "off".to_string());
        ExtensionContext::new(
            "test-session".into(),
            false,
            ExtensionUIContext::noop(),
            handle,
        )
    }

    fn final_text(result: &Value) -> String {
        result["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .rev()
            .filter(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))
            .find_map(|message| {
                message
                    .get("content")
                    .and_then(Value::as_array)
                    .and_then(|blocks| {
                        blocks
                            .iter()
                            .find_map(|block| block.get("text").and_then(Value::as_str))
                    })
                    .map(str::to_string)
            })
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn sdk_runner_executes_subagent_in_process() {
        let dir = tempfile::tempdir().unwrap();
        let (base_url, bodies) = mock_server().await;
        let (agent_dir, cwd) = fixture(&dir, &base_url);
        let factory_calls = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&factory_calls);
        let runner = SdkSubagentRunner::new(agent_dir.clone())
            .with_extension_factory(Arc::new(move |settings, model_registry, runner| {
                calls.fetch_add(1, Ordering::SeqCst);
                let web_search = resolve_web_search_config(settings, model_registry);
                builtin_extension_registry_with_runner(
                    true,
                    &settings.get_extensions_enabled(),
                    &web_search,
                    &settings.get_web_fetch_config(),
                    runner,
                )
                .unwrap_or_default()
            }))
            .boxed();
        let mut enabled = std::collections::HashMap::new();
        enabled.insert("subagent".to_string(), true);
        let registry = builtin_extension_registry_with_runner(
            true,
            &enabled,
            &Default::default(),
            &Default::default(),
            runner,
        )
        .unwrap();
        assert!(
            registry.tools().iter().any(|tool| tool.name == "subagent"),
            "injected registry must still register the subagent tool"
        );

        let out = registry
            .hook_runner()
            .dispatch_tool_call(
                "subagent",
                json!({ "agent": "general", "task": "say OK" }),
                &context(&agent_dir, &cwd),
                &ToolInvocation::noop(),
            )
            .await
            .expect("subagent handled");

        assert!(!out.is_error, "unexpected error: {out:?}");
        assert_eq!(out.content[0]["text"], "OK");
        let details = out.details.unwrap();
        assert_eq!(details["mode"], "single");
        assert_eq!(details["results"][0]["stopReason"], "stop");
        assert_eq!(details["results"][0]["exitCode"], 0);
        assert_eq!(details["results"][0]["usage"]["turns"], 1);
        assert_eq!(final_text(&details["results"][0]), "OK");
        assert_eq!(factory_calls.load(Ordering::SeqCst), 1);
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert!(
            bodies[0].contains("Task: say OK"),
            "child session must receive the task prompt"
        );
    }

    #[tokio::test]
    async fn sdk_runner_abort_interrupts_in_flight_session() {
        let dir = tempfile::tempdir().unwrap();
        let base_url = stall_server().await;
        let (agent_dir, cwd) = fixture(&dir, &base_url);
        let runner = SdkSubagentRunner::new(agent_dir.clone()).boxed();
        let mut enabled = std::collections::HashMap::new();
        enabled.insert("subagent".to_string(), true);
        let registry = builtin_extension_registry_with_runner(
            true,
            &enabled,
            &Default::default(),
            &Default::default(),
            runner,
        )
        .unwrap();
        let (tx, rx) = tokio::sync::watch::channel(false);
        let invocation =
            ToolInvocation::new("abort-1", Some(rx), pi_extension_api::noop_tool_update());
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let _ = tx.send(true);
        });

        let out = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            registry.hook_runner().dispatch_tool_call(
                "subagent",
                json!({ "agent": "general", "task": "long" }),
                &context(&agent_dir, &cwd),
                &invocation,
            ),
        )
        .await
        .expect("abort must finish the call")
        .expect("subagent handled");

        assert!(out.is_error, "abort must fail the call: {out:?}");
        let details = out.details.unwrap();
        assert_eq!(details["results"][0]["stopReason"], "aborted");
        assert_eq!(
            details["results"][0]["errorMessage"],
            "Subagent was aborted"
        );
        assert!(
            out.content[0]["text"]
                .as_str()
                .is_some_and(|text| text.contains("aborted")),
            "got: {}",
            out.content[0]["text"]
        );
    }
}
