# dev

A daemon that connects an editor to coding agents: LSP server to the editor, Agent Client Protocol client to agent harnesses, MCP server to those agents.

`dev ps` lists the workspaces the daemon has agents on; `dev logs [ROOT] [-f]` prints a workspace's conversation, and with `-f` follows it live, without an editor open.
