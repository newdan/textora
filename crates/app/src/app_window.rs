//! Window management: geometry, resize, IME, wake timing, shell inputs.
//! Methods on `impl App`, extracted from app.rs.

use std::time::Instant;

use crate::app::{App, compute_cursor_phase};
use crate::ui_shell::ShellInputs;
use crate::workspace_persistence::restore_workspace;
use appkit_shell::ProductHost;
use appkit_shell::accessibility_adapter::PlatformAccessibilityAdapter;
use appkit_shell::gpu::GpuError;
use winit::dpi::{LogicalSize, Size};
#[cfg(target_os = "windows")]
use winit::window::Icon;
use winit::window::WindowAttributes;

const MINIMUM_WINDOW_WIDTH_LOGICAL: u32 = 800;
const MINIMUM_WINDOW_HEIGHT_LOGICAL: u32 = 600;
const MINIMUM_VISIBLE_WINDOW_EDGE_PHYSICAL: i64 = 64;
#[cfg(target_os = "windows")]
const WINDOW_ICON_SIZE: u32 = 32;
#[cfg(target_os = "windows")]
const TASKBAR_ICON_SIZE: u32 = 256;

#[cfg(target_os = "windows")]
fn windows_window_icons() -> (Icon, Icon) {
    use image::imageops::FilterType;

    let artwork = image::load_from_memory_with_format(
        include_bytes!("../../../assets/AppIcon.ico"),
        image::ImageFormat::Ico,
    )
    .expect("the embedded Windows app icon must be a valid ICO image");
    let icon_at_size = |size| {
        let pixels = artwork.resize_exact(size, size, FilterType::Lanczos3).into_rgba8();
        Icon::from_rgba(pixels.into_raw(), size, size)
            .expect("the decoded Windows app icon must have valid RGBA dimensions")
    };

    (icon_at_size(WINDOW_ICON_SIZE), icon_at_size(TASKBAR_ICON_SIZE))
}

fn logical_window_dimension(physical_dimension: u32, scale_factor: f64) -> u32 {
    let normalized_scale_factor =
        if scale_factor.is_finite() && scale_factor > 0.0 { scale_factor } else { 1.0 };
    (physical_dimension as f64 / normalized_scale_factor).round().clamp(1.0, u32::MAX as f64) as u32
}

fn restored_window_dimension(
    persisted_dimension: u32,
    geometry_is_logical: bool,
    scale_factor: f64,
    minimum_logical_dimension: u32,
) -> u32 {
    let logical_dimension = if geometry_is_logical {
        persisted_dimension
    } else {
        logical_window_dimension(persisted_dimension, scale_factor)
    };
    logical_dimension.max(minimum_logical_dimension)
}

fn window_position_has_visible_region(
    window_x: i32,
    window_y: i32,
    window_width: u32,
    window_height: u32,
    monitor_bounds: &[(i32, i32, u32, u32)],
) -> bool {
    if window_width == 0 || window_height == 0 {
        return false;
    }

    let window_left = i64::from(window_x);
    let window_top = i64::from(window_y);
    let window_right = window_left + i64::from(window_width);
    let window_bottom = window_top + i64::from(window_height);
    let required_visible_width = i64::from(window_width).min(MINIMUM_VISIBLE_WINDOW_EDGE_PHYSICAL);
    let required_visible_height =
        i64::from(window_height).min(MINIMUM_VISIBLE_WINDOW_EDGE_PHYSICAL);

    monitor_bounds.iter().any(|&(monitor_x, monitor_y, monitor_width, monitor_height)| {
        let monitor_left = i64::from(monitor_x);
        let monitor_top = i64::from(monitor_y);
        let monitor_right = monitor_left + i64::from(monitor_width);
        let monitor_bottom = monitor_top + i64::from(monitor_height);
        let visible_width = window_right.min(monitor_right) - window_left.max(monitor_left);
        let visible_height = window_bottom.min(monitor_bottom) - window_top.max(monitor_top);

        visible_width >= required_visible_width && visible_height >= required_visible_height
    })
}

impl App {
    /// 设置弹窗中聚焦输入框的 IME 光标区域（窗口物理坐标）。
    fn settings_overlay_ime_cursor_rect(&self) -> Option<ui::core::geom::Rect> {
        if !self.ui_shell.active_overlay_is_modal() {
            return None;
        }
        let overlay_rect = self.ui_shell.active_overlay_layout_rect()?;
        let frame = self.ui_shell.active_overlay_widget_ref::<ui::modal_frame::ModalFrame>()?;
        let content = frame.content_as_any();
        let local = if let Some(view) = content.downcast_ref::<ui::settings_view::SettingsView>() {
            view.focused_ime_cursor_rect()
        } else {
            #[cfg(feature = "sync")]
            {
                content
                    .downcast_ref::<crate::textora_settings_overlay::TextoraSettingsOverlay>()?
                    .focused_ime_cursor_rect()
            }
            #[cfg(not(feature = "sync"))]
            None
        }?;
        let content_rect = frame.content_rect();
        Some(ui::core::geom::Rect::new(
            overlay_rect.x + content_rect.x + local.x,
            overlay_rect.y + content_rect.y + local.y,
            local.w,
            local.h,
        ))
    }

    fn settings_overlay_next_cursor_blink_at(&self) -> Option<Instant> {
        if !self.editor_runtime.window_focused() || !self.ui_shell.active_overlay_is_modal() {
            return None;
        }
        let frame = self.ui_shell.active_overlay_widget_ref::<ui::modal_frame::ModalFrame>()?;
        let content = frame.content_as_any();
        if let Some(view) = content.downcast_ref::<ui::settings_view::SettingsView>() {
            return view.next_cursor_blink_at();
        }
        #[cfg(feature = "sync")]
        if let Some(overlay) =
            content.downcast_ref::<crate::textora_settings_overlay::TextoraSettingsOverlay>()
        {
            return overlay.next_cursor_blink_at();
        }
        None
    }

    pub(crate) fn advance_settings_overlay_cursor_blink(&mut self, now: Instant) -> bool {
        if !self.editor_runtime.window_focused() || !self.ui_shell.active_overlay_is_modal() {
            return false;
        }
        let Some(frame) = self.ui_shell.active_overlay_widget_mut::<ui::modal_frame::ModalFrame>()
        else {
            return false;
        };
        let content = frame.content_as_any_mut();
        if let Some(view) = content.downcast_mut::<ui::settings_view::SettingsView>() {
            return view.advance_cursor_blink(now);
        }
        #[cfg(feature = "sync")]
        if let Some(overlay) =
            content.downcast_mut::<crate::textora_settings_overlay::TextoraSettingsOverlay>()
        {
            return overlay.advance_cursor_blink(now);
        }
        false
    }

