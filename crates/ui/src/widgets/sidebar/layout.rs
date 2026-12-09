//! Sidebar layout types.

use crate::core::Rect;

#[derive(Debug, Clone, Default)]
pub struct SidebarLayout {
    pub bg_rect: Rect,
    pub header_rect: Rect,
    pub menu_btn_rect: Rect,
    pub new_btn_rect: Rect,
    pub new_menu_btn_rect: Rect,
    pub open_btn_rect: Rect,
    pub files_header_rect: Rect,
    pub list_clip: Rect,
    pub settings_btn_rect: Rect,
    pub edge_resize_rect: Rect,
}
