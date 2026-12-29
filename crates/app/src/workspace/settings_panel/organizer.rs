//! Rule editor and preview-first transactions for the Strata organizer.

use std::path::{Path, PathBuf};

use gpui::{App, ClickEvent, Context, Entity, Render, SharedString, Window, div, prelude::*, px};
use strata_journal::{
    CollisionPolicy, DryRunReport, JournalStore, OpKind, OperationPlan, PlanStep, RollbackReport,
    apply_plan, dry_run_plan, rollback_tx,
};
use strata_organize::{
    Action, Condition, FileFact, FileKind, Join, NameOp, PlanContext, ProtectedPaths, Rule,
    RulesFile, plan,
};
use strata_win::cloud_guard;

use crate::components::{Button, ButtonVariant, Checkbox};
use crate::text_input::TextInput;
use crate::theme;

enum Pending {
    Apply(OperationPlan, DryRunReport),
    Undo(RollbackReport),
}

/// State and rendering for Settings › File Organizer.
pub(super) struct Page {
    rules_path: PathBuf,
    rules: RulesFile,
    name: Entity<TextInput>,
    folder: Entity<TextInput>,
    extensions: Entity<TextInput>,
    destination: Entity<TextInput>,
    subfolders: bool,
    automatic: bool,
    pending: Option<Pending>,
    busy: bool,
    status: String,
}

impl Page {
    pub(super) fn new(cx: &mut Context<Self>) -> Self {
        let settings_path = crate::paths::settings_file()
            .unwrap_or_else(|| std::env::temp_dir().join("Arke").join("settings.json"));
        let rules_path = settings_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("organizer.json");
        let (rules, status) = match RulesFile::load(&rules_path) {
            strata_organize::LoadOutcome::Loaded(rules) => (rules, String::new()),
            strata_organize::LoadOutcome::Missing => (RulesFile::default(), String::new()),
            strata_organize::LoadOutcome::Corrupt { reason, .. } => (
                RulesFile::default(),
                format!("Could not read organizer rules: {reason}"),
            ),
            strata_organize::LoadOutcome::Unreadable { reason } => (
                RulesFile::default(),
                format!("Could not read organizer rules: {reason}"),
            ),
        };
        let automatic = rules.auto_enabled;
        Self {
            rules_path,
            rules,
            name: cx.new(|cx| TextInput::new("Rule name", cx).key_stop()),
            folder: cx.new(|cx| TextInput::new("Watched folder (absolute path)", cx).key_stop()),
            extensions: cx
                .new(|cx| TextInput::new("Extensions, for example pdf,docx", cx).key_stop()),
            destination: cx.new(|cx| {
                TextInput::new("Destination template, for example Sorted\\{kind}", cx).key_stop()
            }),
            subfolders: false,
            automatic,
            pending: None,
            busy: false,
            status,
        }
    }

    fn text(input: &Entity<TextInput>, cx: &App) -> String {
        input.read(cx).committed_text().trim().to_owned()
    }

    fn save_rules(&mut self, cx: &mut Context<Self>) {
        self.rules.auto_enabled = self.automatic;
        match self.rules.save(&self.rules_path) {
            Ok(()) => self.status = "Organizer rules saved.".into(),
            Err(error) => self.status = format!("Could not save organizer rules: {error}"),
        }
        cx.notify();
    }

    fn save_rule(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let rule = Rule {
            name: Self::text(&self.name, cx),
            folder: PathBuf::from(Self::text(&self.folder, cx)),
            subfolders: self.subfolders,
            join: Join::All,
            conditions: vec![Condition::Name {
                op: NameOp::Wildcard,
                text: Self::text(&self.extensions, cx)
                    .split(|c: char| c == ',' || c.is_whitespace())
                    .filter(|part| !part.is_empty())
                    .map(|extension| format!("*.{}", extension.trim_start_matches('.')))
                    .collect::<Vec<_>>()
                    .join(";"),
            }],
            action: Action::MoveToTemplate {
                template: Self::text(&self.destination, cx),
            },
            auto: self.automatic,
            ..Rule::default()
        };
        if let Err(problem) = rule.validate() {
            self.status = problem.text().to_owned();
            cx.notify();
            return;
        }
        self.rules.add(rule);
        self.save_rules(cx);
    }

    fn remove_rule(&mut self, id: u32, cx: &mut Context<Self>) {
        self.rules.remove(id);
        self.save_rules(cx);
    }

