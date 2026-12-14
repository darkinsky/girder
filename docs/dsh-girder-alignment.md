# DSH ↔ Girder 功能对齐清单

对照源码树：

- **DSH**：`/data/workspace/github/deepseek-harness/packages/<domain>/<pkg>`
- **Girder**：`/data/workspace/github/girder/crates/girder-core/src/...`（RPC 网关亦含 `girder-rpc`、`girder-cli`）

**口径**

| 状态 | 含义 |
|---|---|
| 已对齐 | 生产路径可用，语义基本对位 |
| 部分对齐 | 核心能力在，扩展/宿主/协议面仍是子集 |
| fail-closed | 能力位保留，缺失依赖时明确拒绝，不伪造成功 |
| 刻意不做 | 架构裁定不移植 |
| 范围外 | 客户端 / experimental / 桌面壳 |
| 缺失 | 稳定区应对位但尚无等价实现 |

生成时间：2026-12-10。状态口径以 [goals.md](./goals.md) 的 A 口径为准。

---

## 1. 核心运行时

| 功能 | DSH | Girder | 状态 | 差异 |
|---|---|---|---|---|
| Agent 生命周期 | `packages/core/agent/src/` | `crates/girder-core/src/core/agent.rs`, `runtime.rs`, `fiber.rs` | 部分对齐 | 无 Cordis scoped service / 事务化扩展 |
| Agent Loop | `packages/core/agent-loop/src/` | `crates/girder-core/src/core/agent_loop.rs` | 部分对齐 | 循环/工具/恢复/压缩/重试已接线；hook 边界不完全同构 |
| Tools 注册与执行 | `packages/core/tools/src/` | `crates/girder-core/src/core/tools.rs`, `ask.rs`, `surface_tail.rs` | 部分对齐 | schema/并发/call_kind/output_schema 已有；无动态 Cordis 覆盖 |
| Native executor | `packages/core/tool-executor-native/src/` | `crates/girder-core/src/core/tools.rs`, `runtime.rs` | 已对齐 | 合并进 ToolRegistry，非独立包 |
| PTC executor | `packages/core/tool-executor-ptc/src/` | `crates/girder-core/src/ptc/{tools,worker,sdk,policy}.rs` | 部分对齐 | B 口径 T3：常驻池/配额 |
| System prompt | `packages/core/system-prompt/src/` | `crates/girder-core/src/core/system_prompt.rs` | 部分对齐 | 可挂载段+TOOL_* 已补；非全文 35+7 段机械复制 |
| Tool presentation | `packages/core/agent-tool-presentation/src/` | `crates/girder-core/src/core/presentation.rs` | 部分对齐 | CallKind/output_schema 广挂载；中间 presentation 包未单独移植 |
| Scope | `packages/core/scope/src/` | `crates/girder-core/src/core/scope.rs`, `agent_scope.rs` | 部分对齐 | agent scope/取消/事件有；无 Cordis DI |
| Session surface | `packages/core/session/src/` | `crates/girder-core/src/session/mod.rs`, `core/surface.rs` | 部分对齐 | append/flush/observe 真实；契约字段本地化 |
| Default model | `packages/core/agent-default-model/src/` | `crates/girder-core/src/llm/default_model.rs` | 部分对齐 | 路由/候选有；账户模型发现为子集 |

## 2. API / Gateway

