use crate::core::{LayoutCtx, Rect, Widget, WidgetId};
use crate::settings::ThemeMode;
use crate::theme::ApplicationTheme;
use crate::widgets::button::{Button, ButtonCollection, ButtonMetrics, ButtonStyle};
use crate::widgets::form::{FormRow, FormRowStyle, FormSection, FormSectionStyle};
use crate::widgets::inline_group::{CrossAlignment, InlineChild, InlineGroup, MainAlignment};
use crate::widgets::label::{Label, LabelStyle};
use crate::widgets::{switch::Switch, text_box::TextBox};

pub use super::types::{
    ValidationError, parse_font_family, parse_font_size, parse_line_height_ratio, parse_tab_width,
};

const CATEGORY_TOP_INSET: f32 = 12.0;
const CATEGORY_HORIZONTAL_INSET: f32 = 10.0;
const CATEGORY_HEIGHT: f32 = 34.0;
const CATEGORY_GAP: f32 = 4.0;
const TEXT_BOX_WIDTH: f32 = 200.0;
const CONTROL_HEIGHT: f32 = 32.0;
const SEGMENT_WIDTH: f32 = ButtonMetrics::text_width(4);
const THEME_SEGMENT_COUNT: f32 = 3.0;
const STACKED_ROW_HEIGHT: f32 = 120.0;
const ROW_COLUMN_GAP: f32 = 12.0;
const ROW_STACK_GAP: f32 = 8.0;
const ROW_VERTICAL_INSET: f32 = 10.0;
const ROW_HORIZONTAL_INSET: f32 = 16.0;
const SECTION_TITLE_GAP: f32 = 6.0;
const SECTION_DESCRIPTION_GAP: f32 = 14.0;
const SECTION_CORNER_RADIUS: f32 = 10.0;

#[derive(Clone, Copy)]
pub struct SettingsFormLayout {
    label_width_logical: f32,
}

impl SettingsFormLayout {
    pub const ROW_HEIGHT_LOGICAL: f32 = 64.0;

    pub const fn new(label_width_logical: f32) -> Self {
        Self { label_width_logical }
    }

    fn responsive_threshold(&self) -> f32 {
        self.label_width_logical + ROW_COLUMN_GAP + SEGMENT_WIDTH * THEME_SEGMENT_COUNT
    }

    pub fn row_style(&self) -> FormRowStyle {
        FormRowStyle {
            min_height_logical: Self::ROW_HEIGHT_LOGICAL,
            label_width_logical: self.label_width_logical,
            column_gap_logical: ROW_COLUMN_GAP,
            responsive_threshold_logical: self.responsive_threshold(),
            stack_gap_logical: ROW_STACK_GAP,
            padding_logical: [
                ROW_VERTICAL_INSET,
                ROW_HORIZONTAL_INSET,
                ROW_VERTICAL_INSET,
                ROW_HORIZONTAL_INSET,
            ],
        }
    }

    pub fn row_height(&self, form_width_logical: f32) -> f32 {
        if form_width_logical - ROW_HORIZONTAL_INSET * 2.0 < self.responsive_threshold() {
            STACKED_ROW_HEIGHT
        } else {
            Self::ROW_HEIGHT_LOGICAL
        }
    }
}

/// The row, section and theme settings used when rendering a product's field declarations.
pub struct SettingsSchema {
    layout: SettingsFormLayout,
    row_height: f32,
    theme: ApplicationTheme,
    description: LabelStyle,
}

impl SettingsSchema {
    pub fn new(
        layout: SettingsFormLayout,
        row_height_logical: f32,
        theme: ApplicationTheme,
    ) -> Self {
        Self {
            layout,
            row_height: row_height_logical,
            theme,
            description: LabelStyle::form_section_description(),
        }
    }
    pub fn with_description_style(mut self, description: LabelStyle) -> Self {
        self.description = description;
        self
    }
    pub fn row_style(&self) -> FormRowStyle {
        self.layout.row_style()
    }
    pub fn field(&self, field: SettingsFieldSpec<'_>) -> FormRow {
        field.build(self.row_style(), self.theme)
    }
    pub fn theme_mode(&self, ids: [WidgetId; 3], mode: ThemeMode) -> FormRow {
        theme_mode_field(ids, mode, self.row_style(), self.theme)
    }
    pub fn section(&self, title: &str, description: &str, rows: Vec<FormRow>) -> FormSection {
        SettingsSectionSpec::new(title, description)
            .with_description_style(self.description.clone())
            .build(rows, SettingsSectionSpec::standard_style(self.row_height))
    }
}

