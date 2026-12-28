use super::render::{full_row, label, line};
use super::*;
use crate::note_station::review::Comparison;
use std::time::SystemTime;
use ui::label::LabelForeground;

const PAGE_LINES: usize = 12;
const COLUMN_PADDING: f32 = 56.;
const GLYPH_WIDTH: f32 = 15.;
const SECONDS_PER_MINUTE: u64 = 60;
const SECONDS_PER_HOUR: u64 = 3600;
const SECONDS_PER_DAY: u64 = 86400;

fn age(time: Option<SystemTime>) -> String {
    let Some(elapsed) = time.and_then(|t| t.elapsed().ok()) else { return String::new() };
    let secs = elapsed.as_secs();
    let value = if secs < SECONDS_PER_MINUTE {
        "刚刚".to_string()
    } else if secs < SECONDS_PER_HOUR {
        format!("{} 分钟前", secs / SECONDS_PER_MINUTE)
    } else if secs < SECONDS_PER_DAY {
        format!("{} 小时前", secs / SECONDS_PER_HOUR)
    } else {
        format!("{} 天前", secs / SECONDS_PER_DAY)
    };
    format!("  ·  {value}")
}

fn columns(view: &NotoraSettingsView) -> usize {
    ((view.form_rect.w / view.dpi - COLUMN_PADDING) / GLYPH_WIDTH).max(1.) as usize
}

fn chunks(text: &str, width: usize) -> Vec<String> {
    text.lines()
        .flat_map(|line| {
            let chars = line.chars().collect::<Vec<_>>();
            if chars.is_empty() {
                return vec![String::new()];
            }
            chars.chunks(width.max(1)).map(|slice| slice.iter().collect()).collect()
        })
        .collect()
}

pub(super) fn wrapped(view: &NotoraSettingsView, text: &str) -> Vec<FormRow> {
    chunks(text, columns(view))
        .into_iter()
        .map(|chunk| line(view, vec![label(&chunk, LabelStyle::default())]))
        .collect()
}

impl Editor {
    pub(super) fn finished(&self) -> Option<Entry> {
        let mut entry = self.entry.clone();
        if let Task::Conflict(_, Decision::Merge { text, .. }) = &mut entry.task {
            let body = self.lines.join("\n");
            if body.trim().is_empty() {
                return None;
            }
            *text = body.into();
        }
        Some(entry)
    }

    pub(super) fn edit(&mut self, command: Command, event: &ControlAction, snapshot: &SyncView) {
        let Task::Conflict(version, decision) = &mut self.entry.task else { return };
        match command {
            Command::Base => self.show_base = !self.show_base,
            Command::Decide(next) => *decision = next,
            Command::Merge => {
                let Some(review) =
                    snapshot.conflict_review.as_ref().filter(|r| r.latest == *version)
                else {
                    return;
                };
                let Some(comparison) = review.comparison.as_ref() else { return };
                if self.lines.is_empty() {
                    self.lines = comparison.merge_start.split('\n').map(str::to_owned).collect();
                }
                *decision =
                    Decision::Merge { text: Arc::from(""), expected: review.draft_revision };
                self.merge_page = 0;
            }
            Command::Line(index) => {
                if let ControlAction::TextEdited { value: TextPayload::Plain(text), .. } = event
                    && let Some(line) = self.lines.get_mut(index)
                {
                    line.clone_from(text)
                }
            }
            Command::Append => {
                self.merge_page = self.lines.len() / PAGE_LINES;
                self.lines.push(String::new());
            }
            Command::Page(Pane::Merge, page) => self.merge_page = page,
            Command::Page(Pane::Differences, page) => self.diff_page = page,
            Command::Page(Pane::Base, page) => self.base_page = page,
            _ => {}
        }
    }
}

impl IssueDraft {
    pub(super) fn compare(
        &mut self,
        view: &NotoraSettingsView,
        snapshot: &SyncView,
        editor: &Editor,
    ) -> Vec<FormSection> {
        let mut sections = Vec::new();
        let mut allowed = !snapshot.busy;
        let entry = &editor.entry;
        if let Task::Conflict(version, choice) = &entry.task {
            let Some(review) = snapshot
                .conflict_review
                .as_ref()
                .filter(|r| r.latest == *version && r.state.is_current())
            else {
                let message = if snapshot.busy {
                    "正在读取两个版本…"
                } else {
                    "版本已变化或读取失败，请返回列表重新比较。"
                };
                return vec![view.schema().section(
                    &entry.title,
                    message,
                    vec![line(
                        view,
                        vec![self.button(view, Command::List, "返回列表", false, true)],
                    )],
                )];
            };
            let Some(comparison) = &review.comparison else { return vec![] };
            sections.push(self.differences(view, editor, comparison));
            if let Some(reason) = review.local_resolution_block {
                sections.push(view.schema().section("暂时无法处理", &reason.to_string(), vec![]));
                allowed = false;
            } else {
                let choices = snapshot.choices(&version.object_id);
                let mut controls = vec![];
                for decision in &choices {
                    let task = Task::Conflict(version.clone(), decision.clone());
                    let selected = choice == decision;
                    let select = self.check(Command::Decide(decision.clone()), selected);
                    let action = self.button(
                        view,
                        Command::Decide(decision.clone()),
                        task.label(),
                        selected,
                        true,
                    );
                    let mut row = vec![select, action];
                    if !super::render::compact(view) {
                        row.push(label(task.effect(), LabelStyle::form_description()));
                    }
                    controls.push(line(view, row));
                }
                if choices.contains(&Decision::Local) {
                    let merge = matches!(choice, Decision::Merge { .. });
                    controls.push(line(
                        view,
                        vec![
                            self.check(Command::Merge, merge),
                            self.button(view, Command::Merge, "手动合并", merge, true),
                            label("编辑合并稿并同步到两端", LabelStyle::form_description()),
                        ],
                    ));
                    if merge {
                        controls.extend(self.edit_lines(view, editor));
                    }
                }
                sections.push(view.schema().section(
                    "保留哪个版本？",
                    entry.task.effect(),
                    controls,
                ));
            }
            allowed &= snapshot.connected;
        } else {
            let rows = if let Task::Restore(files) = &entry.task {
                files.iter().flat_map(|file| wrapped(view, &file.name)).collect()
            } else {
                vec![]
            };
            sections.push(view.schema().section(&entry.title, entry.task.effect(), rows));
        }
        let valid = allowed
            && (!matches!(entry.task, Task::Conflict(_, Decision::Merge { .. }))
                || editor.lines.iter().any(|line| !line.trim().is_empty()));
        let add = if self.selected.contains_key(&entry.note_id) {
            "更新所选方案"
        } else {
            "加入批量"
        };
        let actions = line(
            view,
            vec![
                self.button(view, Command::Add, add, false, valid),
                self.button(view, Command::Single, "仅处理这篇", true, valid),
            ],
        );
        let summary = if !snapshot.connected && !matches!(entry.task, Task::Restore(_)) {
            "登录群晖后可核对并执行。"
        } else {
            "下一步先预览，其他勾选会保留。"
        };
        sections.push(view.schema().section(entry.task.label(), summary, vec![actions]));
        sections
    }

