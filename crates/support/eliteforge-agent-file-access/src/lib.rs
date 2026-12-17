use eliteforge_agent_core::ToolError;
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

const DEFAULT_MAX_READ_BYTES: usize = 64 * 1024;
const DEFAULT_MAX_SEARCH_FILE_BYTES: usize = 256 * 1024;
const DEFAULT_MAX_RESULTS: usize = 200;
const DEFAULT_MAX_DEPTH: usize = 8;

/// Bounds and directory authority for file and search tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSystemToolsConfig {
    #[doc(hidden)]
    pub root: PathBuf,
    #[doc(hidden)]
    pub authorized_roots: Option<Vec<PathBuf>>,
    #[doc(hidden)]
    pub follow_authorized_symlinks: bool,
    #[doc(hidden)]
    pub max_read_bytes: usize,
    #[doc(hidden)]
    pub max_search_file_bytes: usize,
    #[doc(hidden)]
    pub max_results: usize,
    #[doc(hidden)]
    pub max_depth: usize,
    #[doc(hidden)]
    pub max_edit_bytes: usize,
    #[doc(hidden)]
    pub coordination_roots: Vec<(PathBuf, String, String)>,
}

impl FileSystemToolsConfig {
    /// `root` must exist and be a directory when a tool is called.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            authorized_roots: None,
            follow_authorized_symlinks: false,
            max_read_bytes: DEFAULT_MAX_READ_BYTES,
            max_search_file_bytes: DEFAULT_MAX_SEARCH_FILE_BYTES,
            max_results: DEFAULT_MAX_RESULTS,
            max_depth: DEFAULT_MAX_DEPTH,
            max_edit_bytes: 8 * 1024 * 1024,
            coordination_roots: Vec::new(),
        }
    }

    /// Use the host-selected working directory for relative paths and allow
    /// absolute paths inside explicitly authorized directories. An empty list
    /// denies access. All directories must exist; there is no cwd fallback.
    pub fn with_authorized_roots(
        mut self,
        roots: impl IntoIterator<Item = impl Into<PathBuf>>,
    ) -> Self {
        self.authorized_roots = Some(roots.into_iter().map(Into::into).collect());
        self
    }

    /// Allow symlink targets only when their resolved existing ancestor remains
    /// inside a host-authorized root. Default false rejects every symlink.
    pub fn with_authorized_symlinks(mut self, allowed: bool) -> Self {
        self.follow_authorized_symlinks = allowed;
        self
    }

    pub fn with_max_read_bytes(mut self, value: usize) -> Self {
        self.max_read_bytes = value.max(1);
        self
    }

    pub fn with_max_search_file_bytes(mut self, value: usize) -> Self {
        self.max_search_file_bytes = value.max(1);
        self
    }

    pub fn with_max_results(mut self, value: usize) -> Self {
        self.max_results = value.max(1);
        self
    }

    pub fn with_max_depth(mut self, value: usize) -> Self {
        self.max_depth = value;
        self
    }

    /// Assign a stable host-owned identity to a physical workspace root. Map
    /// every shared mount explicitly before using a distributed backend.
    pub fn with_coordination_root(
        mut self,
        root: impl Into<PathBuf>,
        storage_namespace: impl Into<String>,
        workspace_id: impl Into<String>,
    ) -> Self {
        self.coordination_roots
            .push((root.into(), storage_namespace.into(), workspace_id.into()));
        self
    }
    /// Maximum size of a text snapshot used for reading, versioning and editing.
    pub fn with_max_edit_bytes(mut self, value: usize) -> Self {
        self.max_edit_bytes = value.max(1);
        self
    }
}

#[derive(Clone)]
pub struct ConfinedFileReader(FileSystemToolsConfig);

pub struct ConfinedFile {
    pub path: String,
    pub bytes: Vec<u8>,
}

impl ConfinedFileReader {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self(FileSystemToolsConfig::new(root))
    }

    pub fn from_config(config: FileSystemToolsConfig) -> Self {
        Self(config)
    }

    pub fn read(&self, requested: &str, max_bytes: usize) -> Result<ConfinedFile, ToolError> {
        let config = &self.0;
        let root = fs::canonicalize(&config.root)
            .map_err(|e| ToolError::Failed(format!("filesystem root is unavailable: {e}")))?;
        if !root.is_dir() {
            return Err(ToolError::Failed(
                "filesystem root is not a directory".into(),
            ));
        }
        let requested = Path::new(requested.trim());
        if requested.as_os_str().is_empty()
            || requested
                .components()
                .any(|c| matches!(c, Component::ParentDir))
        {
            return Err(ToolError::Failed(
                "empty paths and parent traversal are not allowed".into(),
            ));
        }
        let mut allowed = vec![root.clone()];
        if let Some(roots) = &config.authorized_roots {
            allowed = roots
                .iter()
                .map(|path| {
                    fs::canonicalize(path).map_err(|e| {
                        ToolError::Failed(format!("authorized root is unavailable: {e}"))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            if allowed.iter().any(|path| !path.is_dir()) {
                return Err(ToolError::Failed(
                    "authorized root is not a directory".into(),
                ));
            }
        }
        // Normalize only configured aliases. On Windows canonical paths carry
        // a verbatim prefix that ordinary absolute input paths often lack.
        let candidate = if requested.is_absolute() {
            config
                .authorized_roots
                .iter()
                .flatten()
                .zip(&allowed)
                .chain(std::iter::once((&config.root, &root)))
                .filter_map(|(alias, canonical)| {
                    requested
                        .strip_prefix(alias)
                        .ok()
                        .map(|suffix| (alias.components().count(), canonical.join(suffix)))
                })
                .max_by_key(|(depth, _)| *depth)
                .map(|(_, path)| path)
                .unwrap_or_else(|| requested.to_path_buf())
        } else {
            root.join(requested)
        };
        let selected = allowed
            .iter()
            .filter(|base| candidate.starts_with(base))
            .max_by_key(|base| base.components().count())
            .ok_or_else(|| ToolError::Failed("path is outside authorized roots".into()))?;
        if !config.follow_authorized_symlinks {
            let relative = candidate
                .strip_prefix(selected)
                .map_err(|_| ToolError::Failed("path is outside authorized roots".into()))?;
            let mut current = selected.clone();
            for part in relative.components() {
                current.push(part);
                if fs::symlink_metadata(&current).is_ok_and(|meta| meta.file_type().is_symlink()) {
                    return Err(ToolError::Failed("symbolic links are not allowed".into()));
                }
            }
        }
        let canonical = fs::canonicalize(&candidate)
            .map_err(|e| ToolError::Failed(format!("file is unavailable: {e}")))?;
        if !canonical.starts_with(selected) {
            return Err(ToolError::Failed("path is outside authorized roots".into()));
        }
        let metadata = fs::metadata(&canonical).map_err(|e| ToolError::Failed(e.to_string()))?;
        if !metadata.is_file() {
            return Err(ToolError::Failed("path is not a regular file".into()));
        }
        let limit = max_bytes.max(1).min(config.max_read_bytes);
        if metadata.len() > limit as u64 {
            return Err(ToolError::Failed(format!(
                "file exceeds the {limit} byte read limit"
            )));
        }
        let bytes = fs::read(&canonical).map_err(|e| ToolError::Failed(e.to_string()))?;
        let display = if config.authorized_roots.is_some() {
            canonical.to_string_lossy().replace('\\', "/")
        } else {
            canonical
                .strip_prefix(selected)
                .unwrap_or(&canonical)
                .to_string_lossy()
                .replace('\\', "/")
        };
        Ok(ConfinedFile {
            path: display,
            bytes,
        })
    }
}
