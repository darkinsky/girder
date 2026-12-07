# Girder 全量对齐计划

目标是让 Girder 的稳定区后端行为与 DeepSeek Harness `0.2.3-alpha.2` 对齐。度量是一次真实请求里模型和官方 Web UI 能观察到的行为，不是源码行数相同。

参考代码在 `/data/workspace/github/deepseek-harness`。`packages/client`、`packages/experimental`、`packages/test-support`、`apps/web`、`apps/desktop` 和生成的 Cordis catalog 不计入。差距明细仍以 `docs/parity-gap.md` 为准。上一阶段的范围和验收记录在 `docs/completion-plan.md`。

## 完成线

下面六段都成立，才算这一目标完成：

1. 官方 Web UI 能完成创建会话、流式回答、文件和 shell 工具、取消、恢复、定时任务投递、插件安装失败或成功的真实结果、账号登录失败或成功的真实结果。
2. 模型可见工具与上游稳定区一致，包括 `run_code`。每个工具在没有后端时返回明确拒绝，有后端时走同一条执行路径。
3. 会话、定时任务和设置可以在进程重启后恢复。SQLite 是上游的持久化后端，目录 JSONL 可以保留为一种后端，但不能是唯一后端。
4. 沙箱在当前主机上能执行 `workspace-write`。做不到的平台要在启动时说明，而不是在工具结果里临时失败。
5. 插件、PTC、ACP、SDK 和连接器都有可运行的后端路径。连接器可以按配置关闭，关闭时方法返回明确的未配置拒绝。Cordis host 不在本项目范围内。
6. `cargo test -p girder-core -p girder-cli -p girder-rpc` 的失败集合不比当时的基线大。已知 PTY 与并行噪声单独记录。

## 顺序

每一项做完再开下一项。做完的标准是对应测试加上一次真实调用，不是模块文件存在。

### 1. 已经有模块、但还没进入运行路径的行为

- [x] 定时任务投递到已有会话。`LiveScheduleStore` 只武装带 `session` 的任务；`girder serve` 启动循环，到期后把 prompt 写入该会话并开始回合。存储仍是进程内存，重启丢失。没有会话的任务只存储，`armed` 为 false。
- [x] 定时任务的另外两种目的地：第一次到期新建一个会话，以及每次到期新建会话。`ScheduleTarget`、投递记录、JSON/SQLite 恢复、忙碌会话入队都已接入。
- [x] `agent/request-error` 已接入重试路径；生产 `AgentRuntime` 配置 `RetryPolicy`，并写入 `llm/retry` / `llm/retry-started` 事件。
- [x] 模型工具已补齐：`list_session`、`list_workspace`、`session_send_message`、`list_subagent_models`、`load_workspace_dependencies`、`plugin_manager`、`plugin_market`、`pwsh` 和 `run_code` 均已注册；缺少运行时的工具返回明确拒绝。
- [x] 系统提示已包含 goal、schedule、PTC、plugin、Office、Platform 等已挂载工具的指引，并按实际工具表动态裁剪。
- [x] 让当前主机的 `workspace-write` 沙箱可用。没有 bubblewrap 和 Landlock 时，Linux 使用用户命名空间把 `/` 重新挂载为只读，再把工作区绑定为可写；启动横幅说明实际后端。做不到时仍在启动时说明并拒绝执行。

### 2. 持久化

- [x] 会话 SQLite 后端已接入生产读路径，目录 JSONL 保留为回退后端。
- [x] v1 到 v4 的迁移链在打开旧会话时运行，并有迁移回归测试。
- [x] 定时任务和投递记录可写入同一 SQLite 后端，重启后恢复调度状态。

### 3. 外部能力

- [x] Office 转换和渲染已接入 `libreoffice-kit` worker；没有引擎时返回 `no_renderer`，有引擎时返回真实产物。
- [x] 插件安装器已支持本地目录、tarball、git 和精确 registry spec；不可用时保持明确的 `no_installer` 失败。
- [x] Platform 账号已接入配置端点、token 校验和登录/登出/账户读取；没配置时保持明确的 `no_platform` 失败。

### 4. 执行引擎和插件运行时

