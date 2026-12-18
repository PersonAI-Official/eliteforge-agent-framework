//! Deterministic ignore-aware scans with bounded, session-scoped result snapshots.
use std::{
    collections::{BTreeSet, VecDeque},
    fs,
    io::Read,
    sync::Arc,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use eliteforge_agent_context_contracts::{
    ArtifactError, ArtifactId, ArtifactStore, ArtifactStoreService,
};
use eliteforge_agent_core::{
    FileReferenceReaderService, RunContext, SessionLifecycleStore, SessionLifecycleStoreService,
    Tool, ToolBinding, ToolDescriptor, ToolError, ToolOutput, artifact_access_granted,
};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    edits,
    filesystem::FileSystemRoot,
    tools::{blocking, json_output, parse},
};

const MAX_ENTRIES: usize = 10000;
const MAX_SNAPSHOT_BYTES: usize = 2 * 1024 * 1024;
const MAX_SCAN_BYTES: usize = 32 * 1024 * 1024;
/// Chunk size for streaming a fileRef (offloaded log / session attachment).
const FILE_REF_CHUNK_BYTES: usize = 256 * 1024;
const FILE_REF_SCAN_TIMEOUT: Duration = Duration::from_secs(15);
/// Largest text window returned for one line.
const DISPLAY_WINDOW_BYTES: usize = 8192;
/// Bytes of a long line shown immediately before its match window.
const MATCH_LEAD_BYTES: usize = 2048;
/// Left context kept before the next scan boundary. A match whose text fits
/// in this overlap is found even when it straddles a chunk boundary; a single
/// match longer than the overlap can be missed at a window boundary.
const LINE_SCAN_OVERLAP: usize = 8192;
/// Upper bound on the block appended and searched at once for a long line.
const LINE_FEED_STEP: usize = 64 * 1024;
const TTL: Duration = Duration::from_secs(120);

#[derive(Debug, Default)]
pub(crate) struct SearchCache {
    snapshots: VecDeque<Snapshot>,
}

#[derive(Debug)]
struct Snapshot {
    id: String,
    session: String,
    query: Value,
    created: Instant,
    output: Value,
    rows: Vec<Value>,
    key: &'static str,
}

#[derive(Clone, Copy)]
enum Kind {
    Grep,
    Glob,
    Path,
}

