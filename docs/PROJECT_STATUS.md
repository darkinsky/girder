# Girder 项目状态（DSH 对齐总览）

> 生成日期：2026-12-21。口径见 [goals.md](./goals.md)。  
> 本文是**唯一**的对齐现状与验收结论入口；已取代过程性的 package-scope / 功能点对照中间稿。

## 1. 一句话结论

Girder 在 **A/B 口径**下，稳定区后端主路径已对齐并可联官方 Web UI；缺依赖一律 **fail-closed**（不伪造成功）。计划内里程碑（P0–P4、SSH/E2B 深对齐）已关门。剩余差异是**长期子集**或**明确不做**，不是未完成的必做任务。

## 2. 仓库与口径

| 项 | 说明 |
|---|---|
| 上游基线 | DeepSeek Harness（`dsh`），约 `0.2.3-alpha.2` |
| Girder | `girder-core` / `girder-rpc` / `girder-cli` / `girder-macros` |
| A 口径 | 官方 UI 可联、模型可见行为、重启恢复、网关词表、测试基线 |
| B 口径 | 在 A 之上抬终态子集（FTS5、capability、OTLP feature、OAuth 页、ConPTY、OS picker、PTC 池、plugin_hot、外部 subagent、ZIP 导出、SSH/E2B 等） |
| 度量 | 真实请求可观察行为，不是源码行数同构 |

## 3. 里程碑关门

| 阶段 | 状态 | 要点 |
|---|---|---|
| P0 主路径 | **完成** | agent loop / prompt / tools / gateway；`session.follow` 缺失 → `session/not-found` |
| P1 重启 | **完成** | schedule `pending_delivery`；`GIRDER_SESSION_SQLITE` 打开失败硬退出 |
| P2 协议边角 | **完成** | 无官方 UI 主路径阻断项 |
| P3 A–E | **完成** | 可关闭缺口已关 |
| P4 T0–T7 | **完成** | FTS5 / takeover / ZIP / capability / PTC 池 / OTLP / ConPTY / OS picker / OAuth / plugin_hot / typert generate / external-subagent |
| SSH/E2B | **完成（深对齐）** | OpenSSH + helper RPC/lease/PTY；E2B staging/PTY/mount；无密钥/无二进制 fail-closed |

提交锚点（master）：`2ecf7d1`（P4）→ `f721f68`（SSH/E2B）→ `c1b58f5`（SSH/E2B 深对齐）。

## 4. 源码对照核验（2026-12-21）

对照仓库：`/data/workspace/github/deepseek-harness/packages/*` ↔ `crates/girder-core/src`（及 rpc/cli）。  
方式：子 agent 源码巡检 + 关键不变量抽查。

### 4.1 判定图例

| 标记 | 含义 |
|---|---|
| **correct** | 关键不变量与错误语义对位 |
| **partial** | 主路径可用，扩展/宿主/协议边角仍是子集 |
| **out** | 明确不做 / 范围外 |
| **stale-doc** | 旧文档曾写错过（已随本文纠正） |

### 4.2 主链

