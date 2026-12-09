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

## 范围内

- 上游 `packages/*/*` **稳定区**后端能力（agent loop、tools、session、LLM、fs/shell/web/jobs、schedule、MCP/LSP、plan/compaction、gateway、credentials、bridge ACP/SDK 等）。
- `packages/web` 所指的模型侧网页搜索与抓取（不是浏览器 UI）。

## 范围外

| 项 | 说明 |
|---|---|
| `packages/client`、`apps/web`、`apps/desktop` | 浏览器 UI / 桌面壳 |
| `packages/experimental`、`packages/test-support` | 实验与测试支撑 |
| Cordis host / 动态插件运行时 | 架构上不移植；相关能力 fail-closed |
| 厂商 OAuth 授权页、Office Kit 二进制引擎、Windows ConPTY、OTLP exporter 等 | 按部署能力拒绝，不伪造 |

## 对齐现状

按功能点对照双方源码路径与状态，见 [dsh-girder-alignment.md](./dsh-girder-alignment.md)。

上游事件契约清单见 [event-inventory.md](./event-inventory.md)。