pub(crate) fn bindings(filesystem: FileSystemRoot) -> Vec<ToolBinding> {
    [(Kind::Grep, "grep"), (Kind::Glob, "glob"), (Kind::Path, "path")].into_iter().map(|(kind, name)| {
        let mut properties = json!({
            "root":{"type":"string","minLength":1},
            "exclude":{"type":"array","maxItems":64,"items":{"type":"string","minLength":1}},
            "respectGitIgnore":{"type":"boolean"},
            "includeHidden":{"type":"boolean"},
            "maxDepth":{"type":"integer","minimum":0},
            "maxResults":{"type":"integer","minimum":1},
            "cursor":{"type":"string","minLength":1,"maxLength":128}
        });
        let required = if matches!(kind, Kind::Grep) {
            properties.as_object_mut().unwrap().extend(json!({
                "pattern":{"type":"string","minLength":1,"maxLength":8192},
                "glob":{"type":"array","maxItems":64,"items":{"type":"string","minLength":1}},
                "caseSensitive":{"type":"boolean"},"word":{"type":"boolean"},
                "fixedStrings":{"type":"boolean"},
                "contextLines":{"type":"integer","minimum":0,"maximum":100},
                "mode":{"type":"string","enum":["content","files","count"]}
            }).as_object().unwrap().clone());
            properties["fileRef"] = json!({
                "type":"object",
                "description":"Host-authorized fileRef of kind offloaded_output or session_attachment to search instead of a workspace root. Mutually exclusive with root. Content rows include byteOffset: the absolute offset of the first byte of text (for a long line, the start of the window around the match), usable as the session_file_read offset."
            });
            "pattern"
        } else {
            properties["patterns"] = json!({"type":"array","minItems":1,"maxItems":64,"items":{"type":"string","minLength":1}});
            if matches!(kind, Kind::Path) { properties["entryType"] = json!({"type":"string","enum":["any","file","directory"]}); }
            "patterns"
        };
        ToolBinding::new(ToolDescriptor::new(format!("filesystem.search.{name}"), format!("search_{name}"),
            format!("plugin.tools.local.description.filesystem_search_{name}"),
            json!({"type":"object","additionalProperties":false,"required":[required],"properties":properties})).with_display_resource(include_str!("tool-display.json"))
            .with_model_display_resource(include_str!("model-tool-display.json")).with_operation_kind(eliteforge_agent_core::ToolOperationKind::Query),
            SearchTool {filesystem:filesystem.clone(),kind}).with_domain_code("search").parallel_safe()
    }).collect()
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Input {
    pattern: Option<String>,
    #[serde(default)]
    patterns: Vec<String>,
    #[serde(default)]
    glob: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    root: Option<String>,
    file_ref: Option<Value>,
    respect_git_ignore: Option<bool>,
    #[serde(default)]
    include_hidden: bool,
    max_depth: Option<usize>,
    max_results: Option<usize>,
    cursor: Option<String>,
    #[serde(default)]
    case_sensitive: bool,
    #[serde(default)]
    word: bool,
    #[serde(default)]
    fixed_strings: bool,
    #[serde(default)]
    context_lines: usize,
    mode: Option<Mode>,
    entry_type: Option<EntryType>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Content,
    Files,
    Count,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum EntryType {
    Any,
    File,
    Directory,
}

struct SearchTool {
    filesystem: FileSystemRoot,
    kind: Kind,
}

#[async_trait]
impl Tool for SearchTool {
    async fn call(&self, arguments: Value, context: &RunContext) -> Result<ToolOutput, ToolError> {
        let input: Input = parse(arguments.clone())?;
        edits::ensure_active(context)?;
        let mut query = arguments;
        let object = query
            .as_object_mut()
            .ok_or_else(|| failed("expected object"))?;
        object.remove("cursor");
        object.remove("maxResults");
        object.insert(
            "tool".into(),
            json!(match self.kind {
                Kind::Grep => "grep",
                Kind::Glob => "glob",
                Kind::Path => "path",
            }),
        );
        let limit = self.filesystem.max_results(input.max_results);
        if input.file_ref.is_some() {
            if !matches!(self.kind, Kind::Grep) {
                return Err(failed("fileRef is supported only by search_grep"));
            }
            if input.root.is_some() {
                return Err(failed(
                    "search_grep accepts either root or fileRef, not both",
                ));
            }
        }
        if let Some(cursor) = &input.cursor {
            let (id, offset) = cursor
                .split_once(':')
                .ok_or_else(|| failed("invalid cursor"))?;
            let offset: usize = offset
                .parse()
                .map_err(|_| failed("invalid cursor offset"))?;
            let mut cache = self
                .filesystem
                .searches
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            cache.snapshots.retain(|s| s.created.elapsed() < TTL);
            let snapshot = cache.snapshots.iter().find(|s| s.id == id && s.session == context.session_id && s.query == query)
                .ok_or_else(|| failed("cursor expired, evicted or belongs to another query/session; restart the search"))?;
            return page(snapshot, offset, limit);
        }
        if let Some(reference) = input.file_ref.clone() {
            let mut snapshot = search_file_ref(&input, &reference, context).await?;
            edits::ensure_active(context)?;
            snapshot.query = query;
            let output = page(&snapshot, 0, limit)?;
            if snapshot.rows.len() > limit {
                let mut cache = self
                    .filesystem
                    .searches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                cache.snapshots.retain(|s| s.created.elapsed() < TTL);
                while cache.snapshots.len() >= 8 {
                    cache.snapshots.pop_front();
                }
                cache.snapshots.push_back(snapshot);
            }
            return Ok(output);
        }
        let filesystem = self.filesystem.clone();
        let context = context.clone();
        let kind = self.kind;
        blocking(move || {
            let mut snapshot = scan(&filesystem, &input, kind, &context)?;
            edits::ensure_active(&context)?;
            snapshot.query = query;
            let output = page(&snapshot, 0, limit)?;
            // A single page needs no cache. Multi-page snapshots are capped at
            // eight entries (16 MiB of serialized rows) per plugin installation.
            if snapshot.rows.len() > limit {
                let mut cache = filesystem
                    .searches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                cache.snapshots.retain(|s| s.created.elapsed() < TTL);
                while cache.snapshots.len() >= 8 {
                    cache.snapshots.pop_front();
                }
                cache.snapshots.push_back(snapshot);
            }
            Ok(output)
        })
        .await
    }
}

fn page(snapshot: &Snapshot, offset: usize, limit: usize) -> Result<ToolOutput, ToolError> {
    if offset > snapshot.rows.len() {
        return Err(failed("cursor offset outside snapshot"));
    }
    let end = offset.saturating_add(limit).min(snapshot.rows.len());
    let mut output = snapshot.output.clone();
    output[snapshot.key] = json!(&snapshot.rows[offset..end]);
    output["nextCursor"] = if end < snapshot.rows.len() {
        json!(format!("{}:{end}", snapshot.id))
    } else {
        Value::Null
    };
    output["truncated"] = json!(end < snapshot.rows.len() || output["complete"] != true);
    output["snapshot"] = json!(snapshot.id);
    output["offset"] = json!(offset);
    json_output(output)
}

fn globset(patterns: &[String]) -> Result<GlobSet, ToolError> {
    if patterns.len() > 64 {
        return Err(failed("at most 64 glob patterns"));
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        if pattern.is_empty() || pattern.len() > 8192 {
            return Err(failed("invalid glob length"));
        }
        let normalized = pattern
            .strip_prefix("./")
            .filter(|rest| !rest.is_empty())
            .unwrap_or(pattern.as_str());
        builder.add(
            GlobBuilder::new(normalized)
                .literal_separator(true)
                .build()
                .map_err(|error| failed(format!("invalid glob: {error}")))?,
        );
        // Like command-line file search, a basename glob applies at every depth.
        // Patterns containing a separator remain relative to the selected root.
        if !normalized.contains('/') && !normalized.contains('\\') {
            builder.add(
                GlobBuilder::new(&format!("**/{normalized}"))
                    .literal_separator(true)
                    .build()
                    .map_err(|error| failed(format!("invalid glob: {error}")))?,
            );
        }
    }
    builder.build().map_err(|error| failed(error.to_string()))
}

fn scan(
    filesystem: &FileSystemRoot,
    input: &Input,
    kind: Kind,
    context: &RunContext,
) -> Result<Snapshot, ToolError> {
    edits::ensure_active(context)?;
    if input.context_lines > 100 {
        return Err(failed("contextLines exceeds 100"));
    }
    let root = filesystem.resolve_directory(input.root.as_deref())?;
    let mode = input.mode.unwrap_or(Mode::Content);
    let patterns = if matches!(kind, Kind::Grep) {
        &input.glob
    } else {
        &input.patterns
    };
    if !matches!(kind, Kind::Grep) && patterns.is_empty() {
        return Err(failed("patterns cannot be empty"));
    }
    let includes = globset(patterns)?;
    let excludes = globset(&input.exclude)?;
    let regex = if matches!(kind, Kind::Grep) {
        Some(grep_regex(input)?)
    } else {
        None
    };
    let mut builder = ignore::WalkBuilder::new(&root.path);
    let use_ignore = input.respect_git_ignore.unwrap_or(true);
    builder
        .hidden(!input.include_hidden)
        .ignore(use_ignore)
        .git_ignore(use_ignore)
        .git_exclude(use_ignore)
        .git_global(false)
        .parents(false)
        .require_git(false)
        .follow_links(false)
        .max_depth(Some(
            filesystem.max_depth(input.max_depth).saturating_add(1),
        ));
    let excluded = excludes.clone();
    let search_root = root.path.clone();
    builder.filter_entry(move |entry| {
        if entry.depth() == 0 {
            return true;
        }
        let rel = entry
            .path()
            .strip_prefix(&search_root)
            .unwrap_or(entry.path())
            .to_string_lossy()
            .replace('\\', "/");
        !excluded.is_match(&rel)
    });
    let started = Instant::now();
    let mut rows = Vec::new();
    let mut result_bytes = 0usize;
    let mut scan_bytes = 0usize;
    let mut scanned = 0usize;
    let mut skipped = 0usize;
    let mut reason = None;
    'scan: for entry in builder.build() {
        edits::ensure_active(context)?;
        if started.elapsed() > Duration::from_secs(5) {
            reason = Some("scan_timeout");
            break;
        }
        if scanned >= MAX_ENTRIES {
            reason = Some("entry_limit");
            break;
        }
        let entry = entry.map_err(|e| failed(format!("walk failed: {e}")))?;
        if entry.depth() == 0 {
            continue;
        }
        scanned += 1;
        if entry.error().is_some() {
            return Err(failed("invalid ignore rules encountered"));
        }
        let metadata = fs::symlink_metadata(entry.path()).map_err(|e| failed(e.to_string()))?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        let relative = filesystem.display(&root.root, entry.path());
        // Match globs relative to the selected search root even when authorized_roots
        // causes display() to emit absolute paths; fall back to display path for
        // explicit absolute patterns.
        let match_path = entry
            .path()
            .strip_prefix(&root.path)
            .unwrap_or(entry.path())
            .to_string_lossy()
            .replace('\\', "/");
        if excludes.is_match(&match_path)
            || excludes.is_match(&relative)
            || (!patterns.is_empty()
                && !includes.is_match(&match_path)
                && !includes.is_match(&relative))
        {
            continue;
        }
        // Revalidate after walking. This rejects symlink replacements before read.
        let path = filesystem.resolve(&relative)?.path;
        let mut candidates = Vec::new();
        match kind {
            Kind::Glob if metadata.is_file() => candidates.push(json!(relative)),
            Kind::Path => {
                let accepts = match input.entry_type.unwrap_or(EntryType::Any) {
                    EntryType::Any => true,
                    EntryType::File => metadata.is_file(),
                    EntryType::Directory => metadata.is_dir(),
                };
                if accepts {
                    candidates.push(json!({"path":relative,"name":entry.file_name().to_string_lossy(),"isFile":metadata.is_file(),"isDirectory":metadata.is_dir(),"isSymlink":false,"sizeBytes":metadata.is_file().then_some(metadata.len())}));
                }
            }
            Kind::Grep if metadata.is_file() => {
                if metadata.len() > filesystem.max_search_file_bytes() as u64 {
                    skipped += 1;
                    continue;
                }
                let read_limit = filesystem
                    .max_search_file_bytes()
                    .min(MAX_SCAN_BYTES.saturating_sub(scan_bytes));
                let mut bytes = Vec::new();
                fs::File::open(path)
                    .map_err(|e| failed(e.to_string()))?
                    .take(read_limit.saturating_add(1) as u64)
                    .read_to_end(&mut bytes)
                    .map_err(|e| failed(e.to_string()))?;
                scan_bytes = scan_bytes.saturating_add(bytes.len());
                if scan_bytes > MAX_SCAN_BYTES {
                    reason = Some("scan_bytes_limit");
                    break;
                }
                if bytes.len() > read_limit {
                    skipped += 1;
                    continue;
                }
                let Ok(text) = edits::text(&bytes) else {
                    skipped += 1;
                    continue;
                };
                let regex = regex.as_ref().unwrap();
                let lines: Vec<_> = text.lines().collect();
                let mut matching = BTreeSet::new();
                for (index, line) in lines.iter().enumerate() {
                    edits::ensure_active(context)?;
                    if regex.is_match(line) {
                        matching.insert(index);
                    }
                }
                if matching.is_empty() {
                    continue;
                }
                match mode {
                    Mode::Files => candidates.push(json!(relative)),
                    Mode::Count => candidates.push(json!({"path":relative,"count":matching.len()})),
                    Mode::Content => {
                        let mut emitted = BTreeSet::new();
                        for index in &matching {
                            for (row, line) in lines
                                .iter()
                                .enumerate()
                                .take((index + input.context_lines + 1).min(lines.len()))
                                .skip(index.saturating_sub(input.context_lines))
                            {
                                if !emitted.insert(row) {
                                    continue;
                                }
                                let mut end = line.len().min(8192);
                                while !line.is_char_boundary(end) {
                                    end -= 1;
                                }
                                candidates.push(json!({"path":relative,"line":row+1,"text":&line[..end],"textTruncated":end<line.len(),"isMatch":matching.contains(&row)}));
                                // Bound transient candidate storage, including a file
                                // consisting of thousands of matching empty lines.
                                if candidates.len() >= MAX_ENTRIES {
                                    break;
                                }
                            }
                            if candidates.len() >= MAX_ENTRIES {
                                break;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        for row in candidates {
            let bytes = serde_json::to_vec(&row)
                .map_err(|e| failed(e.to_string()))?
                .len();
            if rows.len() >= MAX_ENTRIES || result_bytes.saturating_add(bytes) > MAX_SNAPSHOT_BYTES
            {
                reason = Some("result_limit");
                break 'scan;
            }
            result_bytes += bytes;
            rows.push(row);
        }
        if rows.len() >= MAX_ENTRIES {
            reason = Some("result_limit");
            break;
        }
    }
    rows.sort_by(|a, b| {
        fn path(value: &Value) -> &str {
            value
                .as_str()
                .or_else(|| value.get("path").and_then(Value::as_str))
                .unwrap_or_default()
        }
        path(a).cmp(path(b)).then_with(|| {
            a.get("line")
                .and_then(Value::as_u64)
                .cmp(&b.get("line").and_then(Value::as_u64))
        })
    });
    let key = match kind {
        Kind::Glob => "paths",
        Kind::Path => "entries",
        Kind::Grep => match mode {
            Mode::Content => "matches",
            Mode::Files => "paths",
            Mode::Count => "counts",
        },
    };
    Ok(Snapshot {
        id: uuid::Uuid::new_v4().simple().to_string(),
        session: context.session_id.clone(),
        query: Value::Null,
        created: Instant::now(),
        rows,
        key,
        output: json!({"root":filesystem.display(&root.root,&root.path),"pattern":input.pattern,"patterns":input.patterns,
            "complete":reason.is_none() && skipped==0,"limitReason":reason,"scannedEntries":scanned,"skipped":skipped,
            "maxDepth":filesystem.max_depth(input.max_depth),"respectGitIgnore":use_ignore}),
    })
}

fn grep_regex(input: &Input) -> Result<Regex, ToolError> {
    let pattern = input
        .pattern
        .as_deref()
        .ok_or_else(|| failed("pattern is required"))?;
    if pattern.is_empty() || pattern.len() > 8192 {
        return Err(failed("invalid pattern length"));
    }
    let pattern = if input.fixed_strings {
        regex::escape(pattern)
    } else {
        pattern.to_owned()
    };
    let pattern = if input.word {
        format!(r"\b(?:{pattern})\b")
    } else {
        pattern
    };
    RegexBuilder::new(&pattern)
        .case_insensitive(!input.case_sensitive)
        .size_limit(2 * 1024 * 1024)
        .build()
        .map_err(|e| failed(format!("invalid pattern: {e}")))
}

/// Bounded streaming regex search over one fileRef instead of a workspace root.
async fn search_file_ref(
    input: &Input,
    reference: &Value,
    context: &RunContext,
) -> Result<Snapshot, ToolError> {
    if input.context_lines > 100 {
        return Err(failed("contextLines exceeds 100"));
    }
    let regex = grep_regex(input)?;
    let mode = input.mode.unwrap_or(Mode::Content);
    let kind = reference
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match kind {
        "offloaded_output" => {
            search_offloaded_output(input, reference, &regex, mode, context).await
        }
        "session_attachment" => {
            search_session_attachment(input, reference, &regex, mode, context).await
        }
        "" => Err(failed(
            "fileRef must be an object with a string kind (offloaded_output or session_attachment)",
        )),
        other => Err(failed(format!(
            "search_grep fileRef kind `{other}` is not supported; use offloaded_output or session_attachment"
        ))),
    }
}

fn not_found() -> ToolError {
    failed("offloaded output was not found in this session or an authorized session")
}

fn session_lifecycle(context: &RunContext) -> Option<Arc<dyn SessionLifecycleStore>> {
    if let Some(service) = context.extensions.get::<SessionLifecycleStoreService>() {
        return Some(service.0.clone());
    }
    context
        .extensions
        .get::<Arc<dyn SessionLifecycleStore>>()
        .map(|store| (*store).clone())
}

/// Prefer the host-injected service; also accept a directly contributed store.
fn artifact_store(context: &RunContext) -> Option<Arc<dyn ArtifactStore>> {
    if let Some(service) = context.extensions.get::<ArtifactStoreService>() {
        return Some(service.0.clone());
    }
    context
        .extensions
        .get::<Arc<dyn ArtifactStore>>()
        .map(|store| (*store).clone())
}

async fn search_offloaded_output(
    input: &Input,
    reference: &Value,
    regex: &Regex,
    mode: Mode,
    context: &RunContext,
) -> Result<Snapshot, ToolError> {
    let id_text = reference
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| failed("offloaded_output fileRef requires a string id"))?;
    let id = ArtifactId::parse(id_text)
        .map_err(|error| failed(format!("invalid offloaded_output id: {error}")))?;
    let store = artifact_store(context)
        .ok_or_else(|| failed("this host does not provide an artifact store"))?;
    let lifecycle = session_lifecycle(context)
        .ok_or_else(|| failed("session artifact authorization is unavailable for this run"))?;
    if !artifact_access_granted(context, lifecycle.as_ref(), id.as_str()).await {
        return Err(not_found());
    }
    let mut scanner = FileGrepScanner::new(input, regex, mode, "offloaded_output".to_owned());
    let token = context.cancellation.clone();
    let chunk_len = store.max_read_bytes().max(1);
    let mut offset = 0_u64;
    loop {
        let chunk = store
            .read(&id, offset, chunk_len, token.clone())
            .await
            .map_err(|error| match error {
                ArtifactError::NotFound => not_found(),
                other => failed(format!("could not read offloaded output: {other}")),
            })?;
        let size = chunk.metadata.size_bytes;
        scanner.size_bytes = Some(size);
        if chunk.bytes.is_empty() {
            if chunk.next_offset() < size {
                scanner.mark_limit("scan_incomplete");
            }
            break;
        }
        let next = chunk.next_offset();
        scanner.feed(&chunk.bytes, chunk.offset);
        if scanner.stopped {
            break;
        }
        offset = next;
        if offset >= size {
            break;
        }
        edits::ensure_active(context)?;
    }
    Ok(scanner.finish(input, reference, "offloaded_output", &context.session_id))
}

async fn search_session_attachment(
    input: &Input,
    reference: &Value,
    regex: &Regex,
    mode: Mode,
    context: &RunContext,
) -> Result<Snapshot, ToolError> {
    let reader = context
        .extensions
        .get::<FileReferenceReaderService>()
        .ok_or_else(|| failed("this host does not provide a file reference reader"))?;
    let mut scanner = FileGrepScanner::new(input, regex, mode, "session_attachment".to_owned());
    let mut label: Option<String> = None;
    let mut offset = 0_u64;
    loop {
        let range = reader
            .0
            .read_range(reference.clone(), offset, FILE_REF_CHUNK_BYTES, context)
            .await?;
        if label.is_none() {
            label = Some(range.name.clone());
        }
        scanner.size_bytes = Some(range.size_bytes);
        if range.bytes.is_empty() {
            if !range.eof() {
                scanner.mark_limit("scan_incomplete");
            }
            break;
        }
        let next = range.next_offset();
        if next <= offset {
            scanner.mark_limit("scan_incomplete");
            break;
        }
        scanner.feed(&range.bytes, range.offset);
        if scanner.stopped {
            break;
        }
        offset = next;
        if range.eof() {
            break;
        }
        edits::ensure_active(context)?;
    }
    let label = label.unwrap_or_else(|| "session_attachment".to_owned());
    Ok(scanner.finish(input, reference, &label, &context.session_id))
}

#[derive(Clone)]
struct LineEntry {
    line_no: usize,
    text: String,
    text_truncated: bool,
    byte_offset: u64,
}

/// First match state for the current line. `window` holds at most
/// [`DISPLAY_WINDOW_BYTES`] raw line bytes starting at `window_start`.
struct LineMatch {
    start: u64,
    window_start: u64,
    window: Vec<u8>,
}

/// Streaming state for the line currently being read. `pending` starts at
/// `pending_start` and is bounded: a line longer than the display window is
/// searched in overlapping windows, keeping only the overlap and a prefix.
#[derive(Default)]
struct CurrentLine {
    active: bool,
    start: u64,
    len: u64,
    pending: Vec<u8>,
    pending_start: u64,
    scan_from: u64,
    end_scanned: bool,
    prefix: Vec<u8>,
    matched: Option<LineMatch>,
}

/// Streaming grep state: line buffering across chunks plus a bounded context
/// window, so a 20 MiB+ log never has to be materialized as one string.
///
/// Lines that fit in [`DISPLAY_WINDOW_BYTES`] are matched in full and keep the
/// historical `byteOffset == line start` / first-window display behavior.
/// Longer lines are matched incrementally against overlapping windows of at
/// most `LINE_FEED_STEP + 2 * LINE_SCAN_OVERLAP` bytes. A match shorter than
/// [`LINE_SCAN_OVERLAP`] is always found even when it straddles a chunk or
/// window boundary; a single match whose matched text exceeds that overlap
/// can be missed, and anchors (`^`, `$`) are only interpreted at real line
/// boundaries. On a match the returned row is a UTF-8-safe window of at most
/// [`DISPLAY_WINDOW_BYTES`] bytes around the match, with `byteOffset` pointing
/// at the window's first byte so `session_file_read` can resume there.
struct FileGrepScanner<'a> {
    input: &'a Input,
    regex: &'a Regex,
    mode: Mode,
    label: String,
    rows: Vec<Value>,
    row_bytes: usize,
    matched_count: usize,
    matched_file: bool,
    line_no: usize,
    last_emitted: usize,
    after_context: usize,
    recent: VecDeque<LineEntry>,
    started: Instant,
    scanned_bytes: u64,
    size_bytes: Option<u64>,
    reason: Option<&'static str>,
    stopped: bool,
    line: CurrentLine,
}

impl<'a> FileGrepScanner<'a> {
    fn new(input: &'a Input, regex: &'a Regex, mode: Mode, label: String) -> Self {
        Self {
            input,
            regex,
            mode,
            label,
            rows: Vec::new(),
            row_bytes: 0,
            matched_count: 0,
            matched_file: false,
            line_no: 0,
            last_emitted: 0,
            after_context: 0,
            recent: VecDeque::new(),
            started: Instant::now(),
            scanned_bytes: 0,
            size_bytes: None,
            reason: None,
            stopped: false,
            line: CurrentLine::default(),
        }
    }

    fn mark_limit(&mut self, reason: &'static str) {
        if self.reason.is_none() {
            self.reason = Some(reason);
        }
        self.stopped = true;
    }

    fn feed(&mut self, chunk: &[u8], chunk_offset: u64) {
        if self.stopped {
            return;
        }
        let remaining = (MAX_SCAN_BYTES as u64).saturating_sub(self.scanned_bytes) as usize;
        if remaining == 0 {
            self.mark_limit("scan_bytes_limit");
            return;
        }
        let hit_cap = chunk.len() > remaining;
        let mut rest = &chunk[..chunk.len().min(remaining)];
        let mut cursor = chunk_offset;
        self.scanned_bytes = self.scanned_bytes.saturating_add(rest.len() as u64);
        while !rest.is_empty() && !self.stopped {
            if !self.line.active {
                self.begin_line(cursor);
            }
            match rest.iter().position(|&byte| byte == b'\n') {
                Some(newline) => {
                    self.push_line_bytes(&rest[..newline], true);
                    cursor += newline as u64 + 1;
                    rest = &rest[newline + 1..];
                    self.complete_line();
                }
                None => {
                    cursor += rest.len() as u64;
                    self.push_line_bytes(rest, false);
                    rest = &[];
                }
            }
        }
        if hit_cap {
            self.mark_limit("scan_bytes_limit");
        }
    }

    fn begin_line(&mut self, offset: u64) {
        self.line_no += 1;
        self.line.active = true;
        self.line.start = offset;
        self.line.len = 0;
        self.line.pending.clear();
        self.line.pending_start = offset;
        self.line.scan_from = offset;
        self.line.end_scanned = false;
        self.line.prefix.clear();
        self.line.matched = None;
    }

    fn reset_line(&mut self) {
        self.line.active = false;
        self.line.len = 0;
        self.line.end_scanned = false;
        self.line.pending.clear();
        self.line.prefix.clear();
        self.line.matched = None;
    }

    /// Feed the bytes of the current line (never including `\n`). The input is
    /// split into bounded steps so even a single huge chunk is searched with
    /// bounded working memory.
    fn push_line_bytes(&mut self, data: &[u8], ends_line: bool) {
        let mut rest = data;
        while !rest.is_empty() && !self.stopped {
            let take = rest.len().min(LINE_FEED_STEP);
            let piece = &rest[..take];
            rest = &rest[take..];
            self.append_piece(piece);
            self.scan_pending(ends_line && rest.is_empty());
        }
        if ends_line && !self.stopped && !self.line.end_scanned {
            self.scan_pending(true);
        }
    }

    fn append_piece(&mut self, piece: &[u8]) {
        self.line.len += piece.len() as u64;
        if self.line.prefix.len() < DISPLAY_WINDOW_BYTES {
            let take = (DISPLAY_WINDOW_BYTES - self.line.prefix.len()).min(piece.len());
            self.line.prefix.extend_from_slice(&piece[..take]);
        }
        if let Some(matched) = self.line.matched.as_mut() {
            if matched.window.len() < DISPLAY_WINDOW_BYTES {
                let take = (DISPLAY_WINDOW_BYTES - matched.window.len()).min(piece.len());
                matched.window.extend_from_slice(&piece[..take]);
            }
            return;
        }
        self.line.pending.extend_from_slice(piece);
    }

    /// Search the current `pending` window for the first match on this line.
    fn scan_pending(&mut self, line_end: bool) {
        if line_end {
            self.line.end_scanned = true;
        }
        if self.stopped || self.line.matched.is_some() {
            return;
        }
        if self.started.elapsed() > FILE_REF_SCAN_TIMEOUT {
            self.mark_limit("scan_timeout");
            return;
        }
        let window_start = self.line.pending_start;
        // An incomplete multi-byte scalar at the end of the buffered window
        // would lossily decode to U+FFFD until its remaining bytes arrive,
        // which can change boundary assertions (for example `\b`). While more
        // input may follow, leave such a tail out of the haystack and retry
        // it once the scalar is complete. At the real line end the lossy
        // replacement is the final decode, so it is kept.
        let incomplete_tail = if line_end {
            0
        } else {
            incomplete_utf8_tail(&self.line.pending)
        };
        let matched_len = self.line.pending.len() - incomplete_tail;
        // `decode_line` strips one trailing CR before regex matching. Hold a
        // trailing CR back while the line is still streaming too: it may be
        // the line terminator that will be stripped once `\n` arrives.
        let trailing_cr = matched_len > 0 && self.line.pending[matched_len - 1] == b'\r';
        let effective_end = window_start + (matched_len - usize::from(trailing_cr)) as u64;
        let found = {
            let raw = &self.line.pending[..matched_len];
            let (text, offsets) = match std::str::from_utf8(raw) {
                Ok(text) => (std::borrow::Cow::Borrowed(text), None),
                Err(_) => {
                    let (text, offsets) = lossy_with_offsets(raw);
                    (std::borrow::Cow::Owned(text), Some(offsets))
                }
            };
            let hay = text.strip_suffix('\r').unwrap_or(text.as_ref());
            let scan_from = self.line.scan_from.saturating_sub(window_start);
            let mut at = match &offsets {
                Some(offsets) => offsets.partition_point(|&offset| (offset as u64) < scan_from),
                None => (scan_from as usize).min(hay.len()),
            };
            // `find_at` requires a character boundary. The scan boundary can
            // fall inside a multi-byte scalar, so snap forward to the next one.
            while at < hay.len() && !hay.is_char_boundary(at) {
                at += 1;
            }
            let raw_at = |index: usize| -> u64 {
                window_start
                    + match &offsets {
                        Some(offsets) => offsets[index] as u64,
                        None => index as u64,
                    }
            };
            self.regex
                .find_at(hay, at)
                .map(|found| (raw_at(found.start()), found.end() == hay.len()))
        };
        match found {
            Some((start, ends_at_window_end)) => {
                if !line_end && ends_at_window_end {
                    // The match touches the end of the current window, where
                    // `$` (or a non-overlapping window cut) is not yet known
                    // to be the real line end. Keep a short candidate
                    // reachable and wait for more bytes before accepting it.
                    // A candidate whose text already exceeds the overlap is
                    // beyond the documented guarantee: abandon it instead of
                    // growing `pending` without bound.
                    if effective_end.saturating_sub(start) <= LINE_SCAN_OVERLAP as u64 {
                        self.line.scan_from = start;
                    } else {
                        let safe = effective_end.saturating_sub(LINE_SCAN_OVERLAP as u64);
                        if safe > self.line.scan_from {
                            self.line.scan_from = safe;
                        }
                    }
                    self.trim_pending();
                } else {
                    self.accept_match(start);
                }
            }
            None => {
                if !line_end {
                    let safe = effective_end.saturating_sub(LINE_SCAN_OVERLAP as u64);
                    if safe > self.line.scan_from {
                        self.line.scan_from = safe;
                    }
                    self.trim_pending();
                }
            }
        }
    }

    /// Drop the already-scanned prefix, keeping [`LINE_SCAN_OVERLAP`] bytes of
    /// left context before `scan_from` for boundary assertions and for the
    /// display window before a match. The pending buffer therefore stays
    /// within one bounded step plus a constant overlap.
    fn trim_pending(&mut self) {
        let keep_from = self
            .line
            .scan_from
            .saturating_sub(LINE_SCAN_OVERLAP as u64)
            .max(self.line.start);
        if keep_from <= self.line.pending_start {
            return;
        }
        let drop = (keep_from - self.line.pending_start) as usize;
        if drop >= self.line.pending.len() {
            self.line.pending.clear();
            self.line.pending_start = keep_from;
            return;
        }
        self.line.pending.drain(..drop);
        self.line.pending_start = keep_from;
        // Never start a window inside a UTF-8 scalar: a leading continuation
        // byte would decode as a stray replacement character. A valid scalar
        // has at most three continuation bytes after its lead byte.
        for _ in 0..3 {
            if self
                .line
                .pending
                .first()
                .is_some_and(|byte| byte & 0xC0 == 0x80)
            {
                self.line.pending.remove(0);
                self.line.pending_start += 1;
            } else {
                break;
            }
        }
    }

    /// Accept the earliest regex match on the current line and capture the
    /// bounded display window that will be returned for it.
    fn accept_match(&mut self, start: u64) {
        let mut window = Vec::new();
        let mut window_start = start;
        if matches!(self.mode, Mode::Content) {
            let candidate = start
                .saturating_sub(MATCH_LEAD_BYTES as u64)
                .max(self.line.start);
            let pending_start = self.line.pending_start;
            let mut offset = candidate.saturating_sub(pending_start) as usize;
            offset = offset.min(self.line.pending.len());
            while offset > 0
                && self
                    .line
                    .pending
                    .get(offset)
                    .is_some_and(|byte| byte & 0xC0 == 0x80)
            {
                offset -= 1;
            }
            window_start = pending_start + offset as u64;
            let take = DISPLAY_WINDOW_BYTES.min(self.line.pending.len() - offset);
            window.extend_from_slice(&self.line.pending[offset..offset + take]);
        }
        self.line.matched = Some(LineMatch {
            start,
            window_start,
            window,
        });
        self.line.pending.clear();
        if matches!(self.mode, Mode::Files) {
            self.matched_file = true;
            self.stopped = true;
        }
    }

    fn complete_line(&mut self) {
        if !self.line.active {
            return;
        }
        if !self.stopped && self.line.matched.is_none() && !self.line.end_scanned {
            self.scan_pending(true);
        }
        if self.stopped {
            self.reset_line();
            return;
        }
        let line_no = self.line_no;
        let is_match = self.line.matched.is_some();
        let entry = self.line_entry(line_no, is_match);
        self.record_line(entry, is_match);
        self.reset_line();
    }

    /// Build the display row for the completed line. Short lines keep their
    /// full (truncated at the text limit) content and line-start offset. Long
    /// lines show the captured window around the match, or their prefix for a
    /// non-match/context row, and report the offset of that window.
    fn line_entry(&self, line_no: usize, _is_match: bool) -> LineEntry {
        let line_end = self.line.start + self.line.len;
        if self.line.len <= DISPLAY_WINDOW_BYTES as u64 {
            let (text, text_truncated) = decode_display(&self.line.prefix, true);
            return LineEntry {
                line_no,
                text,
                text_truncated,
                byte_offset: self.line.start,
            };
        }
        if let Some(matched) = &self.line.matched {
            debug_assert!(matched.window_start <= matched.start);
            let mut window = matched.window.clone();
            let window_end = matched.window_start + window.len() as u64;
            let reaches_line_end = window_end == line_end;
            if reaches_line_end && window.last() == Some(&b'\r') {
                window.pop();
            }
            if !reaches_line_end {
                trim_incomplete_utf8_tail(&mut window);
            }
            let (text, cut) = decode_display(&window, false);
            let text_truncated =
                matched.window_start > self.line.start || window_end < line_end || cut;
            return LineEntry {
                line_no,
                text,
                text_truncated,
                byte_offset: matched.window_start,
            };
        }
        let mut prefix = self.line.prefix.clone();
        trim_incomplete_utf8_tail(&mut prefix);
        let (text, _) = decode_display(&prefix, false);
        LineEntry {
            line_no,
            text,
            text_truncated: true,
            byte_offset: self.line.start,
        }
    }

    fn record_line(&mut self, entry: LineEntry, is_match: bool) {
        let line_no = entry.line_no;
        self.recent.push_back(entry.clone());
        while self.recent.len() > self.input.context_lines.saturating_add(1) {
            self.recent.pop_front();
        }
        match self.mode {
            Mode::Count => {
                if is_match {
                    self.matched_count += 1;
                }
            }
            Mode::Files => {
                if is_match {
                    self.matched_file = true;
                }
            }
            Mode::Content => {
                if is_match {
                    let start = line_no
                        .saturating_sub(self.input.context_lines)
                        .max(self.last_emitted + 1)
                        .max(1);
                    let entries: Vec<LineEntry> = self
                        .recent
                        .iter()
                        .filter(|entry| entry.line_no >= start && entry.line_no <= line_no)
                        .cloned()
                        .collect();
                    for candidate in entries {
                        let is_current = candidate.line_no == line_no;
                        self.emit_row(&candidate, is_current);
                        if self.stopped {
                            return;
                        }
                    }
                    self.last_emitted = self.last_emitted.max(line_no);
                    self.after_context = self.input.context_lines;
                } else if self.after_context > 0 {
                    self.emit_row(&entry, false);
                    if self.stopped {
                        return;
                    }
                    self.after_context -= 1;
                }
            }
        }
    }

    fn emit_row(&mut self, entry: &LineEntry, is_match: bool) {
        let row = json!({
            "path": &self.label,
            "line": entry.line_no,
            "byteOffset": entry.byte_offset,
            "text": entry.text,
            "textTruncated": entry.text_truncated,
            "isMatch": is_match,
        });
        let bytes = serde_json::to_vec(&row)
            .map(|value| value.len())
            .unwrap_or(0);
        if self.rows.len() >= MAX_ENTRIES
            || self.row_bytes.saturating_add(bytes) > MAX_SNAPSHOT_BYTES
        {
            self.mark_limit("result_limit");
            return;
        }
        self.row_bytes += bytes;
        self.last_emitted = self.last_emitted.max(entry.line_no);
        self.rows.push(row);
    }

    fn finish(
        mut self,
        input: &Input,
        reference: &Value,
        label: &str,
        session_id: &str,
    ) -> Snapshot {
        if !self.stopped && self.line.active {
            self.complete_line();
        }
        match self.mode {
            Mode::Files => {
                if self.matched_file {
                    self.rows.push(json!(label));
                }
            }
            Mode::Count => {
                if self.matched_count > 0 {
                    self.rows
                        .push(json!({"path": label, "count": self.matched_count}));
                }
            }
            Mode::Content => {}
        }
        let reason = self.reason;
        let key = match self.mode {
            Mode::Content => "matches",
            Mode::Files => "paths",
            Mode::Count => "counts",
        };
        let output = json!({
            "source": "fileRef",
            "fileRef": reference,
            "path": label,
            "pattern": input.pattern,
            "complete": reason.is_none(),
            "limitReason": reason,
            "scannedBytes": self.scanned_bytes,
            "scannedLines": self.line_no,
            "sizeBytes": self.size_bytes,
            "contextLines": input.context_lines,
        });
        Snapshot {
            id: uuid::Uuid::new_v4().simple().to_string(),
            session: session_id.to_owned(),
            query: Value::Null,
            created: Instant::now(),
            rows: self.rows,
            key,
            output,
        }
    }
}

/// Decode `raw` the same way as `String::from_utf8_lossy` and truncate the
/// result to [`DISPLAY_WINDOW_BYTES`] text bytes without splitting a scalar.
/// A trailing `\r` is dropped first when `strip_cr` is set (the old
/// `decode_line` behavior for a complete line).
fn decode_display(raw: &[u8], strip_cr: bool) -> (String, bool) {
    let raw = if strip_cr && raw.last() == Some(&b'\r') {
        &raw[..raw.len() - 1]
    } else {
        raw
    };
    let mut text = String::from_utf8_lossy(raw).into_owned();
    let mut end = text.len().min(DISPLAY_WINDOW_BYTES);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let truncated = end < text.len();
    text.truncate(end);
    (text, truncated)
}

/// Decode invalid UTF-8 lossily, returning a map from each decoded byte
/// offset to its starting raw byte offset (`raw.len()` for the final entry).
/// Only called when the window is not valid UTF-8; valid windows borrow str.
fn lossy_with_offsets(raw: &[u8]) -> (String, Vec<usize>) {
    let mut text = String::with_capacity(raw.len());
    let mut offsets = Vec::with_capacity(raw.len() + 1);
    let mut rest = raw;
    let mut base = 0usize;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                push_valid(&mut text, &mut offsets, valid, base);
                break;
            }
            Err(error) => {
                let valid_len = error.valid_up_to();
                let valid = std::str::from_utf8(&rest[..valid_len]).expect("valid_up_to is UTF-8");
                push_valid(&mut text, &mut offsets, valid, base);
                base += valid_len;
                let invalid_len = error.error_len().unwrap_or(rest.len() - valid_len);
                text.push('\u{FFFD}');
                offsets.extend(std::iter::repeat_n(base, '\u{FFFD}'.len_utf8()));
                base += invalid_len;
                rest = &rest[valid_len + invalid_len..];
            }
        }
    }
    offsets.push(raw.len());
    debug_assert_eq!(offsets.len(), text.len() + 1);
    (text, offsets)
}

fn push_valid(text: &mut String, offsets: &mut Vec<usize>, valid: &str, base: usize) {
    for (index, ch) in valid.char_indices() {
        offsets.extend(std::iter::repeat_n(base + index, ch.len_utf8()));
    }
    text.push_str(valid);
}

/// Drop an incomplete trailing UTF-8 scalar from a window that was cut inside
/// a line (rather than at the real line end), so the cut does not decode into
/// a spurious replacement character.
fn trim_incomplete_utf8_tail(bytes: &mut Vec<u8>) {
    let len = bytes.len();
    for back in 1..=len.min(3) {
        let byte = bytes[len - back];
        if byte & 0xC0 == 0x80 {
            continue;
        }
        let needed = match byte {
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF7 => 4,
            _ => 1,
        };
        if needed > back {
            bytes.truncate(len - back);
        }
        return;
    }
}

/// Number of trailing bytes that form an incomplete UTF-8 scalar. They must
/// not be lossily decoded while the rest of the scalar may still arrive.
fn incomplete_utf8_tail(raw: &[u8]) -> usize {
    let mut rest = raw;
    loop {
        match std::str::from_utf8(rest) {
            Ok(_) => return 0,
            Err(error) => match error.error_len() {
                None => return rest.len() - error.valid_up_to(),
                Some(invalid) => rest = &rest[error.valid_up_to() + invalid..],
            },
        }
    }
}

fn failed(message: impl Into<String>) -> ToolError {
    ToolError::Failed(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_input(pattern: &str, mode: Mode, context_lines: usize) -> Input {
        Input {
            pattern: Some(pattern.to_owned()),
            mode: Some(mode),
            context_lines,
            ..Input::default()
        }
    }

    fn run_chunked(input: &Input, bytes: &[u8], chunk_size: usize) -> Snapshot {
        let regex = grep_regex(input).expect("test regex");
        let mode = input.mode.unwrap_or(Mode::Content);
        let mut scanner = FileGrepScanner::new(input, &regex, mode, "attachment".to_owned());
        for (index, chunk) in bytes.chunks(chunk_size).enumerate() {
            scanner.feed(chunk, (index * chunk_size) as u64);
        }
        scanner.finish(
            input,
            &json!({"kind": "session_attachment"}),
            "attachment",
            "test-session",
        )
    }

    fn offset(row: &Value) -> usize {
        row["byteOffset"].as_u64().expect("byteOffset") as usize
    }

    fn text(row: &Value) -> &str {
        row["text"].as_str().expect("text")
    }

    #[test]
    fn long_line_match_after_display_prefix() {
        let mut line = "a".repeat(20_000);
        line.push_str("NEEDLE");
        line.push_str(&"b".repeat(3_000));
        let input = test_input("NEEDLE", Mode::Content, 0);
        let snapshot = run_chunked(&input, line.as_bytes(), 4_096);
        assert_eq!(snapshot.output["complete"], true);
        assert_eq!(snapshot.output["scannedLines"], 1);
        assert_eq!(snapshot.rows.len(), 1);
        let row = &snapshot.rows[0];
        assert_eq!(row["isMatch"], true);
        assert_eq!(row["line"], 1);
        assert_eq!(row["textTruncated"], true);
        let at = offset(row);
        let shown = text(row);
        assert!(shown.contains("NEEDLE"));
        assert!(shown.len() <= DISPLAY_WINDOW_BYTES);
        assert_eq!(&line.as_bytes()[at..at + shown.len()], shown.as_bytes());
        assert!(at <= 20_000 && 20_000 < at + shown.len());
    }

    #[test]
    fn long_line_miss_is_complete() {
        let line = "x".repeat(40_000);
        let input = test_input("NEEDLE", Mode::Content, 0);
        let snapshot = run_chunked(&input, line.as_bytes(), 4_096);
        assert!(snapshot.rows.is_empty());
        assert_eq!(snapshot.output["complete"], true);
        assert_eq!(snapshot.output["limitReason"], Value::Null);
        assert_eq!(snapshot.output["scannedLines"], 1);
    }

    #[test]
    fn files_mode_stops_at_first_match() {
        let mut line = "x".repeat(5_000);
        line.push_str("NEEDLE");
        line.push_str(&"y".repeat(1_000_000));
        let input = test_input("NEEDLE", Mode::Files, 0);
        let regex = grep_regex(&input).expect("test regex");
        let mut scanner =
            FileGrepScanner::new(&input, &regex, Mode::Files, "attachment".to_owned());
        let mut fed = 0usize;
        for chunk in line.as_bytes().chunks(4_096) {
            scanner.feed(chunk, fed as u64);
            fed += chunk.len();
            if scanner.stopped {
                break;
            }
        }
        assert!(scanner.stopped);
        assert!(scanner.scanned_bytes < line.len() as u64);
        assert_eq!(scanner.scanned_bytes, fed as u64);
        assert!(
            scanner.line.active,
            "the stop happens in the middle of the line"
        );
        let snapshot = scanner.finish(
            &input,
            &json!({"kind": "session_attachment"}),
            "attachment",
            "test-session",
        );
        assert_eq!(snapshot.rows, vec![json!("attachment")]);
        assert_eq!(snapshot.output["complete"], true);
    }

    #[test]
    fn normal_short_lines_keep_line_start_offsets_and_context() {
        let data = "zero\nmatch here\nafter\n";
        let input = test_input("match", Mode::Content, 1);
        let snapshot = run_chunked(&input, data.as_bytes(), 3);
        assert_eq!(snapshot.rows.len(), 3);
        let lines: Vec<u64> = snapshot
            .rows
            .iter()
            .map(|row| row["line"].as_u64().expect("line"))
            .collect();
        assert_eq!(lines, vec![1, 2, 3]);
        assert_eq!(snapshot.rows[0]["isMatch"], false);
        assert_eq!(snapshot.rows[1]["isMatch"], true);
        assert_eq!(snapshot.rows[2]["isMatch"], false);
        assert_eq!(snapshot.rows[0]["byteOffset"], 0);
        assert_eq!(snapshot.rows[1]["byteOffset"], 5);
        assert_eq!(snapshot.rows[2]["byteOffset"], 16);
        assert_eq!(snapshot.rows[1]["text"], "match here");
        assert_eq!(snapshot.rows[1]["textTruncated"], false);
        assert_eq!(snapshot.output["complete"], true);
    }

    #[test]
    fn context_lines_with_long_lines_keep_line_numbers() {
        let long = format!("{}NEEDLE{}", "p".repeat(12_000), "q".repeat(1_000));
        let data = format!("before\n{long}\nafter\n");
        let after_offset = data.find("after").expect("after") as u64;
        let input = test_input("NEEDLE", Mode::Content, 1);
        let snapshot = run_chunked(&input, data.as_bytes(), 4_096);
        assert_eq!(snapshot.rows.len(), 3);
        assert_eq!(snapshot.rows[0]["line"], 1);
        assert_eq!(snapshot.rows[0]["isMatch"], false);
        assert_eq!(snapshot.rows[0]["text"], "before");
        assert_eq!(snapshot.rows[1]["line"], 2);
        assert_eq!(snapshot.rows[1]["isMatch"], true);
        assert_eq!(snapshot.rows[1]["textTruncated"], true);
        assert_eq!(snapshot.rows[2]["line"], 3);
        assert_eq!(snapshot.rows[2]["isMatch"], false);
        assert_eq!(snapshot.rows[2]["text"], "after");
        assert_eq!(snapshot.rows[2]["byteOffset"], after_offset);

        // A long, non-matching context line uses its prefix and line-start offset.
        let data = format!("first\n{}\nNEEDLE\nlast\n", "z".repeat(20_000));
        let long_offset = data.find('z').expect("long line") as u64;
        let last_offset = data.find("last").expect("last line") as u64;
        let input = test_input("NEEDLE", Mode::Content, 1);
        let snapshot = run_chunked(&input, data.as_bytes(), 4_096);
        assert_eq!(snapshot.rows.len(), 3);
        assert_eq!(snapshot.rows[0]["line"], 2);
        assert_eq!(snapshot.rows[0]["isMatch"], false);
        assert_eq!(snapshot.rows[0]["textTruncated"], true);
        assert_eq!(snapshot.rows[0]["text"], "z".repeat(8_192));
        assert_eq!(snapshot.rows[0]["byteOffset"], long_offset);
        assert_eq!(snapshot.rows[1]["line"], 3);
        assert_eq!(snapshot.rows[1]["isMatch"], true);
        assert_eq!(snapshot.rows[2]["line"], 4);
        assert_eq!(snapshot.rows[2]["text"], "last");
        assert_eq!(snapshot.rows[2]["byteOffset"], last_offset);
    }

    #[test]
    fn long_line_match_can_straddle_chunk_boundaries() {
        let mut line = "a".repeat(10_000);
        line.push_str("split-needle");
        line.push_str(&"b".repeat(10_000));
        let input = test_input("split-needle", Mode::Content, 0);
        for chunk_size in [64usize, 257, 1024, 8192] {
            let snapshot = run_chunked(&input, line.as_bytes(), chunk_size);
            assert_eq!(snapshot.rows.len(), 1, "chunk size {chunk_size}");
            assert!(
                text(&snapshot.rows[0]).contains("split-needle"),
                "chunk size {chunk_size}"
            );
        }
    }

    #[test]
    fn long_line_anchors_only_match_real_line_boundaries() {
        let anchored = test_input("^head", Mode::Content, 0);
        let middle = format!("{}head{}", "x".repeat(20_000), "x".repeat(20_000));
        let snapshot = run_chunked(&anchored, middle.as_bytes(), 4_096);
        assert!(snapshot.rows.is_empty());
        assert_eq!(snapshot.output["complete"], true);

        let start = format!("head{}", "x".repeat(30_000));
        let snapshot = run_chunked(&anchored, start.as_bytes(), 4_096);
        assert_eq!(snapshot.rows.len(), 1);
        assert!(text(&snapshot.rows[0]).starts_with("head"));

        let dollar = test_input("head$", Mode::Content, 0);
        let middle = format!("{}head{}", "x".repeat(20_000), "y".repeat(30_000));
        let snapshot = run_chunked(&dollar, middle.as_bytes(), 4_096);
        assert!(snapshot.rows.is_empty());
        assert_eq!(snapshot.output["complete"], true);

        let suffix = format!("{}head", "x".repeat(20_000));
        let snapshot = run_chunked(&dollar, suffix.as_bytes(), 4_096);
        assert_eq!(snapshot.rows.len(), 1);
        assert_eq!(snapshot.rows[0]["textTruncated"], true);
        assert!(text(&snapshot.rows[0]).ends_with("head"));
    }

    #[test]
    fn long_line_window_is_utf8_boundary_safe() {
        let line = format!("{}NEEDLE{}", "あ".repeat(8_000), "い".repeat(2_000));
        let input = test_input("NEEDLE", Mode::Content, 0);
        let snapshot = run_chunked(&input, line.as_bytes(), 1_000);
        assert_eq!(snapshot.rows.len(), 1);
        let row = &snapshot.rows[0];
        let at = offset(row);
        let shown = text(row);
        assert!(shown.contains("NEEDLE"));
        assert!(shown.len() <= DISPLAY_WINDOW_BYTES);
        assert!(!shown.contains('\u{FFFD}'));
        assert!(
            line.is_char_boundary(at),
            "byteOffset must be a char boundary"
        );
        assert_eq!(&line[at..at + shown.len()], shown);
    }

    #[test]
    fn count_mode_counts_long_and_short_matching_lines() {
        let data = format!(
            "needle\n{}needle{}\nplain\nneedle\n",
            "x".repeat(10_000),
            "y".repeat(1_000)
        );
        let input = test_input("needle", Mode::Count, 0);
        let snapshot = run_chunked(&input, data.as_bytes(), 4_096);
        assert_eq!(snapshot.rows.len(), 1);
        assert_eq!(snapshot.rows[0]["count"], 3);
        assert_eq!(snapshot.output["complete"], true);
    }

    #[test]
    fn long_line_pending_stays_bounded() {
        let line = "z".repeat(2 * 1024 * 1024);
        let input = test_input("needle", Mode::Content, 0);
        let regex = grep_regex(&input).expect("test regex");
        let mut scanner =
            FileGrepScanner::new(&input, &regex, Mode::Content, "attachment".to_owned());
        let bound = LINE_FEED_STEP + 2 * LINE_SCAN_OVERLAP;
        let mut offset = 0u64;
        for chunk in line.as_bytes().chunks(4_096) {
            scanner.feed(chunk, offset);
            offset += chunk.len() as u64;
            assert!(
                scanner.line.pending.len() <= bound,
                "pending grew to {}",
                scanner.line.pending.len()
            );
            assert!(scanner.line.prefix.len() <= DISPLAY_WINDOW_BYTES);
        }
        let snapshot = scanner.finish(
            &input,
            &json!({"kind": "session_attachment"}),
            "attachment",
            "test-session",
        );
        assert!(snapshot.rows.is_empty());
        assert_eq!(snapshot.output["complete"], true);
    }

    #[test]
    fn invalid_utf8_long_line_matches_with_raw_offsets() {
        let mut line = b"abc\xff".to_vec();
        line.extend(std::iter::repeat_n(b'x', 20_000));
        line.extend_from_slice(b"NEEDLE");
        line.extend(std::iter::repeat_n(b'y', 500));
        let input = test_input("NEEDLE", Mode::Content, 0);
        let snapshot = run_chunked(&input, &line, 4_096);
        assert_eq!(snapshot.rows.len(), 1);
        let row = &snapshot.rows[0];
        let at = offset(row);
        let shown = text(row);
        assert!(shown.contains("NEEDLE"));
        assert!(shown.len() <= DISPLAY_WINDOW_BYTES);
        assert!(at <= 20_004 && 20_004 < at + shown.len());
        assert!(
            line[at] & 0xC0 != 0x80,
            "window starts at a raw char boundary"
        );
    }

    #[test]
    fn long_lines_with_crlf_do_not_include_the_carriage_return() {
        let first = format!("{}NEEDLE", "a".repeat(9_000));
        let second = format!("{}NEEDLE", "b".repeat(9_000));
        let data = format!("{first}\r\n{second}\r\n");
        let second_offset = data.find('b').expect("second line") as u64;
        let input = test_input("NEEDLE", Mode::Content, 0);
        let snapshot = run_chunked(&input, data.as_bytes(), 4_096);
        assert_eq!(snapshot.rows.len(), 2);
        assert_eq!(snapshot.rows[0]["line"], 1);
        assert_eq!(snapshot.rows[1]["line"], 2);
        assert_eq!(
            snapshot.rows[1]["byteOffset"],
            second_offset + 9_000 - MATCH_LEAD_BYTES as u64
        );
        for row in &snapshot.rows {
            let shown = text(row);
            assert!(shown.contains("NEEDLE"));
            assert!(!shown.ends_with('\r'));
            assert_eq!(row["textTruncated"], true);
        }
        assert_eq!(snapshot.output["complete"], true);
    }

    #[test]
    fn trailing_carriage_return_is_stripped_before_matching() {
        let input = test_input("needle$", Mode::Content, 0);
        let snapshot = run_chunked(&input, b"needle\r\nnext\r\n", 1);
        assert_eq!(snapshot.rows.len(), 1);
        assert_eq!(snapshot.rows[0]["line"], 1);
        assert_eq!(snapshot.rows[0]["text"], "needle");

        let long = format!("{}needle\r", "x".repeat(9_000));
        let snapshot = run_chunked(&input, long.as_bytes(), 1);
        assert_eq!(snapshot.rows.len(), 1);
        assert!(text(&snapshot.rows[0]).ends_with("needle"));
        assert!(snapshot.rows[0]["textTruncated"].as_bool().unwrap());
    }

    #[test]
    fn boundary_assertions_do_not_trust_partial_utf8() {
        // A letter (word character) touching `needle` means there is no word
        // boundary. With one-byte chunks a premature lossy decode would see
        // U+FFFD instead and could accept a false `\bneedle\b` match.
        let input = test_input(r"\bneedle\b", Mode::Content, 0);
        let data = format!("{}needle{}", "あ".repeat(2_000), "あ".repeat(2_000));
        let snapshot = run_chunked(&input, data.as_bytes(), 1);
        assert!(snapshot.rows.is_empty());
        assert_eq!(snapshot.output["complete"], true);

        let data = format!("{} needle {}", "あ".repeat(2_000), "あ".repeat(2_000));
        let snapshot = run_chunked(&input, data.as_bytes(), 1);
        assert_eq!(snapshot.rows.len(), 1);
        assert_eq!(snapshot.rows[0]["isMatch"], true);
    }

    #[test]
    fn match_spanning_windows_does_not_grow_pending_without_bound() {
        // `a+` matches a window end after window end; abandoning the
        // ever-growing candidate keeps pending bounded instead of holding the
        // whole 2 MiB line. A match is still found once the line ends.
        let line = "a".repeat(2 * 1024 * 1024);
        let input = test_input("a+", Mode::Content, 0);
        let regex = grep_regex(&input).expect("test regex");
        let mut scanner =
            FileGrepScanner::new(&input, &regex, Mode::Content, "attachment".to_owned());
        let bound = LINE_FEED_STEP + 2 * LINE_SCAN_OVERLAP;
        let mut offset = 0u64;
        for chunk in line.as_bytes().chunks(4_096) {
            scanner.feed(chunk, offset);
            offset += chunk.len() as u64;
            assert!(
                scanner.line.pending.len() <= bound,
                "pending grew to {}",
                scanner.line.pending.len()
            );
        }
        let snapshot = scanner.finish(
            &input,
            &json!({"kind": "session_attachment"}),
            "attachment",
            "test-session",
        );
        assert_eq!(snapshot.output["complete"], true);
        assert_eq!(snapshot.rows.len(), 1);
        assert_eq!(snapshot.rows[0]["isMatch"], true);
        assert_eq!(snapshot.rows[0]["textTruncated"], true);
        assert!(text(&snapshot.rows[0]).chars().all(|ch| ch == 'a'));
    }
}