/// A bounded text input. The password path enables masking before setting a value.
pub struct SettingsTextField<'a> {
    id: WidgetId,
    label: &'a str,
    description: Option<&'a str>,
    placeholder: &'a str,
    max_bytes: usize,
}
impl<'a> SettingsTextField<'a> {
    pub const fn id(&self) -> WidgetId {
        self.id
    }
    pub const fn new(
        id: WidgetId,
        label: &'a str,
        description: Option<&'a str>,
        placeholder: &'a str,
        max_bytes: usize,
    ) -> Self {
        Self { id, label, description, placeholder, max_bytes }
    }
    fn control(&self, width: f32) -> TextBox {
        let mut control = settings_text_box(self.id, width);
        control.set_placeholder(self.placeholder);
        control.set_max_len_bytes(self.max_bytes);
        control
    }
    fn row(&self, control: TextBox, style: FormRowStyle) -> FormRow {
        settings_form_row(self.label, self.description, Box::new(control), style)
    }
    pub fn build(&self, value: &str, width: f32, style: FormRowStyle) -> FormRow {
        let mut control = self.control(width);
        control.set_text(value);
        self.row(control, style)
    }
    pub fn build_sensitive(
        &self,
        value: Option<&crate::core::widget::SensitiveText>,
        width: f32,
        style: FormRowStyle,
    ) -> FormRow {
        let mut control = self.control(width);
        control.set_password_mode(true);
        if let Some(value) = value {
            control.set_text(value.expose());
        }
        self.row(control, style)
    }
}

pub struct SettingsActionButton<'a> {
    id: WidgetId,
    title: &'a str,
    enabled: bool,
}
impl<'a> SettingsActionButton<'a> {
    pub const fn new(id: WidgetId, title: &'a str, enabled: bool) -> Self {
        Self { id, title, enabled }
    }

    pub fn build(&self, theme: ApplicationTheme) -> Button {
        let mut button = Button::new(self.id, ButtonStyle::action(theme));
        button.set_text(Some(self.title.to_owned()));
        button.set_enabled(self.enabled);
        button
    }
}

