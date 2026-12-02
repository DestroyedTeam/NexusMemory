# Nexus Memory v2：次世代实时跨 Harness 统一记忆与调制解调层 — 全面调研与架构规划

> **日期**：2026-11-27  
> **状态**：架构调研与总体设计规划（Design & Research Blueprint — 尚未开始编码）  
> **前置基线**：Nexus Memory v0.0.1（25 Harness / 23 全双向确定性离线迁移引擎）已就绪，将长期保留为**保底迁移工具、冷启动导入器、灾备回滚工具与差分测试基准（Oracle）**。  
> **目标**：从“离线批处理搬运工具”跃迁为 **0 AI 介入、极致性能、跨 macOS / Windows / Linux 的实时单源真相（Single Source of Truth）调制解调层（Modem / Adapter Platform）**，统一承载 **Projects、Section Groups、Sessions（DAG）、Skills、MCPs、Plugins 与 Scheduled Tasks**，并提供严格的 **FIFO 排他会话写入锁与实时并发冲突拦截**。

---

## 0. 核心结论先览（Executive Summary）

基于 v0.0.1 中登记的 **25 个迁移 target / lane 标识** 的真实存储引擎、运行时缓存、Plugins、Scheduled Tasks 机制，以及 macOS / Windows / Linux 三大操作系统用户态文件系统与 IPC 机制的深度调研，得出 **5 条决定成败的核心架构结论**：

1. **不能迷信“纯 FUSE 一刀切”**：调研发现近半数主流 Harness（Codex `state_5.sqlite`、T3 Code `statev2.sqlite`、Cursor `state.vscdb`、WorkBuddy `workbuddy.db`、Antigravity `conversation_summaries.db`、Warp `warp.sqlite`、Goose/Kiro/Zed/新版 OpenCode SQLite）核心依赖 **SQLite WAL 模式（`-wal` + `-shm` mmap 共享内存 + 字节范围锁）** 甚至运行期 Electron/Rust 内存状态机。SQLite 官方明确说明 WAL 不支持跨主机 network filesystem；这不能外推为“所有本地 FUSE 都会损坏”。任何虚拟文件系统必须通过该 harness 实际使用的 SQLite VFS、mmap/shared-memory、文件锁、原子 rename、fsync 与并发测试，否则不允许承载活库。
2. **正确解是“统一本地高性能守护进程（`nexusd`）+ 三模态混合调制解调层（Hybrid Modem Plane）”**：
   - **模态 A（按需虚拟文件系统 VFS）**：专用于 **单会话单文件（JSONL/JSON）** 及 **Skills/资源目录**，读时按需零冗余投影，写时内核态拦截并发并返回 `-EBUSY`（Linux 原生 FUSE3；macOS（FSKit 版本门槛待实机确认） 原生 FSKit / 旧版纯 Rust `nfsserve` 零内核扩展回退；Windows WinFsp / ProjFS）。
   - **模态 B（零驱动实时增量同步 + CoW 物化投影 + SQLite WAL CDC / 原生 RPC 桥）**：**Day-1 全平台开箱即用，无需安装任何内核驱动**；采用 **惰性/轮次边界投影**（消除 N 倍 token 写放大）与 APFS/Btrfs/ReFS **写时复制 Reflink**（零磁盘冗余）；对 SQLite 类 Harness 保持本地 SSD 原生落盘，通过 WAL 增量监听 + 原生控制面（Codex `app-server` / T3 Code API / OpenCode API / ACP）或安全短事务双向同步。
   - **模态 C（主动控制面拦截：Hooks / ACP Proxy / CLI Shim）**：解决“文件写入前拦截并发”的关键。如果只靠文件监听，第二个 Harness 已经把请求发给 LLM、烧完 Token 甚至改完代码才发现冲突；而利用 Claude Code / Codex / Gemini CLI / Antigravity / Windsurf / Cline / Roo / Kiro / Pi / DSH 的 **原生阻塞 Hook**（如 `UserPromptSubmit` / `PreToolUse` 返回 `exit code 2`）以及 ACP 代理，可在 **< 1 ms 内、调用 LLM 之前直接阻断冲突**。
3. **三层纵深防御的 FIFO 排他会话锁**：
   - **细粒度**：按 `canonical_session_id` 独立加锁，支持 **多读者并发观察 + 单写者排他**；不同 Session、以及同一父 Session 派生的多个并发 Subagent 互不阻塞。
   - **严格 FIFO + 策略分化**：交互式并发操作采用 **FIFO 先占先得 + 冲突立即拒绝（`FAIL_FAST_REJECT`）**，并返回持锁者信息与三种安全选项（等待 / 只读观察 / 显式 Fork 为独立子分支 `S'`）；绑定会话的定时任务采用 **有界 FIFO 队列 / 延迟 / 新建独立会话**，绝不与人类活跃轮次撞车。
   - **防死锁与防僵尸写**：Lease TTL 心跳 + OS `(PID, proc_start_time)` 进程存活核验（免疫 PID 复用）+ 单调递增 **Fencing Token (`u64`)** + 未 Hook 的 GUI 客户端越权写入 **自动隔离至 Conflict 冲突分支**（永不污染主分支）。
4. **Scheduled Tasks 必须坚持“单激活执行器（Single-Active-Executor）”原则**：若把同一个定时任务同时启用投影到 5 个 Harness，到点将触发 **5 倍重复执行（Thundering Herd）**、烧毁 5 倍 Token 并导致 Git 冲突。Nexus 统一保存规范调度定义，通过 **集中调度器 `nexus-scheduler`（对接 `launchd` / `systemd` / Windows Task Scheduler）** 或 **单一指定 Harness 激活 + 其余 Harness 只读/禁用影子投影** + `(schedule_id, slot_ts)` 幂等账本彻底杜绝重复执行。
5. **技术栈与产品形态**：本稿建议评估 Rust 作为核心 daemon 的首选候选；体积、RSS、解析倍率、Hook 延迟与跨平台绑定成熟度都是待测假设，不是已验证 SLA。**产品形态采用“后台常驻服务 `nexusd` + 毫秒级 Hook/CLI 二进制 `nexus` + 轻量系统托盘 / Tauri v2 控制台”三层解耦架构**，在 macOS 上以签名 `.app` 包同时承载菜单栏应用与 Apple FSKit 扩展。

---

## 第一部分：25 个迁移 target / lane 的能力盘点

本盘点覆盖 Nexus Memory v0.0.1 `SUPPORTED_TARGETS` 中全部 **25 个 target 标识**（根据 repo target 清单及已链接的公开官方文档；私有 schema/运行行为仍须按版本做 E2/E3 取证），聚焦于用户要求的 **四大核心维度**：
1. 实时存储介质、并发读写与运行期缓存/重载机制；
2. Projects / Section Groups / Sessions（含分支与子代理）管理方式；
3. Skills / MCPs / Plugins & Hooks 管理方式；
4. Scheduled Tasks（定时任务 / 自动化 / 会话循环）管理方式。

### 1.1 按待验证的底层存储与运行时机制分组

在设计实时适配层之前，必须按**物理 I/O 行为**而非品牌名对 25 个 Harness 进行严格分类：

| 类别 | 运行时存储特征 | 包含的 Harness | 实时接入可行性 | 核心工程陷阱 |
|---|---|---|---|---|
| **Class I：单会话单文件（Append-Only / JSONL / JSON）** | 每个 Session 独立落盘，无共享活库；CLI 启动或 `/resume` 时读取，运行期追加 | Claude Code CLI、Codex CLI (Rollout 部分)、Pi、DSH (JSONL模式)、Gemini CLI、OpenCode (分片存储)、Cline/Roo、Continue、Amp、Trae、Windsurf Cascade、Aider、Claude Desktop 3P (Chat/Cowork `audit.jsonl`) | **极高**（同时适合 **VFS 按需投影** 与 **零驱动增量 Tail 同步**） | 部分工具仅在启动/切换时扫盘；部分工具（如 Aider）全量重写文件而非追加；严格要求 role 交替与 `call_id` 配对 |
| **Class II：SQLite + JSONL 混合架构** | 元数据/项目/Section/定时任务在 **WAL SQLite** 中，正文在独立 JSONL/JSON 文件中 | OpenAI Codex CLI/App (`state_5.sqlite` + `sessions/*.jsonl[.zst]`)、Tencent WorkBuddy (`workbuddy.db` + `projects/*/*.jsonl`)、Google Antigravity (`conversation_summaries.db` + `brain/*/transcript.jsonl`)、Claude Desktop 3P Code (`claude-code-sessions/*.json` + `~/.claude/projects/*.jsonl`) | **高（需双通道）**：正文走文件通道，元数据走本地 SSD SQLite WAL CDC / 原生 RPC | **禁止把 SQLite 放上 FUSE/NFS**；必须遵守双键一致性（如 3P Code 的 `cliSessionId` + `encodedProjectDir`）和 Codex 的 `thread-writer-locks/` |
| **Class III：纯 SQLite / 运行期强内存缓存 GUI 应用** | Electron / Rust 桌面服务端长期持有 SQLite WAL 连接并在内存缓存完整投影/UI状态 | T3 Code (`statev2.sqlite` 事件溯源服务)、Cursor (`state.vscdb` Electron 内存缓存)、Warp (`warp.sqlite` macOS App Group 沙盒)、Goose (新版 SQLite)、AWS Kiro (CLI v3 本地 SQLite)、Zed (`threads.db` SQLite + ACP)、新版 OpenCode (`opencode.db`) | **中高（禁盲写活库）**：优先走 **原生本地 API/RPC/ACP**；无 API 且 GUI 运行时必须暂存待重载或经 MCP/扩展桥接 | Cursor 运行期会用内存状态覆盖外部 SQLite 修改；Warp 位于 macOS `Group Containers` 沙盒路径；T3 Code 需同步推进 `orchestration_events` 序列号与投影表 |
| **Class IV：离线导出 / 强账号云端托管边界** | 无本地可写会话存储，需 Web 导出或厂商账号 OAuth 托管 | ChatGPT Export (`chatgpt-export`)、Anthropic Hosted Cloud (`claude-cloud-hosted`) | **不纳入本地实时挂载**（明确标注边界：仅支持显式导入/拉取或只读归档） | 严禁冒充本地 API-Key 网关可写目标；不窃取/复用账号 Cookie/OAuth |

---

### 1.2 25 Harness 四维全景能力与机制矩阵

> **图例说明**：  
> - **Hook 阻断**：是否原生支持在 LLM / Tool 执行前以退出码/RPC 同步阻断（`Pre-LLM` = 提交 Prompt 前可阻断，`Pre-Tool` = 工具调用前可阻断，`ACP/RPC` = 协议层拦截，`Shim` = 需 CLI 包装器或 VFS 拦截）。  
> - **定时任务类型**：`S1` 独立持久化定时（每次新会话）、`S2` 会话内绑定循环/唤醒、`S3` 事件/Webhook 触发、`S4` 仅云端托管、`无` 无原生调度器。

| # | Harness / Lane | 实时存储介质 & 热重载特性 | Projects / Section Groups / Sessions 管理 | Skills / MCPs / Plugins & Hooks | Scheduled Tasks（定时任务）机制 | 并发拦截能力 |
|---|---|---|---|---|---|---|
| 1 | **Claude Code CLI** (`claude-code`) | `~/.claude/projects/<encoded-cwd>/<uuid>.jsonl` 追加 JSONL；启动/`--resume` 时加载 | **Project**: 编码路径目录 + `CLAUDE.md`；**Section**: 无原生；**Session**: UUID JSONL（`parentUuid` 链 + subagent JSONL） | **Skills**: `~/.claude/skills` + `.claude/skills`；**MCP**: `~/.claude.json` + `.mcp.json`；**Plugins**: `~/.claude/plugins/`（声明式+Hook市场）；**Hooks**: `settings.json` | **`S2` `/loop`**（会话内轮询，上限 30 天，`loop.md` 定制）；**`S1` `~/.claude/scheduled-tasks/<name>/SKILL.md`**（本地任务配置）；另有 `S4` Cloud Routines | **极强（`Pre-LLM`）**：`UserPromptSubmit` & `PreToolUse` **Exit 2 直接阻断**；`Stop` 释放锁 |
| 2 | **Claude Desktop 3P — Chat** (`claude-desktop-3p-chat`) | `Claude-3p/local-agent-mode-sessions/<dev>/<org>/local_<uuid>/audit.jsonl` + `local_<uuid>.json` sidecar | **Project**: 无（轻量对话模式）；**Section**: 无；**Session**: `mode=chat` 目录 + sidecar JSON | 共享 `~/.claude/skills`；**MCP**: `Claude-3p/claude_desktop_config.json`；**Plugins**: `plugin-mcp-auth/` + `configLibrary/` | **`S1` Desktop Local Scheduled Tasks**（需本机唤醒且 Desktop 打开，任务定义落盘本机） | **中（VFS/文件 + Desktop 侧边栏检测）** |
| 3 | **Claude Desktop 3P — Cowork** (`claude-desktop-3p-cowork`) | 同上目录结构（`mode=cowork`），含 `audit.jsonl` / 内嵌 `.claude/projects` + `uploads/` + `outputs/` + `.claude/todos/` | **Project**: `userSelectedFolders` 绑定本地目录；**Section**: 无；**Session**: 独立 VM/进程沙盒会话，绝不可与 Code 混链 | 同上；支持 Cowork 独立开关 `skillsEnabled` / `pluginsEnabled` / `memoryEnabled` | **`S1` Desktop Local Scheduled Tasks**（可访问本地授权目录与 MCP） | **中（VFS/文件 + 进程锁检测）** |
| 4 | **Claude Desktop 3P — Code** (`claude-desktop-3p-code`) | 双键存储：`Claude-3p/claude-code-sessions/.../local_<uuid>.json` 索引 + `~/.claude/projects/<encoded-cwd>/<cliSessionId>.jsonl` 正文 | **Project**: `cwd`/`originCwd`/`encodedProjectDir`；**Section**: 无；**Session**: 支持 `spawnedFrom` / `startChain` 子代理血缘 | 继承 Claude Code CLI Skills/Plugins/Hooks + Desktop 3P `claude_desktop_config.json` | 共享 Claude Code `/loop` + Desktop 本地定时任务 | **极强（`Pre-LLM`）**：底层驱动 Claude Code CLI，复用 `UserPromptSubmit` Exit 2 钩子 |
| 5 | **OpenAI Codex CLI** (`codex-cli`) | `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl[.zst]` + `session_index.jsonl` + `state_5.sqlite` (WAL) + `thread_history_1.sqlite` + `thread-writer-locks/` | **Project**: `state_5.sqlite` (`projects`, `project_roots`)；**Section**: `thread_sections`（独立多对多边，如 *Destruction Era*）；**Session**: `threads` + `thread_spawn_edges` | **Skills**: `~/.codex/skills`；**MCP**: `~/.codex/config.toml` (`[mcp_servers.*]`)；**Plugins**: `.codex-plugin/plugin.json` + `~/.codex/plugins/`；**Hooks**: `config.toml`/`hooks.json` | CLI 侧以 `codex exec` + OS cron/CI 为主；持久化调度在 Codex App / `goals_1.sqlite` & `queue_1.sqlite` | **极强（`Pre-LLM`）**：支持 `UserPromptSubmit`/`PreToolUse`/`Stop` Hook + 原生 `thread-writer-locks/` |
| 6 | **OpenAI Codex App** (`codex-app`) | 与 Codex CLI 共享 `~/.codex` + `state_5.sqlite` + `codex app-server`（JSON-RPC over stdio/WS）内存状态 | 同上；额外维护侧边栏 `sections`（source-qualified `itemKeys`: `codex:`/`chatgpt:`）与 `projects` 分离 | 同上；支持 `externalAgentConfig/detect & import`（仅 Claude/Cursor） | **`S1` / `S4` Codex App Scheduled Tasks / Automations**（本地唤醒或云端沙盒定时运行，每次新线程） | **极强（`Pre-LLM` + `RPC`）**：`app-server` 协议 + Hooks + `thread-writer-locks/` |
| 7 | **Google Antigravity** (`antigravity`) | `~/.gemini/antigravity/conversation_summaries.db` (WAL+FTS) + `brain/<conv-id>/.system_generated/logs/transcript.jsonl` + `transcript_full.jsonl` + artifacts | **Project**: `project_id` + `workspace_uris` + `~/.gemini/config/projects/`；**Section**: `group_id`；**Session**: `conversation_parents` (`nesting_depth`, `parent_conversation_id`) | **Skills**: `~/.gemini/config/skills/` + `.agents/skills`（**必须 copy/CoW，部分路径忽略 symlink**）；**MCP**: `~/.gemini/config/mcp_config.json`；**Plugins & Hooks**: `~/.gemini/config/plugins/` + `hooks.json` | **`S1` `/automation`**（`~/.gemini/config/sidecars/<id>/sidecar.json`，每次开全新会话）；**`S2` `/schedule`**（唤醒当前会话、保留上下文） | **强（`Pre-Tool`/Hook + `sidecar` 控制）**：`hooks.json` 拦截 + transcript VFS/tail |
| 8 | **T3 Code** (`t3code`) | `~/.t3/userdata/statev2.sqlite` (WAL，完整事件溯源：`orchestration_events` + `orchestration_v2_projection_*` + FTS5) + `server-owner.sqlite`；Node/Electron 常驻内存服务 | **Project**: `projection_projects`（含 scripts/worktree/tracked_folders）；**Section**: `tags` + `task_folders`；**Session**: 线程+Run+Node+TurnItem+`lineage` 子代理树，支持多 Provider 绑定 | **Skills**: `~/.t3/skills` + 透传底层 Provider；**MCP**: `settings.json` + 内置 `t3-code` MCP 控制面；**Plugins/Workflows**: `workflow_hooks` + `workflow_triggers` | **`S1`/`S2`/`S3` 极其完备**：`scheduled_tasks` 表支持 `interval` / `fixed_time` / `once` / `webhook`（含 HMAC 验签、过滤器、防重放去重），显式区分 `bindToCurrentThread` 与 `freshSession` | **极强（`RPC/控制面` + 底层 Provider Hook）**：通过本地控制面/API + 底层 Provider Hook 协同锁 |
| 9 | **Cursor** (`cursor`) | Electron/VSCode `User/globalStorage/state.vscdb` (SQLite `cursorDiskKV`: `composerData:*` + `bubbleId:*`)，**运行期强内存缓存** | **Project**: `workspacePath`（本地）+ 云端 Cursor Projects（协调者/侧聊/任务板）；**Section**: 无本地原生；**Session**: Composer + Bubble 列表 | **Skills**: `.cursor/skills/` + `~/.cursor/skills/`；**MCP**: `.cursor/mcp.json`；**Plugins**: VS Code `.vsix` + Agent Plugins（rules/commands/hooks） | **`S3`/`S4` Cursor Cloud Automations**（`cursor.com/automations`，cron/Webhook/GitHub/Slack/Linear/PagerDuty 触发云端沙盒） | **弱（GUI 闭源内存缓存）**：依赖 Agent Hook（若配置）+ 写时隔离（Conflict Quarantine）+ 关闭/空闲同步 |
| 10 | **Tencent WorkBuddy** (`workbuddy`) | `~/.workbuddy/workbuddy.db` (WAL) + `projects/<encoded-cwd>/<id>.jsonl` + `sessions/*.jsonl` + `wbipc/` | **Project**: `workspaces` + `spaces`；**Section**: `space_folders` + `group_id` / `group_title`；**Session**: `sessions` 表 + JSONL（`<user_query>` 包装） | **Skills**: `~/.workbuddy/skills` + `local_skills` 表 + `skill_cloud_sync_ledger`；**MCP**: `mcp.json` + `mcp-tool-list.json`；**Plugins**: `plugins/` + `extension-registry/` + `connectors/` | **`S1`/`S2` 原生极强**：`workbuddy.db` 内置 `automations`, `automation_runs`, `automation_runtime_state`, `automation_delivery_outbox`；CodeBuddy CLI 支持 `/loop` (`CronCreate/List/Delete`) | **中强（`wbipc`/文件 + DB WAL 监控 + CodeBuddy Hook）** |
| 11 | **OpenCode** (`opencode`) | 传统分片 `~/.local/share/opencode/storage/{session,message,part}` JSON **及** 新版 SQLite (`opencode.db`) + 本地 HTTP Server API | **Project**: `projectID` + `directory`；**Section**: 无原生；**Session**: `Session.Info`（`parentID` + `fork{sessionID, boundary}`）+ 结构化 parts | **Skills**: `~/.config/opencode/skills` + `.opencode/skills`；**MCP**: `opencode.json[c]` (`mcp` 字段，支持 MCP Events)；**Plugins**: JS/TS 插件生态 | **`S1`/`S3`**：内置 automation 端点 + MCP Events 推送 + `opencode-scheduler`（封装 OS `launchd`/`systemd`/`schtasks` 调 `opencode run`） | **强（`Plugin Hook` + 本地 HTTP API）** |
| 12 | **Pi Coding Agent** (`pi`) | `~/.pi/agent/sessions/<cwd-slug>/*.jsonl`（**原生单文件树状 DAG JSONL** `id`/`parentId`，v3 schema） | **Project**: 按 `cwd` 分目录 + 项目级 `.pi/`；**Section**: 无原生；**Session**: 单文件支持多分支 `/tree`、`/fork`、compaction | **Skills**: `~/.pi/agent/skills` + `.pi/skills`；**MCP**: 通过扩展支持；**Plugins**: Pi Packages（npm/git TypeScript 扩展，可挂全生命周期 Hook） | 核心无内置，通过社区 TS 扩展包支持定时触发（`S1`/`S2`） | **极强（`Pre-LLM`）**：原生 TypeScript 扩展生命周期拦截 + 单文件 VFS |
| 13 | **Gemini CLI** (`gemini-cli`) | `~/.gemini/tmp/<slug>/chats/session-*.json` + `.project_root` + `projects.json` | **Project**: SHA-256 `projectHash` + `projects.json`；**Section**: 无原生；**Session**: 单 JSON 文件 + 可选 Git 影子检查点 | **Skills**: `~/.gemini/skills`；**MCP**: `~/.gemini/settings.json` (`mcpServers`)；**Plugins/Hooks**: `gemini extensions` 打包命令/技能/MCP/子代理 + `settings.json` 钩子 (`BeforeTool`/`AfterTool`/`startup`) | 本地依赖扩展/工作流/OS cron 触发（`S1`），个人向逐步与 Antigravity CLI 融合 | **强（`Pre-Tool` Hook + 单文件 VFS）** |
| 14 | **Warp / Oz Agent** (`warp-oz`) | macOS `Group Containers/2BBY89MBSN.dev.warp/.../warp.sqlite` (WAL) + `~/.warp/sessions/*.json`；运行期常驻 SQLite | **Project**: `projects` + `workspaces` + `project_rules`；**Section**: `folders` + `tab_groups`；**Session**: `agent_conversations` + `ai_queries` + `agent_tasks`；云端 Oz 支持 `parent-run-id` 编排树 | **Skills**: `~/.warp/skills` + 扫描跨 Harness 技能目录；**MCP**: `warp.sqlite: active_mcp_servers` + `.mcp.json`；**Plugins**: Warp Drive Workflows/Prompts/Rules | **`S1`/`S4` Oz Scheduled Agents**（cron 定时触发，每次启动全新会话；云端独立运行） | **弱（macOS Group Container 沙盒 + 闭源客户端）**：依赖只读 WAL CDC + 冲突隔离 + Oz API |
| 15 | **Windsurf (Cascade)** (`windsurf`) | `~/.codeium/windsurf/cascade/<id>.json` + IDE 内部状态 | **Project**: `workspace` + `.windsurfrules` + Workflows；**Section**: 无原生；**Session**: Cascade step 列表 | **Skills**: `~/.windsurf/skills` + `.windsurf/skills`；**MCP**: `~/.codeium/windsurf/mcp_config.json`；**Plugins/Hooks**: VS Code 扩展 + `hooks.json` (pre/post hooks) | 主要通过 Workflows / 扩展或外挂后台任务（`S1`） | **中强（`hooks.json` + VFS/文件监控）** |
| 16 | **Cline / Roo Code** (`cline-roo`) | `~/.cline/tasks/<ts>/api_conversation_history.json`（及 VS Code globalStorage）+ Git 检查点 | **Project**: 绑定当前 VS Code 工作区；**Section**: 无原生；**Session**: Task 目录（含严格交替对话 + UI 状态） | **Skills**: `.cline/skills` / `.roo/skills`；**MCP**: `cline_mcp_settings.json` / `.roo/mcp.json`；**Plugins/Modes/Hooks**: 自定义 Modes + Pre/Post Hooks | **`S1` Roo Scheduler**（VS Code 扩展提供本地/定时任务调度） | **中强（Pre-op Hook + 单任务目录 VFS）** |
| 17 | **DeepSeek Harness (DSH)** (`dsh`) | `~/.dsh/sessions/` append-only 事件流 JSONL/zstd (V4 权威优先于 V2) 或 SQLite 插件 | **Project**: `Workspace` 一等实体（校验 `cwd`）绑定有序 Session 列表；**Section**: 无原生；**Session**: 事件溯源日志 + `parentSession` 子代理边 | **Skills**: `~/.dsh/skills`；**MCP**: 插件化接入；**Plugins**: **Cordis "万物皆插件"** TS 架构（全生命周期 Hook + 存储可插拔！） | **`S2` `@deepseek-ai/dsh-experimental-schedule-bundle`**（`schedule_create/list/edit`，在目标会话内持久化定时执行） | **极强（原生 Cordis 持久化/钩子插件！）**：可直接编写原生 Nexus-DSH 插件 |
| 18 | **AWS Kiro (CLI / IDE)** (`kiro`) | `~/.kiro/` 本地 per-dir SQLite DB + CLI `.jsonl` / V3 ZIP / 2.x JSON 归档；客户端经 ACP 通信 | **Project**: 仓库 `.kiro/`（Specs/Steering）+ Web 仓库分组；**Section**: 无本地原生；**Session**: 区分主会话、Tangent/Rewind/子代理派生会话与 Workflow 步骤树 | **Skills**: `~/.kiro/skills` + `.kiro/skills`；**MCP**: `~/.kiro/settings/mcp.json` + Powers；**Hooks**: Agent Hooks（文件保存/创建/Git pre-commit 触发） | **`S1`/`S3` Kiro Web Automations**（最多 5 条调度克隆仓库跑沙盒提 PR）+ **`S1` `kirocrew cron`**（`--every` / `--at` / cron） | **强（`ACP` 通信层 + Agent Hooks + DB CDC）** |
| 19 | **Sourcegraph Amp** (`amp`) | `~/.local/share/amp/threads/T-<uuid>.json`（本地）+ Sourcegraph 云端 Spaces | **Project**: `env.initial.cwd` + 企业 Spaces；**Section**: 无本地原生；**Session**: 线程 JSON | **Skills**: `~/.config/amp/skills`；**MCP**: `~/.config/amp/settings.json`；**Plugins**: IDE 扩展 + Deep Search | **`S4` Agentic Batch Changes**（企业级跨仓批量自动化） | **中（CLI Shim + 单文件 VFS）** |
| 20 | **ByteDance Trae** (`trae`) | `~/.trae/trajectories/*.json` + IDE 内部工作区状态 | **Project**: `workspace` + SOLO 模式工作区；**Section**: 无原生；**Session**: Trajectory JSON | **Skills**: `~/.trae/skills`；**MCP**: `~/.trae/mcp.json`；**Plugins**: VS Code 扩展 + 自定义 SOLO Agent | **`S1` 原生 Automated Tasks 面板**（自然语言创建定时/自动后台任务、配置输出目录与运行历史） | **中（文件监控 + IDE 扩展/冲突隔离）** |
| 21 | **Goose (Block)** (`goose`) | `~/.local/share/goose/sessions/`（新版迁移至 **SQLite** + 兼容旧 `.jsonl`） | **Project**: `working_dir`；**Section**: 无原生；**Session**: 支持 resume/fork | **Skills**: `~/.config/goose/skills`；**MCP**: **全 MCP 原生架构**（`~/.config/goose/config.yaml` 中一切工具皆 MCP Extension） | **`S1` 原生调度器 + Recipes**（`recipe.yaml` + `goose schedule` / `--schedule-id` / Temporal 或内置 cron） | **强（CLI Shim + SQLite WAL + MCP 原生接入）** |
| 22 | **Continue (`cn`)** (`continue`) | `~/.continue/sessions/<uuid>.json` + `sessions.json` 索引（全量覆盖写） | **Project**: `workspaceDirectory`；**Section**: 无原生；**Session**: JSON 历史（fork 复制前缀，无原生 parent 指针） | **Skills**: 有限；**MCP**: `.continue/mcpServers/` + `config.yaml`（Agent 模式可用）；**Plugins**: IDE Context Providers / 自定义 Slash 命令 | 无原生定时任务（交互式按需执行） | **中（CLI Shim + 单文件 VFS）** |
| 23 | **Zed / ACP** (`zed`) | `~/.local/share/zed/` 本地 SQLite (`db/0-stable/threads.db`) / `threads/*.json`；External Agents 经 **ACP** 通信 | **Project**: 按 Worktree/项目分组；**Section**: 无原生；**Session**: Zed Agent 线程 vs ACP 外部代理线程 vs 终端线程 | **Skills**: `~/.agents/skills` + `<wt>/.agents/skills`（扁平无嵌套、需信任工作区）；**MCP**: `settings.json: context_servers`（支持热重载！）；**Plugins**: Rust/WASM 扩展 | 无原生 Agent 定时任务（仅有本地 Tasks / 外部包装） | **极强（对 ACP 路径：`nexus-acp-proxy` 直接在 `session/prompt` 拦截！）** |
| 24 | **Aider** (`aider`) | 项目根目录 `.aider.chat.history.md`（纯 Markdown 追加/重写）+ Git 提交历史 | **Project**: 当前 Git 仓库根；**Section**: 无；**Session**: 单文件 Markdown 历史 | 无原生 Skills / MCP / Plugins（纯 CLI 工具） | 无原生定时任务（依赖 shell/OS cron） | **中（CLI Shim + VFS 单文件锁）** |
| 25 | **ChatGPT Export & Claude Code Cloud** | 离线 ZIP/JSON 导出 / Anthropic 托管云环境（需 `claude.ai` 认证） | ChatGPT 含完整树状 `mapping` DAG + Projects/Sections；Claude Cloud 含 Coordinator→Worker 线程 + Library | 云端独立 Connector / Account Skills（不读本地 `.claude`） | Claude Cloud Routines (`S3`/`S4`)；ChatGPT Scheduled Tasks (`S4`) | **边界外（非本地可挂载目标）**：由 v0.0.1 导入器 / 显式拉取桥接，绝不伪装实时双向挂载 |

