> Status: draft
> Owner: Codex

# Textora 与 Notora 接手成本评估

评估基线为 `22875f7`。下文的符号、行号和统计反映评估时的代码。接手当前版本请先读[新人接手指南](../onboarding.md)。

**P0 进展** 已区分视图与文档事务、临时标签与输入法布局，明确同步轮次与保存入队结果。编辑分发、标签生命周期、会话恢复和关闭持久化已增加行为验证。构建与依赖说明已更新。

**P1 第一阶段** 按键翻译统一返回可选动作，编辑分发与只读选区移动分开。插件命中改用三态枚举，Markdown 明确区分正文与排版坐标。另存为增加写盘与路径确认阶段。同步分离写回模式选择、进度上报和结果提示。工作区外的插件实现需要更新 `EditableView::hit_test_edit_target` 返回值，写回调用者需要将 `WriteDispatchJob::run_locked` 的可选设备参数替换为 `WriteDispatchMode`。

**P1 第二阶段** 已处理下文第 5、7、9 项。Markdown 引擎移除隐式解引用，布局类型收为视图内部实现。纯文本首次排版和缓存命中共用可见行坐标，回归覆盖按 End 到折行边界、滚动后局部排版、空白和整行缓存起点。文档模型统一管理缓冲区写入、选区方向与撤销同步。当前入口与回归命令见[新人接手指南](../onboarding.md)。

工作区外的 Rust 调用者需同步迁移。原 `tb` 字段及 `tb()` 改用只读 `text_buffer()`，`doc_line_bytes()` 和 `doc_bytes_in_range()` 使用 `document_` 全称。直接移动缓冲区光标再调 `sync_cursor()` 的代码改用模型的移动方法。Markdown 调用方通过视图能力读取滚动信息，编辑场景使用 `MarkdownEditorView`。

**P1 第三阶段** 第 8 项已完成首批迁移。按原评估口径，`crates` 下对 Rust 源码的 `include_str!` 字面引用从本阶段开始时的 75 处降至 57 处。这个数字包含语法树检查，不能直接当作测试数量。

| 原来检查的写法 | 现在验证的行为 |
| --- | --- |
| 标签适配器的方法名、插件注册函数和事件类型的声明 | [标签切换与丢弃](../../crates/app/src/dispatch_boundary_tests.rs)保留正确文档，重绘由返回的效果触发。[系统打开事件](../../crates/app/src/app_lifecycle.rs)只消费一次，同一文件按产品版本选择视图。 |
| 保存方法名、删除文件的调用路径和菜单字段赋值 | [无法提交](../../crates/app/src/dispatch/tabs.rs)时保留草稿和磁盘原文。[保存完成](../../crates/app/src/app_lifecycle.rs)只关闭未再编辑的标签，冲突取消关闭与退出。后台文件删除后保留正文、恢复标题和原活动标签。 |
| 靠字符串拼接判断控制器归属与访问方式 | 在临时配置目录使用内存密钥存储，验证[校验错误](../../crates/app/src/dispatch/settings.rs)、[通知消费时机](../../crates/app/src/settings_overlay.rs)与[重复关闭](../../crates/app/src/app_window.rs)。 |
| Notora 绘制函数中几个条件语句的先后位置 | [检查实际帧](../../crates/notora-app/src/render/tests.rs)中的编辑区边框、遮罩、菜单和提示。打开浮层时隐藏提示，关闭后恢复。 |

本轮保留依赖方向、分发层禁止直接执行全局操作、逻辑尺寸访问等静态约束。启动顺序、系统菜单、窗口与辅助功能的原生时序仍有源码检查，后续优先补平台事件测试。无窗口保存用例使用通道接收真实工作线程通知，再交给产品事件入口处理，不覆盖原生事件循环投递。

**接手难度偏高。最费时间的是判断一次操作在什么条件下可以继续。** 例如，Markdown 预览不接收打字，但允许在可写文档上搜索替换。保存成功可以更新磁盘版本，却未必允许清除脏状态。Notora 的一次「拉取」还可能先写入远端。三条规则都能从实现和测试中找到，但很难从入口名称推断。

## 接手需要多久

假设一位熟悉 Rust、异步 I/O 和桌面应用的工程师全职接手，有可用的 macOS 环境，无原作者陪同。以下为从第一天起算的累计工作时间，按能独立完成的任务估计，未经新人实测。熟悉现有渲染管线或同步协议可缩短专项学习时间。

