//! Crash-safe append-only operation journal, declarative plans, collision handling, and
//! pre-rollback drift verification for Strata v2.
//!
//! Design invariants:
//! - **Real Paths First:** Every plan and journal record stores exact filesystem paths.
//! - **No Silent Mutations:** Dry-run evaluates every step without modifying disk; rollback verifies
//!   `(size, mtime_unix_ms, optional sha256)` and pauses on conflict unless forced.
//! - **No Cloud Hydration:** Non-hydrated cloud placeholders are blocked before reading or hashing
//!   unless `allow_hydrate` is explicitly enabled.
//! - **Crash Safety:** Records are written as single-line JSONL entries followed by `sync_all()`;
//!   a truncated trailing line left by a power loss is skipped cleanly on load.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use strata_win::cloud_guard::CloudState;

/// Current journal & plan JSON schema version.
pub const SCHEMA_VERSION: u32 = 1;

/// Collision rule applied when a destination path already exists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollisionPolicy {
    /// Leave an existing destination untouched and skip this step.
    Skip,
    /// Replace the existing destination with the source.
    Overwrite,
    /// Choose a new destination name when the requested path already exists.
    #[default]
    Rename,
    /// Treat an occupied destination as a plan conflict.
    Fail,
}

impl CollisionPolicy {
    /// Returns the stable lowercase name used by the CLI and JSON interfaces.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Overwrite => "overwrite",
            Self::Rename => "rename",
            Self::Fail => "fail",
        }
    }
}

impl std::fmt::Display for CollisionPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CollisionPolicy {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "skip" => Ok(Self::Skip),
            "overwrite" => Ok(Self::Overwrite),
            "rename" => Ok(Self::Rename),
            "fail" => Ok(Self::Fail),
            other => Err(format!(
                "invalid collision policy '{other}' (expected skip|overwrite|rename|fail)"
            )),
        }
    }
}

/// Filesystem operation verb stored in plans and journal records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpKind {
    /// Move a source path to a destination.
    Move,
    /// Copy a source path to a destination.
    Copy,
    /// Rename a source path to a destination.
    Rename,
    /// Create a directory at the destination.
    Mkdir,
    /// Delete a path, with rollback support where available.
    Delete,
}

impl std::fmt::Display for OpKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Move => "move",
            Self::Copy => "copy",
            Self::Rename => "rename",
            Self::Mkdir => "mkdir",
            Self::Delete => "delete",
        };
        f.write_str(s)
    }
}

/// Fingerprint captured for drift verification before rollback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFingerprint {
    /// File length in bytes at the time of capture.
    pub size: u64,
    /// Last modification time as milliseconds since the Unix epoch.
    pub mtime_unix_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// SHA-256 digest when hash verification was requested.
    pub sha256: Option<String>,
    /// Whether the path was a directory.
    pub is_dir: bool,
}

/// Declarative single step inside an [`OperationPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    /// Unique index within the containing plan.
    pub id: usize,
    /// Operation performed by this step.
    pub kind: OpKind,
    /// Existing source path.
    pub src: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Requested destination, absent for operations without one.
    pub dst: Option<PathBuf>,
    #[serde(default)]
    /// Behavior when the destination already exists.
    pub collision: CollisionPolicy,
}

/// Declarative batch operation plan serialized to JSON and consumed by GUI or `strata apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationPlan {
    #[serde(default = "default_schema_version")]
    /// Schema version used to serialize this plan.
    pub schema_version: u32,
    /// Stable identifier generated when the plan is created.
    pub plan_id: String,
    /// Creation time in Unix milliseconds.
    pub created_at_ms: i64,
    /// Human-readable purpose shown in logs and UI.
    pub description: String,
    #[serde(default)]
    /// Whether file contents should be hashed for drift verification.
    pub verify_hash: bool,
    /// Ordered operations in this transaction.
    pub steps: Vec<PlanStep>,
}

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

impl OperationPlan {
    /// Creates a plan with a new identifier and the current timestamp.
    pub fn new(description: impl Into<String>, verify_hash: bool, steps: Vec<PlanStep>) -> Self {
        let now = now_unix_ms();
        Self {
            schema_version: SCHEMA_VERSION,
            plan_id: make_id("plan", now),
            created_at_ms: now,
            description: description.into(),
            verify_hash,
            steps,
        }
    }
}

/// Predicted outcome for a single step during dry-run evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DryRunStatus {
    /// The operation can run as requested.
    Ok,
    /// The operation will be skipped by its collision policy.
    Skip,
    /// The destination will be changed to a non-existing name.
    Rename,
    /// The existing destination will be replaced.
    Overwrite,
    /// The requested operation cannot proceed due to a collision.
    Conflict,
    /// A Cloud Files placeholder would need hydration.
    CloudBlocked,
    /// An unexpected preflight error occurred.
    Error,
}