    /// Phase 2：从 App / EditorTabSet 状态组装 ShellInputs。
    pub(crate) fn build_shell_inputs(&self) -> ShellInputs {
        let metrics = self.ui_metrics();
        let dpi = metrics.dpi;
        let view_mode = self.editor_runtime.settings().view_mode;

        let tabs_visible = match view_mode {
            ui::view_mode::ViewMode::Tabs => self.editor_tab_count() > 1,
            ui::view_mode::ViewMode::Sidebar => false,
        };
        let tabs_thickness = if tabs_visible { ui::tab_bar::tab_bar_height(dpi) } else { 0.0 };

        let search_visible =
            self.active_tab_session().is_some_and(|tab| tab.search_state().panel_visible);
        let search_thickness =
            if search_visible { ui::search_bar::SEARCH_BAR_HEIGHT * dpi } else { 0.0 };

        let status_thickness = if self.editor_runtime.settings().show_status_bar {
            metrics.status_bar_height
        } else {
            0.0
        };

        let sidebar_visible = match view_mode {
            ui::view_mode::ViewMode::Sidebar => true,
            _ => false,
        };
        let sidebar_thickness = if sidebar_visible {
            self.ui_shell.sidebar_editor_left_offset(dpi).max(0.5)
        } else {
            0.0
        };

        let scrollbar_thickness =
            if self.active_is_canvas() { 0.0 } else { metrics.scrollbar_reserve };

        let toc_vis = self.active_toc_visible();
        ShellInputs {
            tabs_visible,
            tabs_thickness,
            search_visible,
            search_thickness,
            status_thickness,
            sidebar_visible,
            sidebar_thickness,
            scrollbar_thickness,
            toc_visible: toc_vis,
            toc_thickness: if toc_vis { metrics.toc_width } else { 0.0 },
            metrics,
            sidebar_settings: ui::sidebar::SidebarSettingsInput::from(
                self.editor_runtime.settings(),
            ),
        }
    }

    pub(crate) fn quit_app(&mut self, event_loop: &winit::event_loop::ActiveEventLoop) {
        self.platform.frame_pacer.stop();
        self.persist_workspace_state();
        self.record_all_entries_to_history();
        self.save_history();
        self.save_window_geometry();
        self.workspace_services.stop_monitor();
        self.shutdown_product_services();
        self.editor_runtime.shutdown();
        event_loop.exit();
    }

    fn shutdown_product_services(&mut self) {
        ProductHost::shutdown(&mut self.product);
    }

