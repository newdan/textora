use crate::core::{LayoutCtx, Rect, Widget, WidgetId};
use crate::settings::ThemeMode;
use crate::theme::ApplicationTheme;
use crate::widgets::button::{Button, ButtonCollection, ButtonMetrics, ButtonStyle};
use crate::widgets::form::{FormRow, FormRowStyle, FormSection, FormSectionStyle};
use crate::widgets::inline_group::{CrossAlignment, InlineChild, InlineGroup, MainAlignment};
use crate::widgets::label::{Label, LabelStyle};
use crate::widgets::{switch::Switch, text_box::TextBox};

pub use super::types::{
    parse_font_family, parse_font_size, parse_line_height_ratio, parse_tab_width,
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

#[derive(Clone, Copy)]
pub struct SettingsCategorySpec {
    pub id: WidgetId,
    pub title: &'static str,
}

impl SettingsCategorySpec {
    pub const fn new(id: WidgetId, title: &'static str) -> Self {
        Self { id, title }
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
        let style = ButtonStyle::category(ctx.theme.settings_theme().application);
        for button in buttons.buttons_mut() {
            button.set_style(style.clone());
        }
        let rects =
            Self::rects(buttons.buttons().len(), sidebar_width, header_height_logical, ctx.dpi);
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