    fn differences(
        &mut self,
        view: &NotoraSettingsView,
        editor: &Editor,
        comparison: &Comparison,
    ) -> FormSection {
        let mut rows = vec![];
        let local = format!("本机版{}", age(comparison.local_modified));
        let remote = format!("群晖版{}", age(comparison.remote_modified));
        rows.push(line(
            view,
            vec![
                label(&local, LabelStyle::form_row_title()),
                label(&remote, LabelStyle::form_row_title()),
            ],
        ));
        let differences = &comparison.differences;
        let accent = LabelStyle {
            foreground: LabelForeground::Explicit(view.settings_theme.application.accent_text),
            ..LabelStyle::default()
        };
        let width = (columns(view) / 2).max(1);
        for (left, right) in differences.iter().skip(editor.diff_page * PAGE_LINES).take(PAGE_LINES)
        {
            let a = chunks(left, width);
            let b = chunks(right, width);
            for index in 0..a.len().max(b.len()).max(1) {
                let text = |v: &[String]| v.get(index).cloned().unwrap_or_default();
                rows.push(line(
                    view,
                    vec![label(&text(&a), accent.clone()), label(&text(&b), LabelStyle::default())],
                ));
            }
        }
        if differences.is_empty() {
            rows.extend(wrapped(view, "未发现可见文字差异，请核对原件格式、附件和位置。"))
        }
        rows.extend(self.pages(view, Pane::Differences, editor.diff_page, differences.len()));
        if let Some(base) = &comparison.base {
            rows.push(line(
                view,
                vec![self.button(
                    view,
                    Command::Base,
                    if editor.show_base {
                        "收起上次同步内容"
                    } else {
                        "查看上次同步内容"
                    },
                    false,
                    true,
                )],
            ));
            if editor.show_base {
                let original = chunks(base, columns(view));
                rows.extend(
                    original
                        .iter()
                        .skip(editor.base_page * PAGE_LINES)
                        .take(PAGE_LINES)
                        .map(|chunk| line(view, vec![label(chunk, LabelStyle::default())])),
                );
                rows.extend(self.pages(view, Pane::Base, editor.base_page, original.len()));
            }
        }
        if let Task::Conflict(version, _) = &editor.entry.task {
            rows.push(line(
                view,
                vec![self.button(
                    view,
                    Command::Advanced(version.object_id.clone()),
                    "查看完整快照与历史",
                    false,
                    !view.input.sync.busy,
                )],
            ));
        }
        let sub = format!("{} 处差异 · 时间仅供参考", differences.len());
        view.schema().section(&editor.entry.title, &sub, rows)
    }

    fn edit_lines(&mut self, view: &NotoraSettingsView, editor: &Editor) -> Vec<FormRow> {
        let mut rows = Vec::new();
        for (index, text) in
            editor.lines.iter().enumerate().skip(editor.merge_page * PAGE_LINES).take(PAGE_LINES)
        {
            let id = self.register(Command::Line(index));
            let mut input = settings_text_box(id, view.form_rect.w / view.dpi);
            let name = format!("合并稿第 {} 行", index + 1);
            input.set_accessibility_label(Some(name.clone()));
            input.set_placeholder(&name);
            input.set_text(text);
            rows.push(full_row(view, Box::new(input)));
        }
        rows.extend(self.pages(view, Pane::Merge, editor.merge_page, editor.lines.len()));
        rows.push(line(view, vec![self.button(view, Command::Append, "追加一行", false, true)]));
        rows
    }

    fn pages(
        &mut self,
        view: &NotoraSettingsView,
        pane: Pane,
        page: usize,
        total: usize,
    ) -> Vec<FormRow> {
        if total <= PAGE_LINES {
            return vec![];
        }
        let previous = self.button(
            view,
            Command::Page(pane, page.saturating_sub(1)),
            "上一页",
            false,
            page > 0,
        );
        let next = self.button(
            view,
            Command::Page(pane, page + 1),
            "下一页",
            false,
            (page + 1) * PAGE_LINES < total,
        );
        let position = format!("第 {} / {} 页", page + 1, total.div_ceil(PAGE_LINES));
        vec![line(view, vec![previous, label(&position, LabelStyle::form_description()), next])]
    }
}
