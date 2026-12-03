SQLite session persistence can be selected in production with `GIRDER_SESSION_SQLITE=/path/to/sessions.db`.
It uses WAL, a single serialized writer, indexed session events, and preserves the existing directory
catalog as the default/fallback.
# Girder 完成计划

本文件记录已经完成的第一阶段。全量对齐的后续顺序在 `docs/full-alignment-plan.md`。

目标是让本仓库成为 DeepSeek Harness `0.2.3-alpha.2` 的可用后端：官方 Web UI 能连上，主 Agent 的工具、提示词和会话行为与上游稳定区一致。

参考代码在 `/data/workspace/github/deepseek-harness`（`dsh-v0.2.3-alpha.2`）。浏览器界面、桌面壳、`packages/experimental` 和 Cordis 插件运行时不在这个计划里。差距明细仍以 `docs/parity-gap.md` 为准；本文只排执行顺序。

## 完成线

下面四条都成立，才算这一阶段完成：

1. `girder serve --dist-index <upstream>/apps/web/dist/index.html` 能打开官方 Web UI，完成创建会话、流式回答、调用文件和 shell 工具、取消、恢复。
2. 发给模型的系统提示包含身份段、已挂载工具的上游指引，以及工作目录、沙箱和审批这三段运行时上下文。
3. 上游稳定区里本构建有底层模块的工具都已挂到模型可见工具表；名字对不上的自造近似物已删除或改名对齐。
4. `cargo test -p girder-core -p girder-cli -p girder-rpc` 的失败集合不比 2026-12-02 的基线大（已知的 PTY 与并行噪声除外）。

不追求：飞书/钉钉等连接器、PTC `run_code`、SQLite 查询引擎、Cordis 动态插件、ACP/SDK。这些留到本阶段验收之后再单独立项。

## 顺序

按「改完就能在真实请求里看见」排序。每一项做完再开下一项。

### 1. 模型每次请求都会读到的行为

- [x] 身份段，以及 bash / read / write / edit / apply_patch / glob / grep / jobs / web / lsp / workflow / subagent / present 的上游指引。只在对应工具已挂载时写入。
- [x] 运行时上下文：工作目录、沙箱策略、审批策略。放进已有的 context snapshot，不写进可缓存的系统段。
- [x] `turn/end` 按真实原因写 `Aborted` / `Blocked` / `Budget`。提供方中止写 `Aborted { cause: provider }`；`agent/pre-step` 拒绝写 `Blocked`；会话 token 预算耗尽在调用模型前写闭合的 `Budget` 回合。输出上限仍映射为 `Failed { code: MAX_TOKENS }`，并在同一回合的后续步骤上保持。取消路径仍不写 `turn/end`。
- [x] 补 `agent/pre-step`、`agent/request`、`agent/status`、`agent/error` 的生产派发。`agent/pre-step` 拒绝会阻断该步；`agent/request` 可改输出上限和推理力度，改 provider/model 会被忽略。`agent/turn` 保持原名，不改成 `agent/turn-stopping`。

### 2. 工具表与上游稳定区对齐

- [x] 用已有的 `schedule/` 包挂上 `schedule_create` / `schedule_edit` / `schedule_list` / `schedule_view`，并带上上游那句授权指引。当前仍是内存存储，创建后不会由定时循环投递。
- [x] 用已有的 `document/` 包挂上三个 office 工具；没有渲染引擎的操作明确返回 `no_renderer` 拒绝，不返回空成功。
- [x] 补 `read_image` 与 `str_replace_editor`，对照 `packages/fs` 里的上游实现。图片写入现有持久化
  attachment store；编辑器支持 view/create/str_replace/insert，并复用工作区边界和观察记录。
- [x] 将 `session_search`、`terminal_read` / `terminal_send` / `terminal_start`、`working_directory` 移出默认模型工具表。实现和终端 RPC 保留；会话目录状态仍供给 bash 与循环。

### 3. 让已经写好的投影和传输真正被调用

