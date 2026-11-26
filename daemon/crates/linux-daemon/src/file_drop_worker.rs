use crate::config::expand_tilde;
use crate::ipc::IpcEvent;
use crate::notify;
use crate::sender::PrioritySender;
use crate::state::CommandError;
use bytes::BytesMut;
use core_protocol::{
    CHANNEL_FILE_DROP, FLAG_ABORT, FLAG_END, FLAG_START, FileDropStartMeta, FlowController, Frame,
    MAX_PAYLOAD_SIZE,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::fs::{self, File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tracing::{info, warn};

pub const FILE_DROP_STREAM_ID_MIN: u16 = 0x1001;
pub const FILE_DROP_STREAM_ID_MAX: u16 = 0x3FFE;
pub const MAX_FILE_DROP_BYTES: u64 = 512 * 1024 * 1024;
pub const FILE_DROP_PROGRESS_INTERVAL_BYTES: u64 = 262_144;

const MAX_TRANSFER_HISTORY: usize = 50;
const MAX_SANITIZED_FILENAME_CHARS: usize = 180;
const MAX_SANITIZED_FILENAME_BYTES: usize = 220;
const FILE_DROP_TX_CHANNEL_CAP: usize = 128;
const FILE_DROP_CMD_CHANNEL_CAP: usize = 64;
const DEFAULT_DOWNLOADS_DIR: &str = "~/Downloads/Controid";

static PART_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferInfo {
    pub id: String,
    pub direction: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub transferred: u64,
    pub state: String,
    pub path: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug)]
enum FileDropCmd {
    SetConnected {
        conn: Option<(PrioritySender, FlowController)>,
    },
    UpdateDownloadsDir {
        downloads_dir: String,
    },
    SendFile {
        path: String,
        reply: oneshot::Sender<Result<serde_json::Value, CommandError>>,
    },
    ListTransfers {
        reply: oneshot::Sender<Result<serde_json::Value, CommandError>>,
    },
}

#[derive(Debug)]
enum OutboundEvent {
    Progress {
        id: String,
        transferred: u64,
    },
    Completed {
        id: String,
        stream_id: u16,
        transferred: u64,
    },
    Failed {
        id: String,
        stream_id: u16,
        transferred: u64,
        error: String,
    },
}

#[derive(Clone)]
pub struct FileDropHandle {
    cmd_tx: mpsc::Sender<FileDropCmd>,
    file_drop_tx: mpsc::Sender<Frame>,
}

impl FileDropHandle {
    pub fn file_drop_tx(&self) -> mpsc::Sender<Frame> {
        self.file_drop_tx.clone()
    }

    pub async fn set_connected(&self, conn: Option<(PrioritySender, FlowController)>) {
        let _ = self.cmd_tx.send(FileDropCmd::SetConnected { conn }).await;
    }

    pub async fn update_downloads_dir(&self, downloads_dir: String) {
        let _ = self
            .cmd_tx
            .send(FileDropCmd::UpdateDownloadsDir { downloads_dir })
            .await;
    }

    pub async fn send_file(&self, path: String) -> Result<serde_json::Value, CommandError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(FileDropCmd::SendFile {
                path,
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return Err(CommandError::internal("file drop worker unavailable"));
        }
        reply_rx
            .await
            .unwrap_or_else(|_| Err(CommandError::internal("file drop worker dropped reply")))
    }

    pub async fn list_transfers(&self) -> Result<serde_json::Value, CommandError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(FileDropCmd::ListTransfers { reply: reply_tx })
            .await
            .is_err()
        {
            return Err(CommandError::internal("file drop worker unavailable"));
        }
        reply_rx
            .await
            .unwrap_or_else(|_| Err(CommandError::internal("file drop worker dropped reply")))
    }
}

/// Sanitizes an untrusted incoming filename to prevent path traversal, control
/// characters, oversized names, or empty segments.
pub fn sanitize_drop_filename(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let trimmed = base.trim();
    if trimmed.is_empty()
        || trimmed.chars().all(|c| {
            c == '.' || c == '\0' || c.is_control() || c.is_whitespace()
        })
    {
        return "archivo.bin".to_string();
    }

    let mut cleaned: String = trimmed
        .chars()
        .map(|c| if c == '\0' || c.is_control() { '_' } else { c })
        .collect();

    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", "_");
    }

    if cleaned.trim().is_empty()
        || cleaned == "."
        || cleaned == ".."
        || cleaned.chars().all(|c| c == '_' || c == '.' || c.is_whitespace())
    {
        return "archivo.bin".to_string();
    }

    truncate_preserving_extension(&cleaned, MAX_SANITIZED_FILENAME_CHARS, MAX_SANITIZED_FILENAME_BYTES)
}

fn take_within_limits(s: &str, max_chars: usize, max_bytes: usize) -> String {
    let mut out = String::new();
    for (chars, ch) in s.chars().enumerate() {
        if chars >= max_chars || out.len() + ch.len_utf8() > max_bytes {
            break;
        }
        out.push(ch);
    }
    out
}

fn truncate_preserving_extension(name: &str, max_chars: usize, max_bytes: usize) -> String {
    if name.chars().count() <= max_chars && name.len() <= max_bytes {
        return name.to_string();
    }

    if let Some((stem, ext)) = name.rsplit_once('.')
        && !stem.is_empty()
        && !ext.is_empty()
    {
        let ext_chars = ext.chars().count();
        let ext_bytes = ext.len();
        if ext_chars + 1 < max_chars && ext_bytes + 1 < max_bytes {
            let max_stem_chars = max_chars - 1 - ext_chars;
            let max_stem_bytes = max_bytes - 1 - ext_bytes;
            let trunc_stem = take_within_limits(stem, max_stem_chars, max_stem_bytes);
            let trunc_stem = trunc_stem.trim_end_matches('.');
            if !trunc_stem.is_empty() {
                return format!("{trunc_stem}.{ext}");
            }
        }
    }

    let truncated = take_within_limits(name, max_chars, max_bytes);
    if truncated.is_empty() {
        "archivo.bin".to_string()
    } else {
        truncated
    }
}

