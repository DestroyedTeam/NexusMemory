# Nexus Memory v2：次世代实时跨 Harness 统一记忆与调制解调层 — 全面调研与架构规划

> **日期**：2026-11-27  
> **状态**：架构调研与总体设计规划（Design & Research Blueprint — 尚未开始编码）  
> **前置基线**：Nexus Memory v0.0.1（25 Harness / 23 全双向确定性离线迁移引擎）已就绪，将长期保留为**保底迁移工具、冷启动导入器、灾备回滚工具与差分测试基准（Oracle）**。  
> **目标**：从“离线批处理搬运工具”跃迁为 **0 AI 介入、极致性能、跨 macOS / Windows / Linux 的实时单源真相（Single Source of Truth）调制解调层（Modem / Adapter Platform）**，统一承载 **Projects、Section Groups、Sessions（DAG）、Skills、MCPs、Plugins 与 Scheduled Tasks**，并提供严格的 **FIFO 排他会话写入锁与实时并发冲突拦截**。

---

## 0. 核心结论先览（Executive Summary）

经过对 v0.0.1 已支持的 **25 个主流 AI Harness / Lane** 的真实存储引擎、运行时缓存、Plugins、Scheduled Tasks 机制，以及 macOS / Windows / Linux 三大操作系统用户态文件系统与 IPC 机制的深度调研，得出 **5 条决定成败的核心架构结论**：

1. **不能迷信“纯 FUSE 一刀切”**：调研发现近半数主流 Harness（Codex `state_5.sqlite`、T3 Code `statev2.sqlite`、Cursor `state.vscdb`、WorkBuddy `workbuddy.db`、Antigravity `conversation_summaries.db`、Warp `warp.sqlite`、Goose/Kiro/Zed/新版 OpenCode SQLite）核心依赖 **SQLite WAL 模式（`-wal` + `-shm` mmap 共享内存 + 字节范围锁）** 甚至运行期 Electron/Rust 内存状态机。把 SQLite 文件强行架在 FUSE 或 NFSv4 上会导致 `-shm` 页缓存失步与 **`SQLITE_CORRUPT` 静默损库**。
2. **正确解是“统一本地高性能守护进程（`nexusd`）+ 三模态混合调制解调层（Hybrid Modem Plane）”**：
   - **模态 A（按需虚拟文件系统 VFS）**：专用于 **单会话单文件（JSONL/JSON）** 及 **Skills/资源目录**，读时按需零冗余投影，写时内核态拦截并发并返回 `-EBUSY`（Linux 原生 FUSE3；macOS 15.4+ 原生 FSKit / 旧版纯 Rust `nfsserve` 零内核扩展回退；Windows WinFsp / ProjFS）。
   - **模态 B（零驱动实时增量同步 + CoW 物化投影 + SQLite WAL CDC / 原生 RPC 桥）**：**Day-1 全平台开箱即用，无需安装任何内核驱动**；采用 **惰性/轮次边界投影**（消除 N 倍 token 写放大）与 APFS/Btrfs/ReFS **写时复制 Reflink**（零磁盘冗余）；对 SQLite 类 Harness 保持本地 SSD 原生落盘，通过 WAL 增量监听 + 原生控制面（Codex `app-server` / T3 Code API / OpenCode API / ACP）或安全短事务双向同步。
   - **模态 C（主动控制面拦截：Hooks / ACP Proxy / CLI Shim）**：解决“文件写入前拦截并发”的关键。如果只靠文件监听，第二个 Harness 已经把请求发给 LLM、烧完 Token 甚至改完代码才发现冲突；而利用 Claude Code / Codex / Gemini CLI / Antigravity / Windsurf / Cline / Roo / Kiro / Pi / DSH 的 **原生阻塞 Hook**（如 `UserPromptSubmit` / `PreToolUse` 返回 `exit code 2`）以及 ACP 代理，可在 **< 1 ms 内、调用 LLM 之前直接阻断冲突**。
3. **三层纵深防御的 FIFO 排他会话锁**：
   - **细粒度**：按 `canonical_session_id` 独立加锁，支持 **多读者并发观察 + 单写者排他**；不同 Session、以及同一父 Session 派生的多个并发 Subagent 互不阻塞。
   - **严格 FIFO + 策略分化**：交互式并发操作采用 **FIFO 先占先得 + 冲突立即拒绝（`FAIL_FAST_REJECT`）**，并返回持锁者信息与三种安全选项（等待 / 只读观察 / 显式 Fork 为独立子分支 `S'`）；绑定会话的定时任务采用 **有界 FIFO 队列 / 延迟 / 新建独立会话**，绝不与人类活跃轮次撞车。
   - **防死锁与防僵尸写**：Lease TTL 心跳 + OS `(PID, proc_start_time)` 进程存活核验（免疫 PID 复用）+ 单调递增 **Fencing Token (`u64`)** + 未 Hook 的 GUI 客户端越权写入 **自动隔离至 Conflict 冲突分支**（永不污染主分支）。