---

## 第二部分：实时“调制解调层”可行性论证与总体架构

### 2.1 为什么“单一纯 FUSE 虚拟文件系统”必然撞墙？

用户设想的“各 Harness 从 Nexus Memory 实时加载、本地只存一份”的愿景极其准确，但在工程落地上，必须直面 **三大物理现实约束**，否则必然做出“四不像”或引发静默数据损坏：

#### 陷阱 1：WAL 活库不能跨主机共享；虚拟文件系统必须逐项验证
正如我们的实测与 SQLite 官方架构所证明：
- 现代 Harness（Codex、T3 Code、Cursor、WorkBuddy、Antigravity、Warp、Goose、Kiro、Zed、新版 OpenCode）几乎全部以 **SQLite WAL 模式**运行。
- WAL 模式强依赖 `-shm` 文件的 **内核共享内存映射（`mmap MAP_SHARED`）**、4KB 页级随机读写、`fsync` 严格写序以及 POSIX `fcntl` / Windows `LockFileEx` 字节范围锁。
- 如果在用户态 FUSE/NFS 上动态合成或拦截一个虚拟 `.sqlite` 文件：
  1. 无法在二进制 4KB B-Tree 页层安全地把“其他 Harness 的 JSONL 变更”实时注入另一个正在 `mmap` 该 SQLite 文件的进程内存页缓存中——这会瞬间触发 **`SQLITE_CORRUPT`**；
  2. 就算只是拦截写操作，整库返回 `-EBUSY` 会导致整个 T3 Code / Cursor / Codex App 崩溃，而不是仅拒绝冲突的那一个 Session！
- **结论**：**Harness 私有的活 SQLite 库不作为 Nexus 的虚拟可写主库；Nexus 自有权威库先采用本机存储**，由 `nexusd` 以 **WAL 增量 CDC + 原生控制面 RPC / 安全短事务** 的方式接入。

#### 陷阱 2：跨 OS 用户态虚拟文件系统（VFS）的碎片化与安装门槛

| 维度 | Linux (`FUSE3 / fuser`) | macOS (`FSKit` vs `nfsserve` vs `macFUSE`) | Windows (`WinFsp` vs `ProjFS`) |
|---|---|---|---|
| **推荐方案** | **原生 FUSE3 (`/dev/fuse`)** | **首选：macOS（FSKit 版本门槛待实机确认） 原生 `FSKit`**（Swift `FSModule` + Rust 核心）；**回退：纯 Rust 本地回环 `nfsserve`（零内核扩展）** | **首选：`WinFsp` (`winfsp-rs`)**；**零驱动备选：`Windows ProjFS`**（系统自带可选功能） |
| **是否需要内核扩展/降低安全级别** | 否（内核内置，`fusermount3` 非特权可挂） | `macFUSE` 需要 kext + Recovery Mode 降级安全（**一票否决**）；`FSKit` 与 `nfsserve` **零 kext** | `WinFsp` 需一次管理员安装驱动；`ProjFS` 需启用 Windows 可选功能 |
| **单次 syscall / 元数据延迟** | ~15–40 µs（极低） | `FSKit`: ~30–80 µs；`nfsserve` 回环: ~100–300 µs（需关闭属性缓存 `noac`） | `WinFsp`: ~20–60 µs（接近原生 NTFS）；`ProjFS`: 懒加载极快，但首次写入会物化落盘 |
| **沙盒 / 符号链接兼容性** | 极好（支持 `mount --bind`） | App Sandbox / Group Container（如 Warp）可能拒绝访问外部挂载点；Antigravity 部分路径忽略 symlink | 文件 symlink 需开发者模式/管理员，**目录 Junction (`mklink /J`) 无需管理员** |
| **CI/CD 自动化测试** | 极易（容器内直接测） | `FSKit` 需签名 `.app` 与系统授权，CI 需自托管或模拟层 | `WinFsp` 在 GitHub Actions Windows runner 易自动化 |

#### 陷阱 3：热运行 GUI 内存缓存与写放大
- **内存缓存失步**：Cursor 打开时把 `state.vscdb` 缓存在 Electron 内存中；T3 Code 服务端在内存维护投影并经 WebSocket 推送给前端。外部硬写磁盘可能被内存脏数据覆盖，或 UI 根本不刷新。
- **Token 流写放大**：若用户装了 15 个 Harness，Claude Code 每输出一个 token 就实时重写 15 份格式文件，磁盘 I/O 与 CPU 会瞬间爆炸。
- **解决方案**：**单源真相 + 增量追加摄取 + 惰性/轮次边界按需投影（Lazy & Turn-Boundary Projection）**——运行期只对“当前活跃/已挂载”的 Harness 投影，冷 Harness 仅在 `harness_projection_state` 中标记 `stale`，等到用户启动该 Harness（或打开 VFS 文件）时在 **< 2 ms 内即时物化/渲染**！

---

### 2.2 总体架构蓝图：Nexus Memory v2 混合调制解调平台

```mermaid
flowchart TB
    subgraph UI["Control & UX Layer (Optional / Decoupled)"]
        TRAY["System Tray / Menu Bar\n(Live Locks · Conflict Alerts · Quick Fork)"]
        CLI["nexus CLI & nexus-hook\n(< 2ms Native Rust Binary)"]
        DASH["Tauri v2 / Localhost 127.0.0.1 UI\n(Projects · Sections · Sessions · Schedules)"]
    end

    subgraph CORE["nexusd — Core Local Daemon (100% Rust, Zero-AI, <30MB RAM)"]
        IPC["Local IPC Bus\n(UDS 0600 / Win Named Pipe SID-ACL)"]
        LOCK["FIFO Exclusive Session Lock Arbiter\n(RWLock · Monotonic Fencing Token · PID Liveness)"]
        SCHED["Unified Scheduler (nexus-scheduler)\n(Single-Active-Executor · Idempotency Ledger)"]
        RES["Unified Resource Engine\n(Skills · Secret-Safe MCP · Plugins · Rules)"]
        CODEC["High-Speed Deterministic Codec Engine\n(simd-json/sonic-rs · zstd · toml_edit · 25 Adapters)"]
        subgraph STORE["Single Source of Truth (~/.nexus-memory/)"]
            DB[("Canonical SQLite WAL + FTS5\n(Hierarchy · Bindings · Locks · Schedules · Resources)")]
            ELOG[("Append-Only Canonical Event Log\n(Segmented Binary Frames · CRC32C · mmap)")]
            CAS[("BLAKE3 Content-Addressed Blob Store\n(Attachments · Skill Assets · Pristine Backups)")]
            VAULT[("OS Native Keychain\n(macOS Keychain / Win CredMan / libsecret)")]
        end
    end

    subgraph MODEM["3-Mode Hybrid Modem Layer (Data & Control Plane)"]
        M1["Mode A: On-Demand VFS Driver\nLinux FUSE3 · macOS FSKit/nfsserve · WinFsp\n(File-per-Session & Skills · Zero Duplication · -EBUSY)"]
        M2["Mode B: Zero-Driver CoW Sync & SQLite WAL CDC\nFSEvents/inotify/ReadDirChangesW · Byte-Offset Tailer\nAPFS/Btrfs/ReFS Reflinks · Safe SQLite/RPC Bridge"]
        M3["Mode C: Pre-Execution Control Plane\nBlocking Hooks (Exit 2) · ACP Proxy · CLI Shims\n(Blocks Conflicts BEFORE LLM Call & Tool Side Effects)"]
    end

    subgraph HARNESSES["25 Local AI Harnesses"]
        H1["File-Per-Session Harnesses\n(Claude Code · Pi · DSH · Gemini · Cline · Continue · Amp · Trae · Aider · 3P Chat/Cowork)"]
        H2["Hybrid SQLite+JSONL Harnesses\n(Codex CLI/App · WorkBuddy · Antigravity · 3P Code)"]
        H3["Live SQLite / Server GUI Harnesses\n(T3 Code · Cursor · Warp · Goose · Kiro · Zed · OpenCode)"]
    end

    TRAY & CLI & DASH <--> IPC
    IPC <--> LOCK & SCHED & RES & CODEC
    LOCK & SCHED & RES & CODEC <--> DB & ELOG & CAS
    RES <--> VAULT

    CODEC <--> M1 & M2
    LOCK <--> M1 & M2 & M3
    SCHED --> M3

    M1 -. "Optional Zero-Copy VFS" .-> H1
    M2 <--> H1 & H2 & H3
    M3 <--> H1 & H2 & H3
```

### 2.3 核心存储引擎设计（Single Source of Truth）

所有本地数据统一归口至受限目录（macOS/Linux `0700` 目录、`0600` 文件；Windows 当前用户独占 SID ACL）：

1. **关系图谱与状态账本（SQLite WAL + FTS5，内嵌静态编译 `libsqlite3`）**：
   - `projects(project_id, canonical_root_path, path_norm_hash, git_remote_fingerprint, title, metadata_json, updated_at)`
   - `section_groups(section_id, name, color_or_icon, sort_order, source_origin)`
   - `section_memberships(section_id, canonical_session_id, source_item_key, added_at)` — **严格与 Project 归属解耦！**
   - `sessions(canonical_session_id [UUIDv7], project_id, parent_session_id, root_session_id, relation_kind [fork|subagent|workflow_step], title, head_rev, active_leaf_event_id, status [active|archived|quarantined], created_at, updated_at)`
   - `harness_session_bindings(canonical_session_id, harness_id, native_session_id, native_locator, projected_rev, ingest_byte_offset, ingest_mtime_ns, sync_mode [vfs|cow_mirror|rpc|readonly])` — **解决各 Harness ID 语法不兼容的 O(1) 映射表！**
   - `session_locks(canonical_session_id PK, lease_id, fencing_token, owner_harness, owner_pid, owner_proc_start_ns, acquired_at, heartbeat_at, expires_at)` — **崩溃恢复持久化账本（热路径驻留内存 `DashMap` 实现亚微秒判定）**。
   - `skills`, `mcp_servers`, `plugins`, `instructions`, `schedules`, `schedule_runs`（含 `(schedule_id, scheduled_slot_ts)` 唯一幂等约束）。
2. **只追加规范事件日志（`events/<session_id>/<seg>.nxlog`）**：
   - 每个 Canonical Event 以紧凑二进制帧存储（Length + CRC32C + `event_id` + `parent_event_id` + `fencing_token` + `event_type` + `payload`），支持 **原生多分支 DAG**（不会像线性 JSONL 那样破坏分支拓扑）。
   - 大于 64 KiB 的附件、图片、长工具输出自动外置到 **BLAKE3 内容寻址存储 `blobs/<prefix>/<blake3>`**，避免 SQLite 与事件日志膨胀。
3. **无损保底与未知字段槽（Loss-Aware Sidecar Slot）**：
   - 继承 v0.0.1 铁律：任意 Harness 特有字段（如 Claude `thinking` 签名、Codex `reasoning` 密文、Pi extension state、Antigravity artifact 引用）一律原样保留在事件 `raw_ext` 槽中，绝不静默丢弃；跨 Harness 实时渲染时若目标不支持，按确定性规则安全降级并记录可审计的投影状态，切回原 Harness 时原生字段 **100% 无损复原**。

### 2.4 性能验证目标（尚未实测，不构成 SLA）

下表数字仅是待验证的探索目标；在统一硬件/OS/harness 版本、冷/热缓存、样本量和 P50/P95/P99 方法学下获得可重复结果前，不是已测性能，也不是承诺。Rust/零拷贝/增量解析为候选实现，需用本地基准与其他候选技术对照。

| 热路径操作 | 目标 P50 延迟 | 目标 P99 延迟 | 实现机制 |
|---|---|---|---|
| **FIFO 会话锁申请 / 冲突拒绝** (`nexus-hook` → `nexusd`) | `< 0.5 ms` | `< 2 ms` | 静态 Rust 极速短命二进制 + UDS/Named Pipe + 内存 `DashMap` 串行仲裁 |
| **单轮新增 JSONL 增量摄取**（~4 KiB） | `< 50 µs` | `< 200 µs` | `seek(ingest_byte_offset)` + `sonic-rs` SIMD 解析单行 + 追加写入 `nxlog` |
| **热缓存 Session VFS 读取**（500 轮对话） | `< 50 µs` | `< 300 µs` | 按 `(session_id, harness_id, rev)` 键控的 LRU 投影字节页缓存 |
| **冷投影渲染 500 轮 Session → Claude/Codex JSONL** | TBD | TBD | 待跨 OS 基准测量；不预先承诺加速倍率 |
| **100 MiB 超大 `.jsonl.zst` 冷导入解析** | `< 120 ms` | `< 250 ms` | 流式 `zstd` 解压 + `sonic-rs` + `rayon` 多核并行分块 |
| **守护进程空闲常驻资源** | `< 25 MiB RAM` | `< 0.1% CPU` | 纯事件驱动 `tokio` + OS 原生 `FSEvents`/`inotify`/`IOCP`，零轮询 |

---

## 第三部分：实时并发控制与 FIFO 排他会话锁协议

这是用户最为强调的核心机制之一。系统必须在 **允许不同 Session 高度并发** 的同时，对 **同一 Session 的跨 Harness 并发写操作实现严格 FIFO 先占先得与确定性拒绝**。

### 3.1 锁粒度与读写语义

1. **锁粒度 = `canonical_session_id`**：
   - Harness A 操作 Session `S1`，Harness B 操作 Session `S2` → **完全并行，零阻塞**。
   - 父 Session `S1` 派生的 Subagent `S1-sub-1`、`S1-sub-2` 拥有各自独立的 `canonical_session_id`（通过 `parent_session_id` 边关联）→ **多子代理完全并行，互不阻塞**。
2. **多读单写（MVCC RWLock）**：
   - **共享读（`S-READ`）**：当 Harness A 持有 Session `S` 的写入锁时，Harness B 或 Nexus UI 仍可**只读打开、浏览和实时尾随（live-tail）**最新已提交版本 `head_rev`，互不干扰。
   - **排他写（`X-WRITE`）**：任意时刻至多只能有 **1 个** `(harness_id, pid, lease_id, fencing_token)` 持有 Session `S` 的写入锁。

### 3.2 严格 FIFO 状态机与冲突处理流程

```mermaid
stateDiagram-v2
    [*] --> Unlocked
    Unlocked --> WriteLocked: Acquire(Ticket #1, FIFO Head)\n[epoch += 1, grant Lease + FencingToken]

    WriteLocked --> WriteLocked: Heartbeat(same lease_id)\n[extend TTL 30s]
    WriteLocked --> WriteLocked: Concurrent Interactive Write(Ticket #2)\n--> REJECT(ERR_SESSION_LOCKED, holder info)
    WriteLocked --> WriteLocked: Scheduled Task(bind_session, policy=queue_fifo)\n--> Enqueue(FIFO WaitQueue)

    WriteLocked --> Unlocked: Release(Stop hook / graceful close)\n[flush & project delta; if WaitQueue non-empty -> pop FIFO head]
    WriteLocked --> Recovering: TTL Expired OR OS (PID, start_time) Dead
    Recovering --> Unlocked: Crash Consistency Check & Fence Old Epoch\n[reclaim lock < 1s; pop FIFO head if queued]
```

```mermaid
sequenceDiagram
    autonumber
    actor User
    participant CC as Harness A (Claude Code, PID 1001)
    participant CDX as Harness B (Codex CLI, PID 2002)
    participant HOOK as nexus-hook (<2ms)
    participant D as nexusd Lock Arbiter (FIFO)

    User->>CC: 在 Session S 提交 Prompt #1
    CC->>HOOK: 触发 UserPromptSubmit Hook
    HOOK->>D: AcquireLock(S, claude-code, PID=1001, mode=interactive)
    D-->>HOOK: GRANTED(lease=L1, fencing_token=42, ttl=30s)
    HOOK-->>CC: exit 0 (放行；同时按需拉取最新增量上下文)
    Note over CC: 正在执行 LLM 推理与工具调用，每 5s 心跳续租 L1

    User->>CDX: 同时在 Codex 中向同一个 Session S 发指令！
    CDX->>HOOK: 触发 UserPromptSubmit Hook
    HOOK->>D: AcquireLock(S, codex-cli, PID=2002, mode=interactive)
    D-->>HOOK: REJECTED(ERR_SESSION_LOCKED, holder=claude-code:1001, since=12s)
    HOOK-->>CDX: exit 2 + stderr("Session S 已被 Claude Code (PID 1001) 锁定；可等待/只读/输入 fork 新建分支")
    Note over CDX: 立即阻断！0 Token 浪费，0 文件污染，0 冲突写入！

    CC->>HOOK: 轮次结束触发 Stop Hook
    HOOK->>D: FlushDelta(S, token=42) + ReleaseLock(L1)
    D-->>D: 提交新事件 rev=108，通知订阅者投影更新
    D-->>HOOK: OK (Lock Free)
```

### 3.3 三层纵深锁执行体系（覆盖从开放 CLI 到闭源 GUI 的所有 Harness）

| 防御层级 | 执行机制 | 生效时机 | 覆盖 Harness | 核心价值 |
|---|---|---|---|---|
| **L1：执行前阻断门（Pre-LLM / Pre-Tool Gate）** | 原生阻塞 Hook（`UserPromptSubmit` / `PreToolUse` 返回 **Exit 2**）、`nexus-acp-proxy`（拦截 ACP `session/prompt`）、可选 CLI Shim (`nexus run`) | **发往 LLM API 之前（< 1ms）** | Claude Code、Claude 3P Code、Codex CLI/App、Antigravity、Gemini CLI、Pi、DSH、Windsurf、Cline/Roo、Zed(ACP)、Kiro(ACP)、OpenCode、T3 Code | **最理想**：0 浪费 Token、0 重复改代码、用户立即看到清晰可读的持锁者提示与“一键 Fork”入口 |
| **L2：文件系统写入门（VFS Write Gate）** | VFS 在 `open(O_WRONLY|O_RDWR)` / `write()` 时核对调用方 `req.pid()` 是否匹配锁持有者（或其子进程组） | **写盘系统调用瞬间** | 所有启用 Mode A VFS 的单文件型 Harness（含 Aider、Amp、Continue、Trae 等无原生 Hook 的工具） | **强硬兜底**：即使绕过 CLI Hook 直接写文件，内核级返回 `-EBUSY` / `-EROFS` |
| **L3：摄取栅栏令牌 + 冲突隔离分支（Fencing Token & Quarantine）** | 每次入库强制校验 `fencing_token == current_epoch`；若闭源无 Hook GUI（如 Cursor/Warp）强行在本地写盘产生分叉 | **增量摄取入库前** | Cursor、Warp、Claude Desktop 3P Chat/Cowork 及所有异常崩溃/休眠唤醒僵尸进程 | **数据零损底线**：拒绝覆盖锁持有者的主线，将越权写入自动隔离到 `conflict/<harness>-<ts>` 分支并弹窗提示用户决定丢弃或保留为独立 Fork |

### 3.4 崩溃恢复与工作区并发提示

- **崩溃零死锁**：`nexusd` 同时通过 **30s 心跳超时** 与 **OS 进程表 `(PID, proc_start_time)` 探活** 监测锁持有者。一旦持锁 Harness 崩溃（`SIGKILL` / 强退），`nexusd` 在 **< 1 秒内** 自动推进 `fencing_token`、校验末尾半截 JSONL 行并回收锁；绝不会因 PID 复用误判活进程。
- **工作区并发预警（Advisory Workspace Guard）**：若用户用两个**不同**的 Session（`S1` 和 `S2`）在**同一个非 Worktree 代码目录**同时运行写代码工具，Session 锁不会误伤它们，但 `nexusd` 会在托盘/Hook stdout 发出非阻塞提示（建议启用 Git Worktree，如 T3 Code / Codex 均原生支持）。

---

## 第四部分：五大资源平面的实时统一管理设计

### 4.1 Projects & Section Groups（层级拓扑实时同步）
- **跨 OS 路径规范化**：本地维护 `project_id ↔ (macos_path, linux_path, windows_path, git_remote_id)`，统一处理大小写敏感差异（macOS APFS 默认大小写不敏感 vs Linux ext4 敏感）、Windows 盘符/UNC/WSL 路径以及 Claude Code / WorkBuddy 的目录编码哈希算法。
- **Section Groups 独立边表**：在 Codex (`thread_sections`)、WorkBuddy (`group_title`)、T3 Code (`tags`/`task_folders`)、Antigravity (`group_id`)、Warp (`folders`) 之间实现实时双向同步；对不支持 Section 的 Harness（Claude Code/Pi/OpenCode 等），在规范库中完整保留分组关系，切换回支持 Section 的 Harness 时自动还原侧边栏分组。

### 4.2 Skills（实时共享 + 平台差异化物化）
- **单一真相目录**：`~/.nexus-memory/skills/{user,projects/<pid>}/<skill_name>/`（严格校验 Agent Skills 规范：`frontmatter.name == dir_name` + `realpath` 防逃逸 + BLAKE3 内容清单）。
- **无冗余实时分发策略**：
  - 支持 VFS / 目录挂载的 Harness：直接映射虚拟只读/受控目录。
  - **Antigravity 特例（经 repo 实测验证）**：Antigravity 部分路径忽略符号链接，因此采用 **OS 写时复制 Reflink**（macOS APFS `clonefile` / Linux Btrfs·XFS `FICLONE` / Windows ReFS，不支持 Reflink 的文件系统自动降级原子拷贝），兼顾 **零物理空间翻倍** 与 **100% 兼容**。
  - **反向实时吸收**：在任意 Harness 中新安装/编辑了某个 Skill，`nexusd` 在 <100ms 内校验并回写规范库，再自动同步到其他已启用 Harness。

### 4.3 MCP Servers（脱敏规范配置 + 格式保留补丁 + 可选多路复用代理）
- **双层演进设计**：
  - **Tier 1（Day-1 必选）：单源规范注册表 + OS 钥匙串密钥托管 + 格式保留投影**
    - 规范库仅存 Server 定义（`transport`, `command`, `args`, `url`, `scope`, `env_keys`）与 `${ENV_VAR}` 占位符；真实 API Key / Bearer Token 统一存入 **OS 原生钥匙串**（macOS Keychain / Windows Credential Manager / Linux `libsecret`），绝不以明文扩散到十几个 Harness 的配置文件中。
    - 使用 **格式保留 AST 补丁器**（Rust `toml_edit` 处理 Codex `config.toml`；保留注释的 JSONC/JSON 合并器处理 Claude/Cursor/OpenCode/Zed/Antigravity/WorkBuddy/Kiro/Windsurf/Cline；YAML 合并器处理 Goose/Continue），只更新 MCP 节点，绝不破坏用户的其他设置。
  - **Tier 2（Phase 3 可选增强）：`nexus-mcp-broker` 本地多路复用网关**
    - 解决同时开 3 个 Harness 重复拉起 30 个 Node/Python stdio MCP 进程吃光内存的问题：由 `nexusd` 按需托管单实例共享 MCP Server，各 Harness 只需连接 1 个轻量 `nexus-mcp` 入口即可热插拔共享所有工具，并附带统一审计日志与细粒度工具权限控制。

