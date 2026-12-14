# WebUI 对照测试计划（Girder × DSH dist）

> 目的：用官方 DeepSeek Harness Web UI（`apps/web/dist`）挂载 Girder 后端，按功能点对照可观察行为；有差异则修复或记为已知子集。  
> 口径：A/B 可观察等价；缺依赖 fail-closed。权威现状见 [PROJECT_STATUS.md](./PROJECT_STATUS.md)。

## 0. 准备

| 项 | 值 |
|---|---|
| Dist | `/data/workspace/github/deepseek-harness/apps/web/dist/index.html` |
| 密钥 | `~/.dsh/.credentials.yaml` → `refs.DEEPSEEK_API_KEY`（亦可用 env / `.env`） |
| 启动 | `girder serve --bind 127.0.0.1:8787 --dist-index <dist>` |
| Smoke | `scripts/webui-smoke.sh <dist>`（无模型也可过：index + session list/create） |

```bash
export GIRDER_CREDENTIALS_FILE="$HOME/.dsh/.credentials.yaml"
export GIRDER_MODEL="${GIRDER_MODEL:-deepseek-chat}"
# 若同时设 GIRDER_SESSIONS，必须显式设 GIRDER_CREDENTIALS_FILE，否则不会落到 ~/.dsh/.credentials.yaml
export CARGO_TARGET_DIR=/tmp/girder-cargo-target
/tmp/girder-cargo-target/debug/girder serve \
  --bind 127.0.0.1:8787 \
  --dist-index /data/workspace/github/deepseek-harness/apps/web/dist/index.html
# 使用终端打印的 Browser URL（含一次性 token / cookie）；日志应出现 [provider] live: …
```

判定：`pass` / `fail` / `partial`（已知子集） / `skip`（环境缺依赖）。

## 1. 主机与认证

| ID | 功能点 | DSH 期望 | Girder 操作 | 结果 | 差异 / 修复 |
|---|---|---|---|---|---|
| H1 | 挂载 dist index | 200 HTML | Cookie 打开 `/` | **pass** | 无 cookie → 401 |
| H2 | Cookie 鉴权 | 有 Set-Cookie；无 cookie 受限 | curl / 浏览器 | **pass** | 与 DSH 一致 |
| H3 | 静态资源同 origin | JS/CSS 加载无 CORS 错 | 拉 assets | **pass** | index/vendor js+css 200 |
| H4 | `/api` 可达 | WebSocket / HTTP RPC | 建连 | **pass** | 180 methods 暴露 |

## 2. 会话生命周期

| ID | 功能点 | DSH 期望 | Girder 操作 | 结果 | 差异 / 修复 |
|---|---|---|---|---|---|
| S1 | 会话列表 | `session/list` 成功 | UI 侧栏 / API | **pass** | 方法名为 `session/*`（单数） |
| S2 | 创建会话 | `session/create` | UI New / API | **pass** | `workspaceId` 绑定 cwd |
| S3 | 打开会话 | follow 有 baseline | 点击 / API events | **pass** | HTTP 上 follow 须走 mux；`session/events`+`address` 可读 |
| S4 | 缺失会话 follow | `session/not-found` | 伪造 id | **pass** | mux 上 `error.code=session/not-found`；HTTP 仅提示须走 mux（与 DSH 一致） |
| S5 | 刷新同会话 | 历史仍在 | F5 / 重进 | **pass** | UI 可看到既有 transcript |
| S6 | 标题展示 | 列表有标题 | 创建后看列表 | **pass** | live：fallback 为首句 prompt；空标题精炼不再刷 stderr |

## 3. 对话与流式

| ID | 功能点 | DSH 期望 | Girder 操作 | 结果 | 差异 / 修复 |
|---|---|---|---|---|---|
| C1 | 发送用户消息 | 进入 turn | `session/prompt` / UI | **pass** | live `deepseek-chat` 回 `pong` |
| C2 | 流式 token | 增量渲染 | mux `assistantStream:true` | **pass** | 收到 `assistant-stream` start/chunk×N/end（text-delta）；持久化 `stream[]` 仍为空（正常：增量走 live 帧） |
| C3 | Turn 正常结束 | turn/end 无错 | 等完成 | **pass** | `reason.kind=completed` |
| C4 | Stop / 取消 | 停止生成；无坏状态 | `session/cancel` | **pass** | live 长文中途 cancel accepted |
| C5 | 取消后续可续聊 | 可再发消息 | cancel 后再 prompt | **pass** | follow-up turn=2 正常 |
| C6 | 无 API key | fail-closed 明确错误 | unset key | **pass** | 见第 1 轮 offline |

## 4. 工具（模型可见）

| ID | 功能点 | DSH 期望 | Girder 操作 | 结果 | 差异 / 修复 |
|---|---|---|---|---|---|
| T1 | read / 列文件 | 工具调用可见 | live 读 README 前 5 行 | **pass** | `read` 成功回传 |
| T2 | bash / shell | 执行并回传 | live `pwd` | **pass** | `/data/workspace/github/girder` |
| T3 | 工具错误展示 | 错误进 transcript | 工作区外路径 | **pass** | `isError` + outside workspace 文案进入助手回复 |
| T4 | 并发安全工具 | 不乱序破坏会话 | 同 turn 两 bash + read | **pass** | 三工具并行，结果按 callId 对齐；会话仍可 list/续聊 |

## 5. 设置 / 账号 / 其它 UI 面

