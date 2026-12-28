use super::*;
use ui::button::{ButtonMetrics, ButtonStyle};
use ui::checkbox::Checkbox;
use ui::core::Widget;
use ui::inline_group::{CrossAlignment, InlineChild, InlineGroup};

const CHECK_SIZE: f32 = 20.0;
const ACTION_HEIGHT: f32 = 32.0;
const NARROW_WIDTH: f32 = 480.0;

pub(super) fn compact(view: &NotoraSettingsView) -> bool {
    view.form_rect.w < NARROW_WIDTH * view.dpi
}

pub(super) fn full_row(view: &NotoraSettingsView, control: Box<dyn Widget>) -> FormRow {
    let mut style = view.schema().row_style();
    style.min_height_logical = view.row_height_logical();
    let inset = (style.min_height_logical - ACTION_HEIGHT) * 0.5;
    style.padding_logical[0] = inset;
    style.padding_logical[2] = inset;
    style.responsive_threshold_logical = 0.;
    style.label_width_logical = 0.;
    style.column_gap_logical = 0.;
    settings_form_row("", None, control, style)
}

pub(super) fn line(view: &NotoraSettingsView, children: Vec<InlineChild>) -> FormRow {
    full_row(view, Box::new(InlineGroup::new(children).with_alignment(CrossAlignment::Center)))
}

pub(super) fn label(text: &str, style: LabelStyle) -> InlineChild {
    InlineChild::flex(Box::new(Label::new(text, style)), 1.)
}

impl IssueDraft {
    pub(super) fn button(
        &mut self,
        view: &NotoraSettingsView,
        command: Command,
        text: &str,
        primary: bool,
        enabled: bool,
    ) -> InlineChild {
        let theme = view.settings_theme.application;
        let id = self.register(command);
        let mut button = SettingsActionButton::new(id, text, enabled).build(theme);
        if primary {
            button.set_style(ButtonStyle {
                background: theme.accent,
                foreground: theme.on_accent,
                border: theme.accent,
                hover_background: theme.accent,
                pressed_background: theme.accent,
                ..ButtonStyle::action(theme)
            });
        }
        InlineChild::fixed(Box::new(button), ButtonMetrics::text_width(text.chars().count()))
            .with_cross_size(ACTION_HEIGHT)
    }

    pub(super) fn check(&mut self, command: Command, checked: bool) -> InlineChild {
        InlineChild::fixed(Box::new(Checkbox::new(self.register(command), checked)), CHECK_SIZE)
            .with_cross_size(CHECK_SIZE)
    }

    fn group(
        &mut self,
        view: &NotoraSettingsView,
        items: &[&Entry],
        name: &str,
        expandable: bool,
    ) -> FormRow {
        let selected = items.iter().filter(|e| self.selected.contains_key(&e.note_id)).count();
        let ids = items.iter().map(|e| e.note_id).collect();
        let mut controls = vec![
            self.check(Command::Select(ids), selected == items.len()),
            label(
                &format!("{name}  ·  {selected}/{} 篇", items.len()),
                LabelStyle::form_row_title(),
            ),
        ];
        if expandable {
            controls.push(self.button(
                view,
                Command::Expand,
                if self.expanded { "收起" } else { "查看明细" },
                false,
                true,
            ));
        }
        line(view, controls)
    }

    fn entry_row(&mut self, view: &NotoraSettingsView, entry: &Entry) -> FormRow {
        let id = entry.note_id;
        let selected = self.selected.get(&id);
        let conflict = matches!(entry.task, Task::Conflict(..));
        let action = if conflict { "比较版本" } else { "单篇处理" };
        let status = match selected {
            Some(plan) => plan.task.label(),
            None if conflict => "待比较",
            None => entry.task.label(),
        };
        let mut controls = vec![
            self.check(Command::Select(vec![id]), selected.is_some()),
            label(&entry.title, LabelStyle::form_row_title()),
        ];
        if !compact(view) {
            controls.push(label(status, LabelStyle::form_description()));
        }
        controls.push(self.button(
            view,
            Command::Inspect(id),
            action,
            false,
            !view.input.sync.busy,
        ));
        line(view, controls)
    }

