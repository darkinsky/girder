# WebUI 对照测试计划（Girder × DSH dist）

> 目的：用官方 DeepSeek Harness Web UI（`apps/web/dist`）挂载 Girder 后端，按功能点对照可观察行为；有差异则修复或记为已知子集。  
> 口径：A/B 可观察等价；缺依赖 fail-closed。权威现状见 [PROJECT_STATUS.md](./PROJECT_STATUS.md)。

## 0. 准备

| 项 | 值 |
|---|---|
| Dist | `/data/workspace/github/deepseek-harness/apps/web/dist/index.html` |
| 密钥 | `~/.dsh/.env` 中的 `DEEPSEEK_API_KEY`（及可选 `GIRDER_MODEL`） |
| 启动 | `girder serve --bind 127.0.0.1:8787 --dist-index <dist>` |
| Smoke | `scripts/webui-smoke.sh <dist>`（无模型也可过：index + session list/create） |

```bash
set -a && source ~/.dsh/.env && set +a
export CARGO_TARGET_DIR=/tmp/girder-cargo-target
/tmp/girder-cargo-target/debug/girder serve \
  --bind 127.0.0.1:8787 \
  --dist-index /data/workspace/github/deepseek-harness/apps/web/dist/index.html
# 使用终端打印的 Browser URL（含一次性 token / cookie）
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
| S4 | 缺失会话 follow | `session/not-found` | 伪造 id | **partial** | HTTP 返回 stream-must-use-mux；真 not-found 需 mux |
| S5 | 刷新同会话 | 历史仍在 | F5 / 重进 | **pass** | UI 可看到既有 transcript |
| S6 | 标题展示 | 列表有标题 | 创建后看列表 | **pass** | offline 标题取自 provider 摘要 |

## 3. 对话与流式

| ID | 功能点 | DSH 期望 | Girder 操作 | 结果 | 差异 / 修复 |
|---|---|---|---|---|---|
| C1 | 发送用户消息 | 进入 turn | `session/prompt` / UI | **pass** | offline 可跑通 |
| C2 | 流式 token | 增量渲染 | 观察 UI | **partial** | offline 常整段落盘；真模型需 API key |
| C3 | Turn 正常结束 | turn/end 无错 | 等完成 | **pass** | — |
| C4 | Stop / 取消 | 停止生成；无坏状态 | `session/cancel` | **pass** | idle/mid 均 accepted |
| C5 | 取消后续可续聊 | 可再发消息 | cancel 后再 prompt | **pass** | turn 递增正常 |
| C6 | 无 API key | fail-closed 明确错误 | unset key | **pass** | `[provider] offline` + 回复提示设 key |

## 4. 工具（模型可见）

| ID | 功能点 | DSH 期望 | Girder 操作 | 结果 | 差异 / 修复 |
|---|---|---|---|---|---|
| T1 | read / 列文件 | 工具调用可见 | offline「list files」 | **pass** | bash `ls` 可见于 UI |
| T2 | bash / shell | 执行并回传 | 同上 | **pass** | 非 bubblewrap 环境 workspace-write 受限有日志提示 |
| T3 | 工具错误展示 | 错误进 transcript | 故意坏路径 | **skip** | 本轮未专项测 |
| T4 | 并发安全工具 | 不乱序破坏会话 | 多读请求 | **skip** | 本轮未专项测 |

## 5. 设置 / 账号 / 其它 UI 面

| ID | 功能点 | DSH 期望 | Girder 操作 | 结果 | 差异 / 修复 |
|---|---|---|---|---|---|
| U1 | Settings 打开 | 不白屏 | Account → Settings | **pass** | General / Models 正常 |
| U2 | 模型选择 | 可选/显示当前 | 顶栏 / modelCatalog | **pass** | 显示 `girder-offline` |
| U3 | 账号区 | 未配置 fail-closed | Account / getState | **pass** | `signed-out` |
| U4 | 终端面板 | 有则可用或明确不可用 | `terminal/create` | **pass** | API 创建 running bash；UI 入口未点 |

## 6. 重启与持久化（可选加长）

| ID | 功能点 | DSH 期望 | Girder 操作 | 结果 | 差异 / 修复 |
|---|---|---|---|---|---|
| R1 | 重启后会话仍在 | JSONL 恢复 | kill 再起同一 `GIRDER_SESSIONS` | **skip** | 本轮未做冷启动 |
| R2 | 调度（若 UI 暴露） | pending 可恢复 | 有则测 | **skip** | — |

## 7. 执行记录

| 轮次 | 日期 | 执行人 | 环境 | 摘要 |
|---|---|---|---|---|
| 1 | 2026-12-14 | agent | girder master + dsh dist；无 `DEEPSEEK_API_KEY`（offline） | H/S/C/U/T1–T2 实测；修 turn 跳号 |

### 7.1 本轮结果明细

- 入口：`girder serve` + DSH `apps/web/dist`；BrowserAuth cookie 生效。
- Workspace：`workspace/create` → UI Choose workspace → `girder`。
- 对话：offline provider 完成 turn；UI 展示 bash 工具卡与助手回复。
- **已修复差异**：第二轮 turn 从 1 跳到 3（见下节）。
- **环境限制**：本机无 bubblewrap/Landlock → confined sandbox 拒绝；无 DeepSeek key → 真模型流式/工具深度测 skip。
- `~/.dsh/.env` 仅有 COS 密钥，无 `DEEPSEEK_API_KEY`。

## 8. 修复队列

| 来源用例 | 差异摘要 | 状态 | 提交 |
|---|---|---|---|
| C1/C3 + 多轮 | runtime-context 写成 `source.kind=user`，turn 按全部 user/message 计数 → 第二 prompt 变成 turn 3 | **已修** | 待用户要求 commit |
| S4 | HTTP `session/follow` 只能走 mux（与 DSH 一致） | 非缺陷 | — |
| T2 环境 | 无 bubblewrap 时 workspace-write 有告警 | 环境 | — |
| C2/T3/T4/R* | 缺 API key / 未专项 | 待补测 | — |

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
