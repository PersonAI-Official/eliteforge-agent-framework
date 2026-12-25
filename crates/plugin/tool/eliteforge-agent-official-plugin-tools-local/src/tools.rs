use std::{fs, path::Path};

use async_trait::async_trait;
use eliteforge_agent_core::{RunContext, Tool, ToolBinding, ToolDescriptor, ToolError, ToolOutput};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::edits;
use crate::filesystem::{FileSystemRoot, SystemCommandConfig};
use crate::tasks::{
    CommandRequest, CommandTaskManager, INITIAL_READ_BYTES, MAX_READ_BYTES, MAX_READ_WAIT,
};

pub(crate) fn read_only_bindings(filesystem: FileSystemRoot) -> Vec<ToolBinding> {
    vec![
        ToolBinding::new(
            list_descriptor(),
            ListTool {
                filesystem: filesystem.clone(),
            },
        ),
        ToolBinding::new(
            stat_descriptor(),
            StatTool {
                filesystem: filesystem.clone(),
            },
        ),
    ]
    .into_iter()
    .map(|tool| tool.with_domain_code("fs"))
    .chain(crate::search::bindings(filesystem))
    .collect()
}

pub(crate) fn coordinated_text_binding(filesystem: FileSystemRoot) -> ToolBinding {
    crate::coordinated_tools::binding(
        read_text_descriptor(),
        filesystem.clone(),
        Some(std::sync::Arc::new(ReadTextTool { filesystem })),
    )
    .with_domain_code("fs")
}

pub(crate) fn write_bindings(filesystem: FileSystemRoot) -> Vec<ToolBinding> {
    vec![
        crate::coordinated_tools::binding(write_text_descriptor(), filesystem.clone(), None),
        crate::coordinated_tools::binding(patch_descriptor(), filesystem, None),
    ]
}