| 域 | DSH | Girder | 判定 | 备注 |
|---|---|---|---|---|
| Agent loop | `core/agent-loop` | `core/agent_loop.rs` | **correct** | Host 主路径：inbox `claim`（首步取 next-step 全部 + 一条 next-turn）→ resolve tools → assemble → `agent/pre-step` 可改写 → `step/start` → 准入 `system/message` → 再写入 claimed `user/message`。请求由 `deriveMessages` 构成，无顶层 system 字段。`agent/created` / `agent/turn-stopping` 串行；inject 不唤醒；cancel 默认 `keepInbox`；durable create/resume。Cordis fiber / `createScope` 不在范围。 |
| Tools / abort | `core/tools` | `core/tools.rs` + `ask.rs` + executors | **correct** | restrict / monotonic guard / `when` → `ResolvedToolSet`；preset 选 native 或 PTC；unload fail-closed 不回退。PTC 独占 `run_code`，嵌套调用走同一 pipeline。live cancel → `ABORTED*`；crash/fork → `TOOL_NOT_STARTED` / `OUTCOME_UNKNOWN` |
| System prompt | `core/system-prompt` | `core/system_prompt.rs` | **correct** | 段序+挂载段名金样；`system_updates` 按 `source.sections` 增量准入、complete 替换与 retirement；派生历史保留增量 `system/message`。Cordis `ScopedLayers` 不在范围。 |
| Compaction basic | `compaction-basic` | `compaction/basic.rs` + `agent_loop` | **correct** | 生产触发是 token pressure（0.8 / 0.16 / headroom 65536），CLI 与 SDK/RPC 都走这条；`GIRDER_COMPACT_AFTER` 才是消息数覆盖。自动路径 fail-closed（summary 失败不改写表面，`compaction/end.error`）；framed summary 不更小则拒绝；`/compact` 固定英文文案含 `(~T tokens)`。overflow 先 durable prune 再 retain 0，generation 前进才重试。model-switch 失败保留旧 route 并报 `MODEL_SWITCH_COMPACTION_FAILED`。Cordis loader/locale 不在范围。 |
| Session follow | `api/session-controller` | `api/remote.rs` + session controller | **correct** | 缺失会话返回 `session/not-found`，不空 snapshot |
| JSONL / SQLite | `session-persistence-*` | `session/*`, `storage/*` | partial | JSONL 权威；SQLite 目录+FTS5；`with_takeover` 有 |
| FTS5 | `session-query-sqlite` | `sqlite_catalog::search_fts` + `CatalogCatalogue` | **correct** | `session.search` / query 优先 `search_text`→FTS；无索引目录回退扫描 |
| ZIP 导出 | `session-log-export` | `session/export.rs` + HTTP | **correct** | header JSONL + `session.v4.jsonl`；`subagents/`/`media/`/`files/`；缺附件写 `attachments-missing.txt`；`dsh-session-*.zip` |
| Schedule recovery | `schedule` | `schedule/live.rs` `pending_delivery` | **correct** | 落盘/恢复/ack |
| SQLite 显式打开 | — | `girder-cli` `GIRDER_SESSION_SQLITE` | **correct** | 失败硬退出，不回退 JSONL |
| Gateway / remotes | `api/gateway`, `remotes` | `girder-rpc` + `api/remote*.rs` | **correct** | `ERROR_CODES` 含通用载体；拒绝用 `remote-access/denied` / `gateway/peer-disposed`；mux 换 generation + 流首帧 baseline |
| Capability | `api/remote-access` | `access_follow` / `guard/access` | **correct** | `CapabilityGraph` 进 `RemoteRegistry::authorise`；未挂图时行为不变（additive） |
| Deliverables | `packages/deliverables`（`tool-present` / `workspace-changes` / `deliverable-file-references`）+ Host `/api/present.*` `/api/changes.*` | `deliverables/**` + `present_tool.rs` + `girder-rpc` routes | **correct** | Host：成功且未被拦截的 `present` 向当前 Session 追加 `deliverables/presented`（真实 turn/callId、绝对 realpath）；`workspace-changes` 用私有 index/临时对象目录做 git 快照，无 git 时只列文件工具改动；HTTP 按精确 seq 打开，summary/diff 走 live recorder。浏览器 React 卡片与 Cordis fiber / locale 标题不在范围。 |
| Document / Office | `packages/document`（`office-kit` / `tool-office`）+ `packages/skill/skill-office` | `document/**` + CLI/ACP/SDK 注册 + `officeKit.*` | **correct** | Host：队列先按元数据准入，忙/满发生在读源之前；最后读者取消会丢掉排队任务并中止运行中转换；`dispose()` 取消读者并等待运行中工作。相同内容的不同路径在转换进行中按 digest 合流。Kit worker 以 Kit 入口为锚传入 `resolveEnginePackage`（缺包保持 `MODULE_NOT_FOUND`，已安装但清单不可解析视为不完整且不回退系统 soffice，ASAR 映射到 `.asar.unpacked`）；缺失 kit 不按进程寿命缓存。源读取最多 `maxBytes+1`，大小未变且超限为 `input-too-large`，身份/版本变化为 `source-changed`。scratch 目录 `0o700`、源文件 `0o600`。输出读取 `lstat` + `O_NOFOLLOW` + 有界读并拒绝大小变化；输出库 sweep 只用真实 store 目录名，保存串行化且权限为目录 `0o700`、文件 `0o600`。转换后再次授权，canonical path 或 `version` 变化即拒绝。权限错误为 `FS_PERMISSION_DENIED`。`officeKit.generation` 返回字符串；`officeKit.render` 为 binary Remote。工具与 PTC SDK 在 `office` skill 激活前隐藏；PTC resume 不从历史 skill 结果重新激活；agent/session dispose 清除内存标记。`office_render` 使用当前 step 模型的图像模态：CLI headless 与 SDK 按 route 声明，未知 route 拒绝。Host 已对齐：成功 `tool/result` 持久化并经 follow 投影 `meta`（render 为 canonical `path`，convert/recalculate 为 `path`+`file`），官方 UI 可在相对 `input` 落定后打开记录路径。Host 插件清单从随包 `locale/*.json` 读取 `office-kit` / `skill-office` / `tool-office` 的包标题，并挂到 `pluginManager.listPlugins`、`pluginManager.listBundles` 的 `rows[].meta`、以及 `pluginInventory.list` 的 entries；`girder serve` 列出内置 `@deepseek-ai/dsh-web-app` 与这三行。残差仅 Cordis `ctx.officeKit` fiber、客户端 React 预览 UI、以及会话行 `tool.title.officeRender` 等客户端 conversation locale。ACP/SDK 未挂官方 UI RemoteRegistry，故不暴露 `officeKit.*`。 |