    /// Save current window geometry to persisted settings.
    fn save_window_geometry(&mut self) {
        let Some(window) = self.editor_runtime.window() else {
            return;
        };
        let mut settings = match crate::settings_io::load(&self.paths.settings_file) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[settings] failed to load settings for geometry: {}", e);
                return;
            }
        };
        if let Ok(pos) = window.outer_position() {
            settings.window_x = Some(pos.x);
            settings.window_y = Some(pos.y);
        }
        let size = window.inner_size();
        let scale_factor = window.scale_factor();
        settings.window_width = Some(logical_window_dimension(size.width, scale_factor));
        settings.window_height = Some(logical_window_dimension(size.height, scale_factor));
        settings.window_geometry_is_logical = true;
        settings.sidebar_width = self.ui_shell.sidebar_width_logical();
        if let Err(e) = crate::settings_io::save(&self.paths.settings_file, &settings) {
            eprintln!("[settings] save error: {}", e);
        }
    }

    /// Returns the plugin cursor rectangle in window (physical pixel) coordinates.
    /// Queries the plugin for its document-space cursor rect and transforms it
    /// using `plugin_render_bounds()` — the single source of truth for plugin positioning.
    pub(crate) fn plugin_cursor_window_rect(
        &self,
        cursor_byte: usize,
    ) -> Option<ui::core::geom::Rect> {
        let tab = self.active_tab_session()?;
        let bounds = self.plugin_render_bounds();
        tab.query_cursor_screen_rect(cursor_byte)
            .map(|(x, y, w, h)| ui::core::geom::Rect::new(bounds.x + x, bounds.y + y, w, h))
    }

    /// Notify the OS of the current IME cursor position so the candidate
    /// window follows the text caret.
    pub(crate) fn update_ime_cursor_area(&mut self) {
        let Some(window) = self.editor_runtime.window() else {
            self.platform.ime_cursor_area.invalidate();
            return;
        };
        let Some((x, y, width, height)) = self.ime_cursor_area_pixels() else {
            self.platform.ime_cursor_area.invalidate();
            return;
        };
        if let Some((position, size)) = self.platform.ime_cursor_area.update(x, y, width, height) {
            window.set_ime_cursor_area(position, size);
        }
    }

    fn ime_cursor_area_pixels(&self) -> Option<(f32, f32, f32, f32)> {
        if let Some(rect) = self.settings_overlay_ime_cursor_rect() {
            return Some((rect.x, rect.bottom(), rect.w.max(2.0), rect.h));
        }
        if self.active_tab_session().is_some_and(|tab| tab.search_state().panel_visible)
            && self.ui_shell.search_bar_has_keyboard_focus()
        {
            let rect = self.ui_shell.search_ime_cursor_rect()?;
            return Some((
                self.ui_shell.search_bar_x_offset() + rect.x,
                self.content_top_offset() + rect.y,
                2.0,
                rect.h,
            ));
        }
        let rect = if self.active_handles_own_rendering() {
            self.active_tab_session().and_then(|tab| {
                self.plugin_cursor_window_rect(tab.document().cursor_offset().to_usize())
            })
        } else {
            self.editor_runtime.active_editor_ime_cursor_rect()
        }?;
        Some((rect.x, rect.bottom(), 2.0, rect.h))
    }

    /// Flush any pending resize if 16ms have passed since last handled.
    pub(crate) fn flush_pending_resize(&mut self) {
        if let appkit_shell::editor_runtime::ResizeOutcome::Applied {
            width_changed, height, ..
        } = self.editor_runtime.flush_resize()
        {
            self.apply_resize_layout(height, width_changed);
        }
    }

    /// Handle a resize event (public API for testing and external integration).
    pub fn handle_resize(&mut self, width: u32, height: u32) {
        self.resize(width, height);
    }

    /// Resize the surface to match the new window size.
    fn resize(&mut self, width: u32, height: u32) {
        if self.editor_runtime.window().is_none() || width == 0 || height == 0 {
            return;
        }
        let appkit_shell::editor_runtime::ResizeOutcome::Applied { width_changed, .. } =
            self.editor_runtime.resize_now(width, height)
        else {
            return;
        };
        self.apply_resize_layout(height, width_changed);
    }

    pub(crate) fn apply_resize_layout(&mut self, height: u32, width_changed: bool) {
        let lh = self.ui_metrics().line_height;
        self.platform.schedule_redraw();

        if width_changed {
            let tab_ids = self.editor_tab_ids_in_order();
            self.invalidate_editor_render_caches(&tab_ids);
            if let Some(active_tab_id) = self.active_tab_id()
                && let Some(active_index) = self.editor_tab_index(active_tab_id)
            {
                self.clear_active_editor_advance_cache();
                self.editor_runtime.clear_frame_cluster_pool();
                self.init_display_map(active_index);
                // Clamp anchor then re-derive scroll_top after display_map rebuild
                if let Some(mut tab) = self.active_tab_session_mut() {
                    tab.refresh_scroll_metrics(lh);
                }

                self.invalidate_reshape();
            }
        }

        // Update viewport visible rows
        let visible_rows = self.visible_rows(height as f32);
        let viewport_height = self.visible_height_lines(height as f32);
        if let Some(mut tab) = self.active_tab_session_mut() {
            tab.resize_presentation(visible_rows, viewport_height);
            if !width_changed {
                // Clamp anchor after resize (visible_rows changed), only if width is same (Stage 5).
                tab.refresh_scroll_metrics(lh);
            }
        }
    }

    /// 是否有正在进行的动画（标签栏滚动）需要持续渲染。
    pub(crate) fn has_active_animation(&self) -> bool {
        self.ui_shell.animations_pending()
    }

    /// 计算下一次需要唤醒事件循环的时间点。
    /// 返回 None 表示可以无限期休眠（完全空闲）。
    pub(crate) fn compute_next_wake_time(&self) -> Option<Instant> {
        let mut earliest: Option<Instant> = self.settings_overlay_next_cursor_blink_at();

        if self.editor_runtime.window_focused()
            && !self.ui_shell.active_overlay_is_modal()
            && let Some(next_search_blink) = self.ui_shell.next_search_cursor_blink_at()
        {
            earliest = Some(
                earliest.map_or(next_search_blink, |deadline| deadline.min(next_search_blink)),
            );
        }

        // 1. 光标闪烁 — 有文档且有光标且窗口激活时才需要（预览模式无光标，跳过）
        if self.editor_runtime.window_focused()
            && !self.ui_shell.active_overlay_is_modal()
            && !self.ui_shell.search_bar_has_keyboard_focus()
            && self.active_needs_cursor_blink_wakeup()
            && let Some(tab) = self.active_tab_session()
        {
            let (_, next_blink) = compute_cursor_phase(tab.cursor_blink_instant());
            earliest = Some(match earliest {
                Some(e) => e.min(next_blink),
                None => next_blink,
            });
        }

        // 2. Revision-aware file safety checks
        if self.editor_runtime.file_safety_worker_started() && !self.editor_is_empty() {
            let next_file_safety = self.editor_runtime.file_safety_next_check();
            earliest = Some(match earliest {
                Some(e) => e.min(next_file_safety),
                None => next_file_safety,
            });
        }

        earliest
    }

    pub(crate) fn init_window(
        &mut self,
        event_loop: &winit::event_loop::ActiveEventLoop,
    ) -> Result<(), GpuError> {
        let _t0 = std::time::Instant::now();

        let settings_started_at = Instant::now();
        let persisted = match crate::settings_io::load(&self.paths.settings_file) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[settings] failed to load settings: {}", e);
                crate::settings_io::PersistedSettings::default()
            }
        };
        self.platform.log_startup_stage(
            "settings_reload",
            settings_started_at.elapsed(),
            format_args!(""),
        );
        let mut attrs = WindowAttributes::default()
            .with_title(self.product.edition().name())
            .with_visible(false)
            .with_decorations(!cfg!(target_os = "windows"));
        #[cfg(target_os = "macos")]
        {
            use winit::platform::macos::WindowAttributesExtMacOS;

            attrs = attrs
                .with_titlebar_transparent(true)
                .with_title_hidden(true)
                .with_fullsize_content_view(true);
        }
        #[cfg(target_os = "windows")]
        {
            use winit::platform::windows::{CornerPreference, WindowAttributesExtWindows};

            let (window_icon, taskbar_icon) = windows_window_icons();
            // The undecorated shadow leaves a thin non-client border for DWM rounding.
            attrs = attrs
                .with_window_icon(Some(window_icon))
                .with_taskbar_icon(Some(taskbar_icon))
                .with_undecorated_shadow(true)
                .with_corner_preference(CornerPreference::Round);
        }
        if let (Some(w), Some(h)) = (persisted.window_width, persisted.window_height) {
            let scale_factor =
                event_loop.primary_monitor().map_or(1.0, |monitor| monitor.scale_factor());
            let logical_width = restored_window_dimension(
                w,
                persisted.window_geometry_is_logical,
                scale_factor,
                MINIMUM_WINDOW_WIDTH_LOGICAL,
            );
            let logical_height = restored_window_dimension(
                h,
                persisted.window_geometry_is_logical,
                scale_factor,
                MINIMUM_WINDOW_HEIGHT_LOGICAL,
            );
            attrs = attrs.with_inner_size(Size::Logical(LogicalSize::new(
                logical_width as f64,
                logical_height as f64,
            )));
        }
        let shared_font_system = self.resolve_startup_font_system();
        let font_size = self.persisted_font_size();
        let font_family = self.editor_runtime.settings().font_family.clone();
        let resume_started_at = Instant::now();
        self.editor_runtime
            .resume(event_loop, attrs, shared_font_system.clone(), font_size, &font_family)
            .map_err(|error| GpuError::SurfaceCreation(error.to_string()))?;
        self.platform.log_startup_stage(
            "runtime_resume",
            resume_started_at.elapsed(),
            format_args!(""),
        );

        let a11y_started_at = Instant::now();
        let window = self.editor_runtime.window().ok_or(GpuError::NoAdapter)?;
        if let Some(event_loop_proxy) = self.platform.event_loop_proxy().cloned() {
            self.platform.install_accessibility(PlatformAccessibilityAdapter::new(
                event_loop,
                window,
                event_loop_proxy,
            ));
        }
        self.platform.log_startup_stage("a11y_init", a11y_started_at.elapsed(), format_args!(""));

        // Align traffic lights and restore persisted window position before showing the window.
        let titlebar_pos_started_at = Instant::now();
        if let Some(window) = self.editor_runtime.window() {
            crate::sys::macos_titlebar::align_traffic_lights(window);
            if let (Some(window_x), Some(window_y)) = (persisted.window_x, persisted.window_y) {
                let window_size = window.outer_size();
                let monitor_bounds = window
                    .available_monitors()
                    .map(|monitor| {
                        let position = monitor.position();
                        let size = monitor.size();
                        (position.x, position.y, size.width, size.height)
                    })
                    .collect::<Vec<_>>();
                if window_position_has_visible_region(
                    window_x,
                    window_y,
                    window_size.width,
                    window_size.height,
                    &monitor_bounds,
                ) {
                    window.set_outer_position(winit::dpi::Position::Physical(
                        winit::dpi::PhysicalPosition::new(window_x, window_y),
                    ));
                } else {
                    eprintln!(
                        "[startup] ignored off-screen window position: ({window_x}, {window_y})"
                    );
                }
            }
        }
        self.platform.log_startup_stage(
            "titlebar_and_pos",
            titlebar_pos_started_at.elapsed(),
            format_args!(""),
        );

        // Follow system appearance after runtime creates the window.
        let theme_started_at = Instant::now();
        let system_theme = self
            .editor_runtime
            .window()
            .and_then(|window| window.theme())
            .unwrap_or(winit::window::Theme::Dark);
        self.rebuild_theme_state(system_theme);
        self.platform.log_startup_stage(
            "rebuild_theme",
            theme_started_at.elapsed(),
            format_args!(""),
        );

        let visible_started_at = Instant::now();
        if let Some(window) = self.editor_runtime.window() {
            window.set_ime_allowed(true);
            window.set_cursor(winit::window::CursorIcon::Text);
            window.set_visible(true);
        }
        self.platform.log_startup_stage(
            "window_set_visible",
            visible_started_at.elapsed(),
            format_args!(""),
        );

        // TextState and reshape worker are created and owned by EditorRuntime.
        let metrics = self.ui_metrics();
        let reshape_started_at = Instant::now();
        self.editor_runtime.start_reshape_worker(
            shared_font_system,
            metrics.font_size,
            font_family,
        );
        self.platform.log_startup_stage(
            "start_reshape_worker",
            reshape_started_at.elapsed(),
            format_args!(""),
        );

        let screen_h =
            self.editor_runtime.surface_size().map_or(600.0, |(_, height)| height as f32);
        // Clean up orphaned snapshot files once at startup
        let cleanup_started_at = Instant::now();
        self.workspace_services.store().cleanup_snapshot_orphans();
        self.platform.log_startup_stage(
            "cleanup_orphans",
            cleanup_started_at.elapsed(),
            format_args!(""),
        );

        let load_workspace_started_at = Instant::now();
        let loaded_workspace = self.workspace_services.store().load_workspace();
        self.platform.log_startup_stage(
            "load_workspace",
            load_workspace_started_at.elapsed(),
            format_args!(" has_workspace={}", matches!(loaded_workspace, Ok(Some(_)))),
        );

        if let Ok(Some(restored_snap)) = loaded_workspace {
            let viewport = self.viewport_dimensions(screen_h);
            let restore_started_at = Instant::now();
            if restore_workspace(
                &mut self.editor_runtime,
                restored_snap,
                viewport,
                metrics.line_height,
                &self.paths.snapshots_dir,
            )
            .is_ok()
            {
                let tabs = self.editor_runtime.tab_count();
                let dirty_tabs = self
                    .editor_runtime
                    .document_summaries()
                    .iter()
                    .filter(|summary| summary.dirty)
                    .count();
                let (active_lines, active_bytes) =
                    self.active_tab_session().map_or((0, 0), |tab| {
                        (tab.document().line_count(), tab.document().buffer_len())
                    });
                self.platform.log_startup_stage(
                    "restore_workspace",
                    restore_started_at.elapsed(),
                    format_args!(
                        " tabs={tabs} dirty_tabs={dirty_tabs} active_lines={active_lines} active_bytes={active_bytes}"
                    ),
                );
                self.refresh_file_monitor_roots();
                // Auto-scroll active tab into view after workspace restore
                let layout_started_at = Instant::now();
                let effect = self.update_entry_layout();
                self.apply_effect(effect);
                self.platform.log_startup_stage(
                    "update_entry_layout",
                    layout_started_at.elapsed(),
                    format_args!(""),
                );
                // Clear file_path so we don't double-open
                self.platform.clear_startup_file();
                // Initialize display map for the active tab (needed for scroll_anchor restore)
                if let Some(active_tab_id) = self.active_tab_id()
                    && let Some(active_index) = self.editor_tab_index(active_tab_id)
                {
                    self.init_display_map(active_index);
                }
            } else {
                let load_file_started_at = Instant::now();
                self.load_file();
                self.platform.log_startup_stage(
                    "load_startup_file",
                    load_file_started_at.elapsed(),
                    format_args!(" tabs={}", self.editor_runtime.tab_count()),
                );
            }
        } else {
            let load_file_started_at = Instant::now();
            self.load_file();
            self.platform.log_startup_stage(
                "load_startup_file",
                load_file_started_at.elapsed(),
                format_args!(" tabs={}", self.editor_runtime.tab_count()),
            );
        }

        let _t4 = std::time::Instant::now();
        if let Ok(paths) = self.workspace_services.store().load_pinned_paths() {
            self.restore_editor_pinned_paths(&paths);
        }
        self.platform.log_startup_stage("load_pinned", _t4.elapsed(), format_args!(""));

        // Ensure at least one document (untitled) when no file is opened
        if self.editor_is_empty() {
            let untitled_started_at = Instant::now();
            let effect = self.new_untitled_doc();
            self.apply_effect(effect);
            self.platform.log_startup_stage(
                "new_untitled_doc",
                untitled_started_at.elapsed(),
                format_args!(""),
            );
        } else {
            self.update_window_title();
        }
        self.platform.log_startup_stage("init_window_done", _t0.elapsed(), format_args!(""));
        Ok(())
    }
}

