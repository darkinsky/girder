# 项目目标与范围

Girder 是 [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness)（`dsh`）稳定区后端的 Rust 重写：接官方 Web UI、跑主 Agent，工具 / 提示词 / 会话行为与上游稳定区一致。

参考实现：`/data/workspace/github/deepseek-harness`（对齐基线约 `0.2.3-alpha.2`）。

## 目标

1. **可联官方 Web UI**：`girder serve --dist-index <upstream>/apps/web/dist/index.html` 能创建会话、流式回答、调用文件与 shell 工具、取消与恢复。
2. **模型可见行为对齐**：系统提示含身份、已挂载工具指引，以及工作目录 / 沙箱 / 审批等运行时上下文；稳定区工具名与执行路径对齐，缺后端时明确拒绝，不伪造成功。
3. **会话与宿主可重启**：会话、定时任务、设置可在进程重启后恢复；JSONL 与 SQLite 均可作为持久化后端。
4. **网关与协议可用**：Remote / mux / peer 准入与上游词表兼容，便于接官方客户端。
5. **测试基线不退化**：`cargo test -p girder-core -p girder-cli -p girder-rpc` 失败集合不扩大（已知 PTY / 并行噪声单独记录）。

度量是真实请求里模型和 Web UI 能观察到的行为，不是源码行数相同。

## A 口径 100% 完成定义

下列全部成立即宣称按项目目标达成：

1. 上述五条目标均满足（缺后端 fail-closed 算满足）。
2. 下列「刻意终态」已写进本文与 [dsh-girder-alignment.md](./dsh-girder-alignment.md)，不再计为缺口。
3. 对齐文档与代码状态一致。

## 范围内

- 上游 `packages/*/*` **稳定区**后端能力（agent loop、tools、session、LLM、fs/shell/web/jobs、schedule、MCP/LSP、plan/compaction、gateway、credentials、bridge ACP/SDK 等）。
- 进程内 subagent（fork/spawn in-process）与控制工具。
- `packages/web` 所指的模型侧网页搜索与抓取（不是浏览器 UI）。

## 范围外 / 刻意终态

| 项 | 说明 |
|---|---|
| `packages/client`、`apps/web`、`apps/desktop` | 浏览器 UI / 桌面壳（可用 `--dist-index` 挂载上游产物） |
| `packages/experimental`、`packages/test-support` | 实验与测试支撑 |
| Cordis host / 动态插件运行时 | 不移植；相关能力 fail-closed |
| `dsh_plugin_packages` 请求注入 | 依赖 Cordis Loader；本仓**不注入**该字段 |
| 外部 subagent 后端（Codex / Claude Code / ACP-client / dsh-sdk CLI） | 不移植消费者；`subagent/deep.rs` 仅保留协议参考，不注册 |
| 完整 Session Query FTS5 | 非目标；目录/过滤查询可用即可 |
| Gateway 全量 reconnect / capability graph | 子集即可；官方 UI 主路径无阻断即达标 |
| 厂商 OAuth 授权页、Office Kit 二进制引擎、Windows ConPTY、OTLP exporter | 按部署能力拒绝，不伪造 |
| typert/generator、slash input-*、extras 真实现 | 不做 |

## 验收清单（主路径）

```text
# 推荐分批（全量并行链接易在磁盘紧张时触发 LLD SIGBUS，属环境噪声）
CARGO_TARGET_DIR=/tmp/girder-cargo-target CARGO_BUILD_JOBS=1 \
  cargo test -p girder-core --lib -j 1
CARGO_TARGET_DIR=/tmp/girder-cargo-target CARGO_BUILD_JOBS=1 \
  cargo test -p girder-rpc -p girder-cli -j 1
CARGO_TARGET_DIR=/tmp/girder-cargo-target \
  cargo test -p girder-core --test subagent_tools -j 1

scripts/webui-smoke.sh <dsh>/apps/web/dist/index.html
# 浏览器（人工）：流式回答 → bash/read → Stop → 刷新同会话仍在
```

## 关门记录

### 2026-12-10（A 口径主路径）

| 项 | 结果 |
|---|---|
| P0 编译 | `subagent/tools.rs` 改用 `girder_core::CallKind`；`--test subagent_tools` 通过 |
| P1 Web UI 主机路径 | `scripts/webui-smoke.sh`：dist + cookie + `session/list|create` = 200 |
| P2 终态裁定 | 外部 subagent / `dsh_plugin_packages` / 完整 FTS5 等写入本文 |
| P3 可观察行为 | 主链提示与工具已在生产路径；子集差异见 alignment |
| P5 测试基线 | `girder-core --lib` 504；`girder-rpc` lib+tests 全绿；`girder-cli` e2e 9；已知：全量并行链接可能 SIGBUS |

### 2026-12-11（package-scope P0–P2）

| 项 | 结果 |
|---|---|
| `session.follow` 缺失会话 | 返回 `session/not-found`（不再空 snapshot） |
| schedule pending recovery | `pending_delivery` 落盘；重启可恢复；ack 后清除 |
| 显式 SQLite | `GIRDER_SESSION_SQLITE` 打开失败硬退出，禁止回退目录后端 |
| webui-smoke | 仍通过 |

## 对齐现状

- 包级「可不做 / 未完全对齐 / 完成计划」：[package-scope-and-plan.md](./package-scope-and-plan.md)
- 功能点路径对照：[dsh-girder-alignment.md](./dsh-girder-alignment.md)
- 上游事件契约：[event-inventory.md](./event-inventory.md)