### 4.3 Shell / FS / Web / Sandbox / Subagent

| 域 | 判定 | 备注 |
|---|---|---|
| fs / shell 工具 | partial | 生产路径可用；沙箱非内核强制（README Limits 仍成立） |
| web search/fetch | partial | 无密钥 fail-closed |
| sandbox local | partial | PathPolicy；Windows ACL `cfg(windows)` |
| ConPTY | partial | `terminal/conpty.rs` 有模块；非 Windows → `Unsupported`（旧稿写「无 ConPTY」为 **stale-doc**） |
| OS directory picker | partial | `workspace/native_picker.rs` |
| Subagent 进程内 | partial | fork/spawn in-process；已写 `subagent/descriptor` + `subagent`/`subagentTiming` 投影 |
| 外部 subagent | partial | feature `external-subagent`；默认不启用 |

### 4.4 SSH

| 不变量（DSH） | Girder | 判定 |
|---|---|---|
| `SSH_PROTOCOL_VERSION = 3` | `ssh/rpc.rs` 同值 | **correct** |
| 帧：`u32 BE` + JSON `request/result/error/cancel` | `ssh/rpc.rs` | **correct** |
| hello + helper SHA-256 不符拒绝 | `HelperConnection` / `HelperProbe` | **correct** | 含 `bootstrapHash` 配对校验 |
| lease heartbeat | `HelperConnection::start_heartbeat` | **correct** | 间隔 `lease/3`；单次超时 `lease/2` |
| `process.prepare` 终端 | `prepare_terminal` + `connect_stream` / `-tt` | **correct** | Helper 终端走 TLS-PSK；无 helper 回退 `-tt` |
| StrictHostKeyChecking | DSH=`yes` | Girder=`yes`（已收紧） | **correct** |
| sandbox-ssh confine | helper `sandbox` RPC | `SshSandbox::confine` | **correct** | 有连接则 `sandbox` RPC；无连接 fail-closed |
| TLS-PSK stream | `connectStream` | `HelperConnection::connect_stream` | **correct** | OpenSSH LocalForward + `PSK-AES256-GCM-SHA384` / `dsh-stream` |
| 无 `ssh` / 无 helper | `Unreachable`，不伪造成功 | **correct** |
| Node `ssh-helper-runtime` 本体 | **out** | 不移植 |

