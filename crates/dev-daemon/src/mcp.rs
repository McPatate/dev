//! The MCP server the daemon gives every agent session: `dev mcp`, which the
//! harness starts and which talks back to the daemon over its socket, so that
//! the session's agent can list its sibling sessions and send them messages
//! (see [`crate::messages`]).

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use agent_client_protocol::v1::schema::{EnvVariable, McpServer, McpServerStdio};

/// The `dev` executable: `$DEV_MCP_COMMAND` (empty: no MCP server), else the
/// `dev` beside the daemon's own executable, else the first on `PATH`.
static COMMAND: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    if let Some(command) = std::env::var_os("DEV_MCP_COMMAND") {
        return (!command.is_empty()).then(|| PathBuf::from(command));
    }
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("dev")));
    let executable = |path: &PathBuf| crate::registry::is_available(&path.to_string_lossy());
    let on_path = || {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join("dev"))
            .find(executable)
    };
    let found = beside.filter(executable).or_else(on_path);
    if found.is_none() {
        tracing::warn!("no dev executable found: agents get no session tools");
    }
    found
});

/// The MCP servers of a session of the workspace at `home` whose id is
/// `session`: `dev mcp`, with the daemon's socket, the workspace and the session.
pub fn servers(home: &Path, session: &str) -> Vec<McpServer> {
    let (Some(command), Ok(socket)) = (COMMAND.as_ref(), dev_socket::socket_path()) else {
        return Vec::new();
    };
    let env = vec![
        EnvVariable::new("DEV_SOCKET", socket.to_string_lossy()),
        EnvVariable::new("DEV_ROOT", home.to_string_lossy()),
        EnvVariable::new("DEV_SESSION", session),
    ];
    let server = McpServerStdio::new("dev", command)
        .args(vec!["mcp".to_owned()])
        .env(env);
    vec![McpServer::Stdio(server)]
}