- [x] PTC：`run_code`、Node worker、沙箱启动、嵌套工具调用和 16 次子调用配额。
- [x] Cordis host runner 和 `tool-cordis` 不移植。动态插件 fiber、scope 和 Cordis catalog 保持范围外，不伪造运行时。
- [x] ACP：session 持久化、model/reasoning 配置、图片/资源 prompt、stdio/HTTP MCP 和 permission response 路由已接入。
- [ ] SDK server。`session/prompt` 在挂载 provider 后会执行回合，`session/wait` 等到该回合结束；没有 provider 时仍只排队。挂载会话目录后，`session/resume` 会重新打开已保存的会话，并拒绝子代理会话。持久化 SDK 进程挂载内置权限预设目录：可用的 `permissionMode` 会把 `permission/preset`、`sandbox/mode` 和 `approval/policy` 写入该会话；未挂载目录时仍拒绝，未知或未开放的预设在打开会话前拒绝。stdio 已支持 `session.event` 通知和 `approval/request` 往返。`session/query` 会执行 `/goal` 并记住该会话的目标；`/compact` 在没有压缩策略时返回明确的未配置结果，其它斜杠文本仍作为 prompt。真实子代理进入运行表时，SDK 发送 `subagent.started`；结束通知只携带这次运行观察到的 `ok`/`error`、停止原因和 provider。没有父会话、没有停止原因或没有 provider 时不发送结束通知。挂载附件库后，SDK 图片 prompt 会把字节写入内容寻址存储，队列里只保留附件 id；没挂载时仍拒绝。SDK 回合注册了真实的 `subagent` 工具，模型调用后才会产生这些通知。

### 5. 连接器和其余宿主包

- [ ] 飞书、钉钉、企微、Notion、Linear、腾讯文档、腾讯会议。未配置的连接器返回明确拒绝。
- [x] `lsp-stdio` 已接入 CLI 的 capability tool；按 PATH 发现语言服务器，缺少后端时返回明确的 `NoProvider` 工具错误。
- [ ] `storage-domain`、`typert/loader` 仍未进入生产路径。webserver 路由表已接入生产 HTTP：`/oauth/callback` 为 anonymous，其余已挂载 API 为 required；挂载 peer directory 后，invoke 和 open-in-app 在 handler 读 body 之前拒绝未授权请求。`webserver/authorize`、`webserver/request`、`webserver/upgrade` 和 `webserver/index-inject` 已接入，监听器可以在 handler 或 mux 接管前拒绝请求，也可以向真实 index 渲染追加 injection row。mux 仍由升级处理函数做唯一一次连接准入。`webserver/entry-url` 在服务绑定后收集入口：浏览器登录地址由监听器追加并打印；没有监听器时不生成入口。
- [ ] `sandbox-windows-acl` 只在 Windows 构建启用。

### 6. 事件面收尾

- [ ] 补齐仍未派发的 host 事件。`session/created`、`session/disposed`、`session/event` 和 `fs/observed` 已加入默认 watch 与可配置转发表；LLM retry 当前是会话日志事件而非 EventBus 事件，workflow 生命周期尚无真实 EventBus 生产者。剩余事件继续按真实生产者接入，不造空派发。

## 当前

第 1 项的行为已进入生产路径。定时任务支持已有会话、首次新建和每次新建，JSON/SQLite 均保存任务与投递记录；模型请求错误经过 `agent/request-error` 决定重试，并写入重试事件。当前主机没有 bubblewrap，内核也没有 Landlock；`workspace-write` 由用户命名空间挂载后端执行，工作区可写，工作区外的普通文件系统只读，`/tmp` 是命名空间私有的。这个内核不允许用户命名空间把 tracefs 和 debugfs 改成只读，这两类内核接口仍留在命名空间里。SDK 已能在挂载 provider 时执行 prompt 并等待结果，从会话目录恢复已保存的会话，并在 stdio 上派发 session 事件、往返审批请求。生产 HTTP 路由按 `WebRouter` 的策略准入：OAuth 回调保持匿名，其余已挂载 API 在挂载 peer directory 后要求身份，invoke 和 open-in-app 在处理函数读请求体之前拒绝。`webserver/authorize`、`webserver/request`、`webserver/upgrade` 和 `webserver/index-inject` 已在生产路径派发，监听器可以拒绝请求或向真实 index 添加行。mux 的连接准入仍在升级处理函数里完成一次。连接器真实调用、`storage-domain`、`typert/loader` 及部分未派发的宿主事件仍待实现。带父会话的子代理会向 SDK 发送开始通知，并在结束时带上这次运行的真实结局。挂载附件库后，SDK 图片 prompt 会写入内容寻址存储。`/goal` 已在 SDK `session/query` 上执行；`/compact` 在没有压缩策略时明确拒绝。Cordis host 已排除在范围外。