| 功能 | DSH | Girder | 状态 | 差异 |
|---|---|---|---|---|
| Gateway | `packages/api/gateway/src/` | `crates/girder-core/src/api/gateway.rs`, `extra.rs`; `crates/girder-rpc/src/{server,mux,routes}.rs` | 部分对齐 | peer/mux/背压/deny(`/denied`) 已有 |
| Remotes | `packages/api/remotes/src/` | `crates/girder-core/src/api/{remotes,remote,remote_follow}.rs` | 部分对齐 | 注册/跟随有；reconnect 不同 |
| Remote access | `packages/api/remote-access/src/` | `crates/girder-core/src/api/remote_access.rs`, `guard/access.rs` | 部分对齐 | B 口径 T2：capability graph / whenAllowed |
| Session controller | `packages/api/session-controller/src/` | `crates/girder-core/src/session/{controller,window,state_rpc,lifecycle_rpc,...}.rs` | 部分对齐 | CRUD/follow/wait 生产可用 |
| Workspace controller | `packages/api/workspace-controller/src/` | `crates/girder-core/src/workspace/{controller,rpc_extra,desktop_rpc}.rs` | 部分对齐 | 无 Electron 桌面全量 |
| Workspace files | `packages/api/workspace-files/src/` | `crates/girder-core/src/workspace/{files_rpc,watch,native_watch}.rs` | 部分对齐 | 列表/watch 有 |
| Job controller | `packages/api/job-controller/src/` | `crates/girder-core/src/jobs/{mod,job_follow_rpc}.rs` | 部分对齐 | follow/取消有 |
| Terminal controller | `packages/api/terminal-controller/src/` | `crates/girder-core/src/terminal/{controller,rpc,local}.rs` | 部分对齐 | B 口径 T4：Windows ConPTY |
| Settings controller | `packages/api/settings-controller/src/` | `crates/girder-core/src/settings/{rpc,config_schema,file}.rs` | 部分对齐 | schema 写入门禁有 |
| Account controller | `packages/api/account-controller/`（生成面） | `crates/girder-core/src/credentials/{account,account_rpc,account_signin,account_platform}.rs` | 部分对齐 | 未配平台时 fail-closed |

## 3. LLM

| 功能 | DSH | Girder | 状态 | 差异 |
|---|---|---|---|---|
| LLM 核心 | `packages/llm/llm/src/` | `crates/girder-core/src/llm/{mod,llm_final,stream,block_assembler}.rs` | 部分对齐 | 流式/装配真实 |
| Retry | `packages/llm/llm-retry/src/` | `crates/girder-core/src/llm/{retry,retrying_provider,retry_event,attempt}.rs` | 部分对齐 | 已接线 |
| DeepSeek provider | `packages/llm/llm-deepseek/src/` | `crates/girder-core/src/llm/{deepseek,deepseek_serialize,deepseek_files,...}.rs` | 部分对齐 | 列表/流式/文件投影可用 |
| API key 路由 | `packages/llm/llm-deepseek-api-key/src/` | 同上 + `settings/rpc.rs` | 部分对齐 | |
| Account 路由 | `packages/llm/llm-deepseek-account/src/` | `credentials/account*.rs` + `llm/default_model.rs` | 部分对齐 | 依赖平台配置 |
| Token meter | `packages/llm/token-meter/src/` | `crates/girder-core/src/llm/{token_meter,token_measurement,token_projection,image_tokens}.rs` | 部分对齐 | |
| pi-ai | `packages/llm/llm-pi-ai/src/` | `crates/girder-core/src/llm/{pi_ai_runtime,pi_ai_apply,openai,providers}.rs` | 部分对齐 | |
| Plugin inventory 注入 | `packages/llm/plugin-package-inventory-deepseek/src/` | `boot/plugin_entries.rs` + P4/T6 | 部分对齐 | B 口径：Girder 清单注入 `dsh_plugin_packages`（不依赖 Cordis） |
| API extensions | `packages/llm/deepseek-llm-api-extensions/src/` | `llm/listing_cache.rs` | 部分对齐 | 冲突合并有；无完整 prepare/accept |

## 4. Session / Query / Compaction / Plan