    fn plan_rule(&mut self, id: u32, cx: &mut Context<Self>) {
        let Some(rule) = self.rules.rule(id).cloned() else {
            return;
        };
        self.busy = true;
        self.pending = None;
        self.status = "Building a preview…".into();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { build_preview(&rule) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok((operation, report)) => {
                        this.status = format!("{} planned file operation(s).", report.steps.len());
                        this.pending = Some(Pending::Apply(operation, report));
                    }
                    Err(error) => this.status = format!("Could not build preview: {error}"),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn undo_preview(&mut self, cx: &mut Context<Self>) {
        self.busy = true;
        self.status = "Checking the latest transaction for drift…".into();
        cx.notify();
        let store = journal_store(&self.rules_path);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    rollback_tx(&store, None, true, false, false, &|path| {
                        cloud_guard::inspect_path(path).is_placeholder()
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(report) => {
                        this.status = format!(
                            "Undo preview: {} change(s) can be reversed.",
                            report.reversed_steps
                        );
                        this.pending = Some(Pending::Undo(report));
                    }
                    Err(error) => this.status = format!("Could not preview undo: {error}"),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_pending(&mut self, cx: &mut Context<Self>) {
        let Some(Pending::Apply(operation, _)) = self.pending.take() else {
            return;
        };
        self.busy = true;
        self.status = "Applying the reviewed plan…".into();
        cx.notify();
        let store = journal_store(&self.rules_path);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    apply_plan(&operation, &store, false, &|path| {
                        cloud_guard::inspect_path(path).is_placeholder()
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.status = match result {
                    Ok(record) => format!("Applied and journaled transaction {}.", record.tx_id),
                    Err(error) => format!("Apply stopped safely: {error}"),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_undo(&mut self, cx: &mut Context<Self>) {
        let Some(Pending::Undo(report)) = self.pending.take() else {
            return;
        };
        if report.paused_on_conflict {
            self.status = format!(
                "Undo paused: {} file(s) changed after the operation.",
                report.conflicts.len()
            );
            cx.notify();
            return;
        }
        let store = journal_store(&self.rules_path);
        let tx_id = report.tx_id;
        self.busy = true;
        self.status = "Undoing the reviewed transaction…".into();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    rollback_tx(&store, Some(&tx_id), false, false, false, &|path| {
                        cloud_guard::inspect_path(path).is_placeholder()
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.status = match result {
                    Ok(report) if report.paused_on_conflict => {
                        format!("Undo paused: {} file(s) changed.", report.conflicts.len())
                    }
                    Ok(report) => format!("Undid {} file operation(s).", report.reversed_steps),
                    Err(error) => format!("Undo stopped safely: {error}"),
                };
                cx.notify();
            });
        })
        .detach();
    }
}

fn journal_store(rules_path: &Path) -> JournalStore {
    JournalStore::new(rules_path.with_file_name("organizer-journal.jsonl"))
}

fn build_preview(rule: &Rule) -> Result<(OperationPlan, DryRunReport), String> {
    let mut facts = Vec::new();
    collect_facts(&rule.folder, rule.subfolders, &mut facts)?;
    let protected = ProtectedPaths::from_env();
    let exists = |path: &Path| path.exists();
    let context = PlanContext::new(
        unix_ms(std::time::SystemTime::now()).unwrap_or_default(),
        classify_extension,
        &exists,
        &protected,
    );
    let planned = plan(std::slice::from_ref(rule), &facts, &context);
    let steps = planned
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
    let operation = OperationPlan::new(format!("File Organizer: {}", rule.name), true, steps);
    let report = dry_run_plan(&operation, false, &|path| {
        cloud_guard::inspect_path(path).is_placeholder()
    });
    Ok((operation, report))
}

fn collect_facts(folder: &Path, recurse: bool, facts: &mut Vec<FileFact>) -> Result<(), String> {
    for entry in std::fs::read_dir(folder).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path).map_err(|error| error.to_string())?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            if recurse {
                collect_facts(&path, true, facts)?;
            }
            continue;
        }
        if !metadata.is_file() {
            continue;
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
        let mut fact = FileFact::new(&path, metadata.len(), modified, created, classify(&path));
        fact.hidden = path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('.'));
        facts.push(fact);
    }
    Ok(())
}

fn unix_ms(time: std::time::SystemTime) -> Option<i64> {
    time.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
}

fn classify(path: &Path) -> FileKind {
    classify_extension(
        path.extension()
            .and_then(|ext| ext.to_str())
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

impl Render for Page {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let name = crate::components::field(&self.name, window, cx)
            .flex_1()
            .min_w_0();
        let folder = crate::components::field(&self.folder, window, cx)
            .flex_1()
            .min_w_0();
        let extensions = crate::components::field(&self.extensions, window, cx)
            .flex_1()
            .min_w_0();
        let destination = crate::components::field(&self.destination, window, cx)
            .flex_1()
            .min_w_0();
        let view = cx.entity().downgrade();
        let subfolders_view = view.clone();
        let mut rows = vec![
            div()
                .flex()
                .flex_col()
                .gap(theme::s_8())
                .child(name)
                .child(folder)
                .child(extensions)
                .child(destination)
                .child(
                    Checkbox::new(
                        "organizer-subfolders",
                        "Include files in subfolders",
                        self.subfolders,
                    )
                    .key_stop()
                    .on_toggle(move |on, _, cx| {
                        let _ = subfolders_view.update(cx, |this, cx| {
                            this.subfolders = on;
                            cx.notify();
                        });
                    }),
                )
                .child(
                    Checkbox::new(
                        "organizer-auto",
                        "Enable automatic sorting in the background",
                        self.automatic,
                    )
                    .key_stop()
                    .on_toggle(move |on, _, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.automatic = on;
                            this.save_rules(cx);
                        });
                    }),
                )
                .child(
                    Button::new("organizer-save-rule", "Save rule")
                        .variant(ButtonVariant::Primary)
                        .key_stop()
                        .on_click(cx.listener(Page::save_rule)),
                )
                .into_any_element(),
        ];
        rows.push(div().h(px(1.)).bg(theme::line()).into_any_element());
        for rule in &self.rules.rules {
            let id = rule.id;
            let view = cx.entity().downgrade();
            rows.push(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::s_8())
                    .p(theme::s_12())
                    .rounded(theme::r_8())
                    .bg(theme::card())
                    .child(div().flex_1().min_w_0().child(format!(
                        "{} — {}",
                        rule.name,
                        rule.folder.display()
                    )))
                    .child(
                        Button::new(SharedString::from(format!("organizer-plan-{id}")), "Plan")
                            .key_stop()
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.plan_rule(id, cx)
                            })),
                    )
                    .child(
                        Button::new(
                            SharedString::from(format!("organizer-remove-{id}")),
                            "Remove",
                        )
                        .key_stop()
                        .on_click(move |_, _, cx| {
                            let _ = view.update(cx, |this, cx| this.remove_rule(id, cx));
                        }),
                    )
                    .into_any_element(),
            );
        }
        let undo = Button::new("organizer-undo", "Review latest Undo")
            .key_stop()
            .disabled(self.busy)
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.undo_preview(cx)));
        let status = div()
            .text_color(theme::text_muted())
            .child(self.status.clone());
        let content = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .children(rows)
            .child(undo)
            .child(status);
        content
            .relative()
            .when(self.busy, |element| element.opacity(0.7))
            .children(self.pending.as_ref().map(|pending| self.modal(pending, cx)))
    }
}