| ID | 功能点 | DSH 期望 | Girder 操作 | 结果 | 差异 / 修复 |
|---|---|---|---|---|---|
| U1 | Settings 打开 | 不白屏 | Account → Settings | **pass** | 见第 1 轮 |
| U2 | 模型选择 | 可选/显示当前 | modelCatalog | **pass** | live default=`deepseek-chat`；发现 deepseek-flash / deepseek-v4-pro |
| U3 | 账号区 | 未配置 fail-closed | Account / getState | **pass** | `signed-out` |
| U4 | 终端面板 | 有则可用或明确不可用 | `terminal/create` | **pass** | 见第 1 轮 |

## 6. 重启与持久化（可选加长）

| ID | 功能点 | DSH 期望 | Girder 操作 | 结果 | 差异 / 修复 |
|---|---|---|---|---|---|
| R1 | 重启后会话仍在 | JSONL 恢复 | kill 再起同一 `GIRDER_SESSIONS` | **pass** | 5 会话仍在；events 数不变；续聊 `recovered` |
| R2 | 调度（若 UI 暴露） | pending 可恢复 | schedule/list·catalog | **pass** | API 可用且空列表；无 pending 可恢复项（非缺陷） |

## 7. 执行记录

| 轮次 | 日期 | 执行人 | 环境 | 摘要 |
|---|---|---|---|---|
| 1 | 2026-12-14 | agent | offline（未挂 credentials） | H/S/C/U/T1–T2；修 turn 跳号 |
| 2 | 2026-12-14 | agent | live credentials + `deepseek-chat` | C1–C5、T1–T3、turn 1→2 |
| 3 | 2026-12-14 | agent | 同上（含重启） | 补完 S4/C2/T4/R1/R2；计划用例全部收口 |

### 7.1 第 1 轮（offline）明细

- 入口：`girder serve` + DSH `apps/web/dist`；BrowserAuth cookie 生效。
- 对话：offline provider 完成 turn；UI 展示 bash 工具卡。
- **已修复**：第二轮 turn 从 1 跳到 3（见 §8.1）。
- 环境：无 bubblewrap；当时未找到 API key（实际在 credentials 文件）。

### 7.2 第 2 轮（live）明细

- 启动：`GIRDER_CREDENTIALS_FILE=$HOME/.dsh/.credentials.yaml` + `GIRDER_MODEL=deepseek-chat` → 日志 `[provider] live: deepseek-chat`，并 `[models] 2 discovered (deepseek-flash, deepseek-v4-pro)`。
- C1：助手回复 `pong`（model=`deepseek-chat`）。
- T1/T2：并行 `bash pwd` + `read README.md` limit 5，结果正确。
- T3：工作区外路径 → tool `isError`，助手复述 outside workspace。
- C4/C5：长文中途 cancel 后仍可再聊。
- turn：`[1, 2]`（回归通过）。
- 本轮自动化浏览器连 `127.0.0.1:8787` 失败（`ERR_CONNECTION_REFUSED`，与 curl 可达并存）；功能判定以 cookie+RPC 为准。

### 7.3 第 3 轮（补测收口）明细

- **S4**：mux `session/follow` 缺失 id → `error.code=session/not-found`。
- **C2**：`assistantStream:true` 时 mux 推送 `assistant-stream` start + 多帧 `text-delta` chunk + end；与 DSH 线一致。
- **T4**：同 turn 内 `echo T4A` / `echo T4B` / `read README` 三工具；结果正确、会话未坏。
- **R1**：kill serve → 同 `GIRDER_SESSIONS` 重启 → 会话与 events 保留 → 续聊成功。
- **R2**：`schedule/list` / `catalog` / `deliveryLimits` 正常；当前无调度项。
- 浏览器自动化仍无法访问本机 8787（环境限制）；第 1 轮曾用浏览器验过 Settings/工具卡 UI。

## 8. 修复队列

| 来源用例 | 差异摘要 | 状态 | 提交 |
|---|---|---|---|
| C1/C3 + 多轮 | runtime-context 写成 `source.kind=user`，turn 跳号 | **已修** | `be15376` |
| S6 | 标题精炼空标题刷 `[title] EmptyTitle` | **已修** | 空标题静默（fallback 仍可用） |
| 接线 | CapabilityGraph / FTS / live abort | **已修** | 见 `PROJECT_STATUS` §4.2 |
| T2 环境 | 无 bubblewrap 时 workspace-write 有告警 | 环境 | — |
| 浏览器自动化 | Cursor browser → `127.0.0.1:8787` `ERR_CONNECTION_REFUSED` | 环境 | — |

### 8.1 已修：turn 跳号 + runtime-context 线格式

**现象**：首轮含 system-reminder 后，第二次 `session/prompt` 返回 `turn: 3`，日志无 `turn/start turn=2`。

**根因**：

1. Girder 把 runtime-context 快照写成 `MessageSource::User { form: Snapshot }`（线格式 `kind: user`），DSH 为 `kind: runtime-context`。
2. `AgentRuntime::prompt` 用「全部 `UserMessage` 条数 + 1」分配 turn，把注入也算进去。

**修复**：

- 新增 `MessageSource::{RuntimeContext,TimeContext,TmuxContext}`，提醒写入 `runtime-context`。
- turn 改为 `max(turn/start)+1`（对齐 DSH agent `lastTurn+1`）。
- `is_human_prompt` / prompt-turn 查找只认 `User { form: None }`。

**回归**：offline 两轮 prompt → `turn: 1` 然后 `turn: 2`；events 中 reminder 为 `kind: runtime-context`。
