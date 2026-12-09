//! 编辑区文档头部：标题草稿、时间/保存状态、星标、加密状态和删除入口。

use crate::core::stack::{Align, Stack};
use crate::core::widget::{ControlAction, TextPayload, WidgetId};
use crate::core::{
    Event, EventCtx, KeyCode, LayoutCtx, Modifiers, MouseButton, PaintCtx, Rect, Widget,
    WidgetAction,
};
use crate::widgets::button::{ButtonStyle, ButtonVisualState};
use crate::widgets::icon::draw_icon;
use crate::widgets::text_box::{TextBox, TextBoxChrome};
use crate::widgets::tooltip::TooltipHint;
use std::any::Any;

const HEADER_ACTION_SIZE_LOGICAL: f32 = 24.0;
const HEADER_ACTION_GAP_LOGICAL: f32 = 6.0;
const HEADER_META_GAP_LOGICAL: f32 = 12.0;
const HEADER_META_FONT_SIZE_LOGICAL: f32 = 11.0;
const HEADER_MINIMUM_TITLE_WIDTH_LOGICAL: f32 = 120.0;
const HEADER_TITLE_HEIGHT_LOGICAL: f32 = 32.0;
const HEADER_TOP_PADDING_LOGICAL: f32 = 8.0;
const HEADER_TITLE_PADDING_LOGICAL: f32 = 8.0;
const HEADER_COMPACT_HEIGHT_THRESHOLD_LOGICAL: f32 = 48.0;
const HEADER_COMPACT_WIDTH_THRESHOLD_LOGICAL: f32 = 420.0;
const HEADER_TITLE_FONT_SIZE_LOGICAL: f32 = 22.0;

