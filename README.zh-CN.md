# Agent-MemoryForge · 让 Agent 在下一次对话里沿用正确的决定

[English](README.md) · [Rust 启动说明](rust/README.md) · [调用示例与字段](docs/AGENT_EVIDENCE.zh-CN.md) · [BY_RAG](https://github.com/hellangleZ/BY_RAG_V2) · [业务价值、演示案例与技术边界](docs/ENTERPRISE_MEMORY.zh-CN.md)

**Agent-MemoryForge（AMF）让 Agent 跨会话记住用户习惯、接续未完成的任务，并沿用团队当前的决定。** 开发者通过 REST 或 MCP 接入已有 Agent。业务负责人可以追查回答用了哪些记忆，更正后用原问题复测。

**团队昨天把回滚观察期改成了 30 分钟，为什么 Agent 今天还说 15 分钟？** 旧聊天里仍有大量“15 分钟”。小林希望看检查清单，小周偏好文字说明。两人新开会话时，应该各自沿用自己的格式，同时拿到同一条 30 分钟的项目决定。

```mermaid
flowchart TD
    A["个人偏好 · 小林要清单"] --> S["识别用户与项目空间"]
    B["任务进度 · 正在演练回滚"] --> S
    C["团队决定 · 30 分钟取代 15 分钟"] --> S
    S --> P["按生效版本与上下文预算选择完整条目"]
    P --> R["Agent 为小林生成 30 分钟检查清单"]
    P --> T["控制台查看选入与跳过原因"]
    T --> U["核对调用方回执，更正后复测"]
    classDef focus fill:#dcfce7,stroke:#15803d,color:#14532d
    class R focus
```

## 相比保留聊天记录或只做相似度检索，AMF 多解决了什么？

| 常见做法 | AMF 的设计 | 给团队带来的变化 |
|---|---|---|
| 把最近几轮对话重新放进提示词 | 个人偏好、任务进度、项目决定分开管理 | 小林的格式要求不会变成全员规则 |
| 按相似度找历史记录 | 记录新决定替代了哪条旧决定，分开记录业务生效时间和系统获知时间 | 旧值出现再多次也能明确失效，历史仍可追溯 |
| 自动保存模型总结 | 从对话中提炼的项目事实先进入候选，明确确认共享后才写入 | 一句讨论中的提议不会自动变成团队决定 |
| 只能检查最终回答 | 显示选入原因、预算不足时跳过的完整条目和可选的调用方回执 | 可区分 AMF 返回了什么、客户端报告发送了什么。回执无法证明模型采纳了内容 |

**从一次错误回答入手。** 在控制台找到对应调用，查看选中的是哪一版，核对发送回执，再更正来源并用同一个问题比较结果。

[![调用详情中的选入记录及回执状态](docs/assets/console-calls.png)](docs/assets/console-calls.png)

**从独立记忆开始。** 默认本地运行，基础召回无需外部模型或向量库。接入 BY_RAG 后可用向量和重排增强记忆召回，也可单独开启制度原文查询。图谱帮助查文档，记忆召回始终不走图谱。

## 一次提问，两个判断

| Agent 要判断什么 | 应查看的依据 | 不能据此推出什么 |
|---|---|---|
| 我该按谁的习惯输出 | 当前用户的 `preferences` | 整个团队也喜欢此格式 |
| 项目采用哪种回滚策略 | 本空间有效的 `semantic` 项目决定 | 决定已通过合规审批 |
| 上次做到哪里 | 当前用户的 `stm` 会话摘要 | 摘要就是合同原文 |
| 现在能否发布 | BY_RAG 找到的手册段落、修订指纹、适用条件 | 查不到限制就能执行操作 |

检索算法能给文字排序，Agent 还要判断文字的用途。会议里“计划周五上线”能帮助恢复任务，手册里“周五冻结，除非审批”决定还需核对什么。两者同时命中时，保留原计划，指出限制，请求审批依据。记录过计划、模型看过计划和实际执行是三件事。

```mermaid
flowchart TD
    A[谁在什么空间提问] --> B[校验租户、成员与调用主体]
    B --> C[按范围、有效期和版本选择记忆]
    B -->|可选| D[向 BY_RAG 查询文档]
    C --> E[上下文预算与两路状态]
    D --> E
    E --> F[Agent 核对冲突并决定下一步]
    F -->|调用方回报| G[核对实际发送的条目]
    G --> H[更正来源并复测]
```

## 企业扩容与运维分工

高峰期可以增加 Redis 蒸馏消费者，让独立会话并行处理。在线交互和后台蒸馏可分配不同的模型服务，防止后台任务挤占交互容量。

| 责任方 | 职责 |
|---|---|
| AMF 应用层 | 请求并发、队列消费、模型接口调用、租户隔离和业务写入一致性 |
| 企业平台或托管服务商 | 数据库、Redis 的集群部署、复制、选主、故障转移、备份恢复与容量规划 |

企业提供兼容的服务地址、凭据和网络策略。部署前需核对客户端支持的协议与故障切换方式。随附 Compose 使用单实例依赖。本地记忆、审核与发布日志由所属实例管理。同一分区应保留单一写入者。多机扩展可按租户分区并固定路由，不能通过共享 SQLite 目录获得多主写入能力。

## 选择部署方式

- **独立使用**。从仓库根目录执行 `cargo build --release -p amf-server` 和 `./target/release/amf serve`。默认 `simple` 使用本地存储。先按 [Rust 指南](rust/README.md)配置访问身份与持久目录。基础记忆读写与召回无需 BY_RAG、向量库或生成模型。
- **增强召回**。`byrag` 将记忆交给 `byrag-mem`。可配置向量和重排。切换后端前先验证已有数据迁移和计数，避免把空库当成数据丢失。两种模式的记忆召回均不走图谱。
- **核对文档**。两种模式都可配置文档查询。优先通过 `POST /v1/memory/context` 取回分开的记忆与文档。只需要记忆时关闭文档查询。已有 BY_RAG MCP 的 Agent 也可用 `context_pack`，每轮只选一个组合入口。检查每路状态，超时与确实无命中要分别报告。
- **发布事实**。管理者确认项目事实及扩大共享范围后，按[租户本体契约](https://github.com/hellangleZ/BY_RAG_V2/blob/main/docs/FACT_SCHEMA.zh-CN.md)校验类型、关系方向和版本。没有匹配规则就留在 AMF。发布后图谱帮助定位文档。撤回时核查下游状态，重试失败项。个人偏好和短期摘要不应自动发布。
- **账户同步**单独开启。启用记忆后端不会自动开通文档权限。组合部署见[全栈说明](docs/FULL_STACK_DEPLOYMENT.md)。

## 控制台按一次问题排查

截图均使用虚构账号与示例数据。点击任一张可看原图。

### 1　接入

先运行隔离示例，比较个人偏好和团队决定的可见范围。示例不会写入当前空间。再将自己的 Agent 接到网关，确认工作空间与实际用户一致。

[![接入页的隔离示例和作用域](docs/assets/console-connect.png)](docs/assets/console-connect.png)

### 2　调用记录

以一次实际请求为起点，查目标空间、路由、命中与跳过原因。先看 AMF 选出了什么，再看 Agent 是否回报发送。没有回执时只能确认服务返回过。开启问题记录前先决定敏感字段处理和保留期限。

[查看调用详情原图](docs/assets/console-calls.png)

### 3　记忆库与复测

找到 `orders.rollback`，核对归属和来源，在同一条记录上更正 15 为 30。另建一条近似记录可能留下两个答案。用同一身份、空间和问题再试，检查新值是否替代旧值，再换成员验证个人偏好没有泄露。

[![记忆库与项目事实](docs/assets/console-library.png)](docs/assets/console-library.png)

[![更正前后的观察期对照](docs/assets/console-compare.png)](docs/assets/console-compare.png)

## 企业认证与租户隔离

**身份入口决定谁能声明用户。** `AMF_AUTH_MODE=unified` 默认允许网关 JWT 和受信服务密钥。仅使用 JWT 可选 `gateway` 或 `jwt`，服务间模式可选 `service` 或 `service_key`。部署时按来路限制入口。

| 来路 | 如何建立身份 | 要验证的边界 |
|---|---|---|
| Portal | `POST /portal/v1/login`，`GET /portal/v1/me`，`POST /portal/v1/token/refresh`，`POST /portal/v1/logout` | 校验签名、有效期、受众、`sub` 和 `tenant_id`。`AUTH_JWT_SECRET`、`AUTH_JWT_ALG`、`AUTH_JWT_AUDIENCE` 须匹配，默认受众 `portal` |
| 企业应用 | 身份代理在服务端验证企业登录并映射用户、租户与空间 | AMF 没有直接配置 SAML、LDAP 或 OIDC 发现的登录流程。不要把任意 IdP 令牌当作 Portal 令牌 |
| 受信后端 | `x-agent-memory-service-key`，服务端构造 `tenant_id`、`workspace_id`、`actor_user_id` 和 `actor_role` | 角色由持钥方背书。剥离外部同名字段，浏览器不得持钥。`admin`、`owner`、`service`、`system` 属于高权限身份 |

**租户是组织边界，工作空间是协作边界，用户是私有记录边界。** 本地账号的用户名在整个认证库唯一，采用稳定、不跨组织撞名的标识。令牌已限定空间时，`X-Workspace-Id` 不能切换到另一个空间。普通成员可使用默认空间 `ws_default`，需要限制成员的项目应新建独立空间并显式授权。普通成员的偏好和短期摘要按用户隔离，共享项目事实可能影响队友。删除、重建索引等管理动作另查权限。

### 管理员操作顺序

1. 用 `POST /portal/v1/admin/users` 建立账号，核对租户、角色和启用状态。平台管理员权限应与项目成员权限分开分配。
2. 用 `POST /portal/v1/workspaces/{id}/members` 加入成员，提交 `user_id` 与 `role`。图中 lin 管理 release，chen 只作为成员。用未加入者测试访问失败。
3. 联用 BY_RAG 时，将稳定用户标识映射到 `X-Actor-User-Id`。检查 BY_RAG 的工作空间隔离或显式绑定。两个空间映射到同一文档库时，记忆仍分空间，文档可能共享。

[![管理账号与同步状态](docs/assets/console-users.png)](docs/assets/console-users.png)

[![release 工作空间的成员角色](docs/assets/workspace-roles.png)](docs/assets/workspace-roles.png)

### 离职与恢复演练

启用 `AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED` 后设置 `AGENT_MEMORY_BYRAG_RAG_URL` 或文档服务地址，以及 `AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY`。按[下游账户集成指南](https://github.com/hellangleZ/BY_RAG_V2/blob/main/docs/ENTERPRISE_ACCOUNT_INTEGRATION.zh-CN.md)核对投影。

- 调用 `POST /portal/v1/admin/users/disable`。默认先停用本地账号，再看 `byrag_sync.attempted` 与 `byrag_sync.ok`。刷新令牌撤销是单独步骤。验证原访问令牌、刷新与再次登录均被拒。仅有本地成功无法证明下游已停用。
- 已启用桥接时，`strict_byrag_sync: true` 会先请求下游，失败返回 502 并保留本地原状态。网络超时后复核两端，跨服务没有原子事务。必要时用 `POST /portal/v1/admin/byrag/sync-users` 补同步。
- AMF 停用针对整个本地账号。传入空间可能只限定下游投影。全局离职要核验所有空间、其他登录路径、IdP 会话和独立服务密钥。恢复用对应的 `enable`，重新核对成员资格与下游状态。
- 用第二名用户作对照。停用 chen 后，lin 应仍能访问 release，chen 的私有内容不能转给 lin。最后验证另一个租户的同名项目完全隔离。

## 企业扩容与模型池

在线生成和后台蒸馏可以使用独立的模型池。会话积压时可增加 Redis 蒸馏消费者。[扩容部署指南](deploy/model-pool/README.md)提供轮询分流、单节点并发阈值与故障节点临时隔离。每个本地数据分区保留单一写入者。