pub(crate) fn system_command_bindings(
    config: SystemCommandConfig,
    tasks: CommandTaskManager,
) -> Vec<ToolBinding> {
    vec![
        ToolBinding::new(
            {
                let mut descriptor = system_command_descriptor();
                let shell = config
                    .configured_shell()
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or_else(crate::command_shell::default_shell_program);
                descriptor = descriptor
                    .with_model_display_arg("host_os", std::env::consts::OS)
                    .with_model_display_arg("shell", shell.display());
                descriptor
            },
            SystemCommandTool {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        )
        .parallel_safe(),
        ToolBinding::new(
            system_command_task_stop_descriptor(),
            SystemCommandTaskStopTool {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        ),
        ToolBinding::new(
            system_command_task_write_descriptor(),
            SystemCommandTaskWriteTool {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        ),
        ToolBinding::new(
            system_command_list_descriptor(),
            SystemCommandListTool { tasks, config },
        )
        .parallel_safe(),
    ]
    .into_iter()
    .map(|tool| tool.with_domain_code("command"))
    .collect()
}

fn read_text_descriptor() -> ToolDescriptor {
    ToolDescriptor::new(
        "filesystem.read_text",
        "fs_read_text","plugin.tools.local.description.filesystem_read_text",
        json!({
            "type":"object", "additionalProperties":false, "oneOf":[{"required":["path"],"not":{"required":["fileRef"]}},{"required":["fileRef"],"not":{"required":["path"]}}],
            "properties": {
                "fileRef":{"type":"object","description":"Host-authorized file reference; workspace_path references use the normal directory grant."},
                "path":{"type":"string", "minLength":1},
                "startLine":{"type":"integer", "minimum":1},
                "endLine":{"type":"integer", "minimum":1},
                "maxBytes":{"type":"integer", "minimum":1}
            }
        }),
    ).with_display_resource(include_str!("tool-display.json"))
        .with_model_display_resource(include_str!("model-tool-display.json")).with_operation_kind(eliteforge_agent_core::ToolOperationKind::Query)
}

fn list_descriptor() -> ToolDescriptor {
    ToolDescriptor::new(
        "filesystem.list",
        "fs_list",
        "plugin.tools.local.description.filesystem_list",
        json!({
            "type":"object", "additionalProperties":false, "required":["path"],
            "properties": {
                "path":{"type":"string", "minLength":1},
                "recursive":{"type":"boolean"},
                "maxDepth":{"type":"integer", "minimum":0},
                "includeHidden":{"type":"boolean"},
                "filesOnly":{"type":"boolean"},
                "directoriesOnly":{"type":"boolean"},
                "maxResults":{"type":"integer", "minimum":1}
            }
        }),
    )
    .with_display_resource(include_str!("tool-display.json"))
    .with_model_display_resource(include_str!("model-tool-display.json"))
    .with_operation_kind(eliteforge_agent_core::ToolOperationKind::Query)
}

fn stat_descriptor() -> ToolDescriptor {
    ToolDescriptor::new(
        "filesystem.stat",
        "fs_stat","plugin.tools.local.description.filesystem_stat",
        json!({
            "type":"object", "additionalProperties":false, "required":["path"],
            "properties": { "path":{"type":"string", "minLength":1}, "followSymlink":{"type":"boolean"} }
        }),
    ).with_display_resource(include_str!("tool-display.json"))
        .with_model_display_resource(include_str!("model-tool-display.json")).with_operation_kind(eliteforge_agent_core::ToolOperationKind::Query)
}

fn write_text_descriptor() -> ToolDescriptor {
    ToolDescriptor::new("filesystem.write_text", "fs_write_text","plugin.tools.local.description.filesystem_write_text",
        json!({"type":"object","additionalProperties":false,"required":["path","content","mode"],"properties":{
            "path":{"type":"string","minLength":1},"content":{"type":"string"},
            "mode":{"type":"string","enum":["create","overwrite","append"]}
        }}))
        .with_display_resource(include_str!("tool-display.json"))
        .with_model_display_resource(include_str!("model-tool-display.json"))
        .with_operation_kind(eliteforge_agent_core::ToolOperationKind::Command)
}
fn patch_descriptor() -> ToolDescriptor {
    ToolDescriptor::new("filesystem.apply_patch", "fs_apply_patch","plugin.tools.local.description.filesystem_apply_patch",
        json!({"type":"object","oneOf":[
            {"type":"object","additionalProperties":false,"required":["mode","path","oldText","newText"],"properties":{
                "mode":{"const":"text"},"path":{"type":"string","minLength":1},"oldText":{"type":"string","minLength":1},"newText":{"type":"string"},
                "replaceAll":{"type":"boolean","description":"Replace every exact match; true requires expectedCount."},"expectedCount":{"type":"integer","minimum":1,"description":"Expected exact match count; required when replaceAll is true."}},"allOf":[{"if":{"required":["replaceAll"],"properties":{"replaceAll":{"const":true}}},"then":{"required":["expectedCount"]}}]},
            {"type":"object","additionalProperties":false,"required":["mode","patch"],"properties":{
                "mode":{"const":"patch"},"patch":{"type":"string","minLength":1,"maxLength":4194304,"description":"For a move use *** Update File: old/path followed by *** Move to: new/path inside the patch envelope."},"cwd":{"type":"string","minLength":1},"dryRun":{"type":"boolean"}}}
        ]}))
        .with_display_resource(include_str!("tool-display.json"))
        .with_model_display_resource(include_str!("model-tool-display.json"))
        .with_operation_kind(eliteforge_agent_core::ToolOperationKind::Command)
}

fn system_command_descriptor() -> ToolDescriptor {
    let input_schema = json!({
        "type":"object", "additionalProperties":false, "required":["command"],
        "properties": {
            "lifecycle":{"type":"string","enum":["task","service"],"default":"task","description":"Use service for long-lived servers or watchers that should survive this run. It returns immediately and has no command timeout; task waits for completion and may resume the Agent."},
            "command":{"type":"string", "minLength":1, "description":"Complete command text. The host shell interprets quoting, lists, pipes, redirections and paths with spaces."},
            "captureToFile":{"type":"boolean", "default":false, "description":"Save raw output as host-managed session files independently of the preview ring buffer."},
            "args":{"type":"array", "items":{"type":"string"}, "description":"Removed from the model contract. Kept only so legacy calls fail with an explicit retry message."},
            "cwd":{"type":"string", "minLength":1},
            "stdin":{"type":"string", "maxLength":65536},
            "sudo":{"type":"boolean", "description":"Elevate with sudo using private host password input only when required. Supply the underlying command, without sudo. Passwords must NEVER appear in command, stdin, env or ask_user. Incompatible with stdin, interactive and tty; elevated commands receive EOF after authentication."},
            "interactive":{"type":"boolean", "description":"Keep stdin open for command_exec_write."},
            "tty":{"type":"boolean", "description":"Use a PTY; implies interactive input and combines stdout/stderr into stdout."},
            "rows":{"type":"integer", "minimum":1, "maximum":1000},
            "cols":{"type":"integer", "minimum":1, "maximum":1000},
            "env":{"type":"object", "additionalProperties":{"type":"string"}}
        }
    });
    ToolDescriptor::new(
        "system.command.exec",
        "command_exec",
        "plugin.tools.local.description.system_command_exec",
        input_schema.clone(),
    )
    .with_model_input_schema(command_model_schema(input_schema))
    .with_display_resource(include_str!("tool-display.json"))
    .with_model_display_resource(include_str!("model-tool-display.json"))
    .with_operation_kind(eliteforge_agent_core::ToolOperationKind::Command)
}

fn command_model_schema(mut schema: Value) -> Value {
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        properties.remove("args");
    }
    schema
}

fn system_command_task_stop_descriptor() -> ToolDescriptor {
    ToolDescriptor::new(
        "system.command.task.stop",
        "command_exec_stop",
        "plugin.tools.local.description.system_command_task_stop",
        json!({
            "type":"object", "additionalProperties":false, "required":["taskId"],
            "properties": {
                "taskId":{"type":"string", "minLength":1},
                "stdoutCursor":{"type":"integer", "minimum":0},
                "stderrCursor":{"type":"integer", "minimum":0},
                "maxBytes":{"type":"integer", "minimum":1, "maximum":65536}
            }
        }),
    )
    .with_display_resource(include_str!("tool-display.json"))
    .with_model_display_resource(include_str!("model-tool-display.json"))
    .with_operation_kind(eliteforge_agent_core::ToolOperationKind::Command)
}

fn system_command_task_write_descriptor() -> ToolDescriptor {
    ToolDescriptor::new(
        "system.command.task.write",
        "command_exec_write","plugin.tools.local.description.system_command_task_write",
        json!({"type":"object", "additionalProperties":false, "required":["taskId"], "properties":{
            "taskId":{"type":"string", "minLength":1},
            "data":{"type":"string", "maxLength":65536, "description":"Input text to write. Omit or leave empty with closeStdin=false to read output without writing input."},
            "closeStdin":{"type":"boolean"}, "stdoutCursor":{"type":"integer", "minimum":0},
            "stderrCursor":{"type":"integer", "minimum":0}, "waitMs":{"type":"integer", "minimum":0, "maximum":10000},
            "maxBytes":{"type":"integer", "minimum":1, "maximum":65536}
        }}),
    ).with_display_resource(include_str!("tool-display.json"))
        .with_model_display_resource(include_str!("model-tool-display.json")).with_single_input().with_operation_kind(eliteforge_agent_core::ToolOperationKind::Command)
}

fn system_command_list_descriptor() -> ToolDescriptor {
    ToolDescriptor::new(
        "system.command.list",
        "command_exec_list",
        "plugin.tools.local.description.system_command_list",
        json!({"type":"object", "additionalProperties":false, "properties":{
            "includeCompleted":{"type":"boolean"}
        }}),
    )
    .with_display_resource(include_str!("tool-display.json"))
    .with_model_display_resource(include_str!("model-tool-display.json"))
    .with_operation_kind(eliteforge_agent_core::ToolOperationKind::Query)
}

#[derive(Clone)]
struct ReadTextTool {
    filesystem: FileSystemRoot,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReadTextInput {
    path: Option<String>,
    file_ref: Option<Value>,
    start_line: Option<usize>,
    end_line: Option<usize>,
    max_bytes: Option<usize>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReadTextOutput {
    path: Option<String>,
    file_name: Option<String>,
    file_ref: Option<Value>,
    content: String,
    start_line: usize,
    end_line: usize,
    version: String,
    total_lines: usize,
    truncated: bool,
}

#[async_trait]
impl Tool for ReadTextTool {
    async fn call(&self, arguments: Value, context: &RunContext) -> Result<ToolOutput, ToolError> {
        let mut input: ReadTextInput = parse(arguments)?;
        if input.path.is_some() == input.file_ref.is_some() {
            return Err(ToolError::Failed(
                "provide exactly one of path and fileRef".into(),
            ));
        }
        if let Some(reference) = input.file_ref.clone() {
            if reference.get("kind").and_then(Value::as_str) == Some("workspace_path") {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct WorkspacePath {
                    kind: String,
                    path: String,
                }
                let reference: WorkspacePath = parse(reference)?;
                debug_assert_eq!(reference.kind, "workspace_path");
                input.path = Some(reference.path);
            } else {
                let reader = context
                    .extensions
                    .get::<crate::FileReferenceReaderService>()
                    .ok_or_else(|| {
                        ToolError::Failed(
                            "this host does not provide a file reference reader".into(),
                        )
                    })?;
                return read_reference_text(&self.filesystem, &reader, reference, input, context)
                    .await;
            }
        }
        let filesystem = self.filesystem.clone();
        let context = context.clone();
        blocking(move || {
            edits::ensure_active(&context)?;
            read_text(filesystem, input, &context)
        })
        .await
    }
}

/// Stream a `fileRef` through chunked `FileReferenceReader::read_range` calls
/// and render only the requested line window. The whole file is never held in
/// memory: state is one chunk plus a bounded pending-line prefix and the
/// returned content. Reading stops as soon as `endLine` is reached or the
/// `maxBytes` output budget is exhausted.
async fn read_reference_text(
    filesystem: &FileSystemRoot,
    reader: &crate::FileReferenceReaderService,
    reference: Value,
    input: ReadTextInput,
    context: &RunContext,
) -> Result<ToolOutput, ToolError> {
    const CHUNK_BYTES: usize = 256 * 1024;
    let start_line = input.start_line.unwrap_or(1);
    if start_line == 0 {
        return Err(ToolError::Failed(
            "startLine must be greater than zero".into(),
        ));
    }
    if input.end_line.is_some_and(|end_line| end_line < start_line) {
        return Err(ToolError::Failed(
            "endLine must be greater than or equal to startLine".into(),
        ));
    }
    let max_bytes = filesystem.max_read_bytes(input.max_bytes);
    let max_edit_bytes = filesystem.max_edit_bytes();
    let mut stream = ReferenceTextStream::new(start_line, input.end_line, max_bytes);
    let mut offset = 0_u64;
    let mut name: Option<String> = None;
    let mut resolved_reference: Option<Value> = None;
    let fallback_reference = reference.clone();
    loop {
        edits::ensure_active(context)?;
        let range = reader
            .0
            .read_range(reference.clone(), offset, CHUNK_BYTES, context)
            .await?;
        if name.is_none() {
            name = Some(range.name.clone());
        }
        if resolved_reference.is_none() {
            resolved_reference = Some(range.reference.clone());
        }
        // Check the total size from the first range before reading further.
        if range.size_bytes > max_edit_bytes as u64 {
            return Err(ToolError::Failed(
                "referenced file exceeds input limit".into(),
            ));
        }
        if range.bytes.is_empty() {
            break;
        }
        let next = range.next_offset();
        if next <= offset {
            break;
        }
        stream.feed_chunk(&range.bytes)?;
        offset = next;
        if stream.stopped || range.eof() {
            break;
        }
    }
    stream.finish()?;
    json_output(ReadTextOutput {
        path: None,
        file_name: name,
        file_ref: resolved_reference.or(Some(fallback_reference)),
        content: stream.content,
        start_line,
        end_line: stream.last_line,
        // `fileRef` reads are not workspace edits and carry no edit version
        // credential. Workspace path reads still return a sha256 version.
        version: String::new(),
        total_lines: stream.line_no,
        truncated: stream.truncated,
    })
}

/// Incremental line renderer for `fs_read_text` fileRef reads.
///
/// Mirrors the workspace `render_text` line window (`startLine`/`endLine`,
/// `maxBytes`, UTF-8 boundary truncation, `\r\n` stripping) while consuming
/// validated UTF-8 chunks. `line_no` counts lines seen (including a line cut
/// off by `maxBytes`); `total_lines` in the response is therefore the number
/// of lines scanned, which equals the real file total only when the scan
/// reached EOF (no early stop at `endLine` or by truncation).
struct ReferenceTextStream {
    start_line: usize,
    end_limit: Option<usize>,
    max_bytes: usize,
    content: String,
    truncated: bool,
    last_line: usize,
    line_no: usize,
    pending: Vec<u8>,
    utf8_carry: Vec<u8>,
    line_in_progress: bool,
    stopped: bool,
}

impl ReferenceTextStream {
    fn new(start_line: usize, end_limit: Option<usize>, max_bytes: usize) -> Self {
        Self {
            start_line,
            end_limit,
            max_bytes,
            content: String::new(),
            truncated: false,
            last_line: start_line.saturating_sub(1),
            line_no: 0,
            pending: Vec::new(),
            utf8_carry: Vec::new(),
            line_in_progress: false,
            stopped: false,
        }
    }

    /// Validate UTF-8 incrementally and feed the valid prefix into the line
    /// splitter. A trailing incomplete scalar is carried into the next chunk.
    fn feed_chunk(&mut self, chunk: &[u8]) -> Result<(), ToolError> {
        if self.stopped || chunk.is_empty() {
            return Ok(());
        }
        let mut data = std::mem::take(&mut self.utf8_carry);
        data.extend_from_slice(chunk);
        let valid_len = match std::str::from_utf8(&data) {
            Ok(_) => data.len(),
            Err(error) => match error.error_len() {
                Some(_) => return Err(ToolError::Failed("file is not UTF-8 text".into())),
                None => error.valid_up_to(),
            },
        };
        let valid = std::str::from_utf8(&data[..valid_len])
            .map_err(|_| ToolError::Failed("file is not UTF-8 text".into()))?;
        self.utf8_carry = data[valid_len..].to_vec();
        if valid.as_bytes().contains(&0) {
            return Err(ToolError::Failed("binary files are not supported".into()));
        }
        let bytes = valid.as_bytes();
        let mut pos = 0;
        while pos < bytes.len() && !self.stopped {
            if let Some(rel) = bytes[pos..].iter().position(|byte| *byte == b'\n') {
                self.push_line_part(&bytes[pos..pos + rel]);
                if self.stopped {
                    break;
                }
                self.finish_line(true);
                pos += rel + 1;
            } else {
                self.push_line_part(&bytes[pos..]);
                pos = bytes.len();
            }
        }
        Ok(())
    }

    /// Append bytes of the current line. Skipped lines (`line < startLine`)
    /// are not buffered. An in-progress emitted line that can no longer fit
    /// the output budget is truncated immediately, so a huge single line
    /// never accumulates in memory.
    fn push_line_part(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.line_in_progress = true;
        if self.line_no + 1 < self.start_line {
            // The whole line is skipped: only its newline matters for counting.
            self.pending.clear();
            return;
        }
        self.pending.extend_from_slice(bytes);
        // A trailing `\r` may be stripped if a newline follows; do not let it
        // cause a premature truncation decision.
        let pending_len = if self.pending.last() == Some(&b'\r') {
            self.pending.len() - 1
        } else {
            self.pending.len()
        };
        let prefix = usize::from(!self.content.is_empty());
        let remaining = self.max_bytes.saturating_sub(self.content.len());
        if pending_len.saturating_add(prefix) > remaining {
            self.truncate_pending_line();
        }
    }

    fn truncate_pending_line(&mut self) {
        if !self.content.is_empty() {
            append_limited(&mut self.content, "\n", self.max_bytes);
        }
        let text = std::str::from_utf8(&self.pending)
            .unwrap_or_default()
            .to_owned();
        append_limited(&mut self.content, &text, self.max_bytes);
        self.truncated = true;
        // The partially scanned line counts as a scanned line.
        self.line_no += 1;
        self.pending.clear();
        self.line_in_progress = false;
        self.stopped = true;
    }

    fn finish_line(&mut self, newline_terminated: bool) {
        self.line_no += 1;
        let line_no = self.line_no;
        let mut line = String::from_utf8(std::mem::take(&mut self.pending)).unwrap_or_default();
        if newline_terminated && line.ends_with('\r') {
            line.pop();
        }
        self.line_in_progress = false;
        if line_no >= self.start_line {
            let prefix = (!self.content.is_empty()).then_some("\n");
            if prefix
                .is_some_and(|prefix| append_limited(&mut self.content, prefix, self.max_bytes))
                || append_limited(&mut self.content, &line, self.max_bytes)
            {
                self.truncated = true;
                self.stopped = true;
                return;
            }
            self.last_line = line_no;
        }
        if self.end_limit.is_some_and(|end| line_no >= end) {
            self.stopped = true;
        }
    }

    /// Flush the final unterminated line (if any) and reject a dangling,
    /// incomplete UTF-8 scalar. A trailing incomplete scalar after an early
    /// stop is simply unread input, not an error.
    fn finish(&mut self) -> Result<(), ToolError> {
        if !self.stopped && !self.utf8_carry.is_empty() {
            return Err(ToolError::Failed("file is not UTF-8 text".into()));
        }
        if !self.stopped && (self.line_in_progress || !self.pending.is_empty()) {
            self.finish_line(false);
        }
        Ok(())
    }
}

fn read_text(
    filesystem: FileSystemRoot,
    input: ReadTextInput,
    context: &RunContext,
) -> Result<ToolOutput, ToolError> {
    let resolved = filesystem.resolve(
        input
            .path
            .as_deref()
            .ok_or_else(|| ToolError::Failed("path is required".into()))?,
    )?;
    let bytes = edits::read(&resolved.path, filesystem.max_edit_bytes())?
        .ok_or_else(|| ToolError::Failed("file does not exist".into()))?;
    let path = filesystem.display(&resolved.root, &resolved.path);
    let name = resolved
        .path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    let reference = Some(json!({"kind":"workspace_path", "path":path}));
    render_text(
        &filesystem,
        input,
        bytes,
        Some(path),
        name,
        reference,
        context,
    )
}

fn render_text(
    filesystem: &FileSystemRoot,
    input: ReadTextInput,
    bytes: Vec<u8>,
    path: Option<String>,
    file_name: Option<String>,
    file_ref: Option<Value>,
    context: &RunContext,
) -> Result<ToolOutput, ToolError> {
    edits::ensure_active(context)?;
    let source = edits::text(&bytes)?;
    let version = edits::version(&bytes);
    let start_line = input.start_line.unwrap_or(1);
    if start_line == 0 {
        return Err(ToolError::Failed(
            "startLine must be greater than zero".into(),
        ));
    }
    let end_limit = input.end_line;
    if end_limit.is_some_and(|end_line| end_line < start_line) {
        return Err(ToolError::Failed(
            "endLine must be greater than or equal to startLine".into(),
        ));
    }
    let max_bytes = filesystem.max_read_bytes(input.max_bytes);
    let mut content = String::new();
    let mut truncated = false;
    let mut last_line = start_line.saturating_sub(1);
    for (index, line) in source.lines().enumerate() {
        let line_number = index + 1;
        if line_number < start_line {
            continue;
        }
        if end_limit.is_some_and(|end_line| line_number > end_line) {
            break;
        }
        let prefix = (!content.is_empty()).then_some("\n");
        if prefix.is_some_and(|prefix| append_limited(&mut content, prefix, max_bytes))
            || append_limited(&mut content, line, max_bytes)
        {
            truncated = true;
            break;
        }
        last_line = line_number;
    }
    json_output(ReadTextOutput {
        path,
        file_name,
        file_ref,
        content,
        start_line,
        end_line: last_line,
        version,
        total_lines: source.lines().count(),
        truncated,
    })
}

#[derive(Clone)]
struct ListTool {
    filesystem: FileSystemRoot,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ListInput {
    path: String,
    recursive: Option<bool>,
    max_depth: Option<usize>,
    include_hidden: Option<bool>,
    files_only: Option<bool>,
    directories_only: Option<bool>,
    max_results: Option<usize>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ListOutput {
    path: String,
    entries: Vec<PathEntry>,
    truncated: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PathEntry {
    path: String,
    name: String,
    is_file: bool,
    is_directory: bool,
    is_symlink: bool,
    size_bytes: Option<u64>,
}

#[async_trait]
impl Tool for ListTool {
    async fn call(&self, arguments: Value, _: &RunContext) -> Result<ToolOutput, ToolError> {
        let input = parse(arguments)?;
        let filesystem = self.filesystem.clone();
        blocking(move || list(filesystem, input)).await
    }
}

fn list(filesystem: FileSystemRoot, input: ListInput) -> Result<ToolOutput, ToolError> {
    if input.files_only.unwrap_or(false) && input.directories_only.unwrap_or(false) {
        return Err(ToolError::Failed(
            "filesOnly and directoriesOnly cannot both be true".into(),
        ));
    }
    let resolved = filesystem.resolve_directory(Some(&input.path))?;
    let mut entries = Vec::new();
    let max_results = filesystem.max_results(input.max_results);
    let recursive = input.recursive.unwrap_or(false);
    let max_depth = if recursive {
        filesystem.max_depth(input.max_depth)
    } else {
        0
    };
    let include_hidden = input.include_hidden.unwrap_or(false);
    let files_only = input.files_only.unwrap_or(false);
    let directories_only = input.directories_only.unwrap_or(false);
    let truncated = walk_entries(
        &resolved.path,
        0,
        max_depth,
        include_hidden,
        &mut |path, metadata| {
            let is_file = metadata.is_file();
            let is_directory = metadata.is_dir();
            if (files_only && !is_file) || (directories_only && !is_directory) {
                return false;
            }
            entries.push(PathEntry {
                path: filesystem.display(&resolved.root, path),
                name: path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string(),
                is_file,
                is_directory,
                is_symlink: metadata.file_type().is_symlink(),
                size_bytes: is_file.then_some(metadata.len()),
            });
            entries.len() >= max_results
        },
    )?;
    json_output(ListOutput {
        path: filesystem.display(&resolved.root, &resolved.path),
        entries,
        truncated,
    })
}

#[derive(Clone)]
struct StatTool {
    filesystem: FileSystemRoot,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StatInput {
    path: String,
    follow_symlink: Option<bool>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StatOutput {
    path: String,
    exists: bool,
    is_file: bool,
    is_directory: bool,
    is_symlink: bool,
    size_bytes: Option<u64>,
    readonly: bool,
}

#[async_trait]
impl Tool for StatTool {
    async fn call(&self, arguments: Value, _: &RunContext) -> Result<ToolOutput, ToolError> {
        let input = parse(arguments)?;
        let filesystem = self.filesystem.clone();
        blocking(move || stat(filesystem, input)).await
    }
}

fn stat(filesystem: FileSystemRoot, input: StatInput) -> Result<ToolOutput, ToolError> {
    let resolved = filesystem.resolve(&input.path)?;
    let metadata = if input.follow_symlink.unwrap_or(false) {
        fs::metadata(&resolved.path)
    } else {
        fs::symlink_metadata(&resolved.path)
    }
    .map_err(|error| ToolError::Failed(format!("stat `{}` failed: {error}", input.path)))?;
    json_output(StatOutput {
        exists: true,
        path: filesystem.display(&resolved.root, &resolved.path),
        is_file: metadata.is_file(),
        is_directory: metadata.is_dir(),
        is_symlink: metadata.file_type().is_symlink(),
        size_bytes: metadata.is_file().then_some(metadata.len()),
        readonly: metadata.permissions().readonly(),
    })
}

struct SystemCommandTool {
    config: SystemCommandConfig,
    tasks: CommandTaskManager,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SystemCommandInput {
    command: String,
    #[serde(default)]
    lifecycle: CommandLifecycle,
    #[serde(default)]
    capture_to_file: bool,
    #[serde(default)]
    args: Option<Vec<String>>,
    cwd: Option<String>,
    stdin: Option<String>,
    #[serde(default)]
    sudo: bool,
    #[serde(default)]
    interactive: bool,
    #[serde(default)]
    tty: bool,
    rows: Option<u16>,
    cols: Option<u16>,
    env: Option<std::collections::BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CommandLifecycle {
    #[default]
    Task,
    Service,
}

#[async_trait]
impl Tool for SystemCommandTool {
    async fn call(&self, arguments: Value, context: &RunContext) -> Result<ToolOutput, ToolError> {
        let input = parse::<SystemCommandInput>(arguments)?;
        let command = input.command.trim().to_owned();
        if command.is_empty() {
            return Err(ToolError::Failed("command is required".into()));
        }
        if input.args.as_ref().is_some_and(|args| !args.is_empty()) {
            return Err(ToolError::Failed(
                "command_exec no longer accepts args; pass the complete command string in command and retry without args".into(),
            ));
        }
        let display_command = if input.sudo {
            format!("sudo {command}")
        } else {
            command.clone()
        };
        let (command, args) =
            self.config
                .invocation(command, None, input.interactive || input.tty)?;
        let cwd = self.config.resolve_cwd(input.cwd.as_deref())?;
        let (command, args, sudo) = if input.sudo {
            if !cfg!(unix) || input.stdin.is_some() || input.tty || input.interactive {
                return Err(ToolError::Failed(
                    "sudo requires a Unix host and cannot combine with stdin, interactive or tty"
                        .into(),
                ));
            }
            let marker = format!("[framework-sudo-{}]", uuid::Uuid::new_v4());
            let sudo = crate::sudo::SudoInput {
                marker: marker.clone(),
                command: command.clone(),
                args: args.clone(),
                submitted: tokio::sync::Mutex::new(false),
            };
            // The wrapper gives the target EOF even for cached/NOPASSWD execution.
            // No model-controlled text is interpolated into shell source.
            let mut elevated = vec![
                "-S".into(),
                "-p".into(),
                marker,
                "--".into(),
                "/bin/sh".into(),
                "-c".into(),
                "exec \"$@\" </dev/null".into(),
                "sudo-command".into(),
                command,
            ];
            elevated.extend(args);
            ("sudo".into(), elevated, Some(sudo))
        } else {
            (command, args, None)
        };
        if input.stdin.as_ref().is_some_and(|data| data.len() > 65536) {
            return Err(ToolError::Failed(
                "initial stdin exceeds 65536 bytes".into(),
            ));
        }
        if input.rows.is_some_and(|v| v == 0 || v > 1000)
            || input.cols.is_some_and(|v| v == 0 || v > 1000)
        {
            return Err(ToolError::Failed(
                "PTY rows and cols must be between 1 and 1000".into(),
            ));
        }
        // Assign the task id before opening captures so hosts can name an
        // explicit capture file after it (cmd-<short id>-<stream>.txt).
        let task_id = crate::tasks::new_task_id();
        let (capture, capture_only_if_overflow) = if input.capture_to_file {
            let provider = context
                .extensions
                .get::<crate::CommandOutputCaptureService>()
                .ok_or_else(|| {
                    ToolError::Failed(
                        "this host does not provide command output file capture".into(),
                    )
                })?;
            (
                Some((
                    provider
                        .0
                        .create(
                            "stdout",
                            crate::CommandOutputCaptureMode::ExplicitCapture,
                            &task_id,
                            context,
                        )
                        .await?,
                    provider
                        .0
                        .create(
                            "stderr",
                            crate::CommandOutputCaptureMode::ExplicitCapture,
                            &task_id,
                            context,
                        )
                        .await?,
                )),
                false,
            )
        } else if self.config.auto_capture_overflow()
            && let Some(provider) = context
                .extensions
                .get::<crate::CommandOutputCaptureService>()
        {
            match (
                provider
                    .0
                    .create(
                        "stdout",
                        crate::CommandOutputCaptureMode::AutoOverflow,
                        &task_id,
                        context,
                    )
                    .await,
                provider
                    .0
                    .create(
                        "stderr",
                        crate::CommandOutputCaptureMode::AutoOverflow,
                        &task_id,
                        context,
                    )
                    .await,
            ) {
                (Ok(stdout), Ok(stderr)) => (Some((stdout, stderr)), true),
                _ => (None, false),
            }
        } else {
            (None, false)
        };
        let service = matches!(input.lifecycle, CommandLifecycle::Service);
        let task = self.tasks.start(
            CommandRequest {
                task_id,
                capture,
                capture_only_if_overflow,
                auto_capture_threshold_bytes: self.config.auto_capture_threshold_bytes(),
                env_remove: Vec::new(),
                session_id: context.session_id.clone(),
                command,
                display_command: Some(display_command),
                args,
                cwd,
                stdin: input.stdin,
                env: input.env.unwrap_or_default(),
                interactive: input.interactive || input.sudo,
                sudo,
                tty: input.tty,
                rows: input.rows.unwrap_or(24),
                cols: input.cols.unwrap_or(80),
            },
            self.config.timeout(),
            service,
            self.config.max_output_bytes(),
        )?;
        // A task may outlive its run only after the caller accepts its taskId.
        // Dropped/per-tool-timed-out initial waits otherwise leave an orphan.
        struct PendingCommand {
            task: std::sync::Arc<crate::tasks::CommandTask>,
            accepted: bool,
        }
        impl Drop for PendingCommand {
            fn drop(&mut self) {
                if !self.accepted {
                    self.task.request_stop();
                }
            }
        }
        let mut pending = PendingCommand {
            task: task.clone(),
            accepted: false,
        };
        let waiting = async {
            let progress = context
                .extensions
                .get::<crate::CommandProgressSinkService>();
            let deadline = if service {
                tokio::time::Instant::now()
            } else {
                tokio::time::Instant::now() + self.config.async_after()
            };
            let (mut stdout_cursor, mut stderr_cursor) = (0, 0);
            loop {
                task.supply_sudo_password(context).await?;
                let page = task.view(stdout_cursor, stderr_cursor, INITIAL_READ_BYTES);
                let (stdout, stderr, next_stdout, next_stderr, terminal) = page.progress();
                if let Some(progress) = &progress {
                    if !stdout.is_empty() {
                        progress.0.chunk(context, "stdout", stdout);
                    }
                    if !stderr.is_empty() {
                        progress.0.chunk(context, "stderr", stderr);
                    }
                }
                stdout_cursor = next_stdout;
                stderr_cursor = next_stderr;
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if terminal || remaining.is_zero() {
                    break;
                }
                task.wait_for_output(stdout_cursor, stderr_cursor, remaining)
                    .await;
            }
            Ok::<_, ToolError>((stdout_cursor, stderr_cursor))
        };
        let (mut stdout_cursor, mut stderr_cursor) = if service {
            // A service's startup response must not race run cancellation and
            // accidentally stop the process while the Agent is finishing.
            waiting.await?
        } else {
            tokio::select! {
                result = waiting => result?,
                _ = context.cancellation.cancelled() => {
                    task.request_stop();
                    task.wait_for_terminal(std::time::Duration::from_secs(3)).await;
                    return Err(ToolError::Failed("command was stopped because its Agent run was cancelled".into()));
                }
            }
        };
        let output = task.initial_view();
        let running = !output.progress().4;
        let completions = (!service)
            .then(|| {
                context
                    .extensions
                    .get::<crate::CommandCompletions>()
                    .filter(|service| {
                        running
                            && service.session_id == context.session_id
                            && !input.interactive
                            && !input.tty
                            && (!input.sudo || !task.stdin_open())
                    })
            })
            .flatten();
        let mut output =
            serde_json::to_value(output).map_err(|error| ToolError::Failed(error.to_string()))?;
        if completions.is_some() {
            output["completionNotification"] = json!("registered");
            output["followUp"] = json!(
                "Automatic completion notification is registered. Continue independent work in parallel, or briefly report progress and end your turn with no tool calls (do NOT poll with sleep/ps) — the runtime will automatically resume you when the command exits."
            );
        }
        if service {
            output["followUp"] = json!(
                "This command is a long-running service and will continue after your response. Check readiness using its output or a health check, then finish the turn without waiting for process exit."
            );
        }
        if let Some(completions) = completions {
            let mut run = context.clone();
            run.extensions.remove::<crate::CommandCompletions>();
            let completions_guard = completions.clone();
            let task_id = task.task_id().to_owned();
            completions.tasks.lock().await.spawn(async move {
                let progress = run.extensions.get::<crate::CommandProgressSinkService>();
                loop {
                    let page = task.view(stdout_cursor, stderr_cursor, INITIAL_READ_BYTES);
                    let (stdout, stderr, next_stdout, next_stderr, terminal) = page.progress();
                    if let Some(progress) = &progress {
                        if !stdout.is_empty() {
                            progress.0.chunk(&run, "stdout", stdout);
                        }
                        if !stderr.is_empty() {
                            progress.0.chunk(&run, "stderr", stderr);
                        }
                    }
                    stdout_cursor = next_stdout;
                    stderr_cursor = next_stderr;
                    if terminal {
                        if completions_guard.is_suppressed(&task_id) {
                            return None;
                        }
                        return task.completion_summary();
                    }
                    tokio::select! {
                        _ = run.cancellation.cancelled() => return None,
                        _ = task.wait_for_output(stdout_cursor, stderr_cursor, MAX_READ_WAIT) => {}
                    }
                }
            });
        }
        pending.accepted = true;
        json_output(output)
    }
}

struct SystemCommandTaskStopTool {
    config: SystemCommandConfig,
    tasks: CommandTaskManager,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SystemCommandTaskStopInput {
    task_id: String,
    stdout_cursor: Option<u64>,
    stderr_cursor: Option<u64>,
    max_bytes: Option<usize>,
}

#[async_trait]
impl Tool for SystemCommandTaskStopTool {
    async fn call(&self, arguments: Value, context: &RunContext) -> Result<ToolOutput, ToolError> {
        let input = parse::<SystemCommandTaskStopInput>(arguments)?;
        if let Some(completions) = context.extensions.get::<crate::CommandCompletions>() {
            completions.suppress(&input.task_id);
        }
        let task = self.tasks.get(&context.session_id, &input.task_id)?;
        let stop_requested = task.request_stop();
        if stop_requested {
            task.wait_for_terminal(std::time::Duration::from_secs(3))
                .await;
        }
        self.config
            .authorize_existing_cwd(task.cwd().and_then(|cwd| cwd.to_str()))?;
        let output = task
            .view(
                input.stdout_cursor.unwrap_or(0),
                input.stderr_cursor.unwrap_or(0),
                input
                    .max_bytes
                    .unwrap_or(INITIAL_READ_BYTES)
                    .clamp(1, MAX_READ_BYTES),
            )
            .with_stop_requested(stop_requested);
        json_output(output)
    }
}

struct SystemCommandTaskWriteTool {
    config: SystemCommandConfig,
    tasks: CommandTaskManager,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SystemCommandTaskWriteInput {
    task_id: String,
    #[serde(default)]
    data: String,
    #[serde(default)]
    close_stdin: bool,
    stdout_cursor: Option<u64>,
    stderr_cursor: Option<u64>,
    wait_ms: Option<u64>,
    max_bytes: Option<usize>,
}

#[async_trait]
impl Tool for SystemCommandTaskWriteTool {
    async fn call(&self, arguments: Value, context: &RunContext) -> Result<ToolOutput, ToolError> {
        let input = parse::<SystemCommandTaskWriteInput>(arguments)?;
        let task = self.tasks.get(&context.session_id, &input.task_id)?;
        if task.is_sudo() {
            return Err(ToolError::Failed(
                "sudo input is managed by the private host channel".into(),
            ));
        }
        self.config
            .authorize_existing_cwd(task.cwd().and_then(|cwd| cwd.to_str()))?;
        // Empty data without an EOF request is a pure read/poll. It never
        // touches stdin, so cursors can page a running task whose stdin is
        // closed and also a finished task. `command_exec_stop` always requests
        // termination and must not be used for routine paging.
        let read_only = input.data.is_empty() && !input.close_stdin;
        if !read_only {
            tokio::select! {
                result = task.write(input.data, input.close_stdin) => result?,
                _ = context.cancellation.cancelled() => {
                    task.request_stop();
                    return Err(ToolError::Indeterminate("stdin write cancelled; some input may already have been delivered".into()));
                }
            }
        }
        let stdout = input.stdout_cursor.unwrap_or(0);
        let stderr = input.stderr_cursor.unwrap_or(0);
        task.wait_for_output(
            stdout,
            stderr,
            std::time::Duration::from_millis(input.wait_ms.unwrap_or(0).min(10000)),
        )
        .await;
        let output = task.view(
            stdout,
            stderr,
            input
                .max_bytes
                .unwrap_or(INITIAL_READ_BYTES)
                .clamp(1, MAX_READ_BYTES),
        );
        // A successful stdin write is a successful tool operation even when
        // the command later exits nonzero or has reached a terminal status.
        json_output(output)
    }
}

struct SystemCommandListTool {
    config: SystemCommandConfig,
    tasks: CommandTaskManager,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SystemCommandListInput {
    #[serde(default)]
    include_completed: bool,
}

#[async_trait]
impl Tool for SystemCommandListTool {
    async fn call(&self, arguments: Value, context: &RunContext) -> Result<ToolOutput, ToolError> {
        let input = parse::<SystemCommandListInput>(arguments)?;
        json_output_with_error(
            json!({"commands":self.tasks.list(&context.session_id, input.include_completed).into_iter().filter(|task| self.config.authorize_existing_cwd(task.cwd.as_deref()).is_ok()).collect::<Vec<_>>()}),
            false,
        )
    }
}

pub(crate) fn parse<T: for<'de> Deserialize<'de>>(value: Value) -> Result<T, ToolError> {
    serde_json::from_value(value)
        .map_err(|error| ToolError::Failed(format!("tool input is invalid: {error}")))
}

pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ToolError> + Send + 'static,
) -> Result<T, ToolError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| ToolError::Failed(format!("filesystem tool task failed: {error}")))?
}

pub(crate) fn json_output<T: Serialize>(value: T) -> Result<ToolOutput, ToolError> {
    json_output_with_error(value, false)
}

fn json_output_with_error<T: Serialize>(value: T, is_error: bool) -> Result<ToolOutput, ToolError> {
    let structured = serde_json::to_value(&value)
        .map_err(|error| ToolError::Failed(format!("tool output serialization failed: {error}")))?;
    let content = serde_json::to_string(&structured)
        .map_err(|error| ToolError::Failed(format!("tool output serialization failed: {error}")))?;
    let mut output = if is_error {
        ToolOutput::error(content)
    } else {
        ToolOutput::text(content)
    };
    output.structured = Some(structured);
    Ok(output)
}

fn append_limited(target: &mut String, value: &str, limit: usize) -> bool {
    let remaining = limit.saturating_sub(target.len());
    if value.len() <= remaining {
        target.push_str(value);
        return false;
    }
    if remaining > 0 {
        let mut boundary = remaining.min(value.len());
        while boundary > 0 && !value.is_char_boundary(boundary) {
            boundary -= 1;
        }
        target.push_str(&value[..boundary]);
    }
    true
}

fn walk_entries(
    directory: &Path,
    depth: usize,
    max_depth: usize,
    include_hidden: bool,
    visitor: &mut dyn FnMut(&Path, &fs::Metadata) -> bool,
) -> Result<bool, ToolError> {
    let entries = fs::read_dir(directory).map_err(|error| {
        ToolError::Failed(format!("list `{}` failed: {error}", directory.display()))
    })?;
    for entry in entries {
        let entry =
            entry.map_err(|error| ToolError::Failed(format!("list entry failed: {error}")))?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if !include_hidden && name.starts_with('.') {
            continue;
        }
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            ToolError::Failed(format!("inspect `{}` failed: {error}", path.display()))
        })?;
        if visitor(&path, &metadata) {
            return Ok(true);
        }
        if metadata.is_dir()
            && !metadata.file_type().is_symlink()
            && depth < max_depth
            && walk_entries(&path, depth + 1, max_depth, include_hidden, visitor)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fed(
        chunks: &[&[u8]],
        start_line: usize,
        end_line: Option<usize>,
        max_bytes: usize,
    ) -> ReferenceTextStream {
        let mut stream = ReferenceTextStream::new(start_line, end_line, max_bytes);
        for chunk in chunks {
            if stream.stopped {
                break;
            }
            stream.feed_chunk(chunk).expect("valid utf-8 chunk");
        }
        stream.finish().expect("valid utf-8 stream");
        stream
    }

    #[test]
    fn line_window_matches_render_text_rules() {
        let text = b"a\nb\nc\nd\n";
        let stream = fed(&[text], 2, Some(3), 64);
        assert_eq!(stream.content, "b\nc");
        assert_eq!(stream.last_line, 3);
        assert_eq!(stream.line_no, 3);
        assert!(!stream.truncated);

        let stream = fed(&[text], 2, None, 64);
        assert_eq!(stream.content, "b\nc\nd");
        assert_eq!(stream.last_line, 4);
        assert_eq!(stream.line_no, 4);

        // startLine beyond EOF: no content, endLine = startLine - 1,
        // totalLines = lines actually scanned.
        let stream = fed(&[text], 10, None, 64);
        assert_eq!(stream.content, "");
        assert_eq!(stream.last_line, 9);
        assert_eq!(stream.line_no, 4);
    }

    #[test]
    fn stops_after_end_line_without_consuming_later_chunks() {
        let mut stream = ReferenceTextStream::new(1, Some(50), 64 * 1024);
        let mut chunks = 0;
        while !stream.stopped {
            let mut chunk = Vec::new();
            let first = chunks * 20_000;
            for i in first + 1..=first + 20_000 {
                chunk.extend_from_slice(format!("line {i:06}\n").as_bytes());
            }
            stream.feed_chunk(&chunk).unwrap();
            chunks += 1;
        }
        stream.finish().unwrap();
        assert_eq!(chunks, 1, "endLine must stop before reading later chunks");
        assert_eq!(stream.line_no, 50);
        assert_eq!(stream.last_line, 50);
        assert_eq!(stream.content.lines().count(), 50);
        assert!(stream.content.starts_with("line 000001\n"));
        assert!(stream.content.ends_with("line 000050"));
        assert!(!stream.truncated);
    }

    #[test]
    fn skipped_long_line_is_not_buffered() {
        let mut stream = ReferenceTextStream::new(2, Some(2), 64 * 1024);
        for _ in 0..8 {
            stream.feed_chunk(&vec![b'a'; 64 * 1024]).unwrap();
            assert!(stream.pending.is_empty());
            assert!(!stream.stopped);
        }
        stream.feed_chunk(b"\nsecond\n").unwrap();
        stream.finish().unwrap();
        assert_eq!(stream.content, "second");
        assert_eq!(stream.last_line, 2);
        assert_eq!(stream.line_no, 2);
    }

    #[test]
    fn oversized_single_line_truncates_without_buffering_it() {
        let mut stream = ReferenceTextStream::new(1, None, 1024);
        let mut chunks = 0;
        while !stream.stopped && chunks < 10 {
            stream.feed_chunk(&vec![b'a'; 256]).unwrap();
            chunks += 1;
        }
        stream.finish().unwrap();
        assert!(stream.stopped);
        assert!(stream.truncated);
        assert_eq!(stream.content.len(), 1024);
        assert_eq!(chunks, 5);
        assert_eq!(stream.line_no, 1);
    }

    #[test]
    fn max_bytes_truncates_on_utf8_boundary_like_render_text() {
        let stream = fed(&["éééééé\nnext\n".as_bytes()], 1, None, 5);
        assert_eq!(stream.content, "éé");
        assert!(stream.truncated);
        assert_eq!(stream.last_line, 0);
        assert_eq!(stream.line_no, 1);

        // The newline separator shares the same byte budget as the content.
        let stream = fed(&[b"abc\ndef\n"], 1, None, 5);
        assert_eq!(stream.content, "abc\nd");
        assert!(stream.truncated);
        assert_eq!(stream.last_line, 1);
    }

    #[test]
    fn utf8_split_across_chunks_is_validated_incrementally() {
        let stream = fed(&[b"h\xc3", b"\xa9llo\nw\xc3", b"\xb6rld\n"], 1, None, 64);
        assert_eq!(stream.content, "héllo\nwörld");
        assert_eq!(stream.line_no, 2);

        let mut stream = ReferenceTextStream::new(1, None, 64);
        assert!(stream.feed_chunk(b"a\xffb").is_err());

        let mut stream = ReferenceTextStream::new(1, None, 64);
        stream.feed_chunk(b"a\xc3").unwrap();
        assert!(stream.finish().is_err(), "dangling scalar must be rejected");
    }

    #[test]
    fn crlf_lines_and_final_line_rules() {
        let stream = fed(&[b"a\r\nb\r\n"], 1, None, 64);
        assert_eq!(stream.content, "a\nb");

        // A lone trailing CR without a following newline is preserved, like
        // `str::lines()`.
        let stream = fed(&[b"a\r"], 1, None, 64);
        assert_eq!(stream.content, "a\r");

        let stream = fed(&[b"\n"], 1, None, 64);
        assert_eq!(stream.content, "");
        assert_eq!(stream.last_line, 1);
        assert_eq!(stream.line_no, 1);

        let stream = fed(&[], 1, None, 64);
        assert_eq!(stream.line_no, 0);
        assert_eq!(stream.last_line, 0);
    }

    struct ChunkReader {
        data: Vec<u8>,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl eliteforge_agent_core::FileReferenceReader for ChunkReader {
        async fn read(
            &self,
            _reference: Value,
            _max_bytes: usize,
            _context: &RunContext,
        ) -> Result<eliteforge_agent_core::ReferencedFile, ToolError> {
            Err(ToolError::Failed(
                "fs_read_text must stream through read_range".into(),
            ))
        }

        async fn read_range(
            &self,
            reference: Value,
            offset: u64,
            max_bytes: usize,
            _context: &RunContext,
        ) -> Result<eliteforge_agent_core::ReferencedFileRange, ToolError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let start = (offset as usize).min(self.data.len());
            let end = start.saturating_add(max_bytes).min(self.data.len());
            Ok(eliteforge_agent_core::ReferencedFileRange {
                name: "large.log".into(),
                reference,
                size_bytes: self.data.len() as u64,
                offset: start as u64,
                bytes: self.data[start..end].to_vec(),
            })
        }
    }

    fn test_run_context(extensions: eliteforge_agent_core::Extensions) -> RunContext {
        let limits = eliteforge_agent_core::RunLimits::default();
        let cancellation = eliteforge_agent_core::CancellationToken::new();
        let (events, _) = tokio::sync::broadcast::channel(1);
        let identity = eliteforge_agent_core::RunId::new_v4();
        RunContext {
            model: None,
            limits: limits.clone(),
            execution_counters: None,
            tool_dispatch_gate: std::sync::Arc::default(),
            tool_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(0)),
            run_id: identity,
            session_id: "test-session".into(),
            locale: None,
            extensions,
            budget_journal: None,
            usage: std::sync::Arc::default(),
            token_ceiling: limits.max_total_tokens,
            resources: std::sync::Arc::default(),
            revoked_tools: std::sync::Arc::default(),
            execution_id: identity,
            lineage: eliteforge_agent_core::RunLineage {
                root_run_id: identity,
                parent_run_id: None,
                depth: 0,
            },
            child_runs: std::sync::Arc::default(),
            max_child_runs: 0,
            max_child_depth: 0,
            children: cancellation.child_token(),
            deadline: tokio::time::Instant::now() + limits.run_timeout,
            publication: std::sync::Arc::default(),
            sequence: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1)),
            observers: None,
            cancellation: cancellation.clone(),
            steering: std::sync::Arc::new(std::sync::Mutex::new(
                eliteforge_agent_core::SteeringState {
                    pending: Default::default(),
                    closed: true,
                },
            )),
            events,
            sinks: vec![],
        }
    }

    #[tokio::test]
    async fn read_text_file_ref_stops_after_end_line() {
        let mut data = Vec::new();
        for i in 1..=5000 {
            data.extend_from_slice(format!("line {i:06}\n").as_bytes());
        }
        let reader = std::sync::Arc::new(ChunkReader {
            data,
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut context = test_run_context(Default::default());
        context
            .extensions
            .insert(crate::FileReferenceReaderService(reader.clone()));
        let tool = ReadTextTool {
            filesystem: FileSystemRoot::new(crate::FileSystemToolsConfig::new(".")),
        };
        let output = tool
            .call(
                json!({
                    "fileRef": {"kind": "session_attachment", "attachmentCode": "A1"},
                    "startLine": 1,
                    "endLine": 50
                }),
                &context,
            )
            .await
            .unwrap();
        let value = output.structured.expect("structured output");
        assert_eq!(value["startLine"], 1);
        assert_eq!(value["endLine"], 50);
        assert_eq!(value["totalLines"], 50);
        assert_eq!(value["truncated"], false);
        assert_eq!(value["version"], "");
        assert_eq!(value["fileName"], "large.log");
        assert_eq!(
            value["content"].as_str().unwrap().lines().count(),
            50,
            "only the requested window is rendered"
        );
        assert_eq!(
            reader.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "endLine must stop the read_range loop after the first chunk"
        );
    }

    #[tokio::test]
    async fn read_text_file_ref_rejects_oversized_file_from_first_range() {
        let reader = std::sync::Arc::new(ChunkReader {
            data: vec![b'a'; 8 * 1024 * 1024 + 1],
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut context = test_run_context(Default::default());
        context
            .extensions
            .insert(crate::FileReferenceReaderService(reader.clone()));
        let tool = ReadTextTool {
            filesystem: FileSystemRoot::new(crate::FileSystemToolsConfig::new(".")),
        };
        let error = tool
            .call(
                json!({"fileRef": {"kind": "session_attachment", "attachmentCode": "A1"}}),
                &context,
            )
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("referenced file exceeds input limit"),
            "{error}"
        );
        assert_eq!(
            reader.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the size check happens from the first range without draining the file"
        );
    }
}
