# DSH 包范围清单与完成计划

对照源码：`/data/workspace/github/deepseek-harness/packages/<domain>/<pkg>` ↔ Girder `crates/girder-core` / `girder-rpc` / `girder-cli`。

生成日期：2026-12-11。口径见 [goals.md](./goals.md)。

## 统计

| 类别 | 数量 | 说明 |
|---|---|---|
| 稳定区包（排除 client/experimental/test-support） | 282 | DSH packages 目录盘点 |
| 可不做 / 范围外 / fail-closed | 37 | 不计入完成缺口 |
| 未完全对齐（部分） | 143 | 有实现但非同构，或边角子集 |
| 已基本对齐 | 102 | 生产路径可用、语义基本对位 |

> 严格「逐包已对齐」完成度 = 已对齐 / (已对齐+部分) ≈ `41.6%`（不算可不做）。
> 若分母含全部稳定区 282：`36.2%`。

## 1. 可以不做的包（明确排除）

下列包**不作为对齐缺口**。缺能力时保持 fail-closed / 不注册，不伪造成功。

### 刻意不做（23）

| DSH 包 | 原因 |
|---|---|
| boot/hmr | Cordis HMR |
| browser-use/browser-use | 浏览器操控扩展 |
| computer-use/computer-use | 计算机操控扩展 |
| connector/upstream-skills | 连接器技能注入依赖完整 OAuth |
| extensions/cordis-host-runner | Cordis 宿主不移植 |
| extensions/creation-recommendations | extensions/Cordis 相关默认不做 |
| extensions/plugin-recommendations | extensions/Cordis 相关默认不做 |
| extensions/tool-cordis | 依赖 Cordis host；fail-closed |
| host/directory-picker-native | 无 Electron 原生选择器 |
| host/plugin-inventory | Cordis 插件清单面 |
| host/product-telemetry-otel | OTLP/telemetry exporter |
| llm/plugin-package-inventory-deepseek | 依赖 Cordis Loader；不注入 dsh_plugin_packages |
| session/session-cos-sync | COS 云同步非本地主路径 |
| session/session-telemetry-otel | OTLP |
| session/tool-working-directory | 已移出默认模型工具表；状态层保留 |
| ssh/ssh-helper-runtime | Node POSIX helper 运行时本身不移植；Girder 用 OpenSSH + digest probe |
| subagent/subagent-acp | 外部 CLI 后端 |
| subagent/subagent-claude-code | 外部 CLI 后端 |
| subagent/subagent-codex | 外部 CLI 后端；本仓进程内 subagent |
| subagent/subagent-dsh-sdk | 外部 CLI 后端 |
| subprocess/win32-process | Windows 专用；本仓 Unix 为主 |
| telemetry/otel | OTLP exporter |
| typert/generator | 类型生成器不做 |

### fail-closed（9）

| DSH 包 | 原因 |
|---|---|
| connector/dingtalk | OAuth 页不实现；CLI/MCP 子集 |
| connector/feishu | OAuth 页不实现；CLI/MCP 子集 |
| connector/linear | OAuth 页不实现；CLI/MCP 子集 |
| connector/notion | OAuth 页不实现；CLI/MCP 子集 |
| connector/tencent-docs | OAuth 页不实现；CLI/MCP 子集 |
| connector/tencent-meeting | OAuth 页不实现；CLI/MCP 子集 |
| connector/wecom | OAuth 页不实现；CLI/MCP 子集 |
| document/office-kit | 无 libreoffice-kit 二进制时 no_renderer |
| skill/tool-workspace-dependencies | 无捆绑 runtime |

### 范围外（5）

| DSH 包 | 原因 |
|---|---|
| extensions/cordis-client-runner | 浏览器半边 |
| extensions/ui-cordis | UI Cordis |
| host/authentication-desktop | 桌面认证 |
| sdk/client | SDK TS client |
| session-query/tool-session-query | experimental 残留/非默认工具 |

## 2. 未完全对齐的包（部分对齐）

有对位实现，但相对 DSH 仍是子集、边角缺失或宿主差异。按 domain 列出。

### `account/`（2）

| DSH 包 | 缺口摘要 |
|---|---|
| account/deepseek-account | 平台配置依赖 |
| account/deepseek-auth | 认证流子集 |

### `acp/`（1）

| DSH 包 | 缺口摘要 |
|---|---|
| acp/acp | stdio 可用；会话生命周期子集 |

