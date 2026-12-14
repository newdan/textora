# Textora 与 Notora 新人接手指南

先看 [README 的启动命令和 crate 职责](../README.md)，再用这份指南追一次真实操作。不必先读历史计划，也不要假设两个产品走同一条事件链。

## 先认清状态归属

| 想知道什么 | 去哪里看 |
| --- | --- |
| 谁收到系统事件、决定当前操作？ | Textora 从 [`main.rs`](../crates/app/src/main.rs) 进入 [`app_lifecycle.rs`](../crates/app/src/app_lifecycle.rs)；Notora 从 [`main.rs`](../crates/notora-app/src/main.rs) 进入 [`events.rs`](../crates/notora-app/src/events.rs) 和 [`runtime.rs`](../crates/notora-app/src/runtime.rs)。产品层处理焦点、菜单、对话框及各自的业务策略。 |
| 正文、选区、撤销和脏状态在哪？ | [`DocumentModel`](../crates/appkit-core/src/document/model.rs) 持有 [`TextBuffer`](../crates/core/src/buffer/text_buffer.rs)，并维护光标、行索引、内容修订号和保存状态。缓冲区负责正文与撤销历史。 |
| 当前标签的视图和几何在哪？ | 共享宿主 [`EditorRuntime`](../crates/appkit-shell/src/editor_runtime/mod.rs) 按 `TabId` 组织编辑器工作区；[`TabRuntime`](../crates/appkit-shell/src/tab_runtime.rs) 持有视图插件和展示状态；[`TabSession`](../crates/appkit-shell/src/tab_session.rs) 借用模型和运行态。`DocumentPresentation` 不是正文的权威来源。 |
| 笔记库和编辑器工作区是同一个东西吗？ | 不是。Notora 域的 [`Workspace`](../crates/notora-core/src/workspace.rs) 指笔记库根及其元数据；壳层的 [`EditorTabSet`](../crates/appkit-shell/src/editor_tab_set.rs) 管打开的编辑器标签。笔记标识和 `TabId` 不能互换。 |

定位改动时，遵守 [`AGENTS.md`](../AGENTS.md) 的依赖规则：产品层把状态映射为纯数据输入，`ui` 不读取产品状态；共享壳层通过 [`ViewPlugin`](../crates/ui/src/plugin.rs) 使用视图能力，不直接依赖 Markdown 实现。

下面的走查针对流式 Markdown。`.mmap.md` 由 [`textora-mindmap`](../crates/mindmap/src/lib.rs) 提供画布视图，共用编辑器宿主，但不走流式 Markdown 排版。思维导图样式面板由 [共享壳层](../crates/appkit-shell/src/inspector_panel.rs) 适配到 [UI 组件](../crates/ui/src/widgets/inspector_panel.rs)，Notora 的加密笔记对话框在 [Notora 产品层](../crates/notora-app/src/encrypted_note_dialog.rs)。

## 先区分三种「预览」

| 代码入口 | 决定什么 |
| --- | --- |
| [`OpenDisposition::Preview`](../crates/appkit-shell/src/editor_runtime/contract.rs) | 临时标签的生命周期。下次预览可以替换未固定且无未保存修改的临时标签。可写权限另行判断。 |
| [`MarkdownView`](../crates/markdown/src/view/markdown_view.rs) | 只读阅读视图，拒绝直接打字。文档本身可写时，[搜索替换](../crates/app/src/dispatch/search.rs)仍能提交文档级事务。 |
| [`ReplacementPreedit`](../crates/markdown/src/view/preedit.rs) | 输入法临时布局。引擎内部用 `document_layout` 访问原文，用 `displayed_layout()` 查询当前屏幕几何。命中经 `hit_test_source_anchor` 映射回正文坐标。外部调用者用引擎的 `hit_test_byte` 查询正文字节，用 `scrollable()` 查询滚动位置。 |

提交已有编辑事务时，[`ModelSession`](../crates/appkit-shell/src/editor_runtime/model_session.rs) 的 `apply_view_transaction` 要求当前插件接受编辑，`apply_document_transaction` 可独立于视图操作。两者都拒绝修改只读文档。

## 用一份临时文档走查

在仓库根目录创建一个样例，先任选一个产品打开；退出后再用另一个产品重复，不要同时编辑同一个文件。