pub fn settings_action_group(
    buttons: &[SettingsActionButton<'_>],
    stacked: bool,
    theme: ApplicationTheme,
) -> Box<dyn Widget> {
    let children = buttons
        .iter()
        .map(|spec| {
            let button = spec.build(theme);
            InlineChild::fixed(
                Box::new(button),
                ButtonMetrics::text_width(spec.title.chars().count()),
            )
            .with_cross_size(CONTROL_HEIGHT)
        })
        .collect();
    let group = InlineGroup::new(children).with_alignment(CrossAlignment::Center);
    Box::new(if stacked {
        group.with_stacked_rows(CONTROL_HEIGHT)
    } else {
        group.with_gap(ButtonMetrics::ACTION_GAP)
    })
}

#[derive(Clone, Copy)]
pub struct SettingsCategorySpec {
    pub id: WidgetId,
    pub title: &'static str,
}

impl SettingsCategorySpec {
    pub const fn new(id: WidgetId, title: &'static str) -> Self {
        Self { id, title }
    }

    pub fn buttons(
        categories: impl IntoIterator<Item = Self>,
        selected: WidgetId,
        theme: ApplicationTheme,
        footer_action: Option<&SettingsActionButton<'_>>,
    ) -> ButtonCollection {
        let buttons = categories
            .into_iter()
            .map(|category| category.button(category.id == selected, theme))
            .collect();
        let mut buttons = ButtonCollection::new(buttons);
        if let Some(action) = footer_action {
            buttons.push(action.build(theme));
        }
        buttons
    }

    pub fn button(self, selected: bool, theme: ApplicationTheme) -> Button {
        let mut button = Button::new(self.id, ButtonStyle::category(theme));
        button.set_text(Some(self.title.to_owned()));
        button.set_selected(selected);
        button
    }

    pub(super) fn rects(
        count: usize,
        sidebar_width: f32,
        header_height_logical: f32,
        dpi: f32,
    ) -> Vec<Rect> {
        let mut y = (header_height_logical + CATEGORY_TOP_INSET) * dpi;
        let height = CATEGORY_HEIGHT * dpi;
        let width = (sidebar_width - 2.0 * CATEGORY_HORIZONTAL_INSET * dpi).max(0.0);
        (0..count)
            .map(|_| {
                let rect = Rect::new(CATEGORY_HORIZONTAL_INSET * dpi, y, width, height);
                y += height + CATEGORY_GAP * dpi;
                rect
            })
            .collect()
    }

    pub fn layout_buttons(
        buttons: &mut ButtonCollection,
        sidebar_width: f32,
        header_height_logical: f32,
        ctx: &mut LayoutCtx<'_>,
    ) {
        Self::layout_with_footer(buttons, sidebar_width, header_height_logical, None, ctx);
    }

    pub fn layout_with_footer(
        buttons: &mut ButtonCollection,
        sidebar_width: f32,
        header_height_logical: f32,
        footer_rect: Option<Rect>,
        ctx: &mut LayoutCtx<'_>,
    ) {
        let theme = ctx.theme.settings_theme().application;
        let mut categories = buttons.buttons_mut().iter_mut();
        let footer_rect = footer_rect.and_then(|rect| {
            categories.next_back()?.set_style(ButtonStyle::action(theme));
            Some(rect)
        });
        let mut rects =
            Self::rects(categories.len(), sidebar_width, header_height_logical, ctx.dpi);
        let style = ButtonStyle::category(theme);
        for button in categories {
            button.set_style(style.clone());
        }
        rects.extend(footer_rect);
        buttons.set_rects(rects, ctx);
    }
}

pub fn theme_mode_field(
    ids: [WidgetId; 3],
    mode: ThemeMode,
    style: FormRowStyle,
    theme: ApplicationTheme,
) -> FormRow {
    let [system, dark, light] = ids;
    let selected = match mode {
        ThemeMode::System => system,
        ThemeMode::Dark => dark,
        ThemeMode::Light => light,
    };
    SettingsFieldSpec::segmented(
        "主题",
        None,
        &[(system, "跟随系统"), (dark, "深色"), (light, "浅色")],
        selected,
    )
    .build(style, theme)
}

pub struct SettingsSectionSpec<'a> {
    title: &'a str,
    description: &'a str,
    description_style: LabelStyle,
}

impl<'a> SettingsSectionSpec<'a> {
    pub fn new(title: &'a str, description: &'a str) -> Self {
        Self { title, description, description_style: LabelStyle::form_section_description() }
    }

    pub fn with_description_style(mut self, style: LabelStyle) -> Self {
        self.description_style = style;
        self
    }

    pub fn standard_style(row_height_logical: f32) -> FormSectionStyle {
        FormSectionStyle {
            title_gap_logical: SECTION_TITLE_GAP,
            description_gap_logical: SECTION_DESCRIPTION_GAP,
            row_height_logical,
            corner_radius_logical: SECTION_CORNER_RADIUS,
            ..FormSectionStyle::default()
        }
    }

    pub fn build(self, rows: Vec<FormRow>, style: FormSectionStyle) -> FormSection {
        FormSection::new(
            Label::new(self.title, LabelStyle::form_section_title()),
            Some(Label::new(self.description, self.description_style)),
            rows,
            style,
        )
    }
}

pub struct SettingsFieldSpec<'a> {
    label: &'a str,
    description: Option<&'a str>,
    control: SettingsControlSpec<'a>,
}