    fn bulk_choices(&mut self, view: &NotoraSettingsView, snapshot: &SyncView) -> Vec<FormRow> {
        let selected: Vec<_> = self
            .selected
            .values()
            .filter_map(|e| match &e.task {
                Task::Conflict(v, _) => Some(snapshot.choices(&v.object_id)),
                _ => None,
            })
            .collect();
        let Some(first) = selected.first() else { return vec![] };
        let buttons: Vec<_> = first
            .iter()
            .filter(|c| selected.iter().all(|choices| choices.contains(c)))
            .map(|c| {
                let text = match c {
                    Decision::Both => "两份都保留",
                    Decision::LocalCopy => "保留本机副本",
                    Decision::Local => "用本机版",
                    Decision::Remote => "用群晖版",
                    _ => unreachable!(),
                };
                self.button(view, Command::Bulk(c.clone()), text, false, true)
            })
            .collect();
        let mut rows = Vec::new();
        if !compact(view) {
            let mut controls = vec![label(
                &format!("统一设置 {} 篇", selected.len()),
                LabelStyle::form_description(),
            )];
            controls.extend(buttons);
            rows.push(line(view, controls));
        } else {
            for button in buttons {
                rows.push(line(
                    view,
                    vec![label("统一设置", LabelStyle::form_description()), button],
                ));
            }
        }
        rows
    }

    pub(super) fn list(
        &mut self,
        view: &NotoraSettingsView,
        snapshot: &SyncView,
    ) -> Vec<FormSection> {
        let entries = snapshot.review_entries();
        self.selected.retain(|id, plan| {
            entries.iter().any(|entry| entry.note_id == *id && plan.task.same_target(&entry.task))
        });
        let (conflicts, safe): (Vec<_>, Vec<_>) =
            entries.iter().partition(|e| matches!(e.task, Task::Conflict(..)));
        let mut rows = Vec::new();
        let total = entries.len();
        let selected = self.selected.len();
        if total > 0 {
            let ids = entries.iter().map(|e| e.note_id).collect();
            let mut controls = vec![
                self.check(Command::Select(ids), selected == total),
                label(&format!("全选  ·  已选 {selected} 篇"), LabelStyle::form_row_title()),
            ];
            if selected != 0 {
                controls.push(self.button(
                    view,
                    Command::Selected,
                    &format!("预览所选 {selected} 篇"),
                    true,
                    !snapshot.busy,
                ));
            } else if !safe.is_empty() {
                controls.push(self.button(
                    view,
                    Command::Safe,
                    "预览自动处理",
                    true,
                    !snapshot.busy,
                ));
            }
            rows.push(line(view, controls));
        }
        let limit = (self.pages + 1) * RESULTS_PAGE_SIZE;
        if !conflicts.is_empty() {
            rows.push(self.group(view, &conflicts, "两端都有修改", false));
            rows.extend(self.bulk_choices(view, snapshot));
            let replacements = self.selected.values().filter(|e| e.task.replaces()).count();
            if replacements > 0 {
                rows.extend(super::compare::wrapped(
                    view,
                    &format!("将替换 {replacements} 篇的内容，请在预览中核对替换方向。"),
                ));
            }
            for entry in conflicts.iter().take(limit) {
                rows.push(self.entry_row(view, entry));
            }
        }
        if !safe.is_empty() {
            rows.push(self.group(view, &safe, "可自动处理", true));
            if self.expanded {
                for entry in safe.iter().take(limit) {
                    rows.push(self.entry_row(view, entry));
                }
            }
        }
        if conflicts.len() > limit || self.expanded && safe.len() > limit {
            rows.push(line(view, vec![self.button(view, Command::More, "加载更多", false, true)]));
        }
        if selected != 0 {
            rows.push(line(
                view,
                vec![
                    label("确认前可逐篇调整", LabelStyle::form_description()),
                    self.button(
                        view,
                        Command::Selected,
                        &format!("预览所选 {selected} 篇"),
                        true,
                        !snapshot.busy,
                    ),
                ],
            ));
        }
        rows.push(line(view, vec![self.button(view, Command::History, "处理记录", false, true)]));
        let title = if total == 0 {
            "没有待处理的笔记".to_string()
        } else {
            format!("{total} 篇笔记待处理")
        };
        vec![view.schema().section(&title, "点击比较版本处理单篇，或勾选多篇统一设置。", rows)]
    }