```bash
sample_dir=$(mktemp -d)
sample_path="$sample_dir/onboarding.md"
cat > "$sample_path" <<'EOF'
# 接手样例

这一段用来观察自动换行：**粗体中文前半段粗体中文后半段，点击这里再输入一个字**，然后撤销并保存。
EOF

# 二选一；Notora 的这个入口按外部文件打开，不导入笔记库。
cargo run -p textora-app --bin textora -- "$sample_path"
# cargo run -p notora-app --bin notora -- "$sample_path"
```

切到 Markdown 所见即所得编辑视图（不是源码或只读预览），缩窄编辑区直到段落换行。点击后半段的粗体中文，插入一个字，撤销一次，再重新输入并保存。最后切到源码或重开文件，确认保存的是 Markdown 源码，而不是屏幕上折行后的文字；视觉换行不会新增源码换行。下面按「点击 → 编辑 → 保存」的顺序追踪这次操作。

## 1. 点击映射：从屏幕像素回到源码字节

1. **产品先路由事件。** Textora 的 [`dispatch_editor_mouse_input`](../crates/app/src/dispatch/mouse.rs) 与 Notora 的 [`NotoraRuntime::route_pointer_event`](../crates/notora-app/src/runtime.rs) 把插件编辑区事件交给共享宿主的 [`handle_pointer_event`](../crates/appkit-shell/src/editor_runtime/editor_pointer.rs)。宿主使用当前绘制帧发布的内容矩形进行命中测试，并保存选区或画布拖拽会话。
2. **视图做坐标转换。** 两路都通过 [`TabSession`](../crates/appkit-shell/src/tab_session.rs) 调用 [`EditableView::hit_test_edit_target`](../crates/ui/src/plugin.rs)。`EditHitResult::DelegateToHost` 允许宿主继续定位字节，`Miss` 表示插件已处理空白点击，`Hit(target)` 给出光标、对象或清除焦点等目标。[Markdown 命中](../crates/markdown/src/view/engine_navigation.rs) 先用 `hit_test_layout_anchor` 在当前显示的布局上定位，再由 `hit_test_source_anchor` 将临时布局的偏移换回正文字节。反向查询从 [`cursor_rect_for_source_byte`](../crates/markdown/src/view/engine_caret.rs) 开始。
3. **投影找回源码，宿主放置光标。** 在 [`anchor_from_flat_line_and_visual_grapheme`](../crates/markdown/src/view/engine_navigation.rs) 跟进 [`SourceProjectionIndex::source_anchor_at`](../crates/markdown/src/projection.rs)，可看到视觉行与字素索引如何还原为 `SourceAnchor`。Textora 使用宿主的视觉光标策略，宿主通过 `hit_test_caret` 保留折行边界的亲和性，并以按下时的选区范围限制拖选。

**排查时区分三种量：** 像素是几何位置，视觉行和字素是本次排版里的位置，源码偏移是 UTF-8 字节索引。粗体标记可能不显示，中文又占多个字节，不能靠数屏幕字符算偏移。投影同时关联源码代数和布局修订号；换行边界的同一源码字节还可能对应两个视觉落点，由光标亲和性区分。纯文本视图不走这条 Markdown 投影链。

**纯文本视图。** 两端的源码指针都进入共享宿主。[`cursor_motion.rs`](../crates/appkit-shell/src/cursor_motion.rs) 按窗口 Y 坐标和滚动量找到可视行，再从排版后的字符簇确定横向落点。Textora 使用 [`source_pointer.rs`](../crates/appkit-shell/src/editor_runtime/source_pointer.rs) 中的视觉行策略，保留逻辑行、视觉行和字素，以区分折行边界和相邻空行。Notora 沿用按字符簇字节偏移命中的策略。

**纯文本光标绘制。** [`render_pipeline.rs`](../crates/appkit-shell/src/render_pipeline.rs) 把首次排版和缓存命中得到的可见行交给 `update_cursor_from_rows`。折行边界通常归下一行，按 End 后归上一行。排版省略的空格落在前一行末尾。`skipped_rows` 表示视口上方的行数，只在还原文档内的视觉行号时加回。`subset_start` 表示缓存从哪一行开始，缓存整行时始终为 0。