| 功能 | DSH | Girder | 状态 | 差异 |
|---|---|---|---|---|
| JSONL 持久化 | `packages/session/session-persistence-jsonl/src/` | `session/mod.rs`, `extra.rs`, `layout.rs`, `storage/persistence_lease.rs` | 部分对齐 | 主存储真实 |
| SQLite 目录 | `packages/session/session-persistence-sqlite/src/` | `session/sqlite_catalog.rs`, `storage/sqlite.rs` | 部分对齐 | 目录+镜像；事件权威仍 JSONL |
| Format catalog + v0→v4 | `packages/session/session-format*` / `session-format-catalog` | `session/{format_catalog,migration,migration_chain,migration_steps}.rs` | 已对齐 | 打开路径执行迁移 |
| Projection / cache | `packages/session/session-projection*` | `session/{projection,projection_host,projection_cache,...}.rs` | 部分对齐 | state/follow 已用 |
| Checkpoint policy | `packages/session/session-checkpoint-policy/src/` | `core/agent_loop.rs`, `session/mod.rs` | 已对齐 | |
| Title / title-llm | `packages/session/session-title*` | `session/{title,title_llm,title_dispatch}.rs` | 部分对齐 | |
| Stats / telemetry | `packages/session/session-stats`, `session-telemetry*` | `session/{stats_rollup,telemetry}.rs` | 部分对齐 | B 口径 T3：OTLP exporter（feature `otel`） |
| Working directory | `packages/session/working-directory/src/` | `shell/working_dir.rs`, `session/workspace.rs` | 部分对齐 | 工具已退出默认表；状态仍用 |
| Session query | `packages/session-query/session-query/src/` | `session/{query,query_plan,query_rpc}.rs` | 部分对齐 | |
| Session query SQLite/FTS | `packages/session-query/session-query-sqlite/src/` | 同上 + `sqlite_catalog.rs` | 部分对齐 | B 口径 T1：完整 FTS5 |
| tool-session-list | `packages/session-query/tool-session-list/src/` | `session/{query_rpc,model_tools}.rs` | 部分对齐 | |
| Log export | `packages/session-query/session-log-export/src/` | `session/export.rs`, host routes | 部分对齐 | B 口径 T1：附件 ZIP + HTTP 导出 |
| Compaction 核心 | `packages/compaction/compaction/src/` | `compaction/{mod,summary,hook}.rs` | 部分对齐 | |
| Basic / pruner / image-offload | `packages/compaction/compaction-*` | `compaction/hook.rs`, `core/tool_result_pruning.rs`, `session/content_projection.rs` | 部分～已对齐 | image-offload 已对齐 |
| `/compact` | `packages/compaction/command-compact/src/` | `core/commands.rs`, `bridge/sdk.rs` | 已对齐 | |
| Plan mode | `packages/plan/plan-mode/src/` | `core/plan_mode.rs`, `bridge/sdk.rs` | 已对齐 | |

## 5. 模型工具与执行面

