//! Routes settings and synchronization controls to their owners.

use crate::app::App;
use crate::app_effect::AppEffect;
use crate::dispatch::chrome::SettingsDispatchAction;
#[cfg(feature = "sync")]
use crate::sync_controller::{LibraryCommand, SyncControllerError, SyncRequest, find_invitation};
#[cfg(feature = "sync")]
use crate::sync_settings_types::SyncSettingsAction;
#[cfg(feature = "sync")]
use textora_sync::{DeviceId, LoopbackEndpoint, RemoteDeviceSpec, StaticSyncAddress};

#[cfg(feature = "sync")]
const SYNC_INVALID_ENDPOINT_NOTICE: &str = "Syncthing 地址无效";
#[cfg(feature = "sync")]
const SYNC_INVALID_API_KEY_NOTICE: &str = "API Key 无效";
#[cfg(feature = "sync")]
const SYNC_INVALID_REMOTE_DEVICE_NOTICE: &str = "远端设备信息无效";
#[cfg(feature = "sync")]
const SYNC_INVALID_REMOTE_ADDRESS_NOTICE: &str = "远端设备地址无效";
#[cfg(feature = "sync")]
const SYNC_REMOTE_NAME_REQUIRED_NOTICE: &str = "远端设备名称不能为空";
#[cfg(feature = "sync")]
const SYNC_LIBRARY_NOT_FOUND_NOTICE: &str = "资料库状态已更新，请重试";
#[cfg(feature = "sync")]
const SYNC_PENDING_FOLDER_NOT_FOUND_NOTICE: &str = "待接收资料库不存在";

#[cfg(feature = "sync")]
fn parse_sync_endpoint(candidate: &str) -> Result<LoopbackEndpoint, &'static str> {
    LoopbackEndpoint::parse(candidate.trim()).map_err(|_| SYNC_INVALID_ENDPOINT_NOTICE)
}

#[cfg(feature = "sync")]
fn parse_sync_remote_device(
    device_id: String,
    name: String,
    raw_addresses: String,
) -> Result<RemoteDeviceSpec, &'static str> {
    let device_id = DeviceId::parse(device_id.trim().to_owned())
        .map_err(|_| SYNC_INVALID_REMOTE_DEVICE_NOTICE)?;
    let name = name.trim().to_owned();
    if name.is_empty() {
        return Err(SYNC_REMOTE_NAME_REQUIRED_NOTICE);
    }

    let mut addresses = Vec::new();
    for address in raw_addresses.split(',').map(str::trim).filter(|value| !value.is_empty()) {
        if address == textora_sync::SYNCTHING_DYNAMIC_ADDRESS {
            continue;
        }
        addresses.push(
            StaticSyncAddress::parse(address.to_owned())
                .map_err(|_| SYNC_INVALID_REMOTE_ADDRESS_NOTICE)?,
        );
    }

    Ok(RemoteDeviceSpec { device_id, name, addresses })
}

#[cfg(feature = "sync")]
fn sync_controller_error_notice(error: SyncControllerError) -> &'static str {
    match error {
        SyncControllerError::InvalidApiKey => SYNC_INVALID_API_KEY_NOTICE,
        SyncControllerError::WorkerUnavailable => "同步服务暂不可用",
    }
}

