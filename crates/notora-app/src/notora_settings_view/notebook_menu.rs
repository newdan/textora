use ui::WidgetId;
use ui::core::{Dock, Event, EventCtx, KeyCode, LayoutCtx, PaintCtx, Rect, Widget, WidgetAction};
use ui::list::{ListAction, ListItem, ListStyle, ListWidget, Orientation};
use ui::scrollbar::{SCROLLBAR_RESERVE_PX, ScrollbarAction, ScrollbarWidget};

use crate::note_station::SyncAction;

const NOTEBOOK_OPTIONS_ID: WidgetId = WidgetId(0x6e73_796e_0000_0014);
const DISPLAYED_ROWS: usize = 8;
const MINIMUM_WIDTH_LOGICAL: f32 = 280.0;
const ANCHOR_GAP_LOGICAL: f32 = 4.0;

pub(super) struct NotebookOption {
    pub label: String,
    pub selected: bool,
    pub action: Option<SyncAction>,
}

pub(super) enum NotebookMenuEvent {
    Continue,
    Cancel,
    Select(usize),
}

pub(super) struct NotebookMenu {
    options: Vec<NotebookOption>,
    list: ListWidget,
    scrollbar: ScrollbarWidget,
    scrollbar_rect: Rect,
    rect: Rect,
    row_height: f32,
    scroll: f32,
    reveal_focus: bool,
}

impl NotebookMenu {
    pub fn new(options: Vec<NotebookOption>) -> Self {
        let mut list = ListWidget::new(ListStyle::default(), Orientation::Vertical)
            .with_id(NOTEBOOK_OPTIONS_ID);
        list.set_accessibility_label(Some("群晖笔记本选项".into()));
        list.set_items(
            options
                .iter()
                .map(|option| ListItem {
                    label: option.label.clone(),
                    is_active: option.selected,
                    ..ListItem::default()
                })
                .collect(),
        );
        list.set_active(options.iter().position(|option| option.selected).or(Some(0)));
        list.set_keyboard_focus(Some(NOTEBOOK_OPTIONS_ID));
        // The actual selection is carried by ListItem::is_active.
        list.set_active(None);
        Self {
            options,
            list,
            scrollbar: ScrollbarWidget::vertical(),
            scrollbar_rect: Rect::ZERO,
            rect: Rect::ZERO,
            row_height: 0.0,
            scroll: 0.0,
            reveal_focus: true,
        }
    }

    pub fn layout(&mut self, anchor: Rect, area: Rect, context: &mut LayoutCtx<'_>) {
        let style = ListStyle::from_theme(context.theme);
        self.row_height = style.row_h_logical * context.dpi;
        let gap = ANCHOR_GAP_LOGICAL * context.dpi;
        let below = (area.bottom() - anchor.bottom() - gap).max(0.0);
        let above = (anchor.y - gap - area.y).max(0.0);
        let preferred = self.options.len().min(DISPLAYED_ROWS) as f32 * self.row_height;
        let open_below = below >= preferred || below >= above;
        let height = preferred.min(if open_below { below } else { above });
        let width = (MINIMUM_WIDTH_LOGICAL * context.dpi).max(anchor.w).min(area.w);
        let x = (anchor.right() - width).clamp(area.x, area.right() - width);
        let y = if open_below { anchor.bottom() + gap } else { anchor.y - gap - height };
        self.rect = Rect::new(x, y, width, height);
        if self.reveal_focus {
            self.scroll_to_focus();
        }
        self.update_scroll(self.scroll);
        self.list.set_style(style);
        self.list.set_rect(Rect::new(0.0, 0.0, width, height), context);
        let scrollbar_width = if self.content_height() > height {
            (SCROLLBAR_RESERVE_PX * context.dpi).min(width)
        } else {
            0.0
        };
        self.scrollbar_rect =
            Rect::new(self.rect.right() - scrollbar_width, y, scrollbar_width, height);
        self.scrollbar.set_rect(Rect::new(0.0, 0.0, scrollbar_width, height), context);
    }

    pub fn paint(&self, context: &mut PaintCtx<'_>) {
        context.with_offset(self.rect.x, self.rect.y, |context| self.list.paint(context));
        context.with_offset(self.scrollbar_rect.x, self.scrollbar_rect.y, |context| {
            self.scrollbar.paint(context);
        });
        context.list.stroke_rounded(
            self.rect,
            context.theme.application_theme().divider,
            context.theme.control_metrics().compact_corner_radius_logical * context.dpi,
            context.dpi.max(1.0),
        );
    }

