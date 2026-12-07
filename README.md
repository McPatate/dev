# dev

A daemon that connects an editor to coding agents: LSP server to the editor, Agent Client Protocol client to agent harnesses, MCP server to those agents.

`dev ps` lists the workspaces the daemon has agents on, with their model, effort and running subagents; `dev logs [NAME] [-p PATH] [-f]` prints the conversation of the workspace holding the current directory (or `PATH`), and with `-f` follows it live, without an editor open. `NAME` is `main` (the default: the main agent, each subagent as one line) or a subagent's name, or the start of it, to print only what that subagent did.