/// One operation's destination and status from a dry-run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DryRunStep {
    /// Matching identifier from the source plan.
    pub step_id: usize,
    /// Operation evaluated.
    pub kind: OpKind,
    /// Source path evaluated.
    pub src: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Destination requested in the plan.
    pub planned_dst: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Destination that would be used after collision handling.
    pub effective_dst: Option<PathBuf>,
    /// Predicted result of the operation.
    pub status: DryRunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Explanation for a skipped or blocked operation.
    pub reason: Option<String>,
}

/// Summary of a plan's dry-run preflight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DryRunReport {
    /// Schema version used by the report.
    pub schema_version: u32,
    /// Identifier of the evaluated plan.
    pub plan_id: String,
    /// Whether any step has an unresolvable collision.
    pub has_conflicts: bool,
    /// Whether any source or destination is a cloud placeholder.
    pub has_cloud_blocked: bool,
    /// Per-step predicted outcomes.
    pub steps: Vec<DryRunStep>,
}

/// Recorded execution result for a single step inside a [`JournalRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutedStep {
    /// Matching identifier from the applied plan.
    pub step_id: usize,
    /// Operation performed.
    pub kind: OpKind,
    /// Original source path.
    pub src: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Destination requested by the plan.
    pub planned_dst: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Destination actually used after collision handling.
    pub effective_dst: Option<PathBuf>,
    /// Recorded execution outcome.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Source fingerprint captured before the operation.
    pub pre_src: Option<FileFingerprint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Destination fingerprint captured after the operation.
    pub post_dst: Option<FileFingerprint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Backup created for an overwrite operation.
    pub backup_path: Option<PathBuf>,
}

/// Lifecycle state of a journaled transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TxStatus {
    /// Every planned operation completed.
    Committed,
    /// Some operations completed and at least one failed or was skipped.
    Partial,
    /// The transaction was successfully rolled back.
    RolledBack,
    /// Rollback stopped after detecting drift.
    RollbackPaused,
}

/// One append-only JSONL line in `journal.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalRecord {
    #[serde(default = "default_schema_version")]
    /// Schema version used by this record.
    pub schema_version: u32,
    /// Unique transaction identifier.
    pub tx_id: String,
    /// Time this record was written in Unix milliseconds.
    pub timestamp_ms: i64,
    /// Current lifecycle state of the transaction.
    pub status: TxStatus,
    /// Human-readable operation description.
    pub description: String,
    #[serde(default)]
    /// Collision policy used for the transaction.
    pub collision_policy: CollisionPolicy,
    /// Per-step execution records.
    pub steps: Vec<ExecutedStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Time rollback completed, if the transaction was reversed.
    pub rolled_back_at_ms: Option<i64>,
}

/// Category of drift detected during pre-rollback verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriftKind {
    /// The expected path no longer exists.
    Missing,
    /// The file size differs from the recorded fingerprint.
    SizeMismatch,
    /// The modification time differs from the recorded fingerprint.
    MtimeMismatch,
    /// The content hash differs from the recorded fingerprint.
    HashMismatch,
    /// The original source path is occupied and cannot be restored.
    SourceOccupied,
    /// The path is now a different file or directory type.
    TypeMismatch,
}

/// A path that failed pre-rollback verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftConflict {
    /// Step associated with this conflict.
    pub step_id: usize,
    /// Path whose current state differs from the journal.
    pub path: PathBuf,
    /// Type of detected drift.
    pub kind: DriftKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Expected fingerprint, when one was recorded.
    pub expected: Option<FileFingerprint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Fingerprint observed during verification.
    pub actual: Option<FileFingerprint>,
    /// Human-readable explanation of the mismatch.
    pub detail: String,
}

/// Result of a rollback preview or execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackReport {
    /// Schema version used by the report.
    pub schema_version: u32,
    /// Identifier of the transaction considered for rollback.
    pub tx_id: String,
    /// Whether this was a preview without mutations.
    pub dry_run: bool,
    /// Whether rollback paused because drift was detected.
    pub paused_on_conflict: bool,
    /// Drift conflicts found during pre-rollback verification.
    pub conflicts: Vec<DriftConflict>,
    /// Number of operations reversed or eligible for reversal.
    pub reversed_steps: usize,
}