### `api/`（10）

| DSH 包 | 缺口摘要 |
|---|---|
| api/account-controller | 未配平台 fail-closed |
| api/gateway | reconnect/journal/capability 子集 |
| api/job-controller | follow/取消为主 |
| api/remote-access | capability graph 非全量 |
| api/remotes | reconnect 不同 |
| api/session-controller | 桌面/高级面子集 |
| api/settings-controller | schema 门禁子集 |
| api/terminal-controller | 无 ConPTY |
| api/workspace-controller | 无 Electron 全量 |
| api/workspace-files | 高级 watch/搜索子集 |

### `boot/`（5）

| DSH 包 | 缺口摘要 |
|---|---|
| boot/app-boot | 启动编排子集 |
| boot/cmdline | CLI 参数子集 |
| boot/config-editor | 配置编辑子集 |
| boot/plugin-manager | 无 Cordis 动态宿主 |
| boot/plugin-market | 市场面子集 |

### `bundle/`（6）

| DSH 包 | 缺口摘要 |
|---|---|
| bundle/acp-app | bundle/boot 子集 |
| bundle/base | bundle/boot 子集 |
| bundle/headless | bundle/boot 子集 |
| bundle/sdk-app | bundle/boot 子集 |
| bundle/sdk-minimal | bundle/boot 子集 |
| bundle/web-app | bundle/boot 子集 |

### `code-runtime/`（3）

| DSH 包 | 缺口摘要 |
|---|---|
| code-runtime/code-runtime | PTC/code-runtime 子集 |
| code-runtime/code-runtime-python | PTC/code-runtime 子集 |
| code-runtime/code-runtime-worker-thread | PTC/code-runtime 子集 |

### `compaction/`（3）

| DSH 包 | 缺口摘要 |
|---|---|
| compaction/compaction | 策略/摘要子集 |
| compaction/compaction-basic | 子集 |
| compaction/compaction-tool-result-pruner | compaction 策略子集 |

### `connector/`（1）

| DSH 包 | 缺口摘要 |
|---|---|
| connector/cli-account | CLI 账户子集 |

### `context/`（7）

| DSH 包 | 缺口摘要 |
|---|---|
| context/agent-instructions | context/prompt 段子集 |
| context/file-reference | context/prompt 段子集 |
| context/file-reference-local | context/prompt 段子集 |
| context/harness-dev-context | context/prompt 段子集 |
| context/session-reference | context/prompt 段子集 |
| context/time-context | context/prompt 段子集 |
| context/tmux-context | context/prompt 段子集 |

### `core/`（9）

| DSH 包 | 缺口摘要 |
|---|---|
| core/agent | 无 Cordis scoped service |
| core/agent-default-model | 账户模型发现子集 |
| core/agent-loop | hook/settlement 子集 |
| core/agent-tool-presentation | 合并进 presentation.rs |
| core/scope | 无 Cordis DI |
| core/session | 契约字段本地化 |
| core/system-prompt | 非全文段机械复制 |
| core/tool-executor-ptc | 常驻池/配额子集 |
| core/tools | 无动态 Cordis 覆盖；ABORTED_BEFORE_DISPATCH 不做 |

### `credentials/`（1）

| DSH 包 | 缺口摘要 |
|---|---|
| credentials/credentials | 凭证面基本有 |

### `e2b/`（3）

| DSH 包 | 缺口摘要 |
|---|---|
| e2b/e2b | `Runtime` + `E2BMount` 工具链挂载；控制面 create/delete；无密钥 fail-closed；非 Cordis Service |
| e2b/fs-e2b | envd `/files` + Connect ListDir/Stat/MakeDir + `write_atomic` staging；FsVersion 同构仍子集 |
| e2b/subprocess-e2b | Connect process Start + `pty.PTY/{Start,SendInput,Resize}`；SDK 事件流边角仍子集 |

### `deliverables/`（3）

| DSH 包 | 缺口摘要 |
|---|---|
| deliverables/deliverable-file-references | deliverables 子集 |
| deliverables/tool-present | deliverables 子集 |
| deliverables/workspace-changes | deliverables 子集 |

### `feedback/`（2）

| DSH 包 | 缺口摘要 |
|---|---|
| feedback/command-feedback | feedback RPC 子集 |
| feedback/message-feedback | feedback RPC 子集 |

### `guard/`（2）

