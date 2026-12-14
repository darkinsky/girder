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
2. 下列「仍不移植」已写进本文与 [dsh-girder-alignment.md](./dsh-girder-alignment.md)。
3. **B 口径分期目标（P4 / T1–T7）** 按 [package-scope-and-plan.md](./package-scope-and-plan.md) 关门；缺部署依赖时 fail-closed 算满足。
4. 对齐文档与代码状态一致。

## 范围内

- 上游 `packages/*/*` **稳定区**后端能力（agent loop、tools、session、LLM、fs/shell/web/jobs、schedule、MCP/LSP、plan/compaction、gateway、credentials、bridge ACP/SDK 等）。
- 进程内 subagent（fork/spawn in-process）与控制工具；外部 CLI 适配器（feature-gated）。
- `packages/web` 所指的模型侧网页搜索与抓取（不是浏览器 UI）。
- **B 口径分期**：完整 FTS5、capability graph / reconnect、OTLP、厂商 OAuth 服务端页、Windows ACL/ConPTY、OS directory picker、PTC 常驻池、Girder 原生动态插件宿主、`dsh_plugin_packages` 注入、typert generator、会话 ZIP 附件导出。

## 仍不移植 / 范围外

| 项 | 说明 |
|---|---|
| `packages/client`、`apps/web`、`apps/desktop` | 浏览器 UI / 桌面壳（可用 `--dist-index` 挂载上游产物；不重写壳） |
| `packages/experimental`、`packages/test-support` | 实验与测试支撑 |
| Cordis JS 内核 / HMR 原语 | **不移植**；用 Girder 原生动态插件宿主等价覆盖（T6） |
| slash input-*（客户端 UI） | 范围外 |
| 无凭证 / 无二进制 / 非 Windows 宿主时伪造成功 | 禁止；一律 fail-closed |
| Node `ssh-helper-runtime` 本体 | 不移植；Girder 用 OpenSSH + digest probe；E2B 用 REST/envd（见 package-scope） |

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

### 2026-12-11（B 口径 P4 / T0–T7）

| 项 | 结果 |
|---|---|
| 文档改口 | 原「刻意终态」中可落地项改为 T1–T7；Cordis JS / 官方壳仍不移植 |
| T1–T7 | FTS5 / takeover / ZIP 导出 / capability / PTC 池 / OTLP feature / ConPTY / OS picker / OAuth / plugin_hot / typert generate / external-subagent |
| 关门表 | package-scope **P4** 全完成 |

### 2026-12-11（SSH / E2B 对齐）

| 项 | 结果 |
|---|---|
| SSH | `OpenSshTransport` + fs/subprocess/sandbox/helper probe；无 helper / 无 `ssh` 二进制 fail-closed |
| E2B | `e2b::Runtime` 控制面 + envd files/process；无 `E2B_API_KEY` fail-closed；PTY 不做 |
| 文档 | package-scope / goals / alignment 从「刻意不做」改口为部分对齐 |

### 2026-12-11（SSH / E2B 深对齐）

| 项 | 结果 |
|---|---|
| SSH RPC | length-prefixed JSON peer；`HelperConnection` hello + lease heartbeat + `process.prepare` |
| SSH PTY | helper 终端 prepare；无 helper 时 OpenSSH `-tt` 回退 |
| E2B staging | `write_atomic`（私有 `.girder-*.tmp` + rename） |
| E2B PTY | `pty.PTY/Start|SendInput|Resize` |
| E2B mount | `try_mount` / `E2BMount` 工具链挂载（无密钥 → None） |

## 对齐现状

- 包级「可不做 / 未完全对齐 / 完成计划」：[package-scope-and-plan.md](./package-scope-and-plan.md)
- 功能点路径对照：[dsh-girder-alignment.md](./dsh-girder-alignment.md)
- 上游事件契约：[event-inventory.md](./event-inventory.md)