| 功能 | DSH | Girder | 状态 | 差异 |
|---|---|---|---|---|
| FS read/write/edit/patch | `packages/fs/tool-fs/src/` | `fs/file_tools.rs` | 已对齐 | 含 intent waterfall |
| glob/grep | `packages/fs/tool-fs-search/src/` | `fs/search_tools.rs` | 已对齐 | |
| str_replace_editor / read_image | `packages/fs/tool-str-replace-editor` 等 | `fs/model_tools.rs` | 已对齐 | 含 normalize |
| bash / PersistentShell | `packages/shell/tool-bash`, `tool-bash-persistent` | `shell/{exec,persistent_shell}.rs` | 已对齐 | |
| pwsh | `packages/shell/tool-pwsh*` | `shell/exec.rs` | 部分对齐 | |
| Sandbox local / Windows ACL | `packages/sandbox/sandbox-local`, `sandbox-windows-acl` | `sandbox/{policy,windows_acl*}.rs` | 部分对齐 | 宿主能力受限；ACL 条件编译 |
| web_search / web_fetch | `packages/web/tool-web/src/` | `web/tools.rs` | 已对齐 | |
| jobs | `packages/jobs/tool-jobs/src/` | `jobs/job_tools.rs` | 已对齐 | 无独立 `job_start`（上游亦无） |
| schedule×4 + live 投递 | `packages/schedule/tool-schedule`, `schedule` | `schedule/{tools,live,runner}.rs` | 部分对齐 | 真投递/持久化有；pending recovery 等边角为子集 |
| office×3 | `packages/document/tool-office` | `document/tools.rs` | 已对齐 | |
| office-kit 引擎 | `packages/document/office-kit` | `document/{office_kit,office_engine}.rs` | fail-closed | 无 kit → `no_renderer` |
| lsp + stdio | `packages/lsp/{lsp,tool-lsp,lsp-stdio}` | `lsp/{mod,tool,stdio}.rs` | 已对齐 | |
| MCP client/manager/resources | `packages/mcp/*` | `mcp/{client,manager_rpc,tools}.rs` | 已对齐 | |
| skill / todo / goal / present | 对应 `packages/*/tool-*` | `skill/`, `todo/`, `goal/`, `core/present_tool.rs` | 已对齐 | |
| team | `packages/team/*` | `team/{tools,board}.rs` | 已对齐 | |
| workflow | `packages/workflow/*` | `workflow/{mod,tool,node}.rs` | 部分对齐 | run/agent EventBus 已发 |
| subagent 进程内 | `packages/subagent/subagent-*in-process`, `tool-subagent*` | `subagent/{mod,tools,interrupt,...}.rs` | 已对齐 | |
| subagent 外部后端 (Codex/Claude/ACP client) | `packages/subagent/subagent-{codex,claude-code,acp,dsh-sdk}` | `subagent/deep.rs` + feature `external-subagent` | 部分对齐 | B 口径 T7：CLI 适配器；默认仍进程内 |
| terminal 模型工具 | `packages/experimental/tool-terminal` | `terminal/tool.rs`（已移出默认表） | 范围外 | |
| cordis_inspect | `packages/extensions/tool-cordis` | `boot/stable_tools.rs` | fail-closed | `no_cordis_host` |
| load_workspace_dependencies | `packages/skill/tool-workspace-dependencies` | `boot/stable_tools.rs` | fail-closed | 无捆绑 runtime |
| 自创 7 工具 | （上游无） | `boot/extra_tools.rs`（`--features extras`） | 刻意不做默认表 | stub 占位 |

## 6. 平台 / Host / Bridge

| 功能 | DSH | Girder | 状态 | 差异 |
|---|---|---|---|---|
| Webserver | `packages/host/webserver/src/` | `host/webserver.rs` + `girder-rpc/src/server.rs` | 已对齐 | deny/entry-url/authorize 已接线 |
| Frontend static | `packages/host/frontend-static/src/` | `host/webserver.rs` | 已对齐 | 合入 webserver |
| Auth token | `packages/host/authentication-token/src/` | `girder-rpc` BrowserAuth（HMAC cookie） | 部分对齐 | 进程级密钥；官方 UI cookie 路径可用，不单拆包 |
| Directory picker* | `packages/host/directory-picker*` | `workspace/{controller,files_rpc,desktop_rpc}.rs` | 部分～已对齐 | B 口径 T4：OS 原生对话框 |
| Open in app | `packages/host/open-in-app/src/` | `host/open_in_app.rs` | 已对齐 | |
| Connector CLI/MCP | `packages/connector/*` | `connector.rs` + OAuth routes | 部分对齐 | B 口径 T5：服务端 OAuth 页 |
| Plugin manager/market | `packages/boot/plugin-manager`, `plugin-market` | `boot/plugin_{manager,market,entries}*.rs` | 部分～已对齐 | B 口径 T6：Girder 原生热加载（不移植 Cordis） |
| HMR / Cordis host | `packages/boot/hmr`, `extensions/cordis-host-runner` | `boot/hmr.rs` | 刻意不做 | Cordis JS 内核不移植 |
| ACP server | `packages/acp/acp/src/` | `bridge/acp.rs`, `bridge/rpc.rs` | 部分对齐 | 生产 stdio 可用 |
| SDK server/protocol | `packages/sdk/{server,protocol}/src/` | `bridge/{sdk,jsonrpc}.rs` | 部分对齐 | |
| SDK TS client | `packages/sdk/client/src/` | — | 范围外 | |
| storage-domain | `packages/storage/storage-domain/src/` | `storage/{domain,domain_rpc}.rs` | 部分对齐 | Domain 语义已有；`storageDomain.*` Remote 为本仓扩展面 |
| storage-sqlite | `packages/storage/storage-sqlite/src/` | `storage/sqlite.rs` | 已对齐 | |
| Typert registry/loader | `packages/typert/{registry,loader}/src/` | `typert/{registry,loader,mod}.rs` | 部分对齐 | |
| Typert generator | `packages/typert/generator/src/` | `typert/mod.rs` + CLI | 部分对齐 | B 口径 T6：`typert generate` |
| Credentials / permissions | `packages/credentials/*`, `interaction/permission-presets` | `credentials/*` | 已对齐～部分 | |
| Approval / questions / commands | `packages/interaction/*` | `interaction/{approval,questions*,commands,action_cards_rpc}.rs` | 已对齐 | |
| slash input-* | `packages/client/...` | — | 范围外 | 客户端 UI |
| abort 合成 ABORTED_BEFORE_DISPATCH | `packages/core/tools` batch abort | `core/ask.rs` Settlement 未接线 | 刻意不做 | 靠 replay closer |