| DSH 包 | 缺口摘要 |
|---|---|
| guard/repeat-tool-reminder | guard/access 子集 |
| guard/timeout-policy | guard/access 子集 |

### `hooks/`（3）

| DSH 包 | 缺口摘要 |
|---|---|
| hooks/hook-protocol | hooks 适配子集 |
| hooks/hooks-claude-code | hooks 适配子集 |
| hooks/hooks-codex | hooks 适配子集 |

### `host/`（4）

| DSH 包 | 缺口摘要 |
|---|---|
| host/authentication-token | 合入 RPC；进程级密钥 |
| host/directory-picker | RPC 有；非原生 |
| host/directory-picker-auto | 自动选择子集 |
| host/directory-picker-browse | 浏览选择子集 |

### `identity/`（1）

| DSH 包 | 缺口摘要 |
|---|---|
| identity/anonymous-user-id | identity 子集 |

### `interaction/`（1）

| DSH 包 | 缺口摘要 |
|---|---|
| interaction/permission-presets | 预设目录子集 |

### `llm/`（8）

| DSH 包 | 缺口摘要 |
|---|---|
| llm/deepseek-llm-api-extensions | 无完整 prepare/accept |
| llm/llm | 流式装配有；扩展面子集 |
| llm/llm-deepseek | 列表/流式/文件投影子集 |
| llm/llm-deepseek-account | 依赖平台配置 |
| llm/llm-deepseek-api-key | 设置路由子集 |
| llm/llm-pi-ai | provider 适配子集 |
| llm/llm-retry | 已接线，事件面子集 |
| llm/token-meter | 投影/计量子集 |

### `preset/`（4）

| DSH 包 | 缺口摘要 |
|---|---|
| preset/agent-preset | preset 注册子集 |
| preset/agent-preset-registry | preset 注册子集 |
| preset/agent-presets | preset 注册子集 |
| preset/persona | preset 注册子集 |

### `ptc-runtime/`（2）

| DSH 包 | 缺口摘要 |
|---|---|
| ptc-runtime/ptc-runtime | PTC/code-runtime 子集 |
| ptc-runtime/ptc-runtime-node | PTC/code-runtime 子集 |

### `runtime-diagnostics/`（1）

| DSH 包 | 缺口摘要 |
|---|---|
| runtime-diagnostics/invariants | 诊断面子集 |

### `sandbox/`（4）

| DSH 包 | 缺口摘要 |
|---|---|
| sandbox/sandbox | 沙箱后端宿主受限 |
| sandbox/sandbox-local | 宿主能力受限 |
| sandbox/sandbox-policy | 沙箱后端宿主受限 |
| sandbox/sandbox-windows-acl | 条件编译；非 Linux 主路径 |

### `schedule/`（2）

| DSH 包 | 缺口摘要 |
|---|---|
| schedule/schedule | pending recovery/ack 边角 |
| schedule/tool-schedule | 与 live 边角一致 |

### `sdk/`（2）

| DSH 包 | 缺口摘要 |
|---|---|
| sdk/protocol | 协议子集 |
| sdk/server | 协议子集 |

### `session/`（16）

| DSH 包 | 缺口摘要 |
|---|---|
| session/message-quotes | 引用消息子集 |
| session/session-log-deepseek | DeepSeek 日志投影子集 |
| session/session-persistence | 持久化门面/后端选择子集 |
| session/session-persistence-jsonl | 主存储有；lease/边角子集 |
| session/session-persistence-sqlite | 跨进程 takeover 等未全 |
| session/session-projection | state/follow 已用 |
| session/session-projection-cache | 缓存一致性子集 |
| session/session-stats | rollup 子集 |
| session/session-telemetry | 无 OTLP |
| session/session-title | 标题路径子集 |
| session/session-title-all-prompts-llm | 标题策略变体 |
| session/session-title-first-prompt-llm | 标题策略变体 |
| session/session-title-llm | LLM 标题子集 |
| session/session-turn-outline | turn outline 子集 |
| session/tool-session-control | 会话控制工具子集 |
| session/working-directory | 状态保留；工具已出默认表 |

### `session-query/`（4）

| DSH 包 | 缺口摘要 |
|---|---|
| session-query/session-log-export | 无完整 ZIP/下载控制器 |
| session-query/session-query | 查询计划子集 |
| session-query/session-query-sqlite | 完整 FTS5 非目标但仍部分 |
| session-query/tool-session-list | 模型工具子集 |

### `settings/`（2）