#[cfg(test)]
mod build_shell_inputs_tests {
    use super::App;
    use crate::document_fixture::DocumentFixture;

    use ui::plugin::ViewPlugin;
    use ui::sidebar::Visibility;

    #[test]
    fn windows_custom_titlebar_opts_into_native_rounding() {
        let source = include_str!("app_window.rs");
        let initialization = source
            .split_once("pub(crate) fn init_window(")
            .and_then(|(_, initialization)| initialization.split_once("#[cfg(test)]"))
            .map(|(initialization, _)| initialization)
            .expect("window initialization must precede the test module");

        assert!(initialization.contains(".with_decorations(!cfg!(target_os = \"windows\"))"));
        assert!(initialization.contains(".with_undecorated_shadow(true)"));
        assert!(initialization.contains(".with_corner_preference(CornerPreference::Round)"));
    }

    #[test]
    fn startup_does_not_hide_the_window_before_surface_acquisition() {
        let source = include_str!("app_window.rs");
        let transparent_window_call = ["set_window_alpha(window, ", "0.0)"].concat();

        assert!(!source.contains(&transparent_window_call));
    }

    #[test]
    fn accessibility_adapter_is_initialized_before_the_window_becomes_visible() {
        let source = include_str!("app_window.rs");
        let hidden_window = ["with_visible(", "false)"].concat();
        let adapter_creation = ["PlatformAccessibilityAdapter", "::new"].concat();
        let visible_window = ["window.set_visible(", "true)"].concat();

        let hidden_position = source.find(&hidden_window).expect("window must start hidden");
        let adapter_position =
            source.find(&adapter_creation).expect("accessibility adapter must be initialized");
        let visible_position = source.find(&visible_window).expect("window must become visible");

        assert!(hidden_position < adapter_position);
        assert!(adapter_position < visible_position);
    }