- [x] 把 `ProjectionHost` 接到会话读路径，从而启用 `session/window` 和 `session/projection_cache`。`session.state` / `session.follow` 的折叠走 host，持久缓存只在与 host 的线值一致时写回；`session.page`、`session.events` 和 follow 开场页的记录顺序走 `EventWindow`，窗口序与原页不一致时仍用原页。时间戳覆盖和 header / preset / goal 叠层保持不变。
- [x] 下发 `uplinkWindow`，让 `$events` 能发 `cancel`，并把 gateway 错误码对齐到上游词表。流打开把测好的窗口交给 `StreamOpen`；瀑布结算向持有它的 `$events` 代发送 `{type: cancel, eventId}`；mux 上的自造 `REFUSED` / `NOT_IMPLEMENTED` / `INVALID_ARGUMENTS` 改为上游 `gateway/*` 码。业务方法自己的 `RemoteError` 码不动。
- [x] 资源级授权 `MethodAccessResolver` 放到准入路径上。每次 `dispatch` 都会解析资源。默认不根据解析结果拒绝，也不替换策略看到的资源；`set_enforce_resolved_resources(true)` 之后，解析失败返回 `resource-invalid`，策略看到的是解析出的身份。

### 4. 验收

- [x] 用上游 `apps/web/dist` 走通：新会话、工具调用、取消、重开同一会话。取消用 `hold this turn` 拉出 Stop generating；点下后按钮消失，持久日志有 `user/message`、`turn/start`、`step/start`，没有 `turn/end`。刷新后同一会话标题和提示仍在。
- [x] 记录仍拒绝的方法和原因（`no_renderer`、`no_installer`、`no_platform`），确认 Web UI 对这些拒绝的展示可以理解。`office_render` 原文含 `code=no_renderer`。插件安装失败标题是 “The plugin could not be installed”，正文含 `code=no_installer`。`account.startSignIn` 以协议错误拒绝，对话框显示 “Could not sign in” / “Could not complete the operation. Try again.”。
- [x] 全量测试对照 2026-12-02 基线，失败集合不变。串行 `--no-fail-fast` 结果：core 仅剩已知 PTY 噪声 `terminal_local::a_read_with_nothing_to_read_returns_none`；CLI、RPC 及 doctest 全部通过。并行全量链接曾因磁盘耗尽触发 LLD `SIGBUS`，不属于测试失败。

## 当前

第 1 项的身份、工具指引、运行时上下文、真实 `turn/end` 原因和四条 agent 事件已经进入每次请求的路径。第 2 项已挂载
schedule 四工具和 office 三工具；schedule 仍缺真正投递循环，office 仍缺转换/渲染引擎。
第 2 项的范围外工具已离开默认模型工具表。第 3 项已接入：投影读路径、`uplinkWindow`、`$events` 的 `cancel` 帧、mux 网关错误码，以及默认关闭的资源级授权。

第 4 项已用上游 `apps/web/dist` 走通。离线会话完成了新建、模型回答、bash 工具调用，刷新后同一会话历史仍在。取消：输入 `hold this turn` 后出现 Stop generating，点下后按钮消失，会话不再显示 Running；持久日志留下用户消息、`turn/start` 和 `step/start`，没有 `turn/end`。刷新后会话标题和提示仍在。bash 被沙箱拒绝，界面原文是 `sandbox mode "workspace-write" is requested but no sandbox backend is usable on this host`。

三处拒绝都在界面上可读。`office_render` 的工具文本含 `code=no_renderer`。用 git 地址安装插件时，页面标题是 “The plugin could not be installed”，正文是 `code=no_installer; pluginManager.installBundle needs a package installer; this build mounts plugins at compile time`。登录对话框不渲染任意后端字符串：`account.startSignIn` 在未配置 Platform 时返回协议错误（消息含 `no_platform`），页面显示 “Could not sign in” 和 “Could not complete the operation. Try again.”。其余九个平台方法仍返回 JSON 体 `code=no_platform`。全量测试已对照基线，core 只剩已知 PTY 噪声，CLI、RPC 和 doctest 全部通过。