enum SettingsControlSpec<'a> {
    Text { id: WidgetId, value: &'a str, placeholder: &'a str },
    Toggle { id: WidgetId, checked: bool },
    Segmented { options: &'a [(WidgetId, &'a str)], selected: WidgetId },
}

impl<'a> SettingsFieldSpec<'a> {
    /// A plain-text field. Sensitive fields use a password-mode TextBox directly.
    pub fn text(
        id: WidgetId,
        label: &'a str,
        description: &'a str,
        value: &'a str,
        placeholder: &'a str,
    ) -> Self {
        Self {
            label,
            description: Some(description),
            control: SettingsControlSpec::Text { id, value, placeholder },
        }
    }

    pub fn toggle(id: WidgetId, label: &'a str, description: &'a str, checked: bool) -> Self {
        Self {
            label,
            description: Some(description),
            control: SettingsControlSpec::Toggle { id, checked },
        }
    }

    pub fn segmented(
        label: &'a str,
        description: Option<&'a str>,
        options: &'a [(WidgetId, &'a str)],
        selected: WidgetId,
    ) -> Self {
        Self { label, description, control: SettingsControlSpec::Segmented { options, selected } }
    }

    pub fn build(self, style: FormRowStyle, theme: ApplicationTheme) -> FormRow {
        let (control, column_width): (Box<dyn Widget>, _) = match self.control {
            SettingsControlSpec::Text { id, value, placeholder } => {
                let mut text_box = settings_text_box(id, TEXT_BOX_WIDTH);
                text_box.set_text(value);
                text_box.set_placeholder(placeholder);
                (Box::new(text_box), Some(TEXT_BOX_WIDTH))
            }
            SettingsControlSpec::Toggle { id, checked } => {
                (Box::new(Switch::new(id, checked)), None)
            }
            SettingsControlSpec::Segmented { options, selected } => {
                (Box::new(segmented_control(options, selected, theme)), None)
            }
        };
        let row = settings_form_row(self.label, self.description, control, style);
        match column_width {
            Some(width) => row.with_column_control_width_logical(width),
            None => row,
        }
    }
}

fn segmented_control(
    options: &[(WidgetId, &str)],
    selected: WidgetId,
    theme: ApplicationTheme,
) -> InlineGroup {
    let children = options.iter().map(|&(id, title)| {
        let mut button = Button::new(id, ButtonStyle::segmented(theme));
        button.set_text(Some(title.to_owned()));
        button.set_selected(id == selected);
        InlineChild::fixed(Box::new(button), SEGMENT_WIDTH).with_cross_size(CONTROL_HEIGHT)
    });
    InlineGroup::new(children.collect())
        .with_gap(0.0)
        .with_main_alignment(MainAlignment::End)
        .with_alignment(CrossAlignment::Center)
}

pub fn settings_form_row(
    label: &str,
    description: Option<&str>,
    control: Box<dyn Widget>,
    style: FormRowStyle,
) -> FormRow {
    FormRow::new(
        Label::new(label, LabelStyle::form_row_title()),
        description.map(|text| Label::new(text, LabelStyle::form_description())),
        control,
        style,
    )
}

pub fn settings_text_box(id: WidgetId, width_logical: f32) -> TextBox {
    let mut text_box = TextBox::with_id(id);
    text_box.set_fixed_size_logical(width_logical, CONTROL_HEIGHT);
    text_box
}