    pub fn route_event(&mut self, event: &Event, context: &mut EventCtx<'_>) -> NotebookMenuEvent {
        match event {
            Event::InteractionCancel | Event::KeyDown(KeyCode::Escape | KeyCode::Tab, _) => {
                return NotebookMenuEvent::Cancel;
            }
            Event::MouseDown { px, py, .. } if !self.rect.contains(*px, *py) => {
                return NotebookMenuEvent::Cancel;
            }
            Event::Wheel { dy, px, py, .. } => {
                if self.rect.contains(*px, *py) {
                    self.update_scroll(self.scroll - dy);
                }
                return NotebookMenuEvent::Continue;
            }
            _ => {}
        }
        if self.route_scrollbar_event(event, context) {
            return NotebookMenuEvent::Continue;
        }
        let local = Dock::to_local(event, self.rect.x, self.rect.y);
        let action = self.list.on_event(&local, context);
        if let Some(WidgetAction::List(ListAction::Selected(index))) = action {
            return NotebookMenuEvent::Select(index);
        }
        if matches!(event, Event::KeyDown(..)) {
            self.reveal_focus = true;
        }
        NotebookMenuEvent::Continue
    }

    pub fn take_action(&mut self, index: usize) -> Option<SyncAction> {
        self.options.get_mut(index)?.action.take()
    }

    fn route_scrollbar_event(&mut self, event: &Event, context: &mut EventCtx<'_>) -> bool {
        let local = Dock::to_local(event, self.scrollbar_rect.x, self.scrollbar_rect.y);
        let Some(WidgetAction::Scrollbar(action)) = self.scrollbar.on_event(&local, context) else {
            return false;
        };
        match action {
            ScrollbarAction::DragTo(position) => self.update_scroll(position as f32),
            ScrollbarAction::PageUp => self.update_scroll(self.scroll - self.rect.h),
            ScrollbarAction::PageDown => self.update_scroll(self.scroll + self.rect.h),
            ScrollbarAction::StartDrag
            | ScrollbarAction::EndDrag
            | ScrollbarAction::HoverChanged(_) => {}
        }
        true
    }

    fn scroll_to_focus(&mut self) {
        if let Some(index) = self.list.focused_index() {
            let top = index as f32 * self.row_height;
            self.scroll = self.scroll.clamp((top + self.row_height - self.rect.h).min(top), top);
        }
        self.reveal_focus = false;
    }

    fn update_scroll(&mut self, offset: f32) {
        let maximum = (self.content_height() - self.rect.h).max(0.0);
        self.scroll = offset.clamp(0.0, maximum);
        self.list.set_scroll_offset(self.scroll);
        self.scrollbar.set_pixel_input(
            self.rect.h.into(),
            self.content_height().into(),
            self.scroll.into(),
        );
    }

    fn content_height(&self) -> f32 {
        self.options.len() as f32 * self.row_height
    }
}

#[cfg(test)]
mod tests {
    use ui::{Modifiers, MouseButton, NoopMeasure};

    use super::*;

    #[test]
    fn notebook_menu_scrolls_to_the_last_option_and_allows_mouse_selection() {
        let option_count = DISPLAYED_ROWS * 3;
        let mut menu = NotebookMenu::new(
            (0..option_count)
                .map(|index| NotebookOption {
                    label: format!("同名笔记本 · {index}"),
                    selected: index == 0,
                    action: Some(SyncAction::SelectNotebook(index.to_string())),
                })
                .collect(),
        );
        let theme = ui::theme::test_theme();
        let mut measure = NoopMeasure;
        let mut layout =
            LayoutCtx { measure: &mut measure, ui_measure: None, theme: &theme, dpi: 1.0 };
        let area = Rect::new(0.0, 0.0, 420.0, 400.0);
        let anchor = Rect::new(170.0, 20.0, 200.0, 32.0);
        menu.layout(anchor, area, &mut layout);
        assert!(menu.rect.h < option_count as f32 * menu.row_height);
        assert_eq!(menu.rect.right(), anchor.right());

        let mut context = EventCtx::new(&theme, 1.0);
        let px = menu.rect.x + menu.rect.w * 0.5;
        let py = menu.rect.bottom() - menu.row_height * 0.5;
        assert!(matches!(
            menu.route_event(&Event::Wheel { dx: 0.0, dy: -1000.0, px, py }, &mut context),
            NotebookMenuEvent::Continue
        ));
        assert!(menu.scroll > 0.0);
        menu.route_event(&Event::MouseDown { px, py, button: MouseButton::Left }, &mut context);
        let NotebookMenuEvent::Select(index) =
            menu.route_event(&Event::MouseUp { px, py, button: MouseButton::Left }, &mut context)
        else {
            panic!("点击应确认滚动后可见的选项");
        };
        assert_eq!(
            menu.take_action(index),
            Some(SyncAction::SelectNotebook((option_count - 1).to_string()))
        );
        assert!(matches!(
            menu.route_event(&Event::KeyDown(KeyCode::Escape, Modifiers::NONE), &mut context),
            NotebookMenuEvent::Cancel
        ));
    }
}
