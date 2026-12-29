//! Opt-in organizer watcher. Every automatic move goes through the same planner, dry-run,
//! Cloud Guard, and journal used by the manual preview flow.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use notify::{Event, EventKind, RecursiveMode, Watcher};
use strata_journal::{
    CollisionPolicy, JournalStore, OpKind, OperationPlan, PlanStep, apply_plan, dry_run_plan,
};
use strata_organize::{FileFact, FileKind, PlanContext, ProtectedPaths, RulesFile, plan};
use strata_win::cloud_guard;

const POLL: Duration = Duration::from_millis(500);
const MAX_SEEN: usize = 4096;

/// A service thread that watches only enabled automatic rules and stops with the Arke process.
pub(crate) struct Service {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Service {
    /// Starts the watcher runner. It remains idle unless the saved master and rule switches are on.
    pub(crate) fn start(rules_path: PathBuf) -> Self {
        let (stop, stop_rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("arke-strata-watcher".into())
            .spawn(move || run(rules_path, stop_rx))
            .ok();
        Self {
            stop: Some(stop),
            thread,
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(rules_path: PathBuf, stop: mpsc::Receiver<()>) {
    let (event_tx, event_rx) = mpsc::channel::<Event>();
    let mut watcher: Option<notify::RecommendedWatcher> = None;
    let mut watched: Vec<(PathBuf, bool)> = Vec::new();
    let mut rules = RulesFile::default();
    let mut seen = HashMap::<PathBuf, std::time::Instant>::new();

    loop {
        match stop.recv_timeout(POLL) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }

        let loaded = match RulesFile::load(&rules_path) {
            strata_organize::LoadOutcome::Loaded(rules) => rules,
            strata_organize::LoadOutcome::Missing => RulesFile::default(),
            strata_organize::LoadOutcome::Corrupt { reason, .. }
            | strata_organize::LoadOutcome::Unreadable { reason } => {
                log::warn!("Strata watcher could not load rules: {reason}");
                RulesFile::default()
            }
        };
        if loaded != rules {
            rules = loaded;
            watcher = None;
            watched.clear();
            if rules.has_auto() {
                let tx = event_tx.clone();
                match notify::recommended_watcher(move |result: notify::Result<Event>| match result
                {
                    Ok(event) => {
                        let _ = tx.send(event);
                    }
                    Err(error) => log::warn!("Strata watcher event failed: {error}"),
                }) {
                    Ok(mut next) => {
                        let mut roots = Vec::<(PathBuf, bool)>::new();
                        for rule in rules.rules.iter().filter(|rule| rule.enabled && rule.auto) {
                            if let Some(existing) =
                                roots.iter_mut().find(|(root, _)| root == &rule.folder)
                            {
                                existing.1 |= rule.subfolders;
                            } else {
                                roots.push((rule.folder.clone(), rule.subfolders));
                            }
                        }
                        for (root, recursive) in roots {
                            let mode = if recursive {
                                RecursiveMode::Recursive
                            } else {
                                RecursiveMode::NonRecursive
                            };
                            match next.watch(&root, mode) {
                                Ok(()) => watched.push((root, recursive)),
                                Err(error) => log::warn!(
                                    "Strata watcher could not watch {}: {error}",
                                    root.display()
                                ),
                            }
                        }
                        watcher = Some(next);
                    }
                    Err(error) => log::error!("Strata watcher could not start: {error}"),
                }
            }
        }

        while let Ok(event) = event_rx.try_recv() {
            if !matches!(
                event.kind,
                EventKind::Create(_) | EventKind::Modify(notify::event::ModifyKind::Name(_))
            ) {
                continue;
            }
            for path in event.paths {
                if !watched.iter().any(|(root, recursive)| {
                    path.starts_with(root) && (*recursive || path.parent() == Some(root.as_path()))
                }) {
                    continue;
                }
                seen.retain(|_, at| at.elapsed() < Duration::from_secs(10));
                if seen.contains_key(&path) {
                    continue;
                }
                seen.insert(path.clone(), std::time::Instant::now());
                if seen.len() > MAX_SEEN {
                    seen.clear();
                }
                if let Err(error) = organize_arrival(&path, &rules, &rules_path, &mut seen) {
                    log::warn!("Strata automatic rule skipped {}: {error}", path.display());
                }
            }
        }
        let _watcher_is_alive = watcher.as_ref();
    }
}

fn organize_arrival(
    path: &Path,
    rules: &RulesFile,
    rules_path: &Path,
    seen: &mut HashMap<PathBuf, std::time::Instant>,
) -> Result<(), String> {
    if !rules.has_auto() {
        return Ok(());
    }
    let metadata = std::fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Ok(());
    }
    let modified = metadata
        .modified()
        .ok()
        .and_then(unix_ms)
        .unwrap_or_default();
    let created = metadata
        .created()
        .ok()
        .and_then(unix_ms)
        .unwrap_or_default();
    let mut fact = FileFact::new(path, metadata.len(), modified, created, classify(path));
    fact.hidden = path
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with('.'));
    let auto_rules: Vec<_> = rules
        .rules
        .iter()
        .filter(|rule| {
            rule.enabled
                && rule.auto
                && (path.starts_with(&rule.folder)
                    && (rule.subfolders || path.parent() == Some(rule.folder.as_path())))
        })
        .cloned()
        .collect();
    if auto_rules.is_empty() {
        return Ok(());
    }
    let protected = ProtectedPaths::from_env();
    let exists = |candidate: &Path| candidate.exists();
    let context = PlanContext::new(
        unix_ms(SystemTime::now()).unwrap_or_default(),
        classify_extension,
        &exists,
        &protected,
    );
    let planned = plan(&auto_rules, std::slice::from_ref(&fact), &context);
    let steps: Vec<_> = planned
        .steps
        .into_iter()
        .enumerate()
        .filter_map(|(id, step)| match step.dest {
            strata_organize::Dest::Move(dst) => Some(PlanStep {
                id,
                kind: OpKind::Move,
                src: step.source,
                dst: Some(dst),
                collision: CollisionPolicy::Rename,
            }),
            strata_organize::Dest::Recycle => None,
        })
        .collect();
    if steps.is_empty() {
        return Ok(());
    }
    let operation = OperationPlan::new("File Organizer automatic arrival", true, steps);
    let cloud = |candidate: &Path| cloud_guard::inspect_path(candidate).is_placeholder();
    let report = dry_run_plan(&operation, false, &cloud);
    if report.has_conflicts
        || report.has_cloud_blocked
        || report.steps.iter().any(|step| {
            !matches!(
                step.status,
                strata_journal::DryRunStatus::Ok | strata_journal::DryRunStatus::Rename
            )
        })
    {
        return Err("dry run reported a conflict or a cloud placeholder".into());
    }
    let destinations: Vec<_> = report
        .steps
        .iter()
        .filter_map(|step| step.effective_dst.clone())
        .collect();
    let store = JournalStore::new(rules_path.with_file_name("organizer-journal.jsonl"));
    apply_plan(&operation, &store, false, &cloud).map_err(|error| error.to_string())?;
    let now = std::time::Instant::now();
    seen.insert(path.to_path_buf(), now);
    seen.extend(
        destinations
            .into_iter()
            .map(|destination| (destination, now)),
    );
    Ok(())
}

fn unix_ms(time: SystemTime) -> Option<i64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
}

fn classify(path: &Path) -> FileKind {
    classify_extension(
        path.extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default(),
    )
}

fn classify_extension(extension: &str) -> FileKind {
    match extension.to_ascii_lowercase().as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "tif" | "tiff" => FileKind::Image,
        "mp4" | "mkv" | "mov" | "avi" | "webm" => FileKind::Video,
        "mp3" | "wav" | "flac" | "m4a" | "ogg" => FileKind::Audio,
        "doc" | "docx" | "pdf" | "txt" | "rtf" | "xls" | "xlsx" | "ppt" | "pptx" => {
            FileKind::Document
        }
        "zip" | "7z" | "rar" | "tar" | "gz" => FileKind::Archive,
        "exe" | "msi" | "bat" | "cmd" => FileKind::Program,
        _ => FileKind::Other,
    }
}