### 4.5 E2B

| 不变量（DSH） | Girder | 判定 |
|---|---|---|
| 无密钥错误文案 `dsh-e2b: configure apiKey or set E2B_API_KEY` | `E2BError::MissingApiKey` | **correct** |
| 共享 sandbox + cwd + `.dsh-e2b` | `Runtime` + `ensure_cwd` | **correct** | cwd+runtimeRoot MakeDir；runtimeRoot `chmod 700` |
| 原子 staging 写 | `E2BFileSystem::write_*` | **correct** | `withLock`；`canonical_path`；`dsh-version`；`.dsh-*.tmp`+chmod；`createIfAbsent`/`ln -T` |
| 命令 / PTY | `subprocess` + `process.Process/*` | **correct** | Start 流 + Connect 重连；SendInput；Update；SendSignal |
| 工具链挂载 | `try_mount` → `None` 若无密钥 | **correct** |
| Cordis Service 同构 | **out** / partial | Girder 原生模块，非 Cordis |

### 4.6 文档谎言（已清理 / 已记账）

| 旧说法 | 事实 |
|---|---|
| package-scope：`api/terminal-controller`「无 ConPTY」 | 已有 `terminal/conpty.rs`（T4）；过程稿已删 |
| package-scope P2「不追求 ConPTY / picker」 | 已被 P4 关门覆盖；过程稿已删 |
| 「E2B / SSH 刻意不做」 | 已改为深对齐（helper-runtime / Cordis 仍不做） |
| P4 T1「完整 FTS5 / ZIP 含 media」 | **已接线**：ZIP 含 header/`subagents`/`media`/`files`/`attachments-missing.txt`（见 §4.2） |
| P4 T2「capability / whenAllowed 完成」 | **类型落地 ≠ 授权热路径**（见 §4.2） |
| SSH `StrictHostKeyChecking=accept-new` | **已改为 `yes`**，与 DSH 一致 |

### 4.7 Connector（Host）

对照 `packages/connector` 的 Host 行为，不是 Cordis 插件加载器，也不是客户端页面。Host 侧约 98%：钉钉 zip、八语页面文案、以及连接器 MCP 的 Streamable HTTP / on-demand / `retry` 已接上现有 `mcp` 模块。下载默认由 `GIRDER_CONNECTOR_DOWNLOAD` 决定（`0` 关闭，未设置或其他值允许）；测试配置默认不下载。`packages/mcp` 的 generation、disabled、凭据模板状态机仍不在这里重写。