/// Chooses a non-colliding path in `dir`, treating both existing targets and
/// matching `.part` files as occupied and appending ` (1)`, ` (2)`, etc.
pub fn deduplicate_path(dir: &Path, filename: &str) -> PathBuf {
    let safe = sanitize_drop_filename(filename);
    let (stem, ext) = match safe.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s, Some(e)),
        _ => (safe.as_str(), None),
    };

    let has_collision = |candidate: &str| -> bool {
        let target = dir.join(candidate);
        let part_sibling = dir.join(format!("{candidate}.part"));
        target.symlink_metadata().is_ok() || part_sibling.symlink_metadata().is_ok()
    };

    if !has_collision(&safe) {
        return dir.join(safe);
    }

    let mut idx = 1usize;
    loop {
        let candidate = match ext {
            Some(e) => format!("{stem} ({idx}).{e}"),
            None => format!("{safe} ({idx})"),
        };
        if !has_collision(&candidate) {
            return dir.join(candidate);
        }
        idx += 1;
    }
}

/// Infers a common MIME type from a file's extension.
pub fn infer_mime_from_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("txt" | "log" | "md" | "rs" | "py" | "toml" | "yaml" | "yml") => "text/plain",
        Some("html" | "htm") => "text/html",
        Some("css") => "text/css",
        Some("csv") => "text/csv",
        Some("json") => "application/json",
        Some("xml") => "application/xml",
        Some("pdf") => "application/pdf",
        Some("zip") => "application/zip",
        Some("gz" | "gzip") => "application/gzip",
        Some("tar") => "application/x-tar",
        Some("7z") => "application/x-7z-compressed",
        Some("apk") => "application/vnd.android.package-archive",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("bmp") => "image/bmp",
        Some("heic" | "heif") => "image/heic",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("ogg" | "oga") => "audio/ogg",
        Some("flac") => "audio/flac",
        Some("m4a" | "aac") => "audio/mp4",
        Some("mp4" | "m4v") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mkv") => "video/x-matroska",
        Some("mov") => "video/quicktime",
        Some("avi") => "video/x-msvideo",
        _ => "application/octet-stream",
    }
}

fn resolve_downloads_dir(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        expand_tilde(DEFAULT_DOWNLOADS_DIR)
    } else {
        expand_tilde(trimmed)
    }
}

