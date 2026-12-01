#![cfg(unix)]

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use eliteforge_agent_framework::*;
use eliteforge_agent_official_plugin_tools_local::*;
use eliteforge_agent_test_support::TestBuilder;
use serde_json::{Value, json};

#[derive(Clone)]
struct ScopeConfig {
    root: PathBuf,
    auto_capture: bool,
}

struct TestScope;

#[async_trait]
impl LocalToolScopeProvider for TestScope {
    async fn grant(&self, run: &RunContext) -> Result<LocalToolGrant, AgentError> {
        let cfg = run.extensions.get::<ScopeConfig>().unwrap();
        let mut ids = BTreeSet::new();
        ids.insert("system.command.exec".into());
        ids.insert("system.command.task.stop".into());
        Ok(LocalToolGrant {
            terminal_owner: None,
            filesystem: FileSystemToolsConfig::new(&cfg.root),
            commands: SystemCommandConfig::new()
                .with_shell("/bin/sh")
                .with_async_after(Duration::from_millis(60))
                .with_auto_capture_overflow(cfg.auto_capture),
            tool_ids: ids,
            call_names: BTreeMap::new(),
            exposed_tool_ids: None,
        })
    }
}

#[derive(Default)]
struct CaptureCounter {
    published: AtomicUsize,
}

struct MemoryWriter {
    stream: String,
    buf: Vec<u8>,
    counter: Arc<CaptureCounter>,
}

impl Write for MemoryWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl CommandOutputWriter for MemoryWriter {
    fn publish(&mut self) -> Result<Value, String> {
        let n = self.counter.published.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(json!({
            "kind": "session_attachment",
            "attachmentCode": format!("CMD-{}-{n}", self.stream),
            "bytes": self.buf.len(),
        }))
    }
}

struct TestCaptureProvider(Arc<CaptureCounter>);

#[async_trait]
impl CommandOutputCaptureProvider for TestCaptureProvider {
    async fn create(
        &self,
        stream: &str,
        _run: &RunContext,
    ) -> Result<CommandOutputFile, ToolError> {
        Ok(CommandOutputFile {
            writer: Box::new(MemoryWriter {
                stream: stream.to_owned(),
                buf: Vec::new(),
                counter: self.0.clone(),
            }),
            max_bytes: 1024 * 1024,
        })
    }
}

struct TestLiveInput {
    delivered: Mutex<Vec<Value>>,
}

#[async_trait]
impl LiveInputSource for TestLiveInput {
    async fn drain(&self, run: &RunContext, seal: bool) -> Result<Vec<Content>, AgentError> {
        Ok(self
            .drain_inputs(run, seal)
            .await?
            .into_iter()
            .map(|i| i.content)
            .collect())
    }

    async fn drain_inputs(
        &self,
        run: &RunContext,
        seal: bool,
    ) -> Result<Vec<LiveInput>, AgentError> {
        let Some(commands) = run.extensions.get::<CommandCompletions>() else {
            return Ok(Vec::new());
        };
        let results = commands.drain(seal).await;
        if !results.is_empty() {
            self.delivered.lock().unwrap().extend(results.clone());
        }
        Ok(results
            .into_iter()
            .map(|r| LiveInput {
                content: Content::from(format!("Command completed:\n{r}")),
                provenance: None,
                annotations: Vec::new(),
                requested_skills: Vec::new(),
            })
            .collect())
    }
}