    #[test]
    fn macos_titlebar_and_window_position_are_configured_before_window_becomes_visible() {
        let source = include_str!("app_window.rs");
        let fullsize_attr = ["with_fullsize_content_view(", "true)"].concat();
        let outer_pos = ["window.", "set_outer_position("].concat();
        let visible_window = ["window.set_visible(", "true)"].concat();

        let fullsize_position =
            source.find(&fullsize_attr).expect("macOS fullsize content view must be configured");
        let outer_pos_position =
            source.find(&outer_pos).expect("persisted outer position must be restored");
        let visible_position = source.find(&visible_window).expect("window must become visible");

        assert!(fullsize_position < visible_position);
        assert!(outer_pos_position < visible_position);
    }

    #[test]
    fn persisted_window_position_requires_a_visible_region() {
        let monitors = [(0, 0, 1512, 982)];

        assert!(super::window_position_has_visible_region(1400, 400, 800, 600, &monitors));
        assert!(!super::window_position_has_visible_region(1582, 488, 800, 600, &monitors));
    }

    #[test]
    fn persisted_window_position_accepts_an_attached_secondary_monitor() {
        let monitors = [(0, 0, 1512, 982), (1512, 0, 1920, 1080)];

        assert!(super::window_position_has_visible_region(1582, 488, 800, 600, &monitors));
    }

    #[test]
    fn persisted_window_dimension_is_logical_across_display_scale_changes() {
        assert_eq!(super::logical_window_dimension(1600, 2.0), 800);
    }

    #[test]
    fn legacy_physical_window_geometry_keeps_a_usable_high_dpi_work_area() {
        assert_eq!(
            super::restored_window_dimension(1600, false, 4.0, super::MINIMUM_WINDOW_WIDTH_LOGICAL),
            super::MINIMUM_WINDOW_WIDTH_LOGICAL
        );
    }

    /// 辅助：创建含 n 个文档的 App 实例（无 GPU）。
    fn app_with_n_docs(n: usize) -> App {
        let mut app = App::new(None);
        for _i in 0..n {
            let _ = app.new_untitled_doc();
        }
        app.switch_workspace_for_test(0);
        app
    }

    #[test]
    fn tabs_mode_single_doc_hides_tabs() {
        let mut app = app_with_n_docs(1);
        app.editor_runtime
            .edit_settings(|settings| settings.view_mode = ui::view_mode::ViewMode::Tabs);
        let inputs = app.build_shell_inputs();
        assert!(!inputs.tabs_visible, "单文档 Tabs 模式下 tabs 应隐藏");
        assert_eq!(inputs.tabs_thickness, 0.0);
    }

    #[test]
    fn tabs_mode_multi_doc_shows_tabs() {
        let mut app = app_with_n_docs(3);
        app.editor_runtime
            .edit_settings(|settings| settings.view_mode = ui::view_mode::ViewMode::Tabs);
        let inputs = app.build_shell_inputs();
        assert!(inputs.tabs_visible, "多文档 Tabs 模式下 tabs 应可见");
        assert!(inputs.tabs_thickness > 0.0);
    }

    #[test]
    fn sidebar_mode_never_shows_tabs() {
        let mut app = app_with_n_docs(3);
        app.editor_runtime
            .edit_settings(|settings| settings.view_mode = ui::view_mode::ViewMode::Sidebar);
        let inputs = app.build_shell_inputs();
        assert!(!inputs.tabs_visible, "Sidebar 模式下 tabs 应始终隐藏");
    }

    #[test]
    fn editor_left_margin_clears_gutter_in_sidebar_mode() {
        let mut app = app_with_n_docs(1);
        app.editor_runtime
            .edit_settings(|settings| settings.view_mode = ui::view_mode::ViewMode::Sidebar);
        app.ui_shell.set_sidebar_pinned(true);
        app.ui_shell.set_sidebar_width_logical(220.0);
        app.ui_shell.set_sidebar_visibility(Visibility::Pinned);

        let line_count = 1000; // 4 位数 gutter，宽度可观
        let lm = app.editor_left_margin(line_count);
        let gutter_w =
            app.editor_runtime.settings().gutter_width(line_count) * app.ui_metrics().dpi;
        let sidebar_offset = app.ui_shell.sidebar_editor_left_offset(app.ui_metrics().dpi);
        // gutter 左边界必须不小于 sidebar 右边界
        assert!(
            lm - gutter_w >= sidebar_offset,
            "gutter [lm-gutter_w={}, lm={}] must not overlap sidebar [0, {}]",
            lm - gutter_w,
            lm,
            sidebar_offset
        );
    }