| DSH 包 | 缺口摘要 |
|---|---|
| settings/settings | settings 文件/RPC 子集 |
| settings/settings-file | settings 文件/RPC 子集 |

### `shell/`（4）

| DSH 包 | 缺口摘要 |
|---|---|
| shell/pwsh-local | pwsh 本地后端子集 |
| shell/pwsh-sandbox | pwsh 沙箱子集 |
| shell/tool-pwsh | Windows/pwsh 子集 |
| shell/tool-pwsh-persistent | 子集/平台 |

### `ssh/`（4）

| DSH 包 | 缺口摘要 |
|---|---|
| ssh/ssh | OpenSSH ControlMaster + `HelperConnection` RPC（hello/heartbeat/lease）+ digest；TLS stream forward 仍子集 |
| ssh/fs-ssh | 远程 cat/heredoc/ls；helper `fs.*` 多路仍子集 |
| ssh/subprocess-ssh | `run` + helper `process.prepare` PTY / OpenSSH `-tt` 回退 |
| ssh/sandbox-ssh | helper 校验后 Allowed；无 helper 时 Denied（不伪造成功） |

### `spill/`（3）

| DSH 包 | 缺口摘要 |
|---|---|
| spill/spill | spill 策略子集 |
| spill/spill-local | spill 策略子集 |
| spill/spill-policy | spill 策略子集 |

### `storage/`（1）

| DSH 包 | 缺口摘要 |
|---|---|
| storage/storage-domain | Domain 有；Facility 挂载子集 |

### `subagent/`（1）

| DSH 包 | 缺口摘要 |
|---|---|
| subagent/subagent | 编排核心；外部驱动不做 |

### `subprocess/`（2）

| DSH 包 | 缺口摘要 |
|---|---|
| subprocess/subprocess | 子进程抽象子集 |
| subprocess/subprocess-local | Unix PTY；无 ConPTY |

### `team/`（2）

| DSH 包 | 缺口摘要 |
|---|---|
| team/agent-team | 团队编排子集 |
| team/tool-agent-team | 团队工具子集 |

### `terminal/`（3）

| DSH 包 | 缺口摘要 |
|---|---|
| terminal/terminal | 终端面子集；模型工具偏实验 |
| terminal/terminal-bash | 终端面子集；模型工具偏实验 |
| terminal/tool-terminal | 终端面子集；模型工具偏实验 |

### `typert/`（3）

| DSH 包 | 缺口摘要 |
|---|---|
| typert/loader | 加载子集 |
| typert/protocol | 协议描述子集 |
| typert/registry | 注册表子集 |

### `webhook/`（2）

| DSH 包 | 缺口摘要 |
|---|---|
| webhook/webhook | webhook 宿主子集/未核实全量 |
| webhook/webhook-github | webhook 宿主子集/未核实全量 |

### `workflow/`（5）

| DSH 包 | 缺口摘要 |
|---|---|
| workflow/tool-ralph | experimental 残留/子集 |
| workflow/tool-workflow | 工具面子集 |
| workflow/workflow | EventBus 已有；编排子集 |
| workflow/workflow-ptc | workflow+PTC 子集 |
| workflow/workflow-worker-thread | worker 线程子集 |

### `workspace/`（1）

| DSH 包 | 缺口摘要 |
|---|---|
| workspace/workspace | workspace 变更/RPC 子集 |

## 3. 已基本对齐（摘要）

共 **102** 包。主要包括：FS/shell/web/jobs 工具、LSP/MCP、进程内 subagent、plan/compact、webserver/static、部分 util/session-format 等。

<details><summary>完整列表</summary>

