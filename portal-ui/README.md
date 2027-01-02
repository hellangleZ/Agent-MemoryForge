# Agent-MemoryForge Portal UI

这套控制台帮助开发者接入已有 Agent，排查一次调用，修正一条记忆。登录后按账号权限显示操作。首次打开 `/workspace` 进入接入页，有成功业务调用后默认进入调用排查。

1. **接入 Agent** · `/workspace?view=connect`。运行隔离示例。小林的偏好只对本人可见，同事能看到 15 分钟的团队回滚窗口。查看更正为 30 分钟的结果，再用当前空间的 Python 或 cURL 示例连接真实服务。
2. **调用排查** · `/workspace?view=calls`。查看按任务选择的记忆和文档、预算取舍、来源以及调用方回报。手动试查独立标记。历史版本无法再读取时标示缺失。
3. **记忆库** · `/workspace?view=library`。从当前调用进入来源，更正后复测原问题，或检查并清除关联内容。待确认候选、图谱发布和清理重试按权限与服务配置显示。

工作空间只在顶栏切换。对话测试用于验证内置 Agent。管理员在设置中管理服务、成员和索引。详见[查询与写入说明](../docs/AGENT_EVIDENCE.zh-CN.md)。

## 核心能力

### 1. 三层记忆模型（严格限定 3 种 tier）

| Tier | 中文名 | Scope | 说明 |
|---|---|---|---|
| `preferences` | 偏好 (Preferences) | `user` | 用户私有键值偏好，按 `key` 幂等覆盖，`value` 支持原生 JSON 类型（字符串、数字、布尔、数组、对象） |
| `semantic` | 长期事实 (Semantic) | `project` | 工作空间共享的事实、决策、约束与契约（`category`: `fact` / `decision` / `constraint` / `contract`） |
| `stm` | 会话摘要 (STM) | `conversation` | 按 `conversation_id` 组织的会话摘要（`summary` / `key_points` / `covers_from_turn`–`covers_to_turn`） |

- 三层记忆都不会遍历图谱。项目关系可经授权与严格本体校验发布到 BY_RAG，图谱可辅助文档检索。
- **Canonical `data` 与双时态展示**：检索命中按层级展示规范 `data` 字段，并附双时态时间条：
  - 发生时间 `occurred_at`（或 `occurred_from` → `occurred_to`，为空时显示 `未知`，绝不回退用 `recorded_at` 冒充）
  - 记录/更新时间 `recorded_at` / `updated_at` / `created_at`
  - 生效窗口 `valid_from` ~ `valid_until` 与过期时间 `expires_at`
- **关系三元组 `relationship`**（`semantic` / `stm`）：
  - 卡片上渲染紧凑关系链：`billing-service → depends_on → auth-gateway`（为 `null` 时不渲染）。
  - 写入表单提供可折叠的 `subject` / `relation` / `object` 输入，三项齐全时写入 `relationship`。
  - 检索面板支持 `entity`（关联实体）与 `relation`（关系类型）过滤。
- **格式自动修正提示**：当 `metadata.format_repaired === true` 时展示琥珀色 `"格式已自动修正"` 徽标并展示 `metadata.format_notes`；正常条目显示 `"规范格式"`。

### 2. 高级管理工具 (`/admin/memory/advanced`)

四个功能标签：

1. **概览与检索 (Browse & Search)**：3 张层级统计卡片（兼容 `{count, size_bytes}` 与纯数字及 `by_tier` 字段）、索引健康状态、重建索引、层级过滤胶囊与下拉、`as_of`（记录时间回溯）与 `valid_at`（事件生效时间）双时态回溯、`include_superseded` 开关、`entity`/`relation` 过滤、可折叠原始 JSON 查看器。
2. **会话记忆浏览 (STM Browser)**：通过 `POST /v1/memory/read`（`tier: "stm"`，绝不传 `semantic`）按 `conversation_id` / `user_id` 拉取会话摘要，按时间正序渲染，支持 `exclude_recent_turns`（跳过最近 N 轮）预览。
3. **写入记忆 (Write Memory)**：按层级结构化表单 + 偏好值类型编辑器（`string` / `number` / `boolean` / `json`）+ 高级原始 `data` JSON 模式（本地语法校验）。自动携带 `scope`、`tier`，STM 强制要求 `conversation_id`。写入成功展示 `entry_id` 与服务端归一化结果卡片，并提供“立即在搜索结果中查看”；失败原样展示后端 `detail`/`error`。
4. **上下文预览 (Context Preview)**：调用 `POST /v1/memory/context` 模拟三层记忆组合效果，展示 `content`、`stable_prefix`、`dynamic_context` 与 `degraded` / `prefix_stable` / `prompt_chars` / 延迟毫秒。

### 3. 用户与权限 (`/admin/users`)

配置账号同步后才显示 BY_RAG 同步操作。