/// Error returned by [`apply_plan`].
#[derive(Debug, thiserror::Error)]
pub enum ApplyError {
    #[error("plan blocked by non-hydrated cloud placeholder(s)")]
    /// The dry-run found a source or destination that could hydrate.
    CloudBlocked(DryRunReport),
    #[error("plan halted by collision conflict(s) under policy 'fail'")]
    /// A destination conflict used the `fail` collision policy.
    CollisionConflict(DryRunReport),
    #[error("plan has invalid step(s)")]
    /// One or more steps were invalid during preflight.
    InvalidPlan(DryRunReport),
    #[error("io error: {0}")]
    /// A filesystem operation failed.
    Io(#[from] std::io::Error),
    #[error("journal error: {0}")]
    /// Journal serialization or append failed.
    Journal(String),
}

/// Error returned by [`rollback_tx`].
#[derive(Debug, thiserror::Error)]
pub enum RollbackError {
    #[error("transaction not found: {0}")]
    /// The requested transaction does not exist or cannot be rolled back.
    NotFound(String),
    #[error("transaction already rolled back: {0}")]
    /// The transaction is already marked as rolled back.
    AlreadyRolledBack(String),
    #[error("io error: {0}")]
    /// A filesystem operation failed during rollback.
    Io(#[from] std::io::Error),
}

/// Append-only crash-safe JSONL store for [`JournalRecord`] entries.
#[derive(Debug, Clone)]
pub struct JournalStore {
    path: PathBuf,
}

impl JournalStore {
    /// Creates a journal store rooted at the given JSONL path.
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Returns the path of the append-only journal file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the directory used to preserve overwritten files.
    pub fn backup_dir(&self) -> PathBuf {
        self.path.parent().map_or_else(
            || PathBuf::from("journal-backups"),
            |p| p.join("journal-backups"),
        )
    }

    fn acquire_lock(&self) -> std::io::Result<JournalLock> {
        let lock_path = self.path.with_extension("journal.lock");
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)?;
        Ok(JournalLock(lock_path))
    }

    /// Appends one JSONL record and calls `sync_all()` so committed records survive crashes.
    pub fn append(&self, record: &JournalRecord) -> std::io::Result<()> {
        let _lock = self.acquire_lock()?;
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let needs_leading_newline = match File::open(&self.path) {
            Ok(mut existing) => {
                use std::io::{Seek, SeekFrom};
                let len = existing.metadata().map_or(0, |m| m.len());
                if len > 0 && existing.seek(SeekFrom::End(-1)).is_ok() {
                    let mut last = [0u8; 1];
                    existing.read_exact(&mut last).is_ok() && last[0] != b'\n'
                } else {
                    false
                }
            }
            Err(_) => false,
        };
        let mut line = serde_json::to_string(record)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        line.push('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        if needs_leading_newline {
            file.write_all(b"\n")?;
        }
        file.write_all(line.as_bytes())?;
        file.sync_all()?;
        Ok(())
    }