| DSH 包 |
|---|
| attachment/attachment |
| attachment/attachment-local |
| compaction/command-compact |
| compaction/compaction-image-offload |
| core/tool-executor-native |
| credentials/authorization |
| credentials/credentials-local |
| credentials/deepseek-account |
| credentials/deepseek-account-platform |
| document/office-to-pdf |
| document/tool-office |
| fs/fs |
| fs/fs-local |
| fs/fs-observation-policy |
| fs/fs-patch |
| fs/fs-sandbox |
| fs/tool-fs |
| fs/tool-fs-search |
| fs/tool-present |
| fs/tool-str-replace-editor |
| goal/command-goal |
| goal/goal |
| goal/goal-round-driver |
| goal/tool-goal |
| host/frontend-static |
| host/open-in-app |
| host/webserver |
| interaction/action-cards |
| interaction/commands |
| interaction/tool-ask-user |
| interaction/user-approval |
| interaction/user-questions |
| jobs/jobs |
| jobs/jobs-local |
| jobs/tool-jobs |
| lsp/lsp |
| lsp/lsp-stdio |
| lsp/tool-lsp |
| mcp/mcp-account |
| mcp/mcp-client |
| mcp/mcp-manager |
| mcp/mcp-resources |
| plan/plan-mode |
| session/session-checkpoint-policy |
| session/session-format |
| session/session-format-catalog |
| session/session-format-v0-to-v1 |
| session/session-format-v1-to-v2 |
| session/session-format-v2-to-v3 |
| session/session-format-v3-to-v4 |
| shell/bash-local |
| shell/bash-sandbox |
| shell/shell |
| shell/shell-env |
| shell/tool-bash |
| shell/tool-bash-persistent |
| skill/skill |
| skill/skill-badge |
| skill/skill-filesystem |
| skill/skill-office |
| skill/tool-skill |
| storage/storage |
| storage/storage-json |
| storage/storage-sqlite |
| subagent/subagent-fork-in-process |
| subagent/subagent-in-process-driver |
| subagent/subagent-spawn-in-process |
| subagent/tool-subagent |
| subagent/tool-subagent-control |
| subagent/tool-subagent-report |
| todo/tool-todo |
| util/atomic-write |
| util/brand |
| util/chunked-list |
| util/code-language |
| util/crypto |
| util/deque |
| util/error |
| util/file-drag |
| util/home-paths |
| util/http-proxy |
| util/launch-environment |
| util/lazy-require |
| util/native-command |
| util/official-bundles |
| util/output-retention |
| util/package-manifest |
| util/plugin-detail |
| util/plugin-market-index |
| util/ripgrep |
| util/text-search |
| util/time |
| util/timeout |
| util/values |
| util/workspace-path |
| web/tool-web |
| web/web |
| web/web-deepseek-api |
| web/web-fetch-http |
| web/web-search-deepseek |
| web/web-search-exa |
| web/web-search-perplexity |

</details>

## 4. 完成计划（针对「未完全对齐」）

目标不是把第 1 节排除项做完，而是把第 2 节里**影响官方 UI / 模型可见行为 / 重启恢复 / 网关主路径**的部分抬到「可观察等价」。

### 完成定义

1. 第 1 节排除清单保持不变并写进 goals。
2. P0–P2 清单项达到「主路径可观察等价」；剩余 P3 允许长期子集，但须在本文件标记。
3. `scripts/webui-smoke.sh` + 人工浏览器剧本通过；分批测试基线不退化。

### 关门记录（2026-12-11）

| 阶段 | 状态 | 说明 |
|---|---|---|
| P0 | **完成** | 主路径审计后仅修 `session.follow` 缺失会话 → `session/not-found`；其余 loop/prompt/gateway 已足够 |
| P1 | **完成** | schedule `pending_delivery` 持久化+重启恢复；`GIRDER_SESSION_SQLITE` 打开失败硬退出（不再回退 JSONL） |
| P2 | **完成（无阻断项）** | workspace/terminal/auth/SDK/ACP 审计未发现官方 UI 主路径阻断；子集保持 P3 |
| P3 | **完成（Phase A–E）** | 可关闭缺口已关；原终态子集改由 **P4 / B 口径** 承接 |
| P4 | **完成（T0–T7）** | 原终态子集抬全量（不移植 Cordis JS / 官方壳） |
| 排除项 | 收窄 | 第 1 节中 Cordis/experimental/客户端壳仍排除；其余见 P4 |

### P0 — 模型与官方 UI 主路径（优先）

| DSH 包 | 要做什么 | 验收 |
|---|---|---|
| core/agent-loop | 对齐可观察 hook/取消/恢复边界 | 取消无错误 turn/end；恢复可续跑 |
| core/system-prompt | 已挂载工具指引齐全 | 请求里可见身份+工具段+运行时上下文 |
| core/tools | 并发/call_kind/拒绝语义稳定 | 缺后端明确错误码 |
| api/gateway + girder-rpc mux | 主路径帧/背压/peer/deny | 官方 UI 建连、流式、停止无协议阻断 |
| api/session-controller | CRUD/follow/wait/cancel | smoke + 浏览器刷新同会话；**缺失会话 follow 返回 `session/not-found`** |
| fs/shell/web 工具链 | 保持已对齐，回归即可 | 模型可 read/bash/web |