| 累计时间 | 达到的能力 | 验收方式 |
| --- | --- | --- |
| 1–2 天 | 建立模块地图，分清两个产品、三个构建入口和四种视图模式 | 用同一文件在两端走通点击、编辑、撤销和重开，指出正文、视图与保存状态的所有者 |
| 3–5 天 | 独立交付范围明确的小改动 | 能改一个控件或一条命令，知道需要覆盖哪些产品与测试 |
| 2–3 周 | 能独立改共享编辑和保存路径 | 解释搜索焦点、输入法、软换行、撤销合并和过期保存的行为，能写出跨层回归测试 |
| 4–6 周 | 能承担双产品日常维护与跨模块评审 | 能追踪笔记移动、关闭时另存、断线后恢复，能判断应修复产品、宿主还是视图 |
| 8–12 周 | 能主导高风险专项改造 | 能独立验证排版缓存、文件恢复和远端写回的故障路径。真实设备验收另取决于环境 |

主要不确定性是对 Unicode 排版、输入法及分布式写入恢复的经验。若近期只维护 Textora，可先跳过笔记库、加密与 Note Station，优先达到第三档。

## 代码地图与取样范围

按 Git 跟踪的 `crates/*/src/**/*.rs` 统计，18 个包、617 个 Rust 文件、339,075 行，包含单测、注释和空行，排除包外层的集成测试、示例与构建脚本。检查了全部包的清单与入口，按操作抽查实现和测试。文件长度只用来定位候选。例如 [sidebar/state.rs](../../crates/ui/src/widgets/sidebar/state.rs#L525) 共 1,975 行，第 525 行已进入测试模块。

| 目录分组 | 行数 | 先找谁，再看什么 |
| --- | ---: | --- |
| app、notora-app、textora-lite | 93,321 | 产品决定焦点、菜单和工作流。先看 [App](../../crates/app/src/app.rs#L28) 与 [NotoraRuntime](../../crates/notora-app/src/runtime.rs#L260) |
| core、appkit-core、appkit-shell | 49,495 | [TextBuffer](../../crates/core/src/buffer/text_buffer.rs#L67) 管文字历史，[DocumentModel](../../crates/appkit-core/src/document/model.rs#L16) 管文档，[ModelSession](../../crates/appkit-shell/src/editor_runtime/model_session.rs#L27) 按标签配对模型和运行态 |
| ui、shaping、render | 63,270 | 控件输入、字形簇、图集。排查绘制先看[宿主选哪条绘制路径](../../crates/appkit-shell/src/editor_runtime/editor_painter.rs#L194) |
| markdown、mindmap | 69,098 | 两种独立的视图实现。重点是源码投影、画布对象范围与编辑计划 |
| notora-core、notora-sync、encryption | 53,518 | 分清笔记目录索引、远端操作队列和加密容器三个持久化边界 |
| sync、file-watch、lsh、stdext | 10,373 | 分别处理 Syncthing、监听生命周期、语法高亮和底层工具，按需深入 |

## 优先简化的路径

### 1. 编辑权限藏在相差一个单词的方法名里

[ModelSession](../../crates/appkit-shell/src/editor_runtime/model_session.rs#L360) 的两个入口最终都调用 `apply_edit_to_tab`。其中 `apply_active_edit_transaction` 经 [TabSession::allows_editing](../../crates/appkit-shell/src/tab_session.rs#L109) 同时检查文档和插件，`apply_active_document_edit_transaction` 只检查文档。前者供[画布控件](../../crates/appkit-shell/src/editor_runtime/editor_pointer.rs#L416)使用，后者供[搜索替换](../../crates/app/src/dispatch/search.rs#L204)使用。[现有测试](../../crates/app/src/app_tests.rs#L4027)明确要求预览中可替换。

| 文档可写 | 视图接受编辑 | 视图内输入 | 文档级替换 |
| --- | --- | --- | --- |
| 是 | 是 | 允许 | 允许 |
| 是 | 否 | 拒绝 | 允许 |
| 否 | 任意 | 拒绝 | 拒绝 |

**建议** 将内部入口命名为 `apply_view_transaction`、`apply_document_transaction`，权限检查留在各自入口，共用既有提交函数。先用上表固定行为，保留公共 API 的兼容路径。不要把两个检查统一成同一个布尔值。

### 2. Textora 的按键处理需要读者在脑中模拟提前返回

[窗口层](../../crates/app/src/app_lifecycle.rs#L1146)先把非白名单按键交给搜索栏。[handle_keyboard](../../crates/app/src/events.rs#L142) 有时直接执行并调用 `apply_effect`，有时返回动作交给[队列](../../crates/app/src/dispatch/mod.rs#L80)。因此返回空列表既可能表示忽略，也可能表示已经完成编辑。

[dispatch_edit_command](../../crates/app/src/dispatch/editor.rs#L162) 在 272 行内处理只读选区、剪贴板、撤销边界、导航、保存、搜索和源码命令。在视图编辑权限稳定的前提下，后半段第 367 行开始的搜索分支无法接到插字、退格和回车。可编辑时这三种命令已在[事务路由](../../crates/app/src/dispatch/editor.rs#L624)中[转换成意图](../../crates/appkit-shell/src/edit_transaction.rs#L98)并返回，只读时已被白名单排除。实际搜索栏另有入口。

**建议** 先从键盘和菜单两个入口验证三种命令的实际接收者，再删除不可达分支。让键盘翻译返回明确的处理结果，由一个位置执行后续效果。把只读选区移动提取成接收 [ReadingPosition](../../crates/ui/src/plugin.rs#L91) 的纯函数，避免通过 [TabSession](../../crates/appkit-shell/src/tab_session.rs#L158) 退回 `(li, cp)` 再组装。保留输入法预编辑拦截、导航切断撤销合并及粘贴原子性。

### 3. Notora 的「拉取」可能写入远端，成功入队却返回 false

从[笔记保存完成](../../crates/notora-app/src/runtime/document_runtime.rs#L1530)到[记录保存观察](../../crates/notora-app/src/runtime/note_station_runtime.rs#L28)，再到[按映射分发](../../crates/notora-app/src/note_station.rs#L950)，传递的是本地落盘证据。工作线程还要核对激活代次和映射，才能决定是否入队。

- [publish_saved_changes](../../crates/notora-app/src/note_station/worker.rs#L814) 返回的 `true` 表示写锁繁忙，需要留待重试。正常入队、无需处理和已报告失败都返回 `false`。必须回到 [Vec::retain](../../crates/notora-app/src/note_station/worker.rs#L303) 才能解释。建议改名为 `try_enqueue_saved_changes`，返回 `RetryLater`、`Queued`、`Skipped`、`Failed` 等明确结果，部分成功保留成功数和失败数。由调度器决定保留哪些项。
- [run_pull](../../crates/notora-app/src/note_station/worker.rs#L1774) 先取得写锁，再尝试写回或恢复，随后构造拉取任务。[run_locked](../../crates/notora-sync/src/write_dispatch.rs#L480) 在完整范围且提供已验证设备时才进入可能写入的分支，仍要核对授权。局部重试走回读恢复。建议改名为 `run_sync_cycle`，在调用点明确选择 `RecoverOnly` 或 `SubmitIfAuthorized`，保留共享写锁、权限复核与[回读确认](../../crates/notora-sync/src/outbox/transition.rs#L233)。

先分离待处理命令调度和界面消息生成，保留同一工作线程。验收时验证[等待写锁、重连、暂停](../../crates/notora-app/src/note_station/worker.rs#L3380)，以及[丢失回执后的只读恢复](../../crates/notora-sync/src/write_dispatch/tests.rs#L1726)不会再次提交。

### 4. Notora 另存并关闭，状态分属几个阶段

以关闭未命名外部文件并选择保存为例，接手者需要拼出以下顺序。

1. [选择路径并提交](../../crates/notora-app/src/runtime.rs#L2207)。`PendingTabOperation::ExternalSaveAs` 按标签记录保存操作，另有按外部文件 ID 记录的[关闭意图](../../crates/notora-app/src/runtime/document_runtime.rs#L233)。
2. [磁盘完成](../../crates/notora-app/src/runtime/document_runtime.rs#L1508)。[文档模型](../../crates/appkit-core/src/document/model.rs#L333)只在修订号匹配时清除脏状态。另存为还要发出路径规范化命令。
3. [路径返回](../../crates/notora-app/src/runtime/document_completions.rs#L33)。[校验标签、外部文件与修订号](../../crates/notora-app/src/runtime/document_runtime.rs#L1026)后，才请求更新文件会话。
4. [更新完成](../../crates/notora-app/src/runtime/document_commands.rs#L80)。只有成功才取出关闭意图并再次请求关闭。另需关注[普通保存后的关闭判断](../../crates/notora-app/src/runtime.rs#L1716)。

[DocumentOutcome](../../crates/notora-app/src/runtime/document_runtime.rs#L66) 分开装载通知、动作、命令和重绘请求。[消费端](../../crates/notora-app/src/runtime.rs#L1644)决定各组执行顺序。单看结果构造处无法知道保存观察先于通知，通知又先于命令。

**建议** 在现有 `PendingTabOperation` 内为另存为显式区分等待写盘、等待路径确认，复用同一组身份字段。保留独立的关闭意图，因为普通保存也需要它。把校验与下一步命令的决策放在一处，I/O 仍留在执行端。先将[三份相同的修订检查](../../crates/notora-app/src/runtime/document_runtime.rs#L1560)合为 `is_saved_revision(tab_id, revision)`。用[成功关闭](../../crates/notora-app/src/runtime/tests.rs#L4082)作基准，补测保存中继续编辑、目标已打开、迟到或重复的路径回调。

### 5. Markdown 同名方法可能查询两份不同的布局

[BlockViewEngine](../../crates/markdown/src/view/mod.rs#L350) 持有文档布局和可选输入法替换布局，`Deref` 与 `DerefMut` 隐式指向前者。[displayed_layout()](../../crates/markdown/src/view/preedit.rs#L101) 在存在预编辑替换时返回后者。两层都有 `hit_test_anchor`，其中[布局层](../../crates/markdown/src/view/engine_navigation.rs#L85)处理排版坐标，[引擎层](../../crates/markdown/src/view/engine_navigation.rs#L618)还要把临时布局的字节映射回正文。增加一个几何查询时，很容易漏掉最后一次转换。

**建议** 从命中和光标几何开始，显式写出 `document_layout` 或 `displayed_layout()`，用 `hit_test_layout_anchor` 与 `hit_test_source_anchor` 区分返回值。逐处迁移后再评估移除隐式解引用。保留[源码代次和布局修订号的双重检查](../../crates/markdown/src/projection.rs#L461)，同一段正文换宽度后位置就可能过期。重点回归[替换选区的预编辑](../../crates/markdown/tests/wysiwyg_chain_regressions.rs#L429)、[中文粗体](../../crates/markdown/src/view/view_tests.rs#L2132)和[同一字节的两个折行落点](../../crates/markdown/src/projection.rs#L1035)。

### 6. 插件命中协议把三个业务结果编码为两层 Option

[EditableView](../../crates/ui/src/plugin.rs#L685) 的返回值经过 [TabSession](../../crates/appkit-shell/src/tab_session.rs#L231)，最后由[宿主匹配](../../crates/appkit-shell/src/editor_runtime/editor_pointer.rs#L660)。外层 `None` 要宿主继续命中，`Some(None)` 表示插件已判断未命中，`Some(Some(target))` 才有目标。调用方如果直接 `flatten()`，点击空白的行为就可能改变。

**建议** 在 UI 协议中定义纯数据枚举 `EditHitResult::{DelegateToHost, Miss, Hit(EditHitTarget)}`。先在宿主边界转换旧值并补三态测试，再迁移 [Markdown](../../crates/markdown/src/view/editor_view.rs#L690) 与[思维导图](../../crates/mindmap/src/mindmap_view.rs#L864)。保留宿主的[光标亲和性判断](../../crates/appkit-shell/src/editor_runtime/editor_pointer.rs#L806)以及[布局变化后重新命中](../../crates/appkit-shell/src/editor_runtime/mod.rs#L3137)的行为。UI 无需知道任何产品状态。

### 7. 纯文本光标行为要对照缓存命中和重新排版两条路径

[缓存路径](../../crates/appkit-shell/src/render_pipeline.rs#L651)与[重新排版路径](../../crates/appkit-shell/src/render_pipeline.rs#L1019)分别计算视觉行、屏幕行、横坐标和垂直移动的首选位置。后者显式处理按 End 后位于折行边界的情况，前者直接使用[默认归行规则](../../crates/appkit-shell/src/cursor_motion.rs#L155)，还要考虑缓存子集偏移。这里确认了实现差异，尚未复现用户可见的光标跳动。

**建议** 先让同一行以首次排版、缓存命中、滚动后子集三种方式绘制，比较 End、方向键、中文和空行的落点。只共享字节边界到视觉行的选择和行号换算，保留不同的字形数据读取方式。避免为统一接口额外复制字形簇。

### 8. 一部分测试要求实现保持原来的写法

扫描 `crates` 下的 Rust 文件，找到 102 处字面形式的 `include_str!("…rs")`，其中 21 处位于 [Notora smoke 测试](../../crates/notora-app/tests/smoke.rs#L34)。这是引用次数，并非失效测试数。典型例子是检查字段声明的完整字符串，以及[查找调用文本的相对次序](../../crates/app/src/dispatch/editor.rs#L1024)。改名或提取函数会使测试失败，保留原字符串却无法证明某个分支实际执行。

**建议** 先用焦点、命令和视图模式的组合，断言正文、选区、撤销和通知次数。覆盖后再去除对应的源码顺序断言。跨包禁止依赖继续由[架构检查](../../scripts/check_architecture.sh)负责。模块可见性优先交给 Rust 检查，保留有独立价值的静态约束。

### 9. 文档模型既有重复接口，也有方向相反的同步操作

[DocumentModel](../../crates/appkit-core/src/document/model.rs#L180) 的 `tb()` 和 `text_buffer()` 返回同一引用，另有公开字段 `tb`。[doc_line_bytes](../../crates/appkit-core/src/document/model.rs#L235) 与 `doc_bytes_in_range` 直接转发给全称方法。反过来，`cursor_offset()` 读取缓冲区，而 [sync_cursor_from_buffer](../../crates/appkit-core/src/document/model.rs#L355) 将光标和锚点读回模型，`sync_selection_to_buffer()` 在[执行编辑前](../../crates/appkit-core/src/edit.rs#L50)把选区写回缓冲区。`sync_cursor()` 又是前者的别名。读者需要分清哪些写法等价，哪些有方向要求。

**建议** 内部统一采用全称读取方法，先替换不带方向的同步调用。把[先移动再设锚点](../../crates/appkit-shell/src/edit_transaction.rs#L420)的操作收进模型，让模型负责与缓冲区交换选区。以反向选区、零宽选区、撤销恢复为验证条件，逐步限制直接写字段。保留缓冲区代次与文档修订号各自的用途。

## 可立即消除的阅读障碍

| 容易误读的地方 | 建议 |
| --- | --- |
| [构建别名](../../.cargo/config.toml#L2)中的 `cargo lite` 构建 [Standard](../../crates/app/src/main.rs#L4) 入口，`cargo textora-lite` 构建 [Lite](../../crates/textora-lite/src/main.rs#L4) 入口 | 文档统一称「精简功能构建」与「纯文本版」，前者增加 `compact` 别名，保留既有脚本 |
| [OpenDisposition::Preview](../../crates/appkit-shell/src/editor_runtime/contract.rs#L35)、[MarkdownView](../../crates/markdown/src/view/markdown_view.rs#L103)、[preview_byte](../../crates/markdown/src/view/preedit.rs#L21) | 分别表示可被替换的临时标签、只读视图、输入法临时字节。优先把局部名称改成 `transient_tab`、`markdown_preview`、`preedit_byte` |
| [core 顶部注释](../../crates/core/src/lib.rs#L1)还让人去找不存在的 `.deferred` 文件，[EditorPlugin](../../crates/appkit-shell/src/editor_plugin.rs#L10)仍称自己是待实现的占位插件 | 直接链接现有 TextBuffer，说明源码模式由宿主绘制，避免新人误给空的插件绘制函数补实现 |
| [README](../../README.md) 的包表漏列 `notora-sync`、`textora_lite`。[贡献指南](../../CONTRIBUTING.md)称测试覆盖全工作区 | 补齐两个包，明确区分 [Syncthing](../../crates/sync/src/lib.rs#L1) 和 [Note Station](../../crates/notora-sync/src/lib.rs#L1)。按[验证脚本](../../scripts/verify.sh)说明 `textora-sync` 需要单独跑测试 |

## 实施顺序与取舍

1. **第一批先降低误读成本。** 校正文档和过期注释，给两个编辑入口和同步阶段准确命名。每个命名变更先定位依赖源码字符串的测试，按不超过三个文件拆成独立小任务。
2. **第二批让关键决策可单测。** 依次处理键盘接收者、保存重试结果和命中三态。每次只替换一个决策点，前后用相同的输入和可观察结果对照。
3. **第三批处理跨阶段状态。** 另存为、输入法布局、缓存光标各自独立推进。先补失败与迟到结果用例，再迁移调用者。跨模块变更执行 `./scripts/verify.sh`，桌面行为另按[手工测试协议](../manual_test_protocol.md)走查。

不建议以拆小文件或删行数作为验收标准。[EditorRuntime 主实现](../../crates/appkit-shell/src/editor_runtime/mod.rs#L182) 单个实现块就有 143 个 `pub fn` 声明，先按任务标明推荐入口，减少同一操作的选择。保留文档与展示分离、[笔记移动日志和回滚](../../crates/notora-core/src/note_command.rs#L720)、远端回读确认。它们分别处理状态归属、跨文件与数据库的一致性、网络中断后的不确定结果。

**最终验收** 可让未参与重构的人独立回答三个问题，并指出对应测试。预览中为何可替换？旧保存完成后为何仍有未保存内容？哪一种同步重试绝不能产生第二次远端提交？如果仍需要逐个浏览整个运行时，接手成本就没有实质下降。
