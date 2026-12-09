//! Sidebar popup menu builders.

use crate::constants;
use crate::core::Rect;
use crate::view_mode::ViewMode;
use crate::widgets::popup_menu::{PopupMenu, PopupMenuAction as PMA, PopupMenuItem};

use super::types::{NewDocumentKind, SidebarSettingsInput};

const MENU_WIDTH_LOGICAL: f32 = 200.0;
const MENU_GAP_LOGICAL: f32 = 2.0;
const MENU_PADDING_LOGICAL: f32 = 4.0;

/// Build the typed new-document menu below the sidebar split button.
pub fn build_new_document_menu(
    button_rect: Rect,
    screen_size: (f32, f32),
    metrics: &crate::settings::UiMetrics,
    include_encrypted_markdown: bool,
) -> PopupMenu {
    let (screen_w, screen_h) = screen_size;
    let dpi = metrics.dpi;
    let item_h = constants::ROW_HEIGHT * dpi;
    let menu_w = MENU_WIDTH_LOGICAL * dpi;
    let gap = MENU_GAP_LOGICAL * dpi;
    let padding = MENU_PADDING_LOGICAL * dpi;
    let mut items = vec![
        PopupMenuItem::action("新建 TXT", PMA::NewDocument(NewDocumentKind::Text)),
        PopupMenuItem::action("新建 MMAP", PMA::NewDocument(NewDocumentKind::Mindmap)),
        PopupMenuItem::action("新建 MD", PMA::NewDocument(NewDocumentKind::Markdown)),
    ];
    if include_encrypted_markdown {
        items.push(PopupMenuItem::action(
            "加密笔记",
            PMA::NewDocument(NewDocumentKind::EncryptedMarkdown),
        ));
    }

    let menu_left = button_rect.x.min(screen_w - menu_w).max(0.0);
    let menu_h = items.len() as f32 * item_h + padding * 2.0;
    let below_button = button_rect.bottom() + gap;
    let menu_top = if below_button + menu_h > screen_h - padding {
        (button_rect.y - gap - menu_h).max(padding)
    } else {
        below_button
    };
    let item_rects = (0..items.len())
        .map(|index| {
            Rect::new(
                menu_left + padding,
                menu_top + padding + index as f32 * item_h,
                menu_w - padding * 2.0,
                item_h,
            )
        })
        .collect();

    PopupMenu {
        items,
        item_rects,
        menu_rect: Rect::new(menu_left, menu_top, menu_w, menu_h),
        screen_size,
        show_checkmarks: false,
    }
}

pub fn build_settings_menu(
    settings_btn_rect: Option<crate::core::Rect>,
    input: &SidebarSettingsInput,
    screen_w: f32,
    screen_h: f32,
    metrics: &crate::settings::UiMetrics,
) -> Option<PopupMenu> {
    Some(settings_menu(
        settings_btn_rect,
        input,
        (screen_w, screen_h),
        metrics.dpi,
        SettingsMenuRows::Inset,
    ))
}

pub(super) enum SettingsMenuRows {
    Inset,
    FullWidth,
}

pub(super) fn settings_menu(
    settings_btn_rect: Option<Rect>,
    input: &SidebarSettingsInput,
    screen_size: (f32, f32),
    dpi: f32,
    rows: SettingsMenuRows,
) -> PopupMenu {
    let (screen_w, screen_h) = screen_size;
    let item_h = constants::ROW_HEIGHT * dpi;
    let menu_w = MENU_WIDTH_LOGICAL * dpi;
    let (anchor_x, anchor_y) = if let Some(rect) = settings_btn_rect {
        (rect.x + rect.w / 2.0 - menu_w / 2.0, rect.bottom() + MENU_GAP_LOGICAL * dpi)
    } else {
        (screen_w * 0.025, screen_h * 0.65)
    };
    let items = settings_menu_items(input);
    let menu_left = anchor_x.min(screen_w - menu_w).max(0.0);
    let margin = MENU_PADDING_LOGICAL * dpi;
    let (inset, flip_gap) = match rows {
        SettingsMenuRows::Inset => (margin, 0.0),
        SettingsMenuRows::FullWidth => (0.0, margin),
    };
    let mut top = anchor_y + inset;
    let mut item_rects = Vec::with_capacity(items.len());
    for item in &items {
        let height = if item.is_separator() { 8.0 * dpi } else { item_h };
        item_rects.push(Rect::new(menu_left + inset, top, menu_w - inset * 2.0, height));
        top += height;
    }
    let menu_h = top - anchor_y + inset;
    let final_top = if anchor_y + menu_h > screen_h - margin {
        (anchor_y - menu_h - flip_gap).max(margin)
    } else {
        anchor_y
    };
    for rect in &mut item_rects {
        rect.y += final_top - anchor_y;
    }
    PopupMenu {
        items,
        item_rects,
        menu_rect: Rect::new(menu_left, final_top, menu_w, menu_h),
        screen_size,
        show_checkmarks: true,
    }
}