    #[test]
    fn sidebar_pinned_reserves_left_space() {
        let mut app = app_with_n_docs(2);
        app.editor_runtime
            .edit_settings(|settings| settings.view_mode = ui::view_mode::ViewMode::Sidebar);
        app.ui_shell.set_sidebar_pinned(true);
        let inputs = app.build_shell_inputs();
        assert!(inputs.sidebar_visible, "pinned sidebar 应可见");
        assert!(inputs.sidebar_thickness > 0.0, "pinned sidebar 应有厚度");
    }

    #[test]
    fn sidebar_not_pinned_no_space_reserved() {
        let mut app = app_with_n_docs(2);
        app.editor_runtime
            .edit_settings(|settings| settings.view_mode = ui::view_mode::ViewMode::Sidebar);
        app.ui_shell.set_sidebar_pinned(false);
        app.ui_shell.set_sidebar_visibility(Visibility::Hidden);
        let inputs = app.build_shell_inputs();
        assert!(inputs.sidebar_visible, "Sidebar 模式始终可见（含 Hidden 态汉堡按钮）");
        assert_eq!(inputs.sidebar_thickness, 0.5, "非 pinned 不挤占编辑器空间");
    }

    #[test]
    fn status_bar_present_when_enabled() {
        let mut app = app_with_n_docs(1);
        app.editor_runtime.edit_settings(|settings| {
            settings.set_view_mode(ui::view_mode::ViewMode::Tabs);
            settings.set_show_status_bar(true);
        });
        let inputs = app.build_shell_inputs();
        assert!(inputs.status_thickness > 0.0, "status bar 有厚度");

        app.editor_runtime.edit_settings(|settings| settings.show_status_bar = false);
        let inputs2 = app.build_shell_inputs();
        assert_eq!(inputs2.status_thickness, 0.0, "关闭时无厚度");
    }

    #[test]
    fn scrollbar_always_present() {
        let mut app = app_with_n_docs(1);
        app.editor_runtime
            .edit_settings(|settings| settings.view_mode = ui::view_mode::ViewMode::Tabs);
        let inputs = app.build_shell_inputs();
        assert!(inputs.scrollbar_thickness > 0.0, "scrollbar 应始终有厚度");
    }

    #[test]
    fn canvas_view_does_not_reserve_legacy_scrollbar() {
        let mut app = App::new(None);
        app.push_entry_for_test(
            DocumentFixture::new(vec!["canvas".to_string()], 10, 10.0),
            Box::new(CanvasPlugin),
        );
        app.switch_workspace_for_test(0);

        let inputs = app.build_shell_inputs();

        assert_eq!(
            inputs.scrollbar_thickness, 0.0,
            "画布视图必须使用覆盖式滚动条，不能预留旧右侧滚动条宽度"
        );
    }

    struct CanvasPlugin;

    impl ViewPlugin for CanvasPlugin {
        fn name(&self) -> &str {
            "canvas_shell_inputs_test"
        }

        fn mode(&self) -> ui::plugin::PluginMode {
            ui::plugin::PluginMode::Canvas
        }

        fn render(
            &mut self,
            _doc: &dyn textora_core::document::DocView,
            _bounds: ui::core::geom::Rect,
            _theme: &ui::theme::Theme,
            _shaper: &mut shaping::Shaper,
            _dpi_scale: f32,
        ) -> ui::core::paint::DrawList {
            ui::core::paint::DrawList::new()
        }
    }

    impl ui::plugin::ViewPluginCapabilities for CanvasPlugin {}

    #[test]
    fn dpi_field_is_set() {
        let app = app_with_n_docs(1);
        let inputs = app.build_shell_inputs();
        assert!(inputs.metrics.dpi > 0.0, "dpi 应 > 0");
        assert!((inputs.metrics.dpi - app.editor_runtime.scale_factor() as f32).abs() < 0.01);
    }
}

#[cfg(test)]
mod shutdown_sync_controller_boundary_tests {
    use super::App;

    fn has_direct_sync_controller_take(compact_source: &str) -> bool {
        let direct_take = ["self.sync_", "controller.take()"].concat();

        compact_source.contains(&direct_take)
    }

    #[test]
    fn shutdown_routes_product_cleanup_through_product_host() {
        let production_source = include_str!("app_window.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("app window production source should precede tests");
        let compact_production_source = production_source.split_whitespace().collect::<String>();

        assert!(
            compact_production_source.contains("ProductHost::shutdown(&mutself.product);"),
            "app shutdown must route product cleanup through ProductHost"
        );
    }

    #[test]
    fn direct_sync_controller_take_detector_rejects_field_take_without_rejecting_accessor() {
        let direct_take = ["self.sync_", "controller.take()"].concat();
        let accessor_take = ["self.take_sync_", "controller()"].concat();

        assert!(has_direct_sync_controller_take(&direct_take));
        assert!(!has_direct_sync_controller_take(&accessor_take));
    }

    #[test]
    #[cfg(feature = "sync")]
    fn shutdown_product_services_removes_configured_sync_controller() {
        let mut app = App::new(None);
        app.set_sync_controller(crate::sync_controller::SyncController::new_default(|| {}));

        app.shutdown_product_services();

        assert!(app.sync_controller().is_none());
    }
}

#[cfg(test)]
mod ime_preedit_tests {
    use super::App;
    use appkit_shell::editor_runtime::{EditorFocus, EditorInputContext};

    fn editor_input_context() -> EditorInputContext {
        EditorInputContext { focus: EditorFocus::Active, modal_blocked: false }
    }

    #[test]
    fn test_preedit_fields_default_empty() {
        let app = App::new(None);
        let (text, cursor) = app.editor_runtime.preedit();
        assert!(text.is_empty());
        assert!(cursor.is_none());
    }