| 不变量（DSH） | Girder | 判定 |
|---|---|---|
| `connectorAccounts.watch` / `start` / `cancel`；`start` 返回 operation id | `connector::Host` | **correct** |
| 未配置 CLI / MCP URL → `connector/not-configured` | `ConnectorConfig::from_env` | **correct** |
| 一次一个账号操作；失败只带 command + exit，不回显输出 | `perform` + `command::run_command` | **correct** |
| 授权 URL 仅 HTTPS、无凭据、host 或子域 | `accept_authorization_url` | **correct** |
| Feishu / DingTalk / WeCom / Tencent Meeting 的 argv 与状态 | `perform` | **correct** | 钉钉 `dws` / `dws.exe` 与 `dws-skills.zip` 只在本地文件摘要与 pin 一致，或 `GIRDER_CONNECTOR_DOWNLOAD` 不是 `0` 时安装 |
| upstream skills 的路径检查、大小、SHA-256、`skills-<digest16>`；钉钉 zip 的 `multi/`、LICENSE、符号链接拒绝 | `connector/upstream.rs` | **correct** | 摘要不符不落盘；wecom / meeting 目录不存在则不注册入口 skill |
| Linear / Notion / Tencent Docs 的 Streamable HTTP、`toolLoading: on-demand`、`retry` / `restart`、连接状态 | `connector::Host` + `mcp::Http` | **correct** | 无 grant 不探测公网；授权成功记为 `closed`，`retry` 才列工具；cleanup 未完成则 `connector/unavailable` |
| 八种页面文案（en/zh/ja/es/fr/de/ru/pt）进入 watch / RPC | `connector/copy` | **correct** | 来自各插件 `src/locales.ts`，不是 `locale/*.json` 的包标题 |
| OAuth client 来自环境变量或凭据引用；错误不含 secret / code | `connector_oauth` | **correct** | 厂商 CLI 登录仍走 CLI，不走这张表 |
| Cordis loader / HMR、客户端 React 页、厂商交互式 CLI 登录、npm 平台包解析 | — | **out** | Host 只生成 argv 并拉起上游可执行文件 |

### 4.8 Credentials（Host）

对照 `packages/credentials` 五个子包的 Host 行为，不是 Cordis `ctx.credentials` / fiber，也不是客户端页面或 locale 包标题。密钥只走 Host 解析，测试只用假占位符。Host 可观察缺口已关；剩余仅 Cordis fiber 与客户端 UI/locale。

| 不变量（DSH） | Girder | 判定 |
|---|---|---|
| refs / records 两套键；`modifyRecord` 为记录写路径；`listRecords` / `describeRecord` | `credentials/account.rs` + `local.rs` | **correct** |
| 落盘 `api-key` `{kind,key?,env?}` 与 `grant` `{kind,payload}`；未知 kind 拒绝 | `CredentialRecord` + 文件 provider | **correct** |
| 解析顺序 file > env > project-env > user-env；启动环境快照 | `LocalCredentialSource::resolve` | **correct** |
| 跨进程写锁、注释保留、flat→v1 迁移、versioned refs 的 POSIX 名 | `local.rs` | **correct** |
| 热重载失败保留 last-good；写路径 fail-closed；同长度改写可被推送观察 | `local.rs` inotify + 内容对账 | **correct** | Linux inotify，100ms debounce；非 Linux 回落轮询 |
| 凭据文件打不开时 RPC 写拒绝，不假装 Memory 已保存 | CLI `UnavailableCredentialSource` | **correct** |
| OpenAI / DeepSeek 每请求重查密钥；`unset` 后不回落到启动密钥 | `lookup::live_or_fallback` | **correct** |
| `settings providers.*.apiKeyEnv` 绑定真实 adapter | CLI `register_settings_adapters` | **correct** |
| MCP runtime 读取 `oauth.credentialKey` grant | CLI `mount_mcp`、ACP HTTP、`http_headers_with_grant` | **correct** |
| `authorization`：`registerFlow` / `begin` / `cancel` / `list` / `describe`；单飞；decline=cancelled；`NOT_COMMITTED`；`authorization/settled` | `credentials/authorization.rs` | **correct** | pi-ai `models.login` OAuth 与 MCP / connector 浏览器对话均经 `registerFlow`；无 client 配置 fail-closed |
| RPC `describe`/`set`/`unset`；`unset` 缺失为 no-op；拒绝码 `credential/rejected`；写返回 void | `register_credential_methods` | **correct** | Girder `RemoteError::Failed` 前缀承载该码 |
| Memory `describe.writable` 与 local 一致为 true | `MemoryCredentialSource` | **correct** |
| Host `getDeviceIdentity` / `getPlatformSession`；事件 `signed-out` / `model-sign-in-required` | `account_signin::Hub` | **correct** | remotes 转发含 `deepseek-account/signed-out` 与 `authorization/settled` |
| Cordis `ctx.credentials` / `ctx.authorization`、客户端 UI、locale 包标题 | — | **out** |  |