/// A product snapshot supplies a field's value and chooses its typed update.
pub trait BoundSetting<Model, Update>: Sync {
    fn id(&self) -> WidgetId;
    fn contains(&self, id: WidgetId) -> bool {
        self.id() == id
    }
    fn activate(&self, _id: WidgetId) -> Option<Update> {
        None
    }
    fn row(&self, schema: &SettingsSchema, model: &Model, draft: Option<&str>) -> FormRow;
    fn commit(&self, _text: &str) -> Option<Result<Update, SettingsInputError>> {
        None
    }
    fn toggle(&self, _checked: bool) -> Option<Update> {
        None
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SettingsInputError {
    pub reason: super::types::ValidationError,
    pub message: &'static str,
}

/// Validation, correction and presentation belong to the same text field.
pub struct TextSetting<T> {
    label: &'static str,
    description: &'static str,
    placeholder: &'static str,
    correction: &'static str,
    parse: fn(&str) -> Result<T, super::types::ValidationError>,
}

impl<T> TextSetting<T> {
    pub const fn new(
        label: &'static str,
        description: &'static str,
        placeholder: &'static str,
        correction: &'static str,
        parse: fn(&str) -> Result<T, super::types::ValidationError>,
    ) -> Self {
        Self { label, description, placeholder, correction, parse }
    }

    pub const fn bind<Model, Update>(
        &'static self,
        id: WidgetId,
        read: fn(&Model) -> String,
        update: fn(T) -> Update,
    ) -> impl BoundSetting<Model, Update> {
        BoundText { field: self, id, read, update }
    }
}

struct BoundText<Model, T: 'static, Update> {
    field: &'static TextSetting<T>,
    id: WidgetId,
    read: fn(&Model) -> String,
    update: fn(T) -> Update,
}

impl<Model, T, Update> BoundSetting<Model, Update> for BoundText<Model, T, Update> {
    fn id(&self) -> WidgetId {
        self.id
    }
    fn row(&self, schema: &SettingsSchema, model: &Model, draft: Option<&str>) -> FormRow {
        let value = match draft {
            Some(draft) => std::borrow::Cow::Borrowed(draft),
            None => std::borrow::Cow::Owned((self.read)(model)),
        };
        schema.field(SettingsFieldSpec::text(
            self.id,
            self.field.label,
            self.field.description,
            &value,
            self.field.placeholder,
        ))
    }
    fn commit(&self, text: &str) -> Option<Result<Update, SettingsInputError>> {
        Some(
            (self.field.parse)(text)
                .map(self.update)
                .map_err(|reason| SettingsInputError { reason, message: self.field.correction }),
        )
    }
}

pub struct ThemeSetting<Model, Update> {
    ids: [WidgetId; 3],
    read: fn(&Model) -> ThemeMode,
    update: fn(ThemeMode) -> Update,
}

impl<Model, Update> ThemeSetting<Model, Update> {
    pub const fn new(
        ids: [WidgetId; 3],
        read: fn(&Model) -> ThemeMode,
        update: fn(ThemeMode) -> Update,
    ) -> Self {
        Self { ids, read, update }
    }
}

impl<Model, Update> BoundSetting<Model, Update> for ThemeSetting<Model, Update> {
    fn id(&self) -> WidgetId {
        self.ids[0]
    }
    fn contains(&self, id: WidgetId) -> bool {
        self.ids.contains(&id)
    }
    fn row(&self, schema: &SettingsSchema, model: &Model, _: Option<&str>) -> FormRow {
        schema.theme_mode(self.ids, (self.read)(model))
    }
    fn activate(&self, id: WidgetId) -> Option<Update> {
        self.ids
            .iter()
            .zip([ThemeMode::System, ThemeMode::Dark, ThemeMode::Light])
            .find_map(|(&option, mode)| (option == id).then(|| (self.update)(mode)))
    }
}

pub struct ToggleSetting(&'static str, &'static str);
impl ToggleSetting {
    pub const fn bind<Model, Update>(
        &'static self,
        id: WidgetId,
        read: fn(&Model) -> bool,
        update: fn(bool) -> Update,
    ) -> impl BoundSetting<Model, Update> {
        BoundToggle { field: self, id, read, update }
    }
}

struct BoundToggle<Model, Update> {
    field: &'static ToggleSetting,
    id: WidgetId,
    read: fn(&Model) -> bool,
    update: fn(bool) -> Update,
}

impl<Model, Update> BoundSetting<Model, Update> for BoundToggle<Model, Update> {
    fn id(&self) -> WidgetId {
        self.id
    }
    fn row(&self, schema: &SettingsSchema, model: &Model, _: Option<&str>) -> FormRow {
        schema.field(SettingsFieldSpec::toggle(
            self.id,
            self.field.0,
            self.field.1,
            (self.read)(model),
        ))
    }
    fn toggle(&self, checked: bool) -> Option<Update> {
        Some((self.update)(checked))
    }
}

pub const FONT_SIZE: TextSetting<f32> = TextSetting::new(
    "字号",
    "允许范围：6–72。",
    "6–72",
    "字号：请输入 6–72 的数值",
    parse_font_size,
);
pub const LINE_HEIGHT: TextSetting<f32> = TextSetting::new(
    "行高比例",
    "允许范围：1–3。",
    "1–3",
    "行高比例：请输入 1–3 的数值",
    parse_line_height_ratio,
);
pub const TAB_WIDTH: TextSetting<usize> = TextSetting::new(
    "制表符宽度",
    "允许范围：1–16 个空格。",
    "1–16",
    "制表符宽度：请输入 1–16 的整数",
    parse_tab_width,
);
pub const WORD_WRAP: ToggleSetting = ToggleSetting("自动换行", "根据编辑区域宽度折行。");
pub const MARKDOWN_INDENT: ToggleSetting =
    ToggleSetting("Markdown 首行缩进", "缩进两字符，仅影响排版。");
pub const LINE_NUMBERS: ToggleSetting = ToggleSetting("显示行号", "在左侧显示行号。");
pub const STATUS_BAR: ToggleSetting = ToggleSetting("显示状态栏", "在底部显示文档状态。");

/// Sidebar results are handled before dispatching to the page, so focus and selection stay in sync.
pub struct SettingsNavigationEvent {
    pub category_action: Option<crate::core::WidgetAction>,
    pub send_to_page: bool,
}

impl SettingsNavigationEvent {
    pub fn route(
        buttons: &mut ButtonCollection,
        page_capturing: bool,
        event: &crate::core::Event,
        ctx: &mut crate::core::EventCtx,
    ) -> Self {
        use crate::core::Event;
        let send_to_page = match event {
            Event::PointerLeave | Event::InteractionCancel => true,
            Event::MouseMove { .. } | Event::MouseUp { .. } if page_capturing => {
                return Self { category_action: None, send_to_page: true };
            }
            Event::MouseMove { .. } | Event::MouseUp { .. } if buttons.is_capturing() => false,
            Event::MouseDown { px, py, .. } if buttons.index_at(*px, *py).is_some() => false,
            Event::MouseMove { .. } => true,
            Event::KeyDown(..) => {
                let category_action = buttons.on_event(event, ctx);
                return Self { send_to_page: category_action.is_none(), category_action };
            }
            _ => return Self { category_action: None, send_to_page: true },
        };
        Self { category_action: buttons.on_event(event, ctx), send_to_page }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        AccessibilityAction, AccessibilityActionRequest, AccessibilityContext, AccessibilityId,
        Rect, Widget,
    };
    use crate::test_support::{default_theme, layout_widget};

    #[test]
    fn disabled_action_is_identifiable_and_readable_but_cannot_activate() {
        let id = WidgetId(75);
        let theme = default_theme();
        let control = settings_action_group(
            &[SettingsActionButton::new(id, "修复", false)],
            false,
            theme.application_theme(),
        );
        let mut row = settings_form_row(
            "修复索引",
            None,
            control,
            SettingsFormLayout::new(176.0).row_style(),
        );
        layout_widget(&mut row, Rect::new(0.0, 0.0, 640.0, 80.0), &theme, 1.0);
        let node = row
            .accessibility_node(&AccessibilityContext::default())
            .expect("disabled action row should be readable");
        let button = node
            .children
            .iter()
            .find(|n| n.id == AccessibilityId::from(id))
            .expect("button keeps its stable ID when disabled");
        assert!(button.state.disabled);
        assert_eq!(button.name.as_deref(), Some("修复"));
        assert!(
            row.on_accessibility_action(&AccessibilityActionRequest::new(
                id.into(),
                AccessibilityAction::Activate
            ))
            .is_none()
        );
    }
}