    #[test]
    fn test_preedit_text_cleared_on_disable() {
        let mut app = App::new(None);
        // Simulate Preedit
        let context = editor_input_context();
        assert!(app.editor_runtime.update_preedit(context, "ni".to_string(), Some((0, 2))));
        // Simulate Disabled (IME off) — should clear
        let context = editor_input_context();
        assert!(app.editor_runtime.update_preedit(context, String::new(), None));
        let (text, cursor) = app.editor_runtime.preedit();
        assert!(text.is_empty());
        assert!(cursor.is_none());
    }

    #[test]
    fn test_preedit_stores_composing_text() {
        let mut app = App::new(None);
        let context = editor_input_context();
        assert!(app.editor_runtime.update_preedit(context, "nihao".to_string(), Some((5, 5))));
        let (text, cursor) = app.editor_runtime.preedit();
        assert_eq!(text, "nihao");
        assert_eq!(cursor, Some((5, 5)));
    }

    #[test]
    fn test_preedit_empty_string_with_cursor() {
        let mut app = App::new(None);
        // winit sends Preedit("", None) when composition is empty
        let context = editor_input_context();
        assert!(app.editor_runtime.update_preedit(context, String::new(), None));
        let (text, cursor) = app.editor_runtime.preedit();
        assert!(text.is_empty());
        assert!(cursor.is_none());
    }

    #[test]
    fn test_preedit_cursor_range() {
        let mut app = App::new(None);
        // Cursor highlighting bytes 1..3 in a 5-byte string
        let context = editor_input_context();
        assert!(app.editor_runtime.update_preedit(context, "abcde".to_string(), Some((1, 3))));
        let (_, cursor) = app.editor_runtime.preedit();
        assert_eq!(cursor, Some((1, 3)));
    }
}

#[cfg(test)]
mod ui_shell_alignment_tests {
    use crate::ui_shell::{ShellInputs, UiShell};

    use ui::core::{NoopMeasure, Rect, Screen};

    fn run(inputs: ShellInputs) -> Rect {
        let theme = ui::theme::test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();
        shell.set_title_bar_input(ui::title_bar::TitleBarInput {
            file_path: None,
            unsaved_title: None,
            sidebar_left: 0.0,
            titlebar_x: 0.0,
            can_toggle: false,
            toggled: false,
            toggle_label: None,
            toc_visible: false,
            toc_enabled: false,
            inspector: None,
            window_chrome: ui::title_bar::WindowChrome::Native,
            show_hamburger: !inputs.sidebar_visible,
        });
        shell.mark_layout_initialized_for_test();
        shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut m, &inputs);
        shell.editor_rect()
    }

