# Agent-MemoryForge architecture

The [gateway](../crates/amf-api/) authenticates requests and resolves the tenant, workspace and actor.
The [portal](../portal-ui/) and [Python SDK](../agent_memory_lib/) use the HTTP API.

| Component | Responsibility |
| --- | --- |
| [amf-server](../crates/amf-server/) | Service startup, configuration and CLI |
| [amf-agent](../crates/amf-agent/) | Conversation history, tools and execution |
| [amf-memory-core](../crates/amf-memory-core/) | Memory profiles, retrieval and context assembly |
| [amf-index](../crates/amf-index/) | Local search and index maintenance |
| [amf-distill](../crates/amf-distill/) | Asynchronous extraction and queue handling |
| [amf-clients](../crates/amf-clients/) | Model and external service clients |

The [agent guide](AGENT_EVIDENCE.zh-CN.md) describes how memory recall and document evidence interact.
See [Rust deployment](RUST_DEPLOYMENT.md) for service roles and [configuration](CONFIG_REFERENCE.md) for environment variables.