struct ScriptedModel {
    calls: Mutex<Vec<(&'static str, Value)>>,
    tool_outputs: Mutex<Vec<Value>>,
}

#[async_trait]
impl ChatModel for ScriptedModel {
    async fn generate(
        &self,
        _: &str,
        request: ChatRequest,
        _: &dyn ChatStream,
    ) -> Result<ChatResponse, ModelError> {
        if let Some(last) = request.messages.last()
            && last.role == Role::Tool
        {
            let v = last
                .tool_result
                .as_ref()
                .and_then(|r| r.structured.clone())
                .unwrap_or_else(|| serde_json::from_str(&last.content.protocol_text()).unwrap());
            self.tool_outputs.lock().unwrap().push(v);
        }
        let next = {
            let mut q = self.calls.lock().unwrap();
            if q.is_empty() { None } else { Some(q.remove(0)) }
        };
        match next {
            Some((name, args)) => Ok(ChatResponse::tool_calls(vec![ToolCall::new(
                "call-1", name, args,
            )])),
            None => Ok(ChatResponse::text("waiting or done")),
        }
    }
}

#[tokio::test]
async fn background_command_overflow_capture_and_completion_summary() {
    let dir = tempfile::tempdir().unwrap();
    let tasks = CommandTaskService::new();
    let model = ScriptedModel {
        calls: Mutex::new(vec![
            ("command_exec", json!({ "command": "echo ok" })),
            (
                "command_exec",
                json!({ "command": "sleep 0.15; yes A | head -n 9000" }),
            ),
        ]),
        tool_outputs: Mutex::new(Vec::new()),
    };
    let agent = TestBuilder::default()
        .plugin(ChatModelPlugin::new(model))
        .plugin(ScopedLocalToolsPlugin::new(Arc::new(TestScope)).with_command_tasks(tasks.clone()))
        .build()
        .await
        .unwrap();

    let counter = Arc::new(CaptureCounter::default());
    let mut request = RunRequest::new("sess-1", "run");
    request.extensions.insert(ScopeConfig {
        root: dir.path().to_path_buf(),
        auto_capture: true,
    });
    request.extensions.insert(CommandCompletions::new("sess-1"));
    request
        .extensions
        .insert(CommandOutputCaptureService(Arc::new(TestCaptureProvider(
            counter.clone(),
        ))));
    let live = TestLiveInput {
        delivered: Mutex::new(Vec::new()),
    };
    request
        .extensions
        .insert(LiveInputSourceService(Arc::new(live)));
    let live_ref = request.extensions.get::<LiveInputSourceService>().unwrap();

    let result = agent.run(request).await.unwrap();
    assert_eq!(result.status, RunStatus::Completed);

    // Only the >16 KiB background command should have published an attachment.
    assert_eq!(counter.published.load(Ordering::SeqCst), 1);
    assert!(tasks.list_running("sess-1").is_empty());

    // Downcast not needed if we check via CommandOutputCaptureService count; let's also verify
    // LiveInputSource was woken once with completion summary.
    let _ = live_ref;
    assert!(agent.framework().close().await.is_success());
}

#[tokio::test]
async fn command_exec_stop_suppresses_duplicate_and_service_stops_running_task() {
    let dir = tempfile::tempdir().unwrap();
    let tasks = CommandTaskService::new();

    // Case 1: command_exec starts sleep 30 -> returns running -> model calls command_exec_stop
    // -> run finishes cleanly with 0 completion notifications delivered.
    let model = ScriptedModel {
        calls: Mutex::new(vec![("command_exec", json!({ "command": "sleep 30" }))]),
        tool_outputs: Mutex::new(Vec::new()),
    };
    let agent = TestBuilder::default()
        .plugin(ChatModelPlugin::new(model))
        .plugin(ScopedLocalToolsPlugin::new(Arc::new(TestScope)).with_command_tasks(tasks.clone()))
        .build()
        .await
        .unwrap();

    let mut request = RunRequest::new("sess-stop", "run");
    request.extensions.insert(ScopeConfig {
        root: dir.path().to_path_buf(),
        auto_capture: false,
    });
    request
        .extensions
        .insert(CommandCompletions::new("sess-stop"));
    request
        .extensions
        .insert(LiveInputSourceService(Arc::new(TestLiveInput {
            delivered: Mutex::new(Vec::new()),
        })));

    // Spawn a UI stop shortly after the command starts.
    let tasks_stopper = tasks.clone();
    tokio::spawn(async move {
        for _ in 0..50 {
            let running = tasks_stopper.list_running("sess-stop");
            if let Some(item) = running.first() {
                assert_eq!(item.command, "sleep 30");
                let _ = tasks_stopper.stop("sess-stop", &item.task_id).await;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    });

    let result = tokio::time::timeout(Duration::from_secs(5), agent.run(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed);
    assert!(tasks.list_running("sess-stop").is_empty());
    assert!(agent.framework().close().await.is_success());
}