## 7. 仍不移植 / 范围外

| 项 | DSH | Girder 现状 |
|---|---|---|
| Cordis JS 内核 / HMR | `extensions/cordis-host-runner`, `boot/hmr` | 不移植；T6 用 Girder 原生热加载等价 |
| slash input-* | client | 范围外 |
| authentication-token 独立包 | `host/authentication-token` | 逻辑在 RPC 层，不单拆 |
| extras 真实现 | （上游无） | feature stub，非稳定缺口 |
| ABORTED_BEFORE_DISPATCH | batch.ts abort 合成 | 刻意不接线（靠 replay closer） |
| `apps/web` / `apps/desktop` 壳 | 上游应用 | 只挂载 dist，不重写 |
| Node `ssh-helper-runtime` | `packages/ssh/ssh-helper-runtime` | 不移植；OpenSSH + digest probe |
| E2B Cordis Service 同构 | `packages/e2b/*` | `girder_core::e2b` REST/envd 子集；无密钥 fail-closed |

| SSH / E2B（深对齐） | DSH | Girder |
|---|---|---|
| OpenSSH + helper RPC | `packages/ssh/ssh` | `ssh::{OpenSshTransport,rpc,HelperConnection}` hello/heartbeat/lease |
| fs / subprocess / sandbox over SSH | `fs-ssh` / `subprocess-ssh` / `sandbox-ssh` | `ssh::{fs,subprocess,sandbox}`；PTY via prepare 或 `-tt` |
| E2B runtime / fs / subprocess / PTY | `e2b` / `fs-e2b` / `subprocess-e2b` | `e2b::{Runtime,fs,subprocess,pty,mount}` + `write_atomic` |

原「刻意终态」中 FTS5 / capability / OTLP / OAuth / ConPTY / Windows ACL / PTC 池 / typert generator / 外部 subagent / `dsh_plugin_packages` 已改口为 **B 口径 P4 T1–T7**（见 package-scope）。SSH/E2B 已从「刻意不做」改为部分对齐。

## 8. 总评

- **A 口径**：主链生产路径；缺后端 fail-closed。
- **B 口径（P4）**：抬原终态子集至可观察全量；不移植 Cordis JS / 官方壳。
- **稳定区主链**：已接线；宿主/扩展面随 T1–T7 抬升。
- **验收脚本**：`scripts/webui-smoke.sh`；完整浏览器流式/取消仍需人工。
