# Model pools and worker capacity · 模型池与横向扩容

Keep interactive generation responsive while background workers summarize conversations. The default local memory path stays independent of model APIs. Use the overlay with the Rust production stack and a Redis queue. The OpenAI-compatible generation and distillation endpoints can use separate models, credentials and replica groups.

```mermaid
flowchart LR
  A["Agent generation"] --> B["Generation pool"]
  B --> C["Model replicas"]
  D["Redis queue"] --> E["Distillation workers"]
  E --> F["Distillation pool"]
  F --> G["Background replicas"]
  E --> H["Single memory write owner"]
```

Example deployment variables for the existing production environment file

```dotenv
OPENAI_BASE_URL=http://model-pool:9101/v1
LLM_UPSTREAMS="https://chat-a.example.org https://chat-b.example.org"
MEMORY_DISTILL_PROVIDER=openai-like
MEMORY_DISTILL_OPENAI_BASE_URL=http://model-pool:9105/v1
DISTILL_UPSTREAMS="https://summary-a.example.org https://summary-b.example.org"
DISTILL_WORKER_REPLICAS=2
MODEL_MAX_INFLIGHT=32
```

Use the matching `OPENAI_MODEL`, `OPENAI_API_KEY`, `MEMORY_DISTILL_MODEL` and `MEMORY_DISTILL_OPENAI_API_KEY` in your secret manager. Use the OpenAI-compatible provider for pooled calls. Azure-specific endpoints have their own settings. Use the same Redis queue and memory service across distillers. Leave worker IDs unset so each process gets its own ID.

```sh
docker compose --env-file .env -f docker-compose.rust.prod.yml -f docker-compose.model-pool.yml config -q
docker compose --env-file .env -f docker-compose.rust.prod.yml -f docker-compose.model-pool.yml up -d
```

Scale `distill_worker` for independent conversations. Enforce ordering upstream when work depends on a previous turn. Keep one owner for each local memory store, review journal and publication workflow. Do not replicate a gateway over independent copies of the same workspace. Use separate stacks with stable tenant routing for independent partitions. BY_RAG vector retrieval and reranking are configured at the BY_RAG service.

## Operating limits

The overlay adds a private Caddy service. Existing single-endpoint deployments stay unchanged without it. Replace example hosts with trusted replicas. Each upstream list contains origins only, separated by spaces, all using the same scheme. The service forwards the request path and caller credential to the selected replica. Never include keys in an origin. Use a private application network and TLS to remote replicas. Protect the environment file as privileged deployment configuration.

- Round robin distributes requests among eligible replicas. A 429, 500, 502, 503 or 504 excludes the endpoint for 15 seconds. The failing response reaches the caller. The proxy does not automatically resubmit that generation. Application retry policies still apply.
- The default overload threshold is 32 active requests per upstream per proxy instance. This is a load-balancing signal, not a cluster-wide quota. If every replica is unavailable, expect 503. Gate retries and preserve the caller deadline. Monitor queue age, tail latency, 429 and 503 rates, and provider spend.
- The sample uses one proxy. For proxy redundancy, run independent proxies behind an internal load balancer and account for the aggregate concurrency. Worker replicas on one Compose host do not protect against host loss.
- Keep the original direct URLs for rollback. Drain in-flight work, restore direct URLs, and run the base Compose configuration again. Remove the unused proxy after traffic has moved.

## 企业部署建议

按负载分别扩容。交互请求和后台处理使用不同的模型池，避免批量任务占满在线容量。在同一角色内只接入可信、接口兼容、可共用同一凭据的副本。多个独立密钥需由上游网关管理。代理按轮询分流，遇到限流或上述服务端错误后暂停选择故障节点 15 秒。当前请求的错误交给调用方处理，避免重复生成和计费。

先观察队列积压和尾延迟，再增加消费者副本。单机多进程可提高并发能力。跨主机部署时按租户分区，固定每个分区的写入服务与队列。不要把本地数据库挂在多台主机上并发写。每个代理的并发阈值独立计算，企业总配额需要统一管理。

Run `python3 deploy/model-pool/check.py` with Docker to exercise isolated synthetic replicas. No model account is needed.

## Infrastructure boundary · 基础设施边界

The enterprise platform operates the database and Redis clusters. Use the vendor’s supported replication, failover, backup and disaster recovery procedures. The overlay only controls applications and model routing. It does not provision clusters, enable Redis Cluster or Sentinel discovery, or turn SQLite into shared storage. Check the chosen endpoint with the actual client, queue operations and failover scenario. In particular, multi-key operations must retain their required atomic semantics. Protect each local state partition separately.

数据库和 Redis 等基础设施的集群配置、复制、选主、故障转移、备份恢复由相应产品和企业运维平台负责。应用通过兼容端点接入。使用托管地址前应核对驱动、队列多键操作和故障切换行为。模型池与 worker 扩容不会自动开启 Redis Cluster、Sentinel 发现或本地数据库高可用。
