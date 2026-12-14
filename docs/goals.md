# 项目目标与范围

Girder 是 [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness)（`dsh`）稳定区后端的 Rust 重写：接官方 Web UI、跑主 Agent，工具 / 提示词 / 会话行为与上游稳定区一致。

参考实现：`/data/workspace/github/deepseek-harness`（对齐基线约 `0.2.3-alpha.2`）。

**对齐现状与源码核验结论**见 [PROJECT_STATUS.md](./PROJECT_STATUS.md)（唯一入口）。

## 目标

1. **可联官方 Web UI**：`girder serve --dist-index <upstream>/apps/web/dist/index.html` 能创建会话、流式回答、调用文件与 shell 工具、取消与恢复。
2. **模型可见行为对齐**：系统提示含身份、已挂载工具指引，以及工作目录 / 沙箱 / 审批等运行时上下文；稳定区工具名与执行路径对齐，缺后端时明确拒绝，不伪造成功。
3. **会话与宿主可重启**：会话、定时任务、设置可在进程重启后恢复；JSONL 与 SQLite 均可作为持久化后端。
4. **网关与协议可用**：Remote / mux / peer 准入与上游词表兼容，便于接官方客户端。
5. **测试基线不退化**：`cargo test -p girder-core -p girder-cli -p girder-rpc` 失败集合不扩大（已知 PTY / 并行噪声单独记录）。

度量是真实请求里模型和 Web UI 能观察到的行为，不是源码行数相同。

## A / B 口径

- **A**：上述五条满足；「仍不移植」写明；缺后端 fail-closed 算满足。
- **B**：在 A 之上抬终态子集（FTS5、capability、OTLP feature、OAuth、ConPTY、OS picker、PTC 池、plugin_hot、外部 subagent、ZIP 导出、SSH/E2B 等）。P0–P4 与 SSH/E2B 深对齐已关门，见 [PROJECT_STATUS.md](./PROJECT_STATUS.md)。

## 范围内

- 上游 `packages/*/*` **稳定区**后端能力（agent loop、tools、session、LLM、fs/shell/web/jobs、schedule、MCP/LSP、plan/compaction、gateway、credentials、bridge ACP/SDK 等）。
- 进程内 subagent；外部 CLI 适配器（feature-gated）。
- `packages/web` 所指的模型侧网页搜索与抓取（不是浏览器 UI）。

## 仍不移植 / 范围外

| 项 | 说明 |
|---|---|
| `packages/client`、`apps/web`、`apps/desktop` | 浏览器 UI / 桌面壳（可用 `--dist-index` 挂载上游产物） |
| `packages/experimental`、`packages/test-support` | 实验与测试支撑 |
| Cordis JS 内核 / HMR 原语 | **不移植**；Girder 原生动态插件宿主等价覆盖 |
| slash input-*（客户端 UI） | 范围外 |
| 无凭证 / 无二进制时伪造成功 | 禁止；一律 fail-closed |
| Node `ssh-helper-runtime` 本体 | 不移植；OpenSSH + helper RPC / E2B REST+envd |

## 验收清单

```text
CARGO_TARGET_DIR=/tmp/girder-cargo-target CARGO_BUILD_JOBS=1 \
  cargo test -p girder-core --lib -j 1
CARGO_TARGET_DIR=/tmp/girder-cargo-target CARGO_BUILD_JOBS=1 \
  cargo test -p girder-rpc -p girder-cli -j 1
CARGO_TARGET_DIR=/tmp/girder-cargo-target \
  cargo test -p girder-core --test subagent_tools -j 1

scripts/webui-smoke.sh <dsh>/apps/web/dist/index.html
```

## 相关文档

- [PROJECT_STATUS.md](./PROJECT_STATUS.md) — 对齐总览与源码核验
- [event-inventory.md](./event-inventory.md) — 上游事件契约