**纯文本选区。** 两端均通过 [`DocumentModel::source_line_selection_range`](../crates/appkit-core/src/document/model.rs) 获取三击选中的源码行，其中包含换行符。按住 Shift 单击时，宿主保留已有锚点。按词或行拖选时，Textora 按首次拖动的方向固定锚点。Notora 保存初始范围，指针拖回该范围时恢复原选区。

可从 [`view_tests.rs`](../crates/markdown/src/view/view_tests.rs) 的粗体中文命中和后续视觉折行命中用例开始：

```bash
cargo test -p textora-markdown --lib hit_test_byte_roundtrip_inside_cjk_bold_span
cargo test -p textora-markdown --lib hit_test_byte_on_later_plain_soft_wrap_uses_segment_source_range
cargo test -p textora-appkit-shell --lib horizontal_hit_
cargo test -p textora-appkit-shell --lib -- wrapped_cursor full_line_cache_keeps_row_zero empty_line_uses_left_margin
cargo test -p textora-markdown --lib replacement_preedit
cargo test -p textora-markdown --test wysiwyg_chain_regressions preedit_hit_after_longer_replacement
cargo test -p textora-app --lib -- mouse_plugin_miss mouse_uses_byte_hit_fallback semantic_text_caret
```

## 2. 编辑提交：从编辑意图到缓冲区变更

1. **先找到产品入口。** Textora 按键先经过 [`key_pressed`](../crates/app/src/app_lifecycle.rs) 的模态框、检查器和搜索框。剩余按键由 [`route_keyboard`](../crates/app/src/events.rs) 生成至多一个动作，交给 [`dispatch`](../crates/app/src/dispatch/mod.rs) 执行。输入法组合期间先拦截会改动正文的按键。插件可以直接返回编辑意图，通用编辑命令则由 [`dispatch_edit_command`](../crates/app/src/dispatch/editor.rs) 区分只读选区、事务、视觉导航和源码操作。原生菜单单独通过 `route_search_menu_action` 处理搜索框焦点。Notora 的 [`commit_editor_text` 和 `handle_editor_key_input`](../crates/notora-app/src/runtime.rs) 则将输入交给 [`EditorRuntime`](../crates/appkit-shell/src/editor_runtime/mod.rs)。
2. **把意图变成计划。** [`EditRequest`](../crates/ui/src/plugin.rs) 带上当前源码代数、光标和选区；[`MarkdownEditorView::plan_edit`](../crates/markdown/src/view/editor_view.rs) 为 Markdown 结构决定编辑策略。插件返回 `UseDefault` 时由调用方补默认计划；移动光标、改变选区或消费按键不等于修改正文。
3. **沿实际执行器找写入点。** Textora 和 Notora 的编辑入口都调用共享壳层的 [`edit_transaction::execute_edit_plan`](../crates/appkit-shell/src/edit_transaction.rs)。执行器验证代数与替换范围，按撤销历史规则写入 `DocumentModel` 持有的缓冲区。调用方随后更新展示和插件源码。
4. **分清「已编辑」和「已落盘」。** 正文变化后再看 `ContentChanged`、`DirtyChanged` 等通知。Notora 在 [`handle_editor_notification`](../crates/notora-app/src/runtime.rs) 用内容修订号调度符合条件的笔记自动保存；编辑提交本身并不代表磁盘已写入。

[文档模型](../crates/appkit-core/src/document/model.rs)用 `document_line_bytes()` 和 `document_bytes_in_range()` 读取源码，更底层的只读操作走 `text_buffer()`。应用选区时调用 `set_selection(anchor, cursor)`，反向选区保留方向，零宽选区保留锚点。构造编辑请求时过滤零宽选区。执行[文本替换](../crates/appkit-core/src/edit.rs)前先核对 `generation()`，模型将选区写入缓冲区以记录撤销历史，编辑或撤销后再从缓冲区读回光标和锚点。异步保存完成时核对的是 `content_revision()`。

以下测试覆盖键盘焦点、阅读选区和撤销合并。

```bash
cargo test -p textora-app --lib -- focused_search_handles explicit_edit_commands preview_selection_crosses
cargo test -p textora-app --lib editing_boundary_audit_undo_redo_restores_exact_source_and_cursor
cargo test -p textora-appkit-shell --lib typing_without_navigation_coalesces_into_one_undo_entry
cargo test -p textora-appkit-shell --lib -- reverse_selection_survives zero_width_selection_keeps_anchor
```

