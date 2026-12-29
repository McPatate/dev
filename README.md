# dev

Coding agents in Neovim, organised by workspace instead of by folder.

![dev in Neovim: the review tree with a stack of pull requests, a hunk under review, and the conversation with an agent](docs/screenshot.png)

A workspace holds what one piece of work needs: its repositories, one git worktree per branch, the agent sessions, and the pull requests. You talk to agents, review what they changed and review GitHub pull requests from the same editor, and the agents keep running when the editor is closed.

dev is a daemon (`dev-daemon`), a Neovim plugin (`dev.nvim`), a CLI (`dev`) and a small web app for the phone. It drives any agent that speaks the [Agent Client Protocol](https://agentclientprotocol.com): Claude Code, OpenCode, Gemini CLI, GitHub Copilot, Codex, pi, Antigravity.

It is built by one person for their own work, mostly with agents. Expect rough edges and changes without notice.

## What it does

- **Sessions**: several agents side by side in a workspace, each with its conversation, model, effort and permission mode. Prompts typed while an agent works are queued, never lost.
- **Review of agent changes**: what an agent changed since you last approved, walked hunk by hunk in the real files, with your LSP and your keys.
- **Pull requests**: a PR opens in a worktree of its own. Threads and comments show at their lines, CI and merge state show in the review tree, and you approve, merge (a stack with what is under it) and clean up from there. Nothing goes to GitHub without your confirmation.
- **Several machines**: the same daemon runs on another machine of yours (an always-on box at home), and the editor or the phone follows the agents there.
- **A CLI**: `dev ps`, `dev top`, `dev logs -f`, `dev review` show what the agents do without an editor. `dev version` tells which build each daemon runs, here and on the peers.

## Requirements

- Linux (x86_64, aarch64) or macOS (Apple Silicon)
- Neovim 0.12 or later; only the latest release is supported
- git 2.45 or later
- [`gh`](https://cli.github.com), logged in, for everything about pull requests
- at least one agent, installed and logged in by you. dev has no login of its own: it starts the agent you already use. For Claude Code that is `claude-agent-acp`; for Codex, `codex-acp`; OpenCode, Gemini CLI, Copilot and Antigravity speak the protocol themselves.

## Install

```sh
curl -fsSL https://github.com/McPatate/dev/releases/latest/download/install.sh | sh
```

This puts the binaries in `~/.local/bin` and the plugin in `~/.local/share/dev/dev.nvim`, all of one version. `~/.local/bin` must be on your `PATH`. Run it again to update; `DEV_VERSION=v0.1.0` picks a release.

Then tell your plugin manager where the plugin is. With [lazy.nvim](https://github.com/folke/lazy.nvim):

```lua
{
  dir = "~/.local/share/dev/dev.nvim",
  name = "dev.nvim",
  main = "dev",
  lazy = false,
  opts = {},
}
```

The daemon starts with the editor and stays up after it. After an update, `:DevRestart` starts the new one (it stops the agents at work), then restart Neovim.

### From source

```sh
git clone https://github.com/McPatate/dev && cd dev
cargo build --release
```

Put `target/release` on your `PATH` (or link `dev`, `dev-daemon`, `dev-ls`, `dev-archive` and `pi-acp` from it into a directory that is), and point the plugin spec at the `dev.nvim` directory of the checkout.

## First steps

Open Neovim in a repository. Almost every key of dev is under `<leader>a`; with [which-key](https://github.com/folke/which-key.nvim) the prefix lists them.

| key | what |
| --- | --- |
| `<leader>aa` | ask: opens the prompt, with the selection or the hunk under the cursor attached |
| `<leader>aA` | switch agent |
| `<leader>am` `<leader>ae` `<leader>aM` | model, effort, permission mode |
| `<leader>an` `<leader>ab` | new session, list of sessions |
| `<leader>ap` | answer a permission request or reopen a question |
| `<leader>ac` | cancel what the agent is doing |
| `<leader>al` | files the agent changed, to review |
| `<leader>ah` `<leader>aH` | next and previous hunk to review |
| `<leader>ay` `<leader>aY` | approve the file, the hunk |
| `<leader>af` | the review tree: every tree of the workspace, its PR, CI and what is left to review |
| `<leader>aP` | pick a workspace or a pull request |
| `<leader>at` | what every agent and subagent does now |

`:DevSessionNew`, `:DevPR`, `:DevPRSubmit`, `:DevPeer`, `:DevPlugins` and the other `:Dev…` commands cover the rest.

When an agent asks a question through an ACP form, use the picker in Neovim or tap **Answer** in the web app. Esc or **Later** leaves the question pending. **Decline** sends a refusal. Automatic permission rules never answer a form.

A conversation is never deleted: when its session or its workspace goes, it is archived. `:DevArchives` lists the archives, to read one or to start a new session that goes on from it; `dev archives` and `dev logs --archive` do the reading in a terminal.

In the Neovim prompt, press `Ctrl-G` then `p` in normal or insert mode, or run `:DevPasteImage`. This uploads the clipboard image to the session immediately. Delete its `[dev-image:…]` line to detach it before sending. Supports macOS and Linux with `wl-paste` or `xclip`.

Image bytes live alongside the archives. An upload marked `[dev-image:<id>]` resolves to `images/<id>`, and an agent image event resolves to `artifacts/<id>` under the same root and session. With an archive remote configured, `dev-archive sync` encrypts each file separately and `dev-archive restore <dir>` restores those paths. Sync runs on daemon startup and transcript archival. The current unrotated transcript stays local until archived.

## Plugins that make it better

None is required. dev uses what it finds.

- [fzf-lua](https://github.com/ibhagwan/fzf-lua): the pickers (pull requests, sessions, files) with previews and live reload
- [which-key.nvim](https://github.com/folke/which-key.nvim): labels the `<leader>a` keys
- [lualine.nvim](https://github.com/nvim-lualine/lualine.nvim): with `opts = { hunk_header = "statusline" }`, the review hunk under the cursor shows in your status line:

  ```lua
  lualine_c = { "filename", function() return require("dev").hunk() end }
  ```

  `require("dev").quote()` says `QUOTE` while `<leader>aa` would quote something (a selection, or the review hunk under the cursor), in the highlight `DevQuote`:

  ```lua
  lualine_a = { "mode", { function() return require("dev").quote() end, color = "DevQuote" } }
  ```

- [lazygit](https://github.com/jesseduffield/lazygit): dev works in plain git worktrees, so any git tool shows the same state and you can always step in by hand

## Configuration

Options of the plugin are documented at the top of `dev.nvim/lua/dev/init.lua`. The daemon reads `~/.config/dev/config.toml` and `DEV_*` environment variables; `dev --help` lists them.

Workspaces, clones and worktrees live under `~/.local/share/dev`, conversations and state under `~/.local/state/dev`.

## Other machines and the phone

`dev remote enable` opens the daemon to your other devices, protected by a token, and prints a QR code for the phone's web app. The web app follows the agents, starts a workspace of its own on any host, and opens a terminal on each host. In Shell, type directly at the prompt. Tap a position on the command line to edit there, use ↑ and ↓ for history, or tap ^R to search it. Tap Ctrl then a key to use your shell’s bindings. Tap Ctrl again to disarm it. `dev restart` starts a daemon again as the build installed now, as does the web app. `dev peer add NAME URL` on another machine makes its workspaces reachable from the editor (`:DevPeer`), and `dev peer open NAME` opens Neovim there over ssh.

On a Mac running on battery, dev releases its idle sleep hold after 30 minutes without input, even during a turn. The timer starts when the daemon starts. Web gestures, prompts, shell input and approval decisions renew it. Background updates and reconnects do not. Plugging in restores the normal remote sleep policy within a minute. Other apps can still keep the Mac awake.

## Security

dev runs agents with your permissions on your machine and acts on GitHub with your `gh` login. The remote listener speaks plain HTTP with a bearer token: use it on a network you trust or behind a VPN such as WireGuard, never on the open internet. Reports of problems are welcome as issues.

## Contributing

dev is a personal tool. Issues are welcome, with what you did and what you saw. A pull request is read as a detailed issue report: the fix is usually rewritten rather than merged.

## Licence

[Apache-2.0](LICENSE)