impl App {
    pub(crate) fn dispatch_settings_view_action(
        &mut self,
        action: ui::settings_view::SettingsViewAction,
    ) -> AppEffect {
        let effect = match action {
            ui::settings_view::SettingsViewAction::SetThemeMode(mode) => {
                self.dispatch_settings_action(SettingsDispatchAction::SetThemeMode(mode))
            }
            ui::settings_view::SettingsViewAction::SetFontFamily(family) => {
                self.dispatch_settings_action(SettingsDispatchAction::SetFontFamily(family))
            }
            ui::settings_view::SettingsViewAction::SetFontSize(size) => {
                self.dispatch_settings_action(SettingsDispatchAction::SetFontSize(size))
            }
            ui::settings_view::SettingsViewAction::SetLineHeightRatio(ratio) => {
                self.dispatch_settings_action(SettingsDispatchAction::SetLineHeightRatio(ratio))
            }
            ui::settings_view::SettingsViewAction::SetWordWrap(enabled) => {
                self.dispatch_settings_action(SettingsDispatchAction::SetWordWrap(enabled))
            }
            ui::settings_view::SettingsViewAction::SetMarkdownFirstLineIndent(enabled) => self
                .dispatch_settings_action(SettingsDispatchAction::SetMarkdownFirstLineIndent(
                    enabled,
                )),
            ui::settings_view::SettingsViewAction::SetTextSpacingMode(mode) => {
                self.dispatch_settings_action(SettingsDispatchAction::SetTextSpacingMode(mode))
            }
            ui::settings_view::SettingsViewAction::SetShowLineNumbers(enabled) => {
                self.dispatch_settings_action(SettingsDispatchAction::SetShowLineNumbers(enabled))
            }
            ui::settings_view::SettingsViewAction::SetTabWidth(width) => {
                self.dispatch_settings_action(SettingsDispatchAction::SetTabWidth(width))
            }
            ui::settings_view::SettingsViewAction::SetViewMode(mode) => {
                self.dispatch_settings_action(SettingsDispatchAction::SetViewMode(mode))
            }
            ui::settings_view::SettingsViewAction::SetShowStatusBar(enabled) => {
                self.dispatch_settings_action(SettingsDispatchAction::SetShowStatusBar(enabled))
            }
            ui::settings_view::SettingsViewAction::RetryPersistence => AppEffect::PERSIST_SETTINGS,
        };
        self.refresh_settings_overlay();
        effect
    }

    #[cfg(feature = "sync")]
    pub(super) fn dispatch_sync_settings_action(
        &mut self,
        action: SyncSettingsAction,
    ) -> AppEffect {
        self.dispatch_sync_settings_action_with_folder_picker(action, &mut || {
            rfd::FileDialog::new().pick_folder()
        })
    }

    #[cfg(feature = "sync")]
    fn dispatch_sync_settings_action_with_folder_picker(
        &mut self,
        action: SyncSettingsAction,
        pick_folder: &mut dyn FnMut() -> Option<std::path::PathBuf>,
    ) -> AppEffect {
        self.submit_sync_settings_action(action, pick_folder).unwrap_or_else(|message| {
            if let Some(controller) = self.sync_controller_mut() {
                controller.push_local_error(message.to_owned());
            } else {
                eprintln!("[sync] {message}");
            }
            AppEffect::REDRAW
        })
    }

    #[cfg(feature = "sync")]
    fn submit_sync_settings_action(
        &mut self,
        action: SyncSettingsAction,
        pick_folder: &mut dyn FnMut() -> Option<std::path::PathBuf>,
    ) -> Result<AppEffect, &'static str> {
        use LibraryCommand::*;
        use SyncRequest::Library;
        use SyncSettingsAction::*;