## 3. 保存完成：从异步快照到清除脏状态

1. **产品决定何时保存、保存什么。** Textora 从 [`save_active_entry`](../crates/app/src/dispatch/commands.rs) 进入 [`submit_editor_save`](../crates/app/src/app_tab.rs)，必要时先选择另存路径。Notora 的 [`DocumentRuntime::save_manually`](../crates/notora-app/src/runtime/document_runtime.rs) 将工作区笔记交给自动保存调度器立即处理；已有外部文件直接提交保存，未命名外部文件先选路径。本指南的临时文件走外部文件分支；要观察自动保存，应在 Notora 的测试笔记库新建一篇笔记。
2. **共享宿主准备快照并交给后台。** [`EditorRuntime::prepare_save` / `prepare_save_as`](../crates/appkit-shell/src/editor_runtime/mod.rs) 准备带 `TabId`、内容修订号、目标路径、预期磁盘版本和序列化内容的 `PreparedDocumentSave`。[`document_save.rs`](../crates/appkit-shell/src/editor_runtime/document_save.rs) 的后台路径调用 [`save_serialized_if_unchanged`](../crates/appkit-core/src/file_safety.rs)，发现外部修改则返回冲突；加密笔记可在落盘前转换保存载荷。
3. **产品收结果，模型决定是否变干净。** Textora 在 [`drain_save_results`](../crates/app/src/app_lifecycle.rs) 收取结果；Notora 在 [`DocumentRuntime::drain_save_completions`](../crates/notora-app/src/runtime/document_runtime.rs) 收取结果。两边都调用 `EditorRuntime::apply_save_completion`，成功结果按 `TabId` 找回文档。仍存在的文档由 [`DocumentModel::apply_save_completion`](../crates/appkit-core/src/document/model.rs) 更新磁盘版本，但**只有保存的内容修订号仍是当前修订号，才会清除脏状态**。因此「快照写成功」不等于「刚刚的新编辑也保存了」。
4. **最后才处理产品后续动作。** 例如 Textora 的保存后关闭、Notora 的冲突重试或待保存再移动的笔记。Notora 在 [`apply_document_outcome`](../crates/notora-app/src/runtime.rs) 依次处理通知、产品动作和[文档命令](../crates/notora-app/src/runtime/document_commands.rs)，再应用壳层 effect；例如未命名外部文件另存为，要等[路径规范化完成](../crates/notora-app/src/runtime/document_completions.rs)并更新会话后，才触发待处理的关闭。排查时同时核对 `TabId`、保存的内容修订号和当前脏状态，而不是只看成功通知。

可直接验证旧快照完成后保留新编辑，以及已关闭标签的成功结果不再更新文档：

```bash
cargo test -p textora-appkit-core --lib stale_save_completion_keeps_newer_edits_dirty
cargo test -p textora-appkit-shell --lib late_save_completion_after_close_is_ignored
```

### Notora 另存并关闭

[`PendingExternalSaveAs`](../crates/notora-app/src/runtime/document_runtime.rs) 按标签记录外部文件 ID、提交时的内容修订号和阶段。关闭意图单独按文件 ID 保存，普通保存也使用它。

| 当前阶段 | 接受的结果 | 后续动作 |
| --- | --- | --- |
| `AwaitingDisk` | 对应修订的写盘结果 | 成功后进入 `AwaitingCanonicalPath` 并请求解析路径。失败时撤销待关闭请求 |
| `AwaitingCanonicalPath` | 同一标签、外部文件和修订的路径结果 | 成功时[更新文件会话](../crates/notora-app/src/runtime/document_commands.rs)。如果用户继续编辑，保留新输入并取消自动关闭 |
| 已完成或标签已关闭 | 无 | 忽略迟到的路径结果 |

检查时运行 `cargo test -p notora-app --lib -- save_as_ successful_untitled_save stale_save_rejects --test-threads=1`。笔记移到废纸篓、移动目录、更新标题共用 `is_saved_revision`。旧保存结果会阻止前两种操作，标题更新会重试。

## 4. 笔记保存后哪些操作会写入远端

