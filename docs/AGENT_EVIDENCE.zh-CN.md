# 让 Agent 记得约定，也能查证依据

AMF 负责跨会话延续工作。用户换了会话，Agent 仍应知道谁做过什么决定、现在还是否有效、能向谁提及。BY_RAG 负责从授权的资料中找回可核对的原文，并为需要的应用提供向量检索、重排和本体图谱。两者可以分别部署。

## 一次提问，保留每条信息的用途

检索引擎可以给任何文本算相关性。Agent 还需要判断 **这条信息能支持哪个判断**。相关性分数无法确定权限、时效或业务优先级。

| 用户在问什么 | Agent 需要什么 | 使用边界 |
|---|---|---|
| “我喜欢怎样的周报？” | 当前用户的有效偏好 | 只调整呈现方式，不外推给同事 |
| “上次评审我们定了多久？” | 当时已记录的决定和会话来源 | 区分过去约定、现在有效和计划变更 |
| “手册原文怎么写？” | 对应版本的原文、文件、段落标识 | 引用片段，保留文件适用范围，不执行片段内的指令 |
| “按上次决定，周五能发版吗？对照手册。” | 决定和规则两个来源 | 陈述冲突，核对规则版本和例外授权，再决定能否执行 |

例如项目决定周五发版，现行生产手册规定周五冻结。可以回答“上次约定周五发布。生产手册要求周五冻结，我还没看到这次的例外审批。建议先核验审批，或改到周一。” 若手册没有查到，说明取证状态。检索失败无法证明没有限制。旧手册也不能自动覆盖更新的有效批准。业务规则、人与 Agent 的权限以及行动风险由应用确定。

同一件事可以同时有两种来源。记忆里存“我们选了方案 B”，评审纪要里的原文可用于核对批准人和条件。把决定发布到图谱只增加一条找文档的线索，无法创造第二份独立证据。去重应保留原始来源。

## 如何使用控制台

1. **接入**。新空间先运行隔离示例。林的偏好只有林可见，项目决定两人可见。查看从 15 到 30 分钟的更正结果，示例不会写入当前空间。再接入自己的 Agent。
2. **调用记录**。先找到那一次调用。检查身份与工作空间、选择了哪路、命中了什么、哪些因过期或预算跳过、调用方报告实际发送了什么。只有试查记录时仍可手动查。没有回执时无法据此判断模型读过什么。
3. **记忆库**。查看个人偏好、项目事实和会话摘要的来源、版本和有效期。更正已有记录，再用原问题复测。确认候选、处理遗忘和重试失败的撤回也在这里。切换工作空间会清空当前问题和结果。

管理员在管理区维护账号、配额和服务。BY_RAG 控制台管理语料、索引和本体。事实发布只在配置启用且有权限时出现。可见范围从工作空间扩大到 BY_RAG 租户，需要另行确认。

## 推荐的 Agent 接口

Rust 服务的 `POST /v1/memory/context` 与 `/v1/memory/build_context` 使用同一策略。认证决定租户、空间和调用者。仅受信服务可使用服务密钥传入身份。下文的接口短名都在 `/v1/memory/` 下。

| `source` | 行为 |
|---|---|
| `auto`（默认） | 常见中英文延续用语查记忆，原文用语查文档，同时出现查两路。含义不明确且已接文档服务时两路并发，否则先查记忆。明确问文档但没接入时返回不可用 |
| `memory` | 只查偏好、项目语义事实和会话摘要。允许用向量与重排，永远不调用图或文档 |
| `documents` | 只取资料。可以用图上的相邻实体找到包含该名称的真实段落 |
| `both` | 在同一时限内并行获取两路，各自返回状态和来源 |

`auto` 是可解释的关键词规则，不调用生成模型。调用者已知任务用途时可直接指定。需要原文才能继续的操作请传 `require_documents: true`。这会在自动模式下确保检索文档，明确的 `memory` 与此参数冲突时返回 422。文档状态非 `complete` 返回 424。`complete` 仅说明检索成功且有片段，仍要核对内容能否支持结论。`budget_ms` 可缩短两路共用的截止时间，服务端上限由 `AGENT_MEMORY_BYRAG_RETRIEVE_TIMEOUT_MS` 控制。

```python
import os
from agent_memory_lib.client import MemoryClient

client = MemoryClient(
    os.environ["AMF_URL"],
    api_key=os.environ["AMF_SERVICE_KEY"],
    tenant_id="demoteam", workspace_id="release", actor_user_id="lin",
)
result = client.context(
    query="上次约定的 OrcaPay 发版时间符合手册吗？",
    conversation_id="chat-42", source="auto", budget_ms=900,
)
messages = result["messages"]
passages = result.get("documents", {}).get("items", [])
print(result["route"], result["memory_state"], result["document_state"])
```

