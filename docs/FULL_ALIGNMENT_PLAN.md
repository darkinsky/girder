# 完全对齐方案（B 口径）

目标：行为/语义与 DSH 稳定区后端同构。缺依赖 fail-closed，不伪造成功。

## 范围

**必做**：会话/子代理投影、loop 边角、ZIP 全量、prompt 全文金样、gateway 词表/reconnect、SSH confine+TLS 流、E2B Fs/PTY。

**范围外**：Cordis JS 内核、`apps/web|desktop` 重写、Node `ssh-helper-runtime` 源码移植。

## 分期

| Phase | 主题 | 状态 | 验收 |
|---|---|---|---|
| P1 | `subagent/descriptor` + `subagent`/`subagentTiming` 投影 | **进行中→已接线** | spawn/fork 写 descriptor；state 有两 key |
| P2 | preStep `Clear` / 空批 / answered-route | **进行中→已接线** | `Clear` 首步不调模型；摘要用最新 assistant 路由 |
| P3 | ZIP 全量 + prompt 全文金样 | **完成** | `session.v4.jsonl`+header/`subagents`/`media`/`files`/`attachments-missing.txt`；`mounted_toolset_full_prompt_matches_dsh_prose` |
| P4 | Gateway 词表 / reconnect 全量快照 | **完成** | `RemoteError::wire_code`→`gateway/*`/`remote-access/denied`；cancel→`gateway/cancelled`；control 全量；workspace/session follow 首帧 baseline；subagent `childSessionId` |
| P5 | SSH `sandbox` RPC + TLS-PSK 流 | **完成** | `SshSandbox::confine`；`HelperConnection::connect_stream` TLS-PSK；无 helper fail-closed |
| P6 | E2B FsVersion/chmod/前缀 + PTY ladder | **完成** | `canonical_path`/`dsh-version`/`{cwd}/.dsh-e2b`；`withLock`+createIfAbsent；`process.Process` Start/Connect/Update/SendSignal |
| P7（可选） | SQLite 事件权威 + 内核沙箱 | **完成（opt-in）** | `GIRDER_SESSION_SQLITE`→`SqliteSession` 事件权威；`launch_argv` 无 bwrap/landlock 则 fail-closed |

## 完成定义

`PROJECT_STATUS` §4 中上述域全部 `correct`（或「缺依赖 fail-closed 且语义对齐」）；官方 WebUI dist 主路径回归通过。