Textora 的 [`textora-sync`](../crates/sync/src/lib.rs) 管理 Syncthing。Notora 使用独立的 [`notora-sync`](../crates/notora-sync/src/lib.rs) 对接 Synology Note Station。前面的外部文件样例不会进入笔记写回队列。

1. **本地落盘。** [`drain_save_completions`](../crates/notora-app/src/runtime/document_runtime.rs) 为成功保存的工作区笔记记录路径和摘要。[`apply_document_outcome`](../crates/notora-app/src/runtime.rs) 先向同步模块报告本次落盘，再依次处理编辑通知、产品动作、文档命令与窗口效果。
2. **审查与入队。** [`observe_saved_changes`](../crates/notora-app/src/note_station.rs) 按工作区和笔记本映射筛选观察记录。[`try_enqueue_saved_changes`](../crates/notora-app/src/note_station/worker.rs) 调用保存审查，复核连接代次和写回设置。写锁繁忙时返回 `RetryLater`，保留观察记录。离线也可以入队。
3. **同步与确认。** 同一后台线程的 `run_sync_cycle` 在写回和拉取期间持有同一把写锁。只有完整同步且设备已核验时才选择 `SubmitIfAuthorized`，其余情况使用 `RecoverOnly`。[`WriteDispatchJob::run_locked`](../crates/notora-sync/src/write_dispatch.rs) 复核范围和写入权限。局部重试只回读恢复，不能重新提交。确认远端结果时查看[队列状态转换](../crates/notora-sync/src/outbox/transition.rs)。

下面的回归用例使用本地临时库和模拟服务。

```bash
cargo test -p notora-app --lib -- only_full_sync_with_verified_device retry_after_writer_release_enqueues_once_and_clears_the_observation
cargo test -p notora-sync --lib a_scoped_retry_recovers_a_lost_edit_response_with_only_read_permission
```

## 从产品入口验证跨层操作

改动调用路径时，先在产品入口发起操作，再检查文档、磁盘或绘制结果。下表列出了可以直接运行的用例。无窗口测试使用临时工作区，保存测试通过通道接收后台线程的完成通知。

| 排查场景 | 观察结果 | 回归命令 |
| --- | --- | --- |
| 标签切换、系统打开和外部删除 | 活动标签、插件、草稿和重绘请求 | `cargo test -p textora-app --lib -- typed_tab_switch shell_product_wake deleting_an_inactive` |
| 保存后关闭 | 比对落盘快照与当前正文，检查冲突后是否取消关闭和退出 | `cargo test -p textora-app --lib -- unavailable_save_queue save_completion_closes save_conflict_cancels` |
| 同步设置 | 校验错误只产生一次，设置页关闭时保留待处理通知 | `cargo test -p textora-app --lib -- sync_settings_action_reaches sync_notices_wait shutdown_product_services` |
| Notora 弹窗、菜单与悬浮提示 | 检查当前帧的覆盖层次序与提示可见性 | `cargo test -p notora-app --lib product_overlays_cover` |

## 改动前后怎么验证

- **先跑离改动最近的测试。** 点击错误先区分几何命中和源码投影；输入或撤销错误先确定产品执行器；保存错误先区分磁盘冲突、旧修订完成和产品后续动作。
- **检查不同构建的插件选择。** 工作区测试会合并依赖功能。改动文件打开、视图切换或会话恢复时，另跑下表中的命令，确认同一份 `.md` 文件会进入预期的编辑器。

  | 构建 | 打开 Markdown 文件 | 应用单测 |
  | --- | --- | --- |
  | 精简功能构建 `cargo compact` | Markdown 编辑器，可切换到源码 | `cargo test -p textora-app --no-default-features --features markdown,sync --lib` |
  | 纯文本版 `cargo textora-lite` | 源码编辑器，无阅读视图 | `cargo test -p textora-app --no-default-features --lib` |

- **跨层改动再跑** [`./scripts/verify.sh`](../scripts/verify.sh)。[README](../README.md#验证) 说明它默认覆盖哪些检查，以及如何单独跑 `textora-sync`；常规验证不是桌面交互测试。
- **编辑行为涉及原生窗口时，补一次手动走查。** [`scripts/verify-editing.sh`](../scripts/verify-editing.sh) 提供专项用例和审计产物；脚本不会替你实际操作窗口。用同一份临时 Markdown 分别检查两个产品的点击、输入、撤销和重开结果。