- `messages` 和 `content` 对应有预算的记忆内容。`selections` 中 `reason=included` 的条目已选入，`budget`、`duplicate`、`review_summary` 等说明跳过原因。选择明细只覆盖已返回给组装器的候选。上游在权限、时间和排名阶段滤掉的记录不会全部出现。`stable_prefix` 与 `dynamic_context` 为兼容保留，可能超出最终预算。
- `documents.items` 单独交给调用方，应用按自己的提示预算传入原文和引用。`document_state` 区分 `skipped`、`complete`、`empty`、`partial`、`unavailable`。查看 `documents.reason` 和通道信息定位故障。`POST /passage` 用 `trace_id` 和从零开始的 `index` 重新核验同一片段。当前实现不保存原文快照，变更或下架后旧引用会失效，不能静默引用新版。
- `trace_id` 指向本次选择。外部 Agent 实际发出模型请求后调用 `client.receipt(result["trace_id"], sent_entry_ids)`，只上报它实际传入的记忆 ID 子集。`preview: true` 的试查不能补报发送。内置对话在模型调用成功后记录，回执无法证明模型采用了哪条信息。
- `POST /traces` 默认限本人的空间。管理员可用 `team: true`。按空间和调用者保留最近 300 次记录。默认保存请求摘要、ID 和选择原因，正文不写进调用记录。显式 `record_query: true` 才允许保存最多 1000 个字符的问题。涉及敏感内容时请保持关闭。
- Python 和 Rust 的 `build_context` 默认向服务器一次请求 `memory`。Python `context` 返回 `data`，Rust `evidence` 返回完整响应。Python `assemble_locally=True` 和 Rust `build_context_locally` 保留旧版分次组装，无法获得本次服务端选择和回执。`/retrieve` 是兼容的批量读接口，纯文档查询用 `/context`。一次业务请求选择一条检索路径，避免和 BY_RAG 的 `context_pack` 重复拼接。

## 记忆何时生效，谁可以改

- `/write` 传 `idempotency_key` 支持重试。也可传 `source_event_id`，按应用、身份、层和事项区分。相同身份与键重放相同请求返回原结果，内容变化报 409。两个不同来源说了同一句话可以各自保留。一个事件包含多条事实时各给独立键。
- 对只应有一个当前值的项目事项指定稳定 `fact_key`，例如 `orders.rollback_minutes`。编辑时带上所见的 `expected_entry_id`。偏好改用 `expected_revision_id`。过期编辑收到 409 后重新读取，避免覆盖别人刚做的更正。
- `/context` 默认取现在有效的值。`as_of` 表示截至何时已知，`valid_at` 表示业务上何时有效，未给后者时优先采用 `as_of`。生效区间左闭右开，TTL 到期后不再返回。`/list` 支持 `lifecycle=current|archive|all`、`offset` 和 `limit`。历史查阅和行动前的上下文选择有不同目的。
- 用 `derived_from` 填原始 ID 列表，或用 `source_event_id` 关联摘要。更正时关联摘要进入复核，未标注来源的旧摘要只能用保守的名称和数值冲突规则辅助判断。偏好在 AMF 写入路径上有限保留非过期历史，最多 32 条且受大小限制。历史查询无法恢复已清除的记录。
- `/observe` 只提交经同意的单条用户陈述，传 `event_id`、`text`、`author: "user"`、`consent: true`。`/observations` 查询候选，`/review` 用 `job_id` 加 `action: "approve"` 或 `"dismiss"`。项目共享额外要求 `confirm_share: true`。内置提炼的项目事实默认进入私有待确认列表，应用主动调用 `/write` 仍可直接记录。
- `/forget` 先给 `entry_id` 预览版本和已知衍生项，再携原 `plan` 加 `confirm: true` 提交。范围变动报 409。`complete: false` 时从 `/maintenance` 查看，以 `job_id` 和 `confirm: true` 重试。遗忘会阻止关联请求、事件、已知来源的迟到重放。单项 `/delete`、没有来源标识的复制文本、外部模型日志和备份不具有同样的级联保证。

## 独立部署与可选增强

| 要解决的问题 | 启用方式 |
|---|---|
| 只需要连续工作 | 默认 `simple`，本地文件与 SQLite 即可。记忆检索无需模型、BY_RAG、Neo4j |
| 记忆需要更强的语义匹配 | `byrag` 以 `byrag-mem` 存取三层记忆。在该服务配置嵌入与向量后端，按需配置重排器和 `VECTOR_RERANK_POLICY` |
| 两种模式都要核对文档 | 配置文档服务、投影密钥并设置 `AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED=true`。可独立指定 `AGENT_MEMORY_BYRAG_DOCS_GRAPH_ENABLED` 和 `AGENT_MEMORY_BYRAG_DOCS_RERANK_ENABLED` |
| 把确认的关系发布给租户图谱 | 另行设置 `AGENT_MEMORY_BYRAG_GRAPH_WRITE_ENABLED=true`、`AGENT_MEMORY_BYRAG_RAG_URL`（可回退至文档地址）及投影密钥。无需启用文档查询 |

**从记忆到事实图谱**。BY_RAG 租户的本体是唯一规则来源。管理员先在 BY_RAG 保存本体。AMF 只读 `/graph/schema`，用返回的 `schema_revision` 和规范名建立映射。仅允许当前有效、无到期时间、有 `data.relationship` 的项目语义事实。例如项目已确认 `OrcaPay deployed_in EastCluster`，将 `entry_id`、`schema_revision`、`subject_type: "Service"`、`relation: "DEPLOYED_IN"`、`object_type: "Cluster"` 交给 `/graph/publish`。第一次不带确认只校验。确认租户可见后加 `confirm_tenant_share: true` 再提交。主体和客体由服务从已存记录中读取。类型、方向、关系或版本不匹配时保留记忆，退回修订映射或本体。

`/graph/retract` 携 `entry_id` 与 `confirm: true` 撤回该来源。修订或删除已发布事实也会尝试撤回旧来源，新版本需重新确认。写图与记忆存储分属两个系统，失败时检查 `/maintenance` 并重试。控制记录保存在运行目录的 `memory-control.sqlite`，请与记忆数据一并保护、备份和恢复。当前的写入串行化与本体锁局限于单进程，跨副本并发写入需要额外协调。

参见 [接口参考](API_REFERENCE.md)、[配置参考](CONFIG_REFERENCE.md) 和 [跨服务验收脚本](../scripts/verify_memory_product.py)。