    pub(super) fn confirm(
        &mut self,
        view: &NotoraSettingsView,
        snapshot: &SyncView,
        batch: &Batch,
        approved: bool,
    ) -> Vec<FormSection> {
        let mut sections = vec![];
        let total = batch.entries.len();
        let active = snapshot.review_entries();
        let current = batch
            .entries
            .iter()
            .all(|e| active.iter().any(|a| a.note_id == e.note_id && a.task.same_target(&e.task)));
        let needs_network = batch.entries.iter().any(|e| !matches!(e.task, Task::Restore(_)));
        let requires_approval = batch.entries.iter().any(|e| e.task.replaces());
        let blocked = if !current {
            Some("笔记已变化，请返回重新比较。")
        } else if needs_network && !snapshot.connected {
            Some("请先登录群晖。")
        } else if snapshot.phase == SyncPhase::Paused {
            Some("同步已暂停，请先继续同步。")
        } else {
            None
        };
        let mut rows = Vec::new();
        for entry in &batch.entries {
            rows.push(line(
                view,
                vec![
                    label(&entry.title, LabelStyle::form_row_title()),
                    label(entry.task.label(), LabelStyle::form_row_title()),
                ],
            ));
            rows.extend(super::compare::wrapped(view, entry.task.effect()));
            match &entry.task {
                Task::Conflict(_, Decision::Merge { text, .. }) => {
                    rows.extend(super::compare::wrapped(view, text))
                }
                Task::Restore(files) => {
                    for file in files {
                        rows.extend(super::compare::wrapped(view, &file.name));
                    }
                }
                _ => {}
            }
        }
        sections.push(view.schema().section(
            &format!("确认处理 {total} 篇笔记？"),
            "只处理以下笔记。有新修改时跳过该篇，继续处理其余笔记。",
            rows,
        ));
        let mut controls = Vec::new();
        if requires_approval {
            controls.push(line(
                view,
                vec![
                    self.check(Command::Approve, approved),
                    label("已核对替换方向，同意保留快照后替换", LabelStyle::form_row_title()),
                ],
            ));
        }
        let available = blocked.is_none() && !snapshot.busy && (!requires_approval || approved);
        controls.push(line(
            view,
            vec![
                self.button(view, Command::Back, "返回修改", false, true),
                self.button(view, Command::Apply, &format!("确认处理 {total} 篇"), true, available),
            ],
        ));
        sections.push(view.schema().section(
            "执行前核对",
            blocked.unwrap_or("原版本可从同步记录查看。"),
            controls,
        ));
        sections
    }

    pub(super) fn results(
        &mut self,
        view: &NotoraSettingsView,
        snapshot: &SyncView,
        id: Option<Uuid>,
    ) -> Vec<FormSection> {
        let report = snapshot.review.report.as_deref().filter(|r| Some(r.id) == id);
        let outcomes = match id {
            None => snapshot.review.history.as_slice(),
            Some(_) => report.map_or(&[][..], |r| r.outcomes.as_slice()),
        };
        let mut rows = Vec::new();
        let remaining = snapshot.review_entries();
        let done = outcomes.iter().filter(|o| o.result.is_ok()).count();
        let heading = match (id, report) {
            (None, _) => "处理记录".to_owned(),
            (_, Some(r)) if snapshot.busy => {
                format!("正在处理 · {}/{} 篇", outcomes.len(), r.total)
            }
            (_, Some(r)) => format!("已完成 {done} 篇 · 未完成 {} 篇", r.total - done),
            _ => "正在核对处理结果".to_owned(),
        };
        for outcome in outcomes {
            if id.is_some() && !snapshot.busy {
                self.selected.remove(&outcome.note_id);
            }
            let mut row = vec![
                label(&outcome.title, LabelStyle::form_row_title()),
                label(outcome.action, LabelStyle::form_description()),
            ];
            if outcome.result.is_err() && remaining.iter().any(|e| e.note_id == outcome.note_id) {
                row.push(self.button(
                    view,
                    Command::Inspect(outcome.note_id),
                    "重新核对",
                    false,
                    !snapshot.busy,
                ));
            }
            rows.push(line(view, row));
            let message = match &outcome.result {
                Ok(s) => s.clone(),
                Err(e) => format!("未完成 · {e}"),
            };
            rows.extend(super::compare::wrapped(view, &message));
            if id.is_none()
                && let Some(original) = &outcome.original
            {
                let buttons = [
                    (ConflictDocumentKind::Local, "处理前的本机版"),
                    (ConflictDocumentKind::Remote, "处理前的群晖版"),
                ]
                .map(|(document, title)| {
                    self.button(
                        view,
                        Command::Original(original.clone(), document),
                        title,
                        false,
                        !snapshot.busy,
                    )
                });
                if compact(view) {
                    rows.extend(buttons.map(|button| line(view, vec![button])));
                } else {
                    rows.push(line(view, buttons.into()));
                }
            }
        }
        if !snapshot.busy {
            let mut actions = vec![];
            if id.is_some() {
                actions.push(self.button(view, Command::History, "处理记录", false, true));
            }
            actions.push(self.button(view, Command::List, "返回列表", true, true));
            rows.push(line(view, actions));
        }
        let subtitle = if id.is_none() {
            "本次连接期间的处理结果，可打开处理前的快照。"
        } else {
            &snapshot.message
        };
        vec![view.schema().section(&heading, subtitle, rows)]
    }
}
