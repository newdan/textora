# Notora 独立同步中心实施计划

验收依据为[已确认的设计稿](../specs/2026-12-14-notora-sync-center.md)。

**目标**　工作区概览、笔记详情与配置各有独立入口。
**架构**　互斥浮层由应用状态控制。面板复用表单与弹窗宿主，子页面由视图管理。
**技术栈**　Rust、Notora 应用层、ui 表单和事件回放。

## 全局约束

打开与关闭不拉取、不写入。同步权限、队列和存储格式不变。切换工作区清空旧选择和凭据。保留确认和预览。以下源码路径相对 `crates/notora-app/src`。

### 任务 1 工作区与笔记入口

- [x] 在 runtime/frame_runtime.rs 和 render 的测试中先验证两个入口能分别得到 `OverlayState::SyncCenter(SyncCenterTarget::Workspace)` 和 `OverlayState::SyncCenter(SyncCenterTarget::CurrentNote)`，且不出现设置侧栏。运行 `cargo test --offline -p notora-app --lib sync_center` 确认旧行为不符。
- [x] 在 state.rs 定义 `pub enum SyncCenterTarget { Workspace, CurrentNote }`。修改 action.rs、state/reduce.rs、state/title_focus.rs、runtime/note_station_runtime.rs、render.rs 及 render/ 下相关连接。保留 SyncAction::OpenCenter 打开工作区概览并核对来源，编辑器直接开详情，关闭后恢复焦点。渲染模型为 `sync_center: Option<crate::state::SyncCenterTarget>`，设置与中心互斥。同步模型到共享面板前调用 `self.settings_overlay.set_center_target(model.sync_center)`。将 SettingsOverlayAction::OpenSyncSettings 路由至设置的同步分类，重复帧不重置页面。
- [x] 验证两个入口，覆盖首次绘制前连续按两次 Escape 也能将焦点还给编辑器。

### 任务 2 精简配置

- [x] 在 notora_settings_view/sync.rs 和 notora_settings_view/sync/first_pull_tests.rs 先断言已连接用户看不到密码、验证码、队列和结果。运行 `cargo test --offline -p notora-app --lib notora_settings_view::sync`。
- [x] 由 notora_settings_view/sync/configuration.rs 组织配置页面。保留顶部单选、账号摘要与管理、首次预览、已有笔记预览与确认、真实写权限和自动同步。支持进入同步中心（SyncAction::OpenCenter），维护与诊断移到次级页面。回放测试按实际入口拆开。提供 `fn settings_back(&mut self) -> Option<SettingsOverlayAction>` 处理配置次页返回。
- [x] 重新运行定向测试，确认已连接、断开、首次预览、已有笔记和维护操作均通过。配置和中心共享核对表单。首次预览后，概览只提供「核对首次同步」，回到设置确认后才能开始首次同步。

### 任务 3 面板与导航

- [x] 在 settings_overlay_tests.rs 与 notora_settings_view.rs 验证四分类、点击外部、Escape 与窄屏。运行 `cargo test --offline -p notora-app --lib settings`。
- [x] 在 settings_overlay.rs 实现 `set_center_target(&mut self, target: Option<crate::state::SyncCenterTarget>)`，标题和尺寸随模式改变。notora_settings_view.rs 隐藏中心的侧栏和持久化信息，保留表单键盘操作。合并通用，资源限制移至工作区。
- [x] 重新运行上述测试，核对主题和键盘导航。使用窄窗口的真实控件坐标模拟点击，确认只发送一次同步操作。

### 任务 4 同步状态与详情

- [x] 在 notora_settings_view/sync/center.rs 验证空闲、暂停、离线、失败、待确认和返回。先运行 `cargo test --offline -p notora-app --lib sync_center`。
- [x] 用 `enum CenterPage { Overview, CurrentNote, Records, Outbox }` 管理导航。概览展示工作区、目标、上次成功和单一主操作。记录和待发送队列复用原操作。工作区更换时关闭旧浮层。notora_settings_view/sync/review_navigation.rs 按操作和目标匹配核对快照，关闭后清空选择。
- [x] 以本地 DSM 模拟服务回放回读、冲突、失败重试、离线附件恢复和队列操作。

## 发布验证

执行 `cargo fmt -p notora-app`、`./scripts/verify.sh` 与 `git diff --check`。通过后快进 main，运行 `./scripts/bundle-notora-mac.sh` 并验证应用包签名。