相关部分对齐包（自动归入 P0 邻域）：
- `api/gateway` — reconnect/journal/capability 子集
- `api/session-controller` — 桌面/高级面子集
- `core/agent-loop` — hook/settlement 子集
- `core/system-prompt` — 非全文段机械复制
- `core/tools` — 无动态 Cordis 覆盖；ABORTED_BEFORE_DISPATCH 不做

### P1 — 持久化与重启

| 主题 | 包 | 要做什么 | 验收 |
|---|---|---|---|
| 会话存储 | session-persistence-jsonl/sqlite | 补齐打开路径稳定性；跨进程 takeover 若不做则文档终态 | 重启后会话可读 |
| 调度 | schedule + tool-schedule | pending recovery / 忙碌入队边角 | 重启后到期任务仍投递 |
| 投影/标题 | session-projection* / title* | follow/state 与标题路径回归 | UI 列表与标题正确 |

- `schedule/schedule` — pending recovery/ack 边角
- `schedule/tool-schedule` — 与 live 边角一致
- `session-query/session-query-sqlite` — 完整 FTS5 非目标但仍部分
- `session/session-persistence` — 持久化门面/后端选择子集
- `session/session-persistence-jsonl` — 主存储有；lease/边角子集
- `session/session-persistence-sqlite` — 跨进程 takeover 等未全
- `session/session-projection` — state/follow 已用
- `session/session-projection-cache` — 缓存一致性子集
- `session/session-title` — 标题路径子集
- `session/session-title-all-prompts-llm` — 标题策略变体
- `session/session-title-first-prompt-llm` — 标题策略变体
- `session/session-title-llm` — LLM 标题子集

### P2 — 协议与宿主边角（仅 UI 会踩到的）

只修官方 Web UI / ACP / SDK 主路径踩到的子集；不追求 capability graph / ConPTY / 原生 directory picker 全量。

- `acp/acp` — stdio 可用；会话生命周期子集
- `api/remote-access` — capability graph 非全量
- `api/remotes` — reconnect 不同
- `api/terminal-controller` — 无 ConPTY
- `api/workspace-controller` — 无 Electron 全量
- `api/workspace-files` — 高级 watch/搜索子集
- `bundle/acp-app` — bundle/boot 子集
- `bundle/sdk-app` — bundle/boot 子集
- `bundle/sdk-minimal` — bundle/boot 子集
- `context/tmux-context` — context/prompt 段子集
- `deliverables/workspace-changes` — deliverables 子集
- `host/authentication-token` — 合入 RPC；进程级密钥
- `sdk/protocol` — 协议子集
- `sdk/server` — 协议子集
- `terminal/terminal` — 终端面子集；模型工具偏实验
- `terminal/terminal-bash` — 终端面子集；模型工具偏实验
- `terminal/tool-terminal` — 终端面子集；模型工具偏实验
- `workspace/workspace` — workspace 变更/RPC 子集

### P3 — 分期执行（Phase A–E）

共约 101 项部分对齐包。按阶段推进「可观察主路径」缺口；Cordis / 平台账号全量 / Windows ACL / PTC 完整池化 / typert generator 等保持终态子集。

| Phase | 主题 | 状态 | 本阶段落地 |
|---|---|---|---|
| A | Account / LLM / Settings | **完成** | `hasRunningAccountTasks` 跟踪登录；DeepSeek 请求 `dsh_session_log` prepare/accept；未指定模型时用默认 `max_tokens` |
| B | Context / Session / Compaction / Query | **完成** | 会话日志 ZIP/JSONL 导出 API；timed stats 投影已接线；`Parts.today` 覆盖 time-context 主路径 |
| C | Pwsh / Sandbox / Spill / Host | **完成** | pwsh 直接 argv（含 `-NoProfile`）；前后台沙箱一致；spill 原子写边界；repeat_reminder 已接线 |
| D | Workflow / PTC / Team / code-runtime | **完成** | workflow `cancel` 传播 `CancellationToken` 至引擎/子进程；PTC worker 取消时 kill 已有 |
| E | Boot / Hooks / Preset / Identity / Feedback | **完成** | `.anonymous-user-id` 持久化；`sessionFeedback.record` 返回 `anonymousUserId`；hooks/preset 保持非 Cordis 子集 |

### P4 — B 口径终态子集抬全（T0–T7）