4. **Scheduled Tasks 必须坚持“单激活执行器（Single-Active-Executor）”原则**：若把同一个定时任务同时启用投影到 5 个 Harness，到点将触发 **5 倍重复执行（Thundering Herd）**、烧毁 5 倍 Token 并导致 Git 冲突。Nexus 统一保存规范调度定义，通过 **集中调度器 `nexus-scheduler`（对接 `launchd` / `systemd` / Windows Task Scheduler）** 或 **单一指定 Harness 激活 + 其余 Harness 只读/禁用影子投影** + `(schedule_id, slot_ts)` 幂等账本彻底杜绝重复执行。
5. **技术栈与产品形态**：**核心引擎必须选用 Rust**（零 GC 抖动、单二进制 ~20MB、常驻内存 < 30MB、JSONL/zstd 解析较 Python 快 30–60x、全平台原生 OS/VFS 绑定完备）；**产品形态采用“后台常驻服务 `nexusd` + 毫秒级 Hook/CLI 二进制 `nexus` + 轻量系统托盘 / Tauri v2 控制台”三层解耦架构**，在 macOS 上以签名 `.app` 包同时承载菜单栏应用与 Apple FSKit 扩展。

---

## 第一部分：25 个 AI Harness 深度全景调研

本调研覆盖 Nexus Memory v0.0.1 迁移工具支持的全部 **25 个 Harness / Lane**（结合本机真实数据库 Schema 核验、代码库 E3–E5 证据与 2026 年官方文档/源码核查），聚焦于用户要求的 **四大核心维度**：
1. 实时存储介质、并发读写与运行期缓存/重载机制；
2. Projects / Section Groups / Sessions（含分支与子代理）管理方式；
3. Skills / MCPs / Plugins & Hooks 管理方式；
4. Scheduled Tasks（定时任务 / 自动化 / 会话循环）管理方式。

### 1.1 按底层存储与运行时机制的四大分类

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

#### 陷阱 1：SQLite 活库绝对不能放上 FUSE / NFSv4
正如我们的实测与 SQLite 官方架构所证明：
- 现代 Harness（Codex、T3 Code、Cursor、WorkBuddy、Antigravity、Warp、Goose、Kiro、Zed、新版 OpenCode）几乎全部以 **SQLite WAL 模式**运行。
- WAL 模式强依赖 `-shm` 文件的 **内核共享内存映射（`mmap MAP_SHARED`）**、4KB 页级随机读写、`fsync` 严格写序以及 POSIX `fcntl` / Windows `LockFileEx` 字节范围锁。
- 如果在用户态 FUSE/NFS 上动态合成或拦截一个虚拟 `.sqlite` 文件：
  1. 无法在二进制 4KB B-Tree 页层安全地把“其他 Harness 的 JSONL 变更”实时注入另一个正在 `mmap` 该 SQLite 文件的进程内存页缓存中——这会瞬间触发 **`SQLITE_CORRUPT`**；
  2. 就算只是拦截写操作，整库返回 `-EBUSY` 会导致整个 T3 Code / Cursor / Codex App 崩溃，而不是仅拒绝冲突的那一个 Session！
- **结论**：**所有 SQLite 数据库必须原生落在本地 SSD 文件系统上**，由 `nexusd` 以 **WAL 增量 CDC + 原生控制面 RPC / 安全短事务** 的方式接入。

#### 陷阱 2：跨 OS 用户态虚拟文件系统（VFS）的碎片化与安装门槛

| 维度 | Linux (`FUSE3 / fuser`) | macOS (`FSKit` vs `nfsserve` vs `macFUSE`) | Windows (`WinFsp` vs `ProjFS`) |
|---|---|---|---|
| **推荐方案** | **原生 FUSE3 (`/dev/fuse`)** | **首选：macOS 15.4+ 原生 `FSKit`**（Swift `FSModule` + Rust 核心）；**回退：纯 Rust 本地回环 `nfsserve`（零内核扩展）** | **首选：`WinFsp` (`winfsp-rs`)**；**零驱动备选：`Windows ProjFS`**（系统自带可选功能） |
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

### 2.4 极致性能指标预算（Performance SLA）

为满足“足以弥补各 Harness 实时读写渲染开销”的硬指标，核心热路径全量使用 Rust 零拷贝/增量解析，性能预算如下：