    #[test]
    fn alignment_tabs_mode_with_scrollbar() {
        let r = run(ShellInputs {
            tabs_visible: true,
            tabs_thickness: 32.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 24.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 12.0,
            metrics: ui::settings::UiMetrics::from_settings(&ui::settings::Settings::new(), 1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        });
        // 标题栏 36 + 标签栏 32，下 24，右 12。
        assert_eq!(r, Rect::new(0.0, 68.0, 1188.0, 708.0));
    }

    #[test]
    fn alignment_sidebar_mode() {
        let r = run(ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 24.0,
            sidebar_visible: true,
            sidebar_thickness: 220.0,
            scrollbar_thickness: 12.0,
            metrics: ui::settings::UiMetrics::from_settings(&ui::settings::Settings::new(), 1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        });
        assert_eq!(r, Rect::new(220.0, 36.0, 968.0, 740.0));
    }

    #[test]
    fn alignment_sidebar_mode_with_search() {
        let r = run(ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: true,
            search_thickness: 28.0,
            status_thickness: 24.0,
            sidebar_visible: true,
            sidebar_thickness: 220.0,
            scrollbar_thickness: 0.0,
            metrics: ui::settings::UiMetrics::from_settings(&ui::settings::Settings::new(), 1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        });
        // Sidebar 220, TitleBar 36, SearchBar 28 → top=64, Status 24
        // editor = (220, 64, 980, 712)
        assert_eq!(r, Rect::new(220.0, 64.0, 980.0, 712.0));
    }

    #[test]
    fn alignment_search_bar_active() {
        let r = run(ShellInputs {
            tabs_visible: true,
            tabs_thickness: 32.0,
            search_visible: true,
            search_thickness: 28.0,
            status_thickness: 24.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: ui::settings::UiMetrics::from_settings(&ui::settings::Settings::new(), 1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        });
        // 标题栏 36 + 标签栏 32 + 搜索栏 28，下 24。
        assert_eq!(r, Rect::new(0.0, 96.0, 1200.0, 680.0));
    }

    #[test]
    fn alignment_tabs_mode_without_tab_strip_keeps_title_bar() {
        let r = run(ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: ui::settings::UiMetrics::from_settings(&ui::settings::Settings::new(), 1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        });
        assert_eq!(r, Rect::new(0.0, 36.0, 1200.0, 764.0));
    }
}

#[cfg(test)]
mod sidebar_hover_peek_tests {
    use super::App;
    use ui::sidebar::Visibility;

    #[test]
    fn hover_peek_sidebar_not_visible_to_dock() {
        let mut app = App::new(None);
        let _ = app.new_untitled_doc();
        app.switch_workspace_for_test(0);
        app.editor_runtime
            .edit_settings(|settings| settings.view_mode = ui::view_mode::ViewMode::Sidebar);
        app.ui_shell.set_sidebar_pinned(false);

        // 设置为 HoverPeek 态
        app.ui_shell.set_sidebar_visibility(Visibility::HoverPeek);

        let inputs = app.build_shell_inputs();
        assert!(inputs.sidebar_visible, "Sidebar 模式始终可见（HoverPeek 也需接收事件）");
        assert_eq!(
            inputs.sidebar_thickness, 0.5,
            "HoverPeek 状态下 sidebar_thickness 应为 0.5（浮层不挤占空间）"
        );
    }

    #[test]
    fn hover_peek_sidebar_width_not_zero_but_dock_ignores() {
        let mut app = App::new(None);
        let _ = app.new_untitled_doc();
        app.switch_workspace_for_test(0);
        app.editor_runtime
            .edit_settings(|settings| settings.view_mode = ui::view_mode::ViewMode::Sidebar);
        app.ui_shell.set_sidebar_pinned(false);
        app.ui_shell.set_sidebar_visibility(Visibility::HoverPeek);

        // current_width 返回 cfg.width（非零），但 editor_left_offset 为 0（浮层不占位）
        let hover_width = app.ui_shell.sidebar_current_width(app.ui_metrics().dpi);
        assert!(hover_width > 0.0, "HoverPeek 时 current_width 应 > 0（浮层面板宽度）");

        let inputs = app.build_shell_inputs();
        assert_eq!(
            inputs.sidebar_thickness, 0.5,
            "即使 current_width > 0，HoverPeek 的 editor_left_offset 为 0.5"
        );
    }

    #[test]
    fn hidden_sidebar_no_space() {
        let mut app = App::new(None);
        let _ = app.new_untitled_doc();
        app.switch_workspace_for_test(0);
        app.editor_runtime
            .edit_settings(|settings| settings.view_mode = ui::view_mode::ViewMode::Sidebar);
        app.ui_shell.set_sidebar_pinned(false);
        app.ui_shell.set_sidebar_visibility(Visibility::Hidden);

        let inputs = app.build_shell_inputs();
        assert!(inputs.sidebar_visible, "Sidebar 模式始终可见（Hidden 态需汉堡按钮）");
        assert_eq!(inputs.sidebar_thickness, 0.5, "Hidden 态不挤占编辑器空间");
    }

    #[test]
    fn pinned_sidebar_does_reserve_space() {
        let mut app = App::new(None);
        let _ = app.new_untitled_doc();
        app.switch_workspace_for_test(0);
        app.editor_runtime
            .edit_settings(|settings| settings.view_mode = ui::view_mode::ViewMode::Sidebar);
        app.ui_shell.set_sidebar_pinned(true);
        app.ui_shell.set_sidebar_visibility(Visibility::Pinned);

        let inputs = app.build_shell_inputs();
        assert!(inputs.sidebar_visible, "Pinned 时 sidebar 应 dock 占位");
        assert!(inputs.sidebar_thickness > 0.0);
    }
}

#[cfg(test)]
mod update_frame_skip_tests {
    use super::App;
    use crate::ui_shell::UiShell;

    use ui::core::{NoopMeasure, Rect, Screen};

    #[test]
    fn update_frame_skip_without_text_does_not_panic() {
        let app = App::new(None);
        // runtime 尚未初始化窗口资源时，应安全跳过
        app.build_shell_inputs(); // 不应 panic
        assert_eq!(
            app.ui_shell.editor_rect(),
            Rect::ZERO,
            "text=None 时 ui_shell 保持初始 ZERO rect"
        );
    }

    #[test]
    fn ui_shell_starts_with_zero_rect() {
        let shell = UiShell::new();
        assert_eq!(shell.editor_rect(), Rect::ZERO, "新建 UiShell 的 editor_rect 应为 ZERO");
    }

    #[test]
    fn update_frame_without_title_input_gives_full_screen() {
        let theme = ui::theme::test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();
        let inputs = crate::ui_shell::ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: ui::settings::UiMetrics::from_settings(&ui::settings::Settings::new(), 1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(1920.0, 1080.0), &theme, &mut m, &inputs);
        assert_eq!(shell.editor_rect(), Rect::new(0.0, 0.0, 1920.0, 1080.0));
    }
}

#[cfg(test)]
#[cfg(feature = "markdown")]
mod wake_time_tests {
    use super::App;
    use crate::document_fixture::DocumentFixture;
    use crate::plugins::editor::EditorPlugin;

    #[test]
    fn preview_mode_skips_cursor_blink_wake() {
        let mut app = App::new(None);
        let mut doc = DocumentFixture::new(vec!["hello".into()], 80, 10.0);
        doc.file_path = Some(std::path::PathBuf::from("test.txt"));
        app.push_entry_for_test(doc, Box::new(EditorPlugin::new()));
        app.switch_active_plugin();
        app.editor_runtime.set_window_focus(true);

        // 预览模式：allows_editing() == false，不应调度光标闪烁唤醒
        assert!(
            !app.active_tab_session().unwrap().runtime.plugin.allows_editing(),
            "txt plugin should be preview mode"
        );
        let wake = app.compute_next_wake_time();
        assert!(
            wake.is_none(),
            "preview mode should not schedule cursor blink wake, got {:?}",
            wake
        );
    }

    #[test]
    fn editor_mode_schedules_cursor_blink_wake() {
        let mut app = App::new(None);
        app.push_entry_for_test(
            DocumentFixture::new(vec!["hello".into()], 80, 10.0),
            Box::new(EditorPlugin::new()),
        );
        app.editor_runtime.set_window_focus(true);

        // 编辑模式：allows_editing() == true，应调度光标闪烁唤醒
        assert!(app.active_tab_session().unwrap().runtime.plugin.allows_editing());
        let wake = app.compute_next_wake_time();
        assert!(wake.is_some(), "editor mode should schedule cursor blink wake");
    }

    #[test]
    fn focused_search_uses_component_blink_deadline() {
        let mut app = App::new(None);
        app.editor_runtime.set_window_focus(true);
        app.ui_shell.set_search_input(ui::search_bar::SearchBarSnapshot {
            visible: true,
            ..ui::search_bar::SearchBarSnapshot::default()
        });
        let mut inputs = app.build_shell_inputs();
        inputs.search_visible = true;
        inputs.search_thickness = ui::search_bar::SEARCH_BAR_HEIGHT;
        app.ui_shell.mark_layout_initialized_for_test();
        let theme = ui::theme::test_theme();
        let mut measure = ui::NoopMeasure;
        app.ui_shell.update_frame(ui::Screen::new(800.0, 600.0), &theme, &mut measure, &inputs);
        app.ui_shell.focus_widget(ui::core::widget::ids::SEARCH_BAR);

        let deadline = app.ui_shell.next_search_cursor_blink_at();
        assert!(deadline.is_some());
        assert_eq!(app.compute_next_wake_time(), deadline);
    }

    #[test]
    fn unfocused_window_skips_blink_wake() {
        let mut app = App::new(None);
        app.push_entry_for_test(
            DocumentFixture::new(vec!["hello".into()], 80, 10.0),
            Box::new(EditorPlugin::new()),
        );
        app.editor_runtime.set_window_focus(false);

        // 窗口未聚焦时不应调度光标闪烁
        let wake = app.compute_next_wake_time();
        assert!(wake.is_none(), "unfocused window should not schedule blink wake, got {:?}", wake);
    }
}