### 4.4 Plugins & Hooks（诚实分层，拒绝伪兼容）

根据调研，不同 Harness 的“插件”本质差异极大，强行拉平必然失败，因此必须实施 **三层诚实模型**：

| 插件层级 | 包含内容 | 代表 Harness | Nexus Memory 实时处理策略 |
|---|---|---|---|
| **P1：可移植声明式包** | `SKILL.md` + MCP 定义 + Markdown Slash Commands + Rules (`CLAUDE.md`/`AGENTS.md`/`.cursor/rules`/Steering) + Subagent 提示词定义 | Claude Code 声明式插件、Codex `.codex-plugin`、Cursor Agent Plugins、Gemini CLI Extensions、Antigravity Plugins、WorkBuddy Plugins | **跨 Harness 实时编译投影**：解构为统一 `nexus.plugin.v1` 清单，按目标能力矩阵实时投影对应组件 |
| **P2：生命周期事件 Hook** | `on_session_start`, `on_user_prompt`, `on_pre_tool`, `on_post_tool`, `on_turn_stop`, `on_file_save` | Claude Code、Codex、Gemini/Antigravity、Windsurf、Cline/Roo、Kiro、Pi、DSH | **统一事件映射表 + 安全确认门**：将通用命令/HTTP 钩子翻译到各 Harness 原生 Hook 格式；**涉及可执行脚本时必须经用户显式审批才在目标端激活** |
| **P3：宿主运行时代码扩展** | VS Code `.vsix`（Cursor/Windsurf/Trae/Cline）、Zed Rust/WASM、Pi TS 扩展、DSH Cordis TS 插件、OpenCode JS/TS 插件 | Cursor、Windsurf、Trae、Zed、Pi、DSH、OpenCode | **诚实声明不可转译**：纳入统一插件资产台账（记录来源、版本、配置与跨平台等价物映射），支持同家族跨机同步，绝不假装可以把 `.vsix` 编译成 Zed WASM |

### 4.5 Scheduled Tasks（定时任务 — 核心新增支柱）

调研证实，定时任务在 2026 年主流 Harness 中已成为高频核心能力（T3 Code `scheduled_tasks`、WorkBuddy `automations`、Antigravity `/automation` & `/schedule`、Claude Code `/loop` & `~/.claude/scheduled-tasks/` & Desktop Local Tasks、Codex App Automations、Goose `goose schedule`、Kiro `kirocrew cron` & Web Automations、OpenCode Scheduler、Trae Automated Tasks、DSH Schedule Bundle、Warp Oz Scheduled Agents、Cursor Cloud Automations）。

#### 规范定时任务模型（`nexus.schedule.v1`）
```json
{
  "schedule_id": "sch_019ab...",
  "name": "nightly-pr-security-audit",
  "trigger": {
    "kind": "cron | interval | fixed_time | once | webhook",
    "expr": "0 9 * * 1-5",
    "timezone": "Asia/Shanghai",
    "webhook": { "hmac_header": "x-hub-signature-256", "filters": [], "dedupe_window_s": 120 }
  },
  "execution": {
    "session_mode": "fresh_session | bound_session",
    "bound_canonical_session_id": null,
    "workspace_project_id": "prj_...",
    "on_lock_conflict": "queue_fifo | defer | skip | fork_fresh",
    "prompt": "...",
    "required_skills": ["security-audit"],
    "required_mcps": ["github"],
    "max_runtime_seconds": 600
  },
  "ownership": {
    "mode": "nexus_central | native_delegated",
    "active_executor_harness": "claude-code",
    "enabled": false,
    "approved_by_user_at": null
  }
}
```

#### 防止“多端重复触发（Thundering Herd）”的四大铁律
1. **单激活执行器原则（Single-Active-Executor）**：每条定时任务在任意时刻**只能有 1 个激活的执行宿主**：
   - **模式 1（推荐默认）：`nexus-scheduler` 集中调度** — 由 `nexusd` 统一注册 OS 级唤醒定时器（macOS `launchd` / Linux `systemd --user` timers / Windows Task Scheduler），到点后直接拉起用户指定的目标 Harness 无头命令/RPC（如 `claude -p`、`codex exec`、`opencode run`、`goose run`、`agy`、`t3`），并将运行产出的新会话自动归档入 Nexus 规范库（立即可在所有 Harness 中查看和续写！）。
   - **模式 2：`native_delegated` 原生委托** — 当用户明确要求某任务由特定客户端原生运行（如 T3 Code Webhook 或 WorkBuddy 内置调度）时，**仅在该单一 Harness 中设为 `enabled=true`**，投影到其他 Harness 时强制标记 `enabled=false`（影子只读可见，方便编辑和迁移，绝不重复触发）。
2. **槽位幂等账本**：`schedule_runs` 表强制 `UNIQUE(schedule_id, scheduled_slot_ts)`，即使休眠唤醒或进程重启也绝不重复跑同一时间片。
3. **与 FIFO 会话锁联动**：凡 `session_mode = bound_session` 的定时任务触发前，必须向 `nexusd` 申请该 `canonical_session_id` 的写入锁；若用户此刻正在另一个 Harness 里操作该会话，严格按 `on_lock_conflict`（默认 `queue_fifo` 排队等待用户本轮结束，或 `defer` 延迟）处理，彻底避免人机并发写冲突。
4. **默认禁用安全门**：从任意 Harness 自动发现或导入的定时任务，初始一律置为 `enabled: false`（影子态），必须经用户确认目标执行器与权限范围后才激活。

---

## 第五部分：技术选型、产品形态与跨 OS 工程方案

### 5.1 核心技术栈选型与对比

| 组件层 | 推荐选型 | 备选及淘汰原因 | 核心优势 |
|---|---|---|---|
| **核心守护进程 (`nexusd`) & CLI (`nexus`, `nexus-hook`)** | **Rust（首选候选）** (`tokio`, `serde`/`simd-json`, `zstd`, `blake3`, `notify`, `clap`, `tracing`) | 对照 Rust / Python / Go / Node 的实际冷启动、吞吐、RSS、绑定质量、升级/签名与维护成本；只有基准淘汰后才排除其他方案 | 内存安全与单一原生分发有潜在优势；二进制体积、RSS、Hook 延迟/解析倍率均待测 |
| **规范存储引擎** | **内嵌 SQLite WAL + FTS5 (`rusqlite` bundled)** + **分段只追加事件日志 (`.nxlog`)** + **BLAKE3 CAS Blob 目录** | 淘汰纯 JSON 文件（无法做 ACID 事务与毫秒级查询）；淘汰独立外置 DB 如 Postgres（增加用户运维负担） | 零运维、ACID 跨实体事务、极速全文检索、大附件外置防库膨胀、天然支持备份与校验 |
| **VFS 虚拟文件系统层（Mode A，非 Day-1 依赖）** | Linux: `fuser`/FUSE3；macOS: FSKit 或其他方案；Windows: ProjFS / WinFsp 等候选 | 逐 OS 验证安装权限、签名、卸载、性能、锁/mmap 语义与实际用户门槛后择优；不预先淘汰方案 | 仅作为 opt-in 试验；Mode B 本机物化投影作为无 VFS 回退 |
| **本地 IPC 通信** | macOS/Linux: **Unix Domain Socket (`0600`)**；Windows: **Named Pipe (User-Only SID DACL)**；协议：**Length-Delimited Protobuf / rkyv** | 淘汰裸 TCP 端口作为主 IPC（易被同机其他用户/恶意网页探测或端口冲突） | 亚毫秒延迟、内核级进程凭证校验（`SO_PEERCRED` / `LOCAL_PEERPID` / `GetNamedPipeClientProcessId`）、彻底防 CSRF |
| **密钥与凭据管理** | **`keyring-rs`**（对接 macOS Keychain / Windows Credential Manager / Linux `libsecret` + 本地加密保险库回退） | 严禁明文写入 JSON/TOML/SQLite | 与 v0.0.1 零凭据泄漏安全红线 100% 一致 |
| **桌面托盘 / 控制中心 UI** | **Tauri v2**（Rust 后端直连 `nexusd` + 轻量 WebView 前端） | 淘汰 Electron（单托盘吃 300MB+ 内存，违背轻量底座定位） | 安装包 <15MB、极低内存；且 macOS `.app` 天然作为签名宿主承载 `FSKit` App Extension |
| **离线迁移保底引擎** | **保留现有 Python v0.0.1 代码库**（逐步通过 Rust Core 暴露同等 CLI，并建立双引擎差分测试） | 不推倒重来 | 保留现有 fixtures 与测试作为回归基准；25 个 target 的运行期验证等级另行按版本/OS 建立，不将代码覆盖等同实机验证 |

### 5.2 跨操作系统产品形态矩阵（macOS / Windows / Linux）

Nexus Memory v2 不再只是一个点开才跑的迁移小工具，而是作为 **“本地 AI 记忆操作系统底座（Local AI Memory Substrate）”** 常驻运行，由三个松耦合部件构成：

1. **`nexusd`（后台系统服务）**：开机自启、静默低耗、负责单源存储、实时适配、锁仲裁与定时调度；
2. **`nexus` / `nexus-hook`（命令行与极速钩子）**：供用户运维、脚本调用，以及被各大 Harness 的生命周期 Hook 毫秒级调用；
3. **`Nexus Memory` 托盘 / 菜单栏伴侣（Tauri v2，可选）**：实时展示活跃锁、并发冲突弹窗（支持一键 Fork 逃生）、统一搜索/浏览所有 Harness 的 Projects / Sections / Sessions / Skills / MCPs / Plugins / Schedules。

| 平台特性 | macOS (Apple Silicon / Intel) | Windows 10 / 11 (x64 / ARM64) | Linux (Debian / Ubuntu / Arch / Fedora) |
|---|---|---|---|
| **安装包与分发形态** | 签名公证 `.dmg` / `Nexus Memory.app`（内嵌 `nexusd`、`nexus`、`NexusFSExtension.appex`）+ Homebrew Cask | 签名 `.msi` / `.msix` / Winget（内嵌 `nexusd.exe`、`nexus.exe`、托盘应用 + 可选 WinFsp 引导） | `.deb` / `.rpm` / AUR / 静态 tar.gz（systemd 用户服务 + 独立二进制） |
| **后台守护托管** | `launchd` (`~/Library/LaunchAgents/io.nexusmemory.daemon.plist`) | Windows Service（或用户态 Startup Scheduled Task，免 UAC 也能访问用户目录） | `systemd --user` (`nexusd.service` + `nexusd.socket`) |
| **本地 IPC & 权限隔离** | UDS `~/Library/Application Support/NexusMemory/run/nexusd.sock` (`0600`) + `LOCAL_PEERPID` | Named Pipe `\\.\pipe\nexus-memory-<UserSID>` (SDDL 仅限当前用户) + `GetNamedPipeClientProcessId` | UDS `$XDG_RUNTIME_DIR/nexus-memory/nexusd.sock` (`0600`) + `SO_PEERCRED` |
| **文件监控引擎** | `FSEvents`（目录级低耗）+ `kqueue`（单文件秒级） | `ReadDirectoryChangesW` (IOCP 异步) | `inotify` + 可选 `fanotify` |
| **零拷贝物化 (Mode B)** | APFS `clonefile()` CoW Reflink | ReFS `FSCTL_DUPLICATE_EXTENTS_TO_FILE` / 目录 Junction (`mklink /J`，免管理员) | Btrfs / XFS `ioctl(FICLONE)` Reflink / 硬链接 |
| **按需 VFS (Mode A)** | macOS（FSKit 版本门槛待实机确认）: **原生 `FSKit`**；旧版: **`nfsserve` 本地回环** | **`WinFsp`**（首选读写全能）或 **`ProjFS`**（免第三方驱动懒加载） | **内核原生 `FUSE3`** (`/dev/fuse`, 零驱动) |
| **特殊路径与沙盒适配** | 正确处理 `~/Library/Application Support/Claude-3p`、`~/Library/Group Containers/.../warp.sqlite`、iCloud 云盘写门禁 | 正确处理 `%APPDATA%`、`%LOCALAPPDATA%`、长路径 `\\?\`、大小写不敏感、WSL2 跨边界路径映射、OneDrive 写门禁 | 严格遵守 XDG (`~/.config`, `~/.local/share`, `$XDG_RUNTIME_DIR`)，支持 Docker/Devcontainer 挂载 |

---

## 第六部分：分阶段工程路线图与验收门禁（Phased Delivery Plan）

为避免“一边调研一边动手做出四不像”，项目严格按 **5 个里程碑阶段** 推进，每阶段设有硬性量化门禁（Gate），未过门禁绝不进入下一阶段：

### Phase 0 — 架构冻结、协议契约与双引擎测试基座（预计 1–2 周）
- **核心交付**：
  1. 冻结 Rust Workspace 骨架：`nexus-core`（模型/事件流/锁/安全）、`nexus-store`（SQLite WAL + `.nxlog` + BLAKE3 CAS）、`nexus-codecs`（25 Harness 编解码器）、`nexus-ipc`（Protobuf over UDS/Named Pipe）、`nexusd`、`nexus-cli`、`nexus-hook`。
  2. 定义并冻结核心契约：`canonical-event.v3`、`ipc-lock.v1`、`nexus.plugin.v1`、`nexus.schedule.v1`、`harness-capability.v2`（新增 `live_io_class`、`hook_blocking_tier`、`schedule_semantics`）。
  3. 搭建 **差分测试框架（Differential Test Harness）**：复用 v0.0.1 的全部真实/合成夹具，验证 Rust Codec 与 Python v0.0.1 100% 语义等价，并建立性能基准测试套件（`criterion`）。
- **Gate 0**：协议 Schema 冻结；IPC 往返 < 0.5ms；100MB `.jsonl.zst` 解析基准 < 150ms；三平台 CI（macOS / Windows / Linux）跑通基础单测。

### Phase 1 — `nexusd` 引擎 + FIFO 锁控制面 + Tier-1 零驱动实时双向同步（预计 4–6 周）
- **战略重点**：**零内核驱动、三平台开箱即用**，先攻克最核心、最高频的 **8 个 Tier-1 Harness / Lane**：
  - `claude-code`、`claude-desktop-3p-{chat,cowork,code}`、`codex-cli` / `codex-app`、`antigravity`、`t3code`、`workbuddy`、`opencode`、`pi`、`gemini-cli`。
- **核心交付**：
  1. 完整实现 `nexusd` 单源存储、增量字节偏移 Tailer、SQLite WAL CDC 监听、惰性/轮次边界 CoW 物化投影器。
  2. 完整实现 **FIFO 排他会话锁仲裁器** + `nexus-hook` 毫秒级原生 Hook 集成（Claude Code / Codex / Antigravity / Gemini CLI / Pi），实测两个 Harness 同时操作同一 Session 时，第二个被 **Pre-LLM Exit 2 拦截（0 Token 消耗）**，且支持一键 Fork。
  3. 实现 **Skills**（含 Antigravity CoW 拷贝安全模式）与 **Secret-Safe MCP**（OS Keychain + 格式保留 AST 补丁）的实时统一同步。
  4. 实现 **Scheduled Tasks** 规范台账 + `nexus-scheduler` 单激活执行器 + 槽位幂等防重放 + FIFO 锁联动。
- **Gate 1（真实多 Harness 并发实测）**：
  - 在隔离沙盒中同时启动真实 `claude` CLI 与 `codex` CLI 指向同一 Canonical Session：
    - 串行切换续写延迟 < 50ms，零 `400 Invalid Params`，Project/Section/工具调用/附件无损保留；
    - 并发抢写时，先到者正常完成，后来者 < 2ms 被拒绝并给出持锁信息；
    - `kill -9` 强杀持锁进程后 < 1s 自动回收锁，新请求无死锁接管；
    - 同一 Scheduled Task 在多 Harness 环境下仅执行 **严格 1 次**。

### Phase 2 — Mode A 按需虚拟文件系统（VFS 调制解调层）（预计 4–5 周）
- **核心交付**：
  1. 为 **Class I 单会话单文件型 Harness** 与 **Skills 目录** 实现统一抽象 trait `NexusVfsBackend`（LRU 页缓存 + 按需流式投影 + 内核级 `req.pid()` 写锁校验返回 `-EBUSY`）。
  2. 逐平台落地 VFS 驱动：
     - **Linux**：`fuser` (FUSE3) 原生挂载；
     - **Windows**：`winfsp-rs` 读写挂载（附 `ProjFS` 只读按需降级方案）；
     - **macOS**：签名 `Nexus Memory.app` 内嵌 Swift `FSKit` AppEx（macOS（FSKit 版本门槛待实机确认））+ 纯 Rust `nfsserve` 本地回环回退。
  3. 严格执行 **SQLite 豁免铁律**：所有 `.sqlite` / `.vscdb` / `.db` 绝不经过 VFS，继续走本地 SSD 原生盘 + Mode B 通道。
- **Gate 2**：零物理副本冗余验证（1 个规范会话同时被 Claude Code / Pi / Gemini CLI / Continue 经 VFS 实时读写）；并发写越权返回内核级 `-EBUSY`；三平台 VFS 崩溃/卸载自动恢复测试通过，原始目录零损坏。

### Phase 3 — 全 25 Harness 完整覆盖 + ACP/RPC 原生桥 + MCP 多路复用 + Tauri 控制台（预计 4–6 周）
- **核心交付**：
  1. 补齐剩余所有 Tier-2 Harness 实时适配器（Cursor、Warp/Oz、Windsurf、Cline/Roo、DSH 原生 Cordis 插件、AWS Kiro、Sourcegraph Amp、ByteDance Trae、Goose、Continue、Zed、Aider），明确隔离 Cursor/Warp 运行期内存缓存边界（含 Conflict Quarantine 自动冲突分支隔离）。
  2. 上线 **`nexus-acp-proxy`**（为 Zed / Kiro / ACP 生态提供协议级会话锁与实时上下文注入）及 Codex `app-server` / T3 Code 原生控制面桥接。
  3. 上线可选 **`nexus-mcp-broker`**（本地 MCP 进程池多路复用，大幅降低多 Harness 内存占用）与 **P1/P2/P3 三层 Plugins 管理器**。
  4. 交付 **Tauri v2 轻量系统托盘 + 控制中心 UI**（实时锁看板、冲突一键 Fork、全局 Projects/Sections/Sessions/Skills/MCPs/Plugins/Schedules 统一视图、一键回滚与健康诊断）。
- **Gate 3**：25 Harness 矩阵回归全绿；混沌故障注入测试（断电模拟、WAL 竞争、半截 JSONL 写入、恶意 `../` 路径穿越、云同步目录拒绝、密钥泄漏零容忍扫描）100% 通过。

### Phase 4 — 跨平台签名发布、平滑升级与生态插件 SDK（预计 2–3 周）
- **核心交付**：
  - macOS 公证 `.dmg`、Windows 代码签名 `.msi`/Winget、Linux `.deb`/`.rpm` 全自动发布流水线；
  - 从 v0.0.1 或既有本机各 Harness 零停机一键接入向导（接入前全量 `0600` 原始快照备份 + 随时一键脱离恢复原始目录布局，**卸载绝不删除用户任何历史数据**）；
  - 发布开放 **Nexus Adapter SDK / Schema 规范**，支持新出的 AI Harness 通过声明式插件在数小时内快速接入。

---

## 第七部分：关键风险登记与应对策略

| 风险项 | 严重度 | 根因分析 | 确定性应对方案 |
|---|---|---|---|
| **Harness 版本迭代导致非公开格式突变** | 高 | Claude Code JSONL、Cursor `state.vscdb`、Codex `state_5.sqlite` 等均属厂商内部格式，迭代极快 | 每个适配器强制绑定 **Schema 版本指纹与能力探测（Pre-Flight Schema Guard）**；遇未知高版本立即**降级为只读 + 告警**，绝不猜测盲写破坏用户数据 |
| **Cursor / Warp 等闭源 GUI 内存缓存覆盖外部写入** | 高 | Electron/桌面客户端持有内存状态，外部改写 SQLite 可能被覆盖或丢弃 | 检测进程存活状态：GUI 运行时禁止盲写 SQLite，改用队列暂存 + 空闲/重启合并，或通过 MCP/Hook 交互；写入冲突时自动进 Quarantine 分支 |
| **macOS VFS 系统版本门槛与签名复杂度** | 中高 | FSKit 适用的 OS 版本、签名 entitlement、用户授权和升级卸载路径尚需实机验证 | 采用 **Mode B 零驱动模式作为默认基座**；Mode A VFS 仅在验证通过后作为可选增强层 |
| **双写回环（Sync Echo Loop）** | 高 | `nexusd` 把变更投影到 Harness B → 文件监听又触发把 Harness B 的变更重新摄取回 `nexusd` → 无限死循环 | 每次投影写入记录 `(path, content_blake3, write_tx_id)` 短期抑制窗口 + 内部事件 `origin_harness` 溯源标记 + 幂等事件 ID 去重，彻底杜绝同步风暴 |
| **密钥误写入共享配置或被其他 Harness 越权读取** | 极高 | MCP `env`/Header 与对话文本常含 API Key、Bearer Token | 延续 v0.0.1 铁律：所有跨 Harness 投影默认强制脱敏为 `${VAR}`，凭据仅存 OS Keychain；Hook 与定时任务跨端激活必须经显式安全审批 |
| **定时任务多端同时触发（重复执行）** | 高 | 多个 Harness 各跑一套定时任务 | 强制 **Single-Active-Executor 归属权** + SQLite 唯一槽位幂等键 + 默认影子禁用态 |

---

## 第八部分：动手前待您拍板的 5 项关键决策

在正式开启 Phase 0 / Phase 1 代码实现之前，以下 5 项产品与工程决策会显著影响首版交付路径，建议您确认：

1. **核心语言切换确认**：v2 实时平台底座采用 **Rust**（`nexusd` + `nexus-hook` + `nexus` CLI），同时保留现有 **Python v0.0.1** 作为离线保底迁移工具与差分测试 Oracle——您是否认可该技术栈决策？
2. **首阶段（Phase 1）优先打通的 Tier-1 实时 Harness 清单**：建议首批以 **Claude Code CLI、Claude Desktop 3P (Chat/Cowork/Code)、Codex CLI/App、Antigravity、T3 Code、WorkBuddy、OpenCode、Pi、Gemini CLI** 作为最高优先级（均已具备本机 E4/E5 验证环境），还是有您特别希望提前纳入第一批的其他 Harness（如 Cursor、Warp、Kiro、DSH）？
3. **默认接入模式（Mode B 零驱动 vs Mode A VFS）**：是否认同 **Phase 1 先以 Mode B（零驱动增量同步 + CoW Reflink + Pre-LLM 阻塞 Hook）全平台开箱即用**，**Phase 2 再叠加 Mode A（FUSE3 / FSKit / WinFsp 按需零冗余 VFS）** 的渐进策略？
4. **并发冲突时的默认交互体验**：当 Harness B 试图写入已被 Harness A 锁定的 Session `S` 时，除了**立即拒绝写入（FIFO 排他）**外，您希望默认行为是：
   - **(A 推荐)** 严格拒绝并给出清晰提示（含持锁者、等待时长），由用户显式决定等待或执行 Fork；
   - **(B)** 自动为用户无缝 Fork 成一个新的独立子分支 `S'` 并放行执行（避免打断思路，但会产生分支）？
5. **定时任务（Scheduled Tasks）的默认执行架构**：是否认同以 **`nexus-scheduler` 集中调度（对接 OS `launchd`/`systemd`/Task Scheduler，单激活执行器防重跑，按任务指定目标 Harness 执行）** 为默认模式，同时允许特定任务切换为“委托给单个原生 Harness（如 T3 Code / WorkBuddy）执行”？


---

## 研究校准补遗（2026-11-27）：证据边界、source of truth 与落地决策

> 本节优先于正文中与其冲突的笼统断言。正文是架构候选/工作假设，不应被理解为已经对全部 Harness 内部实现做过实机取证。

### A. 先固定“支持”一词的含义