| 热路径操作 | 目标 P50 延迟 | 目标 P99 延迟 | 实现机制 |
|---|---|---|---|
| **FIFO 会话锁申请 / 冲突拒绝** (`nexus-hook` → `nexusd`) | `< 0.5 ms` | `< 2 ms` | 静态 Rust 极速短命二进制 + UDS/Named Pipe + 内存 `DashMap` 串行仲裁 |
| **单轮新增 JSONL 增量摄取**（~4 KiB） | `< 50 µs` | `< 200 µs` | `seek(ingest_byte_offset)` + `sonic-rs` SIMD 解析单行 + 追加写入 `nxlog` |
| **热缓存 Session VFS 读取**（500 轮对话） | `< 50 µs` | `< 300 µs` | 按 `(session_id, harness_id, rev)` 键控的 LRU 投影字节页缓存 |
| **冷投影渲染 500 轮 Session → Claude/Codex JSONL** | `< 1.5 ms` | `< 5 ms` | 预分配缓冲区 + 零中间 AST 流式序列化（对比 Python v0.0.1 提速 30–60x） |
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
| **核心守护进程 (`nexusd`) & CLI (`nexus`, `nexus-hook`)** | **Rust** (`tokio`, `sonic-rs`/`simd-json`, `zstd`, `blake3`, `rayon`, `toml_edit`, `notify`, `clap`, `tracing`) | 淘汰 Python（GIL 与启动耗时无法胜任 <1ms Hook 与 VFS）；淘汰 Node/TS（内存高、GC 抖动、驱动 FFI 弱）；淘汰 Go（cgo 开销大、GC 尾延迟影响 VFS 回调） | 零 GC 抖动、~20MB 单二进制、<30MB 常驻内存、Hook 冷启动 ~1.5ms、解析比 Python 快 30–60x、内存安全 |
| **规范存储引擎** | **内嵌 SQLite WAL + FTS5 (`rusqlite` bundled)** + **分段只追加事件日志 (`.nxlog`)** + **BLAKE3 CAS Blob 目录** | 淘汰纯 JSON 文件（无法做 ACID 事务与毫秒级查询）；淘汰独立外置 DB 如 Postgres（增加用户运维负担） | 零运维、ACID 跨实体事务、极速全文检索、大附件外置防库膨胀、天然支持备份与校验 |
| **VFS 虚拟文件系统层（Mode A）** | Linux: **`fuser` (FUSE3)**；macOS: **Swift `FSKit` AppEx (`macOS 15.4+`) + Rust `nfsserve` 回退**；Windows: **`winfsp-rs` + `ProjFS` 备选** | 淘汰 `macFUSE`（Apple Silicon 需降级系统安全，劝退 95% 用户）；淘汰 Dokany（稳定性与性能远逊 WinFsp） | 全平台零 kext 降级方案完备，且有 Mode B 零驱动模式兜底 |
| **本地 IPC 通信** | macOS/Linux: **Unix Domain Socket (`0600`)**；Windows: **Named Pipe (User-Only SID DACL)**；协议：**Length-Delimited Protobuf / rkyv** | 淘汰裸 TCP 端口作为主 IPC（易被同机其他用户/恶意网页探测或端口冲突） | 亚毫秒延迟、内核级进程凭证校验（`SO_PEERCRED` / `LOCAL_PEERPID` / `GetNamedPipeClientProcessId`）、彻底防 CSRF |
| **密钥与凭据管理** | **`keyring-rs`**（对接 macOS Keychain / Windows Credential Manager / Linux `libsecret` + 本地加密保险库回退） | 严禁明文写入 JSON/TOML/SQLite | 与 v0.0.1 零凭据泄漏安全红线 100% 一致 |
| **桌面托盘 / 控制中心 UI** | **Tauri v2**（Rust 后端直连 `nexusd` + 轻量 WebView 前端） | 淘汰 Electron（单托盘吃 300MB+ 内存，违背轻量底座定位） | 安装包 <15MB、极低内存；且 macOS `.app` 天然作为签名宿主承载 `FSKit` App Extension |
| **离线迁移保底引擎** | **保留现有 Python v0.0.1 代码库**（逐步通过 Rust Core 暴露同等 CLI，并建立双引擎差分测试） | 不推倒重来 | 已有 25 Harness E3–E5 实战验证，直接作为 v2 Codec 的黄金回归基准（Oracle） |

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
| **按需 VFS (Mode A)** | macOS 15.4+: **原生 `FSKit`**；旧版: **`nfsserve` 本地回环** | **`WinFsp`**（首选读写全能）或 **`ProjFS`**（免第三方驱动懒加载） | **内核原生 `FUSE3`** (`/dev/fuse`, 零驱动) |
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
     - **macOS**：签名 `Nexus Memory.app` 内嵌 Swift `FSKit` AppEx（macOS 15.4+）+ 纯 Rust `nfsserve` 本地回环回退。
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
| **macOS FSKit 系统版本门槛与签名复杂度** | 中高 | FSKit 仅限 macOS 15.4+ 且需 Apple Developer 签名与扩展授权 | 采用 **Mode B 零驱动模式作为默认基座**，Mode A VFS 作为可选增强层（macOS 15.4+ 用 FSKit，旧版用纯 Rust `nfsserve`），避免卡死整体可用性 |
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
