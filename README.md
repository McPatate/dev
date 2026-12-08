# dev

A daemon that connects an editor to coding agents: LSP server to the editor, Agent Client Protocol client to agent harnesses, MCP server to those agents.

`dev ps` lists the workspaces the daemon has agents on, with their model, effort, the hunks waiting for review and running subagents; `dev logs [NAME] [-p PATH] [-f]` prints the conversation of the workspace holding the current directory (or `PATH`), a context compaction as one line with the context size before and after, and with `-f` follows it live, without an editor open. `NAME` is `main` (the default: the main agent, each subagent as one line) or a subagent's name, or the start of it, to print only what that subagent did. `dev top` shows, refreshed every second, what each workspace's agent and its subagents are doing now: for how long, their tool calls, context use, cost, the agent's CPU and memory, the hunks waiting for review, and the tool call running. `dev review [-p PATH]` lists the files of the workspace that changed since what was last approved in the editor's review, with their number of hunks.

An agent that sits idle with no editor subscribed to its workspace is stopped after 10 minutes (`DEV_IDLE_STOP_SECS` sets the delay in seconds, `0` never stops it); the next prompt resumes its session.