        let request = match action {
            TestConnection { endpoint, api_key } => SyncRequest::TestConnection {
                endpoint: parse_sync_endpoint(&endpoint)?,
                api_key: api_key.expose().to_owned(),
            },
            ConfigureConnection { endpoint, api_key } => SyncRequest::Configure {
                endpoint: parse_sync_endpoint(&endpoint)?,
                api_key: api_key.expose().to_owned(),
            },
            PublishLibrary { remote_device_id, remote_name, remote_addresses } => {
                let Some(root) = pick_folder() else { return Ok(AppEffect::NONE) };
                let remote = parse_sync_remote_device(
                    remote_device_id,
                    remote_name,
                    remote_addresses.join(","),
                )?;
                Library(Publish { root, remote })
            }
            AcceptRemoteLibrary { folder_id, offered_by } => {
                let invitation = self
                    .sync_controller()
                    .and_then(|controller| {
                        find_invitation(
                            &controller.snapshot().pending_folders,
                            &folder_id,
                            &offered_by,
                        )
                    })
                    .cloned()
                    .ok_or(SYNC_PENDING_FOLDER_NOT_FOUND_NOTICE)?;
                let Some(empty_root) = pick_folder() else { return Ok(AppEffect::NONE) };
                Library(Accept { invitation, empty_root })
            }
            ScanLibrary { library_id } => Library(Scan(self.validated_library_id(library_id)?)),
            SetLibraryPaused { library_id, paused } => {
                Library(Pause { library_id: self.validated_library_id(library_id)?, paused })
            }
            RepairLibrary { library_id } => Library(Repair(self.validated_library_id(library_id)?)),
            RemoveLibraryMapping { library_id } => {
                Library(RemoveMapping(self.validated_library_id(library_id)?))
            }
            UnregisterLibrary { library_id } => {
                Library(Unregister(self.validated_library_id(library_id)?))
            }
        };
        self.sync_controller_mut()
            .ok_or(SyncControllerError::WorkerUnavailable)
            .and_then(|controller| controller.submit(request))
            .map(|_| AppEffect::REDRAW)
            .map_err(sync_controller_error_notice)
    }

    #[cfg(feature = "sync")]
    fn validated_library_id(&self, id: String) -> Result<String, &'static str> {
        self.sync_controller()
            .filter(|controller| {
                controller.snapshot().libraries.iter().any(|library| library.library_id == id)
            })
            .map(|_| id)
            .ok_or(SYNC_LIBRARY_NOT_FOUND_NOTICE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::AppAction;

    fn has_direct_sync_controller_field_access(compact_source: &str) -> bool {
        let sync_controller_field = ["self.sync_", "controller"].concat();

        compact_source.match_indices(&sync_controller_field).any(|(index, _)| {
            let suffix = &compact_source[index + sync_controller_field.len()..];
            !suffix.starts_with("()") && !suffix.starts_with("_mut()")
        })
    }

    #[test]
    fn dispatch_routes_sync_controller_access_through_app_accessors() {
        let production_source = include_str!("settings.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("dispatch production source should precede tests");
        let compact_production_source = production_source.split_whitespace().collect::<String>();

        assert!(
            !has_direct_sync_controller_field_access(&compact_production_source),
            "dispatch must use App sync-controller accessors"
        );
    }

    #[test]
    fn sync_controller_boundary_rejects_fields_without_rejecting_accessors() {
        let sync_controller_field = ["self.sync_", "controller"].concat();

        assert!(has_direct_sync_controller_field_access(&format!(
            "{sync_controller_field}.as_ref()"
        )));
        assert!(has_direct_sync_controller_field_access(&format!("{sync_controller_field}=None;")));
        assert!(!has_direct_sync_controller_field_access(&format!("{sync_controller_field}()")));
        assert!(!has_direct_sync_controller_field_access(&format!(
            "{sync_controller_field}_mut()"
        )));
    }

    #[test]
    fn settings_actions_apply_values_and_return_required_effects() {
        let mut app = App::new(None);

        assert!(
            app.dispatch_settings_view_action(ui::settings_view::SettingsViewAction::SetFontSize(
                18.0,
            ))
            .reshape
        );
        assert_eq!(app.editor_runtime.settings().font_size, 18.0);

        assert!(
            app.dispatch_settings_view_action(ui::settings_view::SettingsViewAction::SetThemeMode(
                ui::settings::ThemeMode::Light,
            ),)
                .redraw
        );
        assert_eq!(app.editor_runtime.settings().theme_mode, ui::settings::ThemeMode::Light);

        assert!(
            app.dispatch_settings_view_action(ui::settings_view::SettingsViewAction::SetViewMode(
                ui::view_mode::ViewMode::Tabs,
            ))
            .sync_window_chrome
        );
        assert_eq!(app.editor_runtime.settings().view_mode, ui::view_mode::ViewMode::Tabs);
    }

    #[test]
    #[cfg(feature = "sync")]
    fn sync_settings_action_reaches_existing_controller_validation() {
        let mut app = App::new(None);
        let sync_action = SyncSettingsAction::TestConnection {
            endpoint: "https://example.com".to_owned(),
            api_key: ui::core::widget::SensitiveText::new("secret".to_owned()),
        };
        let debug = format!("{sync_action:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("secret"));

        let effect = app.reduce_action(AppAction::Sync(sync_action), None);
        assert!(effect.redraw);
    }

    #[test]
    #[cfg(feature = "sync")]
    fn stale_sync_actions_do_not_prompt_or_submit_commands() {
        use crate::sync_controller::{SyncController, SyncNotice};
        let directory = tempfile::tempdir().expect("empty connection directory");
        let mut app = App::new(None);
        app.set_sync_controller(SyncController::for_test(&directory));
        let missing = || "missing".to_owned();
        for action in [
            SyncSettingsAction::ScanLibrary { library_id: missing() },
            SyncSettingsAction::SetLibraryPaused { library_id: missing(), paused: true },
            SyncSettingsAction::RepairLibrary { library_id: missing() },
            SyncSettingsAction::RemoveLibraryMapping { library_id: missing() },
            SyncSettingsAction::UnregisterLibrary { library_id: missing() },
            SyncSettingsAction::AcceptRemoteLibrary { folder_id: missing(), offered_by: missing() },
        ] {
            let message = if matches!(action, SyncSettingsAction::AcceptRemoteLibrary { .. }) {
                SYNC_PENDING_FOLDER_NOT_FOUND_NOTICE
            } else {
                SYNC_LIBRARY_NOT_FOUND_NOTICE
            };
            let effect = app.dispatch_sync_settings_action_with_folder_picker(action, &mut || {
                panic!("stale selection")
            });
            assert_eq!(effect, AppEffect::REDRAW);
            let controller = app.sync_controller_mut().expect("installed controller");
            assert_eq!(controller.snapshot().last_request_id, None);
            assert_eq!(
                controller.drain_notices(),
                [SyncNotice::LocalError { message: message.into() }]
            );
        }
    }

    #[test]
    #[cfg(feature = "sync")]
    fn publish_library_prompts_for_folder_before_validating_remote_fields() {
        let mut app = App::new(None);
        let mut folder_picker_call_count = 0;

        let effect = app.dispatch_sync_settings_action_with_folder_picker(
            SyncSettingsAction::PublishLibrary {
                remote_device_id: String::new(),
                remote_name: String::new(),
                remote_addresses: Vec::new(),
            },
            &mut || {
                folder_picker_call_count += 1;
                None
            },
        );

        assert_eq!(folder_picker_call_count, 1);
        assert_eq!(effect, AppEffect::NONE);
    }

    #[test]
    fn sidebar_settings_action_opens_modal_settings_view() {
        let mut app = App::new(None);

        let effect = app.reduce_action(AppAction::OpenSidebarSettingsMenu, None);

        assert!(effect.redraw);
        assert_eq!(app.ui_shell.overlays_count(), 1);
        assert!(app.ui_shell.active_overlay_is_modal());
    }

    #[test]
    #[cfg(feature = "sync")]
    fn sync_remote_input_parser_accepts_static_addresses_and_dynamic_placeholder() {
        let remote = parse_sync_remote_device(
            "ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG".to_owned(),
            "远端设备".to_owned(),
            " tcp://sync.example.com:22000, dynamic ".to_owned(),
        )
        .expect("valid sync remote input should parse");

        assert_eq!(
            remote.device_id.as_str(),
            "ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG"
        );
        assert_eq!(remote.name, "远端设备");
        assert_eq!(remote.addresses.len(), 1);
        assert_eq!(remote.addresses[0].as_str(), "tcp://sync.example.com:22000");
    }

    #[test]
    #[cfg(feature = "sync")]
    fn sync_remote_input_parser_rejects_invalid_device_or_address() {
        assert!(
            parse_sync_remote_device(
                "invalid".to_owned(),
                "远端设备".to_owned(),
                "dynamic".to_owned(),
            )
            .is_err()
        );
        assert!(
            parse_sync_remote_device(
                "ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG".to_owned(),
                "远端设备".to_owned(),
                "https://sync.example.com".to_owned(),
            )
            .is_err()
        );
    }
}
