use crate::list::{ListItem, ListItemIndicator, ListItemKind};
use crate::search_bar::SearchBarSnapshot;
use crate::sidebar::{SidebarHeaderLayout, SidebarSettingsInput, SidebarWidgetInput};
use crate::tab_bar::TabInfo;
use crate::tree_list::{TreeListInput, TreeRowEditorInput, TreeRowInput};
use crate::{DrawList, Event, EventCtx, KeyCode, LayoutCtx, Modifiers, MouseButton};
use crate::{
    NoopMeasure, PaintCtx, Rect, Settings, TextMeasure, Theme, UiMetrics, Widget, WidgetAction,
};

pub(crate) use crate::theme::test_theme as default_theme;

pub(crate) const DEFAULT_DPI: f32 = 1.0;

pub(crate) fn default_metrics(dpi: f32) -> UiMetrics {
    UiMetrics::from_settings(&Settings::new(), dpi)
}

pub(crate) fn layout_context<'a>(
    theme: &'a Theme,
    measure: &'a mut dyn TextMeasure,
    dpi: f32,
) -> LayoutCtx<'a> {
    LayoutCtx { ui_measure: None, measure, theme, dpi }
}

pub(crate) fn layout_widget(widget: &mut impl Widget, rect: Rect, theme: &Theme, dpi: f32) {
    widget.set_rect(rect, &mut layout_context(theme, &mut NoopMeasure, dpi));
}

pub(crate) struct CharWidthMeasure;

impl TextMeasure for CharWidthMeasure {
    fn measure(&mut self, text: &str, font_size: f32) -> f32 {
        text.chars().map(|character| crate::core::text_util::char_width(character, font_size)).sum()
    }
}

pub(crate) fn paint_with_shaper(widget: &impl Widget, theme: &Theme, dpi: f32) -> DrawList {
    let mut shaper = shaping::Shaper::new().expect("widget paint test requires fonts");
    let mut list = DrawList::new();
    let mut context = PaintCtx::new(&mut list, theme, dpi);
    context.shaper = Some(&mut shaper);
    widget.paint(&mut context);
    list
}

pub(crate) fn paint_widget(widget: &impl Widget, theme: &Theme, dpi: f32) -> DrawList {
    let mut list = DrawList::new();
    widget.paint(&mut PaintCtx::new(&mut list, theme, dpi));
    list
}

pub(crate) struct WidgetDriver<'a, 'theme, W: Widget> {
    widget: &'a mut W,
    context: &'a mut EventCtx<'theme>,
}

type ClickActions = (Option<WidgetAction>, Option<WidgetAction>);

impl<'a, 'theme, W: Widget> WidgetDriver<'a, 'theme, W> {
    pub(crate) fn new(widget: &'a mut W, context: &'a mut EventCtx<'theme>) -> Self {
        Self { widget, context }
    }

    pub(crate) fn mouse_down(&mut self, (px, py): (f32, f32)) -> Option<WidgetAction> {
        self.widget.on_event(&Event::MouseDown { px, py, button: MouseButton::Left }, self.context)
    }

    pub(crate) fn mouse_up(&mut self, (px, py): (f32, f32)) -> Option<WidgetAction> {
        self.widget.on_event(&Event::MouseUp { px, py, button: MouseButton::Left }, self.context)
    }

    pub(crate) fn click(&mut self, position: (f32, f32)) -> ClickActions {
        (self.mouse_down(position), self.mouse_up(position))
    }

    pub(crate) fn double_click(&mut self, position: (f32, f32)) -> [ClickActions; 2] {
        [self.click(position), self.click(position)]
    }

    pub(crate) fn hover(&mut self, (px, py): (f32, f32)) -> Option<WidgetAction> {
        self.widget.on_event(&Event::MouseMove { px, py }, self.context)
    }

    pub(crate) fn press(&mut self, key: KeyCode, modifiers: Modifiers) -> Option<WidgetAction> {
        self.widget.on_event(&Event::KeyDown(key, modifiers), self.context)
    }

    pub(crate) fn scroll(&mut self, (px, py): (f32, f32), dy: f32) -> Option<WidgetAction> {
        self.widget.on_event(&Event::Wheel { dx: 0.0, dy, px, py }, self.context)
    }
}

pub(crate) struct SidebarInputBuilder(SidebarWidgetInput);

impl SidebarInputBuilder {
    pub(crate) fn new(tabs: Vec<TabInfo>, active_index: Option<usize>) -> Self {
        const WINDOW_SIZE: (f32, f32) = (1200.0, 800.0);
        Self(SidebarWidgetInput {
            tabs,
            active_index,
            header_layout: SidebarHeaderLayout::Inline,
            screen_size_px: WINDOW_SIZE,
            metrics: default_metrics(DEFAULT_DPI),
            settings: SidebarSettingsInput::default(),
        })
    }

    pub(crate) fn header(mut self, layout: SidebarHeaderLayout) -> Self {
        self.0.header_layout = layout;
        self
    }

    pub(crate) fn screen_size(mut self, size_px: (f32, f32)) -> Self {
        self.0.screen_size_px = size_px;
        self
    }

    pub(crate) fn dpi(mut self, dpi: f32) -> Self {
        self.0.metrics = default_metrics(dpi);
        self
    }

    pub(crate) fn build(self) -> SidebarWidgetInput {
        self.0
    }
}

pub(crate) struct ListItemBuilder(ListItem);

impl ListItemBuilder {
    pub(crate) fn new(label: &str) -> Self {
        Self(ListItem { label: label.into(), ..ListItem::default() })
    }

    pub(crate) fn closeable(mut self) -> Self {
        self.0.closeable = true;
        self
    }

    pub(crate) fn kind(mut self, kind: ListItemKind) -> Self {
        self.0.kind = kind;
        self
    }

    pub(crate) fn indicator(mut self, indicator: ListItemIndicator) -> Self {
        self.0.indicator = indicator;
        self
    }

    pub(crate) fn pinned(mut self) -> Self {
        self.0.pinned = true;
        self
    }

    pub(crate) fn build(self) -> ListItem {
        self.0
    }
}

pub(crate) struct SearchBarInputBuilder(SearchBarSnapshot);

impl SearchBarInputBuilder {
    pub(crate) fn visible(query: &str) -> Self {
        Self(SearchBarSnapshot {
            query: query.into(),
            visible: true,
            ..SearchBarSnapshot::default()
        })
    }

    pub(crate) fn match_count(mut self, count: usize) -> Self {
        self.0.match_count = count;
        self
    }

    pub(crate) fn current_match(mut self, index: usize) -> Self {
        self.0.current_match = index;
        self
    }

    pub(crate) fn replace(mut self, query: &str) -> Self {
        self.0.replace_mode = true;
        self.0.replace_query = query.into();
        self
    }

    pub(crate) fn focus_replace(mut self, focused: bool) -> Self {
        self.0.focus_replace = focused;
        self
    }

    pub(crate) fn build(self) -> SearchBarSnapshot {
        self.0
    }
}

pub(crate) struct TreeListInputBuilder(TreeListInput);

impl TreeListInputBuilder {
    pub(crate) fn new(rows: Vec<TreeRowInput>) -> Self {
        Self(TreeListInput { rows, ..TreeListInput::default() })
    }

    pub(crate) fn editor(mut self, editor: TreeRowEditorInput) -> Self {
        self.0.editor = Some(editor);
        self
    }

    pub(crate) fn scroll_offset(mut self, offset_px: f32) -> Self {
        self.0.scroll_offset_px = offset_px;
        self
    }

    pub(crate) fn build(self) -> TreeListInput {
        self.0
    }
}
