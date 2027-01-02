# Python integration examples

Install the SDK and LangChain from the repository root with `python -m pip install . langchain-core`.
Set `AGENT_MEMORY_ACCESS_TOKEN` to a gateway token for the target workspace.
Check each script’s `--help` for its URL, user and workspace options.

- [Memory layer](langchain_memory_layer_agent.py) lets a customer agent recall and write memories.
- [Gateway tool](langchain_gateway_agent.py) exposes gateway chat as a LangChain tool.