## 5. 明确不做（不是缺口）

- `packages/client`、`apps/web`、`apps/desktop`（可用 `--dist-index` 挂载上游产物）
- `packages/experimental`、`packages/test-support`
- Cordis JS 内核 / HMR；Node `ssh-helper-runtime` 本体
- slash input-*（客户端 UI）
- 无凭证 / 无二进制时伪造成功（禁止）

## 6. 长期子集与核验指出的真实缺口（可留，非 B 口径必做）

主路径可用，相对 DSH 非同构。核验后仍值得单独记账的项：

| 优先级提示 | 项 |
|---|---|
| 已关门 | [FULL_ALIGNMENT_PLAN.md](./FULL_ALIGNMENT_PLAN.md) P1–P7（P7 为 opt-in SQLite + 沙箱 fail-closed） |
| 低 / feature | `otel` / `external-subagent` / `plugin_hot`（默认可不启用） |
| Host 请求上下文 | `packages/context` | `context/*` + `agent_loop` pre-step | **correct** | Host 请求上下文，不是 Cordis 插件加载器。`agent-instructions` 默认挂载，并带按会话隔离的 version-cache（隐藏重复项走元数据、预算省略 scope 在 resume 后仍排除）。`session-reference` / `fileReferences.list` 走官方 `@` 数组契约。`time-context` / `tmux-context` 投影使用事件时间戳。`harness-dev-context` 折叠 `harnessDevLegacyPrompt`，resume 保留已提交的旧段落，直到该 section 变更或退役。Cordis loader / HMR 与客户端 `@` 菜单渲染仍不在范围。 |
| 范围外子集 | Cordis `binding-invalid` / `provider-mismatch` 热路径（无 Cordis 解析器） |

完全对齐分期与验收见 `docs/FULL_ALIGNMENT_PLAN.md`。

## 7. 验收

```text
CARGO_TARGET_DIR=/tmp/girder-cargo-target CARGO_BUILD_JOBS=1 \
  cargo test -p girder-core --lib -j 1
CARGO_TARGET_DIR=/tmp/girder-cargo-target CARGO_BUILD_JOBS=1 \
  cargo test -p girder-rpc -p girder-cli -j 1
CARGO_TARGET_DIR=/tmp/girder-cargo-target \
  cargo test -p girder-core --test subagent_tools -j 1

scripts/webui-smoke.sh <dsh>/apps/web/dist/index.html
# 浏览器（人工）：流式 → bash/read → Stop → 刷新同会话
# 对照清单与实测结果：docs/WEBUI_TEST_PLAN.md
```

已知环境噪声：全量并行链接在磁盘紧张时可能 LLD SIGBUS（与对齐无关）。

WebUI 对照（2026-12-14）：offline + live（credentials → `deepseek-chat`）计划用例已收口。代码修复：turn 跳号（`be15376`）；Capability/FTS/live abort 接线与 EmptyTitle 静默（本轮）。密钥在 `~/.dsh/.credentials.yaml` refs；设 `GIRDER_SESSIONS` 时须显式 `GIRDER_CREDENTIALS_FILE`。

## 8. 文档地图

| 文档 | 角色 |
|---|---|
| **本文** `PROJECT_STATUS.md` | 对齐现状与核验结论（唯一入口） |
| [goals.md](./goals.md) | 目标、范围内外、关门记录 |
| [WEBUI_TEST_PLAN.md](./WEBUI_TEST_PLAN.md) | WebUI×DSH dist 对照用例与实测 |
| [event-inventory.md](./event-inventory.md) | 上游事件契约参考 |
| [README.md](../README.md) | 使用与布局 |

已删除的过程稿：`package-scope-and-plan.md`、`dsh-girder-alignment.md`（内容已吸收进本文与 goals）。