fn format_size_human(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

struct InboundTransfer {
    id: String,
    safe_name: String,
    mime: String,
    size: u64,
    written: u64,
    last_progress_bytes: u64,
    expected_seq: u32,
    dir: PathBuf,
    part_path: PathBuf,
    writer: BufWriter<File>,
}

struct ActiveOutbound {
    id: String,
    cancel_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

pub struct FileDropWorker {
    downloads_dir: String,
    events_tx: broadcast::Sender<IpcEvent>,
    session_dbus: Option<zbus::Connection>,
    connection: Option<(PrioritySender, FlowController)>,
    inbound_streams: HashMap<u16, InboundTransfer>,
    active_outbound: HashMap<u16, ActiveOutbound>,
    history: VecDeque<FileTransferInfo>,
    next_tx_seq: u64,
    next_stream_id: u16,
    outbound_ev_tx: mpsc::UnboundedSender<OutboundEvent>,
    outbound_ev_rx: Option<mpsc::UnboundedReceiver<OutboundEvent>>,
}

impl Drop for FileDropWorker {
    fn drop(&mut self) {
        for (_, transfer) in self.inbound_streams.drain() {
            drop(transfer.writer);
            let _ = std::fs::remove_file(&transfer.part_path);
        }
        for (_, outbound) in self.active_outbound.drain() {
            let _ = outbound.cancel_tx.send(true);
            outbound.task.abort();
        }
    }
}

impl FileDropWorker {
    pub fn new(
        downloads_dir: String,
        events_tx: broadcast::Sender<IpcEvent>,
        session_dbus: Option<zbus::Connection>,
    ) -> Self {
        let (outbound_ev_tx, outbound_ev_rx) = mpsc::unbounded_channel();
        Self {
            downloads_dir,
            events_tx,
            session_dbus,
            connection: None,
            inbound_streams: HashMap::new(),
            active_outbound: HashMap::new(),
            history: VecDeque::with_capacity(MAX_TRANSFER_HISTORY),
            next_tx_seq: 1,
            next_stream_id: FILE_DROP_STREAM_ID_MIN,
            outbound_ev_tx,
            outbound_ev_rx: Some(outbound_ev_rx),
        }
    }

    async fn run(
        mut self,
        mut cmd_rx: mpsc::Receiver<FileDropCmd>,
        mut frame_rx: mpsc::Receiver<Frame>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let mut outbound_ev_rx = self
            .outbound_ev_rx
            .take()
            .expect("outbound_ev_rx initialized in FileDropWorker::new");

        loop {
            tokio::select! {
                biased;

                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }

                maybe_cmd = cmd_rx.recv() => match maybe_cmd {
                    Some(cmd) => self.handle_cmd(cmd).await,
                    None => break,
                },

                maybe_frame = frame_rx.recv() => match maybe_frame {
                    Some(frame) => self.handle_inbound_frame(frame).await,
                    None => break,
                },

                maybe_out = outbound_ev_rx.recv() => match maybe_out {
                    Some(ev) => self.handle_outbound_event(ev),
                    None => break,
                },
            }
        }

        self.cleanup_on_disconnect().await;
    }

    fn allocate_transfer_id(&mut self) -> String {
        let id = format!("tx-{}", self.next_tx_seq);
        self.next_tx_seq = self.next_tx_seq.saturating_add(1);
        id
    }

    fn allocate_stream_id(&mut self) -> Option<u16> {
        let span = (FILE_DROP_STREAM_ID_MAX - FILE_DROP_STREAM_ID_MIN) as usize + 1;
        for _ in 0..span {
            let candidate = self.next_stream_id;
            self.next_stream_id = if self.next_stream_id >= FILE_DROP_STREAM_ID_MAX {
                FILE_DROP_STREAM_ID_MIN
            } else {
                self.next_stream_id + 1
            };
            if !self.active_outbound.contains_key(&candidate) {
                return Some(candidate);
            }
        }
        None
    }

    fn record_transfer(&mut self, info: FileTransferInfo) {
        self.history.push_front(info);
        while self.history.len() > MAX_TRANSFER_HISTORY {
            if let Some(evict_idx) = self
                .history
                .iter()
                .rposition(|item| item.state != "transferring")
            {
                self.history.remove(evict_idx);
            } else {
                self.history.pop_back();
            }
        }
    }

    fn update_history_entry<F>(&mut self, id: &str, f: F) -> Option<FileTransferInfo>
    where
        F: FnOnce(&mut FileTransferInfo),
    {
        let entry = self.history.iter_mut().find(|item| item.id == id)?;
        f(entry);
        Some(entry.clone())
    }

    fn emit_progress(&self, info: &FileTransferInfo) {
        if let Ok(data) = serde_json::to_value(info) {
            let _ = self.events_tx.send(IpcEvent {
                event: "file.transfer_progress".to_string(),
                data,
            });
        }
    }

    fn emit_abort(&self, stream_id: u16) {
        if let Some((sender, _)) = &self.connection {
            let _ = sender.try_send_high(Frame::new(
                CHANNEL_FILE_DROP,
                stream_id,
                FLAG_ABORT,
                0,
                BytesMut::new(),
            ));
        }
    }

    async fn cleanup_on_disconnect(&mut self) {
        let inbound_keys: Vec<u16> = self.inbound_streams.keys().copied().collect();
        for sid in inbound_keys {
            self.fail_inbound_stream(sid, "failed", "disconnected", false)
                .await;
        }

        let outbound_keys: Vec<u16> = self.active_outbound.keys().copied().collect();
        for sid in outbound_keys {
            if let Some(active) = self.active_outbound.remove(&sid) {
                let _ = active.cancel_tx.send(true);
                active.task.abort();
                if let Some(updated) = self.update_history_entry(&active.id, |entry| {
                    if entry.state == "transferring" {
                        entry.state = "failed".to_string();
                        entry.error = Some("disconnected".to_string());
                    }
                }) {
                    self.emit_progress(&updated);
                }
            }
        }
    }

    async fn handle_cmd(&mut self, cmd: FileDropCmd) {
        match cmd {
            FileDropCmd::SetConnected { conn } => {
                self.cleanup_on_disconnect().await;
                self.connection = conn;
            }
            FileDropCmd::UpdateDownloadsDir { downloads_dir } => {
                let trimmed = downloads_dir.trim();
                self.downloads_dir = if trimmed.is_empty() {
                    DEFAULT_DOWNLOADS_DIR.to_string()
                } else {
                    trimmed.to_string()
                };
            }
            FileDropCmd::SendFile { path, reply } => {
                let res = self.handle_send_file(path).await;
                let _ = reply.send(res);
            }
            FileDropCmd::ListTransfers { reply } => {
                let list: Vec<FileTransferInfo> = self.history.iter().cloned().collect();
                let _ = reply.send(Ok(json!({ "transfers": list })));
            }
        }
    }

    fn handle_outbound_event(&mut self, ev: OutboundEvent) {
        match ev {
            OutboundEvent::Progress { id, transferred } => {
                if let Some(updated) = self.update_history_entry(&id, |entry| {
                    if entry.state == "transferring" {
                        entry.transferred = transferred;
                    }
                }) {
                    self.emit_progress(&updated);
                }
            }
            OutboundEvent::Completed {
                id,
                stream_id,
                transferred,
            } => {
                self.active_outbound.remove(&stream_id);
                if let Some(updated) = self.update_history_entry(&id, |entry| {
                    entry.transferred = transferred;
                    entry.state = "completed".to_string();
                    entry.error = None;
                }) {
                    self.emit_progress(&updated);
                }
            }
            OutboundEvent::Failed {
                id,
                stream_id,
                transferred,
                error,
            } => {
                self.active_outbound.remove(&stream_id);
                if let Some(updated) = self.update_history_entry(&id, |entry| {
                    if entry.state == "transferring" {
                        entry.transferred = transferred;
                        entry.state = "failed".to_string();
                        entry.error = Some(error);
                    }
                }) {
                    self.emit_progress(&updated);
                }
            }
        }
    }

    async fn handle_send_file(&mut self, path_str: String) -> Result<serde_json::Value, CommandError> {
        if path_str.trim().is_empty() {
            return Err(CommandError::invalid_params("params.path must be a non-empty string"));
        }

        let resolved = expand_tilde(&path_str);
        let meta = fs::metadata(&resolved).await.map_err(|err| {
            CommandError::invalid_params(format!(
                "cannot access file '{}': {err}",
                resolved.display()
            ))
        })?;
        if !meta.is_file() {
            return Err(CommandError::invalid_params(format!(
                "'{}' is not a regular file",
                resolved.display()
            )));
        }

        let size = meta.len();
        if size > MAX_FILE_DROP_BYTES {
            return Err(CommandError::invalid_params(format!(
                "file size {size} bytes exceeds 512 MiB limit ({MAX_FILE_DROP_BYTES} bytes)"
            )));
        }

        let file = File::open(&resolved).await.map_err(|err| {
            CommandError::invalid_params(format!(
                "failed to open '{}': {err}",
                resolved.display()
            ))
        })?;

        let raw_name = resolved
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("archivo.bin");
        let safe_name = sanitize_drop_filename(raw_name);
        let mime = infer_mime_from_path(&resolved).to_string();

        let Some((sender, outbound_flow)) = self.connection.clone() else {
            return Err(CommandError::not_connected());
        };

        let Some(stream_id) = self.allocate_stream_id() else {
            return Err(CommandError::new(
                5003,
                "no file drop stream IDs available",
            ));
        };

        let transfer_id = self.allocate_transfer_id();
        let display_path = resolved.to_string_lossy().into_owned();
        let info = FileTransferInfo {
            id: transfer_id.clone(),
            direction: "outbound".to_string(),
            name: safe_name.clone(),
            mime: mime.clone(),
            size,
            transferred: 0,
            state: "transferring".to_string(),
            path: Some(display_path),
            error: None,
        };
        self.record_transfer(info.clone());
        self.emit_progress(&info);

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let out_tx = self.outbound_ev_tx.clone();
        let task_id = transfer_id.clone();
        let task_name = safe_name.clone();
        let task_mime = mime;

        let task = tokio::spawn(async move {
            let mut transferred = 0u64;
            match send_outbound_file_stream(
                stream_id,
                file,
                task_name,
                task_mime,
                size,
                &sender,
                &outbound_flow,
                cancel_rx,
                &out_tx,
                &task_id,
                &mut transferred,
            )
            .await
            {
                Ok(()) => {
                    let _ = out_tx.send(OutboundEvent::Completed {
                        id: task_id,
                        stream_id,
                        transferred,
                    });
                }
                Err(err) => {
                    warn!(stream_id, id = %task_id, error = %err, "outbound file drop transfer failed");
                    let _ = out_tx.send(OutboundEvent::Failed {
                        id: task_id,
                        stream_id,
                        transferred,
                        error: err,
                    });
                }
            }
        });

        self.active_outbound.insert(
            stream_id,
            ActiveOutbound {
                id: transfer_id.clone(),
                cancel_tx,
                task,
            },
        );

        Ok(json!({
            "transfer_id": transfer_id,
            "name": safe_name,
            "size": size,
        }))
    }

    pub async fn handle_inbound_frame(&mut self, frame: Frame) {
        if frame.channel_id != CHANNEL_FILE_DROP || frame.stream_id == 0 {
            return;
        }
        let stream_id = frame.stream_id;

        if (frame.flags & FLAG_ABORT) != 0 {
            self.fail_inbound_stream(stream_id, "aborted", "aborted by peer", false)
                .await;
            return;
        }

        if (frame.flags & FLAG_START) != 0 {
            if self.inbound_streams.contains_key(&stream_id) {
                self.fail_inbound_stream(
                    stream_id,
                    "aborted",
                    "stream restarted",
                    false,
                )
                .await;
            }

            if frame.sequence_number != 0 {
                warn!(
                    stream_id,
                    seq = frame.sequence_number,
                    "inbound file drop FLAG_START with non-zero sequence"
                );
                self.emit_abort(stream_id);
                return;
            }

            let meta = match FileDropStartMeta::decode(&frame.payload) {
                Ok(m) => m,
                Err(err) => {
                    warn!(stream_id, error = %err, "invalid FileDropStartMeta; aborting");
                    self.emit_abort(stream_id);
                    return;
                }
            };

            let safe_name = sanitize_drop_filename(&meta.name);
            if meta.size > MAX_FILE_DROP_BYTES {
                let err_msg = format!(
                    "file size {} exceeds max {} bytes",
                    meta.size, MAX_FILE_DROP_BYTES
                );
                warn!(stream_id, size = meta.size, "rejecting oversized inbound file drop");
                self.record_immediate_inbound_failure(
                    &safe_name,
                    &meta.mime,
                    meta.size,
                    0,
                    err_msg,
                );
                self.emit_abort(stream_id);
                return;
            }

            let initial_len = meta.initial_data.len() as u64;
            if initial_len > meta.size {
                let err_msg = format!(
                    "initial payload {initial_len} exceeds declared size {}",
                    meta.size
                );
                warn!(stream_id, initial_len, size = meta.size, "invalid inbound file drop initial chunk");
                self.record_immediate_inbound_failure(
                    &safe_name,
                    &meta.mime,
                    meta.size,
                    0,
                    err_msg,
                );
                self.emit_abort(stream_id);
                return;
            }

            let dir = resolve_downloads_dir(&self.downloads_dir);
            if let Err(err) = fs::create_dir_all(&dir).await {
                let err_msg = format!("failed to create downloads dir {}: {err}", dir.display());
                warn!(stream_id, error = %err_msg);
                self.record_immediate_inbound_failure(
                    &safe_name,
                    &meta.mime,
                    meta.size,
                    0,
                    err_msg,
                );
                self.emit_abort(stream_id);
                return;
            }

            let transfer_id = self.allocate_transfer_id();
            let final_path = deduplicate_path(&dir, &safe_name);
            let final_name = final_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&safe_name)
                .to_string();

            let (part_path, file) = match create_unique_part_file(&dir, &transfer_id).await {
                Ok(pair) => pair,
                Err(err) => {
                    let err_msg = format!("failed to create temp .part file: {err}");
                    warn!(stream_id, error = %err_msg);
                    self.record_immediate_inbound_failure_with_id(
                        transfer_id,
                        &final_name,
                        &meta.mime,
                        meta.size,
                        0,
                        err_msg,
                    );
                    self.emit_abort(stream_id);
                    return;
                }
            };

            let mut writer = BufWriter::with_capacity(64 * 1024, file);
            if !meta.initial_data.is_empty()
                && let Err(err) = writer.write_all(&meta.initial_data).await
            {
                let err_msg = format!("failed writing initial file drop chunk: {err}");
                warn!(stream_id, error = %err_msg);
                drop(writer);
                let _ = fs::remove_file(&part_path).await;
                self.record_immediate_inbound_failure_with_id(
                    transfer_id,
                    &final_name,
                    &meta.mime,
                    meta.size,
                    0,
                    err_msg,
                );
                self.emit_abort(stream_id);
                return;
            }

            let info = FileTransferInfo {
                id: transfer_id.clone(),
                direction: "inbound".to_string(),
                name: final_name,
                mime: meta.mime.clone(),
                size: meta.size,
                transferred: initial_len,
                state: "transferring".to_string(),
                path: Some(final_path.to_string_lossy().into_owned()),
                error: None,
            };
            self.record_transfer(info.clone());

            let transfer = InboundTransfer {
                id: transfer_id,
                safe_name,
                mime: meta.mime,
                size: meta.size,
                written: initial_len,
                last_progress_bytes: initial_len,
                expected_seq: 1,
                dir,
                part_path,
                writer,
            };

            if (frame.flags & FLAG_END) != 0 {
                self.emit_progress(&info);
                self.finalize_inbound_transfer(stream_id, transfer).await;
            } else {
                self.emit_progress(&info);
                self.inbound_streams.insert(stream_id, transfer);
            }
            return;
        }

        let Some(mut transfer) = self.inbound_streams.remove(&stream_id) else {
            return;
        };

        if frame.sequence_number != transfer.expected_seq {
            let err_msg = format!(
                "sequence mismatch (expected {}, got {})",
                transfer.expected_seq, frame.sequence_number
            );
            warn!(stream_id, error = %err_msg, "inbound file drop sequence mismatch");
            self.cleanup_failed_transfer(stream_id, transfer, "failed", err_msg, true)
                .await;
            return;
        }

        let Some(new_written) = transfer.written.checked_add(frame.payload.len() as u64) else {
            self.cleanup_failed_transfer(
                stream_id,
                transfer,
                "failed",
                "file size arithmetic overflow".to_string(),
                true,
            )
            .await;
            return;
        };

        if new_written > transfer.size || new_written > MAX_FILE_DROP_BYTES {
            let err_msg = format!(
                "received bytes {new_written} exceed declared size {} / cap {}",
                transfer.size, MAX_FILE_DROP_BYTES
            );
            warn!(stream_id, error = %err_msg, "aborting oversized inbound file drop");
            self.cleanup_failed_transfer(stream_id, transfer, "failed", err_msg, true)
                .await;
            return;
        }

        if !frame.payload.is_empty()
            && let Err(err) = transfer.writer.write_all(&frame.payload).await
        {
            let err_msg = format!("file write failed: {err}");
            warn!(stream_id, error = %err_msg);
            self.cleanup_failed_transfer(stream_id, transfer, "failed", err_msg, true)
                .await;
            return;
        }

        transfer.written = new_written;
        transfer.expected_seq = transfer.expected_seq.saturating_add(1);

        if (frame.flags & FLAG_END) != 0 {
            self.finalize_inbound_transfer(stream_id, transfer).await;
            return;
        }

        let should_emit = transfer
            .written
            .saturating_sub(transfer.last_progress_bytes)
            >= FILE_DROP_PROGRESS_INTERVAL_BYTES;
        if should_emit {
            transfer.last_progress_bytes = transfer.written;
        }

        let id = transfer.id.clone();
        self.inbound_streams.insert(stream_id, transfer);
        if let Some(updated) = self.update_history_entry(&id, |entry| {
            entry.transferred = new_written;
        }) && should_emit
        {
            self.emit_progress(&updated);
        }
    }

    async fn finalize_inbound_transfer(&mut self, stream_id: u16, mut transfer: InboundTransfer) {
        if transfer.written != transfer.size {
            let err_msg = format!(
                "EOF size mismatch: wrote {} bytes, expected {}",
                transfer.written, transfer.size
            );
            warn!(stream_id, error = %err_msg);
            self.cleanup_failed_transfer(stream_id, transfer, "failed", err_msg, true)
                .await;
            return;
        }

        if let Err(err) = transfer.writer.flush().await {
            let err_msg = format!("failed to flush file: {err}");
            warn!(stream_id, error = %err_msg);
            self.cleanup_failed_transfer(stream_id, transfer, "failed", err_msg, true)
                .await;
            return;
        }
        if let Err(err) = transfer.writer.get_ref().sync_all().await {
            let err_msg = format!("failed to sync file: {err}");
            warn!(stream_id, error = %err_msg);
            self.cleanup_failed_transfer(stream_id, transfer, "failed", err_msg, true)
                .await;
            return;
        }

        let id = transfer.id.clone();
        let part_path = transfer.part_path.clone();
        let dir = transfer.dir.clone();
        let safe_name = transfer.safe_name.clone();
        let mime = transfer.mime.clone();
        let size = transfer.size;
        drop(transfer.writer);

        let final_path = deduplicate_path(&dir, &safe_name);
        if let Err(err) = fs::rename(&part_path, &final_path).await {
            let _ = fs::remove_file(&part_path).await;
            let err_msg = format!("failed to commit file to {}: {err}", final_path.display());
            warn!(stream_id, error = %err_msg);
            if let Some(updated) = self.update_history_entry(&id, |entry| {
                entry.state = "failed".to_string();
                entry.error = Some(err_msg);
            }) {
                self.emit_progress(&updated);
            }
            self.emit_abort(stream_id);
            return;
        }

        let final_name = final_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&safe_name)
            .to_string();
        let final_path_str = final_path.to_string_lossy().into_owned();

        info!(
            id = %id,
            name = %final_name,
            size,
            path = %final_path_str,
            "received file drop from Android"
        );

        if let Some(updated) = self.update_history_entry(&id, |entry| {
            entry.name = final_name.clone();
            entry.transferred = size;
            entry.state = "completed".to_string();
            entry.path = Some(final_path_str.clone());
            entry.error = None;
        }) {
            self.emit_progress(&updated);
        }

        let _ = self.events_tx.send(IpcEvent {
            event: "file.received".to_string(),
            data: json!({
                "id": id,
                "name": final_name,
                "mime": mime,
                "size": size,
                "path": final_path_str,
            }),
        });

        if let Some(conn) = self.session_dbus.clone() {
            let summary = "Archivo recibido";
            let body = format!(
                "{final_name} ({}) guardado en {}",
                format_size_human(size),
                final_path_str
            );
            tokio::spawn(async move {
                let _ = notify::notify_mirror(&conn, "Controid", 0, summary, &body, &[], 1).await;
            });
        }
    }

    async fn fail_inbound_stream(
        &mut self,
        stream_id: u16,
        state: &str,
        reason: &str,
        notify_peer: bool,
    ) {
        if let Some(transfer) = self.inbound_streams.remove(&stream_id) {
            self.cleanup_failed_transfer(
                stream_id,
                transfer,
                state,
                reason.to_string(),
                notify_peer,
            )
            .await;
        }
    }

    async fn cleanup_failed_transfer(
        &mut self,
        stream_id: u16,
        transfer: InboundTransfer,
        state: &str,
        reason: String,
        notify_peer: bool,
    ) {
        let id = transfer.id.clone();
        let written = transfer.written;
        let part_path = transfer.part_path;
        drop(transfer.writer);
        let _ = fs::remove_file(&part_path).await;

        if let Some(updated) = self.update_history_entry(&id, |entry| {
            entry.transferred = written;
            entry.state = state.to_string();
            entry.error = Some(reason);
        }) {
            self.emit_progress(&updated);
        }

        if notify_peer {
            self.emit_abort(stream_id);
        }
    }

    fn record_immediate_inbound_failure(
        &mut self,
        name: &str,
        mime: &str,
        size: u64,
        transferred: u64,
        error: String,
    ) {
        let id = self.allocate_transfer_id();
        self.record_immediate_inbound_failure_with_id(id, name, mime, size, transferred, error);
    }

    fn record_immediate_inbound_failure_with_id(
        &mut self,
        id: String,
        name: &str,
        mime: &str,
        size: u64,
        transferred: u64,
        error: String,
    ) {
        let info = FileTransferInfo {
            id,
            direction: "inbound".to_string(),
            name: name.to_string(),
            mime: mime.to_string(),
            size,
            transferred,
            state: "failed".to_string(),
            path: None,
            error: Some(error),
        };
        self.record_transfer(info.clone());
        self.emit_progress(&info);
    }
}