- 用户表格：`is_active` 状态徽标（`启用中` / `已停用`）、角色徽标、`byrag_sync_enabled` 桥接状态徽标。
- 单行操作：
  - **停用 / 启用**调用 `/portal/v1/admin/users/disable` 与 `/enable`，支持 `strict_byrag_sync` 严格同步复选框。
  - 内联反馈卡片区分本地状态与 `byrag_sync`（成功绿色、失败/超时琥珀色，并显示 `detail` 与 `internal_tenant_id`）。
  - 严格模式下 HTTP 502（BY_RAG 预同步失败、本地未变更）保持本地状态徽标不变并展示服务端详情。
- 顶部 **"同步用户到 BY_RAG (Sync Users)"** 弹窗：调用 `/portal/v1/admin/byrag/sync-users`，展示 `users_total`、`synced_batches/batches`、`ok` 与 `errors` 列表；HTTP 400 时给出 `AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED=true` 等网关环境变量配置提示。
- 保留原有新建用户、角色/Tenant 编辑、密码重置、配额设置/用量展示与删除用户功能。

### 4. 对话测试 (`/admin/chat/[agent]` 与 `/chat/[agent]`)

- SSE 流式对话（`POST /v1/chat/stream`），支持 `token` / `meta` / `tool` / `step` / `error` / `done` 事件。
- 工具调用状态徽标（运行中 / 已完成 / 失败）、停止生成（`AbortController`）、新会话、Agent 选择器。
- 在对话区选择会话，使用控制台统一的工作空间。
- 发送前可以通过 `/v1/memory/context` 手动试查。查询预览不会发给模型。发送后依照调用记录核对实际选入和回报的条目。

## API 代理说明（重要）

自本次重构起，`/api/*`、`/v1/*`、`/portal/v1/*` 通过 **App Router 运行时 Route Handlers** 转发（`src/lib/serverProxy.ts` + `src/app/{v1,portal/v1,api}/[...path]/route.ts`），不再使用 `next.config.js` 的 `rewrites()`：

- `next.config.js` 的 `rewrites()` 会在 `next build` 阶段把目标地址写死进 `.next/routes-manifest.json`，导致运行时注入的 `PORTAL_API_PROXY_TARGET`（例如 Docker 容器内 `ENV PORTAL_API_PROXY_TARGET=http://gateway:8080`）失效。
- 运行时 Route Handler 每次请求读取 `process.env.PORTAL_API_PROXY_TARGET`（默认 `http://127.0.0.1:8080`），完整透传 Cookie（含多条 `Set-Cookie`）、`x-workspace-id`、查询参数及 SSE 流式响应体。

## 本地开发与测试

### 安装与构建

```bash
npm ci
npx tsc --noEmit
npm run build
npm run lint
```

字体使用系统字体栈（`system-ui` / `-apple-system` / `PingFang SC` 等），不依赖 Google Fonts 网络下载，离线构建稳定可复现。

### 启动开发服务器（避免占用 3000）

```bash
PORTAL_API_PROXY_TARGET=http://127.0.0.1:8080 npm run dev:custom
# 默认 dev:custom 使用 PORT 环境变量，可指定：
HOST=127.0.0.1 PORT=19200 npm run dev:custom
```

### Playwright E2E

默认在 `127.0.0.1:19200` 上对生产构建（`next start`）运行测试（先执行 `npm run build`）：

```bash
npm run build
npx playwright install chromium webkit
npx playwright test
```

- 默认项目：`chromium`、`mobile-chrome`、`webkit`、`mobile-safari`。
- 如需运行 Firefox（部分新版 macOS 内核与 Playwright 自带 Firefox 启动存在兼容问题），可显式开启：
  ```bash
  E2E_FIREFOX=1 npx playwright test --project=firefox
  ```
- 其他常用环境变量：`E2E_PORT`（默认 `19200`）、`E2E_SKIP_WEB_SERVER=1`、`E2E_REUSE_EXISTING_SERVER=1`、`E2E_USE_DEV_SERVER=1`。

## 目录结构

- `src/components/console/` 包含接入示例、调用排查、版本更正、候选确认、严格发布与维护操作。

- `src/lib/memory.ts`：3 层规范类型（`PreferenceData` / `SemanticData` / `StmData` / `MemoryRelationship`）、防御性统计与结果归一化函数、请求体构造函数。
- `src/lib/api.ts`：带 Cookie 会话与 token 刷新的 API 客户端、用户与 BY_RAG 同步接口。
- `src/lib/serverProxy.ts`：运行时网关反向代理（流式透传、Cookie 保留）。
- `src/components/ui/`：`Card`、`Button`、`Badge`、`Input`/`Select`/`Textarea`、`Toast`、`Modal`、`Tabs`、`EmptyState`、`JsonView`、`TimeDisplay`、`JsonValueEditor`。
- `src/components/memory/`：记忆中心各功能面板与卡片组件。
- `src/components/users/`：BY_RAG 同步反馈卡片与批量同步弹窗。
- `src/components/layout/AppShell.tsx`：统一控制台外壳（固定侧栏、顶栏、工作空间切换、明暗主题切换）。