本仓库的 `SUPPORTED_TARGETS` 记录的是 **25 个可选迁移目标标识**，不是 25 个互不重叠的 Harness 产品，更不等于 25 套已实现的实时读写 adapter。列表包含 `claude-desktop-3p-chat`、`claude-desktop-3p-cowork`、`claude-desktop-3p-code` 及其聚合选项 `claude-desktop-3p-all`，以及 `portable`；因此“25 Harness”必须改读为“25 target/lane identifiers”。当前可核验的权威清单在本项目 [`bundle.py`](../src/nexus_memory/bundle.py#L64-L90)；本机扫描探针见 [`discovery.py`](../src/nexus_memory/discovery.py#L50-L185)，会话转换实现见 [`ecosystem.py`](../src/nexus_memory/ecosystem.py) 与 [`harnesses_extended.py`](../src/nexus_memory/harnesses_extended.py)，资源扫描/打包见 [`resources.py`](../src/nexus_memory/resources.py)。这些代码证明的是项目中实现的发现/导入/导出/打包路径，不证明各厂商的私有运行时状态可安全实时挂载。

精确 target 列表（代码原值）：`claude-code`, `claude-desktop-3p-chat`, `claude-desktop-3p-cowork`, `claude-desktop-3p-code`, `claude-desktop-3p-all`, `codex`, `antigravity`, `cursor`, `opencode`, `pi`, `dsh`, `gemini-cli`, `cline-roo`, `goose`, `continue`, `zed`, `aider`, `workbuddy`, `t3code`, `kiro`, `amp`, `trae`, `warp-oz`, `windsurf`, `portable`。

### B. 证据分级与研究结论可信度

对每个数据点标注来源和适用版本，不能把目录探针、迁移 parser 或社区猜测升级成厂商协议承诺：

| 级别 | 证据 | 可支持的结论 | 不可支持的结论 |
|---|---|---|---|
| E0 | 当前 repo 的 target、parser、fixture、测试 | 本项目能识别/转换/生成什么；哪些路径有测试 | Harness 官方承诺的内部 schema、并发语义或稳定性 |
| E1 | Harness 官方文档/API/官方源码，注明版本与日期 | 公开配置、公开 hook/API、公开调度语义 | 未公开 GUI DB schema、其他版本兼容性 |
| E2 | 对指定版本安装包/运行进程/数据库的可重复本机取证 | 该 OS + 该版本的观测存储与热重载行为 | 所有版本/账户/OS 的通用事实 |
| E3 | 独立重复的黑盒实验（注明版本、步骤、hash、结果） | 在限定实验条件下的观察 | 厂商支持保证、未测版本的安全性 |
| E4 | 社区文章、单机观察、反编译或二手总结 | 研究线索、候选假设 | 生产实现依据或隐私/安全边界证明 |

发布前给四个维度分别打证据级别：存储和重载、projects/sections/sessions、skills/MCP/plugins/hooks、scheduled tasks。私有 schema 或版本敏感行为如果没有 E2/E3，应写成 `Unknown / needs verification`；“本机未找到”不是“不支持”。本稿中所有基于内部 GUI DB 表名、WAL 细节、精确性能数字、最低 OS 版本、Hook 覆盖面的表述均先视为待验证假设，不能直接作为承诺或工程验收门槛。

### C. 当前跨 Harness 产品事实：公开配置不等于同一抽象

公开接口已经表明这些系统的共享面是“能力相似、管理生命周期不同”，而不是一个可以直接互换的文件结构：

- Gemini CLI 的 extension 可打包 MCP、commands、context、hooks、subagents 和 Skills；其 Skills 有内置/扩展/用户/工作区发现优先级，且可在会话中 reload。其 `BeforeModel` / `BeforeTool` hooks 可同步阻断，不能据此推论其他 harness 也有相同钩子。[Gemini extensions](https://geminicli.com/docs/extensions/)、[Skills](https://geminicli.com/docs/cli/using-agent-skills/)、[Hooks reference](https://geminicli.com/docs/hooks/reference/)
- OpenCode 明确区分 MCP、Skills、Plugins 权限；MCP 可 project/global 配置。不能把 plugin 当作 MCP 或只复制 JSON 配置就认为已安装成功。[OpenCode MCP servers](https://opencode.ai/docs/mcp-servers/)、[Policies](https://opencode.ai/docs/policies/)
- Cursor 官方文档公开支持 `.cursor/mcp.json` 项目级 MCP 配置，并将 rules/skills/MCP/plugins 作为不同对象管理；本计划不得推断其私有 `state.vscdb` 可由外部进程安全实时写入。[Cursor docs](https://cursor.com/docs)、[Cursor MCP integrations](https://prod.cursor.com/help/customization/mcp)
- Kiro 的 IDE、CLI、Web 与 Mobile 并非等价：官方说明它们共用 harness/项目 `.kiro` 配置，但 Web 另有基于 GitHub/GitLab 的 scheduled tasks，产物走 PR/MR；不能将云端调度投影为本地 launchd/systemd job。[Kiro harness model](https://kiro.dev/docs/how-kiro-works/)、[Kiro scheduled tasks](https://kiro.dev/docs/web/automations/)
- OpenAI 的 Agents API 有 periodic/once automation，可投递到 new 或 existing session；目标 session 忙时会排队，创建计划不代表任务已运行。此云端 API 事实不能自动归类为 Codex CLI/App 的本地 scheduler。[Agents API automations](https://developers.openai.com/api/docs/guides/agents-api/sessions/automations)、[Sessions](https://developers.openai.com/api/docs/guides/agents-api/sessions)
- Claude Code 当前有本地 `/loop`、`/schedule` 以及 cloud scheduled tasks 等多个路径。必须逐一标记本地/云端、是否创建新 session、账户/计划前置条件和运行位置；不要把 Claude Code 本地文件层和 Claude 网页/Projects 的云端排程当成同一个 scheduler。[Claude Code on the web](https://code.claude.com/docs/en/claude-code-on-the-web)、[Claude Code power-user tips](https://support.claude.com/en/articles/14554000-claude-code-power-user-tips)

因此，一个统一的 Nexus schema 应是带能力声明的规范数据模型（canonical model），而非强行“同字段映射”。每项资源需要：`canonical_id`、源/目标 native IDs、scope、ownership、version、capabilities、sync policy、loss/unsupported reasons、origin、revision、secret references。无法无损映射的 native-only 元素应作为 opaque attachment 保留并在目标侧显示 `not_projectable`，不得静默丢弃或伪装兼容。

### D. SQLite/WAL 与 VFS：修正风险表述

SQLite 官方 WAL 文档给出的硬边界是：WAL 依赖所有数据库访问进程位于同一 host 并共享 wal-index 内存，因此 WAL **不适用于跨主机 network filesystem**；WAL 还有独立 `-wal` / `-shm` 与 checkpoint 生命周期。它没有证明任意本地 FUSE mount 天生错误。因此正文中“所有 SQLite 活库绝不能放上 FUSE”应按以下工程规则执行：

1. Day-1 不把 Harness 私有、正在运行的 SQLite 数据库作为 Nexus 的可写共享主存储；不把同一 WAL DB 放到网络共享目录供多台机器打开。
2. Nexus 自己的本机权威存储可以使用本地 SQLite WAL（同一机器内），但需要有事务、迁移、备份与崩溃恢复测试。
3. VFS 只作为可选的后续投影/只读能力；在支持的 OS 上分别验证 `mmap`、共享内存、byte-range/file locks、原子替换、fsync、文件通知、文件系统大小写/路径语义、断电与崩溃恢复。失败时自动退回本地物化副本，不挂载活 DB。
4. SQLite 项目建议跨机器共享需求用 client/server DB，而不是共享 WAL 文件。若未来支持多设备同步，保持每台设备本地 store，由同步协议复制事件/对象；互斥写入权必须由有 quorum/租约语义的协调者授予，不得让多个设备直接打开同一个 sqlite 文件。

依据：[SQLite WAL](https://www.sqlite.org/wal.html)、[SQLite file format: WAL index](https://www.sqlite.org/fileformat2.html)、[SQLite network use caveats](https://www.sqlite.org/useovernet.html)。跨平台可行性参考但不等同于选定实现：[Linux FUSE documentation](https://www.kernel.org/doc/html/latest/filesystems/fuse/)、[Apple FSKit](https://developer.apple.com/documentation/fskit/)、[Windows ProjFS](https://learn.microsoft.com/windows/win32/projfs/projected-file-system)。Apple FSKit 的存在不证明某个最低 macOS 版本/签名 entitlement 已满足；Windows ProjFS 是可选系统组件且需启用。将两者加入 roadmap 前必须建立实际签名/安装/卸载测试。

### E. 定时任务：把“定义同步”与“执行权”分离

Scheduler 是独立数据平面，不是普通 session 文件。规范 `Schedule` 必须分别记录 `schedule_id`、owner/authority、enabled state、schedule type、cron/calendar/timezone、DST policy、catch-up/missed-run policy、target binding（new/existing session）、input/template、execution environment/device、required integrations/secret refs、concurrency policy、idempotency key、deadline、retry/backoff、cancel behavior、last/next run、invocation ledger 与 native provenance。

**唯一权威执行器**：每个 schedule 默认只有一个 `executor_id`；其他 Harness 的记录是禁用的只读 shadow。若所选 Harness 不提供可安全/可验证的 native scheduler API，则由 Nexus daemon 作为调度权威。导入任务初始均 `disabled`，需用户确认后才激活；迁移失败、断网、设备休眠或时区变化时不得静默启用两份。对于“某 Harness 自有云端 scheduler”（如 Kiro Web、Claude cloud、OpenAI Agents API），Nexus 仅在官方 API 可创建/更新/查询/禁用 schedule、且能拿到 invocation ID 时接管执行权；否则记录为外部 owner，禁止自动复制/重复触发。

每次 firing 使用唯一 `(schedule_id, scheduled_slot_utc, target_session_id)` 幂等键，状态机 `planned → claimed(lease + fencing token) → dispatched → accepted → completed|failed|cancelled`；区分“调度触发/投递接受/agent 真正完成”。Lease TTL 只解决活跃执行权的失效，不等于 Exactly Once：网络重试采用 at-least-once dispatch + idempotent claim；没有 Harness acknowledgement 时 UI 必须显示 `delivery_unknown` 并要求人工核对。会话忙碌时按任务策略选择排队、跳过、延后、新会话或明确拒绝；不直接复制平台自己的“忙时等待”规则。

### F. 重新定优先级后的产品架构与门禁

建议将本稿中的宏大方案收敛成 **Local-first Native Adapter Service**：

- **M0 — 只读审计/能力清单**：枚举安装的 harness/version/scope；读取官方暴露配置与安全边界；对私有文件只读且可选。输出 provenance、E0–E4 等级和 secret-redacted inventory。
- **M1 — Canonical event store**：Rust daemon 候选 + 本机 SQLite/WAL + immutable content-addressed blobs；每条修改事件 append-only、带 `(device_id, actor_id, logical_clock/revision)`；无需云端即可在一台机器内工作。引入 Rust 前先写 parser/latency/RSS/packaging 基准，跨平台 UI 不应阻挡 daemon 协议稳定。
- **M2 — 安全的 Harness-native integrations**：优先公开 CLI、API、ACP、hook、插件、文件 watch/reload；对 opaque native-only 数据只备份/只读映射；所有写入 stage→preview→confirm→atomic apply→verify→rollback。
- **M3 — 并发门禁**：Session writer lock 由 nexus daemon 线性化；拿锁后才向支持的前置 hook/adapter 发放可调用 token。对不能强制 hook 的 GUI 标记 `advisory/best-effort`；文件监听不能声称“调用 LLM 前拦截”。不承诺对未改造/绕过的进程强制全局 FIFO。
- **M4 — 跨设备同步**：定义 sync protocol、密钥与冲突规则后再做；使用本地事件/outbox + 服务器协调租约与幂等确认，附件用加密内容寻址对象。首个版本不把 SQLite 文件或整个用户目录同步为主数据。
- **M5 — 可选 VFS**：仅在每 OS ABI/签名/安装实测通过后试点，先 Skills/只读 archive，再单会话文本文件；禁止承载 harness 活数据库。

**冻结前必须通过的 gate**：每个受支持 adapter 至少有官方来源/版本/OS/账户 entitlement 矩阵； fixture 与匿名化测试 DB；端到端冷启动/热运行/关闭重开/崩溃恢复测试；session lock 竞争 2/3+ 客户端 FIFO 与 fencing 测试；支持/不支持-hook 两种并发结果；schedule 双激活与重试注入；密钥泄露扫描；回滚 hash 一致；macOS 签名/权限/更新卸载、Windows 安装启用/卸载、Linux user service 安装/卸载。性能表的 P50/P95/P99、CPU/RSS/disk delta、写放大与功耗在三大 OS 测到之前都保留为目标而非承诺。

### G. 当前可交付结论

本轮已经得到 **设计可行性结论**，不是“25 个 harness 的私有实现全部被确认”：Day-1 最可靠产品形态是本机常驻 daemon + CLI/hooks/native API adapter + UI；权威数据放在本机 store；显式同步事件/对象，而不是共挂数据库；定时任务具备唯一 owner/executor；会话锁只对进入 Nexus 控制面/接受 Hook 的客户端可强制，其余标示 best-effort；VFS 作为后续 opt-in，而非发布依赖。迁移工具继续作为 import/export、fixture/oracle、灾备回滚器，不重写为共享运行时。

本文档的事实快照日期为 **2026-11-27**。正式开工前需要把上述 25 个 target 展开成证据表，逐个填写：`target × product/surface × version × OS × scope × source URL × storage evidence × hot-reload evidence × project/session semantics × skill/MCP/plugin lifecycle × scheduler owner/run semantics × lock interception × evidence grade × known loss`；公开文档、官方 source、用户许可下实机测试分别维护，不用“行业常见”代替未知。


---

## H. 25-target 官方来源证据快照（2026-11-27）

> 仅厂商文档/官方源码明确承诺的内容列为 E1。Nexus parser/fixture/test 是 E0，不代表厂商稳定协议。私有 schema、外部写入与热重载文档缺失时标为 unknown/E2-E3 required，不推断为“不支持”。详细字段及逐行 URL：[target_evidence_inventory.csv](.nexus_memory_research_txn/target_evidence_inventory.csv)。

| Target | 已核验的公开表面（E1） | 未证实边界/下一步 |
|---|---|---|
| `claude-code` | CLI skills and cloud project threads are different surfaces. Skills/MCP/plugins and hook lifecycle documented. Local /loop,/schedule plus distinct cloud scheduled runs; record executor. [1](https://code.claude.com/docs/en/hooks); [2](https://code.claude.com/docs/en/skills); [3](https://code.claude.com/docs/en/mcp); [4](https://code.claude.com/docs/en/claude-code-on-the-web); [5](https://support.claude.com/en/articles/14554000-claude-code-power-user-tips) | Private JSONL schema/hot reload is not a universal public contract; pin CLI version. PreToolUse/UserPromptSubmit gates configured CLI paths only. E1 surface checked; E2/E3 pending |
| `claude-desktop-3p-chat` | Local third-party Chat lane separate from CLI/cloud. Generic Claude docs do not define Desktop adapter schema. No lane scheduler contract located; unknown. [1](../src/nexus_memory/claude_desktop_3p.py); [2](../src/nexus_memory/discovery.py) | Private 3P session index has no public vendor contract located. No public lock contract for lane. E0 only; local evidence pending |
| `claude-desktop-3p-cowork` | Keep Cowork local lane distinct from CLI/cloud. Generic skills docs do not define private 3P index. No lane schedule contract located. [1](../src/nexus_memory/claude_desktop_3p.py); [2](https://code.claude.com/docs/en/skills) | No public 3P Cowork storage/hot reload contract found. No local pre-prompt lock contract. E0 only; local evidence pending |
| `claude-desktop-3p-code` | Preserve Desktop index identity plus joined CLI session; test fork/delete/rename/stale joins. CLI docs do not define Desktop Code index. Cloud schedules only apply to cloud surface absent local contract. [1](../src/nexus_memory/claude_desktop_3p.py); [2](https://code.claude.com/docs/en/claude-code-on-the-web) | Repo joins Desktop Code index to CLI IDs; not a vendor API. No Desktop+CLI global lock. E0 storage/join; local tests pending |
| `claude-desktop-3p-all` | Aggregate selector for three Desktop lanes. Inherit only child-lane capabilities. No aggregate scheduler. [1](../src/nexus_memory/bundle.py#L64-L90) | Not a runtime product. No aggregate lock. aggregate selector, not product |
| `codex` | Local Codex session differs from hosted session/environment. Hosted plugin can package skills/MCP; not local config contract. Agents API supports periodic/once hosted automation; local scheduler unknown. [1](https://developers.openai.com/api/docs/guides/agents-api/sessions); [2](https://developers.openai.com/api/docs/guides/agents-api/sessions/automations); [3](https://developers.openai.com/api/docs/guides/agents-api/tools/plugins) | Separate local CLI/App and hosted Agents API; API docs do not guarantee local DB schema. Hosted busy-session behavior does not prove local lock. E1 cloud / E0 local |
| `antigravity` | Separate App, CLI, remote project and browser surfaces. Skills/rules/MCP/plugins/hooks documented. Durable scheduler not confirmed in reviewed docs. [1](https://antigravity.google/docs/learn/how-agents-work); [2](https://antigravity.google/docs/features); [3](https://antigravity.google/docs/build-plugins/) | No stable local transcript DB contract in public docs reviewed. PreToolUse hook gates configured calls only. E1 surface; scheduler/storage pending |
| `cursor` | Local IDE state differs from Cloud Agent VM session. Rules/skills/MCP/plugins; cloud hooks surface-specific. Cloud Automations can be schedule/event-triggered. [1](https://cursor.com/docs); [2](https://prod.cursor.com/help/customization/mcp); [3](https://cursor.com/docs/cloud-agent); [4](https://prod.cursor.com/help/ai-features/background-agents) | Private local DB/hot reload not an external-write contract. Cloud preToolUse documented; local GUI enforcement unknown. E1 cloud / E2 local pending |
| `opencode` | List/create/fork, parent/project filters; ACP rejects concurrent second prompt. MCP, Skills, Plugins separately policy-controlled. Current core supports timer/cron/MCP event automations; record target semantics. [1](https://opencode.ai/docs/api); [2](https://opencode.ai/docs/mcp-servers); [3](https://opencode.ai/docs/policies); [4](https://opencode.ai/changelog?area=sdk%2Cdesktop%2Ccore%2Cextensions); [5](https://opencode.ai/docs/cli/acp) | API/session contract public; local DB remains versioned implementation. ACP can report busy session; validate exact version. E1 API; E2 store pending |
| `pi` | Resume/fork/tree and session events documented. Skills/prompts/themes/extensions; packages can add features. Community agents-cron package makes isolated runs via cron; not core. [1](https://pi.dev/packages); [2](https://pi.dev/packages/agents-cron?name=pi-coding-agent); [3](https://github.com/badlogic/pi-mono/tree/main/packages/coding-agent/examples/extensions) | Open-source session path varies by config/version. Lock/behavior extension-specific. E1 project API; package-specific |
| `dsh` | Desktop session/project shape build-specific. Plugin composition documented at overview level; verify precise capability versions. No durable schedule API found. [1](https://deepseek.com/en/harness/); [2](https://www.deepseek.com/en/download/); [3](https://api-docs.deepseek.com/guides/harness) | Public-preview app; local storage/hot reload undocumented. No pre-LLM lock API found. E1 overview only |
| `gemini-cli` | User/workspace config, CLI context and plan tasks documented. Extensions bundle MCP/commands/context/hooks/subagents/skills; in-session skill reload. No first-party durable schedule contract located. [1](https://geminicli.com/docs/extensions/); [2](https://geminicli.com/docs/cli/using-agent-skills/); [3](https://geminicli.com/docs/hooks/reference/); [4](https://geminicli.com/docs/reference/configuration/) | Transcript schema/hot reload version-dependent. BeforeModel/BeforeTool can synchronously deny configured actions. E1 surface; storage/scheduler unknown |
| `cline-roo` | Cline one task/session with resumable history/checkpoints; Roo custom modes/subtasks. Cline MCP vs Roo MCP/modes/skills separate lifecycle. No first-party scheduler found for either in reviewed docs. [1](https://docs.cline.bot/core-workflows/task-management); [2](https://github.com/RooCodeInc/Roo-Code-Docs/blob/main/docs/basic-usage/using-modes.md); [3](https://github.com/RooCodeInc/Roo-Code-Docs/blob/main/docs/features/marketplace.mdx); [4](https://github.com/RooCodeInc/Roo-Code/blob/main/apps/docs/docs/features/mcp/using-mcp-in-roo.mdx) | Repo target combines two products; Cline/Roo storage independently versioned. No common lock; audit individually. E1 features; split target needed |
| `goose` | Recipes/session concepts; host surfaces differ. MCP extensions, recipes, ACP, subagents. No first-party scheduler confirmed in reviewed docs. [1](https://block.github.io/goose/); [2](https://block.github.io/goose/docs/); [3](https://block.github.io/goose/docs/guides/acp/overview) | Open source, but desktop/CLI/API store parity needs pinned source audit. No universal raw-file lock. E1 features; store pending |
| `continue` | CLI /resume and /fork; editor config/workspace separate. Rules/prompts/MCP; MCP only in agent mode. No native durable scheduler found. [1](https://docs.continue.dev/cli/tui-mode); [2](https://docs.continue.dev/customize/deep-dives/mcp); [3](https://docs.continue.dev/customize/rules); [4](https://docs.continue.dev/customize/overview) | CLI and IDE share agent but storage/hot reload contract not unified. Permission policies differ; no FIFO lock contract. E1 public; storage pending |
| `zed` | Zed Agent vs External Agent vs Terminal Thread; grouped by project UI. Zed-native skills/MCP differ from external agent native config. No Zed-native schedule found in docs checked. [1](https://zed.dev/docs/ai/agents); [2](https://zed.dev/docs/ai/skills); [3](https://zed.dev/docs/ai/parallel-agents); [4](https://zed.dev/docs/ai/external-agents) | Private Zed thread DB; ACP process owns external-agent session. Parallel threads do not imply FIFO lock. E1 surface; store/schedule pending |
| `aider` | CLI chat stream, /clear, /save and reset options. Modes/config documented; no native plugin/schedule contract established here. No native durable scheduler found. [1](https://aider.chat/docs/config/aider_conf.html); [2](https://aider.chat/docs/usage/commands.html); [3](https://aider.chat/docs/usage/modes.html) | Configurable Markdown chat history; multi-process write semantics need tests. No pre-prompt lock documented. E1 file config; scheduler/lock unknown |
| `workbuddy` | Project/task scopes differ local vs cloud; cloud runs are not local DB sessions. Connector can be MCP+CLI or Skill+CLI; personal skills may differ cloud/local. Enterprise docs support cron automation, identity and run/retry logs; edition-specific. [1](https://cloud.tencent.com/document/product/1831/138797); [2](https://cloud.tencent.com/document/product/1831/134525); [3](https://free-plat-test.qcloudcdn.com/docs/workbuddy/From-Beginner-to-Expert-Guide/Function-Description/Automation-Guide); [4](https://cloud.tencent.com/document/product/1831/140236) | Enterprise docs separate local and cloud task environments; edition/tenant matters. No global cross-client FIFO lock. E1 enterprise; scope gate |
| `t3code` | T3 event/projection/session lineage are repo observations. Resource scan comes from repo; product API/lifecycle contract needed. Schedule owner not publicly established. [1](../src/nexus_memory/harnesses_extended.py); [2](../src/nexus_memory/discovery.py); [3](../tests/test_nexus_v1.py) | Repo observes statev2.sqlite, E0 only; not vendor write API. Need app API/hook for pre-LLM lock; file/DB watch is late. E0 repo-only |
| `kiro` | IDE/CLI/Web/Mobile share harness concept; Web schedules remote repos/PRs. Steering, skills, MCP, hooks/custom agents vary by surface. Kiro Web is cloud schedule owner, not local OS timer. [1](https://kiro.dev/docs/how-kiro-works/); [2](https://kiro.dev/docs/web/automations/); [3](https://kiro.dev/docs/cli/chat/configuration/); [4](https://kiro.dev/docs/hooks/types/) | Local store not public contract. Hooks event-specific; no global lock. E1 surface facts |
| `amp` | Schedule wakes same thread with saved prompt/context; runner can be local/cloud/orb. Skills can bundle MCP; remote/local MCP scope differs. First-party thread-bound schedule, resumes same thread by default. [1](https://ampcode.com/docs/customize/skills); [2](https://ampcode.com/docs/customize/mcp); [3](https://ampcode.com/news/schedule); [4](https://ampcode.com/docs/cli/settings) | Thread context/schedule documented; local file layout not compatibility promise. Policies/approval do not guarantee FIFO across processes. E1 schedule/MCP |
| `trae` | Version/region/edition needs pinning; private DB opaque. Custom agents/MCP covered at product-overview level. No schedule contract found. [1](https://www.trae.ai/support) | Official overview confirms agents/tools/skills/MCP; no session store details. No lock hook contract found. E1 overview only |
| `warp-oz` | Scheduled cloud run starts clean session with per-run history. Local MCP settings differ from cloud Oz run-scoped/shared MCP and secrets. Oz cloud cron supports pause/update/delete and separate runs. [1](https://docs.warp.dev/platform/triggers/scheduled-agents); [2](https://docs.warp.dev/guides/external-tools/using-mcp-servers-with-warp); [3](https://docs.warp.dev/agent-platform/cloud-agents/oz-web-app) | Local Warp DB and cloud Oz are separate. No universal local lock. E1 cloud; local E2 pending |
| `windsurf` | Keep legacy Windsurf history separate from Devin Local successor. Legacy workflows/rules and current plugins/skills/MCP/hooks not filename-compatible by assumption. No unified old/new scheduler contract. [1](https://docs.windsurf.com/windsurf/cascade/mcp); [2](https://docs.windsurf.com/windsurf/cascade/workflows) | Current official legacy URLs redirect to Devin docs; Cascade no longer starts new chats. Hook coverage version/surface-specific. E1 transition; local store pending |
| `portable` | Canonical handoff/archive format. Only normalized or opaque-preserved records. Export schedule disabled absent chosen owner. [1](../src/nexus_memory/bundle.py#L64-L90); [2](../src/nexus_memory/model.py) | Nexus archive only; no vendor runtime store. No runtime lock. canonical archive, not Harness |

### H.1 逐 target 研究优先级

1. **最高：私有存储/热重载/锁协议**。对 `claude-desktop-3p-*`、Codex local、Antigravity、Cursor、WorkBuddy、T3 Code、Warp/Oz、Windsurf legacy 在明确 OS/build 上做 E2：路径、DB/WAL（只读）、内存 cache、外部更改/重开、rename/delete/fork、崩溃恢复；未经 API/Hook 不盲写。
2. **调度权属**。先测公开调度面：Cursor Cloud Automations、OpenAI Agents API（云）、Kiro Web、WorkBuddy Enterprise、Warp Oz、Amp、OpenCode；分别记录新 session/旧 thread、executor、身份/环境、忙碌/重试/取消。Claude 本地 loop、Pi 插件另列，不能与云调度混记。
3. **锁强制范围**。Claude Code、Gemini CLI、Antigravity、Cursor Cloud 文档有生命周期 hooks；仅配置且真实走 hook 的入口可强制。无 hook GUI、已有子进程、直接改文件标为 best-effort/advisory，不承诺全局 FIFO。
4. **拆分组合 target**。`claude-desktop-3p-all` 为聚合选择器，`cline-roo` 合并两个产品，`portable` 是 Nexus archive，`warp-oz` 跨 local/cloud，`windsurf` 有新旧产品边界；先按 surface 拆再统计覆盖。
5. **开工门禁**。target 集合来自 `SUPPORTED_TARGETS`；E1 是公开快照，实时共享需 E2/E3 实机与回滚测试。来源不构成长期兼容承诺。


---

## I. Phase 0 首个代码增量：Session Event v1 合约 oracle

已新增可运行的协议 oracle 与 fixtures：[`live_protocol.py`](../src/nexus_memory/live_protocol.py)、[`nexus.session-event.v1.schema.json`](../schemas/nexus.session-event.v1.schema.json)、[`test_live_protocol.py`](../tests/test_live_protocol.py)、[`v1_chain.jsonl`](../tests/fixtures/live_protocol/v1_chain.jsonl)。这不是 `nexusd`，也未开启实时写入或跨 Harness 同步。

**本轮冻结的事件包络**：`schema`, `event_id`, `session_id`, `sequence`, `actor_id`, `fencing_token`, `event_type`, `recorded_at`, `payload`, `prev_hash`, `event_hash`。`sequence` 是每个 session 连续递增的安全整数；`fencing_token` 用十进制字符串承载 `u64`，避免 JSON/JavaScript 数值精度损失；首事件指向全零 `GENESIS_HASH`，后续事件必须同 session、连续序号、匹配前哈希且 fencing token 不得倒退。哈希由固定排序键、紧凑 UTF-8 JSON 编码计算。为保持跨语言确定性，payload 当前只接受 JSON null/bool/string/safe integer/array/object，不接受浮点值；货币或精确小数必须使用整型最小单位或十进制字符串。

**已实现/未实现边界**：纯 Python、零运行时依赖的校验/序列化 oracle；JSON Schema；跨语言链式 fixture；13 个定向测试。没有实现 SQLite event store、lease 服务、FIFO 等待队列、进程间锁、VFS、daemon 或任何 Harness 写入 adapter。协议校验只能检测序号/哈希/fencing-token 回退，不能代替 authoritative coordinator 发放写入权。

**执行验证**：`tests/test_live_protocol.py` 定向 13/13 通过；全仓既有及新增 suite 41/41 通过。使用 `sys.path.insert(0, 'src')` 的测试入口是因为本 checkout 尚未安装为 Python package；不需要新增依赖。


---

## J. Phase 0 第二个代码增量：本机 append-only event store 原型

Rust crate [`nexus-core`](../crates/nexus-core/Cargo.toml) 现实现与 Python oracle 共用的 event parser/hash-chain，以及 [`EventStore`](../crates/nexus-core/src/store.rs)：本机 SQLite WAL 库、schema v1、`BEGIN IMMEDIATE` 事务内读取链头/分配每 session 序号/校验 fence/追加 canonical event/readback replay。Unix 创建 DB 文件后权限收紧至 `0600`；Windows ACL/私有目录安装、升级/备份策略仍未完成。

**并发语义边界**：SQLite 单机事务能原子排序 append；`busy_timeout` 只负责在锁冲突时等待一定时间，不承诺 FIFO、公平调度或分布式锁。`fencing_token` 仍由尚未实现的 coordinator 提供；存储层只拒绝相对前一事件倒退的 token。WAL 数据库只面向同机本地存储，不可把 DB 放到跨主机网络文件系统共享。[rusqlite `Immediate`](https://docs.rs/rusqlite/latest/rusqlite/enum.TransactionBehavior.html)、[rusqlite bundled SQLite](https://docs.rs/crate/rusqlite/latest)、[SQLite WAL 限制](https://www.sqlite.org/wal.html)。

**原型验收**：跨 Rust/Python 共享 fixture 字节级相同；六个 Rust tests 覆盖 fixture、追加/读取链、过期 fence 原子拒绝、多个独立连接并发获得连续序号及 Unix DB/WAL 文件权限；Rust `fmt --check` 通过。该原型仍不是 daemon、FIFO coordinator、VFS 或 Harness adapter。


---

## K. Phase 1 首个端到端运行增量：FIFO 排他会话锁、单激活调度账本、Tier-1 增量同步与 `nexusd` / `nexus-hook`

在 Phase 0 协议与本地 `EventStore` 基础上，[`crates/nexus-core`](../crates/nexus-core/Cargo.toml) 已推进至 `v0.2.0`（Schema v2，向下兼容 v1），补齐了权威协调层、Tier-1 增量调制解调层与本地常驻守护进程：

1. **权威 FIFO 会话锁与栅栏协调器（[`coordinator.rs`](../crates/nexus-core/src/coordinator.rs)）**：
   - 按 `session_id` 独立加锁（不同会话及并发子代理互不阻塞）；
   - `AcquireMode::InteractiveFailFast`：空闲即授租（`SessionLease` + 单调持久化 `fencing_token`），冲突立即拒绝并返回持锁者元数据；同一存活 `(actor_id, owner_pid, proc_start_tag)` 在同一轮次内（如 `UserPromptSubmit` → `PreToolUse`）可幂等重入续租；
   - `AcquireMode::QueueFifo`：落盘 `session_lock_waiters(ticket_seq AUTOINCREMENT)`，前序持锁者释放或异常退出时严格按先入先出顺序晋升队首并递增 `fencing_token`；
   - **崩溃自愈与防僵尸写**：结合 Lease TTL 与 OS 进程探活（Unix `kill(pid, 0)`，`OsProcessProbe`），持锁进程 `SIGKILL` 后无需苦等 TTL 即可立即回收；`append_fenced` 在同一 `BEGIN IMMEDIATE` 事务内强制校验活跃 `(lease_id, actor_id, fencing_token)`，过期僵尸写被原子拒绝（`StoreError::FencedOut`）；无 Hook GUI 越权变更可写入 `quarantined_conflicts` 隔离账本而不污染主链。
2. **单激活执行器定时任务与槽位幂等账本（[`scheduler.rs`](../crates/nexus-core/src/scheduler.rs)）**：
   - 新注册定时任务强制默认 `enabled = false` 直至显式 `approve_schedule`；
   - `project_schedule_for_harness` 严格实施单执行器规则（仅被委托的 `active_executor_harness` 为 `enabled_in_target = true`，其余 Harness 一律投影为只读禁用 shadow）；
   - `claim_schedule_slot` 强制 `UNIQUE(schedule_id, scheduled_slot_utc)` 防重放幂等，并在 `bound_session` 模式下自动接入 FIFO 会话锁队列（人机同会话零撞车）。
3. **Tier-1 实时增量调制解调与防回环投影（[`adapters.rs`](../crates/nexus-core/src/adapters.rs)）**：
   - 维护 `projects`、`section_groups` / `section_memberships`（与 Project 解耦）、`harness_session_bindings` 与 `sync_echo_guards`；
   - 支持 **Claude Code CLI** (`.jsonl`) 与 **OpenAI Codex CLI** (`rollout-*.jsonl` + `session_index.jsonl`) 的 `\n` 边界安全增量字节偏移尾随摄取（忽略未刷盘半行）、连续同角色消息自动合并（防 `400 Invalid Params`）、配对 `call_id` 保留及基于内容 SHA-256 的回环抑制（`echo_suppressed`）。
4. **本地守护进程与原生阻塞钩子（[`ipc.rs`](../crates/nexus-core/src/ipc.rs)、[`nexusd.rs`](../crates/nexus-core/src/bin/nexusd.rs)、[`nexus-hook.rs`](../crates/nexus-core/src/bin/nexus-hook.rs)、[`nexus.rs`](../crates/nexus-core/src/bin/nexus.rs)）**：
   - Unix Domain Socket 权限收紧为目录 `0700` / 套接字 `0600`，并针对 macOS 104 字节 `SUN_LEN` 限制内置超长路径回退（`/tmp/nxm-<euid>/nexusd.sock`）；
   - `nexus-hook` 通过 `getppid()`（或 `--owner-pid` / `NEXUS_OWNER_PID`）绑定父级 Harness 进程生命周期：在 `UserPromptSubmit` / `PreToolUse` 冲突时向 `stderr` 输出持锁方详情并以 **Exit Code 2** 在调用 LLM 前同步阻断；在 `Stop` 时增量摄取本轮新对话并释放锁（绝不返回 Exit 2 避免死循环）；在 `SessionStart` 时按需将落后的本地会话追平至最新规范序号。

**本机实测与验收数据（macOS / `rustc 1.95.0 --release`）**：
- 代码质量：`cargo fmt --check` 通过；`cargo clippy --all-targets -- -D warnings` **0 警告**；
- 测试套件：Rust **11/11 通过**（6 个核心单测 + [`live_phase1_e2e.rs`](../crates/nexus-core/tests/live_phase1_e2e.rs) 5 个端到端进程级并发/崩溃/双向同步/调度幂等测试）；Python 全量回归 **41/41 通过**；
- Release 产物体积：`nexusd` **2.86 MiB**（内嵌 SQLite）、`nexus-hook` **0.88 MiB**、`nexus` **0.91 MiB**；
- 本机实测延迟（200 次 UDS 往返 / 50 次完整子进程冷启动）：
  - `nexusd` UDS IPC Ping 往返：**P50 = `13.5 µs`**，**P95 = `23.7 µs`**，**P99 = `71.8 µs`**；
  - `nexus-hook` 完整子进程冷启动（含进程派生 + JSON 解析 + UDS 寻址与授租）：**P50 = `2.89 ms`**（冲突 Exit-2 阻断 **P50 = `2.81 ms`**）。
- **当前未实现边界**：本增量已完成本地守护进程、FIFO 协调器、调度幂等账本及 Claude Code ↔ Codex 增量同步/钩子闭环；尚未实现文件监听后台自动轮询线程（`FSEvents`/`inotify`/`ReadDirectoryChangesW`）、其余 Tier-1/Tier-2 Harness（Antigravity / T3 Code / WorkBuddy / OpenCode / Pi / Gemini CLI / Cursor）的实时增量适配器、OS Keychain 密钥注入器以及 Phase 2 的可选 VFS 挂载层。


---

## L. Phase 1 完整闭环增量（`nexus-core v0.3.0` / Schema v3）：全矩阵 Tier-1 实时适配器、统一资源平面与后台自动增量监听

在 Milestone 1 基础上，[`crates/nexus-core`](../crates/nexus-core/Cargo.toml) 已推进至 `v0.3.0`（SQLite Schema v3，无缝向下兼容 v1/v2），补齐了 Phase 1 剩余三大核心子系统：

1. **全矩阵 Tier-1 实时增量适配器与三通道强隔离（[`adapters.rs`](../crates/nexus-core/src/adapters.rs)、[`adapters_tier1.rs`](../crates/nexus-core/src/adapters_tier1.rs)）**：
   - **Antigravity**：增量摄取与投射 `brain/<conv-id>/.system_generated/logs/transcript.jsonl`（自动解包 `<USER_REQUEST>` 与工具调用）+ `metadata.json` 侧车，并支持以只读模式（`SQLITE_OPEN_READ_ONLY`）从 `conversation_summaries.db` 富化标题、`file://` 工作区、Project、`group_id`（映射至解耦的 `section_groups`）与父子 Subagent 血缘；
   - **Pi（原生多分支树状 DAG）**：支持 v3 `type: "session"` 头及带 `id`/`parentId` 的分支节点与 `compaction` 节点无损双向同步，Canonical Store 保留 `node_id` / `parent_node_id`，确保多分叉会话往返不扁平化；
   - **Gemini CLI**：增量摄取与投射 `tmp/<slug>/chats/session-*.json`（计算 `projectHash = sha256(cwd)`、自动维护 `.project_root` 并无损合并 `projects.json`），同时 `nexus-hook` 原生支持 Gemini CLI `BeforeAgent` / `BeforeTool` / `AfterAgent` 钩子协议（冲突时输出 `{"decision":"deny","reason":...}` 并以 Exit Code 2 阻断）；
   - **OpenCode**：同时支持单文件 `{info, messages}` JSON 与真实拆分式 `storage/{session,message,part}` 存储树的复合摘要回环抑制及 `O(delta)` 游标增量摄取/投射；
   - **WorkBuddy**：增量解析 `projects/<encoded-cwd>/<id>.jsonl`（剥离 `<system-reminder>`、解包 `<user_query>`），并以 WAL 事务安全写入 `workbuddy.db`（`sessions` + `workspaces`，完整保留 `section_groups` ↔ `group_id`/`group_title`）；
   - **T3 Code**：通过只读 WAL 连接增量读取 `statev2.sqlite`（`orchestration_v2_projection_*`、`projection_projects`、`tags`、`lineage`），投射前自动检查 `orchestration_v2_projection_runs` 是否存在运行中（`running`/`starting`/`preparing`）任务，遇到在途运行立即拒绝盲写（`StoreError::Conflict`），空闲时在单次 `BEGIN IMMEDIATE` 事务内写入事件与投影表并执行 `PRAGMA wal_checkpoint(PASSIVE)`；
   - **Claude Desktop 3P 三通道强隔离**：严格区分 `claude-desktop-3p-chat`、`claude-desktop-3p-cowork`（侧车自动剥离 `emailAddress`/`authToken`/`sessionKey`/`cookie` 等 PII 字段，跨通道混读立即报 `StoreError::Conflict`）以及 `claude-desktop-3p-code`（强制执行 `(encodedProjectDir, cliSessionId)` 双键校验 `verify_desktop_3p_code_join_rs`）。
2. **统一资源平面实时同步（[`resources.rs`](../crates/nexus-core/src/resources.rs) + Schema v3 `skills_registry` / `mcp_registry` / `plugins_registry`）**：
   - **零凭证泄漏纯 Rust 脱敏引擎**：在入库与投射前对所有 MCP `env`/`headers` 及技能 Markdown 文本执行确定性高精度脱敏（覆盖 Anthropic `sk-ant-*`、OpenAI `sk-proj-*`/`sk-*`、GitHub `ghp_*`/`github_pat_*`、AWS `AKIA*`、Google `AIza*`、Stripe、Slack、NPM、JWT、`Bearer` 与 PEM 私钥），统一转化为 `${ENV_VAR}` 占位符，确保 `canonical.sqlite` 与目标配置零明文密钥；
   - **Skills 路径包含与 CoW/物理拷贝部署**：严格校验 `SKILL.md` frontmatter `name == dir_name`，拒绝任何 `..` 越界与符号链接逃逸；部署时在 macOS 上优先调用 `libc::clonefile` 实现 APFS Copy-on-Write 零拷贝克隆（跨卷或非 macOS 自动回退为 `0600` 原子常规文件拷贝），绝不生成 symlink，100% 兼容 Antigravity `.agents/skills`；
   - **MCP 跨格式手术式无损合并**：保留目标配置文件中所有无关用户字段（如 `editorFontSize`、`model`、`GOOSE_PROVIDER`），支持 JSON（Claude/Cursor/Gemini/Kiro `mcpServers`、OpenCode `mcp`、Zed `context_servers`）、Codex `config.toml`（受管区块 `[mcp_servers.*]`）与 Goose `config.yaml`（受管区块 `extensions:`）；
   - **Plugins 三级治理账本**：区分 `P1_declarative`（默认可启用）、`P2_hook`（可执行钩子默认强制 `enabled = false`，须显式 `approve_plugin`）与 `P3_native_ext`（原生扩展兼容清单）。
3. **无饥饿单线程后台自动尾随与冲突隔离引擎（[`watcher.rs`](../crates/nexus-core/src/watcher.rs)、[`ipc.rs`](../crates/nexus-core/src/ipc.rs)）**：
   - `nexusd` 在单线程仲裁主循环内结合截止时间（deadline-aware `last_watch_tick`）与内核 `libc::poll()`：空闲时零轮询空转，IPC 请求到达时微秒级唤醒，高频 IPC 负载下亦绝不饿死后台监听周期；
   - 基于 `watcher_cursors(last_mtime_ms, last_size_bytes)` 实现未变更绑定 `O(1)` 零文件读取跳过；
   - 当无 Hook 的外部客户端在另一 Harness 持有排他锁期间并发篡改绑定会话文件时，自动拒绝并入规范主链，并将脱敏后的分叉增量写入 `quarantined_conflicts` 隔离账本；开启 `--eager-sync` 时自动将新增回合实时投射至未加锁的兄弟 Harness。

**本机实测与跨语言差分一致性验收（macOS / `rustc 1.95.0 --release`）**：
- 代码质量与安全基线：`cargo fmt --check` 通过；`cargo clippy --offline --all-targets -- -D warnings` **0 警告**；原始基线文档 `NEXUS_MEMORY_V2_LIVE_PLATFORM_PLAN_2026-11-27.md` SHA-256 保持 `0f655fedfab0c5a47807e27d1c6f7bdfa715d58bb8d507b82c5bd94b2b0d4404` 零字节改动；
- 测试套件：Rust **16/16 全部通过**（含新增 [`live_phase1_tier1_and_resources.rs`](../crates/nexus-core/tests/live_phase1_tier1_and_resources.rs) 全矩阵往返、3P 三通道隔离、密钥零残留验证、真实 `nexusd` 后台自动尾随+异构锁冲突隔离，以及直接调用 Python `nexus_memory` v0.0.1 解析器验证 Rust 投射产物的跨语言差分一致性测试）；Python 全量回归 **41/41 全部通过**；
- Release 产物体积：`nexusd` **3.5 MiB**、`nexus-hook` **1.0 MiB**、`nexus` **1.0 MiB**。
- **后续 Phase 2 演进边界**：Phase 1 核心本地权威存储、FIFO 排他锁、全矩阵 Tier-1 增量调制解调、统一资源平面与后台监听闭环已全部就绪；后续可按需扩展 Tier-2 IDE SQLite（如 Cursor `state.vscdb` / Windsurf / Warp `warp.sqlite`）增量桥接、OS Keychain 运行时环境变量安全注入器，以及可选只读投影视图 / VFS 层。


---

## M. Phase 2 & 3 全平台完备交付增量（`nexus-core v0.4.0` / Schema v4）：25 目标全矩阵实时同步、有界存储/内存/WAL 治理、资源自动联动、OS 密钥保险库、ACP 锁代理、有界 LRU VFS 与本地控制台

针对真实高频跨端工作流与长期常驻内存/磁盘安全要求，[`crates/nexus-core`](../crates/nexus-core/Cargo.toml) 已演进至 `v0.4.0`（SQLite Schema v4，向下兼容 v1/v2/v3），将调研规划中的全部核心能力一次性补齐并通过实机端到端验收：

1. **性能陷阱根除与有界存储/内存/WAL 自治（[`storage_gc.rs`](../crates/nexus-core/src/storage_gc.rs)、[`adapters.rs`](../crates/nexus-core/src/adapters.rs)、[`adapters_tier1.rs`](../crates/nexus-core/src/adapters_tier1.rs)、[`store.rs`](../crates/nexus-core/src/store.rs)）**：
   - **真 `O(delta)` 增量尾随与流式哈希**：消除大文件增量尾随时的整文件 `fs::read()` 内存峰值，改为 `fs::metadata().len()` 预检 + 固定 64 KiB 缓冲 `streaming_file_sha256` + `seek(start_offset)` 尾部切片读取；实测 10+ MiB Claude Code JSONL 追加单轮对话增量摄取耗时 **< 100 ms**；
   - **消除 `O(N^2)` 会话长度扫描**：新增主键 `O(1)` 查询 `EventStore::session_head_sequence`，消除 `commit_ingested_drafts` / `ResolveSession` / `SyncIfStale` 中的整链加载；
   - **防无限备份膨胀与 CAS 去重回收**：引入 `backup_snapshots`（按内容 SHA-256 物理去重、相同内容零新文件、严格执行 `max_backups_per_target` 与 `max_total_backup_bytes` 顶帽、支持 `restore_latest_backup`）与 `cas_blobs`（引用计数 + 归零回收）；
   - **周期自动 GC 与诊断（`nexus gc` / `nexus doctor` / `nexusd --gc-interval-secs`）**：清理过期 echo guards、失效 watcher 游标、超期冲突与调度历史、崩溃遗留 `.nexus-tmp-*`/`.cow-tmp-*` 孤儿临时文件，并执行 `PRAGMA wal_checkpoint(TRUNCATE); PRAGMA optimize; PRAGMA shrink_memory;`，同时通过 `libc::getrusage` 实时上报进程峰值 RSS。
2. **Claude Code ↔ Codex 全链路实时联动（Skill + MCP + Session 含工具调用历史）（[`watcher.rs`](../crates/nexus-core/src/watcher.rs)、[`resources.rs`](../crates/nexus-core/src/resources.rs)、[`adapters.rs`](../crates/nexus-core/src/adapters.rs)）**：
   - 新增 `resource_watch_roots` 表与 `nexus watch-resources`：后台 `nexusd` 以 `O(1)` stat 签名监听注册目录内的 Skills 与 MCP 配置；在 Claude Code 新增 Skill 与 MCP（含原始密钥）并执行调用该 Skill 与 MCP 工具的会话后，`nexusd` 无需人工干预自动完成：
     1. 通过 APFS CoW / `0600` 物理拷贝部署 `.codex/skills/<skill>/SKILL.md`（绝非 symlink）；
     2. 手术式更新 `.codex/config.toml`（完整保留已有 `model` / `approval_policy` 等配置），将敏感密钥强制剥离为 `${ENV_VAR}`（`canonical.sqlite` 与 `.codex/config.toml` 均零明文残留），且不覆写作者侧原生 `.mcp.json`；
     3. 解析 Claude Code `tool_use`（含 `Skill` 与 `mcp__*` 工具调用）与 `tool_result` 块并配对投射为 Codex `function_call` + `function_call_output`，且后续轮询严格零回环、零重复事件。
3. **补齐全部 12 个 Tier-2 实时双向适配器（完整覆盖 22 个 Harness / 25 个目标）（[`adapters_tier2.rs`](../crates/nexus-core/src/adapters_tier2.rs)）**：
   - 一次性补齐 `cursor`（`state.vscdb` `cursorDiskKV`/`ItemTable` 只读 WAL CDC 与安全投射）、`windsurf`、`cline-roo`、`dsh`（V4）、`goose`、`continue`、`zed`、`aider`（`.aider.chat.history.md`）、`kiro`（`kiro.cli.v3`）、`amp`、`trae` 与 `warp-oz`（只读脱敏 `warp.sqlite` + `warp.oz.session.v1` JSON）的增量摄取、回环抑制与投射，全部 12 个适配器均通过 Python `v0.0.1` 解析器差分一致校验。
4. **OS 密钥保险库、ACP JSON-RPC 锁代理、有界 LRU VFS、跨平台服务清单与本地只读控制台**：
   - **Secret Vault（[`vault.rs`](../crates/nexus-core/src/vault.rs) / `nexus vault`）**：提供 `OsKeychainVault`（macOS `security` / Linux `secret-tool`）与 `0600` `PrivateFileVault`，通过 `resolve_mcp_env_template` 仅在进程内存中解析 `${ENV_VAR}`；
   - **ACP 预执行锁代理（[`acp_proxy.rs`](../crates/nexus-core/src/acp_proxy.rs) / [`nexus-acp-proxy`](../crates/nexus-core/src/bin/nexus-acp-proxy.rs)）**：拦截 Zed / Kiro / OpenCode ACP / Goose 的 `session/prompt`，会话被他端锁定时以标准 JSON-RPC `-32001` 原地阻断，响应结束自动释放租约；
   - **Mode A 有界内存 LRU VFS 后端（[`vfs.rs`](../crates/nexus-core/src/vfs.rs)）**：强制执行 SQLite WAL 豁免规则（拒绝虚拟化 `.sqlite`/`.vscdb`/`-wal`/`-shm`）、写访问 `-EBUSY` 锁校验，以及默认 `16 MiB` 硬顶 LRU 缓存淘汰；
   - **跨平台服务清单与加固 `127.0.0.1` 控制台（[`service_dashboard.rs`](../crates/nexus-core/src/service_dashboard.rs) / `nexus service-manifest` / `nexus dashboard`）**：生成 macOS `launchd` `.plist`、Linux `systemd --user` 与 Windows Task Scheduler XML，并提供带 Bearer/Token 鉴权与 `nosniff`/`no-store` 头的本机只读状态控制台（`/` HTML 与 `/api/status` JSON）。

**本机实测与全量回归验收（macOS / `rustc 1.95.0 --release`）**：
- 代码质量与基线不可变检查：`cargo fmt --check` 通过；`cargo clippy --offline --all-targets -- -D warnings` **0 警告**；`git diff --check` 零告警；基线文档 `NEXUS_MEMORY_V2_LIVE_PLATFORM_PLAN_2026-11-27.md` SHA-256 仍为 `0f655fedfab0c5a47807e27d1c6f7bdfa715d58bb8d507b82c5bd94b2b0d4404`；
- 测试矩阵：Rust **20/20 全部通过**（6 个核心单测 + 5 个 [`live_phase1_e2e.rs`](../crates/nexus-core/tests/live_phase1_e2e.rs) + 5 个 [`live_phase1_tier1_and_resources.rs`](../crates/nexus-core/tests/live_phase1_tier1_and_resources.rs) + 4 个 [`live_phase2_3_full_platform.rs`](../crates/nexus-core/tests/live_phase2_3_full_platform.rs)，总计 0.95s）；Python `v0.0.1` 全量回归 **41/41 全部通过**（3.32s）；
- Release 产物体积：`nexusd` **3.7 MiB**、`nexus` **3.3 MiB**、`nexus-acp-proxy` **1.3 MiB**、`nexus-hook` **1.2 MiB**。


---

## N. 缺口清零与 8 客户端零手工绑定实时同步网闭环验收（`nexus-core v0.5.0` / Schema v5）

在 `v0.4.0` 全量代码审计识别出的 A1–A9（功能/接线缺口）与 B1–B6（真实二进制/多端端到端实测缺口）基础上，[`crates/nexus-core`](../crates/nexus-core/Cargo.toml) 已推进至 `v0.5.0`（SQLite Schema v5，无缝向下兼容 v1–v4），逐项补齐实现并通过真实进程级验收：

1. **【A1 + B4】8 大 Tier-1 客户端零手工 `bind` 自动发现与全网实时同步（[`mesh_sync.rs`](../crates/nexus-core/src/mesh_sync.rs) + `session_watch_roots`）**：
   - 新增 `nexus watch-mesh` 与一键引导命令 `nexus bootstrap --home <dir> --project <dir>`，覆盖全部 **8 大 Tier-1 客户端**（`claude-code`、`codex`、`antigravity`、`gemini-cli`、`opencode`、`pi`、`workbuddy`、`t3code`）；
   - `nexusd` 后台监听自动扫描 8 端新建会话，无需手工 `bind` 即自动创建 Canonical Session、提取并注册 `projects`、派生并绑定其余 7 端原生路径（含 Codex `session_index.jsonl`、Gemini `projects.json`、WorkBuddy `workbuddy.db`、T3 Code `statev2.sqlite` `projection_projects`/`projection_threads`/`projection_messages`、Antigravity `metadata.json`、OpenCode `storage/{session,message,part}`、Pi v3 DAG），并在任一端继续对话时反向同步回全网 8 端，严格零回环。
2. **【A2】8+ 客户端 Skills / MCP / Rules 自动同步补齐与 LWW 修复（[`resources.rs`](../crates/nexus-core/src/resources.rs) + `rules_registry`）**：
   - 补齐 `antigravity`、`workbuddy`、`t3code`、`cline-roo`、`pi` 及 `goose` YAML（`parse_goose_yaml_mcp_servers`）的 MCP 扫描；
   - 将 Skills / MCP / Rules 扫描顺序改为按文件实际 mtime 升序（**最新修改胜出 LWW**），彻底根除反向编辑（如 Codex 修改既有 Skill 后）被旧副本覆盖的缺陷；
   - 新增跨端 Rules/Instructions 同步（`CLAUDE.md` ↔ `AGENTS.md` ↔ `GEMINI.md` ↔ `.agents/rules/nexus-rules.md` ↔ `.cursorrules` 等），相同内容跳过覆写防止 mtime 抖动。
3. **【A3 + A4 + A5 + A6 + A7 + A8 + A9】全链路补齐**：
   - **A3**：暴露 `projects` / `project-add` / `sections` / `section-bind` 至 IPC 与 `nexus` CLI；
   - **A4**：`project_to_claude_code` 支持配对 `tool_use` + `tool_result` 反向投射并严格维持 Anthropic 角色交替协议（Codex ↔ Claude Code 双向工具调用无损往返）；
   - **A5 + A7**：将 `maybe_record_auto_backup` 接入 MCP/Rules/Hooks 写路径，新增 `nexus install-hooks` 与一键原子回滚 `nexus rollback <target_path>`；
   - **A6**：新增 `nexus mcp-exec <server_name>`，从 Vault + 进程环境仅在内存中注入 `${ENV_VAR}` 并直接派生 MCP 子进程，SQLite 与磁盘配置零明文；
   - **A8**：补齐 `nexus schedule <list|register|approve|claim|project|runs>` 并在 `nexusd` 主循环接入 `tick_due_schedules` 自动按 `interval`/`once` 幂等认领槽位；
   - **A9**：补齐 Windows 非 Unix `serve_ipc_unix_full` 的非阻塞后台 watch + 周期 GC 调度循环。
4. **【B1–B6】真实二进制与多端实测全覆盖**：
   - [`live_eight_client_mesh_e2e.rs`](../crates/nexus-core/tests/live_eight_client_mesh_e2e.rs)：真实 `nexusd` + `nexus bootstrap` 8 端 Skills/MCP/Rules/LWW 反向编辑/零手工绑定新会话自动发现/Codex 追问反向全网同步 + 双向工具调用往返；
   - [`live_binaries_and_gaps_e2e.rs`](../crates/nexus-core/tests/live_binaries_and_gaps_e2e.rs)：真实 `nexus-acp-proxy` 包裹 Python mock ACP Agent（`-32001` 拦截/透传/释锁）、真实 `nexus-hook` 覆盖 Gemini CLI (`BeforeAgent`/`BeforeTool`/`AfterAgent` + deny JSON) / Codex / `SessionStart` 追平、真实 `nexus` CLI 全命令黑盒实测（含 `install-hooks`+`rollback`、`vault`+`mcp-exec`、`schedule` 自动触发、真实 `nexusd --gc-interval-secs 1` 后台清扫孤儿 tmp）、以及真实 `warp.sqlite` 只读摄取+`server_conversation_token` 零泄漏+Python `parse_warp_sqlite` 差分一致。

**本机全量回归实测（macOS / `rustc 1.95.0 --release`）**：
- 代码质量与基线检查：`cargo fmt --check` 通过；`cargo clippy --offline --all-targets -- -D warnings` **0 警告**；`git diff --check` 无告警；基线 `NEXUS_MEMORY_V2_LIVE_PLATFORM_PLAN_2026-11-27.md` SHA-256 保持 `0f655fedfab0c5a47807e27d1c6f7bdfa715d58bb8d507b82c5bd94b2b0d4404`；
- 测试矩阵：Rust **26/26 全部通过**（2.55s）；Python `v0.0.1` 回归 **41/41 全部通过**（3.33s）；
- Release 产物体积：`nexusd` **4.1 MiB**、`nexus` **3.6 MiB**、`nexus-acp-proxy` **1.4 MiB**、`nexus-hook` **1.3 MiB**。
- **如实保留的系统外部边界（Bucket C）**：OS 内核级 FUSE/FSKit/WinFsp 挂载依赖宿主系统扩展（当前默认 Mode B 物理/APFS CoW 镜像，VFS 核心后端见 [`vfs.rs`](../crates/nexus-core/src/vfs.rs)）；文件监听采用零外部依赖的 `libc::poll()` + `O(1)` stat 游标；全部测试严格在隔离沙箱执行，绝不修改本机真实 `$HOME` 或系统钥匙串。


---

## O. 生产级深层隐患清零增量（`nexus-core v0.6.0` / R1–R7）：内核 `kqueue`/`inotify` 瞬时唤醒、全 22 客户端自动发现网、资源删改撤回与 Python↔Rust 密码学冷导通

在 `v0.5.0` 之后进行的第二轮深度隐患排查中，共定位并彻底清零 **7 项生产级隐患（R1–R7）**（并在验收测试过程中当场捕获并根治了 3 个真实隐蔽缺陷：macOS `poll(kq_fd)` 边缘唤醒问题、OpenCode 晚刷盘 `storage/part/` 导致游标提前推进问题、以及 `PRAGMA optimize` 放在 `wal_checkpoint(TRUNCATE)` 之后残留 16 KiB WAL 问题）：

1. **【R3】原生内核事件多路复用瞬时唤醒（[`fs_notify.rs`](../crates/nexus-core/src/fs_notify.rs) + [`ipc.rs`](../crates/nexus-core/src/ipc.rs)）**：
   - macOS 使用零新增依赖的原生 `kqueue(2)` 单循环多路复用（同队列注册 `EVFILT_READ` IPC 套接字与上限 `128` fd 的 `EVFILT_VNODE` `O_EVTONLY` 文件/目录监听，零 fd 泄露）；Linux 使用原生 `inotify_init1(2)` + `poll(2)`；
   - 实测在 `--watch-interval-ms 10000`（10 秒兜底周期）下，Claude Code 追加新回合后内核 **< 1 秒瞬时唤醒** `nexusd` 完成跨端投射。
2. **【R1】OpenCode `storage/part/` 晚刷盘双层修复（[`watcher.rs`](../crates/nexus-core/src/watcher.rs) + [`adapters_tier1.rs`](../crates/nexus-core/src/adapters_tier1.rs)）**：
   - `stat_binding_locator` 补齐 `storage/part/<msg_id>/*` stat 聚合；`ingest_opencode_session` 改为按已物化非空消息数推进游标，确保晚于消息头落盘的 `part/` 内容绝不漏摄。
3. **【R2】22 客户端全矩阵零绑定自动发现网（[`mesh_sync.rs`](../crates/nexus-core/src/mesh_sync.rs) + `nexus bootstrap --all-harnesses`）**：
   - `discover_harness_sessions` 与 `derive_sibling_target_paths` 从 8 个 Tier-1 扩展覆盖至全部 **22 个 Harness（23 个存储目标，含 12 个 Tier-2 与 Claude Desktop 3P `chat`/`cowork`/`code`）**；
   - 实测从非 Claude 源头（**Pi** 与 Tier-2 **Zed**）新建会话，自动发现并同步至 Cursor `state.vscdb`、Windsurf、Kiro、Amp、Trae、Warp、Claude 3P 及全量 Tier-1 端。
4. **【R4 + R6】删除撤回传播、Hooks 卸载、服务启停安装与既有会话首次原始备份**：
   - 新增 `nexus skill-remove` / `mcp-remove` / `rule-remove`、`nexus uninstall-hooks`、`nexus service-install` / `service-uninstall`（支持 `--target-dir` 沙箱或系统默认路径）；
   - 新增 `maybe_record_initial_backup_once` 接入会话首次覆盖前的一次性原始快照（后续对话零增长，支持 `nexus rollback` 无损还原）。
5. **【R5】Python `v0.0.1` ↔ Rust `canonical.sqlite` 密码学互操作桥（[`live_bridge.py`](../src/nexus_memory/live_bridge.py) + [`test_live_bridge.py`](../tests/test_live_bridge.py)）**：
   - 支持任意 Python `ConversationGraph` 脱敏并按 `nexus.session-event.v1` SHA-256 哈希链幂等冷导入 `canonical.sqlite`，Rust `EventStore::list_session` 直接通过全链密码学校验并继续追加，Python 可反向导出。
6. **【R7】300 回合高并发浸泡压测 & WAL 零字节截断验证**：
   - 将 [`storage_gc.rs`](../crates/nexus-core/src/storage_gc.rs) 中 `PRAGMA optimize;` 移至 `PRAGMA wal_checkpoint(TRUNCATE)` 之前；10 并发线程写入 300 条哈希链事件后执行 GC，实测 `-wal` 严格归零（**0 字节**）、峰值 RSS 严格受控（**< 128 MiB**）。

**本机全量回归实测（macOS / `rustc 1.95.0 --release`）**：
- 代码质量与基线检查：`cargo fmt --check` 通过；`cargo clippy --offline --all-targets -- -D warnings` **0 警告**；`git diff --check` 无告警；原始基线 `NEXUS_MEMORY_V2_LIVE_PLATFORM_PLAN_2026-11-27.md` SHA-256 保持 `0f655fedfab0c5a47807e27d1c6f7bdfa715d58bb8d507b82c5bd94b2b0d4404`；
- 测试矩阵：Rust **31/31 全部通过**（3.78s，含新增 [`live_kernel_push_22mesh_and_soak_e2e.rs`](../crates/nexus-core/tests/live_kernel_push_22mesh_and_soak_e2e.rs) 5 项生产级验收）；Python 回归 **42/42 全部通过**（3.43s）；
- Release 产物体积：`nexusd` **4.2 MiB**、`nexus` **3.6 MiB**、`nexus-acp-proxy` **1.4 MiB**、`nexus-hook` **1.3 MiB**。


---

## P. 稳步推进阶段 1（`nexus-core v0.7.0` / Schema v6）：FTS5 中英文全文检索、安全会话 Fork、冲突处置闭环与真实浏览器 GUI 全交互验收

按照“每阶段聚焦闭环、代码/安全/CLI/真实浏览器 GUI 全部实测过关再推进下一阶段”的节奏，[`crates/nexus-core`](../crates/nexus-core/Cargo.toml) 推进至 `v0.7.0`（SQLite Schema v6，无缝兼容并自动回填 v1–v5 数据）：

1. **Schema v6 SQLite FTS5 全文检索、安全会话 Fork 与冲突处置（[`store.rs`](../crates/nexus-core/src/store.rs)、[`search.rs`](../crates/nexus-core/src/search.rs)）**：
   - 新增虚拟表 `session_events_fts USING fts5(..., tokenize = 'unicode61')`，`EventStore::initialize` 自动将 v5 及更早数据库无缝迁移并回填索引，`append_in_tx` 在同一 ACID 事务内自动维护索引；
   - `search_sessions_fts` 同时支持英文/标识符 `bm25` 排序检索（如 `wal_checkpoint`）与中文/标点子串自动回退检索（如 `实时同步`、`PR #42`），并支持按 `project_id` 过滤；
   - 新增 `fork_session`（在源会话被排他锁定时亦可零等待克隆出未加锁 `relation_kind = "fork"` 分支，保留 `root_session_id`/`parent_session_id`/`project_id` 与完整 SHA-256 链）及 `resolve_quarantined_conflict`（支持 `promote_fork` 脱敏转分支或 `dismiss` 清除）；
   - 同步接入 IPC (`nexus.ipc.v1`) 与 `nexus` CLI：`nexus sessions`、`nexus search`、`nexus fork`、`nexus conflicts [session_id]`、`nexus conflict-resolve`。
2. **加固交互式 `127.0.0.1` Local Control Center（[`service_dashboard.rs`](../crates/nexus-core/src/service_dashboard.rs)、[`dashboard_ui.html`](../crates/nexus-core/src/dashboard_ui.html)）**：
   - 将原只读状态页升级为零 CDN、自适应深浅色与移动端响应式的完整控制台，内置 5 个 ARIA 标签页：`Overview & Locks`（活跃写锁 + `Fork`/`Force Unlock` + Projects/Section Groups）、`Sessions & FTS5 Search`（中英文全文检索 + 项目筛选 + 会话时间线抽屉 + 一键 `Fork This Session`）、`Conflicts`（脱敏预览 + `Promote to Fork`/`Dismiss`）、`Resources`（Skills/脱敏 MCP/Rules/P1-P3 Plugins 审批切换）、`Schedules & GC`（单执行器调度启停 + 一键维护 GC）；
   - HTTP 安全基线：`127.0.0.1` 仅本机绑定、全 API Bearer Token 校验、`POST` 强制拒绝跨站 `Origin`（防 CSRF）、非本机 `Host` 拒绝（防 DNS Rebinding）、256 KiB 请求体上限、`X-Content-Type-Options: nosniff`、`X-Frame-Options: DENY`、严格 `Content-Security-Policy`、`Cache-Control: no-store`、`/favicon.ico` 返回 `204 No Content`。
3. **本阶段实测期间当场捕获并根治的 3 个真实隐患**：
   - **并发事件丢失修复（[`ipc.rs`](../crates/nexus-core/src/ipc.rs)）**：在 5 线程并发回归测试中捕获到 `run_watch_tick()` 结束后调用 `drain_fs_events()` 会误吞 tick 期间到达的外部文件写入 `EVFILT_VNODE` 通知（TOCTOU 竞态）；移除该后置 drain 后（依赖既有 `sync_echo_guards` + 游标幂等），连续 5 轮高并发 `kqueue` 压测 **100% 稳定通过**；
   - **数据库 URI 凭据脱敏补漏（[`resources.rs`](../crates/nexus-core/src/resources.rs)）**：在真实浏览器 GUI 检查 `Resources` 页时发现 `DATABASE_URL = "postgres://user:supersecret@localhost/db"` 未计入脱敏；已补充 `*_URL`/`*_URI`/`*_DSN` 键识别与 `scheme://user:pass@host` 凭据脱敏，`postgres` 与 `github` 均实测 `1 stripped`、零明文入库；
   - **移动端标题与 KPI 卡片排版修复（[`dashboard_ui.html`](../crates/nexus-core/src/dashboard_ui.html)）**：在 iPhone 14 Pro Max (`430×932`) 真实截图审查中发现 `.brand` 缺少换行且第 5 张 KPI 卡孤立半宽，已修复为单行标题+折行徽章+底部通栏 KPI 卡，实测 `scrollWidth === innerWidth === 430`（0px 横向溢出）。
4. **阶段 1 验收矩阵（含真实浏览器 GUI 自动化）**：
   - 新增 [`live_control_center_fts_and_fork_e2e.rs`](../crates/nexus-core/tests/live_control_center_fts_and_fork_e2e.rs)（4 组深度 E2E：中英文/标点 FTS5 与 v5→v6 回填、锁态 Fork 与冲突脱敏转分支、17 项真实 TCP HTTP 安全与 REST API 变更校验、真实 `nexusd`+`nexus` CLI 黑盒测试）；
   - **真实 Chromium 浏览器自动化验收**：在隔离沙箱启动 release 版 `nexus dashboard`，实际点击并验证全部 5 个标签页、中文 `实时同步` 检索、英文 `wal_checkpoint` FTS5 检索、会话时间线检视、在线 `Fork`、`Promote to Fork`、`Dismiss`、`Force Unlock`、P2 Plugin `Approve`、Schedule `Approve & Enable`、在线 `Run Maintenance GC Now`、深色/浅色主题切换、以及 iPhone 14 Pro Max 响应式视口——全程 **19/19 HTTP 200、0 控制台错误**，且回查 SQLite 确认 5 条会话（含 2 条 fork）、0 活跃锁、0 冲突、P2 插件/调度均为 `enabled=1`、WAL 严格 **0 字节**。
   - **待下一阶段推进边界**：本阶段聚焦本地控制台与 FTS5/Fork/冲突处置闭环；真实外部 CLI（`claude`/`codex` 等）Gate 1 实机冒烟、桌面 GUI 原生热重载实机审计、`nexus_central` 定时任务真实子进程调度执行与 Codex `state_5.sqlite` 写入仍留在后续阶段逐项稳步攻坚。


---

## Q. 稳步推进阶段 2（`nexus-core v0.8.0`）：Phase 1 真实世界闭环验收（6 大真实已安装 CLI 沙盒实测 + `nexus_central` 真实子进程调度 + 桌面端 SQLite WAL 锁并发安全）

按照阶段化真实世界验收原则，[`crates/nexus-core`](../crates/nexus-core/Cargo.toml) 推进至 `v0.8.0`，将 **真实外部 CLI 实机兼容（A）、`nexus_central` 定时任务真实子进程执行与工作区护栏（B）、桌面端 SQLite WAL 并发安全（C）** 作为同一 Phase 1 真实世界闭环阶段整体攻克，**所有实验严格在 `/tmp` 隔离沙箱执行（零触碰真实 `$HOME`）**，并在实测过程中当场定位、修复并回归锁定 **8 个真实适配/运行时缺陷**：

1. **真实已安装 2026 CLI 实机探针与 5 项格式/路径差异当场修复**：
   - 针对本机实装版本（`claude 2.1.333`、`codex-cli 0.172.0`、`gemini 0.71.1`、`opencode v2.4.1`、`goose 1.61.1`、`amp 0.0.1795708844`）在隔离沙箱逐一跑通真实二进制后，定位并彻底修复以下真实差异：
     - **Codex `0.172.0` UUIDv4 路径规范与 `state_5.sqlite` 安全 Upsert（[`adapters.rs`](../crates/nexus-core/src/adapters.rs)、[`mesh_sync.rs`](../crates/nexus-core/src/mesh_sync.rs)）**：将 mesh 投射切换为 `sessions/YYYY/MM/DD/rollout-YYYY-MM-DDTHH-MM-SS-<RFC4122-UUIDv4>.jsonl` 并对齐 `cli_version: "0.172.0"` + canonical `cwd`（规避 macOS `/tmp` → `/private/tmp` 偏移）；仅当 `state_5.sqlite` 已存在（由 Codex 自身 `sqlx` 迁移创建）时通过 `busy_timeout(1000)` + `BEGIN IMMEDIATE` + `PRAGMA table_info(threads)` 安全写入，绝不从零篡改其迁移表；
     - **Gemini CLI `0.71.1` 双格式 `.json`/`.jsonl` 与 canonical `projectHash`（[`adapters_tier1.rs`](../crates/nexus-core/src/adapters_tier1.rs)、[`mesh_sync.rs`](../crates/nexus-core/src/mesh_sync.rs)）**：统一对 `cwd` 做 `canonicalize_workspace_cwd` 计算 `projectHash` / `.project_root` / `projects.json`，补齐 Gemini 0.71+ `.jsonl` 会话摄取与扫描；
     - **OpenCode `v2.4.1` `opencode.db` 镜像与 `mcp.servers` 结构（[`adapters_tier1.rs`](../crates/nexus-core/src/adapters_tier1.rs)、[`resources.rs`](../crates/nexus-core/src/resources.rs)）**：当既有 `opencode.db` 存在时安全镜像 `project`/`session_v2`/`session_message`/`session_part`，同时升级 MCP 读写至 `mcp.servers.<name>`（并向后兼容清理旧版顶层 `mcp.<name>`）；
     - **Cursor macOS 原生路径与 Claude 3P `code` 零重复文件（[`mesh_sync.rs`](../crates/nexus-core/src/mesh_sync.rs)）**：修正 Cursor 派生路径为 macOS 原生 `Library/Application Support/Cursor/User/globalStorage/state.vscdb`（兼容 Linux `.config/Cursor/...`），并让 `claude-desktop-3p-code` 复用 `claude-code` 的 `.claude/projects/<enc>/<uuid>.jsonl` 绑定，杜绝重复生成 `.jsonl`；
     - **Warp `warp.sqlite` 双 schema 兼容 + `NEXUS_MEMORY_SOCKET` 环境变量解析（[`adapters_tier2.rs`](../crates/nexus-core/src/adapters_tier2.rs)、[`ipc.rs`](../crates/nexus-core/src/ipc.rs)）**：`ingest_warp_sqlite` 通过 `PRAGMA table_info(agent_conversations)` 同时兼容 `summary` 与新版 `conversation_data` 列并加 `busy_timeout(1000)`；`default_socket_path()` 优先读取 `NEXUS_MEMORY_SOCKET`/`NEXUS_SOCKET`，使真实 `claude`/`gemini` 拉起的 `nexus-hook` 在自定义/多实例套接字下零失联。
2. **`nexus_central` 真实子进程调度执行器、FIFO 队列晋升与 Workspace Root Guard（[`scheduler.rs`](../crates/nexus-core/src/scheduler.rs)、[`watcher.rs`](../crates/nexus-core/src/watcher.rs)、[`nexus-hook.rs`](../crates/nexus-core/src/bin/nexus-hook.rs)、[`service_dashboard.rs`](../crates/nexus-core/src/service_dashboard.rs)、[`dashboard_ui.html`](../crates/nexus-core/src/dashboard_ui.html)）**：
   - 实现 `promote_queued_schedule_runs`（同时捕获并修复了 `ticket=<id>;pos=...` 前缀解析不匹配 `fifo_ticket=` 的缺陷）与 `dispatch_claimed_schedules`：在 spawn 前原子推进 `claimed → dispatched`、校验 `workspace_cwd` 有效目录、支持确定性 `runner_override` / `NEXUS_SCHEDULE_RUNNER_BIN` 与 opt-in `NEXUS_SCHEDULE_ALLOW_LIVE_CLI=1`、有界超时控制、输出经 `redact_text` 脱敏、追加带 `fencing_token` 的 Canonical 审计事件并释放绑定会话写锁；
   - 新增 `verify_session_workspace_guard`、`nexus workspace-check`、`nexus schedule dispatch`，在 `nexus-hook` 与 `SyncIfStale` 中接入运行时工作区护栏（`NEXUS_STRICT_WORKSPACE_GUARD=1` 下跨仓续聊以 Exit 2 拦截）；
   - 控制台 `Schedules & GC` 页新增 `POST /api/schedules/dispatch`、`Tick & Dispatch Due Runs` 按钮与 `Recent Schedule Runs (Audit & Redacted Output)` 审计表。
3. **跨进程桌面端 SQLite WAL 写锁并发与安全实测（[`live_phase1_real_world_closure_e2e.rs`](../crates/nexus-core/tests/live_phase1_real_world_closure_e2e.rs)）**：
   - 使用独立 OS 子进程（`python3` 持有 `BEGIN IMMEDIATE` 事务锁）实测 4 类桌面端 SQLite 并发场景：
     - Codex `state_5.sqlite` 被外部进程持写锁时 cleanly 返回 `StoreError::Conflict` 绝不阻塞/损坏，释锁后写入并通过 `PRAGMA integrity_check = ok`；
     - OpenCode `opencode.db` 被外部进程持写锁时 cleanly 返回 `StoreError::Conflict`，释锁后写入并通过 `PRAGMA integrity_check = ok`；
     - T3 Code `statev2.sqlite` 存在活跃 `status='running'` run 时主动拒绝盲写投影（`Conflict`），待 `status='completed'` 后立即投影成功；
     - Warp `warp.sqlite` 在外部进程持续持有 WAL 写锁期间，Nexus 以 `SQLITE_OPEN_READ_ONLY` 快照无阻塞完成摄取，且 `server_conversation_token` 严格零入库。
4. **阶段 2 完整验收矩阵（全量实测通过）**：
   - **6 大真实已安装 CLI 隔离沙盒自动化回归**（`real_installed_cli_gate1_sandbox_verification`）：
     - `codex 0.172.0`：`codex mcp list` 识别 `demo-echo`、`codex migrate-rollouts --apply` 实测 `1 migrated, 0 failed` 并生成 `state_5.sqlite`、`codex doctor` 实测 `rollout DB scan errors 0` 且 `rollout DB malformed file names 0`；
     - `gemini 0.71.1`：`gemini skills list` 识别 `gate1-skill`、`gemini mcp list` 识别 `demo-echo`、`gemini --list-sessions` 原生列出 Rust 投射会话、**实机 `gemini --resume 1 -p` 在锁态下触发 `BeforeAgent` Hook 经 `nexus-hook` → `nexusd` 以 Exit 2 + `{"decision":"deny"}` 同步阻断（零外部 API 调用）**；
     - `claude 2.1.333`：`claude mcp list` 识别 `demo-echo`、**实机 `claude -p --session-id <locked_uuid>` 触发 `UserPromptSubmit` Hook 经 `nexus-hook` → `nexusd` 输出 `[Nexus Memory] BLOCKED` 并以 Exit 2 同步阻断（零 Anthropic API 调用）**；
     - `opencode v2.4.1`：`opencode --standalone session list` 原生列出 Rust 写入 `opencode.db` 的 `session_v2` 记录；
     - `goose 1.61.1`：`goose session list` 列出投射会话，且 `goose session import` 原生无错导入 Rust 投射的 **Claude Code、Codex、Pi v3** 三份 `.jsonl`；
     - `amp`：`amp threads import detect` 全部识别沙箱中的 `Codex`、`Claude Code`、`Cursor`、`OpenCode`、`Pi` 为 `found`；
   - **真实 Chromium 浏览器 GUI 复验**：启动 release 版 `nexus dashboard` + 确定性沙盒 `NEXUS_SCHEDULE_RUNNER_BIN`，实机点击 `Approve & Enable` → `Tick & Dispatch Due Runs`，全程 `HTTP 200` / `0 console errors`，`Recent Schedule Runs` 实时呈现 `completed` 状态并将输出中的合成令牌脱敏为 `[REDACTED:github_token]`，Canonical 会话/事件同步持久化增长；
   - **全量回归成绩**：`cargo fmt --check` 通过；`cargo clippy --offline --all-targets -- -D warnings` **0 警告**；Rust **39/39 全部通过**；Python `v0.0.1` **42/42 全部通过**；Release 二进制（`nexusd` 4.4M / `nexus` 4.2M / `nexus-acp-proxy` 1.5M / `nexus-hook` 1.5M）；基线文档 SHA-256 保持 `0f655fedfab0c5a47807e27d1c6f7bdfa715d58bb8d507b82c5bd94b2b0d4404`；`git diff --check` 零告警。
5. **收口深度体检与二次加固（确保现有成果完备后再推进下一阶段）**：
   - **`nexus-hook Stop` 写锁围栏与僵尸写入拦截（[`nexus-hook.rs`](../crates/nexus-core/src/bin/nexus-hook.rs)）**：`Stop` 阶段先查 `ListLocks`——仅当当前进程持有该会话写锁时沿用既有 `lease_id` 严格受栅栏摄取（零额外 `fencing_epoch` 推进）并释放自有锁；若写锁已被异端接管，则跳过无保护写入且绝不误释他人锁；
   - **OS Keychain 安全与锁屏防卡死加固（[`vault.rs`](../crates/nexus-core/src/vault.rs)）**：macOS `OsKeychainVault::set_secret` 改为经 `security -i` stdin 传递 hex 编码密钥（避免明文出现在 `argv`/`ps`），全量 OS Keychain 调用统一施加 5s 有界超时（锁屏时快速返回错误而非永久挂起），`PrivateFileVault` 目录强制 `0700`；
   - **Control Center HTTP 防御与双守护进程并发实测（[`service_dashboard.rs`](../crates/nexus-core/src/service_dashboard.rs)）**：收紧 `Host` 端口严格数字校验（拦截 `127.0.0.1:evil.com` → `403`）、恒定时间 Token 比对、限制 HTTP 头行数（>64 行 → `431`），`POST /api/gc` 同步传入 `db_dir` 清扫过期 `.nexus-tmp-*`，并在新增用例 `dual_daemon_concurrency_stop_hook_fencing_and_http_hardening` 中实测 `nexusd` 与 `serve_dashboard_loopback` 同库并发写入 + 零损库；
   - **真实已安装 CLI 回归扩充至 8 端 + CLI/文档收口（[`nexus.rs`](../crates/nexus-core/src/bin/nexus.rs)、[`crates/nexus-core/README.md`](../crates/nexus-core/README.md)）**：新增 **真实 `pi 0.73.1`**（`--mode rpc` 原生恢复完整 2 回合消息）与 **真实 `aider 0.86.2`**（`--restore-chat-history --exit` 原生恢复 Markdown 对话），全 4 个二进制补齐 `--version`/`-V`，`nexus schedule register` 补齐 `--cwd`/`--session`/`--mode`/`--timezone`/`--on-conflict`，并新增 Rust 引擎速查文档 `crates/nexus-core/README.md`。
   - **留待下一阶段（Phase 2/3）的真实边界**：① GUI 桌面客户端（Cursor / Antigravity / Claude Desktop / T3 Code / WorkBuddy / Trae）运行态下对外部落盘文件的 **UI 列表实时热重载行为** 尚需在独立隔离配置或用户授权桌面窗口中逐端实机审计；② 原生 OS 内核级虚拟文件系统挂载（macOS FSKit / Linux FUSE3 / Windows WinFsp）与真实 macOS/Windows/Linux 钥匙串交互式集成仍在后续 Phase 3 演进范围内。


---

## R. 稳步推进阶段 3（`nexus-core v0.9.0` / Schema v7）：Phase 2 Mode A WebDAV VFS、Phase 3 `nexus-mcp-broker` 进程池复用、Pre-Flight Schema / 运行态 GUI 护栏与 Gate 2/3 混沌验收

在干净提交 `v0.8.0` 里程碑（`87812f2`）的基础上，[`crates/nexus-core`](../crates/nexus-core/Cargo.toml) 推进至 **`v0.9.0`（SQLite Schema v7，无缝向下兼容 v1–v6）**，零新增外部 Cargo 依赖（100% `--offline` 可构建），补齐 Phase 2 / Phase 3 全部核心运行时模块并通过 Gate 2 / Gate 3 真实多进程与混沌故障注入验证：

1. **【Phase 2 / Gate 2】Mode A 按需 VFS 完整读写闭环 + 零驱动 `127.0.0.1` RFC 4918 WebDAV 服务（[`vfs.rs`](../crates/nexus-core/src/vfs.rs)、[`vfs_server.rs`](../crates/nexus-core/src/vfs_server.rs)、`nexus vfs-serve`）**：
   - 在 `NexusVfsBackend` 上补齐虚拟目录树合成 `list_virtual_entries`（`/sessions/<harness>/<session_id>.jsonl` 与 `/skills/<scope>/<skill_name>/*`，零物理文件副本）与回写同步 `write_virtual_session`（严格执行 SQLite WAL 豁免 + FIFO 写锁 `-EBUSY` 检验 + 增量 Delta 入库 + 全兄弟端 LRU 缓存即时失效）；
   - 实现零内核驱动、零外部依赖的 `127.0.0.1` RFC 4918 WebDAV 服务器（`OPTIONS` / `PROPFIND 207 Multi-Status` / `GET` / `HEAD` / `PUT`），可直接对接 macOS `mount_webdav` / Linux `davfs2` / Windows WebDAV：
     - 实测同一规范会话按需零副本服务 Claude Code 与 Pi 视图并命中 LRU 缓存（`X-Nexus-Vfs-Cache: hit|miss`）；
     - 实测 `.sqlite` / `.vscdb` 访问返回 `403 Forbidden`（SQLite WAL 豁免铁律）、编码穿越 `%2e%2e` 返回 `403 Forbidden`；
     - 实测 Codex 持有写锁时 Claude Code `PUT` 返回 **`423 Locked`（`-EBUSY`）**，释锁后 `PUT` 增量写入 1 条新回合且 Pi 视图立即失效重算呈现最新内容。
2. **【Phase 3.3】本地多端 MCP 进程池多路复用器 `nexus-mcp-broker`（[`mcp_broker.rs`](../crates/nexus-core/src/mcp_broker.rs)、[`nexus-mcp-broker.rs`](../crates/nexus-core/src/bin/nexus-mcp-broker.rs)）**：
   - 交付第 5 个原生二进制 `nexus-mcp-broker`（支持 `--serve` 0600 UDS 复用池守护进程、`--connect` 标准 stdio 客户端即插即用代理、`--stats`、`--shutdown`、`--version`）；
   - 单上游 MCP 子进程并发服务多个 Harness，支持 `initialize` 能力结果缓存复放、JSON-RPC 2.0 `id` 重写解复用、按上游服务器粒度独立加锁、Vault 内存密钥解析（SQLite 零明文）、空闲驱逐与崩溃自动重启；
   - 实测 3 个并发真实 `nexus-mcp-broker --connect` 客户端同时调用 1 个真实 Python stdio MCP 服务器：**三端返回完全相同的单一上游 PID**（`total_spawns == 1`、`saved_process_spawns >= 2`、`cached_initializes >= 2`）、正确验证内存注入的 Vault 密钥、且注入 `os._exit(1)` 崩溃后自动拉起新 PID 无缝恢复。
3. **【Phase 3.2 + 风险登记 #1/#2】云同步目录拒绝、Pre-Flight Schema Guard、Schema v7 运行态 GUI 延迟投影队列与 ACP `session/load` 自动追平（[`store.rs`](../crates/nexus-core/src/store.rs)、[`runtime_guards.rs`](../crates/nexus-core/src/runtime_guards.rs)、[`acp_proxy.rs`](../crates/nexus-core/src/acp_proxy.rs)、[`service_dashboard.rs`](../crates/nexus-core/src/service_dashboard.rs)、[`dashboard_ui.html`](../crates/nexus-core/src/dashboard_ui.html)）**：
   - `EventStore::open` 内置 `detect_cloud_sync_provider`，拒绝将 `canonical.sqlite` 放入 iCloud Drive / Dropbox / OneDrive / Google Drive / Box（防 WAL/SHM 静默损坏，创建文件前即拦截）；
   - `verify_external_sqlite_schema` 在写入 Codex/OpenCode/T3 Code/Cursor/WorkBuddy SQLite 前进行只读 `PRAGMA table_info` 指纹与必填列校检，遇未知未来版本结构立即降级只读并暂存至 `deferred_projections`；
   - `project_harness_session_guarded` + `flush_deferred_projections` 在闭源桌面 GUI 运行态自动暂存 SQLite 投影（`reason = "gui_running"`），待 GUI 退出后自动刷盘，同步接入 `nexus schema-check`、`nexus deferred-list`、`nexus deferred-flush`、Control Center `Schema v7` 界面与 `POST /api/deferred/flush`；
   - `nexus-acp-proxy` 拦截 `session/load` / `session/resume` 主动触发 `SyncIfStale`，实测 Zed 加载前自动追平最新跨端对话回合。
4. **【Gate 2 / Gate 3 混沌故障注入与全量回归成绩】**：
   - 新增 [`live_phase2_3_chaos_and_platform_e2e.rs`](../crates/nexus-core/tests/live_phase2_3_chaos_and_platform_e2e.rs)（4 组高强度 E2E，0.20s 全过）：覆盖 Mode A WebDAV VFS、3 端并发 `nexus-mcp-broker` 复用与崩溃自愈、Schema/GUI 护栏与 ACP `session/load` 追平、云同步目录拒绝、模拟断电半截 JSONL 无损续摄、技能目录符号链接逃逸阻断、以及覆盖 7 类真实密钥格式（Anthropic/OpenAI/GitHub/Stripe/AWS/PEM/Postgres URI）在 `canonical.sqlite`、同步配置、规范技能与 Control Center JSON/HTML 全介质 **零明文泄漏扫描**；
   - 全量回归：`cargo fmt --check` 通过；`cargo clippy --offline --all-targets -- -D warnings` **0 警告**；Rust **43/43 全部通过**；Python `v0.0.1` **42/42 全部通过**；5 个 Release 二进制体积：`nexus` 4.9M、`nexusd` 4.5M、`nexus-mcp-broker` 2.9M、`nexus-acp-proxy` 1.6M、`nexus-hook` 1.5M；原始基线 SHA-256 保持 `0f655fedfab0c5a47807e27d1c6f7bdfa715d58bb8d507b82c5bd94b2b0d4404`。
   - **如实保留的 Phase 4 / 原生系统壳边界**：① OS 原生签名桌面打包（Tauri v2 托盘封装 + macOS 公证 `.dmg` / Windows `.msi` / Linux `.deb` + Swift FSKit AppEx 签名扩展，当前已通过无驱动 WebDAV VFS + 浏览器 Control Center + OS 服务清单完备交付全部运行时功能）；② 闭源桌面 GUI 窗口在开启状态下的真实 UI 侧边栏热刷新表现仍需在独立测试 Profile 或你授权的真实桌面窗口中交互观测。


---

## S. 真实多协议本地 Mock LLM API 真机联动、多端并发竞态与资源压测深验（`nexus-core v0.9.0` 实机封口）

在推进 Phase 4 打包前，针对 Phase 1 / Phase 2 / Phase 3 全部核心路径构建了 **零外网、纯本地 `127.0.0.1` 多协议 Mock LLM HTTP/SSE 服务**（同时支持 Anthropic `/v1/messages` SSE、OpenAI `/v1/responses` SSE、OpenAI `/v1/chat/completions` SSE 与 Gemini `streamGenerateContent?alt=sse`），驱动本机实装的真实外部 CLI（`claude 2.1.333`、`codex 0.172.0`、`gemini 0.71.1`、`pi 0.73.1`）在 `/tmp` 完全隔离沙箱内执行真实多轮跨端接力、Hook 零 Token 并发阻断、`SIGKILL`（`kill -9`）强杀自愈及多端并发资源/素材/VFS 压测，并永久固化为纯 Rust 端到端测试套件 [`live_mock_api_real_harnesses_e2e.rs`](../crates/nexus-core/tests/live_mock_api_real_harnesses_e2e.rs)。

1. **实机压测当场捕获并根治的 10 个真实生产级缺陷**：
   - **#1 Codex `0.172.0` 跨端续聊 Provider 失配（[`adapters.rs`](../crates/nexus-core/src/adapters.rs)）**：`project_to_codex` 与 `upsert_codex_state_5_thread` 原硬编码 `"model_provider": "openai"`，导致 `config.toml` 配置自定义 Provider 时 `codex exec resume` 报错 `-32600`；已新增 `detect_codex_model_provider(codex_home)` 动态对齐；
   - **#2 Pi `0.73.1` 续聊缺失 `usage.totalTokens` 崩溃（[`adapters_tier1.rs`](../crates/nexus-core/src/adapters_tier1.rs)、[`vfs.rs`](../crates/nexus-core/src/vfs.rs)）**：补齐投射 `assistant` 节点的完整 `usage`（含 `totalTokens` / `cost`）、`stopReason`、`api`/`provider`/`model` 与毫秒级 `timestamp`；
   - **#3 Gemini `0.71.1` `.json → .jsonl` 自动升级双会话分裂与 `<session_context>` 污染（[`mesh_sync.rs`](../crates/nexus-core/src/mesh_sync.rs)、[`adapters_tier1.rs`](../crates/nexus-core/src/adapters_tier1.rs)）**：`discover_harness_sessions` 解析 `.jsonl` 首行 `sessionId` 并在升级时原地重绑定（零重复会话），`project_to_gemini_cli` 对 `.jsonl` 目标输出原生 JSONL 格式，`ingest_gemini_cli_session` 过滤 `<session_context>...</session_context>` 注入块；
   - **#4 长路径编码 120 字符截断（[`mesh_sync.rs`](../crates/nexus-core/src/mesh_sync.rs)）**：`encode_cwd_segment` 上限由 120 提升至 240，匹配深层工作区真实编码；
   - **#5 Codex `0.172.0` 续聊注入 `<environment_context>` 合成用户消息污染（[`adapters.rs`](../crates/nexus-core/src/adapters.rs)）**：`parse_codex_lines` 过滤 Codex CLI 自动注入的 `<environment_context>` / `<permissions instructions>` / `<collaboration_mode>` / `<INSTRUCTIONS>` 样板用户块；
   - **#6 Gemini 摄取按未合并事件前缀比对引发续聊重复翻倍（[`adapters_tier1.rs`](../crates/nexus-core/src/adapters_tier1.rs)）**：`ingest_gemini_cli_session` 改为同步匹配 `coalesce_turns_from_events` 合并视图与原始事件视图的最长前缀，彻底根除每次 Gemini 续聊历史翻倍问题；
   - **#7 `nexus-hook Stop` 先于 `watch-tick` 摄取导致兄弟端漏建与漏追平（[`mesh_sync.rs`](../crates/nexus-core/src/mesh_sync.rs)、[`watcher.rs`](../crates/nexus-core/src/watcher.rs)）**：补齐已绑定会话缺失兄弟端自动补建 `ensure_mesh_project_and_missing_siblings` 与 `projected_sequence < head_sequence` 滞后兄弟端自动追平（且严守绝不覆写持锁端）；
   - **#8 Mode A WebDAV VFS 匿名 `PUT` 绕过 PID 排他写锁（[`vfs.rs`](../crates/nexus-core/src/vfs.rs)、[`vfs_server.rs`](../crates/nexus-core/src/vfs_server.rs)）**：收紧 `check_write_access` 为 `holder.harness_id == caller_harness && holder.owner_pid == caller_pid`，且 `vfs_server` 默认 `caller_harness = "webdav-client"`（绝不冒充路径 Harness），匿名写锁中会话严格返回 `423 Locked`；
   - **#9 `commit_ingested_drafts` 在 `appended == 0` 时误推高 `projected_sequence`（[`adapters_tier1.rs`](../crates/nexus-core/src/adapters_tier1.rs)）**：仅在 `appended > 0` 时推进 `projected_sequence = MAX(projected_sequence, head_seq)`，彻底杜绝滞后兄弟端文件被轻触/升级后永久丢失未同步回合的隐患；
   - **#10 磁盘插件包自动扫描三级分类与重扫审批持久保留（[`resources.rs`](../crates/nexus-core/src/resources.rs)）**：`scan_and_register_resources` 补齐 `.claude/plugins/.../.claude-plugin/plugin.json` 自动发现与 `P1_declarative`/`P2_hook`/`P3_native_ext` 分类；`register_plugin` 在同级重扫时保留运维人员的显式 `approve-plugin` 审批状态，仅在权限等级升级时强制重新审批。
2. **实机 Mock-API 与多端并发压测验收结果（3 组纯 Rust E2E，100% 通过）**：
   - **6 轮 4 大真实 CLI 跨端无缝接力（`Claude → Codex → Claude → Gemini → Pi → Gemini .jsonl`）**：全部 6 轮真实退出码 `0`、每轮发往 Mock LLM API 的真实 HTTP 请求体均完整携带前序全部 Harness 历史上下文、规范库严格保持 **1 个统一会话** + **精确 12/12 条无重复 `message.appended` 事件**、零 `<environment_context>`/`<session_context>` 泄漏，FTS5 检索命中全 4 端对话；
   - **真实双端 Hook 并发 0-Token 阻断 + Mode A VFS + 真实 `kill -9` 跨端自愈**：实装 `nexus-hook` 于真实 Claude Code 与 Gemini CLI，Claude Turn A 流式持锁期间（`owner_pid == real_pid`）：① Mode A VFS 并发 `GET` 返回 `200`、匿名 `PUT` 返回 `423 Locked`、`nexus sessions`/`search` 无锁争用；② 并发发起的真实 Gemini CLI 与真实 Claude Code B 均以 **0 次 Mock LLM HTTP 请求（严格 0 Token 消耗）** 同步阻断；③ Turn A 结束后 `Stop` Hook 净空锁并同步至 Gemini `.jsonl`；④ Turn C 流式期间对真实 Claude 进程直接发送 `SIGKILL`（`kill -9`），立即由真实 Gemini CLI 续聊在 **~1.35s 内** 自动检测死 PID 接管写锁、携带 Turn A 历史完成 Turn D 并净空锁；
   - **6 端并发 Skills/二进制素材 + Rules + Plugins + 6 端 `nexus-mcp-broker` + 8 读者 Mode A VFS 压测**：64 KiB 二进制素材与 `SKILL.md`/JSON 同步 6 端（精确 SHA-256 匹配、恶意符号链接技能 Fail-Closed 拒绝），在 **6 线程 > 2,000 次并发读取风暴** 下执行 Codex → 全 6 端 LWW v2 热更新实现 **0 撕裂读 / 0 ENOENT**；双向 LWW Rules（`CLAUDE.md ↔ AGENTS.md ↔ GEMINI.md`）、P1/P2/P3 插件分级与重扫审批保留、6 端零密钥泄露 MCP 同步 + **6 个并发 `nexus-mcp-broker` 客户端复用单一上游 PID 并内存注入 Vault 密钥**、以及 Mode A WebDAV VFS **8 并发读者 + 实时 `PUT` 增量回写后 4 端缓存即时失效** 全部通过。
   - **最终封口全量回归成绩**：`cargo fmt --check` 通过；`cargo clippy --offline --all-targets -- -D warnings` **0 警告**；Rust **46/46 全部通过**；Python `v0.0.1` **42/42 全部通过**；5 个 Release 二进制全新编译通过；基线文档 `NEXUS_MEMORY_V2_LIVE_PLATFORM_PLAN_2026-11-27.md` SHA-256 严格保持 `0f655fedfab0c5a47807e27d1c6f7bdfa715d58bb8d507b82c5bd94b2b0d4404` 零字节改动。

---

## T. 真实 Antigravity（独立版 + T3-ACP 内嵌版）、T3 Code `v0.1.13` 与 ChatGPT 导出桥真机全链路深验（进入 Phase 4 前最终封口）

在正式启动 Phase 4 打包/OS 外壳前，对照本机实装的 **T3 Code `v0.1.13`（`t3 serve` / `t3 project add` / `t3 thread start|list|show|send`）**、**Antigravity.app 真实双布局**（独立版 `~/.gemini/antigravity/` 与 T3 内嵌 ACP 版 `~/.t3/userdata/providers/antigravity/<hash>/`）以及 **ChatGPT 导出桥** 执行了全隔离 `/tmp` 真机格式审计、跨端实测、并发/护栏/资源面验证，并永久固化为纯 Rust E2E 套件 [`live_antigravity_and_t3code_e2e.rs`](../crates/nexus-core/tests/live_antigravity_and_t3code_e2e.rs)。

1. **真实二进制与真实 Schema 深审捕获并根治的关键生产级问题**：
   - **T3 Code `v0.1.13` Effect Schema 与 macOS 规范路径对齐（[`adapters_tier1.rs`](../crates/nexus-core/src/adapters_tier1.rs)）**：补齐 `orchestration_v2_projection_threads.payload_json`（`pullRequests: []`、`snoozedUntil`/`snoozedAt`/`lastVisitedAt`/`titleRenamed: true`/`settledOverride: null`，剔除会令真实 `t3 thread show` 解码失败的旧字段）、补齐 `orchestration_v2_projection_turn_items.payload_json` 全量可空字段与 `ordinal = 1_000_001 + idx`、写入 `orchestration_v2_projection_thread_item_counts`、按规范化 `workspace_root` 匹配 `projection_projects`（根治 macOS `/tmp` 与 `/private/tmp` 重复建项目），并保留既有 Provider/Model 选择（默认对齐真实 `claudeAgent`/`claude-sonnet-5-5`）；
   - **T3 Code 原生零 Token 续聊桥接（[`adapters_tier1.rs`](../crates/nexus-core/src/adapters_tier1.rs)、[`mesh_sync.rs`](../crates/nexus-core/src/mesh_sync.rs)）**：`mesh_sync` 对非 UUID 的 `claude-code` 兄弟会话统一派生合法 UUIDv4 且在 `t3code` 之前完成投射；`project_to_t3code` 在新投射线程自动写入 `orchestration_v2_projection_provider_threads`（`nativeThreadRef: {driver, nativeId, strength: "strong"}`）与 `active_provider_thread_id`，实机证明由 **Antigravity → Codex → T3 Code** 与 **Claude Code → T3 Code** 投射而来的线程直接执行真实 `t3 thread send` 时，T3 Code Claude Agent SDK **直接原生恢复完整前序多端对话记忆（0 摘要 Token 浪费）**；
   - **#11 & #12 T3 Code ↔ 底层 Provider 双文件分裂与首轮漏投射修复（[`mesh_sync.rs`](../crates/nexus-core/src/mesh_sync.rs)）**：新增只读 `load_t3_provider_thread_links` 统一 `orchestration_v2_projection_provider_threads` 与底层 Claude/Codex/Antigravity 转录为**单一规范会话**（零重复会话），并将关联查表改为严格 `lookup_bound_canonical_session_id`（避免未绑定时 `resolve_canonical_session_id` 回退为 `native_id` 导致跳过 `ensure_mesh_project_and_missing_siblings`），确保 T3 原生线程首轮 `watch-tick` 即刻完整同步至 Antigravity、Codex、Pi 等全部兄弟端；
   - **Antigravity 双布局（独立版 + T3-ACP 内嵌版）全链路补齐（[`adapters_tier1.rs`](../crates/nexus-core/src/adapters_tier1.rs)、[`mesh_sync.rs`](../crates/nexus-core/src/mesh_sync.rs)、[`resources.rs`](../crates/nexus-core/src/resources.rs)、[`watcher.rs`](../crates/nexus-core/src/watcher.rs)、[`runtime_guards.rs`](../crates/nexus-core/src/runtime_guards.rs)）**：
     - 会话与内核监听同时覆盖 `~/.gemini/antigravity/brain` 与 `~/.t3/userdata/providers/antigravity/*/antigravity-acp/brain`；
     - `parse_antigravity_lines` 与 `ingest_t3code_thread` 剥离 T3 内嵌 Antigravity 的 `<t3_code_instructions>` 样板包裹仅留 `<user_request>` 真文，并启用合并视图+原始视图双前缀去重；
     - `project_to_antigravity` 落地真实 `conversation_summaries.db` 活跃运行保护（`CASCADE_RUN_STATUS_RUNNING` / `not_fully_idle != 0` 拒绝覆写返回 `Conflict`）与基于 `PRAGMA table_info` + `busy_timeout(1000)` 的安全元数据镜像；
     - Pre-Flight Schema Guard 与 Running-GUI Defer Guard 补齐 `antigravity`（`conversation_summaries.db`）与 `t3code`（含 `T3 Code (Beta)` 进程特征及全核心投影表）；
     - 资源平面修正 Antigravity 真实用户级 MCP 路径为 `~/.gemini/antigravity/mcp_config.json`，并同步支持已存在的 T3 内嵌 Antigravity 配置目录（`~/.t3/userdata/providers/antigravity/<hash>/config/{skills,mcp_config.json}` 与 `GEMINI.md`）的双向扫描、APFS CoW/物理复制部署（严禁符号链接）、零密钥泄露 MCP 补丁、规则同步与清理传播。
2. **真机全链路与护栏自动化验收结果（新增 2 组纯 Rust E2E，100% 通过）**：
   - **`antigravity_and_t3code_guards_schema_concurrency_and_resources_e2e`**：验证 Antigravity `CASCADE_RUN_STATUS_RUNNING` 活跃写保护与 `conversation_summaries.db` 镜像、T3 Code `orchestration_v2_projection_runs` 活跃写保护 + macOS `/tmp` 规范去重 + `provider_threads` 自动强绑定 + 回声免疫与只读摄取、双端 Pre-Flight Schema Guard（真实 Schema 通过 + 畸变未来 Schema 安全降级为 `deferred_projections`）、双端 Running-GUI 延迟入队与关闭后自动 Flush，以及独立版/T3 内嵌版 Antigravity + T3 Code 并发无撕裂读下的 Skills/二进制素材（非符号链接）、零明文密钥 MCP、Rules 双向同步与清理传播；
   - **`real_t3_v0_1_13_antigravity_chatgpt_claude_codex_pi_live_relay_e2e`**：拉起真实隔离 `t3 serve v0.1.13` + 纯 Rust `127.0.0.1` Mock LLM 服务，完成 **Real T3 Origin → Real `claude --resume`**、**T3-Embedded Antigravity（剥离 `<t3_code_instructions>`）→ Real `codex exec resume` → Real `t3 thread send`（三端完整历史原生零 Token 续聊）**、**Claude Origin → Real `t3 thread send`（原生续聊）**、以及 **ChatGPT 导出 → Real `pi --session` → Real `t3 thread show` / Antigravity `conversation_summaries.db`** 全链路实测（4/4 统一会话、零分裂、零噪音、全部 `RC=0`）。
   - **进入 Phase 4 前全量回归成绩**：`cargo fmt --check` 通过；`cargo clippy --offline --all-targets -- -D warnings` **0 警告**；Rust **48/48 全部通过（0 skipped）**；Python `v0.0.1` **42/42 全部通过**；5 个 Release 二进制全新编译通过；基线文档 SHA-256 严格保持 `0f655fedfab0c5a47807e27d1c6f7bdfa715d58bb8d507b82c5bd94b2b0d4404` 零字节改动。

---

## U. Phase 4 交付闭环（`nexus-core v1.0.0`）：零停机一键接入/无损脱离、开放声明式 Adapter SDK 与三平台签名打包发布流水线

在干净提交 `9296ff1` 之后，全面完成基线规划 **Phase 4** 的全部三大核心交付并将 [`crates/nexus-core`](../crates/nexus-core/Cargo.toml) 正式推进至 **`v1.0.0`**（Schema 保持 v7 零破坏性升级，Python `v0.0.1` 保底迁移引擎与 42 项 Oracle 测试 100% 完整保留）：

1. **零停机一键接入向导、`0600` 原始快照备份与一键无损脱离（[`onboarding.rs`](../crates/nexus-core/src/onboarding.rs)、[`nexus.rs`](../crates/nexus-core/src/bin/nexus.rs)、[`service_dashboard.rs`](../crates/nexus-core/src/service_dashboard.rs)）**：
   - `nexus onboard`（支持 `--dry-run` 只读探测）：自动识别本机已安装 Harness、先对全部外部 SQLite 执行 **Pre-Flight Schema Guard**（畸变/不兼容未来 Schema 自动降级至 `degraded_harnesses`，绝不盲写）、首次落盘前强制采集 **`0700`/`0600` 权限 + 逐文件 SHA-256 清单的原始配置快照**（`~/.nexus-memory/snapshots/<snap_id>/`），随后注册 Session Mesh / Resource Watch Roots、可选安装 `nexus-hook` 与 OS 后台服务清单，并持久化 `onboarding_state.json`；
   - `nexus snapshots` 与 `GET /api/onboarding` 暴露快照与接入状态；
   - `nexus detach --restore-configs`：先全量核验快照内每个备份文件的 SHA-256（发现篡改即刻返回 `Conflict` 拒写）、无损摘除 `nexus-hook`、清理 Nexus 服务清单与监听根、按快照精确还原原始配置文件，并严守铁律：**`canonical_preserved == true`、`user_history_files_deleted == 0`**（永不删除用户任何历史对话与 `canonical.sqlite`）。
2. **开放 Nexus Adapter SDK / 声明式插件 Schema 规范（[`adapter_sdk.rs`](../crates/nexus-core/src/adapter_sdk.rs)、[`schemas/nexus.adapter.v1.schema.json`](../schemas/nexus.adapter.v1.schema.json)、[`examples/adapters/custom-jsonl-harness.adapter.json`](../examples/adapters/custom-jsonl-harness.adapter.json)、[`docs/ADAPTER_SDK.md`](../docs/ADAPTER_SDK.md)）**：
   - 零 AI、纯确定性声明式协议 `nexus.adapter/v1`，支持任何 JSONL 或 JSON Envelope 新兴 Harness 通过 JSON Pointer 映射与角色归一化表免编译接入；
   - 强制安全护栏：拒绝 `..`/绝对路径穿越、拒绝符号链接、拒绝内嵌明文密钥、摄取文本自动脱敏、投射原子 `0600` 落盘并写入 `sync_echo_guards` 回声免疫；
   - 提供完整 CLI（`nexus adapter validate|install|list|remove|ingest|project`）与 Control Center `GET /api/adapters` 接口。
3. **三平台原生打包与 CI/Release 全自动发布流水线（[`build_macos_app.py`](../packaging/macos/build_macos_app.py)、[`build_deb.py`](../packaging/linux/build_deb.py)、[`build_tarball_and_rpm.py`](../packaging/linux/build_tarball_and_rpm.py)、[`nexus-memory.spec`](../packaging/linux/nexus-memory.spec)、[`build_windows.ps1`](../packaging/windows/build_windows.ps1)、[`nexus-memory.wxs`](../packaging/windows/nexus-memory.wxs)、[`winget.manifest.yaml`](../packaging/windows/winget.manifest.yaml)、[`ci.yml`](../.github/workflows/ci.yml)、[`release.yml`](../.github/workflows/release.yml)）**：
   - **macOS 原生 `Nexus Memory.app` + `.dmg`**：升级为 Swift AppKit + **`NSStatusBar` 菜单栏托盘** + `WKWebView` 控制台，内嵌全部 5 个 Rust `v1.0.0` Release 二进制 + Adapter SDK Schema + Python `v0.0.1` 离线保底引擎，支持 `--self-test`、`--nexus`、`--cli` 与 `--dmg` 一键生成可挂载 `.dmg`（支持可选 Developer ID `codesign` + `notarytool` 公证）；本机实测编译产出 `Nexus-Memory-macOS-arm64.dmg`（8.47 MB），实机挂载校验 `/Applications` 链接、`codesign --verify --deep --strict`、5 端 Rust `1.0.0` `--self-test` 全部通过；
   - **Linux `.deb` / `.rpm` / 便携 `.tar.gz`**：打包全部 5 个 Rust 二进制 + `systemd --user` `nexusd.service` + 非破坏性 `prerm`/`uninstall.sh` + SDK Schema + Python `v0.0.1`，本机实测产出合法 `.deb`（7.48 MB）与 `.tar.gz`（7.33 MB）并逐项校验归档内容；
   - **Windows `.exe` / `.zip` / WiX v4 `.msi` / Winget 清单** 与 **GitHub Actions三平台 `ci.yml` / `release.yml`** 全量对接 Rust v2 + Python `v0.0.1` 验证与合并 `SHA256SUMS.txt` 发布。
4. **Phase 4 自动化 E2E 固化与 `v1.0.0` 全量封口回归（[`live_phase4_onboard_detach_sdk_and_packaging_e2e.rs`](../crates/nexus-core/tests/live_phase4_onboard_detach_sdk_and_packaging_e2e.rs)）**：
   - 新增 3 组 Phase 4 端到端测试（`zero_downtime_onboard_0600_snapshot_schema_degrade_and_lossless_detach_e2e`、`declarative_adapter_sdk_validation_security_and_bidirectional_relay_e2e`、`phase4_packaging_artifacts_and_macos_app_bundle_smoke_e2e`）；
   - **`v1.0.0` 全量回归成绩**：`cargo fmt --check` 通过；`cargo clippy --offline --all-targets -- -D warnings` **0 警告**；Rust **51/51 全部通过（0 skipped）**；Python `v0.0.1` **42/42 全部通过**；5 个 Release 二进制全新编译通过；基线规划文档 `NEXUS_MEMORY_V2_LIVE_PLATFORM_PLAN_2026-11-27.md` SHA-256 严格保持 `0f655fedfab0c5a47807e27d1c6f7bdfa715d58bb8d507b82c5bd94b2b0d4404` 零字节改动。

---

## V. 真机 Magpie 实模型 5 端接力、12 线程并发压测、浏览器实机 GUI 验收、生产加固（#13–#19）与桌面版真机上线

在 `cfe5dd0`（Phase 4 完成）之上，结合本机实装的 **Magpie 本地网关（`127.0.0.1:3425`，真实调用 `auto/deepseek-v4.1-flash` 与 `casa/gpt-6.2-sol`）**、真实多端 CLI/桌面端（**T3 Code `v0.1.13`、Claude Code、Codex、Pi、Antigravity**）、真实浏览器 Control Center 交互与真实 macOS 桌面应用 **`/Applications/Nexus Memory.app v1.0.0`** 开展了端到端实测与并发压测，共发现并根治 **7 个生产级深水问题（#13–#19）**：

1. **真机全链路暴露并根治的 7 项生产加固（#13–#19）**：
   - **#13 实时运行态桌面 GUI 保护与 `OsGuiProcessProbe` 精准作用域（[`runtime_guards.rs`](../crates/nexus-core/src/runtime_guards.rs)、[`mesh_sync.rs`](../crates/nexus-core/src/mesh_sync.rs)、[`watcher.rs`](../crates/nexus-core/src/watcher.rs)）**：将实时 Watcher 与 Mesh 兄弟投射全面切入 `project_harness_session_guarded(..., &OsGuiProcessProbe)`，运行中的真实桌面数据库（`$HOME/.t3/userdata/statev2.sqlite`、`$HOME/.gemini/antigravity/conversation_summaries.db` 等）自动安全延迟入队至 `deferred_projections` 并在空闲/退出后自动 Flush，同时对 `/tmp`、`/var/folders` 与 `std::env::temp_dir()` 隔离测试目录免误伤；
   - **#14 OpenCode 实机当前 SQLite Schema 兼容（[`runtime_guards.rs`](../crates/nexus-core/src/runtime_guards.rs)、[`adapters_tier1.rs`](../crates/nexus-core/src/adapters_tier1.rs)）**：Pre-Flight Schema Guard 与 OpenCode 投射器同时兼容 `session_v2`/`session_message`/`session_part` 与本机实测的当前 Schema `session`/`message`/`part`；本机只读 `nexus onboard --home "$HOME" --dry-run` 探测 **13/13 已安装 Harness 全部兼容、0 降级**（共识别 3,314 个本地会话）；
   - **#15 结构化 `0600` 守护日志与 `kqueue` 150ms 合并防抖 + 延迟退避（[`ipc.rs`](../crates/nexus-core/src/ipc.rs)、[`nexusd.rs`](../crates/nexus-core/src/bin/nexusd.rs)、[`watcher.rs`](../crates/nexus-core/src/watcher.rs)、[`runtime_guards.rs`](../crates/nexus-core/src/runtime_guards.rs)）**：为 `nexusd` 增加 `0600` 5 MiB 自动轮转 JSONL 日志（`~/.nexus-memory/nexusd.log`，记录 `daemon.started`、活跃 `watch_tick` 耗时/RSS、60s `daemon.heartbeat`、`lock.*`、`gc.completed`、`daemon.stopped`）；新增 150ms `kqueue` 突发写入合并防抖、`is_deferred_recently`（2s 退避）与 `flush_deferred_projections_with_min_age`（1.5s 冷却），彻底根治活跃 SQLite WAL 写入期的 8ms 轮询空转与百 KB 日志风暴（实测整场 5 轮跨端接力仅产生 16 行清晰日志）；
   - **#16 & #17 锁持有期暂停兄弟端半轮覆写、T3↔Claude 配对零误隔离与 T3 工具包装头清洗（[`watcher.rs`](../crates/nexus-core/src/watcher.rs)、[`adapters.rs`](../crates/nexus-core/src/adapters.rs)）**：任何会话存在活跃写锁期间暂停向兄弟端投射（锁释放后 150ms 内一次性完整同步），对 T3 Code 编排底层 Claude/Codex/Antigravity 同轮写入免误报 `conflicts_quarantined`，并在 Claude 摄取端剥离 `[T3 Code: this message came through T3 Code's tools...]` 内部包装前缀（实测 `conflicts = 0`、`wrapper_noise = 0`）；
   - **#18 T3 Code 首轮 `running` 态与 `nexus-hook` 竞态防分裂（[`mesh_sync.rs`](../crates/nexus-core/src/mesh_sync.rs)）**：对正在运行首轮（`status IN ('running','starting','queued','preparing')`、`nativeThreadRef` 仍为 `pending:...`）的 T3 线程延迟初始发现，且在 `nexus-hook Stop` 先行绑定 Claude UUID 时自动预挂接关联 T3 线程，确保 **T3 Code + 已装 `nexus-hook` 的 Claude Code** 永远统一为 **1 个规范会话**；
   - **#19 热驻留进程跨端增量热同步（`WarmDeltaSync` / `warm_process_cursors`，[`store.rs`](../crates/nexus-core/src/store.rs)、[`ipc.rs`](../crates/nexus-core/src/ipc.rs)、[`nexus-hook.rs`](../crates/nexus-core/src/bin/nexus-hook.rs)）**：追踪每个活跃进程 `(session_id, actor_id)` 的已见规范序号，冷启动 `--resume` 与单端连续对话**零额外 Token**，而当其他 Harness（Claude CLI/Codex/Pi）向该会话追加轮次后用户切回**仍在内存热驻留的 T3 Code / Claude REPL 窗口**时，`nexus-hook UserPromptSubmit` 自动通过 Claude 官方 `hookSpecificOutput.additionalContext` 精准注入增量轮次，**无需重启 T3 Code 或 Claude 子进程即可实时恢复跨端记忆**；
   - **macOS `.app` 签名保护加固（[`build_macos_app.py`](../packaging/macos/build_macos_app.py)）**：`--self-test`/`--cli` 强制 `python3 -B` + `PYTHONDONTWRITEBYTECODE=1` + `sys.dont_write_bytecode = True`，杜绝运行自检向已签名 `.app` 包写入 `__pycache__/*.pyc` 破坏封签，并让桌面版启动内嵌 `nexusd` 默认开启 `--watch-interval-ms 1000 --eager-sync`。
2. **真机实模型 5 端接力、12 线程并发压测、GUI 实机验收与桌面上线实测数据**：
   - **真实 Magpie 模型 5 端接力（`T1 T3 Code [auto/deepseek-v4.1-flash]` → `T2 Claude Code + nexus-hook` → `T3 Codex [casa/gpt-6.2-sol]` → `T4 Pi` → `T5 热驻留 T3 Code thread send` + Antigravity 镜像）**：**5/5 轮次全部 100% 精准召回 `ALPHA_719` / `BETA_824` / `GAMMA_935`**，统一为单一规范会话，**`conflicts = 0`、`wrapper_noise = 0`、锁获取 `0.151–0.278 ms`、锁释放 `0.089–0.138 ms`、4 端全量投射 `32.0–43.3 ms`、锁释放后自动投射延迟 `108 ms`、`nexusd` 峰值 RSS `9.61 MiB`、`nexusd.log` 共 16 行零空转**；
   - **12 线程并发读写、锁争用与内核推送基准**：
     - 空闲 `O(1)` 监听（30 绑定）：`p50 = 1.056 ms`，`p95 = 1.355 ms`，常驻 RSS **`5.86 MB`**；
     - 12 路锁争用（8 路并发 IPC FIFO 排队 + 4 路真实 `nexus-hook` 子进程）：FIFO 位次严格 `1..8` 且 8/8 按序接力晋升（`p50 = 5.516 ms`），4/4 `nexus-hook` 子进程全部以 **Exit Code `2`** 阻断零 Token 浪费（`p50 = 9.31 ms`、`max = 10.51 ms`）；
     - 12 线程并发读写风暴（8 读：`IPC FTS5` + `Control Center HTTP` + `Mode A WebDAV VFS` 与 4 写并发摄取投射）：0.36s 完成 **2,247 次操作（`6,161.0 ops/sec`）、0 错误、0 `SQLITE_BUSY`、SQLite `integrity_check = ok`**（WebDAV 读 `p50 = 0.579 ms`，HTTP 读 `p50 = 1.032 ms`，写+投射 `p50 = 26.842 ms`）；
     - 真实 macOS `kqueue` 文件推送端到端同步延迟（Claude `.jsonl` 追加 → Codex 兄弟文件落盘）：**`p50 = 62.0 ms`、`max = 82.4 ms`**；风暴后 `nexusd` 内存稳定 **`6.59 MB` RSS**；
   - **真实浏览器交互 GUI 验收（T3 Code Preview 实操 Control Center）**：验证概览诊断卡、中文 FTS5 搜索（`同步` → 2 命中带高亮）、实时 `Fork` 分支会话、Resources（Skills/MCP/Rules）、`POST /api/gc`、`/api/adapters`、`/api/onboarding` 与暗/亮主题切换，全部返回 **HTTP `200 OK`、0 JS Console 报错**；
   - **本机 `/Applications/Nexus Memory.app v1.0.0` 正式安装与真机运行验证**：`--self-test` 全绿、`codesign --verify --deep --strict` 通过，`open -a "/Applications/Nexus Memory.app"` 已在本机常驻运行（菜单栏 `NM●` + `WKWebView` 控制台），内嵌 `nexusd v1.0.0` 实测 **`0.0%` CPU、`3.72 MB`（3,808 KiB）RSS**，`nexus ping` / `nexus doctor` 正常，`~/.nexus-memory/nexusd.log` 已正常输出 `daemon.started` 与 60s `daemon.heartbeat`。
3. **永久回归固化（[`live_hardening_regression_e2e.rs`](../crates/nexus-core/tests/live_hardening_regression_e2e.rs)）**：
   - 新增 5 组纯 Rust 回归测试覆盖 #13–#19 全部边界；全量回归成绩：`cargo fmt --check` 通过、`cargo clippy --offline --all-targets -- -D warnings` **0 警告**、Rust **56/56 全部通过（0 skipped）**、Python `v0.0.1` **42/42 全部通过**、基线文档 SHA-256 严格保持 `0f655fedfab0c5a47807e27d1c6f7bdfa715d58bb8d507b82c5bd94b2b0d4404` 零字节改动。

---

## W. 真实用户 `$HOME` 正式启用（`nexus onboard`）与真机深水加固（#20–#23）

在用户授权于本机真实 `$HOME` 正式开启 Nexus Memory v2 实时同步前与上线后，通过实机配置审计与实时 `nexusd.log` 观测，进一步发现并根治 **4 项真实生产环境关键问题（#20–#23）**：

1. **#20 非破坏性深度合并 Hook 安装/卸载（[`resources.rs`](../crates/nexus-core/src/resources.rs)）**：`install_harness_hooks` 改为按事件数组去重并追加 `nexus-hook`（100% 保留既有非 Nexus 用户 Hook，如 `~/.gemini/settings.json` 原有 `BeforeTool` 与 Claude RTK Hook）；`uninstall_harness_hooks` 仅精准移除含 `nexus-hook` 的条目，绝不误删其他工具 Hook。
2. **#21 零重复 TOML/YAML 与非覆写 JSON MCP 同步（[`resources.rs`](../crates/nexus-core/src/resources.rs)）**：Codex `config.toml` 同步自动跳过托管块外已定义的 `[mcp_servers.<key>]` 表（杜绝 TOML 重复表解析错误），Codex 扫描器过滤 `.http_headers`/`.headers` 嵌套子表；Goose YAML 跳过已存在顶层 `extensions:`；JSON 目标配置保留既有本地 MCP 项，绝不用脱敏模板覆写用户本地可用配置。
3. **#22 大存量本机安全接入（`min_mtime_ms` / `--recent-hours` + 独立全局规则保护 + 守护进程同源 IPC，[`store.rs`](../crates/nexus-core/src/store.rs)、[`mesh_sync.rs`](../crates/nexus-core/src/mesh_sync.rs)、[`onboarding.rs`](../crates/nexus-core/src/onboarding.rs)、[`nexus.rs`](../crates/nexus-core/src/bin/nexus.rs)）**：存量会话 > 100 时默认仅纳管最近 24 小时活跃会话及此后全部新建/续聊会话（杜绝 3,331 个历史会话触发 ~40,000 文件侧边栏爆炸，历史会话被重新打开时自动实时纳管）；当多个客户端已维护不同全局规则文件（`CLAUDE.md`/`AGENTS.md`/`GEMINI.md`）时自动保护互不覆写；仅当 `socket_path` 属于当前 `nexus_home` 时经由同源 `nexusd` IPC 驱动首轮同步。
4. **#23 大会话真机实时性能根治（[`adapters_tier1.rs`](../crates/nexus-core/src/adapters_tier1.rs)、[`runtime_guards.rs`](../crates/nexus-core/src/runtime_guards.rs)、[`mesh_sync.rs`](../crates/nexus-core/src/mesh_sync.rs)、[`watcher.rs`](../crates/nexus-core/src/watcher.rs)）**：`project_to_opencode` 改用确定性轮次时间戳与增量差异落盘（消除 1,958 事件大会话每 tick 3,000+ 次 APFS `fsync`）；`OsGuiProcessProbe` 增加 2 秒 `/bin/ps` 进程表缓存并对持续运行的 `gui_running` 延迟项零写跳过（配合 10s 后台冷却）；T3 Code 发现改为单次 SQL 预取 `updated_at`（消除 289 次重复开库）。
5. **本机实机激活与回归结果**：
   - 已于本机执行真实 `nexus onboard --home "$HOME" --install-hooks`，先生成 `0700`/`0600` SHA-256 原始快照 `snap-1796225679265-e1a36305`（16 份配置/规则完整备份），启用全部 **13/13 Harness**，验证 `~/.codex/config.toml`、`~/.claude/settings.json`、`~/.gemini/settings.json` 等全部 TOML/JSON 合法且 4 份全局规则文件 SHA-256 零字节改动；
   - 新增回归测试 `bug20_bug21_bug22_non_destructive_hook_merge_mcp_dedup_and_recent_mtime_mesh_filter`；全量回归成绩：`cargo fmt --check` 通过、`cargo clippy --offline --all-targets -- -D warnings` **0 警告**、Rust **57/57 全部通过（0 skipped）**、Python `v0.0.1` **42/42 全部通过**、基线规划文档 SHA-256 严格保持 `0f655fedfab0c5a47807e27d1c6f7bdfa715d58bb8d507b82c5bd94b2b0d4404` 零字节改动。

---

## X. 跨线程联动排查与 MCP 同步四项根因彻底封口（#24–#26）

响应 Magpie 路由中心跨线程排查请求（解决早期 `nexusd` 写入 `[mcp_servers.bitbrowser_http_headers]` 空表导致 `codex` 报 `invalid transport` 启动失败及本机与 Magpie Library 双写冲突），完成本机职责解耦与 4 项代码根治：

1. **本机 MCP 权威边界解耦与污染清零**：
   - 将本机 `~/.nexus-memory/canonical.sqlite` 中 `onboard-res-user` 设为 `auto_sync_mcp = 0`（由 Magpie Library 独占本机全局 MCP 分发权威，Nexus Memory 专注 Sessions / Projects / Sections / Skills 实时同步）；
   - 基于 `snap-1796225679265-e1a36305` 无损清除 `~/.codex/config.toml`、`~/.claude/settings.json`、`~/.gemini/settings.json`、`~/.config/opencode/opencode.json`、`~/.config/zed/settings.json`、`~/.cursor/mcp.json`、`~/.workbuddy/mcp.json`、`~/.kiro/settings/mcp.json` 等全部受污染 MCP 条目，并移除早期自动创建的 `~/.t3/settings.json` 与 `~/.pi/agent/mcp.json`；完整保留全部既有/Nexus Hook 与 `~/.claude.json` 原生 `gmail` OAuth MCP；实测 `codex mcp list` 退出码 `0` 正常加载全部 9 个服务。
2. **#24 泛化 Codex TOML 嵌套子表解析（[`resources.rs`](../crates/nexus-core/src/resources.rs)）**：新增引号感知的 `strip_toml_line_comment` / `split_toml_table_segments`，重构 `parse_codex_toml_mcp_servers` 与 `collect_existing_toml_mcp_servers`：仅 `[mcp_servers.<srv>]`（根表）、`.env`、`.headers`/`.http_headers` 归属父服务器，其余任意嵌套子表（`.env_http_headers`、`.oauth`、`.tools` 等）均严禁注册为独立 MCP，且丢弃无 `command`/`url` 的空项。
3. **#25 双层有效 Transport 强制守卫（[`resources.rs`](../crates/nexus-core/src/resources.rs)）**：摄取层 `upsert_mcp_server_raw` 强拒 `command` 与 `url` 均为空的无效配置（不再写入 `transport = "unknown"`）；投影层 `is_syncable_mcp_server_for_target` 在 TOML / YAML / JSON 三种格式发射前再次兜底过滤历史残余无效行，彻底杜绝生成任何无 transport 空表。
4. **#26 跨端广播隔离、Codex 原生插件去重、OpenCode 顶层格式修正与 Magpie Hub 自动感知（[`resources.rs`](../crates/nexus-core/src/resources.rs)、[`onboarding.rs`](../crates/nexus-core/src/onboarding.rs)）**：
   - 禁止向异构 Harness 广播相对路径命令（`./`、`../`、`.\`、`..\`，如 Codex 专属 `./Codex Computer Use.app/...`）以及 per-agent Magpie Hub URL（`/mcp/magpie/hub/<agent>`）；
   - 新增 `collect_enabled_codex_plugins`，自动识别 Codex 已启用的原生插件 `[plugins."<name>@..."]`（如 `real-world-interaction@personal`），禁止重复注入同名 `[mcp_servers.<name>]`；
   - 修正 OpenCode MCP 写回路径为真实顶层 `mcp.<name>`（不再嵌套至 `mcp.servers.<name>`）；
   - `execute_zero_downtime_onboard` 自动探测用户配置中是否已存在 `/mcp/magpie/hub/`，若存在则默认将 `onboard-res-user` 的 `auto_sync_mcp` 置为 `false`，开箱避免与 Magpie 双写冲突。
5. **永久回归与热更新验收（[`live_hardening_regression_e2e.rs`](../crates/nexus-core/tests/live_hardening_regression_e2e.rs)）**：
   - 新增回归测试 `bug24_bug25_bug26_toml_subtables_transport_guard_opencode_top_level_and_broadcast_filters`，同步更新 OpenCode 顶层格式断言；
   - 全量成绩：`cargo fmt --check` 通过、`cargo clippy --offline --all-targets -- -D warnings` **0 警告**、Rust **58/58 全部通过（0 skipped）**、Python `v0.0.1` **42/42 全部通过**、基线文档 SHA-256 严格保持 `0f655fedfab0c5a47807e27d1c6f7bdfa715d58bb8d507b82c5bd94b2b0d4404` 零字节改动，并已完成 `/Applications/Nexus Memory.app v1.0.0` 热替换与重签验收。
6. **#27 共享 SQLite 跨会话 mtime 泄漏导致 Cursor / OpenCode 误报冲突根治（[`watcher.rs`](../crates/nexus-core/src/watcher.rs)、[`live_hardening_regression_e2e.rs`](../crates/nexus-core/tests/live_hardening_regression_e2e.rs)）**：
   - 真机运行观测发现：当某活跃会话持有 `claude-code` 写锁期间，其他无关会话向共享 `Cursor/state.vscdb` 或 `opencode.db` 投射引起文件 mtime/size 变化时，`watcher.rs` 跳过了共享库句柄的每会话回声校验并直接隔离误报冲突（且对 `opencode` 误将消息计数 `ingest_byte_offset` 当作字节偏移切分自身 JSON）；
   - 修复：1）`stat_binding_locator` 的 `opencode` 分支不再混入共享 `opencode.db`/`-wal` mtime；2）新增 `binding_has_real_unseen_mutation`，在触发异端持锁冲突隔离前按具体 `native_session_id` 精确核验 `cursor`、`opencode`、`t3code`、`warp-oz` 的每会话内容摘要（`sync_echo_guards`）与消息/字节游标——无关会话变更或回声零误报、真实并发修改仍精准隔离；3）`divergent_delta_preview` 仅对真正的字节偏移 JSONL 句柄调用 `read_tail_from_offset`。新增回归用例 `bug27_shared_db_cursor_and_opencode_never_false_quarantine_on_unrelated_session_updates`（Rust **59/59 全绿**）。