pub const EDITOR_HEADER_TITLE_ID: WidgetId = WidgetId(10_001);
pub const EDITOR_HEADER_STAR_ID: WidgetId = WidgetId(10_002);
pub const EDITOR_HEADER_DELETE_ID: WidgetId = WidgetId(10_003);
pub const EDITOR_HEADER_CANCEL_TITLE_ID: WidgetId = WidgetId(10_004);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EncryptionStatusInput {
    #[default]
    Unencrypted,
    Encrypted,
    Hidden,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditorHeaderInput {
    pub title: String,
    pub title_editable: bool,
    pub created_at_text: String,
    pub modified_at_text: String,
    pub save_status_text: String,
    pub starred: bool,
    pub star_enabled: bool,
    pub encryption: EncryptionStatusInput,
    pub delete_visible: bool,
    pub delete_enabled: bool,
    pub compact: bool,
}

pub struct EditorHeaderWidget {
    input: EditorHeaderInput,
    background: Option<[f32; 4]>,
    rect: Rect,
    title_box: TextBox,
    star_rect: Rect,
    delete_rect: Rect,
    encryption_rect: Rect,
    metadata_rect: Rect,
    hovered_star: bool,
    hovered_delete: bool,
}

impl EditorHeaderWidget {
    pub fn new() -> Self {
        let mut title_box = TextBox::with_id(EDITOR_HEADER_TITLE_ID);
        title_box.set_chrome(TextBoxChrome::Seamless);
        title_box.set_font_size_logical(HEADER_TITLE_FONT_SIZE_LOGICAL);
        title_box.set_leading_content_inset_logical(HEADER_TITLE_PADDING_LOGICAL);
        title_box.set_placeholder("无标题");
        Self {
            input: EditorHeaderInput::default(),
            background: None,
            rect: Rect::ZERO,
            title_box,
            star_rect: Rect::ZERO,
            delete_rect: Rect::ZERO,
            encryption_rect: Rect::ZERO,
            metadata_rect: Rect::ZERO,
            hovered_star: false,
            hovered_delete: false,
        }
    }

    pub fn set_input(&mut self, input: EditorHeaderInput) {
        if !self.title_box.is_focused() {
            self.title_box.sync_text(&input.title);
        }
        self.input = input;
    }

    /// 容器可将头部融入所属内容区域；未设置时沿用导航底色。
    pub fn set_background(&mut self, background: [f32; 4]) {
        self.background = Some(background);
    }

    pub fn title_text(&self) -> &str {
        self.title_box.text()
    }

    pub fn title_is_focused(&self) -> bool {
        self.title_box.is_focused()
    }

    pub fn focused_ime_cursor_rect(&self) -> Option<Rect> {
        self.title_box.is_focused().then(|| self.title_box.ime_cursor_rect())
    }

    pub fn set_title_blink_visible(&mut self, visible: bool) {
        self.title_box.set_blink(visible);
    }

    pub fn next_title_cursor_blink_at(&self) -> Option<std::time::Instant> {
        self.title_box.next_cursor_blink_at()
    }

    pub fn advance_title_cursor_blink(&mut self, now: std::time::Instant) -> bool {
        self.title_box.advance_cursor_blink(now)
    }

    pub fn handle_event(
        &mut self,
        event: &Event,
        context: &mut EventCtx<'_>,
    ) -> Option<ControlAction> {
        let WidgetAction::Control(control) = self.handle_widget_event(event, context)? else {
            return None;
        };
        Some(control)
    }

    fn handle_widget_event(
        &mut self,
        event: &Event,
        context: &mut EventCtx<'_>,
    ) -> Option<WidgetAction> {
        if let Event::KeyDown(KeyCode::Escape, Modifiers { .. }) = event
            && self.title_box.is_focused()
        {
            self.title_box.set_text(&self.input.title);
            self.title_box.set_focus(false);
            return Some(WidgetAction::Control(ControlAction::Activated {
                id: EDITOR_HEADER_CANCEL_TITLE_ID,
            }));
        }

        if let Event::MouseMove { px, py } = event {
            self.hovered_star = self.input.star_enabled && self.star_rect.contains(*px, *py);
            self.hovered_delete = self.input.delete_visible
                && self.input.delete_enabled
                && self.delete_rect.contains(*px, *py);
            if self.hovered_star || self.hovered_delete {
                context.cursor_hint = Some(winit::window::CursorIcon::Pointer);
                return None;
            }
        }

        if let Event::MouseDown { px, py, button: MouseButton::Left } = event {
            if self.input.star_enabled && self.star_rect.contains(*px, *py) {
                return Some(WidgetAction::Control(ControlAction::Activated {
                    id: EDITOR_HEADER_STAR_ID,
                }));
            }
            if self.input.delete_visible
                && self.input.delete_enabled
                && self.delete_rect.contains(*px, *py)
            {
                return Some(WidgetAction::Control(ControlAction::Activated {
                    id: EDITOR_HEADER_DELETE_ID,
                }));
            }
            if self.encryption_rect.contains(*px, *py) {
                return None;
            }
        }

        if !self.input.title_editable && self.title_box.hit_event(event) {
            return None;
        }
        let action = self.title_box.on_event(event, context)?;
        if let WidgetAction::Control(ControlAction::TextCommitted {
            id: EDITOR_HEADER_TITLE_ID,
            value,
        }) = &action
            && let Some(title) = text_payload_string(value)
        {
            self.input.title = title;
        }
        Some(action)
    }
}

impl Default for EditorHeaderWidget {
    fn default() -> Self {
        Self::new()
    }
}

impl Widget for EditorHeaderWidget {
    fn set_rect(&mut self, rect: Rect, ctx: &mut LayoutCtx) {
        self.rect = Rect::new(0.0, 0.0, rect.w, rect.h);
        let dpi = ctx.dpi;
        let horizontal_padding = crate::layout::reading_content_inset(self.rect.w, dpi);
        let action_size = (HEADER_ACTION_SIZE_LOGICAL * dpi).min(self.rect.h);
        let action_gap = HEADER_ACTION_GAP_LOGICAL * dpi;
        let encryption_width = match self.input.encryption {
            EncryptionStatusInput::Encrypted | EncryptionStatusInput::Unencrypted => action_size,
            EncryptionStatusInput::Hidden => 0.0,
        };
        let full_metadata_width =
            ctx.measure.measure(&self.summary_metadata_text(), HEADER_META_FONT_SIZE_LOGICAL * dpi);
        let mut compact = self.input.compact
            || rect.h / dpi <= HEADER_COMPACT_HEIGHT_THRESHOLD_LOGICAL
            || rect.w / dpi <= HEADER_COMPACT_WIDTH_THRESHOLD_LOGICAL;
        if !compact {
            let trailing_width = trailing_action_width(
                self.input.delete_visible,
                self.input.star_enabled,
                encryption_width,
                action_size,
                action_gap,
            );
            let title_row_width =
                horizontal_padding * 2.0 + HEADER_MINIMUM_TITLE_WIDTH_LOGICAL * dpi;
            let metadata_row_width = horizontal_padding * 2.0
                + full_metadata_width
                + HEADER_META_GAP_LOGICAL * dpi
                + trailing_width;
            let required_width = title_row_width.max(metadata_row_width);
            compact = rect.w < required_width;
        }
        self.input.compact = compact;
        let title_y = (HEADER_TOP_PADDING_LOGICAL * dpi).min((self.rect.h - action_size).max(0.0));
        let title_height =
            (HEADER_TITLE_HEIGHT_LOGICAL * dpi).min((self.rect.h - title_y - action_size).max(0.0));
        let second_row_y = title_y + title_height;
        let title_x = horizontal_padding;
        let title_width = (self.rect.w - horizontal_padding * 2.0).max(0.0);
        let title_padding = (HEADER_TITLE_PADDING_LOGICAL * dpi).min(horizontal_padding);
        self.title_box.set_leading_content_inset_logical(title_padding / dpi);
        self.title_box.set_rect(
            Rect::new(
                title_x - title_padding,
                title_y,
                title_width + title_padding * 2.0,
                title_height,
            ),
            ctx,
        );

        let mut actions = Stack::Horizontal.reverse_cursor(
            Rect::new(0.0, second_row_y, self.rect.right() - horizontal_padding, action_size),
            action_gap,
        );
        self.delete_rect = if self.input.delete_visible && !self.input.compact {
            actions.push(action_size, Align::Stretch)
        } else {
            Rect::ZERO
        };
        self.star_rect = if self.input.star_enabled {
            actions.push(action_size, Align::Stretch)
        } else {
            Rect::ZERO
        };
        self.encryption_rect = match self.input.encryption {
            EncryptionStatusInput::Encrypted | EncryptionStatusInput::Unencrypted => {
                actions.push(encryption_width, Align::Stretch)
            }
            EncryptionStatusInput::Hidden => Rect::ZERO,
        };

        let metadata_text = self.metadata_text();
        self.metadata_rect = if metadata_text.is_empty() {
            Rect::ZERO
        } else {
            let metadata_width = ctx
                .measure
                .measure(&metadata_text, HEADER_META_FONT_SIZE_LOGICAL * dpi)
                .min((actions.position() - title_x).max(0.0));
            Rect::new(title_x, second_row_y, metadata_width, action_size)
        };
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        if self.rect.w <= 0.0 || self.rect.h <= 0.0 {
            return;
        }
        ctx.list.fill(
            self.rect,
            self.background.unwrap_or(ctx.theme.application_theme().navigation_surface),
        );
        self.title_box.paint(ctx);

        let dpi = ctx.dpi;
        let metadata_text = self.metadata_text();
        if !metadata_text.is_empty() {
            let baseline = self.metadata_rect.y
                + self.metadata_rect.h * 0.5
                + HEADER_META_FONT_SIZE_LOGICAL * dpi * 0.35;
            ctx.list.cmds.push(crate::core::DrawCmd::PushClip(Rect::new(
                self.metadata_rect.x + ctx.list.offset.0,
                self.metadata_rect.y + ctx.list.offset.1,
                self.metadata_rect.w,
                self.metadata_rect.h,
            )));
            ctx.text(
                self.metadata_rect.x,
                baseline,
                HEADER_META_FONT_SIZE_LOGICAL * dpi,
                ctx.theme.palette.text_muted,
                &metadata_text,
            );
            ctx.list.cmds.push(crate::core::DrawCmd::PopClip);
        }

        self.paint_action_button(
            ctx,
            self.star_rect,
            self.hovered_star,
            "star",
            self.input.starred,
        );
        self.paint_action_button(ctx, self.delete_rect, self.hovered_delete, "trash-2", false);
        if self.encryption_rect.w > 0.0 {
            self.paint_action_button(
                ctx,
                self.encryption_rect,
                false,
                self.encryption_icon(),
                self.input.encryption == EncryptionStatusInput::Encrypted,
            );
        }
    }

    fn hit(&self, px: f32, py: f32) -> bool {
        self.rect.contains(px, py)
    }

    fn id(&self) -> Option<WidgetId> {
        Some(EDITOR_HEADER_TITLE_ID)
    }

    fn is_focusable(&self) -> bool {
        self.input.title_editable
    }

    fn set_keyboard_focus(&mut self, focused_id: Option<WidgetId>) {
        self.title_box.set_keyboard_focus(focused_id);
    }

    fn on_event(&mut self, event: &Event, context: &mut EventCtx) -> Option<WidgetAction> {
        self.handle_widget_event(event, context)
    }

    fn tooltip_at(&self, px: f32, py: f32) -> Option<TooltipHint> {
        if self.metadata_rect.contains(px, py) {
            return Some(TooltipHint {
                label: self.full_metadata_text(),
                target_rect: self.metadata_rect,
            });
        }
        if self.input.star_enabled && self.star_rect.contains(px, py) {
            let label = if self.input.starred { "取消星标" } else { "添加星标" };
            return Some(TooltipHint { label: label.to_owned(), target_rect: self.star_rect });
        }
        if self.input.delete_visible && self.delete_rect.contains(px, py) {
            return Some(TooltipHint {
                label: "移到回收站".to_owned(),
                target_rect: self.delete_rect,
            });
        }
        if self.encryption_rect.contains(px, py) {
            let label = match self.input.encryption {
                EncryptionStatusInput::Encrypted => "已加密",
                EncryptionStatusInput::Unencrypted => "未加密",
                EncryptionStatusInput::Hidden => return None,
            };
            return Some(TooltipHint {
                label: label.to_owned(),
                target_rect: self.encryption_rect,
            });
        }
        None
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

impl EditorHeaderWidget {
    fn encryption_icon(&self) -> &'static str {
        match self.input.encryption {
            EncryptionStatusInput::Encrypted => "lock",
            EncryptionStatusInput::Unencrypted => "lock-open",
            EncryptionStatusInput::Hidden => "",
        }
    }

    fn metadata_text(&self) -> String {
        if self.input.compact {
            return self.input.save_status_text.clone();
        }
        self.summary_metadata_text()
    }

    fn summary_metadata_text(&self) -> String {
        [self.input.modified_at_text.as_str(), self.input.save_status_text.as_str()]
            .into_iter()
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" · ")
    }

    fn full_metadata_text(&self) -> String {
        [
            self.input.created_at_text.as_str(),
            self.input.modified_at_text.as_str(),
            self.input.save_status_text.as_str(),
        ]
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
    }

    fn paint_action_button(
        &self,
        ctx: &mut PaintCtx,
        rect: Rect,
        hovered: bool,
        icon: &str,
        selected: bool,
    ) {
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        if hovered || selected {
            let hover_color = ButtonStyle::from_theme(ctx.theme)
                .background_color(ButtonVisualState::Hovered, ctx.global_alpha);
            ctx.list.fill_rounded(rect, hover_color, 6.0 * ctx.dpi);
        }
        let icon_size = 16.0 * ctx.dpi;
        let icon_color =
            if selected { ctx.theme.palette.accent_text } else { ctx.theme.palette.text_muted };
        draw_icon(
            ctx.list,
            icon,
            rect.x + (rect.w - icon_size) * 0.5,
            rect.y + (rect.h - icon_size) * 0.5,
            icon_size,
            icon_color,
        );
    }
}

fn trailing_action_width(
    delete_visible: bool,
    star_visible: bool,
    encryption_width: f32,
    action_size: f32,
    action_gap: f32,
) -> f32 {
    let mut width = 0.0;
    if delete_visible {
        width += action_size + action_gap;
    }
    if star_visible {
        width += action_size + action_gap;
    }
    if encryption_width > 0.0 {
        width += encryption_width + action_gap;
    }
    width
}

fn text_payload_string(payload: &TextPayload) -> Option<String> {
    match payload {
        TextPayload::Plain(value) => Some(value.clone()),
        TextPayload::Sensitive(_) => None,
    }
}

trait TextBoxEventSupport {
    fn hit_event(&self, event: &Event) -> bool;
}

impl TextBoxEventSupport for TextBox {
    fn hit_event(&self, event: &Event) -> bool {
        match event {
            Event::MouseMove { px, py } | Event::MouseDown { px, py, .. } => self.hit(*px, *py),
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::KeyCode;

    struct HeaderMeasure;

    impl crate::core::TextMeasure for HeaderMeasure {
        fn measure(&mut self, text: &str, font_size: f32) -> f32 {
            text.chars().count() as f32 * font_size * 0.6
        }
    }

    fn input() -> EditorHeaderInput {
        EditorHeaderInput {
            title: "原始标题".to_owned(),
            title_editable: true,
            created_at_text: "创建于 2026-08-03".to_owned(),
            modified_at_text: "修改于刚刚".to_owned(),
            save_status_text: "已保存".to_owned(),
            starred: false,
            star_enabled: true,
            encryption: EncryptionStatusInput::Unencrypted,
            delete_visible: true,
            delete_enabled: true,
            compact: false,
        }
    }

    #[test]
    fn selected_action_icon_uses_readable_accent_foreground() {
        use crate::core::paint::{DrawCmd, DrawList};

        let theme = crate::Theme::from_definition(&crate::theme::ThemeDefinition::default_light());
        let mut header = EditorHeaderWidget::new();
        header.set_input(EditorHeaderInput { starred: true, ..input() });
        let mut measure = HeaderMeasure;
        header.set_rect(
            Rect::new(0.0, 0.0, 640.0, 128.0),
            &mut LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 },
        );
        let mut draw_list = DrawList::new();
        header.paint(&mut PaintCtx::new(&mut draw_list, &theme, 1.0));

        let icon_color = draw_list
            .cmds
            .iter()
            .find_map(|command| match command {
                DrawCmd::FillTriangle { color, .. } => Some(*color),
                _ => None,
            })
            .expect("selected star icon must be painted");
        assert_eq!(icon_color, theme.palette.accent_text);
    }

    #[test]
    fn header_summary_keeps_creation_details_in_a_tooltip() {
        let mut header = EditorHeaderWidget::new();
        header.set_input(input());
        let theme = crate::theme::test_theme();
        let mut measure = HeaderMeasure;
        let mut context =
            LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };
        header.set_rect(Rect::new(0.0, 0.0, 640.0, 56.0), &mut context);
        assert_eq!(header.metadata_text(), "修改于刚刚 · 已保存");
        let hint = header
            .tooltip_at(header.metadata_rect.x + 1.0, header.metadata_rect.y + 1.0)
            .expect("metadata must expose complete timestamps");
        assert!(hint.label.contains("创建于 2026-08-03"));
        assert!(header.title_box.rect().bottom() <= header.metadata_rect.y);
        assert!(header.delete_rect.w > 0.0);
    }

    #[test]
    fn escape_cancels_title_draft_without_emitting_a_document_commit() {
        let mut header = EditorHeaderWidget::new();
        header.set_input(input());
        let theme = crate::theme::test_theme();
        let mut event_context = EventCtx::new(&theme, 1.0);

        header.set_keyboard_focus(Some(EDITOR_HEADER_TITLE_ID));
        let _ = header.handle_event(
            &Event::KeyDown(KeyCode::Char('x'), crate::core::Modifiers::NONE),
            &mut event_context,
        );
        let action = header.handle_event(
            &Event::KeyDown(KeyCode::Escape, crate::core::Modifiers::NONE),
            &mut event_context,
        );

        assert_eq!(header.title_text(), "原始标题");
        assert_eq!(action, Some(ControlAction::Activated { id: EDITOR_HEADER_CANCEL_TITLE_ID }));
    }

    #[test]
    fn focused_title_consumes_direction_keys_without_bubbling_to_the_editor() {
        let mut header = EditorHeaderWidget::new();
        header.set_input(input());
        header.set_keyboard_focus(Some(EDITOR_HEADER_TITLE_ID));
        let theme = crate::theme::test_theme();
        let mut event_context = EventCtx::new(&theme, 1.0);

        for key_code in [KeyCode::Left, KeyCode::Right, KeyCode::Up, KeyCode::Down] {
            assert_eq!(
                header.on_event(
                    &Event::KeyDown(key_code, crate::core::Modifiers::NONE),
                    &mut event_context,
                ),
                Some(WidgetAction::Consumed),
                "{key_code:?} should stay inside the focused title"
            );
        }
    }

    #[test]
    fn enter_commits_title_and_buttons_emit_only_their_stable_ids() {
        let mut header = EditorHeaderWidget::new();
        header.set_input(input());
        header.set_keyboard_focus(Some(EDITOR_HEADER_TITLE_ID));
        let theme = crate::theme::test_theme();
        let mut event_context = EventCtx::new(&theme, 1.0);

        let commit = header.handle_event(
            &Event::KeyDown(KeyCode::Enter, crate::core::Modifiers::NONE),
            &mut event_context,
        );
        assert!(matches!(
            commit,
            Some(ControlAction::TextCommitted { id: EDITOR_HEADER_TITLE_ID, .. })
        ));

        let mut measure = HeaderMeasure;
        let mut layout_context =
            LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };
        header.set_rect(Rect::new(0.0, 0.0, 640.0, 128.0), &mut layout_context);

        assert_eq!(
            header.handle_event(
                &Event::MouseDown {
                    px: header.star_rect.x + 2.0,
                    py: header.star_rect.y + 2.0,
                    button: MouseButton::Left,
                },
                &mut event_context,
            ),
            Some(ControlAction::Activated { id: EDITOR_HEADER_STAR_ID })
        );
        assert_eq!(
            header.handle_event(
                &Event::MouseDown {
                    px: header.delete_rect.x + 2.0,
                    py: header.delete_rect.y + 2.0,
                    button: MouseButton::Left,
                },
                &mut event_context,
            ),
            Some(ControlAction::Activated { id: EDITOR_HEADER_DELETE_ID })
        );
    }

    #[test]
    fn icon_actions_expose_state_aware_tooltips() {
        let mut header = EditorHeaderWidget::new();
        header.set_input(input());
        let theme = crate::theme::test_theme();
        let mut measure = HeaderMeasure;
        let mut layout_context =
            LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };
        header.set_rect(Rect::new(0.0, 0.0, 640.0, 128.0), &mut layout_context);

        for (rect, expected_label) in [
            (header.star_rect, "添加星标"),
            (header.delete_rect, "移到回收站"),
            (header.encryption_rect, "未加密"),
        ] {
            assert_eq!(
                header
                    .tooltip_at(rect.x + rect.w * 0.5, rect.y + rect.h * 0.5)
                    .map(|hint| hint.label),
                Some(expected_label.to_owned())
            );
        }

        let mut starred_input = input();
        starred_input.starred = true;
        starred_input.encryption = EncryptionStatusInput::Encrypted;
        header.set_input(starred_input);
        assert_eq!(
            header
                .tooltip_at(
                    header.star_rect.x + header.star_rect.w * 0.5,
                    header.star_rect.y + header.star_rect.h * 0.5,
                )
                .map(|hint| hint.label),
            Some("取消星标".to_owned())
        );
        assert_eq!(
            header
                .tooltip_at(
                    header.encryption_rect.x + header.encryption_rect.w * 0.5,
                    header.encryption_rect.y + header.encryption_rect.h * 0.5,
                )
                .map(|hint| hint.label),
            Some("已加密".to_owned())
        );
    }

    #[test]
    fn focused_title_box_paints_the_caret_after_the_first_click() {
        use crate::core::paint::{DrawCmd, DrawList};

        let mut header = EditorHeaderWidget::new();
        header.set_input(input());
        let theme = crate::theme::test_theme();
        let mut measure = HeaderMeasure;
        let mut layout_context =
            LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };
        header.set_rect(Rect::new(0.0, 0.0, 640.0, 128.0), &mut layout_context);
        let mut event_context = EventCtx::new(&theme, 1.0);
        let title_rect = header.title_box.rect();

        assert_eq!(
            header.handle_event(
                &Event::MouseDown {
                    px: title_rect.x + 4.0,
                    py: title_rect.y + title_rect.h * 0.5,
                    button: MouseButton::Left,
                },
                &mut event_context,
            ),
            Some(ControlAction::FocusRequested { id: EDITOR_HEADER_TITLE_ID })
        );

        header.set_keyboard_focus(Some(EDITOR_HEADER_TITLE_ID));
        assert!(header.title_is_focused());

        let mut draw_list = DrawList::new();
        let mut paint_context = PaintCtx::new(&mut draw_list, &theme, 1.0);
        header.title_box.paint(&mut paint_context);

        assert!(draw_list.cmds.iter().any(|command| {
            matches!(command, DrawCmd::FillRect { radius, .. } if *radius == 0.0)
        }));
    }

    #[test]
    fn focused_title_caret_follows_the_explicit_blink_visibility() {
        use crate::core::paint::{DrawCmd, DrawList};

        let mut header = EditorHeaderWidget::new();
        header.set_input(input());
        let theme = crate::theme::test_theme();
        let mut measure = HeaderMeasure;
        let mut layout_context =
            LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };
        header.set_rect(Rect::new(0.0, 0.0, 640.0, 128.0), &mut layout_context);
        header.set_keyboard_focus(Some(EDITOR_HEADER_TITLE_ID));

        header.set_title_blink_visible(true);
        let mut visible_draw_list = DrawList::new();
        let mut visible_paint_context = PaintCtx::new(&mut visible_draw_list, &theme, 1.0);
        header.title_box.paint(&mut visible_paint_context);
        assert!(visible_draw_list.cmds.iter().any(is_caret_command));

        header.set_title_blink_visible(false);
        let mut hidden_draw_list = DrawList::new();
        let mut hidden_paint_context = PaintCtx::new(&mut hidden_draw_list, &theme, 1.0);
        header.title_box.paint(&mut hidden_paint_context);
        assert!(!hidden_draw_list.cmds.iter().any(is_caret_command));

        fn is_caret_command(command: &DrawCmd) -> bool {
            matches!(command, DrawCmd::FillRect { radius, .. } if *radius == 0.0)
        }
    }

    #[test]
    fn focused_title_reports_its_preedit_cursor_rect() {
        let mut header = EditorHeaderWidget::new();
        header.set_input(input());
        header.set_keyboard_focus(Some(EDITOR_HEADER_TITLE_ID));
        let theme = crate::theme::test_theme();
        let mut measure = HeaderMeasure;
        let mut layout_context =
            LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };
        header.set_rect(Rect::new(0.0, 0.0, 640.0, 128.0), &mut layout_context);
        let mut event_context = EventCtx::new(&theme, 1.0);

        let _ = header.handle_event(
            &Event::ImePreedit { text: "拼音".to_owned(), cursor: Some((0, 6)) },
            &mut event_context,
        );
        header.set_rect(Rect::new(0.0, 0.0, 640.0, 128.0), &mut layout_context);

        let ime_rect = header
            .focused_ime_cursor_rect()
            .expect("focused title should expose the painted preedit cursor");
        assert_eq!(ime_rect, header.title_box.ime_cursor_rect());
        assert!(ime_rect.x > header.title_box.rect().x);
    }

    #[test]
    fn compact_header_keeps_save_star_and_encryption_but_moves_delete_out() {
        let mut header = EditorHeaderWidget::new();
        header.set_input(input());
        let theme = crate::theme::test_theme();
        let mut measure = crate::core::NoopMeasure;
        let mut layout_context =
            LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };

        header.set_rect(Rect::new(0.0, 0.0, 320.0, 56.0), &mut layout_context);

        assert!(header.input.compact);
        assert_eq!(header.delete_rect, Rect::ZERO);
        assert!(header.star_rect.w > 0.0);
        assert!(header.encryption_rect.w > 0.0);
        assert_eq!(header.metadata_text(), "已保存");
        assert!(header.title_box.rect().w >= 0.0);
    }

    #[test]
    fn trailing_layout_keeps_zero_height_placeholders_only_for_visible_actions() {
        let mut header = EditorHeaderWidget::new();
        let theme = crate::theme::test_theme();
        let mut measure = HeaderMeasure;
        let mut context =
            LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };
        let width = 320.0;
        let bounds = Rect::new(0.0, 0.0, width, 0.0);
        let right_edge = width - crate::layout::reading_content_inset(width, context.dpi);

        header.set_input(input());
        header.set_rect(bounds, &mut context);

        assert!(header.input.compact);
        assert_eq!(header.delete_rect, Rect::ZERO);
        assert_eq!(header.star_rect, Rect::new(right_edge, 0.0, 0.0, 0.0));
        assert_eq!(
            header.encryption_rect,
            Rect::new(right_edge - HEADER_ACTION_GAP_LOGICAL, 0.0, 0.0, 0.0)
        );

        header
            .set_input(EditorHeaderInput { encryption: EncryptionStatusInput::Hidden, ..input() });
        header.set_rect(bounds, &mut context);

        assert_eq!(header.star_rect, Rect::new(right_edge, 0.0, 0.0, 0.0));
        assert_eq!(header.encryption_rect, Rect::ZERO);
    }

    #[test]
    fn title_row_reserves_top_space_and_stays_close_to_metadata() {
        for dpi in [1.0, 2.0] {
            let mut header = EditorHeaderWidget::new();
            header.set_input(input());
            let theme = crate::theme::test_theme();
            let mut measure = HeaderMeasure;
            let mut context =
                LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi };
            header.set_rect(Rect::new(0.0, 0.0, 640.0 * dpi, 64.0 * dpi), &mut context);

            let title_rect = header.title_box.rect();
            assert_eq!(title_rect.y, 8.0 * dpi);
            assert_eq!(title_rect.h, 32.0 * dpi);
            assert_eq!(title_rect.bottom(), header.metadata_rect.y);
            assert!(header.metadata_rect.bottom() <= 64.0 * dpi);
        }
    }

    #[test]
    fn title_input_has_padding_without_shifting_the_reading_alignment() {
        for dpi in [1.0, 2.0] {
            let mut header = EditorHeaderWidget::new();
            header.set_input(EditorHeaderInput { title_editable: true, ..input() });
            header.title_box.sync_text("");
            header.set_keyboard_focus(Some(EDITOR_HEADER_TITLE_ID));
            let theme = crate::theme::test_theme();
            let mut measure = HeaderMeasure;
            let mut context =
                LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi };
            header.set_rect(Rect::new(0.0, 0.0, 640.0 * dpi, 64.0 * dpi), &mut context);

            let input_rect = header.title_box.rect();
            let caret_rect = header.title_box.ime_cursor_rect();
            assert!(caret_rect.x - input_rect.x >= 8.0 * dpi);
            assert!(input_rect.h >= 32.0 * dpi);
            assert_eq!(caret_rect.x, crate::layout::reading_content_inset(640.0 * dpi, dpi));
            assert!(input_rect.bottom() <= header.metadata_rect.y);
        }
    }

    #[test]
    fn wide_header_reserves_measured_metadata_space_before_trailing_actions() {
        let mut header = EditorHeaderWidget::new();
        header.set_input(input());
        let theme = crate::theme::test_theme();
        let mut measure = HeaderMeasure;
        let mut layout_context =
            LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };

        header.set_rect(Rect::new(0.0, 0.0, 760.0, 80.0), &mut layout_context);

        assert!(!header.input.compact);
        assert_eq!(header.title_box.rect().h, HEADER_TITLE_HEIGHT_LOGICAL);
        assert!(header.title_box.rect().bottom() <= header.metadata_rect.y);
        assert_eq!(
            header.title_box.rect().x + HEADER_TITLE_PADDING_LOGICAL,
            crate::layout::reading_content_inset(760.0, 1.0)
        );
        assert_eq!(
            header.title_box.rect().right(),
            760.0 - crate::layout::reading_content_inset(760.0, 1.0) + HEADER_TITLE_PADDING_LOGICAL
        );
        assert_eq!(header.metadata_rect.y, header.star_rect.y);
        assert!(header.metadata_rect.w > 0.0);
        assert!(
            header.metadata_rect.right() + HEADER_ACTION_GAP_LOGICAL <= header.encryption_rect.x
        );
    }

    #[test]
    fn header_background_matches_navigation_in_both_appearances() {
        use crate::core::paint::{DrawCmd, DrawList};

        for definition in [
            crate::theme::ThemeDefinition::default_light(),
            crate::theme::ThemeDefinition::default_dark(),
        ] {
            let theme = crate::theme::Theme::from_definition(&definition);
            let mut header = EditorHeaderWidget::new();
            header.set_input(input());
            let mut measure = HeaderMeasure;
            let mut layout_context =
                LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };
            let header_rect = Rect::new(0.0, 0.0, 760.0, 80.0);
            header.set_rect(header_rect, &mut layout_context);
            let mut draw_list = DrawList::new();
            header.paint(&mut PaintCtx::new(&mut draw_list, &theme, 1.0));

            assert!(matches!(
                draw_list.cmds.first(),
                Some(DrawCmd::FillRect { rect, color, .. })
                    if *rect == header_rect
                        && *color == theme.application_theme().navigation_surface
            ));
        }
    }

    #[test]
    fn idle_title_is_painted_without_an_input_border() {
        use crate::core::paint::{DrawCmd, DrawList};

        let mut header = EditorHeaderWidget::new();
        header.set_input(input());
        let theme = crate::theme::test_theme();
        let mut measure = HeaderMeasure;
        let mut layout_context =
            LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };
        header.set_rect(Rect::new(0.0, 0.0, 760.0, 80.0), &mut layout_context);
        let mut draw_list = DrawList::new();
        let mut paint_context = PaintCtx::new(&mut draw_list, &theme, 1.0);

        header.paint(&mut paint_context);

        assert!(
            !draw_list.cmds.iter().any(|command| matches!(command, DrawCmd::StrokeRect { .. }))
        );
    }

    #[test]
    fn encrypted_status_is_read_only_and_does_not_receive_focus_or_actions() {
        let mut encrypted_input = input();
        encrypted_input.title_editable = false;
        encrypted_input.encryption = EncryptionStatusInput::Encrypted;
        let mut header = EditorHeaderWidget::new();
        header.set_input(encrypted_input);
        assert!(!header.is_focusable());

        let theme = crate::theme::test_theme();
        let mut measure = crate::core::NoopMeasure;
        let mut layout_context =
            LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };
        header.set_rect(Rect::new(0.0, 0.0, 640.0, 56.0), &mut layout_context);
        let mut event_context = EventCtx::new(&theme, 1.0);

        assert_eq!(
            header.handle_event(
                &Event::MouseDown {
                    px: header.encryption_rect.x + 2.0,
                    py: header.encryption_rect.y + 2.0,
                    button: MouseButton::Left,
                },
                &mut event_context,
            ),
            None
        );
        assert_eq!(event_context.cursor_hint, None);
    }
}