fn settings_menu_items(input: &SidebarSettingsInput) -> Vec<PopupMenuItem> {
    vec![
        PopupMenuItem::action("显示行号", PMA::ToggleLineNumbers)
            .with_active(input.show_line_numbers),
        PopupMenuItem::action("自动换行", PMA::ToggleWordWrap).with_active(input.word_wrap),
        PopupMenuItem::action("显示状态栏", PMA::ToggleStatusBar)
            .with_active(input.show_status_bar),
        PopupMenuItem::Separator,
        PopupMenuItem::action("跟随系统", PMA::SetThemeMode(crate::settings::ThemeMode::System))
            .with_active(input.theme_mode == crate::settings::ThemeMode::System),
        PopupMenuItem::action("深色模式", PMA::SetThemeMode(crate::settings::ThemeMode::Dark))
            .with_active(input.theme_mode == crate::settings::ThemeMode::Dark),
        PopupMenuItem::action("浅色模式", PMA::SetThemeMode(crate::settings::ThemeMode::Light))
            .with_active(input.theme_mode == crate::settings::ThemeMode::Light),
        PopupMenuItem::Separator,
        PopupMenuItem::action("Sidebar 模式", PMA::SetViewMode(ViewMode::Sidebar))
            .with_active(input.view_mode == ViewMode::Sidebar),
        PopupMenuItem::action("Tabs 模式", PMA::SetViewMode(ViewMode::Tabs))
            .with_active(input.view_mode == ViewMode::Tabs),
        PopupMenuItem::Separator,
        PopupMenuItem::action("打开Settings", PMA::OpenSettingsFile),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widgets::sidebar::types::NewDocumentKind;

    #[test]
    fn menu_geometry_uses_metrics_and_checks_use_behavior_input() {
        let settings = crate::settings::Settings::new();
        let metrics = crate::settings::UiMetrics::from_settings(&settings, 2.0);
        let input = SidebarSettingsInput {
            show_line_numbers: false,
            word_wrap: false,
            show_status_bar: true,
            theme_mode: crate::settings::ThemeMode::Dark,
            view_mode: ViewMode::Tabs,
        };
        let menu = build_settings_menu(None, &input, 800.0, 600.0, &metrics).expect("menu");

        assert_eq!(menu.menu_rect.w, 400.0);
        assert!(!menu.items[0].is_active());
        assert!(!menu.items[1].is_active());
        assert!(menu.items[2].is_active());
        assert!(menu.items[5].is_active());
        assert!(menu.items[9].is_active());
    }

    #[test]
    fn settings_menu_rows_preserve_their_inset_and_flip_gap() {
        let anchor = Rect::new(20.0, 500.0, 200.0, 30.0);
        let settings = SidebarSettingsInput::default();
        for (rows, expected_inset, expected_gap) in
            [(SettingsMenuRows::Inset, 4.0, 0.0), (SettingsMenuRows::FullWidth, 0.0, 4.0)]
        {
            let menu = settings_menu(Some(anchor), &settings, (800.0, 600.0), 1.0, rows);
            let first_row = menu.item_rects[0];
            assert_eq!(first_row.x - menu.menu_rect.x, expected_inset);
            assert_eq!(first_row.y - menu.menu_rect.y, expected_inset);
            assert_eq!(anchor.bottom() + MENU_GAP_LOGICAL - menu.menu_rect.bottom(), expected_gap);
        }
    }

    #[test]
    fn settings_menu_does_not_expose_a_second_sync_entry() {
        let settings = crate::settings::Settings::new();
        let metrics = crate::settings::UiMetrics::from_settings(&settings, 1.0);
        let menu =
            build_settings_menu(None, &SidebarSettingsInput::default(), 800.0, 600.0, &metrics)
                .expect("settings menu should be constructed");

        assert!(menu.items.iter().all(|item| item.label() != "打开同步面板"));
    }

    #[test]
    fn new_document_menu_has_required_order_and_typed_actions() {
        let settings = crate::settings::Settings::new();
        let metrics = crate::settings::UiMetrics::from_settings(&settings, 1.0);
        let anchor = Rect::new(12.0, 40.0, 196.0, 28.0);

        let menu = build_new_document_menu(anchor, (800.0, 600.0), &metrics, true);

        let labels: Vec<&str> = menu.items.iter().map(|item| item.label()).collect();
        assert_eq!(labels, vec!["新建 TXT", "新建 MMAP", "新建 MD", "加密笔记"]);
        assert!(matches!(
            menu.items[0].command().expect("new document command"),
            PMA::NewDocument(NewDocumentKind::Text)
        ));
        assert!(matches!(
            menu.items[1].command().expect("new document command"),
            PMA::NewDocument(NewDocumentKind::Mindmap)
        ));
        assert!(matches!(
            menu.items[2].command().expect("new document command"),
            PMA::NewDocument(NewDocumentKind::Markdown)
        ));
        assert!(matches!(
            menu.items[3].command().expect("new document command"),
            PMA::NewDocument(NewDocumentKind::EncryptedMarkdown)
        ));
    }

    #[test]
    fn new_document_menu_flips_above_when_below_screen() {
        let settings = crate::settings::Settings::new();
        let metrics = crate::settings::UiMetrics::from_settings(&settings, 1.0);
        let anchor = Rect::new(12.0, 560.0, 196.0, 28.0);

        let menu = build_new_document_menu(anchor, (800.0, 600.0), &metrics, true);

        assert!(menu.menu_rect.bottom() <= 600.0);
        assert!(menu.menu_rect.bottom() < anchor.y);
    }
}