async fn create_unique_part_file(dir: &Path, transfer_id: &str) -> std::io::Result<(PathBuf, File)> {
    for _ in 0..8 {
        let seq = PART_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(".controid-{transfer_id}-{seq}.part"));
        match OpenOptions::new().write(true).create_new(true).open(&path).await {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate unique .part file",
    ))
}

async fn acquire_credit_or_cancel(
    flow: &FlowController,
    cancel_rx: &mut watch::Receiver<bool>,
) -> bool {
    if *cancel_rx.borrow() {
        return false;
    }
    tokio::select! {
        biased;
        changed = cancel_rx.changed() => {
            let _ = changed;
            false
        }
        acquired = flow.acquire_credit() => acquired,
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_outbound_file_stream(
    stream_id: u16,
    mut file: File,
    name: String,
    mime: String,
    size: u64,
    sender: &PrioritySender,
    outbound_flow: &FlowController,
    mut cancel_rx: watch::Receiver<bool>,
    out_tx: &mpsc::UnboundedSender<OutboundEvent>,
    transfer_id: &str,
    transferred: &mut u64,
) -> Result<(), String> {
    let header_probe = FileDropStartMeta {
        name: name.clone(),
        mime: mime.clone(),
        size,
        initial_data: BytesMut::new(),
    }
    .encode_into()
    .map_err(|err| format!("failed to encode FileDropStartMeta header: {err}"))?;

    let first_cap = MAX_PAYLOAD_SIZE.saturating_sub(header_probe.len());
    let first_len = (size as usize).min(first_cap);
    let mut first_buf = vec![0u8; first_len];
    if first_len > 0 {
        file.read_exact(&mut first_buf)
            .await
            .map_err(|err| format!("failed reading initial chunk: {err}"))?;
    }

    let is_single = (first_len as u64) >= size;
    let frame0_payload = FileDropStartMeta {
        name,
        mime,
        size,
        initial_data: BytesMut::from(&first_buf[..]),
    }
    .encode_into()
    .map_err(|err| format!("failed to encode FileDropStartMeta: {err}"))?;

    let flags0 = if is_single {
        FLAG_START | FLAG_END
    } else {
        FLAG_START
    };

    if !acquire_credit_or_cancel(outbound_flow, &mut cancel_rx).await {
        return Err("connection closed before starting file drop".to_string());
    }

    if sender
        .send_low(Frame::new(
            CHANNEL_FILE_DROP,
            stream_id,
            flags0,
            0,
            frame0_payload,
        ))
        .await
        .is_err()
    {
        return Err("connection closed while sending file start".to_string());
    }

    *transferred = first_len as u64;
    let mut last_reported = *transferred;
    let mut chunk_buf = vec![0u8; MAX_PAYLOAD_SIZE];
    let mut seq = 1u32;

    while *transferred < size {
        tokio::task::yield_now().await;

        let to_read = (size - *transferred).min(MAX_PAYLOAD_SIZE as u64) as usize;
        let slice = &mut chunk_buf[..to_read];
        if let Err(err) = file.read_exact(slice).await {
            let _ = sender.try_send_high(Frame::new(
                CHANNEL_FILE_DROP,
                stream_id,
                FLAG_ABORT,
                0,
                BytesMut::new(),
            ));
            return Err(format!("failed reading file chunk: {err}"));
        }

        if !acquire_credit_or_cancel(outbound_flow, &mut cancel_rx).await {
            let _ = sender.try_send_high(Frame::new(
                CHANNEL_FILE_DROP,
                stream_id,
                FLAG_ABORT,
                0,
                BytesMut::new(),
            ));
            return Err("connection closed mid-transfer".to_string());
        }

        let next_transferred = *transferred + to_read as u64;
        let flags = if next_transferred >= size { FLAG_END } else { 0 };
        if sender
            .send_low(Frame::new(
                CHANNEL_FILE_DROP,
                stream_id,
                flags,
                seq,
                &slice[..],
            ))
            .await
            .is_err()
        {
            return Err("connection closed mid-transfer".to_string());
        }

        *transferred = next_transferred;
        if *transferred < size
            && transferred.saturating_sub(last_reported) >= FILE_DROP_PROGRESS_INTERVAL_BYTES
        {
            last_reported = *transferred;
            let _ = out_tx.send(OutboundEvent::Progress {
                id: transfer_id.to_string(),
                transferred: *transferred,
            });
        }

        seq = seq
            .checked_add(1)
            .ok_or_else(|| "file drop sequence overflow".to_string())?;
    }

    Ok(())
}

pub fn spawn_file_drop_worker(
    initial_downloads_dir: String,
    events_tx: broadcast::Sender<IpcEvent>,
    session_dbus: Option<zbus::Connection>,
    shutdown: watch::Receiver<bool>,
) -> (FileDropHandle, JoinHandle<()>) {
    let (cmd_tx, cmd_rx) = mpsc::channel(FILE_DROP_CMD_CHANNEL_CAP);
    let (file_drop_tx, frame_rx) = mpsc::channel(FILE_DROP_TX_CHANNEL_CAP);
    let worker = FileDropWorker::new(initial_downloads_dir, events_tx, session_dbus);
    let task = tokio::spawn(worker.run(cmd_rx, frame_rx, shutdown));
    (
        FileDropHandle {
            cmd_tx,
            file_drop_tx,
        },
        task,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn temp_test_dir(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("controid-filedrop-{label}-{unique}"))
    }

    #[test]
    fn sanitize_drop_filename_strips_paths_controls_and_preserves_utf8_extension() {
        assert_eq!(sanitize_drop_filename("../../etc/passwd"), "passwd");
        assert_eq!(
            sanitize_drop_filename(r"C:\Users\demo\Documents\report.pdf"),
            "report.pdf"
        );
        assert_eq!(sanitize_drop_filename(""), "archivo.bin");
        assert_eq!(sanitize_drop_filename("   "), "archivo.bin");
        assert_eq!(sanitize_drop_filename("."), "archivo.bin");
        assert_eq!(sanitize_drop_filename(".."), "archivo.bin");
        assert_eq!(sanitize_drop_filename("..."), "archivo.bin");
        assert_eq!(sanitize_drop_filename("\0\x1b\n"), "archivo.bin");
        assert_eq!(sanitize_drop_filename("foo/bar/"), "archivo.bin");
        assert_eq!(sanitize_drop_filename("a..b\0c\x07.txt"), "a_b_c_.txt");

        let long_stem = "é".repeat(210);
        let long_name = format!("{long_stem}.pdf");
        let sanitized = sanitize_drop_filename(&long_name);
        assert!(sanitized.ends_with(".pdf"));
        assert!(sanitized.chars().count() <= 180);
        assert!(std::str::from_utf8(sanitized.as_bytes()).is_ok());

        let emoji_stem = "🚀".repeat(200);
        let emoji_name = format!("{emoji_stem}.png");
        let sanitized_emoji = sanitize_drop_filename(&emoji_name);
        assert!(sanitized_emoji.ends_with(".png"));
        assert!(sanitized_emoji.chars().count() <= 180);
        assert!(sanitized_emoji.len() <= MAX_SANITIZED_FILENAME_BYTES);
    }

    #[test]
    fn deduplicate_path_handles_existing_files_and_part_siblings() {
        let dir = temp_test_dir("dedup");
        std::fs::create_dir_all(&dir).unwrap();

        assert_eq!(deduplicate_path(&dir, "doc.pdf"), dir.join("doc.pdf"));

        std::fs::write(dir.join("doc.pdf"), b"v0").unwrap();
        assert_eq!(deduplicate_path(&dir, "doc.pdf"), dir.join("doc (1).pdf"));

        std::fs::write(dir.join("doc (1).pdf.part"), b"in-flight").unwrap();
        assert_eq!(deduplicate_path(&dir, "doc.pdf"), dir.join("doc (2).pdf"));

        std::fs::write(dir.join("README"), b"0").unwrap();
        assert_eq!(deduplicate_path(&dir, "README"), dir.join("README (1)"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn inbound_multiframe_receive_commits_atomically_and_emits_events() {
        let dir = temp_test_dir("inbound-ok");
        let (events_tx, mut events_rx) = broadcast::channel(32);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let (handle, task) = spawn_file_drop_worker(
            dir.to_string_lossy().into_owned(),
            events_tx,
            None,
            shutdown_rx,
        );
        let (sender, _high_rx, _low_rx) = PrioritySender::channel(16, 16);
        let flow = FlowController::new(64);
        handle.set_connected(Some((sender, flow))).await;

        let mut payload = vec![0u8; 300_000];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let total = payload.len() as u64;

        let start_meta = FileDropStartMeta {
            name: "../../secret/photo.png".to_string(),
            mime: "image/png".to_string(),
            size: total,
            initial_data: BytesMut::from(&payload[..10_000]),
        }
        .encode_into()
        .unwrap();

        let tx = handle.file_drop_tx();
        tx.send(Frame::new(
            CHANNEL_FILE_DROP,
            0x1001,
            FLAG_START,
            0,
            start_meta,
        ))
        .await
        .unwrap();

        let ev0 = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev0.event, "file.transfer_progress");
        assert_eq!(ev0.data["direction"], "inbound");
        assert_eq!(ev0.data["name"], "photo.png");
        assert_eq!(ev0.data["state"], "transferring");
        assert_eq!(ev0.data["transferred"], 10_000);

        let mut offset = 10_000usize;
        let mut seq = 1u32;
        while offset < payload.len() {
            let end = (offset + MAX_PAYLOAD_SIZE).min(payload.len());
            let flags = if end == payload.len() { FLAG_END } else { 0 };
            tx.send(Frame::new(
                CHANNEL_FILE_DROP,
                0x1001,
                flags,
                seq,
                &payload[offset..end],
            ))
            .await
            .unwrap();
            offset = end;
            seq += 1;
        }

        let mut saw_progress_mid = false;
        let mut saw_completed = false;
        let mut saw_received = false;
        while !saw_completed || !saw_received {
            let ev = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
                .await
                .unwrap()
                .unwrap();
            if ev.event == "file.transfer_progress" {
                if ev.data["state"] == "transferring"
                    && ev.data["transferred"].as_u64().unwrap() > 10_000
                {
                    saw_progress_mid = true;
                } else if ev.data["state"] == "completed" {
                    saw_completed = true;
                    assert_eq!(ev.data["transferred"], total);
                    assert_eq!(ev.data["size"], total);
                }
            } else if ev.event == "file.received" {
                saw_received = true;
                assert_eq!(ev.data["name"], "photo.png");
                assert_eq!(ev.data["mime"], "image/png");
                assert_eq!(ev.data["size"], total);
                assert_eq!(
                    ev.data["path"].as_str().unwrap(),
                    dir.join("photo.png").to_string_lossy()
                );
            }
        }
        assert!(saw_progress_mid);

        let saved_bytes = std::fs::read(dir.join("photo.png")).unwrap();
        assert_eq!(saved_bytes, payload);

        let part_files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
            .collect();
        assert!(part_files.is_empty(), "expected no leftover .part files");

        let transfers_val = handle.list_transfers().await.unwrap();
        let list = transfers_val["transfers"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["state"], "completed");
        assert_eq!(list[0]["transferred"], total);

        let _ = shutdown_tx.send(true);
        task.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn inbound_flag_abort_removes_part_file_and_marks_aborted() {
        let dir = temp_test_dir("inbound-abort");
        let (events_tx, mut events_rx) = broadcast::channel(16);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let (handle, task) = spawn_file_drop_worker(
            dir.to_string_lossy().into_owned(),
            events_tx,
            None,
            shutdown_rx,
        );
        let (sender, _high_rx, _low_rx) = PrioritySender::channel(16, 16);
        handle
            .set_connected(Some((sender, FlowController::new(64))))
            .await;

        let start_meta = FileDropStartMeta {
            name: "aborted.bin".to_string(),
            mime: "application/octet-stream".to_string(),
            size: 1024,
            initial_data: BytesMut::from(&b"partial"[..]),
        }
        .encode_into()
        .unwrap();

        let tx = handle.file_drop_tx();
        tx.send(Frame::new(
            CHANNEL_FILE_DROP,
            0x1002,
            FLAG_START,
            0,
            start_meta,
        ))
        .await
        .unwrap();

        let ev0 = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev0.data["state"], "transferring");

        let part_count = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
            .count();
        assert_eq!(part_count, 1);

        tx.send(Frame::new(
            CHANNEL_FILE_DROP,
            0x1002,
            FLAG_ABORT,
            0,
            BytesMut::new(),
        ))
        .await
        .unwrap();

        let ev1 = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev1.event, "file.transfer_progress");
        assert_eq!(ev1.data["state"], "aborted");

        assert!(!dir.join("aborted.bin").exists());
        let remaining_parts = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
            .count();
        assert_eq!(remaining_parts, 0);

        let _ = shutdown_tx.send(true);
        task.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn outbound_send_file_chunks_with_flow_credits_and_meta_roundtrip() {
        let dir = temp_test_dir("outbound");
        std::fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("sample.jpg");
        let payload = vec![0x4Au8; 40 * 1024];
        std::fs::write(&src_path, &payload).unwrap();

        let (events_tx, mut events_rx) = broadcast::channel(32);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (handle, task) = spawn_file_drop_worker(
            dir.to_string_lossy().into_owned(),
            events_tx,
            None,
            shutdown_rx,
        );

        // Rejects when not connected
        let err = handle
            .send_file(src_path.to_string_lossy().into_owned())
            .await
            .unwrap_err();
        assert_eq!(err.code, 5001);

        let (sender, _high_rx, mut low_rx) = PrioritySender::channel(16, 16);
        let flow = FlowController::new(2);
        let flow_grant = flow.clone();
        handle.set_connected(Some((sender, flow))).await;

        let res = handle
            .send_file(src_path.to_string_lossy().into_owned())
            .await
            .unwrap();
        assert_eq!(res["name"], "sample.jpg");
        assert_eq!(res["size"], 40 * 1024);
        let transfer_id = res["transfer_id"].as_str().unwrap().to_string();

        // Only 2 credits initially -> frames 0 and 1 arrive, 3rd blocks until CreditGrant
        let f0 = tokio::time::timeout(Duration::from_secs(2), low_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let f1 = tokio::time::timeout(Duration::from_secs(2), low_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(f0.channel_id, CHANNEL_FILE_DROP);
        assert!((FILE_DROP_STREAM_ID_MIN..=FILE_DROP_STREAM_ID_MAX).contains(&f0.stream_id));
        assert_eq!(f0.flags, FLAG_START);
        assert_eq!(f0.sequence_number, 0);
        assert_eq!(f1.stream_id, f0.stream_id);
        assert_eq!(f1.flags, 0);
        assert_eq!(f1.sequence_number, 1);

        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(low_rx.try_recv().is_err());

        flow_grant.grant_credits(1, 32 * 1024);
        let f2 = tokio::time::timeout(Duration::from_secs(2), low_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(f2.stream_id, f0.stream_id);
        assert_eq!(f2.flags, FLAG_END);
        assert_eq!(f2.sequence_number, 2);

        let meta = FileDropStartMeta::decode(&f0.payload).unwrap();
        assert_eq!(meta.name, "sample.jpg");
        assert_eq!(meta.mime, "image/jpeg");
        assert_eq!(meta.size, 40 * 1024);
        let mut reassembled = meta.initial_data.to_vec();
        reassembled.extend_from_slice(&f1.payload);
        reassembled.extend_from_slice(&f2.payload);
        assert_eq!(reassembled, payload);

        loop {
            let ev = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
                .await
                .unwrap()
                .unwrap();
            if ev.event == "file.transfer_progress"
                && ev.data["id"] == transfer_id
                && ev.data["state"] == "completed"
            {
                assert_eq!(ev.data["transferred"], 40 * 1024);
                break;
            }
        }

        let _ = shutdown_tx.send(true);
        task.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn outbound_disconnect_mid_send_marks_failed_without_panic() {
        let dir = temp_test_dir("outbound-drop");
        std::fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("big.bin");
        let payload = vec![0x77u8; 40 * 1024];
        std::fs::write(&src_path, &payload).unwrap();

        let (events_tx, mut events_rx) = broadcast::channel(32);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (handle, task) = spawn_file_drop_worker(
            dir.to_string_lossy().into_owned(),
            events_tx,
            None,
            shutdown_rx,
        );

        let (sender, _high_rx, mut low_rx) = PrioritySender::channel(16, 16);
        let flow = FlowController::new(1);
        let flow_close = flow.clone();
        handle.set_connected(Some((sender, flow))).await;

        let res = handle
            .send_file(src_path.to_string_lossy().into_owned())
            .await
            .unwrap();
        let tx_id = res["transfer_id"].as_str().unwrap().to_string();

        let _f0 = tokio::time::timeout(Duration::from_secs(2), low_rx.recv())
            .await
            .unwrap()
            .unwrap();

        flow_close.close();
        handle.set_connected(None).await;

        loop {
            let ev = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
                .await
                .unwrap()
                .unwrap();
            if ev.event == "file.transfer_progress"
                && ev.data["id"] == tx_id
                && ev.data["state"] == "failed"
            {
                break;
            }
        }

        let _ = shutdown_tx.send(true);
        task.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