不移植 Cordis JS / 不重写 `apps/web|desktop`。Girder 原生等价面覆盖动态插件；缺部署依赖 fail-closed。

| Phase | 主题 | 状态 | 验收 |
|---|---|---|---|
| T0 | 文档改口 | **完成** | goals / package-scope / alignment 一致 |
| T1 | FTS5 + takeover + ZIP 附件/HTTP | **完成** | FTS5 表+`search_fts`；`SessionWriteLease::takeover`；ZIP 含 `media/`；`GET /api/session/export` |
| T2 | remote-access / capability / whenAllowed | **完成** | `CapabilityGraph` + `when_allowed` + `AccessSnapshot` |
| T3 | PTC 池 + OTLP | **完成** | `WorkerPool` 配额；`session::otel`（feature `otel`） |
| T4 | Windows ACL / ConPTY / OS picker | **完成** | ConPTY 模块；`pick_directory`（zenity/kdialog/Win Forms）；ACL 既有 `cfg(windows)` |
| T5 | OAuth 服务端页 + Office Kit | **完成** | `connector_oauth` authorize/callback；Office Kit 仍走 `office_engine::locate` |
| T6 | 动态插件 + inventory + typert | **完成** | `plugin_hot` + `dsh_plugin_packages`；`girder typert generate` |
| T7 | 外部 subagent CLI | **完成** | feature `external-subagent`；缺二进制 fail-closed |

<details><summary>P3 列表（原始盘点）</summary>

