# Girder 全量对齐计划

目标是让 Girder 的稳定区后端行为与 DeepSeek Harness `0.2.3-alpha.2` 对齐。度量是一次真实请求里模型和官方 Web UI 能观察到的行为，不是源码行数相同。

参考代码在 `/data/workspace/github/deepseek-harness`。`packages/client`、`packages/experimental`、`packages/test-support`、`apps/web`、`apps/desktop` 和生成的 Cordis catalog 不计入。差距明细仍以 `docs/parity-gap.md` 为准。上一阶段的范围和验收记录在 `docs/completion-plan.md`。

## 完成线

下面六段都成立，才算这一目标完成：

1. 官方 Web UI 能完成创建会话、流式回答、文件和 shell 工具、取消、恢复、定时任务投递、插件安装失败或成功的真实结果、账号登录失败或成功的真实结果。
2. 模型可见工具与上游稳定区一致，包括 `run_code`。每个工具在没有后端时返回明确拒绝，有后端时走同一条执行路径。
3. 会话、定时任务和设置可以在进程重启后恢复。SQLite 是上游的持久化后端，目录 JSONL 可以保留为一种后端，但不能是唯一后端。
4. 沙箱在当前主机上能执行 `workspace-write`。做不到的平台要在启动时说明，而不是在工具结果里临时失败。
5. 插件、PTC、ACP、SDK、连接器和 Cordis host 都有可运行的后端路径。连接器可以按配置关闭，关闭时方法返回明确的未配置拒绝。
6. `cargo test -p girder-core -p girder-cli -p girder-rpc` 的失败集合不比当时的基线大。已知 PTY 与并行噪声单独记录。

## 顺序

每一项做完再开下一项。做完的标准是对应测试加上一次真实调用，不是模块文件存在。

### 1. 已经有模块、但还没进入运行路径的行为

- [x] 定时任务投递到已有会话。`LiveScheduleStore` 只武装带 `session` 的任务；`girder serve` 启动循环，到期后把 prompt 写入该会话并开始回合。存储仍是进程内存，重启丢失。没有会话的任务只存储，`armed` 为 false。
- [ ] 定时任务的另外两种目的地：第一次到期新建一个会话，以及每次到期新建会话。补投递记录和重启后的持久化。忙碌会话排队，而不是把这次发生算作失败后跳到下一次。
- [ ] `agent/request-error` 接入重试路径，并让已有的 `llm/retry_event.rs` 被生产代码调用。
- [ ] 补齐仍缺的模型工具：`list_session`、`list_workspace`、`session_send_message`、`list_subagent_models`、`load_workspace_dependencies`、`plugin_manager`、`plugin_market`、`pwsh`。`cordis_inspect` 和 `run_code` 留到各自的运行时落地。
- [ ] 系统提示补上仍缺的上游段落，先补 goal 段和剩余已挂载工具的指引。
- [ ] 让当前主机的 `workspace-write` 沙箱可用。没有可用后端时，启动横幅说明原因。

### 2. 持久化

- [ ] 会话 SQLite 后端，并接入生产读路径。
- [ ] v1 到 v4 的迁移链在打开旧会话时真正运行。
- [ ] 定时任务和投递记录写入同一持久化后端，重启后继续触发。

### 3. 外部能力

- [ ] Office 转换和渲染。没有引擎时继续返回 `no_renderer`，有引擎时 `office_render` 返回真实产物。
- [ ] 插件安装器。`pluginManager.installBundle` 能安装一个本地包；没有安装器时保持现在的 `no_installer` 失败。
- [ ] Platform 账号。配置了端点后 `startSignIn` 能发起登录；没配置时保持现在的登录失败对话框。

### 4. 执行引擎和插件运行时

- [ ] PTC：`run_code`、隔离运行时、嵌套工具调用和子调用配额。
- [ ] Cordis host runner 和 `tool-cordis` 的手写部分。生成 catalog 用上游脚本产物，不手写。
- [ ] ACP 与 SDK server。

### 5. 连接器和其余宿主包

- [ ] 飞书、钉钉、企微、Notion、Linear、腾讯文档、腾讯会议。未配置的连接器返回明确拒绝。
- [ ] `lsp-stdio`、`storage-domain`、`typert/loader`、webserver 路由表和路由级鉴权。
- [ ] `sandbox-windows-acl` 只在 Windows 构建启用。

### 6. 事件面收尾

- [ ] 补齐仍未派发的 host 事件。优先会话、文件系统、模型和 workflow 这些已经有生产者的域。没有生产者的事件不造空派发。

## 当前

第 1 项的第一块已经进入 `girder serve`：带会话 id 的定时任务会到期投递。新建会话、每次新建、持久化、忙碌排队和重启恢复还没做。