impl Page {
    fn modal(&self, pending: &Pending, cx: &mut Context<Self>) -> gpui::Div {
        let (title, detail) = match pending {
            Pending::Apply(_, report) => (
                "Review organizer plan",
                format!(
                    "{} operations, {} conflicts, {} cloud placeholders blocked",
                    report.steps.len(),
                    report.has_conflicts as u8,
                    report.has_cloud_blocked as u8
                ),
            ),
            Pending::Undo(report) => (
                "Review Undo",
                format!(
                    "{} operation(s) to reverse; {} drift conflict(s)",
                    report.reversed_steps,
                    report.conflicts.len()
                ),
            ),
        };
        let blocked = match pending {
            Pending::Apply(_, report) => {
                report.steps.is_empty() || report.has_conflicts || report.has_cloud_blocked
            }
            Pending::Undo(report) => report.paused_on_conflict || report.reversed_steps == 0,
        };
        let view = cx.entity().downgrade();
        let preview_rows = match pending {
            Pending::Apply(_, report) => report
                .steps
                .iter()
                .map(|step| {
                    format!(
                        "{:?}: {} → {} ({:?}){}",
                        step.kind,
                        step.src.display(),
                        step.effective_dst
                            .as_deref()
                            .unwrap_or_else(|| step
                                .planned_dst
                                .as_deref()
                                .unwrap_or(Path::new("(no destination)")))
                            .display(),
                        step.status,
                        step.reason
                            .as_deref()
                            .map(|reason| format!(" — {reason}"))
                            .unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>(),
            Pending::Undo(report) => report
                .conflicts
                .iter()
                .map(|conflict| {
                    format!(
                        "{}: {:?} — {}",
                        conflict.path.display(),
                        conflict.kind,
                        conflict.detail
                    )
                })
                .collect::<Vec<_>>(),
        };
        let preview = div()
            .max_h(px(280.))
            .overflow_y_hidden()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .children(preview_rows.into_iter().map(|row| {
                div()
                    .p(theme::s_8())
                    .rounded(theme::r_8())
                    .bg(theme::card())
                    .text_size(theme::fs_12())
                    .child(row)
            }));
        let confirm = match pending {
            Pending::Apply(_, _) => Button::new("organizer-confirm-review", "Confirm")
                .variant(ButtonVariant::Primary)
                .disabled(blocked)
                .key_stop()
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.apply_pending(cx))),
            Pending::Undo(_) => Button::new("organizer-confirm-review", "Confirm Undo")
                .variant(ButtonVariant::Primary)
                .disabled(blocked)
                .key_stop()
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.apply_undo(cx))),
        };
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(gpui::rgba(0x00000088))
            .child(
                div()
                    .w(px(620.))
                    .max_w_full()
                    .p(theme::s_20())
                    .rounded(theme::r_12())
                    .bg(theme::paper())
                    .shadow(theme::elev_3())
                    .flex()
                    .flex_col()
                    .gap(theme::s_12())
                    .child(div().text_size(theme::fs_20()).child(title))
                    .child(div().text_color(theme::text_muted()).child(detail))
                    .child(preview)
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(theme::s_8())
                            .child(
                                Button::new("organizer-cancel-review", "Cancel")
                                    .key_stop()
                                    .on_click(move |_, _, cx| {
                                        let _ = view.update(cx, |this, cx| {
                                            this.pending = None;
                                            cx.notify();
                                        });
                                    }),
                            )
                            .child(confirm),
                    ),
            )
    }
}
