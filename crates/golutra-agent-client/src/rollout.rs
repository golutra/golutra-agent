//! Thread rollout 格式、脱敏、校验和与文件持久化。

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use golutra_agent_core::{SessionId, ThreadId};
use golutra_agent_protocol::RuntimeEvent;
use golutra_agent_store::ThreadRecord;
use golutra_agent_tools::redact_sensitive_text;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{
    ClientError, MAX_ROLLOUT_LINE_BYTES, ROLLOUT_FORMAT_VERSION, RuntimePaths, ensure_private_dir,
    set_owner_only_file, workspace_hash,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RolloutEnvelope {
    pub version: u32,
    pub thread_id: ThreadId,
    pub session_id: SessionId,
    pub sequence_no: u64,
    pub checksum: String,
    pub event: RuntimeEvent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutExport {
    pub thread_id: ThreadId,
    pub session_id: SessionId,
    pub path: String,
    pub event_count: usize,
    pub last_sequence_no: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadRebindResult {
    pub thread: ThreadRecord,
    pub previous_workspace_root: String,
    pub rollout_rebuilt: bool,
    pub checkpoint_compatibility: String,
}

pub(crate) fn rollout_line(
    thread: &ThreadRecord,
    event: &RuntimeEvent,
) -> Result<Vec<u8>, ClientError> {
    let mut event = event.clone();
    redact_rollout_value(&mut event.payload, None);
    let event_bytes = serde_json::to_vec(&event)?;
    let checksum = format!("sha256:{:x}", Sha256::digest(&event_bytes));
    let envelope = RolloutEnvelope {
        version: ROLLOUT_FORMAT_VERSION,
        thread_id: thread.thread_id,
        session_id: thread.session_id,
        sequence_no: event.sequence_no,
        checksum,
        event,
    };
    let line = serde_json::to_vec(&envelope)?;
    if line.len() > MAX_ROLLOUT_LINE_BYTES {
        return Err(ClientError::Io(format!(
            "rollout event exceeds {MAX_ROLLOUT_LINE_BYTES} byte limit"
        )));
    }
    Ok(line)
}

pub(crate) fn redact_rollout_value(value: &mut Value, key: Option<&str>) {
    let sensitive_key = key.is_some_and(is_sensitive_rollout_key);
    if sensitive_key {
        *value = Value::String("<redacted-secret>".to_owned());
        return;
    }
    match value {
        Value::String(content) => {
            *content = redact_sensitive_text(content).0;
        }
        Value::Array(values) => {
            for value in values {
                redact_rollout_value(value, None);
            }
        }
        Value::Object(values) => {
            for (key, value) in values {
                redact_rollout_value(value, Some(key));
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Apply the canonical rollout redaction policy to a value exposed through a
/// developer-facing projection.
pub fn redact_runtime_value(value: &mut Value) {
    redact_rollout_value(value, None);
}

pub(crate) fn is_sensitive_rollout_key(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase().replace('-', "_");
    matches!(
        normalized.as_str(),
        "api_key"
            | "apikey"
            | "authorization"
            | "token"
            | "access_token"
            | "refresh_token"
            | "id_token"
            | "bearer_token"
            | "secret"
            | "client_secret"
            | "password"
            | "credential"
            | "credentials"
    ) || normalized.ends_with("_api_key")
        || normalized.ends_with("_access_token")
        || normalized.ends_with("_refresh_token")
        || normalized.ends_with("_id_token")
        || normalized.ends_with("_secret")
        || normalized.ends_with("_password")
}

/// 锁使用独立文件，替换 JSONL 后仍然保护同一条线程。
pub(crate) struct RolloutWriter {
    path: PathBuf,
    _lock: File,
}

impl RolloutWriter {
    pub(crate) async fn acquire(path: PathBuf) -> Result<Self, ClientError> {
        let (path, lock) = super::run_blocking(move || {
            let parent = path.parent().ok_or_else(|| {
                ClientError::Io(format!("rollout path has no parent: {}", path.display()))
            })?;
            ensure_private_dir(parent)?;
            let lock = open_rollout_lock(&path)?;
            Ok::<_, ClientError>((path, lock))
        })
        .await??;
        super::wait_for_file_lock(&lock, &path).await?;
        Ok(Self { path, _lock: lock })
    }

    /// 末行相同表示重建已包含本事件。遇到跨会话跳号再查询 SQLite。
    pub(crate) async fn append(
        self,
        mut line: Vec<u8>,
        sequence: u64,
        session: SessionId,
        sync: bool,
        events: &golutra_agent_store::EventRepository,
    ) -> Result<(), ClientError> {
        let gap = super::run_blocking(move || {
            let (mut file, tail) = self.open_tail()?;
            if tail == line {
                return Ok::<_, ClientError>(None);
            }
            #[derive(Deserialize)]
            struct Cursor {
                session_id: SessionId,
                sequence_no: u64,
            }
            let previous = if tail.is_empty() {
                0
            } else {
                let cursor: Cursor = serde_json::from_slice(&tail)?;
                if cursor.session_id != session || cursor.sequence_no >= sequence {
                    return Err(ClientError::Io(
                        "rollout cursor conflicts with committed event".into(),
                    ));
                }
                cursor.sequence_no
            };
            line.push(b'\n');
            if previous.saturating_add(1) == sequence {
                self.write(&mut file, &line, sync)?;
                Ok(None)
            } else {
                Ok(Some((self, file, line, previous)))
            }
        })
        .await??;
        if let Some((writer, mut file, line, previous)) = gap {
            if events
                .has_events_between(session, previous, sequence)
                .await?
            {
                return Err(ClientError::Io("missing committed rollout events".into()));
            }
            super::run_blocking(move || writer.write(&mut file, &line, sync)).await??;
        }
        Ok(())
    }

    fn open_tail(&self) -> Result<(File, Vec<u8>), ClientError> {
        let path = &self.path;
        let io = |error| ClientError::Io(format!("{}: {error}", path.display()));
        if fs::symlink_metadata(path)
            .map_err(io)?
            .file_type()
            .is_symlink()
        {
            return Err(ClientError::Io(format!(
                "rollout file cannot be a symbolic link: {}",
                path.display()
            )));
        }
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(path)
            .map_err(io)?;
        set_owner_only_file(path)?;
        let tail = last_rollout_line(&mut file).map_err(io)?;
        Ok((file, tail))
    }

    fn write(&self, file: &mut File, line: &[u8], sync: bool) -> Result<(), ClientError> {
        let io = |error| ClientError::Io(format!("{}: {error}", self.path.display()));
        file.write_all(line).map_err(io)?;
        if sync {
            file.sync_data().map_err(io)?;
        }
        Ok(())
    }

    pub(crate) fn replace(self, lines: &[Vec<u8>]) -> Result<(), ClientError> {
        let path = &self.path;
        let parent = path.parent().expect("parent checked when acquiring writer");
        let mut temporary = tempfile::NamedTempFile::new_in(parent)
            .map_err(|error| ClientError::Io(format!("{}: {error}", parent.display())))?;
        for line in lines {
            temporary
                .write_all(line)
                .and_then(|()| temporary.write_all(b"\n"))
                .map_err(|error| ClientError::Io(format!("{}: {error}", path.display())))?;
        }
        temporary
            .as_file()
            .sync_all()
            .map_err(|error| ClientError::Io(format!("{}: {error}", path.display())))?;
        set_owner_only_file(temporary.path())?;
        temporary
            .persist(path)
            .map_err(|error| ClientError::Io(format!("{}: {}", path.display(), error.error)))?;
        set_owner_only_file(path)?;
        sync_runtime_directory(parent)
    }
}

// 限制反向读取范围，避免损坏文件导致无界分配。跨会话的全局序号允许跳号。
fn last_rollout_line(file: &mut File) -> std::io::Result<Vec<u8>> {
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(Vec::new());
    }
    let mut size = 4096_usize;
    loop {
        let start = len.saturating_sub(size as u64);
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = vec![0; (len - start) as usize];
        file.read_exact(&mut bytes)?;
        if bytes.pop() != Some(b'\n') {
            break;
        }
        if let Some(i) = bytes.iter().rposition(|&byte| byte == b'\n') {
            bytes.drain(..=i);
        } else if start != 0 && size < MAX_ROLLOUT_LINE_BYTES + 2 {
            size = (size * 2).min(MAX_ROLLOUT_LINE_BYTES + 2);
            continue;
        }
        if (1..=MAX_ROLLOUT_LINE_BYTES).contains(&bytes.len()) {
            return Ok(bytes);
        }
        break;
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "invalid rollout tail",
    ))
}

fn open_rollout_lock(path: &Path) -> Result<File, ClientError> {
    let lock_path = rollout_lock_path(path);
    if fs::symlink_metadata(&lock_path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(ClientError::Io(format!(
            "rollout lock cannot be a symbolic link: {}",
            lock_path.display()
        )));
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|error| ClientError::Io(format!("{}: {error}", lock_path.display())))?;
    set_owner_only_file(&lock_path)?;
    Ok(lock)
}

pub(crate) fn rollout_lock_path(path: &Path) -> PathBuf {
    path.with_extension("jsonl.lock")
}

pub(crate) fn rollout_path_for_workspace(
    paths: &RuntimePaths,
    workspace_root: &Path,
    thread_id: ThreadId,
) -> PathBuf {
    paths
        .state_dir
        .join("workspaces")
        .join(workspace_hash(workspace_root))
        .join("rollouts")
        .join(format!("{thread_id}.jsonl"))
}

pub(crate) fn rollout_projection_files(
    directory: &Path,
) -> Result<Vec<(ThreadId, PathBuf)>, ClientError> {
    let mut projections = Vec::new();
    for entry in fs::read_dir(directory)
        .map_err(|error| ClientError::Io(format!("{}: {error}", directory.display())))?
    {
        let entry =
            entry.map_err(|error| ClientError::Io(format!("{}: {error}", directory.display())))?;
        let file_type = entry
            .file_type()
            .map_err(|error| ClientError::Io(format!("{}: {error}", entry.path().display())))?;
        if !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(thread_id) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.parse::<ThreadId>().ok())
        else {
            continue;
        };
        projections.push((thread_id, path));
    }
    Ok(projections)
}

pub(crate) fn remove_rollout_projection(path: &Path) -> Result<(), ClientError> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(ClientError::Io(format!("{}: {error}", path.display())));
        }
    }
    if let Some(parent) = path.parent() {
        sync_runtime_directory(parent)?;
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn sync_runtime_directory(path: &Path) -> Result<(), ClientError> {
    File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| ClientError::Io(format!("{}: {error}", path.display())))
}

#[cfg(not(unix))]
pub(crate) fn sync_runtime_directory(_path: &Path) -> Result<(), ClientError> {
    Ok(())
}

pub(crate) fn normalize_rebind_source(path: &Path) -> Result<PathBuf, ClientError> {
    match path.canonicalize() {
        Ok(path) => return Ok(path),
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(ClientError::Io(format!("{}: {error}", path.display())));
        }
        Err(_) => {}
    }
    if !path.is_absolute() {
        return Err(ClientError::InvalidSession(format!(
            "nonexistent rebind source must be absolute: {}",
            path.display()
        )));
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                normalized.push(component.as_os_str());
            }
            std::path::Component::Normal(component) => normalized.push(component),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                return Err(ClientError::InvalidSession(format!(
                    "rebind source must not contain `..`: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(normalized)
}