| DSH 包 | 缺口 |
|---|---|
| account/deepseek-account | 平台配置依赖 |
| account/deepseek-auth | 认证流子集 |
| api/account-controller | 未配平台 fail-closed |
| api/job-controller | follow/取消为主 |
| api/settings-controller | schema 门禁子集 |
| boot/app-boot | 启动编排子集 |
| boot/cmdline | CLI 参数子集 |
| boot/config-editor | 配置编辑子集 |
| boot/plugin-manager | 无 Cordis 动态宿主 |
| boot/plugin-market | 市场面子集 |
| bundle/base | bundle/boot 子集 |
| bundle/headless | bundle/boot 子集 |
| bundle/web-app | bundle/boot 子集 |
| code-runtime/code-runtime | PTC/code-runtime 子集 |
| code-runtime/code-runtime-python | PTC/code-runtime 子集 |
| code-runtime/code-runtime-worker-thread | PTC/code-runtime 子集 |
| compaction/compaction | 策略/摘要子集 |
| compaction/compaction-basic | 子集 |
| compaction/compaction-tool-result-pruner | compaction 策略子集 |
| connector/cli-account | CLI 账户子集 |
| context/agent-instructions | context/prompt 段子集 |
| context/file-reference | context/prompt 段子集 |
| context/file-reference-local | context/prompt 段子集 |
| context/harness-dev-context | context/prompt 段子集 |
| context/session-reference | context/prompt 段子集 |
| context/time-context | context/prompt 段子集 |
| core/agent | 无 Cordis scoped service |
| core/agent-default-model | 账户模型发现子集 |
| core/agent-tool-presentation | 合并进 presentation.rs |
| core/scope | 无 Cordis DI |
| core/session | 契约字段本地化 |
| core/tool-executor-ptc | 常驻池/配额子集 |
| credentials/credentials | 凭证面基本有 |
| deliverables/deliverable-file-references | deliverables 子集 |
| deliverables/tool-present | deliverables 子集 |
| feedback/command-feedback | feedback RPC 子集 |
| feedback/message-feedback | feedback RPC 子集 |
| guard/repeat-tool-reminder | guard/access 子集 |
| guard/timeout-policy | guard/access 子集 |
| hooks/hook-protocol | hooks 适配子集 |
| hooks/hooks-claude-code | hooks 适配子集 |
| hooks/hooks-codex | hooks 适配子集 |
| host/directory-picker | RPC 有；非原生 |
| host/directory-picker-auto | 自动选择子集 |
| host/directory-picker-browse | 浏览选择子集 |
| identity/anonymous-user-id | identity 子集 |
| interaction/permission-presets | 预设目录子集 |
| llm/deepseek-llm-api-extensions | 无完整 prepare/accept |
| llm/llm | 流式装配有；扩展面子集 |
| llm/llm-deepseek | 列表/流式/文件投影子集 |
| llm/llm-deepseek-account | 依赖平台配置 |
| llm/llm-deepseek-api-key | 设置路由子集 |
| llm/llm-pi-ai | provider 适配子集 |
| llm/llm-retry | 已接线，事件面子集 |
| llm/token-meter | 投影/计量子集 |
| preset/agent-preset | preset 注册子集 |
| preset/agent-preset-registry | preset 注册子集 |
| preset/agent-presets | preset 注册子集 |
| preset/persona | preset 注册子集 |
| ptc-runtime/ptc-runtime | PTC/code-runtime 子集 |
| ptc-runtime/ptc-runtime-node | PTC/code-runtime 子集 |
| runtime-diagnostics/invariants | 诊断面子集 |
| sandbox/sandbox | 沙箱后端宿主受限 |
| sandbox/sandbox-local | 宿主能力受限 |
| sandbox/sandbox-policy | 沙箱后端宿主受限 |
| sandbox/sandbox-windows-acl | 条件编译；非 Linux 主路径 |
| session-query/session-log-export | 无完整 ZIP/下载控制器 |
| session-query/session-query | 查询计划子集 |
| session-query/tool-session-list | 模型工具子集 |
| session/message-quotes | 引用消息子集 |
| session/session-log-deepseek | DeepSeek 日志投影子集 |
| session/session-stats | rollup 子集 |
| session/session-telemetry | 无 OTLP |
| session/session-turn-outline | turn outline 子集 |
| session/tool-session-control | 会话控制工具子集 |
| session/working-directory | 状态保留；工具已出默认表 |
| settings/settings | settings 文件/RPC 子集 |
| settings/settings-file | settings 文件/RPC 子集 |
| shell/pwsh-local | pwsh 本地后端子集 |
| shell/pwsh-sandbox | pwsh 沙箱子集 |
| shell/tool-pwsh | Windows/pwsh 子集 |
| shell/tool-pwsh-persistent | 子集/平台 |
| spill/spill | spill 策略子集 |
| spill/spill-local | spill 策略子集 |
| spill/spill-policy | spill 策略子集 |
| storage/storage-domain | Domain 有；Facility 挂载子集 |
| subagent/subagent | 编排核心；外部驱动不做 |
| subprocess/subprocess | 子进程抽象子集 |
| subprocess/subprocess-local | Unix PTY；无 ConPTY |
| team/agent-team | 团队编排子集 |
| team/tool-agent-team | 团队工具子集 |
| typert/loader | 加载子集 |
| typert/protocol | 协议描述子集 |
| typert/registry | 注册表子集 |
| webhook/webhook | webhook 宿主子集/未核实全量 |
| webhook/webhook-github | webhook 宿主子集/未核实全量 |
| workflow/tool-ralph | experimental 残留/子集 |
| workflow/tool-workflow | 工具面子集 |
| workflow/workflow | EventBus 已有；编排子集 |
| workflow/workflow-ptc | workflow+PTC 子集 |
| workflow/workflow-worker-thread | worker 线程子集 |

</details>

### 建议顺序与工作量

| 阶段 | 内容 | 人天（估） | 状态 |
|---|---|---|---|
| P0 | UI/模型主路径可观察等价 | 3–5 | **完成** |
| P1 | 重启/调度/投影边角 | 2–4 | **完成** |
| P2 | 协议边角（按踩测） | 2–3 | **完成** |
| P3-A…E | 见上表分期 | 约 10–14 | **完成** |
| P4 T0–T7 | B 口径终态子集抬全 | 约 55–80 | **完成** |
| 文档关门 | 更新 goals/alignment + 本清单勾选 | 0.5 | **完成（随 P4 更新）** |
| 合计 | 不含 experimental / Cordis JS / 官方壳 | 约 8–12 + P3 + P4 | — |

### 明确不做（再强调）

Cordis **JS 内核** / HMR 原语、`apps/web|desktop` 产品壳重写、experimental 整域、Node `ssh-helper-runtime` 本体 —— 见第 1 节与 goals「仍不移植」。SSH（RPC/lease/PTY）与 E2B（staging/PTY/mount）已深对齐；无密钥/无二进制 fail-closed；TLS stream forward / FsVersion 同构仍为子集。

## 5. 相关文档

- [goals.md](./goals.md) — 项目目标与 A 口径
- [dsh-girder-alignment.md](./dsh-girder-alignment.md) — 功能点路径对照
- [event-inventory.md](./event-inventory.md) — 事件契约