    /// Compacts folded transaction states while retaining the newest rollbackable history and
    /// every in-progress/paused transaction. A lock file prevents concurrent Strata processes
    /// from appending during the replacement; a full backup is kept before the atomic rename.
    pub fn compact(&self, rollbackable_limit: usize) -> std::io::Result<usize> {
        let _lock = self.acquire_lock()?;
        let folded = self.folded()?;
        let mut retained = Vec::new();
        let mut rollbackable = folded
            .iter()
            .rev()
            .filter(|r| {
                matches!(
                    r.status,
                    TxStatus::Committed | TxStatus::Partial | TxStatus::RollbackPaused
                )
            })
            .take(rollbackable_limit)
            .map(|r| r.tx_id.clone())
            .collect::<std::collections::HashSet<_>>();
        for rec in folded {
            if matches!(rec.status, TxStatus::Partial | TxStatus::RollbackPaused)
                || rollbackable.remove(&rec.tx_id)
            {
                retained.push(rec);
            }
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let backup_dir = self.backup_dir();
        fs::create_dir_all(&backup_dir)?;
        let stamp = now_unix_ms();
        let backup = backup_dir.join(format!("journal-{stamp}.jsonl"));
        if self.path.exists() {
            fs::copy(&self.path, &backup)?;
        }
        let temp = self.path.with_extension(format!("journal.{stamp}.tmp"));
        {
            let mut out = File::create(&temp)?;
            for rec in &retained {
                serde_json::to_writer(&mut out, rec)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                out.write_all(b"\n")?;
            }
            out.sync_all()?;
        }
        if let Err(e) = fs::rename(&temp, &self.path) {
            let _ = fs::remove_file(&temp);
            return Err(e);
        }
        if let Some(parent) = self.path.parent()
            && let Ok(dir) = File::open(parent)
        {
            let _ = dir.sync_all();
        }
        if let Ok(entries) = fs::read_dir(&backup_dir) {
            let mut backups = entries
                .flatten()
                .filter_map(|e| {
                    let p = e.path();
                    let modified = e.metadata().ok()?.modified().ok()?;
                    Some((modified, p))
                })
                .collect::<Vec<_>>();
            backups.sort_by_key(|x| x.0);
            for (_, old) in backups.into_iter().rev().skip(3) {
                let _ = fs::remove_file(old);
            }
        }
        Ok(retained.len())
    }

    /// Reads all valid JSONL records, safely skipping blank lines and any truncated/corrupt line
    /// (such as a partial write from an abrupt crash or power loss).
    pub fn load_all(&self) -> std::io::Result<Vec<JournalRecord>> {
        let file = match File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let reader = BufReader::new(file);
        let mut out = Vec::new();
        for line in reader.lines() {
            let line = match line {
                Ok(l) => l,
                Err(_) => break,
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(rec) = serde_json::from_str::<JournalRecord>(trimmed) {
                out.push(rec);
            } else {
                log::warn!("journal: skipping corrupt/truncated JSONL record");
            }
        }
        Ok(out)
    }

    /// Folds records by `tx_id` keeping the latest status line per transaction, preserving first
    /// appearance order.
    pub fn folded(&self) -> std::io::Result<Vec<JournalRecord>> {
        let all = self.load_all()?;
        let mut order: Vec<String> = Vec::new();
        let mut map: HashMap<String, JournalRecord> = HashMap::new();
        for rec in all {
            if !map.contains_key(&rec.tx_id) {
                order.push(rec.tx_id.clone());
            }
            map.insert(rec.tx_id.clone(), rec);
        }
        Ok(order.into_iter().filter_map(|id| map.remove(&id)).collect())
    }

    /// Returns the most recent transaction that can still be rolled back (`Committed` or `Partial`).
    pub fn latest_rollbackable(&self) -> std::io::Result<Option<JournalRecord>> {
        let list = self.folded()?;
        Ok(list.into_iter().rev().find(|r| {
            matches!(
                r.status,
                TxStatus::Committed | TxStatus::Partial | TxStatus::RollbackPaused
            )
        }))
    }
}

struct JournalLock(PathBuf);
impl Drop for JournalLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Returns current wall-clock time as Unix milliseconds.
pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn make_id(prefix: &str, now_ms: i64) -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{prefix}-{now_ms}-{}-{n}", std::process::id())
}

fn system_time_ms(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Computes SHA-256 hex digest of a regular file (caller must guard cloud placeholders first).
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Captures `(size, mtime_unix_ms, optional sha256, is_dir)` using metadata only unless
/// `compute_hash` is true and the path is safe to read (never hydrates placeholders unless
/// `allow_hydrate` is true).
pub fn capture_fingerprint(
    path: &Path,
    compute_hash: bool,
    allow_hydrate: bool,
    is_placeholder: &dyn Fn(&Path) -> bool,
) -> Option<FileFingerprint> {
    let meta = fs::symlink_metadata(path).ok()?;
    let is_dir = meta.is_dir();
    let mtime_unix_ms = meta.modified().map_or(0, system_time_ms);
    let size = if is_dir { 0 } else { meta.len() };
    let sha256 = if compute_hash && !is_dir && (allow_hydrate || !is_placeholder(path)) {
        sha256_file(path).ok()
    } else {
        None
    };
    Some(FileFingerprint {
        size,
        mtime_unix_ms,
        sha256,
        is_dir,
    })
}

/// Resolves a non-colliding sibling path: `file.txt` → `file (1).txt`, `file (2).txt`, ...
pub fn unique_rename_path(dst: &Path) -> PathBuf {
    if !dst.exists() {
        return dst.to_path_buf();
    }
    let parent = dst.parent().unwrap_or_else(|| Path::new(""));
    let stem = dst
        .file_stem()
        .map_or_default(|s| s.to_string_lossy().into_owned());
    let ext = dst.extension().map(|e| e.to_string_lossy().into_owned());
    for i in 1..10_000u32 {
        let name = match &ext {
            Some(e) if !e.is_empty() => format!("{stem} ({i}).{e}"),
            _ => format!("{stem} ({i})"),
        };
        let candidate = parent.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{stem}-{}", now_unix_ms()))
}

/// Evaluates an [`OperationPlan`] without modifying anything on disk.
pub fn dry_run_plan(
    plan: &OperationPlan,
    allow_hydrate: bool,
    is_placeholder: &dyn Fn(&Path) -> bool,
) -> DryRunReport {
    let mut has_conflicts = false;
    let mut has_cloud_blocked = false;
    let mut steps = Vec::with_capacity(plan.steps.len());

    for step in &plan.steps {
        let src_is_cloud = !allow_hydrate && is_placeholder(&step.src);
        let dst_is_cloud = step
            .dst
            .as_deref()
            .is_some_and(|d| !allow_hydrate && is_placeholder(d));

        if src_is_cloud || dst_is_cloud {
            has_cloud_blocked = true;
            steps.push(DryRunStep {
                step_id: step.id,
                kind: step.kind,
                src: step.src.clone(),
                planned_dst: step.dst.clone(),
                effective_dst: step.dst.clone(),
                status: DryRunStatus::CloudBlocked,
                reason: Some(format!(
                    "non-hydrated cloud placeholder ({:?})",
                    CloudState::CloudPlaceholder
                )),
            });
            continue;
        }

        match step.kind {
            OpKind::Mkdir => {
                let target = step.dst.as_deref().unwrap_or(&step.src);
                if target.exists() {
                    match step.collision {
                        CollisionPolicy::Skip => steps.push(DryRunStep {
                            step_id: step.id,
                            kind: step.kind,
                            src: step.src.clone(),
                            planned_dst: step.dst.clone(),
                            effective_dst: Some(target.to_path_buf()),
                            status: DryRunStatus::Skip,
                            reason: Some("directory already exists".into()),
                        }),
                        CollisionPolicy::Fail => {
                            has_conflicts = true;
                            steps.push(DryRunStep {
                                step_id: step.id,
                                kind: step.kind,
                                src: step.src.clone(),
                                planned_dst: step.dst.clone(),
                                effective_dst: Some(target.to_path_buf()),
                                status: DryRunStatus::Conflict,
                                reason: Some("directory already exists (policy: fail)".into()),
                            });
                        }
                        CollisionPolicy::Rename => {
                            let renamed = unique_rename_path(target);
                            steps.push(DryRunStep {
                                step_id: step.id,
                                kind: step.kind,
                                src: step.src.clone(),
                                planned_dst: step.dst.clone(),
                                effective_dst: Some(renamed),
                                status: DryRunStatus::Rename,
                                reason: Some("directory exists; will rename".into()),
                            });
                        }
                        CollisionPolicy::Overwrite => steps.push(DryRunStep {
                            step_id: step.id,
                            kind: step.kind,
                            src: step.src.clone(),
                            planned_dst: step.dst.clone(),
                            effective_dst: Some(target.to_path_buf()),
                            status: DryRunStatus::Ok,
                            reason: Some("directory already exists".into()),
                        }),
                    }
                } else {
                    steps.push(DryRunStep {
                        step_id: step.id,
                        kind: step.kind,
                        src: step.src.clone(),
                        planned_dst: step.dst.clone(),
                        effective_dst: Some(target.to_path_buf()),
                        status: DryRunStatus::Ok,
                        reason: None,
                    });
                }
            }
            OpKind::Delete => {
                if step.src.exists() {
                    steps.push(DryRunStep {
                        step_id: step.id,
                        kind: step.kind,
                        src: step.src.clone(),
                        planned_dst: None,
                        effective_dst: None,
                        status: DryRunStatus::Ok,
                        reason: None,
                    });
                } else {
                    steps.push(DryRunStep {
                        step_id: step.id,
                        kind: step.kind,
                        src: step.src.clone(),
                        planned_dst: None,
                        effective_dst: None,
                        status: DryRunStatus::Error,
                        reason: Some("source does not exist".into()),
                    });
                }
            }
            OpKind::Move | OpKind::Copy | OpKind::Rename => {
                let Some(dst) = &step.dst else {
                    steps.push(DryRunStep {
                        step_id: step.id,
                        kind: step.kind,
                        src: step.src.clone(),
                        planned_dst: None,
                        effective_dst: None,
                        status: DryRunStatus::Error,
                        reason: Some("missing destination path".into()),
                    });
                    continue;
                };
                if !step.src.exists() {
                    steps.push(DryRunStep {
                        step_id: step.id,
                        kind: step.kind,
                        src: step.src.clone(),
                        planned_dst: Some(dst.clone()),
                        effective_dst: Some(dst.clone()),
                        status: DryRunStatus::Error,
                        reason: Some("source does not exist".into()),
                    });
                    continue;
                }
                if dst.exists() {
                    match step.collision {
                        CollisionPolicy::Skip => steps.push(DryRunStep {
                            step_id: step.id,
                            kind: step.kind,
                            src: step.src.clone(),
                            planned_dst: Some(dst.clone()),
                            effective_dst: None,
                            status: DryRunStatus::Skip,
                            reason: Some("destination exists (policy: skip)".into()),
                        }),
                        CollisionPolicy::Overwrite => steps.push(DryRunStep {
                            step_id: step.id,
                            kind: step.kind,
                            src: step.src.clone(),
                            planned_dst: Some(dst.clone()),
                            effective_dst: Some(dst.clone()),
                            status: DryRunStatus::Overwrite,
                            reason: Some("destination exists; will back up and overwrite".into()),
                        }),
                        CollisionPolicy::Rename => {
                            let renamed = unique_rename_path(dst);
                            steps.push(DryRunStep {
                                step_id: step.id,
                                kind: step.kind,
                                src: step.src.clone(),
                                planned_dst: Some(dst.clone()),
                                effective_dst: Some(renamed),
                                status: DryRunStatus::Rename,
                                reason: Some("destination exists; will rename".into()),
                            });
                        }
                        CollisionPolicy::Fail => {
                            has_conflicts = true;
                            steps.push(DryRunStep {
                                step_id: step.id,
                                kind: step.kind,
                                src: step.src.clone(),
                                planned_dst: Some(dst.clone()),
                                effective_dst: Some(dst.clone()),
                                status: DryRunStatus::Conflict,
                                reason: Some("destination exists (policy: fail)".into()),
                            });
                        }
                    }
                } else {
                    steps.push(DryRunStep {
                        step_id: step.id,
                        kind: step.kind,
                        src: step.src.clone(),
                        planned_dst: Some(dst.clone()),
                        effective_dst: Some(dst.clone()),
                        status: DryRunStatus::Ok,
                        reason: None,
                    });
                }
            }
        }
    }

    DryRunReport {
        schema_version: SCHEMA_VERSION,
        plan_id: plan.plan_id.clone(),
        has_conflicts,
        has_cloud_blocked,
        steps,
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn remove_path(path: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn move_path(src: &Path, dst: &Path) -> std::io::Result<()> {
    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    if let Ok(()) = fs::rename(src, dst) {
        Ok(())
    } else {
        if src.is_dir() {
            copy_dir_recursive(src, dst)?;
            fs::remove_dir_all(src)?;
        } else {
            fs::copy(src, dst)?;
            fs::remove_file(src)?;
        }
        Ok(())
    }
}

fn copy_path(src: &Path, dst: &Path) -> std::io::Result<()> {
    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    if src.is_dir() {
        copy_dir_recursive(src, dst)
    } else {
        fs::copy(src, dst).map(|_| ())
    }
}

/// Validates and executes `plan`, recording every mutation and fingerprint into `store`.
pub fn apply_plan(
    plan: &OperationPlan,
    store: &JournalStore,
    allow_hydrate: bool,
    is_placeholder: &dyn Fn(&Path) -> bool,
) -> Result<JournalRecord, ApplyError> {
    let dry = dry_run_plan(plan, allow_hydrate, is_placeholder);
    if dry.has_cloud_blocked {
        return Err(ApplyError::CloudBlocked(dry));
    }
    if dry.has_conflicts {
        return Err(ApplyError::CollisionConflict(dry));
    }
    if dry.steps.iter().any(|s| s.status == DryRunStatus::Error) {
        return Err(ApplyError::InvalidPlan(dry));
    }

    let now = now_unix_ms();
    let tx_id = make_id("tx", now);
    let backup_root = store.backup_dir().join(&tx_id);
    let mut executed = Vec::with_capacity(plan.steps.len());
    let mut any_error = false;

    for (step, preview) in plan.steps.iter().zip(dry.steps.iter()) {
        if preview.status == DryRunStatus::Skip {
            executed.push(ExecutedStep {
                step_id: step.id,
                kind: step.kind,
                src: step.src.clone(),
                planned_dst: step.dst.clone(),
                effective_dst: None,
                status: "skipped".into(),
                pre_src: None,
                post_dst: None,
                backup_path: None,
            });
            continue;
        }

        let pre_src =
            capture_fingerprint(&step.src, plan.verify_hash, allow_hydrate, is_placeholder);
        let mut backup_path = None;
        let effective_dst = preview.effective_dst.clone();

        let res: std::io::Result<()> = match step.kind {
            OpKind::Mkdir => {
                if let Some(d) = &effective_dst {
                    fs::create_dir_all(d)
                } else {
                    Ok(())
                }
            }
            OpKind::Delete => {
                let bpath = backup_root.join(format!("step-{}-deleted", step.id));
                fs::create_dir_all(&backup_root)?;
                move_path(&step.src, &bpath)?;
                backup_path = Some(bpath);
                Ok(())
            }
            OpKind::Move | OpKind::Rename => {
                if let Some(d) = &effective_dst {
                    if preview.status == DryRunStatus::Overwrite && d.exists() {
                        let bpath = backup_root.join(format!("step-{}-prev", step.id));
                        fs::create_dir_all(&backup_root)?;
                        move_path(d, &bpath)?;
                        backup_path = Some(bpath);
                    }
                    move_path(&step.src, d)
                } else {
                    Ok(())
                }
            }
            OpKind::Copy => {
                if let Some(d) = &effective_dst {
                    if preview.status == DryRunStatus::Overwrite && d.exists() {
                        let bpath = backup_root.join(format!("step-{}-prev", step.id));
                        fs::create_dir_all(&backup_root)?;
                        move_path(d, &bpath)?;
                        backup_path = Some(bpath);
                    }
                    copy_path(&step.src, d)
                } else {
                    Ok(())
                }
            }
        };

        match res {
            Ok(()) => {
                let post_dst = effective_dst.as_deref().and_then(|d| {
                    capture_fingerprint(d, plan.verify_hash, allow_hydrate, is_placeholder)
                });
                executed.push(ExecutedStep {
                    step_id: step.id,
                    kind: step.kind,
                    src: step.src.clone(),
                    planned_dst: step.dst.clone(),
                    effective_dst,
                    status: "applied".into(),
                    pre_src,
                    post_dst,
                    backup_path,
                });
            }
            Err(e) => {
                any_error = true;
                executed.push(ExecutedStep {
                    step_id: step.id,
                    kind: step.kind,
                    src: step.src.clone(),
                    planned_dst: step.dst.clone(),
                    effective_dst,
                    status: format!("error: {e}"),
                    pre_src,
                    post_dst: None,
                    backup_path,
                });
                break;
            }
        }
    }

    let collision_policy = plan.steps.first().map_or_default(|s| s.collision);

    let record = JournalRecord {
        schema_version: SCHEMA_VERSION,
        tx_id,
        timestamp_ms: now,
        status: if any_error {
            TxStatus::Partial
        } else {
            TxStatus::Committed
        },
        description: plan.description.clone(),
        collision_policy,
        steps: executed,
        rolled_back_at_ms: None,
    };

    store
        .append(&record)
        .map_err(|e| ApplyError::Journal(e.to_string()))?;
    Ok(record)
}

/// Checks every applied step in `record` for drift (missing target, size change, mtime change,
/// optional SHA-256 mismatch, or occupied source path) without mutating disk.
pub fn verify_rollback(
    record: &JournalRecord,
    allow_hydrate: bool,
    is_placeholder: &dyn Fn(&Path) -> bool,
) -> Vec<DriftConflict> {
    let mut conflicts = Vec::new();
    for step in record.steps.iter().rev() {
        if step.status != "applied" {
            continue;
        }
        match step.kind {
            OpKind::Delete => {
                if step.src.exists() {
                    conflicts.push(DriftConflict {
                        step_id: step.step_id,
                        path: step.src.clone(),
                        kind: DriftKind::SourceOccupied,
                        expected: None,
                        actual: capture_fingerprint(
                            &step.src,
                            false,
                            allow_hydrate,
                            is_placeholder,
                        ),
                        detail: "original path is now occupied by another entry".into(),
                    });
                }
                if let Some(bpath) = &step.backup_path
                    && !bpath.exists()
                {
                    conflicts.push(DriftConflict {
                        step_id: step.step_id,
                        path: bpath.clone(),
                        kind: DriftKind::Missing,
                        expected: step.pre_src.clone(),
                        actual: None,
                        detail: "backup for deleted entry is missing".into(),
                    });
                }
            }
            OpKind::Mkdir => {
                if let Some(dst) = &step.effective_dst
                    && !dst.exists()
                {
                    conflicts.push(DriftConflict {
                        step_id: step.step_id,
                        path: dst.clone(),
                        kind: DriftKind::Missing,
                        expected: step.post_dst.clone(),
                        actual: None,
                        detail: "created directory no longer exists".into(),
                    });
                }
            }
            OpKind::Move | OpKind::Rename | OpKind::Copy => {
                let Some(dst) = &step.effective_dst else {
                    continue;
                };
                if matches!(step.kind, OpKind::Move | OpKind::Rename) && step.src.exists() {
                    conflicts.push(DriftConflict {
                        step_id: step.step_id,
                        path: step.src.clone(),
                        kind: DriftKind::SourceOccupied,
                        expected: None,
                        actual: capture_fingerprint(
                            &step.src,
                            false,
                            allow_hydrate,
                            is_placeholder,
                        ),
                        detail: "source path is now occupied by a different entry".into(),
                    });
                }
                if let Some(expected) = &step.post_dst {
                    let want_hash = expected.sha256.is_some();
                    let Some(actual) =
                        capture_fingerprint(dst, want_hash, allow_hydrate, is_placeholder)
                    else {
                        conflicts.push(DriftConflict {
                            step_id: step.step_id,
                            path: dst.clone(),
                            kind: DriftKind::Missing,
                            expected: Some(expected.clone()),
                            actual: None,
                            detail: "destination path is missing".into(),
                        });
                        continue;
                    };
                    if actual.is_dir != expected.is_dir {
                        conflicts.push(DriftConflict {
                            step_id: step.step_id,
                            path: dst.clone(),
                            kind: DriftKind::TypeMismatch,
                            expected: Some(expected.clone()),
                            actual: Some(actual),
                            detail: "entry type changed (file vs directory)".into(),
                        });
                    } else if !expected.is_dir && actual.size != expected.size {
                        conflicts.push(DriftConflict {
                            step_id: step.step_id,
                            path: dst.clone(),
                            kind: DriftKind::SizeMismatch,
                            expected: Some(expected.clone()),
                            actual: Some(actual.clone()),
                            detail: format!(
                                "size drifted: expected {} bytes, found {} bytes",
                                expected.size, actual.size
                            ),
                        });
                    } else if !expected.is_dir && actual.mtime_unix_ms != expected.mtime_unix_ms {
                        conflicts.push(DriftConflict {
                            step_id: step.step_id,
                            path: dst.clone(),
                            kind: DriftKind::MtimeMismatch,
                            expected: Some(expected.clone()),
                            actual: Some(actual.clone()),
                            detail: format!(
                                "mtime drifted: expected {}, found {}",
                                expected.mtime_unix_ms, actual.mtime_unix_ms
                            ),
                        });
                    } else if let (Some(exp_h), Some(act_h)) = (&expected.sha256, &actual.sha256)
                        && exp_h != act_h
                    {
                        conflicts.push(DriftConflict {
                            step_id: step.step_id,
                            path: dst.clone(),
                            kind: DriftKind::HashMismatch,
                            expected: Some(expected.clone()),
                            actual: Some(actual.clone()),
                            detail: "SHA-256 content hash drifted".into(),
                        });
                    }
                }
            }
        }
    }
    conflicts
}

/// Rolls back transaction `tx_id` (or the latest rollbackable transaction if `tx_id` is `None`).
///
/// If drift conflicts are detected and `!force`, pauses immediately without mutating disk and
/// appends a `RollbackPaused` audit record (unless `dry_run` is true).
pub fn rollback_tx(
    store: &JournalStore,
    tx_id: Option<&str>,
    dry_run: bool,
    force: bool,
    allow_hydrate: bool,
    is_placeholder: &dyn Fn(&Path) -> bool,
) -> Result<RollbackReport, RollbackError> {
    let record = match tx_id {
        Some(id) => store
            .folded()?
            .into_iter()
            .find(|r| r.tx_id == id)
            .ok_or_else(|| RollbackError::NotFound(id.to_string()))?,
        None => store
            .latest_rollbackable()?
            .ok_or_else(|| RollbackError::NotFound("no rollbackable transaction".into()))?,
    };

    if record.status == TxStatus::RolledBack {
        return Err(RollbackError::AlreadyRolledBack(record.tx_id));
    }

    let conflicts = verify_rollback(&record, allow_hydrate, is_placeholder);
    if !conflicts.is_empty() && !force {
        let transaction_id = record.tx_id.clone();
        if !dry_run {
            let mut paused = record;
            paused.status = TxStatus::RollbackPaused;
            let _ = store.append(&paused);
        }
        return Ok(RollbackReport {
            schema_version: SCHEMA_VERSION,
            tx_id: transaction_id,
            dry_run,
            paused_on_conflict: true,
            conflicts,
            reversed_steps: 0,
        });
    }

    if dry_run {
        let count = record
            .steps
            .iter()
            .filter(|s| s.status == "applied")
            .count();
        return Ok(RollbackReport {
            schema_version: SCHEMA_VERSION,
            tx_id: record.tx_id,
            dry_run: true,
            paused_on_conflict: false,
            conflicts,
            reversed_steps: count,
        });
    }

    let mut reversed_steps = 0usize;
    for step in record.steps.iter().rev() {
        if step.status != "applied" {
            continue;
        }
        match step.kind {
            OpKind::Move | OpKind::Rename => {
                if let Some(dst) = &step.effective_dst {
                    if dst.exists() {
                        move_path(dst, &step.src)?;
                    }
                    if let Some(bpath) = &step.backup_path
                        && bpath.exists()
                    {
                        move_path(bpath, dst)?;
                    }
                    reversed_steps += 1;
                }
            }
            OpKind::Copy => {
                if let Some(dst) = &step.effective_dst {
                    if dst.exists() {
                        remove_path(dst)?;
                    }
                    if let Some(bpath) = &step.backup_path
                        && bpath.exists()
                    {
                        move_path(bpath, dst)?;
                    }
                    reversed_steps += 1;
                }
            }
            OpKind::Mkdir => {
                if let Some(dst) = &step.effective_dst
                    && dst.is_dir()
                {
                    let _ = fs::remove_dir(dst);
                    reversed_steps += 1;
                }
            }
            OpKind::Delete => {
                if let Some(bpath) = &step.backup_path
                    && bpath.exists()
                {
                    move_path(bpath, &step.src)?;
                    reversed_steps += 1;
                }
            }
        }
    }

    let mut done = record;
    done.status = TxStatus::RolledBack;
    done.rolled_back_at_ms = Some(now_unix_ms());
    store.append(&done)?;

    Ok(RollbackReport {
        schema_version: SCHEMA_VERSION,
        tx_id: done.tx_id,
        dry_run: false,
        paused_on_conflict: false,
        conflicts,
        reversed_steps,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // Test assertions intentionally fail loudly.
mod compaction_tests {
    use super::*;

    #[test]
    fn compaction_keeps_recent_rollbackable_and_all_partial_records() {
        let dir =
            std::env::temp_dir().join(format!("strata-journal-compact-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = JournalStore::new(dir.join("journal.jsonl"));
        for (i, status) in [
            (0, TxStatus::Committed),
            (1, TxStatus::Partial),
            (2, TxStatus::RolledBack),
            (3, TxStatus::Committed),
        ] {
            store
                .append(&JournalRecord {
                    schema_version: SCHEMA_VERSION,
                    tx_id: format!("tx-{i}"),
                    timestamp_ms: i,
                    status,
                    description: format!("{i}"),
                    collision_policy: CollisionPolicy::default(),
                    steps: vec![],
                    rolled_back_at_ms: None,
                })
                .unwrap();
        }
        assert_eq!(store.compact(1).unwrap(), 2);
        let kept = store.folded().unwrap();
        assert_eq!(
            kept.iter().map(|r| r.tx_id.as_str()).collect::<Vec<_>>(),
            vec!["tx-1", "tx-3"]
        );
        assert_eq!(fs::read_dir(store.backup_dir()).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
