# AMF + BY_RAG 全栈部署入口（Rust）

AMF 有两种后端模式：

1. **`simple` / `file_first`（本地记忆存储）**：直接用本仓库自带的 `docker-compose.rust.yml` 或 `docker-compose.rust.prod.yml` 即可，启动 `memory` + `gateway` + `distill_worker`，不依赖 `byrag-mem`。
2. **`byrag`（接 BY_RAG 的 `byrag-mem` 向量+图谱记忆）**：使用 BY_RAG 仓库里维护的**全家桶编排**（包含 `byrag-api` + `byrag-worker` + **`byrag-mem`** + AMF `gateway` + `distill_worker` + Redis + Qdrant + Neo4j）。

## 方式 2 一键部署（把两个仓库克隆到同一父目录）

```bash
git clone <BY_RAG_V2_REPO_URL>
git clone <Agent-MemoryForge_REPO_URL>
cd BY_RAG_V2

./scripts/init-full-stack-env.sh      # 自动生成 .env.full-stack 和所有随机密码
# 编辑 .env.full-stack，填入 LLM_BASE_URL / LLM_API_KEY / LLM_MODEL / EMBEDDING_BASE_URL / EMBEDDING_API_KEY 等模型参数
./scripts/deploy-full-stack.sh up     # 构建并启动全部服务 + 自动跑跨服务冒烟测试
```

AMF 侧关键连接参数（编排已默认配好）：
- `AMF_PROFILE=byrag`、`AGENT_MEMORY_BACKEND=byrag_http`
- `AGENT_MEMORY_BYRAG_BASE_URL` 默认指向 `http://byrag-mem:8010`（跨机部署时在 `.env.full-stack` 里把 `BYRAG_MEM_URL` 改成 `byrag-mem` 所在机器的内网 IP）
- `AGENT_MEMORY_BYRAG_SERVICE_KEY` 与 `byrag-mem` 的 `BYRAG_MEMORY_SERVICE_API_KEY` 共用 `MEMORY_SERVICE_API_KEY`（由初始化脚本自动生成一致）
- 异步蒸馏：`gateway` 与 `distill_worker` 统一使用 `MEMORY_DISTILL_ENABLED=1`、`REDIS_DB=3`、同一 `MEMORY_DISTILL_QUEUE_KEY`，避免入队和消费不在同一个 Redis 库导致任务无人消费。

完整说明、跨机分角色启动步骤和常见坑见 BY_RAG 仓库的 `docs/FULL_STACK_DEPLOYMENT.md`。
